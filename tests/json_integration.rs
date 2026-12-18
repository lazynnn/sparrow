//! Integration tests for `sparrow::json` lazy JSON / JSONL structural reader.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use sparrow::json::{
    classify_value, container_summary, inline_preview, read_value_chunk, read_value_full,
    search_with_callback, spawn_search, ByteSource, ChildKey, DetectedMode, DocumentMode,
    JsonDocument, LazyJsonTree, NodeId, NodeKind, ReadMode, RowKind, SearchEvent, SearchOptions,
};
use tempfile::NamedTempFile;

#[test]
fn deeply_nested_strict_level_by_level_expansion() {
    let payload = r#"{
        "level1_a": {
            "level2_a": [
                {"level3_a": {"level4": "deep-leaf"}},
                {"level3_b": 999}
            ],
            "level2_b": "sibling"
        },
        "level1_b": [1, 2, 3]
    }"#;

    let doc = JsonDocument::open_sync(
        ByteSource::from_slice(payload.as_bytes()),
        DocumentMode::SingleJson,
    )
    .unwrap();
    let mut tree = LazyJsonTree::new(doc);

    // Initially collapsed: 1 root row, 0 materialized children.
    assert_eq!(tree.visible_count(), 1);
    assert_eq!(tree.materialized_child_count(), 0);

    // Expand root -> ONLY 2 direct level-1 children materialized.
    assert!(tree.expand(NodeId::Root(0)).unwrap());
    assert_eq!(tree.visible_count(), 3);
    assert_eq!(tree.materialized_child_count(), 2);

    let r1 = tree.visible_row(1).unwrap();
    assert_eq!(r1.depth, 1);
    let RowKind::Node {
        node_id: l1a_id,
        key: Some(ChildKey::Key { name, .. }),
        kind,
        is_expanded,
        ..
    } = r1.kind
    else {
        panic!("expected level1_a object node");
    };
    assert_eq!(name, "level1_a");
    assert_eq!(kind, NodeKind::Object);
    assert!(!is_expanded);

    // Expand level1_a -> ONLY 2 level-2 children added (total 4).
    assert!(tree.expand(l1a_id).unwrap());
    assert_eq!(tree.visible_count(), 5);
    assert_eq!(tree.materialized_child_count(), 4);

    let r2 = tree.visible_row(2).unwrap();
    assert_eq!(r2.depth, 2);
    let RowKind::Node {
        node_id: l2a_id,
        kind: NodeKind::Array,
        ..
    } = r2.kind
    else {
        panic!("expected level2_a array");
    };

    // Expand level2_a -> ONLY 2 level-3 elements added (total 6).
    assert!(tree.expand(l2a_id).unwrap());
    assert_eq!(tree.visible_count(), 7);
    assert_eq!(tree.materialized_child_count(), 6);

    let r3 = tree.visible_row(3).unwrap();
    assert_eq!(r3.depth, 3);
    let RowKind::Node {
        node_id: l3_obj_id,
        key: Some(ChildKey::Index(0)),
        kind: NodeKind::Object,
        ..
    } = r3.kind
    else {
        panic!("expected level2_a[0] object");
    };

    // Expand level2_a[0] -> ONLY 1 child (`level3_a`, total 7).
    assert!(tree.expand(l3_obj_id).unwrap());
    assert_eq!(tree.visible_count(), 8);
    assert_eq!(tree.materialized_child_count(), 7);

    let r4 = tree.visible_row(4).unwrap();
    assert_eq!(r4.depth, 4);
    let RowKind::Node {
        node_id: l3a_id, ..
    } = r4.kind
    else {
        panic!("expected level3_a");
    };

    // Expand level3_a -> `level4` leaf at depth 5 (total 8).
    assert!(tree.expand(l3a_id).unwrap());
    assert_eq!(tree.visible_count(), 9);
    assert_eq!(tree.materialized_child_count(), 8);

    let leaf_row = tree.visible_row(5).unwrap();
    assert_eq!(leaf_row.depth, 5);
    let preview = tree.row_preview(&leaf_row, ReadMode::Unescaped, 64).unwrap();
    assert_eq!(preview.text, "deep-leaf");
    assert!(!preview.truncated);

    // Collapsing level1_a frees all level-2..5 descendants (leaving only the 2 level-1 children).
    assert!(tree.collapse(l1a_id));
    assert_eq!(tree.visible_count(), 3);
    assert_eq!(tree.materialized_child_count(), 2);

    // Collapsing root frees everything.
    assert!(tree.collapse(NodeId::Root(0)));
    assert_eq!(tree.visible_count(), 1);
    assert_eq!(tree.materialized_child_count(), 0);
}

