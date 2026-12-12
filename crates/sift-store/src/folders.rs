//! The Store-owned folder index.
//!
//! File lists are a read model, not a scan by-product: views ask this index for
//! a listing, and a miss returns `Missing` instead of touching the filesystem.
//! The I/O side (fetch queue) fills the index and publishes a revision; every
//! consumer can subscribe and refresh from the same snapshot.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::folder_db::{FolderDb, NodeRow, SizeRow};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::io::{Read, Write};

use serde::{Deserialize, Serialize};

/// How long a complete listing is considered fresh.
pub const LISTING_TTL_MS: i64 = 5 * 60 * 1000;
/// Folder totals are more expensive to obtain than a listing and are reused
/// longer; a visible stale value is returned immediately while a refresh runs.
pub const SIZE_TTL_MS: i64 = 30 * 60 * 1000;

/// Bound the read model; evict the least recently fetched folder.
const MAX_LISTINGS: usize = 4096;

/// Bound each tree cache once the index is spilled to SQLite; a browse path
/// (children + node + size per level) stays fully resident, and a full volume
/// costs only a few MiB instead of ~2.9 GiB.
const SPILL_CACHE_CAP: usize = 4096;

/// macOS exposes the data volume inside the system volume tree. It is a
/// separate volume and must not be folded into /System or /System/Volumes
/// totals; it is measured independently when opened directly.
pub fn is_special_volume(path: &str) -> bool {
    path.trim_end_matches('/') == "/System/Volumes/Data"
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    /// File size; directories are 0 here and sized by the size index.
    pub size: u64,
    pub modified_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ListingState {
    /// Fetched within the TTL.
    Fresh,
    /// Known but older than the TTL; still useful to render while refreshing.
    Stale,
    /// Never fetched (or invalidated): the caller should enqueue a fetch.
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListingView {
    pub path: String,
    pub resolved: String,
    pub entries: Vec<FolderEntry>,
    pub state: ListingState,
    pub revision: u64,
}

/// One directory announced by the scan engine. Scan ingestion feeds these
/// into the same tree as listing-derived nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanNode {
    pub path: String,
    pub parent: Option<String>,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub exact: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeView {
    pub path: String,
    pub name: String,
    pub parent: Option<String>,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub exact: bool,
    pub purpose: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NodeRecord {
    parent: Option<String>,
    is_dir: bool,
    purpose: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderChange {
    pub revision: u64,
    pub path: String,
    pub resolved: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FolderListing {
    resolved: String,
    entries: Vec<FolderEntry>,
    at_ms: i64,
    /// Monotonic insertion counter for O(log n) LRU eviction.
    tick: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SizeRecord {
    size: u64,
    exact: bool,
    /// True only when a Store size task recursively measured this path. Scan
    /// sizes are useful immediately but must be verified before they suppress
    /// a background measurement (a permission-limited scan can under-count).
    verified: bool,
    at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SizeView {
    pub path: String,
    pub size: Option<u64>,
    pub exact: bool,
    pub verified: bool,
    pub state: ListingState,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SizeChange {
    pub revision: u64,
    pub path: String,
    pub size: u64,
    pub exact: bool,
}

/// One directory whose stored total differs from the sum of its direct
/// children, or whose listing disagrees with the tree edges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SizeMismatch {
    pub path: String,
    pub stored: Option<u64>,
    pub child_sum: u64,
    pub children: usize,
    pub missing_child_sizes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TreeValidation {
    pub directories: usize,
    pub listing_mismatches: usize,
    pub size_mismatches: Vec<SizeMismatch>,
}

impl TreeValidation {
    pub fn is_consistent(&self) -> bool {
        self.listing_mismatches == 0 && self.size_mismatches.is_empty()
    }
}

/// The memory side of the tree: the full maps during a scan, or a bounded
/// LRU cache once the index has been spilled to SQLite.
#[derive(Debug)]
struct TreeState {
    nodes: HashMap<String, NodeRecord>,
    sizes: HashMap<String, SizeRecord>,
    children: HashMap<String, HashSet<String>>,
    /// Insertion ticks (spilled mode only), one map per cache: each put stamps
    /// the key and pushes (tick, key) onto that cache's eviction heap. A
    /// cache's ticks must be private to it — a key lives in several caches at
    /// once (a directory is a node, a size and a children entry), and a shared
    /// ticks map would let another cache's newer stamp invalidate this
    /// cache's heap entries. Eviction pops the oldest stamp and skips stale
    /// heap entries (a re-inserted key carries a newer tick), so it is O(log n)
    /// per insert instead of a full scan — a full-volume scan inserts millions
    /// of entries.
    node_ticks: HashMap<String, u64>,
    size_ticks: HashMap<String, u64>,
    children_ticks: HashMap<String, u64>,
    clock: u64,
    /// `usize::MAX` in memory mode (never evicts); [`SPILL_CACHE_CAP`] after
    /// the spill (bounded cache, first-in first-out).
    cap: usize,
    node_heap: BinaryHeap<Reverse<(u64, String)>>,
    size_heap: BinaryHeap<Reverse<(u64, String)>>,
    children_heap: BinaryHeap<Reverse<(u64, String)>>,
}

/// Which of the three caches to evict from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MapKind {
    Nodes,
    Sizes,
    Children,
}

/// The SQLite backing for a spilled index, plus the spill state machine.
#[derive(Debug)]
struct Spill {
    db: Mutex<Option<FolderDb>>,
    /// True once the dump has completed and reads are served from SQLite.
    spilled: AtomicBool,
    /// True while the background dump is running.
    draining: AtomicBool,
    /// Write barrier: tree writes block while the dump runs so the chunked
    /// iteration sees a stable tree. Reads are unaffected.
    gate: Mutex<()>,
}

/// Writes waiting to be flushed to the runtime index. The scan hot path
/// produces one small write per directory; batching them before the flush
/// keeps the blocking round trips (and the recycle channel wake-ups) at one
/// per few thousand rows instead of one per row.
#[derive(Default, Debug)]
struct PendingWrites {
    nodes: Vec<NodeRow>,
    sizes: Vec<SizeRow>,
}

/// Flush the pending buffer once it holds this many rows.
const PENDING_FLUSH_ROWS: usize = 4096;

/// In-memory, Store-owned folder read model.
///
/// During a scan the whole tree lives in HashMaps (the scan hot path). Once
/// the scan and analysis finish, [`FolderIndex::spill`] dumps the maps to a
/// SQLite runtime index ([`crate::folder_db`]) on a background thread and
/// swaps this side to bounded LRU caches, so a full-volume index (≈2.9 GiB
/// extrapolated) drops to a few MiB of resident cache while browsing reads
/// stay hot.
#[derive(Debug)]
pub struct FolderIndex {
    listings: Mutex<HashMap<String, FolderListing>>,
    /// Min-heap of (tick, path) in insertion order; stale entries (a path
    /// re-listed or dropped) are skipped lazily during eviction, so the LRU
    /// eviction is O(log n) instead of a full scan of every listing.
    evict_heap: Mutex<BinaryHeap<Reverse<(u64, String)>>>,
    evict_clock: AtomicU64,
    tree: Arc<Mutex<TreeState>>,
    spill: Arc<Spill>,
    pending: Mutex<PendingWrites>,
    revision: AtomicU64,
    size_revision: AtomicU64,
    subscribers: Mutex<Vec<Sender<FolderChange>>>,
    size_subscribers: Mutex<Vec<Sender<SizeChange>>>,
    snapshot_dirty: AtomicBool,
    last_snapshot_ms: AtomicU64,
}

impl Default for FolderIndex {
    fn default() -> Self {
        Self {
            listings: Mutex::new(HashMap::new()),
            evict_heap: Mutex::new(BinaryHeap::new()),
            evict_clock: AtomicU64::new(0),
            tree: Arc::new(Mutex::new(TreeState {
                nodes: HashMap::new(),
                sizes: HashMap::new(),
                children: HashMap::new(),
                node_ticks: HashMap::new(),
                size_ticks: HashMap::new(),
                children_ticks: HashMap::new(),
                clock: 0,
                cap: usize::MAX,
                node_heap: BinaryHeap::new(),
                size_heap: BinaryHeap::new(),
                children_heap: BinaryHeap::new(),
            })),
            spill: Arc::new(Spill {
                db: Mutex::new(None),
                spilled: AtomicBool::new(false),
                draining: AtomicBool::new(false),
                gate: Mutex::new(()),
            }),
            pending: Mutex::new(PendingWrites::default()),
            revision: AtomicU64::new(0),
            size_revision: AtomicU64::new(0),
            subscribers: Mutex::new(Vec::new()),
            size_subscribers: Mutex::new(Vec::new()),
            snapshot_dirty: AtomicBool::new(false),
            last_snapshot_ms: AtomicU64::new(0),
        }
    }
}

impl FolderIndex {
    /// Read the current view. Never performs I/O.
    pub fn list(&self, requested: &str) -> ListingView {
        let revision = self.revision.load(Ordering::Acquire);
        let listing = self.listings.lock().unwrap().get(requested).cloned();
        match listing {
            None => ListingView {
                path: requested.to_string(),
                resolved: requested.to_string(),
                entries: Vec::new(),
                state: ListingState::Missing,
                revision,
            },
            Some(listing) => {
                let state = if now_ms() - listing.at_ms <= LISTING_TTL_MS {
                    ListingState::Fresh
                } else {
                    ListingState::Stale
                };
                ListingView {
                    path: requested.to_string(),
                    resolved: listing.resolved,
                    entries: listing.entries,
                    state,
                    revision,
                }
            }
        }
    }

    /// Apply a completed OS read and publish the new revision.
    pub fn apply(
        &self,
        requested: &str,
        resolved: &str,
        entries: Vec<FolderEntry>,
    ) -> FolderChange {
        {
            let mut listings = self.listings.lock().unwrap();
            let mut evict_heap = self.evict_heap.lock().unwrap();
            if !listings.contains_key(requested) && listings.len() >= MAX_LISTINGS {
                // Pop the oldest entry, skipping stale heap records (a path
                // that was re-listed or dropped since). Amortized O(log n).
                while let Some(Reverse((tick, path))) = evict_heap.peek() {
                    let (tick, path) = (*tick, path.clone());
                    evict_heap.pop();
                    if listings
                        .get(&path)
                        .map(|listing| listing.tick == tick)
                        .unwrap_or(false)
                    {
                        listings.remove(&path);
                        break;
                    }
                }
            }
            let tick = self.evict_clock.fetch_add(1, Ordering::Relaxed) + 1;
            listings.insert(
                requested.to_string(),
                FolderListing {
                    resolved: resolved.to_string(),
                    entries: entries.clone(),
                    at_ms: now_ms(),
                    tick,
                },
            );
            evict_heap.push(Reverse((tick, requested.to_string())));
        }
        // The tree writes below are gated so a concurrent spill dump sees a
        // stable tree; listing writes above are memory-only and ungated.
        let _gate = self.spill.gate.lock().unwrap();
        self.register_listing(requested, &entries);
        self.snapshot_dirty.store(true, Ordering::Relaxed);
        // A parent's total comes from its own measurement (the engine or a
        // size task) and includes direct files; the derived sum of direct
        // children only fills missing or derived values, never replacing a
        // measured one, so a scan's authoritative totals are kept.
        let records = self.get_children_records(requested);
        let child_paths: Vec<String> = records.iter().map(|(path, _)| path.clone()).collect();
        // Sizes are read from the resident cache only: the scan hot path
        // calls apply() once per directory, and a child that was measured
        // long ago is already reflected in the parent's own measured total
        // (or is healed by recompute_all_sizes at scan end). A DB round trip
        // per listing would multiply into millions of queries on a full scan.
        let sizes = self.sizes_lru_only(&child_paths);
        let known = sizes
            .iter()
            .filter(|(child, _)| !is_special_volume(child))
            .map(|(_, record)| record.size)
            .sum::<u64>();
        let has_known = sizes.iter().any(|(child, _)| !is_special_volume(child));
        if has_known {
            self.apply_derived_size_inner(requested, known);
        }
        let revision = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        let change = FolderChange {
            revision,
            path: requested.to_string(),
            resolved: resolved.to_string(),
        };
        let mut subscribers = self.subscribers.lock().unwrap();
        subscribers.retain(|sender| sender.send(change.clone()).is_ok());
        change
    }

    fn register_listing(&self, requested: &str, entries: &[FolderEntry]) {
        let parent = std::path::Path::new(requested)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(|parent| parent.to_string_lossy().into_owned());
        // One batched write for the folder and its directory children. The
        // scan hot path calls apply() once per directory, so per-entry
        // lookups (and per-row messages) would otherwise multiply into
        // millions of SQLite round trips.
        let mut rows: Vec<NodeRow> = Vec::with_capacity(entries.len() + 1);
        rows.push(NodeRow {
            path: requested.to_string(),
            parent,
            is_dir: true,
            purpose: None,
        });
        // Only directories join the tree: file entries live in the listing
        // cache alone, so a full-volume scan does not grow `nodes`/`children`
        // by millions of file records. File sizes are reported by their parent
        // directory's recursive measurement, not by the size index.
        let mut set = HashSet::with_capacity(entries.len());
        for entry in entries.iter().filter(|entry| entry.is_dir) {
            rows.push(NodeRow {
                path: entry.path.clone(),
                parent: Some(requested.to_string()),
                is_dir: entry.is_dir,
                purpose: None,
            });
            set.insert(entry.path.clone());
        }
        self.put_node_rows(rows);
        self.put_children(requested, set);
    }

    /// Apply directories discovered/sized by the scan engine. This is the
    /// write path that makes the Store, not the scan tree, the shared result.
    pub fn apply_scan_nodes(&self, nodes: &[ScanNode]) {
        if nodes.is_empty() {
            return;
        }
        let _gate = self.spill.gate.lock().unwrap();
        // One batched node write. Scan nodes are freshly discovered
        // directories: no existing record needs preserving (purposes are set
        // by later analysis), so a direct upsert matches the in-memory
        // `or_insert` outcome for every practical case.
        let rows: Vec<NodeRow> = nodes
            .iter()
            .map(|node| NodeRow {
                path: node.path.clone(),
                parent: node.parent.clone(),
                is_dir: node.is_dir,
                purpose: None,
            })
            .collect();
        self.put_node_rows(rows);
        for node in nodes {
            if let Some(parent) = &node.parent {
                self.put_child_edge(parent, &node.path);
            }
        }
        let size_rows: Vec<SizeRow> = nodes
            .iter()
            .filter_map(|node| {
                node.size.map(|size| SizeRow {
                    path: node.path.clone(),
                    size,
                    exact: node.exact,
                    verified: false,
                    at_ms: now_ms(),
                })
            })
            .collect();
        if !size_rows.is_empty() {
            self.put_size_rows(size_rows);
        }
        self.revision.fetch_add(1, Ordering::AcqRel);
        self.size_revision.fetch_add(1, Ordering::AcqRel);
        self.snapshot_dirty.store(true, Ordering::Relaxed);
    }

    /// One node from the Store tree, including its latest known size.
    pub fn node(&self, path: &str) -> Option<NodeView> {
        let node = self.get_node(path)?;
        let size = self.get_size(path);
        Some(NodeView {
            path: path.to_string(),
            name: node_name(path),
            parent: node.parent.clone(),
            is_dir: node.is_dir,
            size: size.as_ref().map(|record| record.size),
            exact: size.map(|record| record.exact).unwrap_or(false),
            purpose: node.purpose.clone(),
        })
    }

    /// Store the user/analysis-provided purpose for a node.
    pub fn set_purpose(&self, path: &str, purpose: Option<String>) -> bool {
        let _gate = self.spill.gate.lock().unwrap();
        let Some(mut node) = self.get_node(path) else {
            return false;
        };
        if node.purpose == purpose {
            return true;
        }
        node.purpose = purpose;
        self.put_node(path, node);
        self.snapshot_dirty.store(true, Ordering::Relaxed);
        true
    }

    /// Direct children recorded for a folder, sorted by name.
    pub fn children(&self, path: &str) -> Vec<NodeView> {
        let records = self.get_children_records(path);
        let child_paths: Vec<String> = records.iter().map(|(path, _)| path.clone()).collect();
        let sizes = self.sizes_for(&child_paths);
        let sizes: HashMap<&str, &SizeRecord> =
            sizes.iter().map(|(path, record)| (path.as_str(), record)).collect();
        let mut out: Vec<NodeView> = records
            .into_iter()
            .map(|(path, node)| NodeView {
                path: path.clone(),
                name: node_name(&path),
                parent: node.parent.clone(),
                is_dir: node.is_dir,
                size: sizes.get(path.as_str()).map(|record| record.size),
                exact: sizes.get(path.as_str()).map(|record| record.exact).unwrap_or(false),
                purpose: node.purpose.clone(),
            })
            .collect();
        out.sort_by_key(|node| node.name.to_lowercase());
        out
    }

    /// Drop a listing so the next read is a miss. The revision is deliberately
    /// unchanged: invalidation is not a content update.
    pub fn invalidate(&self, requested: &str) {
        self.listings.lock().unwrap().remove(requested);
        self.snapshot_dirty.store(true, Ordering::Relaxed);
    }

    /// A path disappeared: drop its listing and size, and publish the removal
    /// as a zero-sized, non-exact record so views can prune immediately.
    pub fn remove_path(&self, requested: &str) {
        let _gate = self.spill.gate.lock().unwrap();
        self.snapshot_dirty.store(true, Ordering::Relaxed);
        self.listings.lock().unwrap().remove(requested);
        if self.is_spilled() {
            self.flush_pending();
            let deleted = self
                .db()
                .map(|db| db.delete_subtree(requested))
                .unwrap_or_default();
            let mut tree = self.tree.lock().unwrap();
            for path in &deleted {
                tree.nodes.remove(path);
                tree.sizes.remove(path);
                tree.children.remove(path);
                tree.node_ticks.remove(path);
                tree.size_ticks.remove(path);
                tree.children_ticks.remove(path);
            }
            if let Some(parent) = parent_of(requested) {
                if let Some(kids) = tree.children.get_mut(&parent) {
                    kids.remove(requested);
                }
            }
            drop(tree);
            let mut listings = self.listings.lock().unwrap();
            for path in &deleted {
                listings.remove(path);
            }
            return;
        }
        let mut stack = vec![requested.to_string()];
        let mut removed = HashSet::new();
        while let Some(path) = stack.pop() {
            if !removed.insert(path.clone()) {
                continue;
            }
            let mut tree = self.tree.lock().unwrap();
            if let Some(children) = tree.children.remove(&path) {
                stack.extend(children);
            }
            tree.nodes.remove(&path);
            tree.sizes.remove(&path);
            self.listings.lock().unwrap().remove(&path);
        }
        if let Some(parent) = parent_of(requested) {
            self.tree
                .lock()
                .unwrap()
                .children
                .entry(parent)
                .or_default()
                .remove(requested);
        }
    }

    pub fn clear(&self) {
        // Wait for an in-flight spill so the wipe is not re-dumped.
        let _gate = self.spill.gate.lock().unwrap();
        self.snapshot_dirty.store(true, Ordering::Relaxed);
        self.listings.lock().unwrap().clear();
        self.evict_heap.lock().unwrap().clear();
        self.pending.lock().unwrap().nodes.clear();
        self.pending.lock().unwrap().sizes.clear();
        let mut tree = self.tree.lock().unwrap();
        tree.nodes.clear();
        tree.sizes.clear();
        tree.children.clear();
        tree.node_ticks.clear();
        tree.size_ticks.clear();
        tree.children_ticks.clear();
        tree.node_heap.clear();
        tree.size_heap.clear();
        tree.children_heap.clear();
        tree.clock = 0;
        drop(tree);
        // The index stays in its current mode: a spilled index clears its
        // SQLite rows (in the background) and keeps serving from SQLite, so a
        // following scan writes through the bounded cache and never
        // re-materializes the full volume in memory.
        if let Some(db) = self.db() {
            db.clear_async();
        }
    }

    /// Read a folder total. Never performs I/O.
    pub fn size(&self, requested: &str) -> SizeView {
        let revision = self.size_revision.load(Ordering::Acquire);
        let record = self.get_size(requested);
        match record {
            None => SizeView {
                path: requested.to_string(),
                size: None,
                exact: false,
                verified: false,
                state: ListingState::Missing,
                revision,
            },
            Some(record) => SizeView {
                path: requested.to_string(),
                size: Some(record.size),
                exact: record.exact,
                verified: record.verified,
                state: if now_ms() - record.at_ms <= SIZE_TTL_MS {
                    ListingState::Fresh
                } else {
                    ListingState::Stale
                },
                revision,
            },
        }
    }

    /// Size views for many paths, in input order. One SQLite IN-list query
    /// serves the misses instead of one SELECT per path.
    pub fn sizes_batch(&self, paths: &[String]) -> Vec<SizeView> {
        let revision = self.size_revision.load(Ordering::Acquire);
        let records = self.sizes_for(paths);
        let by_path: HashMap<&str, &SizeRecord> = records
            .iter()
            .map(|(path, record)| (path.as_str(), record))
            .collect();
        paths
            .iter()
            .map(|path| match by_path.get(path.as_str()) {
                Some(record) => SizeView {
                    path: path.clone(),
                    size: Some(record.size),
                    exact: record.exact,
                    verified: record.verified,
                    state: if now_ms() - record.at_ms <= SIZE_TTL_MS {
                        ListingState::Fresh
                    } else {
                        ListingState::Stale
                    },
                    revision,
                },
                None => SizeView {
                    path: path.clone(),
                    size: None,
                    exact: false,
                    verified: false,
                    state: ListingState::Missing,
                    revision,
                },
            })
            .collect()
    }

    /// Fast path for the scan pump: record the directory's own size without
    /// walking ancestors. A full scan reports every directory, so parent totals
    /// arrive from the engine; this keeps the hot path O(1) per directory.
    pub fn apply_measured_size(&self, path: &str, size: u64, exact: bool) -> SizeChange {
        let _gate = self.spill.gate.lock().unwrap();
        self.put_size(
            path,
            SizeRecord {
                size,
                exact,
                verified: false,
                at_ms: now_ms(),
            },
        );
        let revision = self.size_revision.fetch_add(1, Ordering::AcqRel) + 1;
        let change = SizeChange {
            revision,
            path: path.to_string(),
            size,
            exact,
        };
        let mut subscribers = self.size_subscribers.lock().unwrap();
        subscribers.retain(|sender| sender.send(change.clone()).is_ok());
        self.snapshot_dirty.store(true, Ordering::Relaxed);
        change
    }

    /// A parent total derived from known children. It is useful for display
    /// but is not a recursive measurement, so it must not suppress a size task.
    /// A measured (exact) value is never replaced: it was obtained by a full
    /// walk that includes direct files, which a child-only sum cannot.
    pub fn apply_derived_size(&self, path: &str, size: u64) -> SizeChange {
        let _gate = self.spill.gate.lock().unwrap();
        self.apply_derived_size_inner(path, size)
    }

    fn apply_derived_size_inner(&self, path: &str, size: u64) -> SizeChange {
        let already_measured = self
            .get_size(path)
            .map(|record| record.exact)
            .unwrap_or(false);
        if already_measured {
            let revision = self.size_revision.load(Ordering::Acquire);
            return SizeChange {
                revision,
                path: path.to_string(),
                size,
                exact: false,
            };
        }
        self.put_size(
            path,
            SizeRecord {
                size,
                exact: false,
                verified: false,
                at_ms: now_ms(),
            },
        );
        let revision = self.size_revision.fetch_add(1, Ordering::AcqRel) + 1;
        let change = SizeChange {
            revision,
            path: path.to_string(),
            size,
            exact: false,
        };
        let mut changes = vec![change.clone()];
        changes.extend(self.recompute_size_ancestors(path, revision));
        let mut subscribers = self.size_subscribers.lock().unwrap();
        for change in changes {
            subscribers.retain(|sender| sender.send(change.clone()).is_ok());
        }
        self.snapshot_dirty.store(true, Ordering::Relaxed);
        change
    }

    /// Apply a measured folder total and publish the new revision. Ancestors
    /// are recomputed from their direct children so `/Users` reflects
    /// `/Users/xiaocy` even when only the child was measured.
    pub fn apply_size(&self, path: &str, size: u64, exact: bool) -> SizeChange {
        let _gate = self.spill.gate.lock().unwrap();
        self.put_size(
            path,
            SizeRecord {
                size,
                exact,
                verified: true,
                at_ms: now_ms(),
            },
        );
        let revision = self.size_revision.fetch_add(1, Ordering::AcqRel) + 1;
        let change = SizeChange {
            revision,
            path: path.to_string(),
            size,
            exact,
        };
        let mut changes = vec![change.clone()];
        changes.extend(self.recompute_size_ancestors(path, revision));
        let mut subscribers = self.size_subscribers.lock().unwrap();
        for change in changes {
            subscribers.retain(|sender| sender.send(change.clone()).is_ok());
        }
        self.snapshot_dirty.store(true, Ordering::Relaxed);
        change
    }

    /// Subtract bytes removed by a cleanup from `path` and every ancestor.
    /// Exact/verified flags are kept: the bytes are physically gone, so even a
    /// measured total is decremented. Mirrors the legacy size-tree debit.
    pub fn debit(&self, path: &str, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let _gate = self.spill.gate.lock().unwrap();
        let mut affected: Vec<String> = vec![path.to_string()];
        let mut current = path.to_string();
        for _ in 0..64 {
            let parent = std::path::Path::new(&current)
                .parent()
                .map(|parent| parent.to_string_lossy().into_owned());
            let Some(parent) = parent else {
                break;
            };
            if parent.is_empty() || parent == current {
                break;
            }
            affected.push(parent.clone());
            current = parent;
        }
        let mut rows: Vec<SizeRow> = Vec::new();
        for target in &affected {
            if let Some(mut record) = self.get_size(target) {
                record.size = record.size.saturating_sub(bytes);
                rows.push(SizeRow {
                    path: target.clone(),
                    size: record.size,
                    exact: record.exact,
                    verified: record.verified,
                    at_ms: record.at_ms,
                });
            }
        }
        if rows.is_empty() {
            return;
        }
        let spilled = self.is_spilled();
        {
            let mut tree = self.tree.lock().unwrap();
            for row in &rows {
                let record = SizeRecord {
                    size: row.size,
                    exact: row.exact,
                    verified: row.verified,
                    at_ms: row.at_ms,
                };
                if spilled {
                    evict_if_full(&mut tree, MapKind::Sizes);
                    tree.sizes.insert(row.path.clone(), record);
                    mark_inserted(&mut tree, MapKind::Sizes, &row.path);
                } else {
                    tree.sizes.insert(row.path.clone(), record);
                }
            }
        }
        if spilled {
            if let Some(db) = self.db() {
                db.upsert_sizes(rows);
            }
        }
        self.snapshot_dirty.store(true, Ordering::Relaxed);
    }

    /// Walk upward from a changed child. An exact ancestor already includes
    /// its children and is left untouched; a missing/derived ancestor becomes
    /// the sum of all currently known direct children.
    fn recompute_size_ancestors(&self, path: &str, revision: u64) -> Vec<SizeChange> {
        let mut out = Vec::new();
        let mut current = path.to_string();
        while let Some(parent) = std::path::Path::new(&current)
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned())
        {
            if parent.is_empty() || parent == current {
                break;
            }
            let Some(kids) = self.children_entry(&parent) else {
                break;
            };
            let kid_paths: Vec<String> = kids.iter().map(|(path, _)| path.clone()).collect();
            let sizes = self.sizes_for(&kid_paths);
            let total: u64 = sizes
                .iter()
                .filter(|(child, _)| !is_special_volume(child))
                .map(|(_, record)| record.size)
                .sum();
            // A measured ancestor already includes its direct files and is
            // left untouched; only missing/derived ancestors become the sum
            // of the currently known direct children. Written immediately so
            // the next ancestor's sum sees this value (as the legacy
            // in-place size map did).
            let replace = self
                .get_size(&parent)
                .map(|record| !record.exact)
                .unwrap_or(true);
            if replace {
                self.put_size(
                    &parent,
                    SizeRecord {
                        size: total,
                        exact: false,
                        verified: false,
                        at_ms: now_ms(),
                    },
                );
                out.push(SizeChange {
                    revision,
                    path: parent.clone(),
                    size: total,
                    exact: false,
                });
            }
            current = parent;
        }
        out
    }

    /// Rebuild every directory total from its direct children. Called after a
    /// scan ingest so a full scan's exact parent numbers cannot disagree with
    /// the child rows; the UI wants parent = sum(children), not a mixed source.
    pub fn recompute_all_sizes(&self) -> usize {
        let _gate = self.spill.gate.lock().unwrap();
        if self.is_spilled() {
            return self.recompute_all_sizes_spilled();
        }
        self.recompute_all_sizes_memory()
    }

    fn recompute_all_sizes_memory(&self) -> usize {
        let (children, sizes) = {
            let tree = self.tree.lock().unwrap();
            (tree.children.clone(), tree.sizes.clone())
        };
        let mut parents: Vec<(usize, String)> = children
            .keys()
            .map(|path| (path.matches('/').count(), path.clone()))
            .collect();
        parents.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        let mut changes: Vec<String> = Vec::new();
        let mut updates: HashMap<String, SizeRecord> = HashMap::new();
        for (_, parent) in parents {
            let Some(kids) = children.get(&parent) else {
                continue;
            };
            if !kids
                .iter()
                .any(|child| !is_special_volume(child) && sizes.contains_key(child))
            {
                continue;
            }
            let total: u64 = kids
                .iter()
                .filter(|child| !is_special_volume(child))
                .filter_map(|child| sizes.get(child).map(|record| record.size))
                .sum();
            // Measured totals are authoritative (they include direct files);
            // only missing or derived parents are rebuilt from children.
            let replace = sizes
                .get(&parent)
                .map(|record| !record.exact)
                .unwrap_or(true);
            if !replace {
                continue;
            }
            let changed = sizes
                .get(&parent)
                .map(|record| record.size != total)
                .unwrap_or(true);
            if !changed {
                continue;
            }
            updates.insert(
                parent.clone(),
                SizeRecord {
                    size: total,
                    exact: false,
                    verified: false,
                    at_ms: now_ms(),
                },
            );
            changes.push(parent);
        }
        if !updates.is_empty() {
            let mut tree = self.tree.lock().unwrap();
            for (path, record) in &updates {
                tree.sizes.insert(path.clone(), record.clone());
            }
        }
        if !changes.is_empty() {
            let revision = self.size_revision.fetch_add(1, Ordering::AcqRel) + 1;
            let mut subscribers = self.size_subscribers.lock().unwrap();
            for path in &changes {
                let size = updates.get(path).map(|record| record.size).unwrap_or(0);
                subscribers.retain(|sender| {
                    sender
                        .send(SizeChange {
                            revision,
                            path: path.clone(),
                            size,
                            exact: false,
                        })
                        .is_ok()
                });
            }
            self.snapshot_dirty.store(true, Ordering::Relaxed);
        }
        changes.len()
    }

    /// Spilled form of [`recompute_all_sizes`]: one SQL pass over the store
    /// (no per-parent round trips), then the changed totals are written back
    /// to the cache and published.
    fn recompute_all_sizes_spilled(&self) -> usize {
        self.flush_pending();
        let Some(db) = self.db() else {
            return 0;
        };
        let changed = db.recompute_derived();
        if changed.is_empty() {
            return 0;
        }
        {
            let mut tree = self.tree.lock().unwrap();
            for (path, size) in &changed {
                if tree.sizes.contains_key(path) {
                    tree.sizes.insert(
                        path.clone(),
                        SizeRecord {
                            size: *size,
                            exact: false,
                            verified: false,
                            at_ms: now_ms(),
                        },
                    );
                }
            }
        }
        let revision = self.size_revision.fetch_add(1, Ordering::AcqRel) + 1;
        let mut subscribers = self.size_subscribers.lock().unwrap();
        for (path, size) in &changed {
            subscribers.retain(|sender| {
                sender
                    .send(SizeChange {
                        revision,
                        path: path.clone(),
                        size: *size,
                        exact: false,
                    })
                    .is_ok()
            });
        }
        self.snapshot_dirty.store(true, Ordering::Relaxed);
        changed.len()
    }

    /// Audit the read model against its own tree edges. This is deliberately
    /// read-only; use `recompute_all_sizes` to heal size mismatches.
    pub fn validate(&self) -> TreeValidation {
        if self.is_spilled() {
            self.flush_pending();
            let Some(db) = self.db() else {
                return TreeValidation {
                    directories: 0,
                    listing_mismatches: 0,
                    size_mismatches: Vec::new(),
                };
            };
            let edges = db.all_edges();
            let sizes = db.all_sizes();
            let mut children: HashMap<String, HashSet<String>> = HashMap::new();
            for (path, parent) in &edges {
                if let Some(parent) = parent {
                    children.entry(parent.clone()).or_default().insert(path.clone());
                }
            }
            let mut sizes_map: HashMap<String, SizeRecord> = HashMap::new();
            for (path, row) in sizes {
                sizes_map.insert(
                    path,
                    SizeRecord {
                        size: row.size,
                        exact: row.exact,
                        verified: row.verified,
                        at_ms: row.at_ms,
                    },
                );
            }
            let listings = self.listings.lock().unwrap().clone();
            return self.audit(&children, &listings, &sizes_map);
        }
        let (children, listings, sizes) = {
            let tree = self.tree.lock().unwrap();
            (
                tree.children.clone(),
                self.listings.lock().unwrap().clone(),
                tree.sizes.clone(),
            )
        };
        self.audit(&children, &listings, &sizes)
    }

    /// The audit shared by both modes: listing/edge consistency and parent
    /// totals vs. the sum of their direct children.
    fn audit(
        &self,
        children: &HashMap<String, HashSet<String>>,
        listings: &HashMap<String, FolderListing>,
        sizes: &HashMap<String, SizeRecord>,
    ) -> TreeValidation {
        let mut report = TreeValidation {
            directories: children.len(),
            listing_mismatches: 0,
            size_mismatches: Vec::new(),
        };
        for (parent, kids) in children {
            if let Some(listing) = listings.get(parent) {
                // Files live in listings only, never in the tree edges.
                let listed: HashSet<&str> = listing
                    .entries
                    .iter()
                    .filter(|entry| entry.is_dir)
                    .map(|entry| entry.path.as_str())
                    .collect();
                let child_set: HashSet<&str> = kids.iter().map(String::as_str).collect();
                if listed != child_set {
                    report.listing_mismatches += 1;
                }
            }
            let mut child_sum = 0u64;
            let mut missing = 0usize;
            for child in kids {
                if is_special_volume(child) {
                    continue;
                }
                match sizes.get(child) {
                    Some(record) => child_sum = child_sum.saturating_add(record.size),
                    None => missing += 1,
                }
            }
            let stored = sizes.get(parent).map(|record| record.size);
            // A measured total legitimately exceeds the child-directory sum
            // (it includes direct files); only real anomalies are flagged: a
            // child without a size, an under-count, or a parent with sized
            // children but no total of its own.
            let anomaly = missing > 0
                || stored.map(|value| value < child_sum).unwrap_or(false)
                || (stored.is_none() && child_sum > 0);
            if anomaly {
                report.size_mismatches.push(SizeMismatch {
                    path: parent.clone(),
                    stored,
                    child_sum,
                    children: kids.len(),
                    missing_child_sizes: missing,
                });
            }
        }
        report
    }

    pub fn subscribe_sizes(&self) -> Receiver<SizeChange> {
        let (sender, receiver) = channel();
        self.size_subscribers.lock().unwrap().push(sender);
        receiver
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn subscribe(&self) -> Receiver<FolderChange> {
        let (sender, receiver) = channel();
        self.subscribers.lock().unwrap().push(sender);
        receiver
    }

    // ---- spill ------------------------------------------------------------

    /// Whether the index is currently served from the SQLite runtime index
    /// (spilled) rather than the full in-memory maps.
    pub fn is_spilled(&self) -> bool {
        self.spill.spilled.load(Ordering::Relaxed)
    }

    /// Dump the in-memory tree to the SQLite runtime index at `db_path` and,
    /// once the dump completes on a background thread, swap the memory side
    /// to bounded LRU caches. Returns immediately; the swap happens in the
    /// background. Tree writes block while the dump runs (bounded: a full
    /// volume dumps in seconds), reads keep working from memory. Idempotent:
    /// a second call while already spilled or draining is a no-op.
    pub fn spill(&self, db_path: &std::path::Path) -> Result<(), String> {
        if self.is_spilled() {
            return Ok(());
        }
        if self.spill.draining.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        // Reuse an existing handle (a previous spill or clear) or open fresh.
        let db = match self.db() {
            Some(db) => db,
            None => match FolderDb::open(db_path) {
                Ok(db) => {
                    *self.spill.db.lock().unwrap() = Some(db.clone());
                    db
                }
                Err(err) => {
                    self.spill.draining.store(false, Ordering::SeqCst);
                    return Err(format!("folder index spill open: {err}"));
                }
            },
        };
        let tree = Arc::clone(&self.tree);
        let spill = Arc::clone(&self.spill);
        match std::thread::Builder::new()
            .name("sift-folders-spill".into())
            .spawn(move || drain_and_swap(&tree, &spill, &db))
        {
            Ok(_) => Ok(()),
            Err(err) => {
                self.spill.draining.store(false, Ordering::SeqCst);
                Err(format!("folder index spill thread: {err}"))
            }
        }
    }

    /// Serve reads directly from an existing complete runtime index (startup
    /// path): the maps become empty LRU caches and every read goes to SQLite.
    pub fn enable_spilled(&self, db: FolderDb) {
        if self.is_spilled() {
            return;
        }
        *self.spill.db.lock().unwrap() = Some(db);
        let mut tree = self.tree.lock().unwrap();
        tree.nodes.clear();
        tree.sizes.clear();
        tree.children.clear();
        tree.node_ticks.clear();
        tree.size_ticks.clear();
        tree.children_ticks.clear();
        tree.node_heap.clear();
        tree.size_heap.clear();
        tree.children_heap.clear();
        tree.clock = 0;
        tree.cap = SPILL_CACHE_CAP;
        self.spill.spilled.store(true, Ordering::Relaxed);
    }

    fn db(&self) -> Option<FolderDb> {
        self.spill.db.lock().unwrap().clone()
    }

    // ---- tree access helpers ----------------------------------------------

    /// All tree reads and writes go through these helpers so the index
    /// behaves identically in memory mode (full maps) and spilled mode
    /// (bounded LRU + SQLite). None of them take the drain gate; the public
    /// write methods do.
    fn get_node(&self, path: &str) -> Option<NodeRecord> {
        let tree = self.tree.lock().unwrap();
        if !self.spill.spilled.load(Ordering::Relaxed) {
            return tree.nodes.get(path).cloned();
        }
        if let Some(node) = tree.nodes.get(path).cloned() {
            return Some(node);
        }
        drop(tree);
        self.flush_pending();
        let db = self.db()?;
        let row = db.get_node(path)?;
        let record = NodeRecord {
            parent: row.parent,
            is_dir: row.is_dir,
            purpose: row.purpose,
        };
        let mut tree = self.tree.lock().unwrap();
        if !self.spill.spilled.load(Ordering::Relaxed) {
            return None; // reverted to memory mode meanwhile
        }
        evict_if_full(&mut tree, MapKind::Nodes);
        tree.nodes.insert(path.to_string(), record.clone());
        mark_inserted(&mut tree, MapKind::Nodes, path);
        Some(record)
    }

    fn put_node(&self, path: &str, record: NodeRecord) {
        let spilled = self.is_spilled();
        {
            let mut tree = self.tree.lock().unwrap();
            if spilled {
                evict_if_full(&mut tree, MapKind::Nodes);
                tree.nodes.insert(path.to_string(), record.clone());
                mark_inserted(&mut tree, MapKind::Nodes, path);
            } else {
                tree.nodes.insert(path.to_string(), record.clone());
            }
        }
        if spilled {
            self.push_writes(
                vec![NodeRow {
                    path: path.to_string(),
                    parent: record.parent.clone(),
                    is_dir: record.is_dir,
                    purpose: record.purpose.clone(),
                }],
                Vec::new(),
            );
        }
    }

    /// Insert many node rows: the resident cache is updated for each, and the
    /// store receives one batched write. Used by the scan hot path (a batch
    /// of scan nodes, or one directory listing) so a full-volume scan does
    /// not send a message per directory.
    fn put_node_rows(&self, rows: Vec<NodeRow>) {
        if rows.is_empty() {
            return;
        }
        let spilled = self.is_spilled();
        {
            let mut tree = self.tree.lock().unwrap();
            for row in &rows {
                let record = NodeRecord {
                    parent: row.parent.clone(),
                    is_dir: row.is_dir,
                    purpose: row.purpose.clone(),
                };
                if spilled {
                    evict_if_full(&mut tree, MapKind::Nodes);
                    tree.nodes.insert(row.path.clone(), record);
                    mark_inserted(&mut tree, MapKind::Nodes, &row.path);
                } else {
                    tree.nodes.insert(row.path.clone(), record);
                }
            }
        }
        if spilled {
            self.push_writes(rows, Vec::new());
        }
    }

    fn put_size_rows(&self, rows: Vec<SizeRow>) {
        if rows.is_empty() {
            return;
        }
        let spilled = self.is_spilled();
        {
            let mut tree = self.tree.lock().unwrap();
            for row in &rows {
                let record = SizeRecord {
                    size: row.size,
                    exact: row.exact,
                    verified: row.verified,
                    at_ms: row.at_ms,
                };
                if spilled {
                    evict_if_full(&mut tree, MapKind::Sizes);
                    tree.sizes.insert(row.path.clone(), record);
                    mark_inserted(&mut tree, MapKind::Sizes, &row.path);
                } else {
                    tree.sizes.insert(row.path.clone(), record);
                }
            }
        }
        if spilled {
            self.push_writes(Vec::new(), rows);
        }
    }

    /// Queue node/size rows for the runtime index, flushing when the buffer
    /// fills. The flush is blocking (the worker returns the rows and the
    /// caller recycles them), but it happens once per few thousand rows, so
    /// the scan hot path pays one round trip per batch instead of per row.
    fn push_writes(&self, nodes: Vec<NodeRow>, sizes: Vec<SizeRow>) {
        let mut pending = self.pending.lock().unwrap();
        let rows = pending.nodes.len() + pending.sizes.len() + nodes.len() + sizes.len();
        pending.nodes.extend(nodes);
        pending.sizes.extend(sizes);
        if rows >= PENDING_FLUSH_ROWS {
            self.flush_pending_locked(&mut pending);
        }
    }

    /// Send the buffered writes to the runtime index and recycle the rows.
    fn flush_pending_locked(&self, pending: &mut std::sync::MutexGuard<'_, PendingWrites>) {
        if pending.nodes.is_empty() && pending.sizes.is_empty() {
            return;
        }
        let nodes = std::mem::take(&mut pending.nodes);
        let sizes = std::mem::take(&mut pending.sizes);
        if let Some(db) = self.db() {
            let mut nodes = db.upsert_nodes(nodes);
            nodes.clear();
            let mut sizes = db.upsert_sizes(sizes);
            sizes.clear();
        }
    }

    /// Flush any buffered writes before a read or a recompute touches the
    /// store, so a just-written row is visible to a SQLite query.
    fn flush_pending(&self) {
        let mut pending = self.pending.lock().unwrap();
        self.flush_pending_locked(&mut pending);
    }

    fn get_size(&self, path: &str) -> Option<SizeRecord> {
        let tree = self.tree.lock().unwrap();
        if !self.spill.spilled.load(Ordering::Relaxed) {
            return tree.sizes.get(path).cloned();
        }
        if let Some(record) = tree.sizes.get(path).cloned() {
            return Some(record);
        }
        drop(tree);
        self.flush_pending();
        let db = self.db()?;
        let row = db.get_size(path)?;
        let record = SizeRecord {
            size: row.size,
            exact: row.exact,
            verified: row.verified,
            at_ms: row.at_ms,
        };
        let mut tree = self.tree.lock().unwrap();
        if !self.spill.spilled.load(Ordering::Relaxed) {
            return None; // reverted to memory mode meanwhile
        }
        evict_if_full(&mut tree, MapKind::Sizes);
        tree.sizes.insert(path.to_string(), record.clone());
        mark_inserted(&mut tree, MapKind::Sizes, path);
        Some(record)
    }

    fn put_size(&self, path: &str, record: SizeRecord) {
        let spilled = self.is_spilled();
        {
            let mut tree = self.tree.lock().unwrap();
            if spilled {
                evict_if_full(&mut tree, MapKind::Sizes);
                tree.sizes.insert(path.to_string(), record.clone());
                mark_inserted(&mut tree, MapKind::Sizes, path);
            } else {
                tree.sizes.insert(path.to_string(), record.clone());
            }
        }
        if spilled {
            self.push_writes(
                Vec::new(),
                vec![SizeRow {
                    path: path.to_string(),
                    size: record.size,
                    exact: record.exact,
                    verified: record.verified,
                    at_ms: record.at_ms,
                }],
            );
        }
    }

    fn put_children(&self, path: &str, set: HashSet<String>) {
        let mut tree = self.tree.lock().unwrap();
        if self.spill.spilled.load(Ordering::Relaxed) {
            evict_if_full(&mut tree, MapKind::Children);
            tree.children.insert(path.to_string(), set);
            mark_inserted(&mut tree, MapKind::Children, path);
        } else {
            tree.children.insert(path.to_string(), set);
        }
    }

    /// Add one child edge. In spilled mode the edge is derived from the node
    /// row's parent; only a cached children set is updated.
    fn put_child_edge(&self, parent: &str, child: &str) {
        let mut tree = self.tree.lock().unwrap();
        if self.spill.spilled.load(Ordering::Relaxed) {
            if let Some(kids) = tree.children.get_mut(parent) {
                kids.insert(child.to_string());
            }
        } else {
            tree.children
                .entry(parent.to_string())
                .or_default()
                .insert(child.to_string());
        }
    }

    /// The direct children of `path` with their node records, or `None` when
    /// `path` has no children entry (unknown or a leaf that was never
    /// registered). Spilled mode uses the store when the cache misses.
    fn children_entry(&self, path: &str) -> Option<Vec<(String, NodeRecord)>> {
        let tree = self.tree.lock().unwrap();
        if !self.spill.spilled.load(Ordering::Relaxed) {
            let kids = tree.children.get(path).cloned()?;
            let out: Vec<(String, NodeRecord)> = kids
                .iter()
                .filter_map(|child| {
                    tree.nodes
                        .get(child)
                        .cloned()
                        .map(|node| (child.clone(), node))
                })
                .collect();
            return Some(out);
        }
        // A cached set with every child row warm needs no store round trip.
        if let Some(kids) = tree.children.get(path).cloned() {
            if kids.iter().all(|child| tree.nodes.contains_key(child)) {
                let out: Vec<(String, NodeRecord)> = kids
                    .iter()
                    .filter_map(|child| {
                        tree.nodes
                            .get(child)
                            .cloned()
                            .map(|node| (child.clone(), node))
                    })
                    .collect();
                return Some(out);
            }
        }
        drop(tree);
        self.flush_pending();
        let db = self.db()?;
        // A parent-only path (e.g. the root "/") has child edges but no node
        // row of its own; the children query is the entry test itself.
        let rows = db.get_children(path);
        if rows.is_empty() {
            return None; // unknown, or a leaf that was never registered
        }
        let mut records = Vec::with_capacity(rows.len());
        {
            let mut tree = self.tree.lock().unwrap();
            let set: HashSet<String> = rows.iter().map(|row| row.path.clone()).collect();
            evict_if_full(&mut tree, MapKind::Children);
            tree.children.insert(path.to_string(), set);
            mark_inserted(&mut tree, MapKind::Children, path);
            for row in rows {
                let record = NodeRecord {
                    parent: row.parent,
                    is_dir: row.is_dir,
                    purpose: row.purpose,
                };
                evict_if_full(&mut tree, MapKind::Nodes);
                tree.nodes.insert(row.path.clone(), record.clone());
                mark_inserted(&mut tree, MapKind::Nodes, &row.path);
                records.push((row.path, record));
            }
        }
        Some(records)
    }

    fn get_children_records(&self, path: &str) -> Vec<(String, NodeRecord)> {
        self.children_entry(path).unwrap_or_default()
    }

    /// Size records for many paths. Spilled mode batches the misses into one
    /// IN-list query and warms the cache.
    fn sizes_for(&self, paths: &[String]) -> Vec<(String, SizeRecord)> {
        let tree = self.tree.lock().unwrap();
        if !self.spill.spilled.load(Ordering::Relaxed) {
            return paths
                .iter()
                .filter_map(|path| {
                    tree.sizes
                        .get(path)
                        .cloned()
                        .map(|record| (path.clone(), record))
                })
                .collect();
        }
        let mut out: Vec<(String, SizeRecord)> = Vec::new();
        let mut misses: Vec<String> = Vec::new();
        for path in paths {
            if let Some(record) = tree.sizes.get(path).cloned() {
                out.push((path.clone(), record));
            } else {
                misses.push(path.clone());
            }
        }
        if misses.is_empty() {
            return out;
        }
        drop(tree);
        self.flush_pending();
        let Some(db) = self.db() else {
            return out;
        };
        let rows = db.get_sizes(misses.clone());
        let mut found: HashMap<String, SizeRecord> = HashMap::new();
        for (path, row) in rows {
            found.insert(
                path,
                SizeRecord {
                    size: row.size,
                    exact: row.exact,
                    verified: row.verified,
                    at_ms: row.at_ms,
                },
            );
        }
        let mut tree = self.tree.lock().unwrap();
        for path in &misses {
            if let Some(record) = found.get(path) {
                evict_if_full(&mut tree, MapKind::Sizes);
                tree.sizes.insert(path.clone(), record.clone());
                mark_inserted(&mut tree, MapKind::Sizes, path);
                out.push((path.clone(), record.clone()));
            }
        }
        out
    }

    /// Sizes for paths, resident cache only (no store round trip). Used by
    /// the scan-hot apply() derived fill, where a full-volume scan would
    /// otherwise run one query per listing.
    fn sizes_lru_only(&self, paths: &[String]) -> Vec<(String, SizeRecord)> {
        let tree = self.tree.lock().unwrap();
        paths
            .iter()
            .filter_map(|path| {
                tree.sizes
                    .get(path)
                    .cloned()
                    .map(|record| (path.clone(), record))
            })
            .collect()
    }

    // ---- compact snapshot -------------------------------------------------

    /// Serialize the read model into a compressed, path-deduplicating binary
    /// snapshot. Listings store names, not full child paths; sizes/purposes
    /// are stored once. A 150k-directory index is a few MB instead of the
    /// tens-of-MB JSON document it replaces.
    ///
    /// Only available while the index is resident in memory. After a spill
    /// the SQLite runtime index is the durable source and the snapshot is
    /// served by the last pre-spill write (the scan-time state is complete
    /// and restorable), so a spilled index returns an error here.
    pub fn snapshot_bytes(&self) -> Result<Vec<u8>, String> {
        if self.is_spilled() {
            return Err("tree snapshot unavailable while the index is spilled".into());
        }
        let listings = self.listings.lock().unwrap().clone();
        let (sizes, nodes) = {
            let tree = self.tree.lock().unwrap();
            (tree.sizes.clone(), tree.nodes.clone())
        };
        let mut raw = Vec::with_capacity(1024 * 1024);
        raw.extend_from_slice(b"SFTREE02");
        write_u32(&mut raw, listings.len() as u32);
        let mut ordered: Vec<(&String, &FolderListing)> = listings.iter().collect();
        ordered.sort_by(|a, b| a.0.cmp(b.0));
        for (path, listing) in ordered {
            write_str(&mut raw, path)?;
            write_str(&mut raw, &listing.resolved)?;
            write_i64(&mut raw, listing.at_ms);
            write_u32(&mut raw, listing.entries.len() as u32);
            for entry in &listing.entries {
                write_str(&mut raw, &entry.name)?;
                raw.push(entry.is_dir as u8);
                write_u64(&mut raw, entry.size);
                match entry.modified_ms {
                    Some(value) => {
                        raw.push(1);
                        write_i64(&mut raw, value);
                    }
                    None => raw.push(0),
                }
            }
        }
        let mut sizes_ordered: Vec<(&String, &SizeRecord)> = sizes.iter().collect();
        sizes_ordered.sort_by(|a, b| a.0.cmp(b.0));
        write_u32(&mut raw, sizes_ordered.len() as u32);
        for (path, record) in sizes_ordered {
            write_str(&mut raw, path)?;
            write_u64(&mut raw, record.size);
            raw.push(record.exact as u8);
            raw.push(record.verified as u8);
            write_i64(&mut raw, record.at_ms);
        }
        let purposes: Vec<(&String, &String)> = nodes
            .iter()
            .filter_map(|(path, node)| node.purpose.as_ref().map(|purpose| (path, purpose)))
            .collect();
        write_u32(&mut raw, purposes.len() as u32);
        for (path, purpose) in purposes {
            write_str(&mut raw, path)?;
            write_str(&mut raw, purpose)?;
        }
        // Trailing marker: `sizes` holds directories only (files are summed
        // into their parent). Readers use it to distinguish a snapshot written
        // by this build from an older one that also indexed file entries.
        raw.extend_from_slice(b"SDIR");
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&raw).map_err(|error| error.to_string())?;
        encoder.finish().map_err(|error| error.to_string())
    }

    /// Restore a snapshot produced by [`snapshot_bytes`]. All current in-memory
    /// state is replaced atomically only after the snapshot decodes, and the
    /// index returns to memory mode (a stale runtime index is dropped).
    pub fn restore_bytes(&self, bytes: &[u8]) -> Result<(), String> {
        let mut decoder = GzDecoder::new(bytes);
        let mut raw = Vec::new();
        decoder.read_to_end(&mut raw).map_err(|error| error.to_string())?;
        if raw.len() < 8 || &raw[..8] != b"SFTREE02" {
            return Err("tree snapshot: bad magic".into());
        }
        let mut cursor = 8usize;
        let listing_count = read_u32(&raw, &mut cursor)? as usize;
        let mut listings = HashMap::with_capacity(listing_count);
        for _ in 0..listing_count {
            let path = read_str(&raw, &mut cursor)?;
            let resolved = read_str(&raw, &mut cursor)?;
            let at_ms = read_i64(&raw, &mut cursor)?;
            let entry_count = read_u32(&raw, &mut cursor)? as usize;
            let mut entries = Vec::with_capacity(entry_count);
            for _ in 0..entry_count {
                let name = read_str(&raw, &mut cursor)?;
                let is_dir = read_u8(&raw, &mut cursor)? != 0;
                let size = read_u64(&raw, &mut cursor)?;
                let modified_ms = if read_u8(&raw, &mut cursor)? != 0 {
                    Some(read_i64(&raw, &mut cursor)?)
                } else {
                    None
                };
                let child = child_path(&path, &name);
                entries.push(FolderEntry {
                    name,
                    path: child,
                    is_dir,
                    size,
                    modified_ms,
                });
            }
            listings.insert(
                path.clone(),
                FolderListing {
                    resolved,
                    entries,
                    at_ms,
                    // Restored listings are re-ranked lazily on their next
                    // apply; the eviction heap starts empty.
                    tick: 0,
                },
            );
        }
        let size_count = read_u32(&raw, &mut cursor)? as usize;
        let mut sizes = HashMap::with_capacity(size_count);
        for _ in 0..size_count {
            let path = read_str(&raw, &mut cursor)?;
            sizes.insert(
                path,
                SizeRecord {
                    size: read_u64(&raw, &mut cursor)?,
                    exact: read_u8(&raw, &mut cursor)? != 0,
                    verified: read_u8(&raw, &mut cursor)? != 0,
                    at_ms: read_i64(&raw, &mut cursor)?,
                },
            );
        }
        let purpose_count = read_u32(&raw, &mut cursor)? as usize;
        let mut purposes = HashMap::with_capacity(purpose_count);
        for _ in 0..purpose_count {
            purposes.insert(
                read_str(&raw, &mut cursor)?,
                read_str(&raw, &mut cursor)?,
            );
        }
        // Snapshots written by this build carry a trailing marker meaning
        // every `sizes` record is a directory. Older snapshots also indexed
        // file entries; detect the marker after the purposes section so a
        // legacy snapshot can prune those during the tree build below.
        let dir_only_sizes = raw.len() >= cursor + 4 && &raw[cursor..cursor + 4] == b"SDIR";

        // Build the tree edges from the restored listings. Only directory
        // entries join the tree; files live in the listing cache alone.
        let mut nodes: HashMap<String, NodeRecord> = HashMap::new();
        let mut children: HashMap<String, HashSet<String>> = HashMap::new();
        for (path, listing) in &listings {
            let parent = std::path::Path::new(path)
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(|parent| parent.to_string_lossy().into_owned());
            nodes.entry(path.clone()).or_insert(NodeRecord {
                parent,
                is_dir: true,
                purpose: purposes.get(path).cloned(),
            });
            let mut set = HashSet::with_capacity(listing.entries.len());
            for entry in listing.entries.iter().filter(|entry| entry.is_dir) {
                nodes.entry(entry.path.clone()).or_insert(NodeRecord {
                    parent: Some(path.clone()),
                    is_dir: entry.is_dir,
                    purpose: purposes.get(&entry.path).cloned(),
                });
                set.insert(entry.path.clone());
            }
            children.insert(path.clone(), set);
        }
        for (path, purpose) in purposes {
            nodes.entry(path.clone()).or_insert(NodeRecord {
                parent: std::path::Path::new(&path)
                    .parent()
                    .map(|parent| parent.to_string_lossy().into_owned()),
                is_dir: true,
                purpose: Some(purpose),
            });
        }
        if !dir_only_sizes {
            // Legacy snapshot: sizes also indexed file entries. Keep only
            // records for paths that are known directories in the restored
            // tree, or ancestors of one (an ancestor of a directory is always
            // a directory itself).
            let mut known_dirs: HashSet<String> = nodes
                .iter()
                .filter(|(_, node)| node.is_dir)
                .map(|(path, _)| path.clone())
                .collect();
            for path in nodes.keys() {
                let mut current = path.clone();
                loop {
                    let parent = std::path::Path::new(&current)
                        .parent()
                        .map(|parent| parent.to_string_lossy().into_owned());
                    let Some(parent) = parent else { break };
                    if parent.is_empty() || parent == current {
                        break;
                    }
                    known_dirs.insert(parent.clone());
                    current = parent;
                }
            }
            sizes.retain(|path, _| known_dirs.contains(path));
        }

        *self.listings.lock().unwrap() = listings;
        {
            let mut tree = self.tree.lock().unwrap();
            tree.nodes = nodes;
            tree.children = children;
            tree.sizes = sizes;
            tree.node_ticks.clear();
            tree.size_ticks.clear();
            tree.children_ticks.clear();
            tree.node_heap.clear();
            tree.size_heap.clear();
            tree.children_heap.clear();
            tree.clock = 0;
            tree.cap = usize::MAX;
            self.spill.spilled.store(false, Ordering::Relaxed);
        }
        self.revision.store(0, Ordering::Release);
        self.size_revision.store(0, Ordering::Release);
        // A stale runtime index must never shadow the restored tree at the
        // next startup; drop its rows (the memory side is authoritative now).
        if let Some(db) = self.db() {
            let _ = db.clear();
        }
        // Snapshots from older builds may carry exact parent totals. Rebuild
        // them from the restored children so the invariant is true after open.
        self.recompute_all_sizes();
        self.snapshot_dirty.store(false, Ordering::Relaxed);
        self.last_snapshot_ms.store(now_ms() as u64, Ordering::Relaxed);
        Ok(())
    }

    /// Atomic snapshot write to `path` (temp file + rename).
    pub fn snapshot_to(&self, path: &std::path::Path) -> std::io::Result<bool> {
        if self.is_spilled() {
            // The SQLite runtime index is the durable source; the last
            // pre-spill snapshot remains a valid recovery file.
            return Ok(false);
        }
        let bytes = self
            .snapshot_bytes()
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temp = path.with_extension("tmp");
        std::fs::write(&temp, bytes)?;
        std::fs::rename(&temp, path)?;
        self.snapshot_dirty.store(false, Ordering::Relaxed);
        self.last_snapshot_ms.store(now_ms() as u64, Ordering::Relaxed);
        Ok(true)
    }

    /// Restore if the snapshot exists. An absent file is not an error.
    pub fn restore_from(&self, path: &std::path::Path) -> std::io::Result<bool> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        self.restore_bytes(&bytes)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        Ok(true)
    }

    /// Write at most once per 30 seconds unless `force`.
    pub fn snapshot_if_dirty(&self, path: &std::path::Path, force: bool) -> std::io::Result<bool> {
        if self.is_spilled() {
            return Ok(false);
        }
        if !self.snapshot_dirty.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let now = now_ms() as u64;
        if !force && now.saturating_sub(self.last_snapshot_ms.load(Ordering::Relaxed)) < 30_000 {
            return Ok(false);
        }
        self.snapshot_to(path)
    }

    pub fn snapshot_dirty(&self) -> bool {
        self.snapshot_dirty.load(Ordering::Relaxed)
    }
}

/// Dump the tree to the SQLite runtime index on a background thread, then
/// swap the memory side to bounded LRU caches. The write barrier (gate) is
/// held for the whole dump so the chunked iteration sees a stable tree;
/// reads keep working from memory throughout.
fn drain_and_swap(tree: &Arc<Mutex<TreeState>>, spill: &Arc<Spill>, db: &FolderDb) {
    let _gate = spill.gate.lock().unwrap();
    if let Err(err) = db.clear() {
        eprintln!("sift folder index: spill clear failed: {err}");
        spill.draining.store(false, Ordering::Relaxed);
        return;
    }
    const CHUNK: usize = 4096;

    let node_count = tree.lock().unwrap().nodes.len();
    let mut offset = 0usize;
    while offset < node_count {
        let rows: Vec<NodeRow> = {
            let guard = tree.lock().unwrap();
            guard
                .nodes
                .iter()
                .skip(offset)
                .take(CHUNK)
                .map(|(path, record)| NodeRow {
                    path: path.clone(),
                    parent: record.parent.clone(),
                    is_dir: record.is_dir,
                    purpose: record.purpose.clone(),
                })
                .collect()
        };
        if rows.is_empty() {
            break;
        }
        if let Err(err) = db.dump_chunk(rows, Vec::new()) {
            eprintln!("sift folder index: spill node chunk failed: {err}");
            break;
        }
        offset += CHUNK;
    }

    let size_count = tree.lock().unwrap().sizes.len();
    let mut offset = 0usize;
    while offset < size_count {
        let rows: Vec<SizeRow> = {
            let guard = tree.lock().unwrap();
            guard
                .sizes
                .iter()
                .skip(offset)
                .take(CHUNK)
                .map(|(path, record)| SizeRow {
                    path: path.clone(),
                    size: record.size,
                    exact: record.exact,
                    verified: record.verified,
                    at_ms: record.at_ms,
                })
                .collect()
        };
        if rows.is_empty() {
            break;
        }
        if let Err(err) = db.dump_chunk(Vec::new(), rows) {
            eprintln!("sift folder index: spill size chunk failed: {err}");
            break;
        }
        offset += CHUNK;
    }

    if let Err(err) = db.dump_done() {
        eprintln!("sift folder index: spill finish failed: {err}");
    }
    // Swap: reads now go to the (complete) store; the maps become caches.
    {
        let mut guard = tree.lock().unwrap();
        spill.spilled.store(true, Ordering::Relaxed);
        guard.nodes.clear();
        guard.sizes.clear();
        guard.children.clear();
        guard.node_ticks.clear();
        guard.size_ticks.clear();
        guard.children_ticks.clear();
        guard.node_heap.clear();
        guard.size_heap.clear();
        guard.children_heap.clear();
        guard.clock = 0;
        guard.cap = SPILL_CACHE_CAP;
    }
    spill.draining.store(false, Ordering::Relaxed);
    // The gate drops here: writes resume against the spilled index.
}

/// Stamp a key as freshly inserted and push it onto its map's eviction heap
/// (spilled mode only). Reads do not re-stamp, so eviction is first-in
/// first-out; that is enough because a full-volume scan inserts millions of
/// entries and any cached entry is short-lived until the scan ends anyway.
fn mark_inserted(tree: &mut TreeState, kind: MapKind, key: &str) {
    if tree.cap == usize::MAX {
        return;
    }
    tree.clock += 1;
    let tick = tree.clock;
    match kind {
        MapKind::Nodes => {
            tree.node_ticks.insert(key.to_string(), tick);
            tree.node_heap.push(Reverse((tick, key.to_string())));
        }
        MapKind::Sizes => {
            tree.size_ticks.insert(key.to_string(), tick);
            tree.size_heap.push(Reverse((tick, key.to_string())));
        }
        MapKind::Children => {
            tree.children_ticks.insert(key.to_string(), tick);
            tree.children_heap.push(Reverse((tick, key.to_string())));
        }
    }
}

/// Evict from one cache until it is under the cap. The oldest stamped entry
/// goes first; a heap entry whose tick no longer matches (the key was
/// re-inserted) is stale and skipped. O(log n) per insert, so a full-volume
/// scan's millions of inserts stay cheap.
fn evict_if_full(tree: &mut TreeState, kind: MapKind) {
    let cap = tree.cap;
    if cap == usize::MAX {
        return;
    }
    loop {
        let over = match kind {
            MapKind::Nodes => tree.nodes.len() >= cap,
            MapKind::Sizes => tree.sizes.len() >= cap,
            MapKind::Children => tree.children.len() >= cap,
        };
        if !over {
            break;
        }
        let popped = match kind {
            MapKind::Nodes => tree.node_heap.pop(),
            MapKind::Sizes => tree.size_heap.pop(),
            MapKind::Children => tree.children_heap.pop(),
        };
        let Some(Reverse((tick, key))) = popped else {
            break;
        };
        let (fresh, tick_map) = match kind {
            MapKind::Nodes => (tree.node_ticks.get(&key).copied() == Some(tick), &mut tree.node_ticks),
            MapKind::Sizes => (tree.size_ticks.get(&key).copied() == Some(tick), &mut tree.size_ticks),
            MapKind::Children => (
                tree.children_ticks.get(&key).copied() == Some(tick),
                &mut tree.children_ticks,
            ),
        };
        let removed = match kind {
            MapKind::Nodes if fresh => tree.nodes.remove(&key).is_some(),
            MapKind::Sizes if fresh => tree.sizes.remove(&key).is_some(),
            MapKind::Children if fresh => tree.children.remove(&key).is_some(),
            _ => false,
        };
        if removed {
            tick_map.remove(&key);
        }
        // A stale heap entry is simply skipped; the loop retries.
    }
}

fn parent_of(path: &str) -> Option<String> {
    std::path::Path::new(path)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(|parent| parent.to_string_lossy().into_owned())
}

fn node_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}


fn child_path(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else {
        format!("{}/{name}", parent.trim_end_matches('/'))
    }
}

fn write_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn write_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn write_i64(out: &mut Vec<u8>, value: i64) {
    out.extend_from_slice(&value.to_le_bytes());
}
fn write_str(out: &mut Vec<u8>, value: &str) -> Result<(), String> {
    let bytes = value.as_bytes();
    let len = u32::try_from(bytes.len()).map_err(|_| "tree snapshot: string too long")?;
    write_u32(out, len);
    out.extend_from_slice(bytes);
    Ok(())
}
fn read_u8(raw: &[u8], cursor: &mut usize) -> Result<u8, String> {
    let value = *raw.get(*cursor).ok_or("tree snapshot: truncated")?;
    *cursor += 1;
    Ok(value)
}
fn read_u32(raw: &[u8], cursor: &mut usize) -> Result<u32, String> {
    let end = cursor.checked_add(4).ok_or("tree snapshot: overflow")?;
    let bytes: [u8; 4] = raw
        .get(*cursor..end)
        .ok_or("tree snapshot: truncated")?
        .try_into()
        .map_err(|_| "tree snapshot: truncated")?;
    *cursor = end;
    Ok(u32::from_le_bytes(bytes))
}
fn read_u64(raw: &[u8], cursor: &mut usize) -> Result<u64, String> {
    let end = cursor.checked_add(8).ok_or("tree snapshot: overflow")?;
    let bytes: [u8; 8] = raw
        .get(*cursor..end)
        .ok_or("tree snapshot: truncated")?
        .try_into()
        .map_err(|_| "tree snapshot: truncated")?;
    *cursor = end;
    Ok(u64::from_le_bytes(bytes))
}
fn read_i64(raw: &[u8], cursor: &mut usize) -> Result<i64, String> {
    read_u64(raw, cursor).map(|value| value as i64)
}
fn read_str(raw: &[u8], cursor: &mut usize) -> Result<String, String> {
    let len = read_u32(raw, cursor)? as usize;
    if len > 1024 * 1024 {
        return Err("tree snapshot: string too long".into());
    }
    let end = cursor.checked_add(len).ok_or("tree snapshot: overflow")?;
    let bytes = raw.get(*cursor..end).ok_or("tree snapshot: truncated")?;
    *cursor = end;
    String::from_utf8(bytes.to_vec()).map_err(|_| "tree snapshot: invalid utf8".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> FolderEntry {
        FolderEntry {
            name: name.to_string(),
            path: format!("/x/{name}"),
            is_dir: true,
            size: 0,
            modified_ms: None,
        }
    }

    #[test]
    fn a_missing_listing_never_touches_disk() {
        let index = FolderIndex::default();
        let view = index.list("/x");
        assert_eq!(view.state, ListingState::Missing);
        assert!(view.entries.is_empty());
    }

    #[test]
    fn apply_publishes_a_revision_and_updates_subscribers() {
        let index = FolderIndex::default();
        let receiver = index.subscribe();
        let change = index.apply("/x", "/x", vec![entry("a")]);
        assert_eq!(change.revision, 1);
        let published = receiver.recv().unwrap();
        assert_eq!(published, change);
        let view = index.list("/x");
        assert_eq!(view.state, ListingState::Fresh);
        assert_eq!(view.entries, vec![entry("a")]);
    }

    #[test]
    fn invalidate_turns_the_next_read_into_a_miss() {
        let index = FolderIndex::default();
        index.apply("/x", "/x", vec![entry("a")]);
        index.invalidate("/x");
        assert_eq!(index.list("/x").state, ListingState::Missing);
    }

    #[test]
    fn a_listing_registers_nodes_children_size_and_purpose() {
        let index = FolderIndex::default();
        index.apply("/x", "/x", vec![entry("a")]);
        let children = index.children("/x");
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].path, "/x/a");
        assert!(index.set_purpose("/x/a", Some("cache".into())));
        index.apply_size("/x/a", 4096, true);
        let node = index.node("/x/a").unwrap();
        assert_eq!(node.size, Some(4096));
        assert!(node.exact);
        assert_eq!(node.purpose.as_deref(), Some("cache"));
        assert_eq!(node.parent.as_deref(), Some("/x"));
        index.remove_path("/x");
        assert!(index.node("/x/a").is_none());
    }

    #[test]
    fn a_snapshot_round_trips_listings_sizes_and_purpose() {
        let index = FolderIndex::default();
        index.apply("/x", "/x", vec![entry("a")]);
        index.apply_size("/x/a", 4096, true);
        index.set_purpose("/x/a", Some("cache".into()));
        let bytes = index.snapshot_bytes().unwrap();
        let restored = FolderIndex::default();
        restored.restore_bytes(&bytes).unwrap();
        assert_eq!(restored.list("/x").entries[0].name, "a");
        assert_eq!(restored.size("/x/a").size, Some(4096));
        assert_eq!(restored.node("/x/a").unwrap().purpose.as_deref(), Some("cache"));
        assert!(!restored.snapshot_dirty());
    }

    #[test]
    fn an_exact_parent_is_not_replaced_by_child_sums() {
        let index = FolderIndex::default();
        index.apply(
            "/sum",
            "/sum",
            vec![
                FolderEntry {
                    name: "file".into(),
                    path: "/sum/file".into(),
                    is_dir: false,
                    size: 10,
                    modified_ms: None,
                },
                FolderEntry {
                    name: "dir".into(),
                    path: "/sum/dir".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                },
            ],
        );
        index.apply_size("/sum", 1000, true);
        index.apply_size("/sum/dir", 5, true);
        // The measured total (which includes direct files) must survive a
        // child-only derived sum.
        assert_eq!(index.size("/sum").size, Some(1000));
        assert!(index.size("/sum").exact);
    }

    #[test]
    fn recompute_all_keeps_exact_parents_and_fills_missing() {
        let index = FolderIndex::default();
        index.apply(
            "/sum",
            "/sum",
            vec![
                FolderEntry {
                    name: "file".into(),
                    path: "/sum/file".into(),
                    is_dir: false,
                    size: 10,
                    modified_ms: None,
                },
                FolderEntry {
                    name: "dir".into(),
                    path: "/sum/dir".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                },
            ],
        );
        index.apply_size("/sum/dir", 5, true);
        index.apply_size("/sum", 1000, true);
        index.recompute_all_sizes();
        assert_eq!(index.size("/sum").size, Some(1000));
        assert!(index.size("/sum").exact);
    }

    #[test]
    fn recompute_all_fills_a_missing_parent_from_measured_children() {
        let index = FolderIndex::default();
        index.apply_scan_nodes(&[
            ScanNode {
                path: "/scan".into(),
                parent: None,
                is_dir: true,
                size: None,
                exact: true,
            },
            ScanNode {
                path: "/scan/child".into(),
                parent: Some("/scan".into()),
                is_dir: true,
                size: Some(5),
                exact: true,
            },
        ]);
        // The engine fast path does not walk ancestors; the parent is left
        // without a total until a full recompute.
        index.apply_measured_size("/scan/child", 5, true);
        assert_eq!(index.size("/scan").state, ListingState::Missing);
        index.recompute_all_sizes();
        assert_eq!(index.size("/scan").size, Some(5));
        assert!(!index.size("/scan").exact);
    }

    #[test]
    fn scan_nodes_fill_the_same_tree_without_a_listing() {
        let index = FolderIndex::default();
        index.apply_scan_nodes(&[
            ScanNode {
                path: "/scan".into(),
                parent: None,
                is_dir: true,
                size: Some(10),
                exact: true,
            },
            ScanNode {
                path: "/scan/child".into(),
                parent: Some("/scan".into()),
                is_dir: true,
                size: Some(10),
                exact: true,
            },
        ]);
        let child = index.node("/scan/child").unwrap();
        assert_eq!(child.parent.as_deref(), Some("/scan"));
        assert_eq!(child.size, Some(10));
        assert!(child.exact);
        assert_eq!(index.children("/scan").len(), 1);
    }

    #[test]
    fn a_child_size_updates_its_parent() {
        let index = FolderIndex::default();
        index.apply(
            "/Users",
            "/Users",
            vec![
                FolderEntry {
                    name: "xiaocy".into(),
                    path: "/Users/xiaocy".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                },
                FolderEntry {
                    name: "Shared".into(),
                    path: "/Users/Shared".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                },
            ],
        );
        let receiver = index.subscribe_sizes();
        index.apply_size("/Users/xiaocy", 100, true);
        let parent = index.size("/Users");
        assert_eq!(parent.size, Some(100));
        assert!(!parent.exact);
        assert!(receiver.try_recv().is_ok());
        assert!(receiver.try_recv().is_ok());
    }

    #[test]
    fn the_data_volume_is_excluded_from_parent_sums() {
        let index = FolderIndex::default();
        index.apply(
            "/System/Volumes",
            "/System/Volumes",
            vec![
                FolderEntry {
                    name: "Data".into(),
                    path: "/System/Volumes/Data".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                },
                FolderEntry {
                    name: "Preboot".into(),
                    path: "/System/Volumes/Preboot".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                },
            ],
        );
        index.apply(
            "/System/Volumes/Data",
            "/System/Volumes/Data",
            vec![FolderEntry {
                name: "file.bin".into(),
                path: "/System/Volumes/Data/file.bin".into(),
                is_dir: false,
                size: 1_000,
                modified_ms: None,
            }],
        );
        index.apply_size("/System/Volumes/Data", 1_000, true);
        index.apply_size("/System/Volumes/Preboot", 10, true);
        assert_eq!(index.size("/System/Volumes").size, Some(10));
        assert_eq!(index.size("/System/Volumes/Data").size, Some(1_000));
        assert!(index.validate().is_consistent());
    }

    #[test]
    fn validation_detects_and_recompute_heals_a_missing_parent() {
        let index = FolderIndex::default();
        index.apply(
            "/check",
            "/check",
            vec![FolderEntry {
                name: "sub".into(),
                path: "/check/sub".into(),
                is_dir: true,
                size: 0,
                modified_ms: None,
            }],
        );
        // The engine fast path reports the child without walking ancestors,
        // so the parent has no total of its own yet.
        index.apply_measured_size("/check/sub", 10, true);
        let report = index.validate();
        assert!(!report.is_consistent());
        assert_eq!(report.size_mismatches.len(), 1);
        index.recompute_all_sizes();
        assert!(index.validate().is_consistent());
        assert_eq!(index.size("/check").size, Some(10));
    }

    #[test]
    fn files_in_a_listing_stay_in_listings_not_in_the_size_index() {
        let index = FolderIndex::default();
        index.apply(
            "/x",
            "/x",
            vec![
                FolderEntry {
                    name: "file.bin".into(),
                    path: "/x/file.bin".into(),
                    is_dir: false,
                    size: 100,
                    modified_ms: Some(1),
                },
                entry("dir"),
            ],
        );
        index.apply_size("/x/dir", 50, true);
        // The file is fully preserved in the listing (the explorer's right
        // column reads it from there) but is not a tree node or a size entry.
        assert_eq!(index.list("/x").entries.len(), 2);
        let listing = index.list("/x");
        let file_entry = listing
            .entries
            .iter()
            .find(|entry| entry.name == "file.bin")
            .unwrap();
        assert_eq!(file_entry.size, 100);
        assert!(index.node("/x/file.bin").is_none());
        assert_eq!(index.size("/x/file.bin").state, ListingState::Missing);
        assert_eq!(index.children("/x").len(), 1);
        // The derived parent total is the sum of directory children only.
        assert_eq!(index.size("/x").size, Some(50));
        assert!(!index.size("/x").exact);
    }

    #[test]
    fn a_simulated_scan_registers_directories_only() {
        let index = FolderIndex::default();
        index.apply(
            "/Users",
            "/Users",
            vec![
                FolderEntry {
                    name: "xiaocy".into(),
                    path: "/Users/xiaocy".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                },
                FolderEntry {
                    name: "notes.txt".into(),
                    path: "/Users/notes.txt".into(),
                    is_dir: false,
                    size: 12,
                    modified_ms: None,
                },
            ],
        );
        index.apply(
            "/Users/xiaocy",
            "/Users/xiaocy",
            vec![
                FolderEntry {
                    name: "Library".into(),
                    path: "/Users/xiaocy/Library".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                },
                FolderEntry {
                    name: "report.pdf".into(),
                    path: "/Users/xiaocy/report.pdf".into(),
                    is_dir: false,
                    size: 2048,
                    modified_ms: None,
                },
            ],
        );
        // The scan reports every directory's measured total.
        index.apply_measured_size("/Users", 4096, true);
        index.apply_measured_size("/Users/xiaocy", 4096, true);
        index.apply_measured_size("/Users/xiaocy/Library", 4096, true);
        // Only the directories are indexed: two files in the listings must not
        // inflate nodes/sizes.
        assert_eq!(index.children("/Users").len(), 1);
        assert_eq!(index.children("/Users/xiaocy").len(), 1);
        assert!(index.node("/Users/notes.txt").is_none());
        assert!(index.node("/Users/xiaocy/report.pdf").is_none());
        assert_eq!(index.size("/Users/notes.txt").state, ListingState::Missing);
        assert_eq!(index.size("/Users/xiaocy").size, Some(4096));
        assert!(index.validate().is_consistent());
    }

    #[test]
    fn an_old_snapshot_with_file_sizes_is_pruned_on_restore() {
        // Build a pre-change snapshot by hand: SFTREE02, one listing with a
        // directory child, sizes that also index a file entry, and no SDIR
        // dir-only marker.
        let mut raw = Vec::new();
        raw.extend_from_slice(b"SFTREE02");
        write_u32(&mut raw, 1);
        write_str(&mut raw, "/Users").unwrap();
        write_str(&mut raw, "/Users").unwrap();
        write_i64(&mut raw, 1);
        write_u32(&mut raw, 1);
        write_str(&mut raw, "xiaocy").unwrap();
        raw.push(1);
        write_u64(&mut raw, 0);
        raw.push(0);
        write_u32(&mut raw, 3);
        for path in ["/Users", "/Users/xiaocy", "/Users/xiaocy/report.pdf"] {
            write_str(&mut raw, path).unwrap();
            write_u64(&mut raw, 100);
            raw.push(1);
            raw.push(1);
            write_i64(&mut raw, 1);
        }
        write_u32(&mut raw, 0);
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&raw).unwrap();
        let legacy = encoder.finish().unwrap();

        let restored = FolderIndex::default();
        restored.restore_bytes(&legacy).unwrap();
        // Directory sizes survive; the file entry is pruned.
        assert_eq!(restored.size("/Users").size, Some(100));
        assert_eq!(restored.size("/Users/xiaocy").size, Some(100));
        assert_eq!(
            restored.size("/Users/xiaocy/report.pdf").state,
            ListingState::Missing
        );
        assert!(restored.node("/Users/xiaocy/report.pdf").is_none());
        assert_eq!(restored.children("/Users").len(), 1);
    }

    #[test]
    fn a_parent_listing_uses_a_child_size_that_arrived_first() {
        let index = FolderIndex::default();
        index.apply_size("/Users/xiaocy", 653_000, true);
        index.apply(
            "/Users",
            "/Users",
            vec![FolderEntry {
                name: "xiaocy".into(),
                path: "/Users/xiaocy".into(),
                is_dir: true,
                size: 0,
                modified_ms: None,
            }],
        );
        assert_eq!(index.size("/Users").size, Some(653_000));
        assert_eq!(index.node("/Users/xiaocy").unwrap().size, Some(653_000));
    }

    #[test]
    fn a_size_has_its_own_revision_and_subscribers() {
        let index = FolderIndex::default();
        let receiver = index.subscribe_sizes();
        let change = index.apply_size("/x", 4096, true);
        assert_eq!(change.revision, 1);
        assert_eq!(receiver.recv().unwrap(), change);
        let view = index.size("/x");
        assert_eq!(view.size, Some(4096));
        assert_eq!(view.state, ListingState::Fresh);
    }

    #[test]
    fn removing_a_path_drops_both_listing_and_size() {
        let index = FolderIndex::default();
        index.apply("/x", "/x", vec![entry("a")]);
        index.apply_size("/x", 1, true);
        index.remove_path("/x");
        assert_eq!(index.list("/x").state, ListingState::Missing);
        assert_eq!(index.size("/x").state, ListingState::Missing);
    }

    #[test]
    fn the_listing_cache_evicts_the_oldest_entry_first() {
        let index = FolderIndex::default();
        let root = "/evict";
        let dirs: Vec<String> = (0..MAX_LISTINGS + 2)
            .map(|index| format!("{root}/d{index:04}"))
            .collect();
        for dir in &dirs {
            index.apply(dir, dir, vec![]);
        }
        // The two oldest entries were evicted; every remaining one is Fresh.
        assert_eq!(index.list(&dirs[0]).state, ListingState::Missing);
        assert_eq!(index.list(&dirs[1]).state, ListingState::Missing);
        for dir in dirs.iter().skip(2) {
            assert_eq!(index.list(dir).state, ListingState::Fresh);
        }
        // A re-listed evicted path is served again and no longer evicts
        // anything extra.
        index.apply(&dirs[0], &dirs[0], vec![]);
        assert_eq!(index.list(&dirs[0]).state, ListingState::Fresh);
        assert_eq!(index.list(&dirs[1]).state, ListingState::Missing);
    }

    // ---- semantics merged from the legacy size-tree (peek/size/debit) -----

    fn tree_with_edges(index: &FolderIndex, edges: &[(&str, &str)]) {
        let nodes: Vec<ScanNode> = edges
            .iter()
            .map(|(child, parent)| ScanNode {
                path: (*child).into(),
                parent: Some((*parent).into()),
                is_dir: true,
                size: None,
                exact: true,
            })
            .collect();
        index.apply_scan_nodes(&nodes);
    }

    #[test]
    fn parents_are_the_sum_of_their_children() {
        let index = FolderIndex::default();
        tree_with_edges(&index, &[("/a/b", "/a"), ("/a/c", "/a"), ("/a", "/")]);
        index.apply_size("/a/b", 100, true);
        index.apply_size("/a/c", 50, true);
        index.apply_size("/a", 150, true);
        assert_eq!(index.size("/a").size, Some(150));
        assert_eq!(index.size("/").size, Some(150));
        assert!(!index.size("/").exact);
    }

    #[test]
    fn an_exact_parent_is_not_shrunk_by_child_sums() {
        let index = FolderIndex::default();
        tree_with_edges(&index, &[("/a/b", "/a"), ("/a/c", "/a"), ("/a", "/")]);
        index.apply_size("/a", 1_000, true);
        index.apply_size("/a/b", 10, true);
        assert_eq!(index.size("/a").size, Some(1_000));
        assert!(index.size("/a").exact);
    }

    #[test]
    fn debiting_a_child_updates_its_ancestors() {
        let index = FolderIndex::default();
        tree_with_edges(&index, &[("/a/b", "/a"), ("/a/c", "/a"), ("/a", "/")]);
        index.apply_size("/a/b", 100, true);
        index.apply_size("/a", 100, true);
        index.debit("/a/b", 40);
        assert_eq!(index.size("/a/b").size, Some(60));
        assert_eq!(index.size("/a").size, Some(60));
    }

    #[test]
    fn a_late_child_updates_every_ancestor() {
        let index = FolderIndex::default();
        tree_with_edges(&index, &[("/a/b", "/a"), ("/a/c", "/a"), ("/a", "/")]);
        index.apply_size("/a/b", 10, true);
        index.apply_size("/a/c", 10, true);
        assert_eq!(index.size("/").size, Some(20));
        // The child turns out to be much larger than the first measurement.
        index.apply_size("/a/c", 10_000, true);
        assert_eq!(index.size("/a").size, Some(10_010));
        assert_eq!(index.size("/").size, Some(10_010));
    }

    #[test]
    fn debiting_a_file_path_debits_its_ancestors_only() {
        let index = FolderIndex::default();
        tree_with_edges(&index, &[("/a", "/")]);
        index.apply_size("/a", 100, true);
        // A file is not a tree node; only ancestors are debited.
        index.debit("/a/file.bin", 30);
        assert_eq!(index.size("/a").size, Some(70));
    }

    // ---- spilled-mode equivalence -----------------------------------------

    fn unique_scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sift-folders-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Wait for the background spill drain to swap the index to spilled mode.
    fn spill_wait(index: &FolderIndex) {
        for _ in 0..500 {
            if index.is_spilled() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("spill did not complete");
    }

    fn spilled_index() -> (FolderIndex, tempfile::TempDir) {
        let scratch = tempfile::tempdir().unwrap();
        let index = FolderIndex::default();
        index
            .spill(&scratch.path().join("index.sqlite"))
            .unwrap();
        spill_wait(&index);
        (index, scratch)
    }

    #[test]
    fn a_spilled_index_serves_listings_children_nodes_and_sizes() {
        let (index, _scratch) = spilled_index();
        index.apply("/x", "/x", vec![entry("a")]);
        index.apply_size("/x/a", 4096, true);
        index.set_purpose("/x/a", Some("cache".into()));
        index.recompute_all_sizes();

        assert_eq!(index.list("/x").entries[0].name, "a");
        let children = index.children("/x");
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].path, "/x/a");
        assert_eq!(children[0].size, Some(4096));
        assert_eq!(children[0].purpose.as_deref(), Some("cache"));
        assert_eq!(children[0].parent.as_deref(), Some("/x"));
        let node = index.node("/x/a").unwrap();
        assert_eq!(node.size, Some(4096));
        assert!(node.exact);
        assert_eq!(node.purpose.as_deref(), Some("cache"));
        assert_eq!(index.size("/x").size, Some(4096));
        assert!(!index.size("/x").exact);
        assert!(index.validate().is_consistent());
    }

    #[test]
    fn spilled_writes_stay_consistent_with_memory_semantics() {
        let (index, _scratch) = spilled_index();
        tree_with_edges(&index, &[("/a/b", "/a"), ("/a/c", "/a"), ("/a", "/")]);
        index.apply_size("/a/b", 100, true);
        index.apply_size("/a/c", 50, true);
        assert_eq!(index.size("/a").size, Some(150));
        assert_eq!(index.size("/").size, Some(150));
        // A late, larger child rewrites every derived ancestor.
        index.apply_size("/a/c", 10_000, true);
        assert_eq!(index.size("/a").size, Some(10_100));
        assert_eq!(index.size("/").size, Some(10_100));
        // Debiting keeps exact/verified flags and updates ancestors.
        index.debit("/a/b", 40);
        assert_eq!(index.size("/a/b").size, Some(60));
        assert_eq!(index.size("/a").size, Some(10_060));
        assert!(index.validate().is_consistent());
    }

    #[test]
    fn spilled_scan_nodes_and_measured_sizes_match_memory() {
        let (index, _scratch) = spilled_index();
        index.apply_scan_nodes(&[
            ScanNode {
                path: "/scan".into(),
                parent: None,
                is_dir: true,
                size: None,
                exact: true,
            },
            ScanNode {
                path: "/scan/child".into(),
                parent: Some("/scan".into()),
                is_dir: true,
                size: Some(5),
                exact: true,
            },
        ]);
        index.apply_measured_size("/scan/child", 5, true);
        assert_eq!(index.children("/scan").len(), 1);
        assert_eq!(index.node("/scan/child").unwrap().size, Some(5));
        index.recompute_all_sizes();
        assert_eq!(index.size("/scan").size, Some(5));
        assert!(!index.size("/scan").exact);
        assert!(index.validate().is_consistent());
    }

    #[test]
    fn recompute_all_sizes_heals_an_undercounted_exact_parent_in_spilled_mode() {
        // The item 141 shape: a parent closed with an exact total that omits
        // late child bytes (a journal-resumed scan). The exact total must be
        // repaired to the child sum by recompute_all_sizes, and the cache +
        // published events must reflect the healed value.
        let (index, _scratch) = spilled_index();
        tree_with_edges(&index, &[("/a/b", "/a"), ("/a/c", "/a"), ("/a", "/")]);
        index.apply_size("/a/b", 40, true);
        index.apply_size("/a/c", 50, true);
        // The parent closes under-counted: exact 40 < child sum 90. The root
        // closes healthy (measured 1000 >= child sums), like a real scan root.
        index.apply_size("/a", 40, true);
        index.apply_size("/", 1000, true);
        let report = index.validate();
        assert!(
            !report.is_consistent(),
            "the under-counted exact parent must be visible to validate"
        );
        let healed = index.recompute_all_sizes();
        assert!(healed > 0, "the heal pass must repair the under-count");
        let view = index.size("/a");
        assert_eq!(view.size, Some(90));
        assert!(!view.exact, "a healed parent becomes a derived total");
        assert!(index.validate().is_consistent());
    }

    #[test]
    fn spilled_remove_path_and_clear_match_memory() {
        let (index, _scratch) = spilled_index();
        index.apply("/x", "/x", vec![entry("a"), entry("b")]);
        index.apply_size("/x/a", 1, true);
        index.apply_size("/x/b", 2, true);
        index.remove_path("/x/a");
        assert!(index.node("/x/a").is_none());
        assert_eq!(index.size("/x/a").state, ListingState::Missing);
        assert_eq!(index.children("/x").len(), 1);
        assert_eq!(index.children("/x")[0].path, "/x/b");
        assert!(index.node("/x/b").is_some());
        index.clear();
        assert_eq!(index.list("/x").state, ListingState::Missing);
        assert_eq!(index.size("/x/b").state, ListingState::Missing);
        // A spilled index stays spilled: the SQLite rows are dropped and a
        // following scan writes through the bounded cache instead of
        // re-materializing the tree in memory.
        assert!(index.is_spilled());
        // Writes after a clear land in the store again.
        index.apply_size("/y", 5, true);
        assert_eq!(index.size("/y").size, Some(5));
    }

    #[test]
    fn sizes_batch_returns_views_in_input_order() {
        let (index, _scratch) = spilled_index();
        index.apply_size("/a", 1, true);
        index.apply_size("/c", 3, true);
        let views = index.sizes_batch(&["/a".into(), "/missing".into(), "/c".into()]);
        assert_eq!(views.len(), 3);
        assert_eq!(views[0].path, "/a");
        assert_eq!(views[0].size, Some(1));
        assert_eq!(views[1].state, ListingState::Missing);
        assert_eq!(views[2].path, "/c");
        assert_eq!(views[2].size, Some(3));
    }

    #[test]
    fn a_dumped_index_can_be_reopened_in_spilled_mode() {
        let scratch = unique_scratch("reopen");
        let db_path = scratch.join("index.sqlite");
        {
            let index = FolderIndex::default();
            index.apply("/x", "/x", vec![entry("a")]);
            index.apply_size("/x/a", 7, true);
            index.set_purpose("/x/a", Some("cache".into()));
            index.spill(&db_path).unwrap();
            spill_wait(&index);
        }
        // A fresh index enabled straight from the completed runtime index.
        let reopened = FolderIndex::default();
        let db = crate::folder_db::FolderDb::open(&db_path).unwrap();
        assert!(db.is_complete());
        reopened.enable_spilled(db);
        assert!(reopened.is_spilled());
        assert_eq!(reopened.size("/x/a").size, Some(7));
        assert_eq!(reopened.children("/x").len(), 1);
        assert_eq!(reopened.node("/x/a").unwrap().purpose.as_deref(), Some("cache"));
        // Listings were not spilled; a miss falls back to the fetch queue.
        assert_eq!(reopened.list("/x").state, ListingState::Missing);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn an_enabled_spilled_index_serves_scan_writes_without_a_dump() {
        let scratch = unique_scratch("enabled");
        let db_path = scratch.join("index.sqlite");
        let db = crate::folder_db::FolderDb::open(&db_path).unwrap();
        let index = FolderIndex::default();
        index.enable_spilled(db);
        assert!(index.is_spilled());
        // The scan hot path writes through the bounded cache straight into
        // the store; there is no dump and no full in-memory tree.
        index.apply_scan_nodes(&[ScanNode {
            path: "/s".into(),
            parent: None,
            is_dir: true,
            size: Some(9),
            exact: true,
        }]);
        index.apply("/s", "/s", vec![entry("a")]);
        index.apply_measured_size("/s", 9, true);
        assert_eq!(index.node("/s").unwrap().size, Some(9));
        assert_eq!(index.children("/s").len(), 1);
        // Sync the fire-and-forget writes, then a fresh reader (the next
        // startup) sees the rows without any snapshot.
        index.recompute_all_sizes();
        let reopened = crate::folder_db::FolderDb::open(&db_path).unwrap();
        assert!(reopened.has_rows());
        assert_eq!(reopened.get_size("/s").unwrap().size, 9);
        assert_eq!(reopened.get_children("/s").len(), 1);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn snapshot_bytes_are_refused_after_a_spill() {
        let (index, _scratch) = spilled_index();
        assert!(index.snapshot_bytes().is_err());
        assert!(!index.snapshot_to(std::path::Path::new("/nonexistent/x.gz")).unwrap());
    }

    #[test]
    fn restore_switches_back_to_memory_and_drops_the_stale_index() {
        let scratch = unique_scratch("restore");
        let db_path = scratch.join("index.sqlite");
        let index = FolderIndex::default();
        index.apply("/x", "/x", vec![entry("a")]);
        index.apply_size("/x/a", 7, true);
        index.spill(&db_path).unwrap();
        spill_wait(&index);
        // A memory snapshot taken before the spill round-trips and reverts the
        // index to memory mode (the stale runtime index is dropped).
        let bytes = {
            let memory = FolderIndex::default();
            memory.apply("/x", "/x", vec![entry("a")]);
            memory.apply_size("/x/a", 7, true);
            memory.snapshot_bytes().unwrap()
        };
        index.restore_bytes(&bytes).unwrap();
        assert!(!index.is_spilled());
        assert_eq!(index.size("/x/a").size, Some(7));
        let db = crate::folder_db::FolderDb::open(&db_path).unwrap();
        assert!(!db.is_complete(), "the stale index must not shadow a restore");
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
