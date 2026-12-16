//! Fast, low-memory, untyped lazy JSON and JSONL structural reader.
//!
//! Designed to handle multi-GB JSONL files and large single JSON payloads
//! without loading full files into RAM or allocating typed DOM trees.
//!
//! * [`source`] — unified read-only random-access [`ByteSource`] (`mmap`, positional file fallback, in-memory).
//! * [`scanner`] — untyped depth-1 lazy paginated structural scanner, inline previews, and chunked unescaping.
//! * [`jsonl`] — auto-detecting JSONL / single-JSON [`JsonDocument`] with SIMD incremental background indexing.
//! * [`tree`] — lazy expandable [`LazyJsonTree`] with O(log E) virtualized row projection and `LoadMore` pagination.
//! * [`search`] — streaming, cancellable SIMD substring search mapped to line indices.

pub mod jsonl;
pub mod scanner;
pub mod search;
pub mod source;
pub mod tree;

pub use jsonl::{detect_document_mode, DetectedMode, DocumentMode, IndexProgress, JsonDocument};
pub use scanner::{
    classify_value, container_summary, inline_preview, read_value_chunk, read_value_full,
    scan_children_page, trim_json_span, ChildEntry, ChildKey, ChildPage, ContainerSummary,
    FullValue, NodeClassification, NodeKind, PreviewText, ReadMode, ScanCursor, ValueChunk,
    DEFAULT_CHUNK_BYTES, DEFAULT_PAGE_SIZE,
};
pub use search::{
    search_with_callback, spawn_search, SearchEvent, SearchHandle, SearchMatch, SearchOptions,
    SearchProgress,
};
pub use source::{ByteSource, ByteSpan};
pub use tree::{LazyJsonTree, NodeId, RowKind, VisibleRow};