#[test]
fn huge_array_pagination_2500_elements() {
    let total_elems = 2_500usize;
    let mut json = String::with_capacity(total_elems * 8);
    json.push('[');
    for i in 0..total_elems {
        if i > 0 {
            json.push(',');
        }
        json.push_str(&i.to_string());
    }
    json.push(']');

    let doc = JsonDocument::open_sync(
        ByteSource::from_vec(json.into_bytes()),
        DocumentMode::SingleJson,
    )
    .unwrap();
    let mut tree = LazyJsonTree::with_page_size(doc, 200);

    assert!(tree.expand(NodeId::Root(0)).unwrap());
    assert_eq!(tree.materialized_child_count(), 200);
    // 1 root + 200 items + 1 LoadMore row.
    assert_eq!(tree.visible_count(), 202);

    let mut loaded = 200usize;
    let mut prev_remaining = u64::MAX;
    while loaded < total_elems {
        let last_row = tree.visible_row(tree.visible_count() - 1).unwrap();
        let RowKind::LoadMore {
            parent_id,
            loaded_count,
            remaining_bytes,
            ..
        } = last_row.kind
        else {
            panic!("expected LoadMore row at loaded={loaded}");
        };
        assert_eq!(parent_id, NodeId::Root(0));
        assert_eq!(loaded_count, loaded);
        assert!(remaining_bytes < prev_remaining);
        prev_remaining = remaining_bytes;

        let added = tree.load_more(parent_id).unwrap();
        assert!(added > 0 && added <= 200);
        loaded += added;
        assert_eq!(tree.materialized_child_count(), loaded);
    }

    // All 2,500 items loaded; LoadMore row must be gone.
    assert_eq!(loaded, total_elems);
    assert_eq!(tree.visible_count(), total_elems + 1);
    let last_item = tree.visible_row(total_elems).unwrap();
    let RowKind::Node {
        key: Some(ChildKey::Index(2499)),
        kind: NodeKind::Scalar,
        ..
    } = last_item.kind
    else {
        panic!("expected last array item [2499]");
    };
    let prev = tree.row_preview(&last_item, ReadMode::Raw, 32).unwrap();
    assert_eq!(prev.text, "2499");
}

#[test]
fn unicode_escapes_and_surrogate_pairs_inline_and_chunked() {
    // Mix of ASCII, escaped chars, BMP \uXXXX, UTF-16 surrogate pairs, and direct UTF-8.
    let raw = r#""Alpha\nBeta\t\"Gamma\"\\Delta\/\u00E9\uD83D\uDE80\uD83D\uDC69\u200D\uD83D\uDCBB中文""#;
    let expected = "Alpha\nBeta\t\"Gamma\"\\Delta/\u{00E9}🚀👩\u{200D}💻中文";

    let mut tmp = NamedTempFile::new().unwrap();
    tmp.write_all(raw.as_bytes()).unwrap();
    tmp.flush().unwrap();

    // Verify identically on memory, mmap, AND fallback positional File source!
    let sources = [
        ByteSource::from_slice(raw.as_bytes()),
        ByteSource::from_file(tmp.path()).unwrap(),
        ByteSource::from_file_no_mmap(tmp.path()).unwrap(),
    ];

    for src in sources {
        let cls = classify_value(&src, src.full_span()).unwrap();
        assert_eq!(cls.kind, NodeKind::String);

        // Inline preview (Unescaped): single-line, surrogate pairs decoded.
        let p_unesc = inline_preview(&src, cls.span, NodeKind::String, ReadMode::Unescaped, 30)
            .unwrap();
        assert!(!p_unesc.text.contains('\n'));
        assert!(!p_unesc.text.contains('\t'));
        assert!(p_unesc.text.contains('🚀'));
        assert!(p_unesc.truncated);

        // Inline preview (Raw): starts with quote and keeps raw `\n`.
        let p_raw = inline_preview(&src, cls.span, NodeKind::String, ReadMode::Raw, 12).unwrap();
        assert!(p_raw.text.starts_with("\"Alpha\\n"));
        assert!(p_raw.truncated);

        // Chunked unescaping across tiny chunk sizes forcing splits inside surrogate pairs.
        for chunk_bytes in [1, 2, 3, 5, 7, 11, 13, 64] {
            let mut offset = 0u64;
            let mut acc = String::new();
            loop {
                let c = read_value_chunk(
                    &src,
                    cls.span,
                    NodeKind::String,
                    ReadMode::Unescaped,
                    offset,
                    chunk_bytes,
                )
                .unwrap();
                acc.push_str(&c.text);
                match c.next_offset {
                    Some(next) => offset = next,
                    None => break,
                }
            }
            assert_eq!(acc, expected, "mismatch at chunk_bytes={chunk_bytes}");
        }

        // Full value helper with and without max_bytes cap.
        let full = read_value_full(&src, cls.span, NodeKind::String, ReadMode::Unescaped, None)
            .unwrap();
        assert_eq!(full.text, expected);
        assert!(!full.truncated);

        let capped = read_value_full(
            &src,
            cls.span,
            NodeKind::String,
            ReadMode::Unescaped,
            Some(10),
        )
        .unwrap();
        assert!(capped.truncated);
        assert!(capped.text.len() <= 10);
        assert!(expected.starts_with(&capped.text));
    }
}

