//! Lazy expandable JSON/JSONL tree and O(log E) virtualized visible-row projection.
//!
//! Collapsed top-level JSONL lines consume zero bytes in the tree; only explicitly
//! expanded containers materialize their direct (depth-1) children, paginated in
//! configurable chunks (`DEFAULT_PAGE_SIZE = 200`) with synthetic `LoadMore` rows.
//! Collapsing a node immediately frees all of its descendants.

use std::collections::{BTreeMap, HashMap};
use std::io;

use super::jsonl::JsonDocument;
use super::scanner::{
    classify_value, inline_preview, scan_children_page, ChildEntry, ChildKey, NodeKind,
    PreviewText, ReadMode, ScanCursor, DEFAULT_PAGE_SIZE,
};
use super::source::ByteSpan;

/// Stable identifier for a node in [`LazyJsonTree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeId {
    /// Top-level root record (0-based line/record index in [`JsonDocument`]).
    Root(usize),
    /// Lazily materialized descendant node inside an expanded root.
    Child(u64),
}

/// Payload for a single row in the virtualized tree projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKind {
    /// A JSON node (top-level root record or nested object/array member).
    Node {
        node_id: NodeId,
        /// 0-based top-level record/line index this node belongs to.
        root_line: usize,
        /// Object key or array index (`None` for top-level root rows).
        key: Option<ChildKey>,
        kind: NodeKind,
        value_span: ByteSpan,
        is_expanded: bool,
        /// Short diagnostic error when `kind == NodeKind::Invalid`.
        error: Option<String>,
    },
    /// Synthetic pagination row appended to a container with unscanned children.
    LoadMore {
        parent_id: NodeId,
        root_line: usize,
        loaded_count: usize,
        remaining_bytes: u64,
    },
}

/// One row projected by [`LazyJsonTree::visible_row`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleRow {
    /// Virtualized row index (`0..visible_count()`).
    pub row_index: usize,
    /// Tree indentation depth (`0` for root records, `1` for direct children, etc.).
    pub depth: usize,
    pub kind: RowKind,
}

#[derive(Debug, Clone)]
enum DescendantRow {
    Child(u64),
    LoadMore {
        parent_id: NodeId,
        depth: usize,
        loaded_count: usize,
        remaining_bytes: u64,
    },
}

struct ChildNode {
    id: u64,
    root_line: usize,
    parent_id: NodeId,
    depth: usize,
    key: ChildKey,
    kind: NodeKind,
    value_span: ByteSpan,
    error: Option<String>,
    expanded: bool,
    children: Vec<u64>,
    next_cursor: Option<ScanCursor>,
    remaining_bytes: u64,
}

struct ExpandedRoot {
    line_index: usize,
    kind: NodeKind,
    value_span: ByteSpan,
    children: Vec<u64>,
    next_cursor: Option<ScanCursor>,
    remaining_bytes: u64,
    /// Flattened DFS list of visible rows strictly beneath this root.
    visible_descendants: Vec<DescendantRow>,
}

#[derive(Debug, Clone, Copy)]
struct ExpandedRootIndex {
    line_index: usize,
    root_row: usize,
    descendant_count: usize,
    prefix_descendants_before: usize,
}

/// Lazy expandable tree backed by a [`JsonDocument`].
///
/// - `visible_count()` is O(1).
/// - `visible_row(i)` is O(log E), where `E` is the number of expanded root lines.
/// - `row_index_for_line(line)` is O(log E) for instant Jump-to-Line (`Ctrl+G`).
pub struct LazyJsonTree {
    doc: JsonDocument,
    page_size: usize,
    next_child_id: u64,
    expanded_roots: BTreeMap<usize, ExpandedRoot>,
    nodes: HashMap<u64, ChildNode>,
    expanded_index: Vec<ExpandedRootIndex>,
    total_descendants: usize,
}

impl LazyJsonTree {
    /// Creates a new tree with `DEFAULT_PAGE_SIZE` (200 children per page).
    pub fn new(doc: JsonDocument) -> Self {
        Self::with_page_size(doc, DEFAULT_PAGE_SIZE)
    }

