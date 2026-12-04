//! Sparrow binary entry point.
//!
//! Loads and validates configuration, opens trace storage, and serves the
//! proxy and the debug UI/admin APIs on a single listening port. `SIGINT` or
//! `SIGTERM` triggers a graceful shutdown: the listener stops accepting,
//! in-flight requests finish, and the storage writer is flushed and joined so
//! no trace is lost.

use std::future::IntoFuture;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use tracing::{error, info, warn};

use sparrow::admin;
use sparrow::config::{Cli, Config};
use sparrow::proxy::{self, AppState};
use sparrow::storage::{StorageOptions, TraceStore};

/// Proxy routes registered by [`proxy::router_with_state`]: `/v1/models` and
/// the `/v1/{*path}` catch-all.
const PROXY_ROUTE_COUNT: usize = 2;

/// Upper bound on how long graceful shutdown waits for in-flight requests.
///
/// Finite requests finish quickly; long-lived SSE clients on
/// `/_api/traces/stream` would otherwise keep the process alive forever.
/// Once this deadline passes, remaining connections are closed (their drop
/// guards still enqueue `cancelled` traces, which the final flush persists).
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();

    let cli = Cli::parse();
    let config = match load_config(&cli) {
        Ok(config) => config,
        Err(code) => return code,
    };

    let store = match open_store(&config).await {
        Ok(store) => store,
        Err(code) => return code,
    };

    let state = match AppState::new(config.clone(), store) {
        Ok(state) => Arc::new(state),
        Err(err) => {
            error!(error = %err, "failed to initialise upstream clients");
            return ExitCode::FAILURE;
        }
    };

    let app = proxy::router_with_state(Arc::clone(&state)).merge(admin::router(Arc::clone(&state)));

    let listener = match tokio::net::TcpListener::bind(&config.listen).await {
        Ok(listener) => listener,
        Err(err) => {
            error!(listen = %config.listen, error = %err, "failed to bind listener");
            return ExitCode::FAILURE;
        }
    };
    let addr = match listener.local_addr() {
        Ok(addr) => addr,
        Err(err) => {
            error!(error = %err, "failed to read bound listener address");
            return ExitCode::FAILURE;
        }
    };

    log_startup(&cli, &config, addr, PROXY_ROUTE_COUNT + admin::ROUTE_COUNT);

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let signal = async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    };
    let mut server = Box::pin(
        axum::serve(listener, app)
            .with_graceful_shutdown(signal)
            .into_future(),
    );

    let served = tokio::select! {
        result = &mut server => result,
        () = async {
            // Wait until the signal handler fired, then bound the drain.
            while !*shutdown_rx.borrow() {
                if shutdown_rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
            tokio::time::sleep(SHUTDOWN_DRAIN_TIMEOUT).await;
        } => {
            warn!(
                timeout_secs = SHUTDOWN_DRAIN_TIMEOUT.as_secs(),
                "graceful shutdown timed out; closing remaining connections"
            );
            Ok(())
        }
    };
    // Stop accepting and force-close any connection still draining.
    drop(server);

    // Hyper aborts remaining connection tasks asynchronously, so let them
    // release their `Arc<AppState>` clones before consuming the storage handle.
    let deadline = Instant::now() + Duration::from_secs(1);
    while Arc::strong_count(&state) > 1 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    match served {
        Ok(()) => info!("listener stopped, shutting down storage"),
        Err(err) => error!(error = %err, "http server terminated with an error"),
    }

    // Drop the router-held clones of the state so the storage handle can be
    // consumed for a clean shutdown (flush pending traces, stop tasks).
    let flush_result = match Arc::try_unwrap(state) {
        Ok(state) => {
            let store = state.store;
            store.shutdown().await
        }
        Err(shared) => {
            warn!(
                references = Arc::strong_count(&shared),
                "state still shared at shutdown; flushing without joining the writer"
            );
            shared.store.flush().await
        }
    };

    match flush_result {
        Ok(()) => {
            info!("shutdown complete");
            ExitCode::SUCCESS
        }
        Err(err) => {
            error!(error = %err, "failed to flush traces during shutdown");
            ExitCode::FAILURE
        }
    }
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

fn load_config(cli: &Cli) -> Result<Config, ExitCode> {
    let mut config = match Config::load(&cli.config) {
        Ok(config) => config,
        Err(err) => {
            eprintln!(
                "sparrow: failed to load config `{}`: {err}",
                cli.config.display()
            );
            return Err(ExitCode::FAILURE);
        }
    };

    config.apply_cli_overrides(cli);

    if let Err(err) = config.validate() {
        eprintln!(
            "sparrow: invalid configuration `{}`: {err}",
            cli.config.display()
        );
        return Err(ExitCode::FAILURE);
    }

    Ok(config)
}

async fn open_store(config: &Config) -> Result<TraceStore, ExitCode> {
    let options = StorageOptions {
        path: config.storage.path.clone().into(),
        retention_days: config.storage.retention_days,
        ..StorageOptions::default()
    };

    match TraceStore::open_with_options(options).await {
        Ok(store) => Ok(store),
        Err(err) => {
            error!(
                path = %config.storage.path,
                error = %err,
                "failed to open trace storage"
            );
            Err(ExitCode::FAILURE)
        }
    }
}

/// Logs the effective configuration without ever printing API keys.
fn log_startup(cli: &Cli, config: &Config, addr: std::net::SocketAddr, routes: usize) {
    info!(
        config = %cli.config.display(),
        listen = %addr,
        default_route = %config.default_route,
        request_timeout_secs = config.request_timeout_secs,
        storage_path = %config.storage.path,
        retention_days = config.storage.retention_days,
        upstream_proxy = %if config.upstream_proxy.url.trim().is_empty() {
            "<none>"
        } else {
            "<configured>"
        },
        routes,
        "sparrow listening (proxy `/v1/*`, debug UI `/_ui`, admin API `/_api/*`)"
    );

    let mut names: Vec<&String> = config.routes.keys().collect();
    names.sort();
    for name in names {
        let route = &config.routes[name];
        info!(
            route = %name,
            base_url = %route.base_url,
            api_key = if route.api_key.is_some() { "set" } else { "unset" },
            models = route.models.len(),
            "route configured"
        );
    }
}

/// Resolves when `SIGINT` (Ctrl-C) or, on Unix, `SIGTERM` is received.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            error!(error = %err, "failed to install Ctrl-C handler");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                error!(error = %err, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => info!("received SIGINT, shutting down"),
        () = terminate => info!("received SIGTERM, shutting down"),
    }
}