#[test]
fn malformed_jsonl_lines_mixed_with_valid_lines() {
    let data = concat!(
        "{\"id\": 1, \"ok\": true}\r\n",
        "not json at all\r\n",
        "\r\n",
        "{\"truncated\": [1, 2\n",
        "{\"id\": 2, \"nested\": {\"k\": \"v\"}}\n",
        "{\"bad_trailing_comma\": 1,}\n",
        "[10, 20, 30]"
    );

    let doc = JsonDocument::open_sync(ByteSource::from_slice(data.as_bytes()), DocumentMode::Auto)
        .unwrap();
    assert_eq!(doc.detected_mode(), DetectedMode::Jsonl);
    // 6 non-empty lines (empty line skipped).
    assert_eq!(doc.line_count(), 6);

    let mut tree = LazyJsonTree::new(doc);
    let expected_kinds = [
        NodeKind::Object,
        NodeKind::Invalid,
        NodeKind::Invalid,
        NodeKind::Object,
        NodeKind::Invalid,
        NodeKind::Array,
    ];

    for (idx, &expected) in expected_kinds.iter().enumerate() {
        let row = tree.visible_row(idx).unwrap();
        let RowKind::Node {
            kind,
            error,
            node_id,
            ..
        } = &row.kind
        else {
            panic!("expected node row");
        };
        assert_eq!(*kind, expected, "line {idx}");
        assert_eq!(error.is_some(), expected == NodeKind::Invalid, "line {idx}");
        if expected == NodeKind::Invalid {
            // Attempting to expand an invalid line is a safe no-op.
            assert!(!tree.expand(*node_id).unwrap());
            let prev = tree.row_preview(&row, ReadMode::Raw, 64).unwrap();
            assert!(!prev.text.is_empty());
        }
    }

    // Valid line 3 (`{"id": 2, "nested": ...}`) still expands normally!
    assert!(tree.expand(NodeId::Root(3)).unwrap());
    assert_eq!(tree.visible_count(), 8);
}