    /// Creates a new tree with a custom child pagination size.
    pub fn with_page_size(doc: JsonDocument, page_size: usize) -> Self {
        Self {
            doc,
            page_size: page_size.max(1),
            next_child_id: 1,
            expanded_roots: BTreeMap::new(),
            nodes: HashMap::new(),
            expanded_index: Vec::new(),
            total_descendants: 0,
        }
    }

    /// Reference to the underlying [`JsonDocument`].
    #[inline]
    pub fn document(&self) -> &JsonDocument {
        &self.doc
    }

    /// Configured pagination size for container expansion and `LoadMore`.
    #[inline]
    pub fn page_size(&self) -> usize {
        self.page_size
    }

    /// Updates the pagination size for subsequent expansions and `LoadMore` calls.
    #[inline]
    pub fn set_page_size(&mut self, page_size: usize) {
        self.page_size = page_size.max(1);
    }

    /// Total number of visible rows in the virtualized list (`O(1)`).
    ///
    /// Automatically reflects new lines as background indexing progresses.
    #[inline]
    pub fn visible_count(&self) -> usize {
        self.doc.line_count().saturating_add(self.total_descendants)
    }

    /// Number of currently expanded nodes (roots + expanded descendant containers).
    pub fn expanded_node_count(&self) -> usize {
        let expanded_children = self.nodes.values().filter(|n| n.expanded).count();
        self.expanded_roots.len() + expanded_children
    }

    /// Total number of lazily materialized child nodes currently held in memory.
    #[inline]
    pub fn materialized_child_count(&self) -> usize {
        self.nodes.len()
    }

    /// Returns `true` if `node_id` is currently expanded.
    pub fn is_expanded(&self, node_id: NodeId) -> bool {
        match node_id {
            NodeId::Root(line) => self.expanded_roots.contains_key(&line),
            NodeId::Child(id) => self.nodes.get(&id).is_some_and(|n| n.expanded),
        }
    }

    /// Maps a 0-based `line_index` to its visible row index in O(log E) time.
    ///
    /// Used for instant Jump-to-Line (`Ctrl+G`) and jumping to search matches.
    pub fn row_index_for_line(&self, line_index: usize) -> Option<usize> {
        if line_index >= self.doc.line_count() {
            return None;
        }
        let pos = self
            .expanded_index
            .partition_point(|e| e.line_index < line_index);
        if pos == 0 {
            Some(line_index)
        } else {
            let prev = self.expanded_index[pos - 1];
            Some(line_index + prev.prefix_descendants_before + prev.descendant_count)
        }
    }

    /// Projects the `row_index`-th visible row in O(log E) time without
    /// allocating any structs for collapsed lines.
    pub fn visible_row(&self, row_index: usize) -> Option<VisibleRow> {
        if row_index >= self.visible_count() {
            return None;
        }

        let pos = self
            .expanded_index
            .partition_point(|e| e.root_row <= row_index);

        if pos == 0 {
            return self.build_collapsed_root_row(row_index, row_index);
        }

        let entry = self.expanded_index[pos - 1];
        if row_index == entry.root_row {
            let root = self.expanded_roots.get(&entry.line_index)?;
            return Some(VisibleRow {
                row_index,
                depth: 0,
                kind: RowKind::Node {
                    node_id: NodeId::Root(root.line_index),
                    root_line: root.line_index,
                    key: None,
                    kind: root.kind,
                    value_span: root.value_span,
                    is_expanded: true,
                    error: None,
                },
            });
        }

        let desc_end = entry.root_row + entry.descendant_count;
        if row_index <= desc_end {
            let desc_idx = row_index - entry.root_row - 1;
            let root = self.expanded_roots.get(&entry.line_index)?;
            let desc = root.visible_descendants.get(desc_idx)?;
            return match desc {
                DescendantRow::Child(id) => {
                    let node = self.nodes.get(id)?;
                    Some(VisibleRow {
                        row_index,
                        depth: node.depth,
                        kind: RowKind::Node {
                            node_id: NodeId::Child(node.id),
                            root_line: node.root_line,
                            key: Some(node.key.clone()),
                            kind: node.kind,
                            value_span: node.value_span,
                            is_expanded: node.expanded,
                            error: node.error.clone(),
                        },
                    })
                }
                DescendantRow::LoadMore {
                    parent_id,
                    depth,
                    loaded_count,
                    remaining_bytes,
                } => Some(VisibleRow {
                    row_index,
                    depth: *depth,
                    kind: RowKind::LoadMore {
                        parent_id: *parent_id,
                        root_line: entry.line_index,
                        loaded_count: *loaded_count,
                        remaining_bytes: *remaining_bytes,
                    },
                }),
            };
        }

        let line_index = row_index - (entry.prefix_descendants_before + entry.descendant_count);
        self.build_collapsed_root_row(row_index, line_index)
    }

