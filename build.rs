fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    #[cfg(windows)]
    {
        let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
        let gui_enabled = std::env::var_os("CARGO_FEATURE_GUI").is_some();
        if target_os == "windows" && gui_enabled {
            let assets_dir = std::path::Path::new("assets");
            let rc_file = assets_dir.join("sparrow-jsonl.rc");
            let ico_file = assets_dir.join("sparrow-jsonl.ico");
            println!("cargo:rerun-if-changed={}", rc_file.display());
            println!("cargo:rerun-if-changed={}", ico_file.display());
            embed_resource::compile_for(
                rc_file,
                ["sparrow-jsonl"],
                embed_resource::ParamsIncludeDirs([assets_dir]),
            )
            .manifest_required()
            .expect("failed to compile Windows icon resource for sparrow-jsonl");
        }
    }
}