#[test]
fn single_doc_pretty_json_vs_jsonl_auto_detection() {
    let pretty_obj = r#"{
  "model": "gpt-4o",
  "messages": [
    {"role": "user", "content": "hi"}
  ]
}
"#;
    let pretty_arr = r#"[
  {"a": 1},
  {"a": 2}
]"#;
    let jsonl = "{\"a\": 1}\n{\"a\": 2}\n{\"a\": 3}\n";

    let doc_obj =
        JsonDocument::open_sync(ByteSource::from_slice(pretty_obj.as_bytes()), DocumentMode::Auto)
            .unwrap();
    assert_eq!(doc_obj.detected_mode(), DetectedMode::SingleJson);
    assert_eq!(doc_obj.line_count(), 1);

    let doc_arr =
        JsonDocument::open_sync(ByteSource::from_slice(pretty_arr.as_bytes()), DocumentMode::Auto)
            .unwrap();
    assert_eq!(doc_arr.detected_mode(), DetectedMode::SingleJson);
    assert_eq!(doc_arr.line_count(), 1);

    let doc_jsonl =
        JsonDocument::open_sync(ByteSource::from_slice(jsonl.as_bytes()), DocumentMode::Auto)
            .unwrap();
    assert_eq!(doc_jsonl.detected_mode(), DetectedMode::Jsonl);
    assert_eq!(doc_jsonl.line_count(), 3);

    // Explicit mode override works even on pretty-printed JSON.
    let forced_jsonl = JsonDocument::open_sync(
        ByteSource::from_slice(pretty_arr.as_bytes()),
        DocumentMode::Jsonl,
    )
    .unwrap();
    assert_eq!(forced_jsonl.detected_mode(), DetectedMode::Jsonl);
    assert_eq!(forced_jsonl.line_count(), 4);
}

#[test]
fn multi_mb_string_chunked_reading_exact_reconstruction() {
    // Build a ~4.5 MB JSON string with repeating escapes and surrogate pairs.
    let unit_raw = r#"The quick brown fox jumps over the lazy dog.\nLine2\t\uD83D\uDE80 \"quoted\" \\ "#;
    let unit_unesc = "The quick brown fox jumps over the lazy dog.\nLine2\t🚀 \"quoted\" \\ ";
    let repeats = 60_000usize;

    let mut json = String::with_capacity(unit_raw.len() * repeats + 2);
    json.push('"');
    for _ in 0..repeats {
        json.push_str(unit_raw);
    }
    json.push('"');

    let src = ByteSource::from_vec(json.into_bytes());
    let cls = classify_value(&src, src.full_span()).unwrap();
    assert_eq!(cls.kind, NodeKind::String);
    assert!(cls.span.len() > 4 * 1024 * 1024);

    // Stream in 64 KiB chunks and verify exact byte-for-byte reconstruction.
    let mut offset = 0u64;
    let mut chunks = 0usize;
    let mut rebuilt = String::with_capacity(unit_unesc.len() * repeats);
    loop {
        let c = read_value_chunk(
            &src,
            cls.span,
            NodeKind::String,
            ReadMode::Unescaped,
            offset,
            64 * 1024,
        )
        .unwrap();
        assert!(c.text.len() <= 64 * 1024 + 32);
        rebuilt.push_str(&c.text);
        chunks += 1;
        match c.next_offset {
            Some(next) => offset = next,
            None => break,
        }
    }

    assert!(chunks > 50);
    assert_eq!(rebuilt.len(), unit_unesc.len() * repeats);
    assert!(rebuilt.starts_with(unit_unesc));
    assert!(rebuilt.ends_with(unit_unesc));

    // Verify safety-capped full copy helper stops cleanly at cap.
    let capped = read_value_full(
        &src,
        cls.span,
        NodeKind::String,
        ReadMode::Unescaped,
        Some(128 * 1024),
    )
    .unwrap();
    assert!(capped.truncated);
    assert!(capped.text.len() <= 128 * 1024);
    assert!(rebuilt.starts_with(&capped.text));
}