    fn build_collapsed_root_row(&self, row_index: usize, line_index: usize) -> Option<VisibleRow> {
        let raw_span = self.doc.line_span(line_index)?;
        let (kind, value_span, error) = match classify_value(self.doc.source(), raw_span) {
            Ok(cls) => (cls.kind, cls.span, cls.error),
            Err(err) => (NodeKind::Invalid, raw_span, Some(err.to_string())),
        };
        Some(VisibleRow {
            row_index,
            depth: 0,
            kind: RowKind::Node {
                node_id: NodeId::Root(line_index),
                root_line: line_index,
                key: None,
                kind,
                value_span,
                is_expanded: false,
                error,
            },
        })
    }

    /// Expands `node_id` by scanning ONLY its direct (depth-1) children (up to `page_size`).
    ///
    /// Returns `Ok(true)` if the node transitioned from collapsed to expanded,
    /// or `Ok(false)` if it was already expanded, missing, or not a container.
    pub fn expand(&mut self, node_id: NodeId) -> io::Result<bool> {
        match node_id {
            NodeId::Root(line_index) => {
                if self.expanded_roots.contains_key(&line_index) {
                    return Ok(false);
                }
                let Some(raw_span) = self.doc.line_span(line_index) else {
                    return Ok(false);
                };
                let cls = classify_value(self.doc.source(), raw_span)?;
                if !cls.kind.is_container() {
                    return Ok(false);
                }

                let page = scan_children_page(
                    self.doc.source(),
                    cls.span,
                    cls.kind,
                    None,
                    self.page_size,
                )?;
                let child_ids = self.insert_child_entries(
                    page.entries,
                    line_index,
                    NodeId::Root(line_index),
                    1,
                );

                let root = ExpandedRoot {
                    line_index,
                    kind: cls.kind,
                    value_span: cls.span,
                    children: child_ids,
                    next_cursor: page.next_cursor,
                    remaining_bytes: page.remaining_bytes,
                    visible_descendants: Vec::new(),
                };
                self.expanded_roots.insert(line_index, root);
                self.rebuild_root_descendants(line_index);
                self.rebuild_expanded_index();
                Ok(true)
            }
            NodeId::Child(child_id) => {
                let (root_line, depth, kind, value_span, already_expanded) = {
                    let Some(node) = self.nodes.get(&child_id) else {
                        return Ok(false);
                    };
                    (
                        node.root_line,
                        node.depth,
                        node.kind,
                        node.value_span,
                        node.expanded,
                    )
                };
                if already_expanded || !kind.is_container() {
                    return Ok(false);
                }

                let page = scan_children_page(
                    self.doc.source(),
                    value_span,
                    kind,
                    None,
                    self.page_size,
                )?;
                let child_ids = self.insert_child_entries(
                    page.entries,
                    root_line,
                    NodeId::Child(child_id),
                    depth + 1,
                );

                if let Some(node) = self.nodes.get_mut(&child_id) {
                    node.expanded = true;
                    node.children = child_ids;
                    node.next_cursor = page.next_cursor;
                    node.remaining_bytes = page.remaining_bytes;
                }
                self.rebuild_root_descendants(root_line);
                self.rebuild_expanded_index();
                Ok(true)
            }
        }
    }

    /// Collapses `node_id` and frees all of its materialized descendants.
    ///
    /// Returns `true` if the node transitioned from expanded to collapsed.
    pub fn collapse(&mut self, node_id: NodeId) -> bool {
        match node_id {
            NodeId::Root(line_index) => {
                let Some(root) = self.expanded_roots.remove(&line_index) else {
                    return false;
                };
                self.free_descendants(root.children);
                self.rebuild_expanded_index();
                true
            }
            NodeId::Child(child_id) => {
                let (root_line, children_to_free) = {
                    let Some(node) = self.nodes.get_mut(&child_id) else {
                        return false;
                    };
                    if !node.expanded {
                        return false;
                    }
                    node.expanded = false;
                    node.next_cursor = None;
                    node.remaining_bytes = 0;
                    (node.root_line, std::mem::take(&mut node.children))
                };
                self.free_descendants(children_to_free);
                self.rebuild_root_descendants(root_line);
                self.rebuild_expanded_index();
                true
            }
        }
    }

    /// Toggles `node_id` between expanded and collapsed, returning `Ok(true)` if now expanded.
    pub fn toggle(&mut self, node_id: NodeId) -> io::Result<bool> {
        if self.is_expanded(node_id) {
            self.collapse(node_id);
            Ok(false)
        } else {
            self.expand(node_id)
        }
    }

    /// Scans and appends the next page of direct children for an expanded container.
    ///
    /// Returns the number of newly loaded children (`0` if exhausted or not expanded).
    pub fn load_more(&mut self, parent_id: NodeId) -> io::Result<usize> {
        match parent_id {
            NodeId::Root(line_index) => {
                let (kind, value_span, cursor) = {
                    let Some(root) = self.expanded_roots.get(&line_index) else {
                        return Ok(0);
                    };
                    let Some(cursor) = root.next_cursor else {
                        return Ok(0);
                    };
                    (root.kind, root.value_span, cursor)
                };

                let page = scan_children_page(
                    self.doc.source(),
                    value_span,
                    kind,
                    Some(cursor),
                    self.page_size,
                )?;
                let added = page.entries.len();
                let new_ids = self.insert_child_entries(
                    page.entries,
                    line_index,
                    NodeId::Root(line_index),
                    1,
                );

                if let Some(root) = self.expanded_roots.get_mut(&line_index) {
                    root.children.extend(new_ids);
                    root.next_cursor = page.next_cursor;
                    root.remaining_bytes = page.remaining_bytes;
                }
                self.rebuild_root_descendants(line_index);
                self.rebuild_expanded_index();
                Ok(added)
            }
            NodeId::Child(child_id) => {
                let (root_line, depth, kind, value_span, cursor) = {
                    let Some(node) = self.nodes.get(&child_id) else {
                        return Ok(0);
                    };
                    if !node.expanded {
                        return Ok(0);
                    }
                    let Some(cursor) = node.next_cursor else {
                        return Ok(0);
                    };
                    (
                        node.root_line,
                        node.depth,
                        node.kind,
                        node.value_span,
                        cursor,
                    )
                };

                let page = scan_children_page(
                    self.doc.source(),
                    value_span,
                    kind,
                    Some(cursor),
                    self.page_size,
                )?;
                let added = page.entries.len();
                let new_ids = self.insert_child_entries(
                    page.entries,
                    root_line,
                    NodeId::Child(child_id),
                    depth + 1,
                );

                if let Some(node) = self.nodes.get_mut(&child_id) {
                    node.children.extend(new_ids);
                    node.next_cursor = page.next_cursor;
                    node.remaining_bytes = page.remaining_bytes;
                }
                self.rebuild_root_descendants(root_line);
                self.rebuild_expanded_index();
                Ok(added)
            }
        }
    }

    /// Collapses every expanded node and frees all materialized children.
    pub fn collapse_all(&mut self) {
        self.expanded_roots.clear();
        self.nodes.clear();
        self.expanded_index.clear();
        self.total_descendants = 0;
    }

    /// Returns `(NodeKind, ByteSpan)` for any valid `node_id`.
    pub fn node_span(&self, node_id: NodeId) -> Option<(NodeKind, ByteSpan)> {
        match node_id {
            NodeId::Root(line_index) => {
                if let Some(root) = self.expanded_roots.get(&line_index) {
                    return Some((root.kind, root.value_span));
                }
                let raw = self.doc.line_span(line_index)?;
                let cls = classify_value(self.doc.source(), raw).ok()?;
                Some((cls.kind, cls.span))
            }
            NodeId::Child(id) => self.nodes.get(&id).map(|n| (n.kind, n.value_span)),
        }
    }

    /// Returns the path of keys/indices from the top-level root down to `node_id`.
    /// Empty for `NodeId::Root(_)`.
    pub fn node_path(&self, node_id: NodeId) -> Vec<ChildKey> {
        let mut path = Vec::new();
        let mut cur = node_id;
        while let NodeId::Child(id) = cur {
            let Some(node) = self.nodes.get(&id) else {
                break;
            };
            path.push(node.key.clone());
            cur = node.parent_id;
        }
        path.reverse();
        path
    }