#[test]
fn streaming_search_cancellation_and_jump_to_line_with_expanded_nodes() {
    // Build a ~5 MB file so search spans multiple 4 MiB chunks (testing boundary overlap too!).
    let mut raw = Vec::with_capacity(5 * 1024 * 1024);
    let mut expected_match_lines = Vec::new();
    for i in 0..50_000usize {
        if i % 500 == 0 {
            expected_match_lines.push(i);
            raw.extend_from_slice(
                format!(
                    "{{\"idx\":{i},\"status\":\"CRITICAL_ALERT\",\"pad\":\"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"}}\n"
                )
                .as_bytes(),
            );
        } else {
            raw.extend_from_slice(
                format!(
                    "{{\"idx\":{i},\"status\":\"ok\",\"pad\":\"yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy\"}}\n"
                )
                .as_bytes(),
            );
        }
    }
    assert!(raw.len() > 4 * 1024 * 1024);

    let doc = JsonDocument::open_sync(ByteSource::from_vec(raw), DocumentMode::Jsonl).unwrap();
    assert_eq!(doc.line_count(), 50_000);

    // Streaming background search via `spawn_search` (case-insensitive!).
    let handle = spawn_search(
        doc.clone(),
        "critical_alert".to_string(),
        SearchOptions {
            case_sensitive: false,
            max_results: None,
            batch_size: 16,
            snippet_chars: 80,
            ..Default::default()
        },
    );

    let mut found_lines = Vec::new();
    let mut finished = false;
    while let Ok(ev) = handle.receiver.recv() {
        match ev {
            SearchEvent::Batch { matches, .. } => {
                for m in matches {
                    assert!(m.snippet.contains("CRITICAL_ALERT"));
                    found_lines.push(m.line_index);
                }
            }
            SearchEvent::Finished(p) => {
                assert!(p.is_complete);
                assert!(!p.cancelled);
                finished = true;
                break;
            }
            SearchEvent::Progress(_) => {}
            SearchEvent::Error(e) => panic!("unexpected search error: {e}"),
        }
    }
    assert!(finished);
    assert_eq!(found_lines, expected_match_lines);

    // Expand earlier lines and verify Jump-to-Line (`row_index_for_line`) lands on exact match line!
    let mut tree = LazyJsonTree::new(doc.clone());
    assert!(tree.expand(NodeId::Root(0)).unwrap()); // 3 fields (`idx`, `status`, `pad`)
    assert!(tree.expand(NodeId::Root(500)).unwrap()); // 3 fields
    assert_eq!(tree.visible_count(), 50_006);

    let target_line = found_lines[5]; // line 2500
    let target_row_idx = tree.row_index_for_line(target_line).unwrap();
    assert_eq!(target_row_idx, target_line + 6);
    let target_row = tree.visible_row(target_row_idx).unwrap();
    let RowKind::Node {
        node_id, root_line, ..
    } = target_row.kind
    else {
        panic!("expected root node");
    };
    assert_eq!(node_id, NodeId::Root(target_line));
    assert_eq!(root_line, target_line);

    // Verify immediate cancellation via `Arc<AtomicBool>`.
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = Arc::clone(&cancel);
    let mut seen_batches = 0usize;
    let prog = search_with_callback(
        &doc,
        "status",
        SearchOptions {
            case_sensitive: true,
            max_results: None,
            batch_size: 32,
            snippet_chars: 0,
            ..Default::default()
        },
        cancel,
        |ev| {
            if let SearchEvent::Batch { .. } = ev {
                seen_batches += 1;
                if seen_batches >= 2 {
                    cancel_trigger.store(true, Ordering::Relaxed);
                }
            }
            true
        },
    )
    .unwrap();
    assert!(prog.cancelled);
    assert!(prog.total_matches < 50_000);
}