    /// Generates a bounded single-line preview for a [`VisibleRow`].
    pub fn row_preview(
        &self,
        row: &VisibleRow,
        mode: ReadMode,
        max_chars: usize,
    ) -> io::Result<PreviewText> {
        match &row.kind {
            RowKind::Node {
                kind, value_span, ..
            } => inline_preview(self.doc.source(), *value_span, *kind, mode, max_chars),
            RowKind::LoadMore {
                loaded_count,
                remaining_bytes,
                ..
            } => {
                let text = format!(
                    "Load more... ({loaded_count} loaded, ~{remaining_bytes} bytes remaining)"
                );
                Ok(PreviewText {
                    text,
                    truncated: false,
                    total_bytes: *remaining_bytes,
                })
            }
        }
    }

    fn insert_child_entries(
        &mut self,
        entries: Vec<ChildEntry>,
        root_line: usize,
        parent_id: NodeId,
        depth: usize,
    ) -> Vec<u64> {
        let mut ids = Vec::with_capacity(entries.len());
        for entry in entries {
            let id = self.next_child_id;
            self.next_child_id += 1;
            self.nodes.insert(
                id,
                ChildNode {
                    id,
                    root_line,
                    parent_id,
                    depth,
                    key: entry.key,
                    kind: entry.kind,
                    value_span: entry.value_span,
                    error: entry.error,
                    expanded: false,
                    children: Vec::new(),
                    next_cursor: None,
                    remaining_bytes: 0,
                },
            );
            ids.push(id);
        }
        ids
    }

    fn free_descendants(&mut self, mut stack: Vec<u64>) {
        while let Some(id) = stack.pop() {
            if let Some(node) = self.nodes.remove(&id) {
                stack.extend(node.children);
            }
        }
    }

    /// Rebuilds the flattened DFS descendant projection for a single expanded root.
    fn rebuild_root_descendants(&mut self, line_index: usize) {
        let Some(root) = self.expanded_roots.get(&line_index) else {
            return;
        };

        enum Frame {
            Node(u64),
            LoadMore {
                parent_id: NodeId,
                depth: usize,
                loaded_count: usize,
                remaining_bytes: u64,
            },
        }

        let mut out = Vec::new();
        let mut stack: Vec<Frame> = Vec::new();

        if root.next_cursor.is_some() {
            stack.push(Frame::LoadMore {
                parent_id: NodeId::Root(line_index),
                depth: 1,
                loaded_count: root.children.len(),
                remaining_bytes: root.remaining_bytes,
            });
        }
        for &cid in root.children.iter().rev() {
            stack.push(Frame::Node(cid));
        }

        while let Some(frame) = stack.pop() {
            match frame {
                Frame::Node(cid) => {
                    out.push(DescendantRow::Child(cid));
                    if let Some(node) = self.nodes.get(&cid) {
                        if node.expanded {
                            if node.next_cursor.is_some() {
                                stack.push(Frame::LoadMore {
                                    parent_id: NodeId::Child(cid),
                                    depth: node.depth + 1,
                                    loaded_count: node.children.len(),
                                    remaining_bytes: node.remaining_bytes,
                                });
                            }
                            for &grandchild in node.children.iter().rev() {
                                stack.push(Frame::Node(grandchild));
                            }
                        }
                    }
                }
                Frame::LoadMore {
                    parent_id,
                    depth,
                    loaded_count,
                    remaining_bytes,
                } => {
                    out.push(DescendantRow::LoadMore {
                        parent_id,
                        depth,
                        loaded_count,
                        remaining_bytes,
                    });
                }
            }
        }

        if let Some(root) = self.expanded_roots.get_mut(&line_index) {
            root.visible_descendants = out;
        }
    }

    fn rebuild_expanded_index(&mut self) {
        self.expanded_index.clear();
        let mut prefix = 0usize;
        for (&line_index, root) in &self.expanded_roots {
            let desc_count = root.visible_descendants.len();
            let root_row = line_index + prefix;
            self.expanded_index.push(ExpandedRootIndex {
                line_index,
                root_row,
                descendant_count: desc_count,
                prefix_descendants_before: prefix,
            });
            prefix += desc_count;
        }
        self.total_descendants = prefix;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::jsonl::DocumentMode;
    use crate::json::source::ByteSource;

    #[test]
    fn sparse_projection_and_jump_to_line() {
        let mut raw = String::new();
        for i in 0..10 {
            raw.push_str(&format!("{{\"id\": {i}, \"nested\": {{\"x\": {i}}}}}\n"));
        }
        let doc = JsonDocument::open_sync(ByteSource::from_vec(raw.into_bytes()), DocumentMode::Jsonl)
            .unwrap();
        let mut tree = LazyJsonTree::new(doc);

        assert_eq!(tree.visible_count(), 10);
        assert_eq!(tree.materialized_child_count(), 0);
        assert_eq!(tree.row_index_for_line(5), Some(5));

        // Expand line 2 -> adds 2 direct children (`id`, `nested`), does NOT scan `nested`'s children!
        assert!(tree.expand(NodeId::Root(2)).unwrap());
        assert_eq!(tree.visible_count(), 12);
        assert_eq!(tree.materialized_child_count(), 2);
        assert_eq!(tree.row_index_for_line(2), Some(2));
        assert_eq!(tree.row_index_for_line(3), Some(5));
        assert_eq!(tree.row_index_for_line(9), Some(11));

        // Row 4 should be child `"nested"` of Root(2).
        let row4 = tree.visible_row(4).unwrap();
        assert_eq!(row4.depth, 1);
        let RowKind::Node {
            node_id: nested_id,
            key,
            kind,
            ..
        } = row4.kind
        else {
            panic!("expected node");
        };
        assert_eq!(kind, NodeKind::Object);
        assert_eq!(key.unwrap().display_label(), "nested");

        // Expand `nested` -> adds 1 grandchild (`x`) at depth 2.
        assert!(tree.expand(nested_id).unwrap());
        assert_eq!(tree.visible_count(), 13);
        assert_eq!(tree.materialized_child_count(), 3);
        assert_eq!(tree.row_index_for_line(3), Some(6));

        // Verify breadcrumb path.
        let row5 = tree.visible_row(5).unwrap();
        assert_eq!(row5.depth, 2);
        let RowKind::Node { node_id: x_id, .. } = row5.kind else {
            panic!("expected node");
        };
        let path: Vec<String> = tree
            .node_path(x_id)
            .iter()
            .map(|k| k.display_label().into_owned())
            .collect();
        assert_eq!(path, vec!["nested", "x"]);

        // Collapse Root(2) -> frees ALL 3 descendant nodes cleanly!
        assert!(tree.collapse(NodeId::Root(2)));
        assert_eq!(tree.visible_count(), 10);
        assert_eq!(tree.materialized_child_count(), 0);
        assert_eq!(tree.row_index_for_line(3), Some(3));
    }

    #[test]
    fn pagination_load_more_row_works() {
        let items: Vec<String> = (0..550).map(|i| i.to_string()).collect();
        let json = format!("[{}]", items.join(","));
        let doc = JsonDocument::open_sync(
            ByteSource::from_vec(json.into_bytes()),
            DocumentMode::SingleJson,
        )
        .unwrap();
        let mut tree = LazyJsonTree::with_page_size(doc, 200);

        assert!(tree.expand(NodeId::Root(0)).unwrap());
        // 1 root + 200 children + 1 LoadMore row = 202.
        assert_eq!(tree.visible_count(), 202);
        assert_eq!(tree.materialized_child_count(), 200);
        let load_more_row = tree.visible_row(201).unwrap();
        assert!(matches!(
            load_more_row.kind,
            RowKind::LoadMore {
                parent_id: NodeId::Root(0),
                loaded_count: 200,
                ..
            }
        ));

        assert_eq!(tree.load_more(NodeId::Root(0)).unwrap(), 200);
        assert_eq!(tree.visible_count(), 402);
        assert_eq!(tree.materialized_child_count(), 400);

        assert_eq!(tree.load_more(NodeId::Root(0)).unwrap(), 150);
        // No more LoadMore row once exhausted!
        assert_eq!(tree.visible_count(), 551);
        assert_eq!(tree.materialized_child_count(), 550);
        assert_eq!(tree.load_more(NodeId::Root(0)).unwrap(), 0);
    }
}