#[test]
fn performance_sanity_20mb_synthetic_jsonl() {
    // Generate a ~20 MB synthetic JSONL file on disk.
    let mut tmp = NamedTempFile::new().unwrap();
    let line_template = r#"{"trace_id":"tr_0123456789abcdef","model":"claude-sonnet-4","usage":{"input_tokens":1234,"output_tokens":567},"payload":{"role":"assistant","content":"The quick brown fox jumps over the lazy dog repeatedly for realistic JSONL trace size."}}"#;
    let target_bytes = 20 * 1024 * 1024;
    let lines_to_write = target_bytes / (line_template.len() + 1) + 10;

    {
        let mut writer = std::io::BufWriter::with_capacity(256 * 1024, tmp.as_file_mut());
        for i in 0..lines_to_write {
            if i == lines_to_write / 2 {
                writeln!(
                    writer,
                    r#"{{"trace_id":"needle_trace_midpoint","index":{i},"nested":{{"deep":[1,2,3]}}}}"#
                )
                .unwrap();
            } else {
                writer.write_all(line_template.as_bytes()).unwrap();
                writer.write_all(b"\n").unwrap();
            }
        }
        writer.flush().unwrap();
    }

    let t0 = Instant::now();
    let src = ByteSource::from_file(tmp.path()).unwrap();
    assert!(src.len() >= target_bytes as u64);

    let doc = JsonDocument::open_background(src.clone(), DocumentMode::Auto).unwrap();
    assert_eq!(doc.detected_mode(), DetectedMode::Jsonl);
    doc.wait_for_indexing();
    let index_elapsed = t0.elapsed();

    assert_eq!(doc.line_count(), lines_to_write);
    assert!(doc.progress().is_complete);

    // Virtualized tree projection + summary on random rows without allocating per-line structs.
    let mut tree = LazyJsonTree::new(doc.clone());
    assert_eq!(tree.visible_count(), lines_to_write);
    assert_eq!(tree.materialized_child_count(), 0);

    let mid = lines_to_write / 2;
    let t_expand = Instant::now();
    assert!(tree.expand(NodeId::Root(mid)).unwrap());
    assert_eq!(tree.materialized_child_count(), 3); // ONLY depth-1 children!
    let expand_elapsed = t_expand.elapsed();

    let mid_row = tree.visible_row(mid).unwrap();
    let RowKind::Node { value_span, .. } = mid_row.kind else {
        panic!("expected root row");
    };
    let summary = container_summary(doc.source(), value_span, 80).unwrap();
    assert!(summary.snippet.contains("needle_trace_midpoint"));

    // Streaming search across the entire ~20 MB file.
    let t_search = Instant::now();
    let mut matches = Vec::new();
    let prog = search_with_callback(
        &doc,
        "needle_trace_midpoint",
        SearchOptions::default(),
        Arc::new(AtomicBool::new(false)),
        |ev| {
            if let SearchEvent::Batch { matches: m, .. } = ev {
                matches.extend(m);
            }
            true
        },
    )
    .unwrap();
    let search_elapsed = t_search.elapsed();

    assert!(prog.is_complete);
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].line_index, mid);

    // Generous upper bounds (works reliably even in unoptimized debug builds!).
    assert!(
        index_elapsed.as_secs_f64() < 5.0,
        "indexing 20 MB took too long: {index_elapsed:?}"
    );
    assert!(
        expand_elapsed.as_millis() < 100,
        "expanding single row took too long: {expand_elapsed:?}"
    );
    assert!(
        search_elapsed.as_secs_f64() < 5.0,
        "searching 20 MB took too long: {search_elapsed:?}"
    );
}

#[test]
fn positional_file_fallback_end_to_end() {
    let mut tmp = NamedTempFile::new().unwrap();
    {
        let mut w = std::io::BufWriter::new(tmp.as_file_mut());
        for i in 0..2_000usize {
            writeln!(
                w,
                r#"{{"id":{i},"text":"line {i} \uD83D\uDE80","arr":[1,2,3]}}"#
            )
            .unwrap();
        }
        w.flush().unwrap();
    }

    let src = ByteSource::from_file_no_mmap(tmp.path()).unwrap();
    assert!(!src.is_mmap());
    assert!(src.as_bytes().is_none());

    let doc = JsonDocument::open_background(src, DocumentMode::Auto).unwrap();
    doc.wait_for_indexing();
    assert_eq!(doc.detected_mode(), DetectedMode::Jsonl);
    assert_eq!(doc.line_count(), 2_000);

    let mut tree = LazyJsonTree::new(doc.clone());
    assert!(tree.expand(NodeId::Root(1_500)).unwrap());
    assert_eq!(tree.visible_count(), 2_003);

    // Row 1502 is `"text": "line 1500 \uD83D\uDE80"`.
    let text_row = tree.visible_row(1_502).unwrap();
    let prev = tree.row_preview(&text_row, ReadMode::Unescaped, 64).unwrap();
    assert_eq!(prev.text, "line 1500 🚀");

    // Search works on non-mmap positional File source.
    let mut hits = Vec::new();
    let prog = search_with_callback(
        &doc,
        "line 1500",
        SearchOptions {
            case_sensitive: false,
            ..Default::default()
        },
        Arc::new(AtomicBool::new(false)),
        |ev| {
            if let SearchEvent::Batch { matches, .. } = ev {
                hits.extend(matches);
            }
            true
        },
    )
    .unwrap();
    assert!(prog.is_complete);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].line_index, 1_500);
}
