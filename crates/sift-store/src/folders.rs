//! The Store-owned folder index.
//!
//! File lists are a read model, not a scan by-product: views ask this index for
//! a listing, and a miss returns `Missing` instead of touching the filesystem.
//! The I/O side (fetch queue) fills the index and publishes a revision; every
//! consumer can subscribe and refresh from the same snapshot.

use sift_core::SizeQuality;
use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};
use std::path::{Path, PathBuf};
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

// Keep scan rows compact until first use. Paths share the directory prefix,
// and all names for a page share one allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ListingRows {
    Full(Vec<FolderEntry>),
    Scan(Arc<scan_write::Packed>),
}
impl ListingRows {
    fn expand(self, path: &str) -> Vec<FolderEntry> {
        match self {
            Self::Full(rows) => rows,
            Self::Scan(rows) => rows.expand(path),
        }
    }
}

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
    #[serde(default)]
    pub inode: u64,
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
    #[serde(default)]
    pub quality: SizeQuality,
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
    entries: ListingRows,
    at_ms: i64,
    /// Monotonic insertion counter for O(log n) LRU eviction.
    tick: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SizeRecord {
    size: u64,
    exact: bool,
    /// A complete measurement by the scanner or a Store size task.
    verified: bool,
    at_ms: i64,
    /// Direct file bytes of this directory, from its listing. Derived totals
    /// are `direct_files + sum(children)` so a directory never loses its own
    /// files, and recompute can repair an exact total that merely equals its
    /// child sum (4096 == 4096) by folding the files back in.
    direct_files: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SizeView {
    #[serde(default)]
    pub quality: SizeQuality,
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
    #[serde(default)]
    pub quality: SizeQuality,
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
    cold_edges: AtomicBool,
    /// True while the background dump is running.
    draining: AtomicBool,
    drained: std::sync::Condvar,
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
    slots: HashMap<String, usize>,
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
    analysis_invalid: AtomicBool,
    // Direct listings changed since the scan. Never use an old verdict for
    // a changed subtree or for an ancestor which would remove it recursively.
    changed_dirs: Mutex<BTreeSet<PathBuf>>,
    live_changes_lost: AtomicBool,
    /// Diffs found by an epoch-zero cold verification against the persisted
    /// snapshot. They block unattended cleanup (`has_changed_dirs`) but are
    /// not live changes relative to a path the user just marked from the
    /// current listing; explicit manual cleanup relies on the mark-time
    /// fingerprint plus the live revision gate for those.
    baseline_dirs: Mutex<BTreeSet<PathBuf>>,
    audit_unknown: AtomicBool,
    ack_errors: AtomicU64,
    rejected: Mutex<HashSet<String>>,
    /// Bumped whenever the rejected set actually changes. `observe_scope`
    /// asks for a summary on every changed revision; hashing and JSON-escaping
    /// thousands of paths each time was a watcher hotspot.
    rejected_generation: AtomicU64,
    rejected_cache: Mutex<Option<RejectedCache>>,
    has_live: AtomicBool,
    live: AtomicU64,
    visibility: std::sync::RwLock<()>,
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

/// Bounded view of rejected directories used by watcher/UI payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedSummary {
    /// Total rejected directories under the requested root.
    pub count: usize,
    /// A bounded sample of their paths (not necessarily all when truncated).
    pub sample: Vec<String>,
    /// True when `sample` omits at least one rejected path.
    pub truncated: bool,
    /// Order-independent digest of the complete rejected set.
    pub digest: u64,
}

#[derive(Debug)]
struct RejectedCache {
    generation: u64,
    root: PathBuf,
    summary: RejectedSummary,
}

impl Default for FolderIndex {
    fn default() -> Self {
        Self {
            analysis_invalid: AtomicBool::new(false),
            changed_dirs: Default::default(),
            live_changes_lost: AtomicBool::new(false),
            baseline_dirs: Default::default(),
            audit_unknown: AtomicBool::new(false),
            ack_errors: AtomicU64::new(0),
            listings: Mutex::new(HashMap::new()),
            rejected: Default::default(),
            rejected_generation: AtomicU64::new(0),
            rejected_cache: Default::default(),
            has_live: AtomicBool::new(false),
            live: AtomicU64::new(0),
            visibility: Default::default(),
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
                cold_edges: AtomicBool::new(false),
                draining: AtomicBool::new(false),
                drained: Default::default(),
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
    pub fn analysis_blocked(&self) -> bool {
        self.review_blocked() || self.has_changed_dirs()
    }
    pub fn has_changed_dirs(&self) -> bool {
        !self.changed_dirs.lock().unwrap().is_empty()
            || !self.baseline_dirs.lock().unwrap().is_empty()
    }
    pub fn review_blocked(&self) -> bool {
        self.audit_unknown.load(Ordering::Acquire) || self.analysis_invalid.load(Ordering::Acquire)
    }
    pub fn reset_analysis_scope(&self) {
        self.mark_analysis_invalid(true);
        self.changed_dirs.lock().unwrap().clear();
        self.live_changes_lost.store(false, Ordering::Release);
        self.baseline_dirs.lock().unwrap().clear();
    }
    pub fn changed_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: BTreeSet<PathBuf> = self.changed_dirs.lock().unwrap().clone();
        dirs.extend(self.baseline_dirs.lock().unwrap().iter().cloned());
        dirs.into_iter().collect()
    }
    /// The caller holds the scan generation gate. Fall back to a global
    /// invalidation if the bounded change history cannot cover every edit.
    pub fn note_changed_dirs(&self, dirs: &[String]) -> bool {
        let mut changed = self.changed_dirs.lock().unwrap();
        for dir in dirs {
            let path = Path::new(dir);
            if changed.contains(path) {
                continue;
            }
            if changed.len() >= 4096 {
                self.live_changes_lost.store(true, Ordering::Release);
                self.mark_analysis_invalid(true);
                return false;
            }
            changed.insert(path.to_owned());
        }
        true
    }
    /// Record a cold epoch-zero listing diff. It still blocks unattended
    /// cleanup, but `overlaps_change` stays reserved for live changes.
    pub fn note_baseline_dirs(&self, dirs: &[String]) -> bool {
        let mut baseline = self.baseline_dirs.lock().unwrap();
        for dir in dirs {
            let path = Path::new(dir);
            if baseline.contains(path) {
                continue;
            }
            if baseline.len() >= 4096 {
                self.mark_analysis_invalid(true);
                return false;
            }
            baseline.insert(path.to_owned());
        }
        true
    }
    pub fn overlaps_change(&self, path: &Path) -> bool {
        let changed = self.changed_dirs.lock().unwrap();
        path.ancestors().any(|p| changed.contains(p))
            || changed
                .range::<Path, _>((std::ops::Bound::Included(path), std::ops::Bound::Unbounded))
                .next()
                .is_some_and(|p| p.starts_with(path))
    }
    /// Epoch-zero manual cleanup checks the target subtree, excluding
    /// ancestor listings and cold baselines. Lost live history is unsafe
    /// even for an otherwise unchanged manual target.
    pub fn changed_within(&self, path: &Path) -> bool {
        let changed = self.changed_dirs.lock().unwrap();
        self.live_changes_lost.load(Ordering::Acquire)
            || changed
                .range::<Path, _>((std::ops::Bound::Included(path), std::ops::Bound::Unbounded))
                .next()
                .is_some_and(|p| p.starts_with(path))
    }
    pub fn mark_analysis_invalid(&self, b: bool) {
        self.analysis_invalid.store(b, Ordering::Release);
    }
    pub fn mark_audit_unknown(&self, b: bool) {
        self.audit_unknown.store(b, Ordering::Release);
    }
    pub fn reject(&self, path: &str) {
        self.invalidate(path);
        let mut denied = self.rejected.lock().unwrap();
        if denied.insert(path.to_owned()) {
            self.rejected_generation.fetch_add(1, Ordering::AcqRel);
        }
    }
    /// Permission state for the current scan only. Prefix lookalikes and
    /// sibling volumes must not leak into the active scope.
    pub fn rejected_under(&self, root: &std::path::Path) -> Vec<String> {
        let _view = self.visibility.read().unwrap();
        self.rejected
            .lock()
            .unwrap()
            .iter()
            .filter(|path| std::path::Path::new(path).starts_with(root))
            .cloned()
            .collect()
    }

    /// Whether `path` is a rejected directory, contains one, or sits inside
    /// one. Manual cleanup is scoped to the explicitly marked target, so an
    /// unrelated rejected branch elsewhere under the scope must not block it,
    /// while touching any part of a rejected branch still does.
    pub fn rejected_conflicts(&self, path: &std::path::Path) -> bool {
        let _view = self.visibility.read().unwrap();
        self.rejected
            .lock()
            .unwrap()
            .iter()
            .any(|rejected| {
                let rejected = std::path::Path::new(rejected);
                rejected.starts_with(path) || path.starts_with(rejected)
            })
    }

    /// Whether any directory under `root` is currently rejected. Does not
    /// clone the path set: a long-running watcher may accumulate thousands of
    /// transient read failures that must not be copied on every guard check.
    pub fn has_rejected_under(&self, root: &std::path::Path) -> bool {
        let _view = self.visibility.read().unwrap();
        self.rejected
            .lock()
            .unwrap()
            .iter()
            .any(|path| std::path::Path::new(path).starts_with(root))
    }

    /// A bounded, order-independent snapshot of the rejected paths under
    /// `root`, safe to serialize into periodic UI events. The UI needs the
    /// total count and a change digest; listing every path can reach megabytes
    /// on a long-running watcher and becomes an amplified JS/IPC payload.
    pub fn rejected_summary_under(&self, root: &std::path::Path) -> RejectedSummary {
        const SAMPLE_ENTRIES: usize = 64;
        // Budget the *JSON-encoded* sample, not raw path bytes: control
        // characters, quotes and backslashes expand up to 6x when serialized
        // and would otherwise let the payload cross WebKit's 16 KiB
        // shared-memory threshold. The ScopeStatus envelope has plenty of
        // headroom for the root path and counters below 16 KiB.
        const SAMPLE_JSON_BYTES: usize = 4096;
        let _view = self.visibility.read().unwrap();
        let rejected = self.rejected.lock().unwrap();
        let generation = self.rejected_generation.load(Ordering::Acquire);
        if let Some(cached) = self.rejected_cache.lock().unwrap().as_ref() {
            if cached.generation == generation && cached.root == root {
                return cached.summary.clone();
            }
        }
        let mut count = 0usize;
        let mut sample = Vec::new();
        let mut sample_json_bytes = 0usize;
        let mut truncated = false;
        let mut xor = 0u64;
        let mut sum = 0u64;
        for path in rejected
            .iter()
            .filter(|path| std::path::Path::new(path).starts_with(root))
        {
            count += 1;
            let mut hash = 0xcbf2_9ce4_8422_2325u64;
            for &byte in path.as_bytes() {
                hash ^= byte as u64;
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            xor ^= hash;
            sum = sum.wrapping_add(hash);
            let mut included = false;
            if sample.len() < SAMPLE_ENTRIES && sample_json_bytes < SAMPLE_JSON_BYTES {
                // Actual serialized length (includes JSON quotes and escapes).
                let encoded = serde_json::to_string(path)
                    .map(|encoded| encoded.len())
                    .unwrap_or(usize::MAX);
                if sample_json_bytes.saturating_add(encoded) <= SAMPLE_JSON_BYTES {
                    sample_json_bytes += encoded;
                    sample.push(path.clone());
                    included = true;
                }
            }
            if !included {
                truncated = true;
            }
        }
        let digest = xor
            .rotate_left(17)
            .wrapping_add(sum)
            ^ (count as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let summary = RejectedSummary {
            count,
            sample,
            truncated,
            digest,
        };
        *self.rejected_cache.lock().unwrap() = Some(RejectedCache {
            generation,
            root: root.to_owned(),
            summary: summary.clone(),
        });
        summary
    }

    fn unknown(&self, p: &str) -> SizeQuality {
        if self.rejected.lock().unwrap().contains(p) {
            SizeQuality::Rejected
        } else {
            SizeQuality::Partial
        }
    }
    pub fn live_revision(&self) -> u64 {
        self.live.load(Ordering::Acquire)
    }

    /// Publish a batch only after SQLite has committed every path. While a
    /// batch is in progress cache readers see either the old or new snapshot.
    pub fn reconcile_live(
        &self,
        expected: u64,
        updates: Vec<(String, Vec<FolderEntry>)>,
        rejected: &[String],
    ) -> Option<u64> {
        self.reconcile_observed(expected, updates, rejected, HashMap::new())
    }
    pub fn signature(&self, path: &str) -> Option<(i64, u64)> {
        self.db()?.signature(path)
    }
    pub fn reconcile_observed(
        &self,
        expected: u64,
        updates: Vec<(String, Vec<FolderEntry>)>,
        rejected: &[String],
        signatures: HashMap<String, u64>,
    ) -> Option<u64> {
        self.reconcile_with_summaries(expected, updates, rejected, signatures, HashMap::new())
    }

    /// For each summarized path the rows contain every direct subdirectory
    /// and no files. Only a completed read can supply the direct file bytes.
    pub fn reconcile_with_summaries(
        &self,
        expected: u64,
        mut updates: Vec<(String, Vec<FolderEntry>)>,
        rejected: &[String],
        signatures: HashMap<String, u64>,
        summaries: HashMap<String, u64>,
    ) -> Option<u64> {
        let _exclusive = self.visibility.write().unwrap();
        let _gate = self.spill.gate.lock().unwrap();
        if !summaries.is_empty()
            && (!self.is_spilled()
                || updates
                    .iter()
                    .any(|(p, rows)| summaries.contains_key(p) && rows.iter().any(|e| !e.is_dir)))
        {
            return None;
        }
        if updates.iter().any(|(p, rows)| {
            rows.iter().any(|e| {
                let entry = std::path::Path::new(&e.path);
                entry.parent() != Some(std::path::Path::new(p))
                    || entry.file_name().and_then(|s| s.to_str()) != Some(e.name.as_str())
            })
        }) || expected != self.live_revision()
        {
            return None;
        }
        let rev = self
            .revision
            .load(Ordering::Acquire)
            .max(self.size_revision.load(Ordering::Acquire))
            .max(expected)
            .checked_add(1)?;
        let refreshed: Vec<_> = updates.iter().map(|(p, _)| p.clone()).collect();
        updates.sort_by_key(|(p, _)| std::path::Path::new(p).components().count());
        if self.is_spilled() {
            self.flush_pending();
            let mut touched = HashSet::new();
            let mut parents = HashSet::new();
            for p in updates.iter().map(|r| &r.0).chain(rejected.iter()) {
                parents.insert(p.clone());
                touched.extend(
                    std::path::Path::new(p)
                        .ancestors()
                        .map(|p| p.to_string_lossy().into_owned()),
                );
            }
            let db = self.db()?;
            let removed = db.live(signatures, summaries, updates, rejected.to_owned(), rev)?;
            self.spill.cold_edges.store(true, Ordering::Release);
            let mut tree = self.tree.lock().unwrap();
            let mut listings = self.listings.lock().unwrap();
            for p in touched.iter().chain(removed.iter()) {
                tree.sizes.remove(p);
                tree.size_ticks.remove(p);
            }
            for p in parents.iter().chain(removed.iter()) {
                tree.children.remove(p);
                tree.children_ticks.remove(p);
                listings.remove(p);
            }
            let mut denied = self.rejected.lock().unwrap();
            let mut rejected_changed = false;
            for p in removed {
                rejected_changed |= denied.remove(&p);
                tree.nodes.remove(&p);
                tree.node_ticks.remove(&p);
            }
            if rejected_changed {
                self.rejected_generation.fetch_add(1, Ordering::AcqRel);
            }
        } else {
            // The memory-only index has no database. Hold the same reader
            // barrier through the complete bottom-up update.
            for (p, rows) in updates.into_iter().rev() {
                let dirs: Vec<_> = rows
                    .iter()
                    .filter(|e| e.is_dir)
                    .map(|e| e.path.clone())
                    .collect();
                let direct = rows
                    .iter()
                    .filter(|e| !e.is_dir)
                    .map(|e| e.size)
                    .sum::<u64>();
                self.apply_locked(&p, &p, rows, None);
                let sizes = self.sizes_for(&dirs);
                let total = sizes
                    .iter()
                    .fold(direct, |s, (_, r)| s.saturating_add(r.size));
                self.apply_size_locked(
                    &p,
                    total,
                    sizes.len() == dirs.len() && sizes.iter().all(|(_, r)| r.exact && r.verified),
                );
            }
            for p in rejected {
                self.listings.lock().unwrap().remove(p);
                self.remove_size_row(p);
                self.recompute_size_ancestors(p, rev, true);
            }
        }
        let revision = rev
            .max(self.revision.load(Ordering::Acquire))
            .max(self.size_revision.load(Ordering::Acquire));
        {
            let mut denied = self.rejected.lock().unwrap();
            let mut changed = false;
            for p in refreshed {
                changed |= denied.remove(&p);
            }
            let before = denied.len();
            denied.extend(rejected.iter().cloned());
            changed |= denied.len() != before;
            if changed {
                self.rejected_generation.fetch_add(1, Ordering::AcqRel);
            }
        }
        self.has_live.store(true, Ordering::Release);
        self.live.store(revision, Ordering::Release);
        self.revision.store(revision, Ordering::Release);
        self.size_revision.store(revision, Ordering::Release);
        self.snapshot_dirty.store(true, Ordering::Release);
        Some(revision)
    }

    /// Read the current view, falling back to the durable live revision.
    pub fn list(&self, requested: &str) -> ListingView {
        let _view = self.visibility.read().unwrap();
        let revision = self.revision.load(Ordering::Acquire);
        let listing = self.listings.lock().unwrap().get(requested).cloned();
        if listing.is_none() && self.is_spilled() && self.has_live.load(Ordering::Acquire) {
            if let Some((entries, at_ms, revision)) =
                self.db().and_then(|db| db.live_listing(requested))
            {
                return ListingView {
                    path: requested.into(),
                    resolved: requested.into(),
                    entries,
                    state: if now_ms() - at_ms <= LISTING_TTL_MS {
                        ListingState::Fresh
                    } else {
                        ListingState::Stale
                    },
                    revision,
                };
            }
        }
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
                    entries: listing.entries.expand(requested),
                    state,
                    revision,
                }
            }
        }
    }

    /// Apply a completed OS read and publish the new revision.
    ///
    /// `entries` is the *complete* listing of the directory: the engine's
    /// `DirectoryListed` and the fetch queue's `read_entries` always carry
    /// every entry. A complete listing reconciles the tree edges — directory
    /// children that disappeared on disk are removed (with their subtrees) so
    /// a cleared directory cannot keep showing a stale total, and partial
    /// truncations must never be passed here (they would guess-delete). The
    /// direct file bytes of the listing are recorded on the directory's size
    /// row so derived totals and the post-scan recompute never drop a
    /// directory's own files.
    pub fn apply(
        &self,
        requested: &str,
        resolved: &str,
        entries: Vec<FolderEntry>,
    ) -> FolderChange {
        let _gate = self.spill.gate.lock().unwrap();
        self.apply_locked(requested, resolved, entries, None)
    }

    /// The normal SQLite path uses bounded pages. Evict resident read caches
    /// after EOF because a subtree may have disappeared outside the cache.
    pub fn stage_scan_page(
        &self,
        path: &str,
        dirs: Vec<String>,
        first: bool,
        direct: Option<u64>,
    ) -> bool {
        let _view = self.visibility.write().unwrap();
        let _gate = self.spill.gate.lock().unwrap();
        self.flush_pending();
        let Some(db) = self.db() else {
            return false;
        };
        if !db.stage_page(path, dirs, first, direct) {
            return false;
        }
        if direct.is_some() {
            self.spill.cold_edges.store(true, Ordering::Release);
            self.listings
                .lock()
                .unwrap()
                .retain(|p, _| !std::path::Path::new(p).starts_with(path));
            {
                let mut denied = self.rejected.lock().unwrap();
                if denied.remove(path) {
                    self.rejected_generation.fetch_add(1, Ordering::AcqRel);
                }
            }
            let mut t = self.tree.lock().unwrap();
            t.nodes.clear();
            t.sizes.clear();
            t.children.clear();
            t.node_ticks.clear();
            t.size_ticks.clear();
            t.children_ticks.clear();
            t.node_heap.clear();
            t.size_heap.clear();
            t.children_heap.clear();
            self.size_revision.fetch_add(1, Ordering::AcqRel);
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        true
    }

    /// Only directory edges and direct file bytes survive multi-page reads.
    /// A future file listing is read on demand, never from an incomplete page.
    pub fn apply_streamed(&self, path: &str, dirs: Vec<FolderEntry>, direct: u64) {
        let _gate = self.spill.gate.lock().unwrap();
        self.apply_locked(path, path, dirs, Some(direct));
    }
    fn apply_locked(
        &self,
        requested: &str,
        resolved: &str,
        entries: Vec<FolderEntry>,
        streamed: Option<u64>,
    ) -> FolderChange {
        if self.has_live.load(Ordering::Acquire) && self.is_spilled() {
            if let Some(db) = self.db() {
                db.forget_live(Some(requested.to_owned()));
            }
        }
        {
            let mut denied = self.rejected.lock().unwrap();
            if denied.remove(requested) {
                self.rejected_generation.fetch_add(1, Ordering::AcqRel);
            }
        }
        // Direct file contribution of this listing.
        let direct_files: u64 = streamed.unwrap_or_else(|| {
            entries
                .iter()
                .filter(|entry| !entry.is_dir)
                .map(|entry| entry.size)
                .sum()
        });
        let new_child_dirs: Vec<String> = entries
            .iter()
            .filter(|entry| entry.is_dir)
            .map(|entry| entry.path.clone())
            .collect();
        let warm = self.tree.lock().unwrap().children.get(requested).cloned();
        let cold = warm.is_none() && self.spill.cold_edges.load(Ordering::Relaxed);
        let old_children = if cold {
            self.get_children_records(requested)
                .into_iter()
                .map(|(p, _)| p)
                .collect()
        } else {
            warm.unwrap_or_default()
        };
        let new_set: HashSet<String> = new_child_dirs.iter().cloned().collect();
        let vanished: Vec<String> = old_children
            .iter()
            .filter(|child| !new_set.contains(child.as_str()))
            .cloned()
            .collect();
        self.register_listing(requested, &entries);
        if !vanished.is_empty() {
            self.reconcile_vanished_children(requested, &vanished, &new_child_dirs);
        }
        let old = if self.spill.cold_edges.load(Ordering::Relaxed) {
            self.get_size(requested)
        } else {
            self.tree.lock().unwrap().sizes.get(requested).cloned()
        };
        let relisted = old.is_some() || !vanished.is_empty();
        let sizes = if relisted {
            self.sizes_for(&new_child_dirs)
        } else {
            self.sizes_lru_only(&new_child_dirs)
        };
        let known = sizes
            .iter()
            .filter(|(p, _)| !is_special_volume(p))
            .fold(direct_files, |sum, (_, r)| sum.saturating_add(r.size));
        if (relisted || direct_files != 0 || !sizes.is_empty())
            && !old.as_ref().is_some_and(|r| {
                r.exact && r.direct_files == direct_files && new_set == old_children
            })
        {
            let mut record = old.unwrap_or(SizeRecord {
                size: 0,
                exact: false,
                verified: false,
                at_ms: now_ms(),
                direct_files: 0,
            });
            let changed = new_set != old_children || record.direct_files != direct_files;
            if !record.exact || changed {
                record.size = known;
                record.exact = false;
                record.verified = false;
            }
            record.direct_files = direct_files;
            self.put_size(requested, record);
            if relisted && changed {
                let revision = self.next_revision();
                self.recompute_size_ancestors(requested, revision, true);
            }
        }
        self.snapshot_dirty.store(true, Ordering::Relaxed);
        if streamed.is_some() {
            self.listings.lock().unwrap().remove(requested);
        } else {
            self.renew_listing(requested, resolved, entries);
        }
        let revision = self.next_revision();
        let change = FolderChange {
            revision,
            path: requested.to_string(),
            resolved: resolved.to_string(),
        };
        let mut subscribers = self.subscribers.lock().unwrap();
        subscribers.retain(|sender| sender.send(change.clone()).is_ok());
        change
    }

    // Renew an evicted/expired listing without changing its measured size,
    // revision, or the validity of an analysis of the same contents.
    pub fn renew_listing(&self, requested: &str, resolved: &str, entries: Vec<FolderEntry>) {
        self.cache_listing(requested, resolved, ListingRows::Full(entries), now_ms());
    }
    fn cache_listing(&self, requested: &str, resolved: &str, entries: ListingRows, at_ms: i64) {
        let mut listings = self.listings.lock().unwrap();
        let mut evict_heap = self.evict_heap.lock().unwrap();
        if evict_heap.len() >= 2 * MAX_LISTINGS {
            *evict_heap = listings
                .iter()
                .map(|(p, l)| Reverse((l.tick, p.clone())))
                .collect();
        }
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
                entries,
                at_ms,
                tick,
            },
        );
        evict_heap.push(Reverse((tick, requested.to_string())));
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
        let mut rows: Vec<NodeRow> = Vec::new();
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
        let mut set = HashSet::new();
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

    /// Remove only confirmed vanished subtrees. A spilled cache can hold
    /// descendants without their parents, so invalidate by component prefix.
    fn reconcile_vanished_children(&self, parent: &str, vanished: &[String], kept: &[String]) {
        if self.is_spilled() {
            self.flush_pending();
            if let Some(db) = self.db() {
                db.reconcile_children(parent, kept.to_vec());
            }
        }
        let roots: HashSet<_> = vanished.iter().map(|s| std::path::Path::new(s)).collect();
        let keep = |p: &String| {
            !std::path::Path::new(p)
                .ancestors()
                .any(|a| roots.contains(a))
        };
        let mut tree = self.tree.lock().unwrap();
        tree.nodes.retain(|p, _| keep(p));
        tree.sizes.retain(|p, _| keep(p));
        tree.children.retain(|p, _| keep(p));
        tree.size_ticks.retain(|p, _| keep(p));
        tree.node_ticks.retain(|p, _| keep(p));
        tree.children_ticks.retain(|p, _| keep(p));
        drop(tree);
        self.listings.lock().unwrap().retain(|p, _| keep(p));
    }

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
                    direct_files: 0,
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
        let _view = self.visibility.read().unwrap();
        let node = self.get_node(path)?;
        let size = self.get_size(path);
        Some(NodeView {
            quality: size
                .as_ref()
                .map_or_else(|| self.unknown(path), |r| SizeQuality::observed(r.exact)),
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
        let _view = self.visibility.read().unwrap();
        let records = self.get_children_records(path);
        let child_paths: Vec<String> = records.iter().map(|(path, _)| path.clone()).collect();
        let sizes = self.sizes_for(&child_paths);
        let sizes: HashMap<&str, &SizeRecord> = sizes
            .iter()
            .map(|(path, record)| (path.as_str(), record))
            .collect();
        let mut out: Vec<NodeView> = records
            .into_iter()
            .map(|(path, node)| NodeView {
                quality: sizes
                    .get(path.as_str())
                    .map_or_else(|| self.unknown(&path), |r| SizeQuality::observed(r.exact)),
                path: path.clone(),
                name: node_name(&path),
                parent: node.parent.clone(),
                is_dir: node.is_dir,
                size: sizes.get(path.as_str()).map(|record| record.size),
                exact: sizes
                    .get(path.as_str())
                    .map(|record| record.exact)
                    .unwrap_or(false),
                purpose: node.purpose.clone(),
            })
            .collect();
        out.sort_by_key(|node| node.name.to_lowercase());
        out
    }

    pub fn evict_listings(&self) {
        self.listings.lock().unwrap().clear();
        self.evict_heap.lock().unwrap().clear();
    }
    /// Drop a listing so the next read is a miss, and drop the size record so
    /// a stale total is never served as fresh afterwards. The revision is
    /// deliberately unchanged: invalidation is not a content update; the next
    /// read re-fetches and the next recompute/measurement publishes the new
    /// value.
    pub fn invalidate(&self, requested: &str) {
        let _gate = self.spill.gate.lock().unwrap();
        self.listings.lock().unwrap().remove(requested);
        self.remove_size_row(requested);
        self.snapshot_dirty.store(true, Ordering::Relaxed);
    }

    /// Drop one size row (memory cache + spilled store) without touching
    /// node/listing state. Used by [`invalidate`] so a cleared directory
    /// cannot keep showing an old total.
    fn remove_size_row(&self, requested: &str) {
        {
            let mut tree = self.tree.lock().unwrap();
            tree.sizes.remove(requested);
            tree.size_ticks.remove(requested);
        }
        if self.is_spilled() {
            self.flush_pending();
            if let Some(db) = self.db() {
                db.delete_sizes(vec![requested.to_string()]);
                db.forget_live(Some(requested.to_string()));
            }
        }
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
        self.has_live.store(false, Ordering::Release);
        {
            let mut denied = self.rejected.lock().unwrap();
            if !denied.is_empty() {
                denied.clear();
                self.rejected_generation.fetch_add(1, Ordering::AcqRel);
            }
        }
        self.pending.lock().unwrap().nodes.clear();
        self.pending.lock().unwrap().sizes.clear();
        self.pending.lock().unwrap().slots.clear();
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
            let _ = db.clear();
            self.spill.cold_edges.store(false, Ordering::Relaxed);
        }
    }

    /// Read a folder total. Never performs I/O.
    pub fn size(&self, requested: &str) -> SizeView {
        let _view = self.visibility.read().unwrap();
        let revision = self.size_revision.load(Ordering::Acquire);
        let record = self.get_size(requested);
        match record {
            None => SizeView {
                quality: self.unknown(requested),
                path: requested.to_string(),
                size: None,
                exact: false,
                verified: false,
                state: ListingState::Missing,
                revision,
            },
            Some(record) => SizeView {
                quality: SizeQuality::observed(record.exact),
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
        let _view = self.visibility.read().unwrap();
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
                    quality: SizeQuality::observed(record.exact),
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
                    quality: self.unknown(path),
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
        let direct_files = if self.spill.cold_edges.load(Ordering::Relaxed) {
            self.get_size(path)
                .map(|record| record.direct_files)
                .unwrap_or(0)
        } else {
            self.tree
                .lock()
                .unwrap()
                .sizes
                .get(path)
                .map(|record| record.direct_files)
                .unwrap_or(0)
        };
        self.put_size(
            path,
            SizeRecord {
                size,
                exact,
                verified: exact,
                at_ms: now_ms(),
                direct_files,
            },
        );
        let revision = self.next_revision();
        let change = SizeChange {
            quality: SizeQuality::observed(exact),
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
                quality: SizeQuality::Partial,
                revision,
                path: path.to_string(),
                size,
                exact: false,
            };
        }
        let direct_files = self
            .get_size(path)
            .map(|record| record.direct_files)
            .unwrap_or(0);
        self.put_size(
            path,
            SizeRecord {
                size,
                exact: false,
                verified: false,
                at_ms: now_ms(),
                direct_files,
            },
        );
        let revision = self.next_revision();
        let change = SizeChange {
            quality: SizeQuality::Partial,
            revision,
            path: path.to_string(),
            size,
            exact: false,
        };
        let mut changes = vec![change.clone()];
        changes.extend(self.recompute_size_ancestors(path, revision, false));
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
        self.apply_size_locked(path, size, exact)
    }
    fn apply_size_locked(&self, path: &str, size: u64, exact: bool) -> SizeChange {
        let previous = self.get_size(path);
        let direct_files = self
            .get_size(path)
            .map(|record| record.direct_files)
            .unwrap_or(0);
        self.put_size(
            path,
            SizeRecord {
                size,
                exact,
                verified: exact,
                at_ms: now_ms(),
                direct_files,
            },
        );
        let revision = self.next_revision();
        let change = SizeChange {
            quality: SizeQuality::observed(exact),
            revision,
            path: path.to_string(),
            size,
            exact,
        };
        let mut changes = vec![change.clone()];
        changes.extend(self.recompute_size_ancestors(
            path,
            revision,
            previous.is_some_and(|r| r.size != size),
        ));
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
        let file_parent = self
            .get_node(path)
            .is_none()
            .then(|| parent_of(path))
            .flatten();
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
                if file_parent.as_ref() == Some(target) {
                    record.direct_files = record.direct_files.saturating_sub(bytes);
                }
                rows.push(SizeRow {
                    path: target.clone(),
                    size: record.size,
                    exact: record.exact,
                    verified: record.verified,
                    at_ms: record.at_ms,
                    direct_files: record.direct_files,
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
                let record = record_from_row(row);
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
                self.flush_pending();
                db.upsert_sizes(rows);
            }
        }
        self.snapshot_dirty.store(true, Ordering::Relaxed);
    }

    /// A known child changed after measurement. Replace its ancestors only
    /// with derived totals, marking incomplete contributions unverified.
    /// The first observation of a child
    /// alone is insufficient evidence to shrink an existing measurement.
    fn recompute_size_ancestors(
        &self,
        path: &str,
        revision: u64,
        changed: bool,
    ) -> Vec<SizeChange> {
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
            let replace = changed
                || self
                    .get_size(&parent)
                    .map(|record| !record.exact)
                    .unwrap_or(true);
            if replace {
                let direct_files = self
                    .get_size(&parent)
                    .map(|record| record.direct_files)
                    .unwrap_or(0);
                self.put_size(
                    &parent,
                    SizeRecord {
                        size: total.saturating_add(direct_files),
                        exact: false,
                        verified: false,
                        at_ms: now_ms(),
                        direct_files,
                    },
                );
                out.push(SizeChange {
                    quality: SizeQuality::Partial,
                    revision,
                    path: parent.clone(),
                    size: total.saturating_add(direct_files),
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
        let mut sizes = sizes; // working copy: healed children feed their parents
        let mut parents: Vec<(usize, String)> = children
            .keys()
            .map(|path| {
                (
                    std::path::Path::new(path).components().count(),
                    path.clone(),
                )
            })
            .collect();
        parents.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        let mut changes: Vec<String> = Vec::new();
        let mut updates: HashMap<String, SizeRecord> = HashMap::new();
        // Each directory follows all of its descendants, including the
        // root whose slash count is identical to a top-level directory.
        for (_, parent) in &parents {
            let Some(kids) = children.get(parent) else {
                continue;
            };
            if !kids
                .iter()
                .any(|child| !is_special_volume(child) && sizes.contains_key(child))
            {
                continue;
            }
            let direct_files = sizes
                .get(parent)
                .map(|record| record.direct_files)
                .unwrap_or(0);
            let total: u64 = kids
                .iter()
                .filter(|child| !is_special_volume(child))
                .filter_map(|child| sizes.get(child).map(|record| record.size))
                .sum::<u64>()
                .saturating_add(direct_files);
            let heal = match sizes.get(parent) {
                // Missing parent: derive from children.
                None => true,
                // A measured total includes the directory's own files, so
                // it is only repaired when it under-counts — including
                // the 4096 == 4096 case, where the stored total merely
                // equals the child sum because the direct files were
                // never folded in.
                Some(record) if record.exact => record.size < total,
                // Derived totals always become the exact child + file sum.
                Some(record) => record.size != total,
            };
            if !heal {
                continue;
            }
            sizes.insert(
                parent.clone(),
                SizeRecord {
                    size: total,
                    exact: false,
                    verified: false,
                    at_ms: now_ms(),
                    direct_files,
                },
            );
            updates.insert(
                parent.clone(),
                SizeRecord {
                    size: total,
                    exact: false,
                    verified: false,
                    at_ms: now_ms(),
                    direct_files,
                },
            );
            changes.push(parent.clone());
        }
        if !updates.is_empty() {
            let mut tree = self.tree.lock().unwrap();
            for (path, record) in &updates {
                tree.sizes.insert(path.clone(), record.clone());
            }
        }
        if !changes.is_empty() {
            let revision = self.next_revision();
            let mut subscribers = self.size_subscribers.lock().unwrap();
            for path in &changes {
                let size = updates.get(path).map(|record| record.size).unwrap_or(0);
                subscribers.retain(|sender| {
                    sender
                        .send(SizeChange {
                            quality: SizeQuality::Partial,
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

    /// Spilled form of [`recompute_all_sizes`]: one transaction over the store
    /// (no per-parent round trips), then the changed totals are written back
    /// to the cache and published.
    fn recompute_all_sizes_spilled(&self) -> usize {
        self.flush_pending();
        let Some(db) = self.db() else {
            return 0;
        };
        let changed = db.recompute_derived();
        if db.failed_write_count() != self.ack_errors.load(Ordering::Acquire) {
            self.evict_scan_cache();
            return 0;
        }
        if changed.is_empty() {
            return 0;
        }
        {
            let mut tree = self.tree.lock().unwrap();
            for (path, size) in &changed {
                if let Some(record) = tree.sizes.get_mut(path) {
                    record.size = *size;
                    record.exact = false;
                    record.verified = false;
                    record.at_ms = now_ms();
                }
            }
        }
        let revision = self.next_revision();
        let mut subscribers = self.size_subscribers.lock().unwrap();
        for (path, size) in &changed {
            subscribers.retain(|sender| {
                sender
                    .send(SizeChange {
                        quality: SizeQuality::Partial,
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
                    children
                        .entry(parent.clone())
                        .or_default()
                        .insert(path.clone());
                }
            }
            let mut sizes_map: HashMap<String, SizeRecord> = HashMap::new();
            for (path, row) in sizes {
                sizes_map.insert(path, record_from_row(&row));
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
                let rows = listing.entries.clone().expand(parent);
                let listed: HashSet<&str> = rows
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
            let direct_files = sizes
                .get(parent)
                .map(|record| record.direct_files)
                .unwrap_or(0);
            // A measured total legitimately exceeds the child-directory sum
            // (it includes direct files, tracked separately); only real
            // anomalies are flagged: a child without a size, an under-count
            // versus files + children, or a parent with known children/files
            // but no total of its own.
            let expected = child_sum.saturating_add(direct_files);
            let anomaly = missing > 0
                || stored.map(|value| value < expected).unwrap_or(false)
                || (stored.is_none() && expected > 0);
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

    // Called with the writer gate held. Sizes, listings and their parents
    // share the same sequence; the watcher cursor is independent.
    fn next_revision(&self) -> u64 {
        let rev = self.revision() + 1;
        self.revision.store(rev, Ordering::Release);
        self.size_revision.store(rev, Ordering::Release);
        rev
    }
    pub fn revision(&self) -> u64 {
        self.revision
            .load(Ordering::Acquire)
            .max(self.size_revision.load(Ordering::Acquire))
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
                    let _g = self.spill.gate.lock().unwrap();
                    self.spill.draining.store(false, Ordering::Release);
                    self.spill.drained.notify_all();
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
                let _g = self.spill.gate.lock().unwrap();
                self.spill.draining.store(false, Ordering::Release);
                self.spill.drained.notify_all();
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
        let cold = db.has_rows();
        let rev = db.revision();
        if rev != 0 {
            {
                let mut denied = self.rejected.lock().unwrap();
                *denied = db.rejected();
                self.rejected_generation.fetch_add(1, Ordering::AcqRel);
            }
        }
        self.has_live.store(rev != 0, Ordering::Release);
        self.live.store(rev, Ordering::Release);
        self.revision.fetch_max(rev, Ordering::Release);
        self.size_revision.fetch_max(rev, Ordering::Release);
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
        self.spill.cold_edges.store(cold, Ordering::Relaxed);
        self.spill.spilled.store(true, Ordering::Relaxed);
    }

    fn evict_scan_cache(&self) {
        self.spill.cold_edges.store(true, Ordering::Release);
        self.listings.lock().unwrap().clear();
        self.evict_heap.lock().unwrap().clear();
        let mut t = self.tree.lock().unwrap();
        t.nodes.clear();
        t.children.clear();
        t.sizes.clear();
        t.node_ticks.clear();
        t.size_ticks.clear();
        t.children_ticks.clear();
        t.node_heap.clear();
        t.children_heap.clear();
        t.size_heap.clear();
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
    fn put_node_rows(&self, mut rows: Vec<NodeRow>) {
        if rows.is_empty() {
            return;
        }
        let spilled = self.is_spilled();
        {
            let mut tree = self.tree.lock().unwrap();
            rows.retain(|row| {
                if tree.nodes.get(&row.path).is_some_and(|r| {
                    r.parent == row.parent && r.is_dir == row.is_dir && r.purpose == row.purpose
                }) {
                    return false;
                }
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
                true
            });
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
                let record = record_from_row(row);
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
        pending.nodes.extend(nodes);
        // A provisional contribution followed by a closed measurement
        // needs only one UPSERT if neither has yet been observed.
        for row in sizes {
            let next = pending.sizes.len();
            let slot = *pending.slots.entry(row.path.clone()).or_insert(next);
            if slot == next {
                pending.sizes.push(row);
            } else {
                pending.sizes[slot] = row;
            }
        }
        let rows = pending.nodes.len() + pending.sizes.len();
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
        pending.slots.clear();
        if let Some(db) = self.db() {
            let mut nodes = db.upsert_nodes(nodes);
            nodes.clear();
            let mut sizes = db.upsert_sizes(sizes);
            sizes.clear();
        }
    }

    /// Memory-only fallback for a single-root scan. Preserve the engine's
    /// measured totals and forget ancestors that were not remeasured.
    pub fn finish_memory_scan(&self, root: &std::path::Path) -> Result<(), String> {
        let _view = self.visibility.write().unwrap();
        let _gate = self.spill.gate.lock().unwrap();
        if self.db().is_some() {
            return Err("scan index changed during memory scan".into());
        }
        let mut tree = self.tree.lock().unwrap();
        for parent in root.ancestors().skip(1) {
            let path = parent.to_str().ok_or("invalid scan path")?;
            tree.sizes.remove(path);
            tree.size_ticks.remove(path);
        }
        Ok(())
    }

    pub fn finish_scan(&self) -> Result<(), String> {
        self.recompute_all_sizes();
        if self.commit_revision() {
            Ok(())
        } else {
            Err("scan index write or commit failed".into())
        }
    }

    pub fn commit_revision(&self) -> bool {
        let _gate = self.spill.gate.lock().unwrap();
        if !self.is_spilled() {
            return true;
        }
        self.flush_pending();
        let Some(db) = self.db() else { return false };
        let ok = db.commit_pending();
        if !ok {
            self.evict_scan_cache();
        }
        self.ack_errors
            .store(db.failed_write_count(), Ordering::Release);
        ok
    }

    /// Run one synchronous maintenance pass against the SQLite runtime index:
    /// prune stale/orphan rows + expired live listings, truncate the WAL, and
    /// (when `force_vacuum` or the freelist thresholds are met) VACUUM.
    /// Returns `None` when the index is still memory-only.
    pub fn maintain(&self, force_vacuum: bool) -> Option<crate::folder_db::MaintenanceReport> {
        let _gate = self.spill.gate.lock().unwrap();
        if !self.is_spilled() {
            return None;
        }
        self.flush_pending();
        let db = self.db()?;
        db.maintain(force_vacuum).into()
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
        let record = record_from_row(&row);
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
                    direct_files: record.direct_files,
                }],
            );
        }
    }

    fn put_children(&self, path: &str, set: HashSet<String>) {
        if self.is_spilled() && self.tree.lock().unwrap().children.len() >= SPILL_CACHE_CAP {
            self.spill.cold_edges.store(true, Ordering::Relaxed);
        }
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
        let rows = db.children_with_leaves(path);
        if rows.is_empty() {
            return None; // unknown, or a leaf that was never registered
        }
        let mut records = Vec::with_capacity(rows.len());
        {
            let mut tree = self.tree.lock().unwrap();
            let set: HashSet<String> = rows.iter().map(|(row, _)| row.path.clone()).collect();
            evict_if_full(&mut tree, MapKind::Children);
            tree.children.insert(path.to_string(), set);
            mark_inserted(&mut tree, MapKind::Children, path);
            // One indexed sibling batch proves which parents have no old
            // edges. Do not round-trip (and commit) once per leaf. A later
            // registration replaces the negative cache under the write gate.
            for (row, leaf) in rows {
                if leaf && !tree.children.contains_key(&row.path) {
                    evict_if_full(&mut tree, MapKind::Children);
                    tree.children.insert(row.path.clone(), HashSet::new());
                    mark_inserted(&mut tree, MapKind::Children, &row.path);
                }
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
            found.insert(path, record_from_row(&row));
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
        raw.extend_from_slice(b"SFTREE04");
        write_u32(&mut raw, listings.len() as u32);
        let mut ordered: Vec<(&String, &FolderListing)> = listings.iter().collect();
        ordered.sort_by(|a, b| a.0.cmp(b.0));
        for (path, listing) in ordered {
            write_str(&mut raw, path)?;
            write_str(&mut raw, &listing.resolved)?;
            write_i64(&mut raw, listing.at_ms);
            let ListingRows::Full(entries) = &listing.entries else {
                return Err("unexpected spilled listing".into());
            };
            write_u32(&mut raw, entries.len() as u32);
            for entry in entries {
                write_u64(&mut raw, entry.inode);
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
            write_u64(&mut raw, record.direct_files);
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
        decoder
            .read_to_end(&mut raw)
            .map_err(|error| error.to_string())?;
        if raw.len() < 8
            || (&raw[..8] != b"SFTREE02" && &raw[..8] != b"SFTREE03" && &raw[..8] != b"SFTREE04")
        {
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
                let inode = if &raw[..8] == b"SFTREE04" {
                    read_u64(&raw, &mut cursor)?
                } else {
                    0
                };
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
                    inode,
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
                    entries: ListingRows::Full(entries),
                    at_ms,
                    // Restored listings are re-ranked lazily on their next
                    // apply; the eviction heap starts empty.
                    tick: 0,
                },
            );
        }
        let size_count = read_u32(&raw, &mut cursor)? as usize;
        let mut sizes = HashMap::with_capacity(size_count);
        // SFTREE03 snapshots carry a per-size direct-files value after at_ms;
        // SFTREE02 (pre-direct-files) snapshots restore with direct_files = 0
        // and rely on a recompute to fold listings back in.
        let v03 = &raw[..8] != b"SFTREE02";
        for _ in 0..size_count {
            let path = read_str(&raw, &mut cursor)?;
            let record = SizeRecord {
                size: read_u64(&raw, &mut cursor)?,
                exact: read_u8(&raw, &mut cursor)? != 0,
                verified: read_u8(&raw, &mut cursor)? != 0,
                at_ms: read_i64(&raw, &mut cursor)?,
                direct_files: if v03 { read_u64(&raw, &mut cursor)? } else { 0 },
            };
            let mut record = record;
            if !v03 {
                if let Some(listing) = listings.get(&path) {
                    let ListingRows::Full(entries) = &listing.entries else {
                        unreachable!()
                    };
                    record.direct_files =
                        entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
                } else {
                    record.verified = false;
                    record.at_ms = 0;
                }
            }
            sizes.insert(path, record);
        }
        let purpose_count = read_u32(&raw, &mut cursor)? as usize;
        let mut purposes = HashMap::with_capacity(purpose_count);
        for _ in 0..purpose_count {
            purposes.insert(read_str(&raw, &mut cursor)?, read_str(&raw, &mut cursor)?);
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
            let ListingRows::Full(entries) = &listing.entries else {
                unreachable!()
            };
            let mut set = HashSet::with_capacity(entries.len());
            for entry in entries.iter().filter(|entry| entry.is_dir) {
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
        self.last_snapshot_ms
            .store(now_ms() as u64, Ordering::Relaxed);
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
        self.last_snapshot_ms
            .store(now_ms() as u64, Ordering::Relaxed);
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
fn record_from_row(row: &SizeRow) -> SizeRecord {
    SizeRecord {
        size: row.size,
        exact: row.exact,
        verified: row.verified,
        at_ms: row.at_ms,
        direct_files: row.direct_files,
    }
}

fn drain_and_swap(tree: &Arc<Mutex<TreeState>>, spill: &Arc<Spill>, db: &FolderDb) {
    let _gate = spill.gate.lock().unwrap();
    if let Err(err) = db.clear() {
        eprintln!("sift folder index: spill clear failed: {err}");
        spill.draining.store(false, Ordering::Release);
        spill.drained.notify_all();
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
            spill.draining.store(false, Ordering::Release);
            spill.drained.notify_all();
            return;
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
                    direct_files: record.direct_files,
                })
                .collect()
        };
        if rows.is_empty() {
            break;
        }
        if let Err(err) = db.dump_chunk(Vec::new(), rows) {
            eprintln!("sift folder index: spill size chunk failed: {err}");
            spill.draining.store(false, Ordering::Release);
            spill.drained.notify_all();
            return;
        }
        offset += CHUNK;
    }

    if let Err(err) = db.dump_done() {
        eprintln!("sift folder index: spill finish failed: {err}");
        spill.draining.store(false, Ordering::Release);
        spill.drained.notify_all();
        return;
    }
    if !db.commit_pending() {
        spill.draining.store(false, Ordering::Release);
        spill.drained.notify_all();
        return;
    }
    // Swap: reads now go to the (complete) store; the maps become caches.
    {
        let mut guard = tree.lock().unwrap();
        spill.cold_edges.store(node_count > 0, Ordering::Relaxed);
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
    spill.draining.store(false, Ordering::Release);
    spill.drained.notify_all();
    // The gate drops here: writes resume against the spilled index.
}

/// Stamp a key as freshly inserted and push it onto its map's eviction heap
/// (spilled mode only). Reads do not re-stamp, so eviction is first-in
/// first-out; that is enough because a full-volume scan inserts millions of
/// entries and any cached entry is short-lived until the scan ends anyway.
fn mark_inserted(tree: &mut TreeState, kind: MapKind, key: &str) {
    if tree.cap == usize::MAX
        || match kind {
            MapKind::Sizes => tree.size_ticks.contains_key(key),
            MapKind::Nodes => tree.node_ticks.contains_key(key),
            MapKind::Children => tree.children_ticks.contains_key(key),
        }
    {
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
            MapKind::Nodes => (
                tree.node_ticks.get(&key).copied() == Some(tick),
                &mut tree.node_ticks,
            ),
            MapKind::Sizes => (
                tree.size_ticks.get(&key).copied() == Some(tick),
                &mut tree.size_ticks,
            ),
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
            inode: 0,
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
    fn rejected_and_confirmed_zero_remain_distinct_after_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("quality.db");
        let make = || {
            let idx = FolderIndex::default();
            idx.enable_spilled(FolderDb::open(&path).unwrap());
            idx
        };
        let first = make();
        let parent_listing = || {
            vec![(
                "/r".into(),
                vec![FolderEntry {
                    inode: 0,
                    path: "/r/k".into(),
                    name: "k".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                }],
            )]
        };
        let rev = first
            .reconcile_observed(
                0,
                parent_listing(),
                &["/r/k".into()],
                HashMap::from([("/r".into(), 42)]),
            )
            .unwrap();
        assert_eq!(first.signature("/r"), None);
        drop(first);
        let idx = make();
        assert_eq!(idx.size("/r").quality, SizeQuality::Partial);
        assert_eq!(idx.size("/r/k").quality, SizeQuality::Rejected);
        assert_eq!(idx.size("/r/k").size, None);
        idx.reconcile_live(rev, vec![("/r/k".into(), vec![])], &[])
            .unwrap();
        assert_eq!(idx.size("/r/k").quality, SizeQuality::Exact);
        assert_eq!(idx.size("/r/k").size, Some(0));
        assert_eq!(idx.size("/r").quality, SizeQuality::Partial);
        assert!(!idx.size("/r").verified);
        assert_eq!(idx.list("/r").entries.len(), 1);
        idx.reconcile_observed(
            idx.live_revision(),
            parent_listing(),
            &[],
            HashMap::from([("/r".into(), 42)]),
        )
        .unwrap();
        assert_eq!(idx.size("/r").quality, SizeQuality::Exact);
        assert_eq!(idx.signature("/r"), Some((42, 0)));
    }

    #[test]
    fn streaming_never_deletes_before_last_page() {
        let (idx, _tmp) = spilled_index();
        idx.apply(
            "/s",
            "/s",
            vec![FolderEntry {
                inode: 0,
                path: "/s/old".into(),
                name: "old".into(),
                is_dir: true,
                size: 0,
                modified_ms: None,
            }],
        );
        idx.apply_size("/s/old", 42, true);
        assert!(idx.stage_scan_page("/s", vec!["/s/interrupted".into()], true, None));
        assert_eq!(idx.size("/s/old").size, Some(42));
        assert!(idx.stage_scan_page("/s", vec!["/s/a".into()], true, None));
        assert!(idx.stage_scan_page("/s", vec!["/s/b".into()], false, Some(24)));
        let paths: Vec<_> = idx.children("/s").into_iter().map(|n| n.path).collect();
        assert_eq!(paths, vec!["/s/a", "/s/b"]);
        assert_eq!(idx.size("/s/old").size, None);
        assert_eq!(idx.size("/s").size, Some(24));
        assert_eq!(idx.list("/s").state, ListingState::Missing);
    }

    #[test]
    fn live_batch_survives_reopen_and_rolls_back_all_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("live.db");
        let idx = FolderIndex::default();
        idx.enable_spilled(FolderDb::open(&path).unwrap());
        let file = |p: &str, size: u64| FolderEntry {
            inode: 0,
            name: "f".into(),
            path: format!("{p}/f"),
            is_dir: false,
            size,
            modified_ms: None,
        };
        let dir = |p: &str| FolderEntry {
            inode: 0,
            name: p.into(),
            path: format!("/r/{p}"),
            is_dir: true,
            size: 0,
            modified_ms: None,
        };
        let rev = idx
            .reconcile_live(
                0,
                vec![
                    ("/r".into(), vec![dir("a"), dir("b"), file("/r", 5)]),
                    ("/r/a".into(), vec![file("/r/a", 8)]),
                    ("/r/b".into(), vec![]),
                ],
                &[],
            )
            .unwrap();
        assert_eq!(idx.size("/r").size, Some(13));
        let mover = || {
            vec![
                ("/r/a".into(), vec![]),
                ("/r/b".into(), vec![file("/r/b", 12)]),
            ]
        };
        let sql = rusqlite::Connection::open(&path).unwrap();
        sql.execute_batch("CREATE TRIGGER fail_live BEFORE UPDATE ON meta WHEN NEW.key='revision' BEGIN SELECT RAISE(ABORT,'rollback');END;").unwrap();
        assert!(idx.reconcile_live(rev, mover(), &[]).is_none());
        assert_eq!(idx.size("/r/a").size, Some(8));
        assert!(idx.list("/r/b").entries.is_empty());
        sql.execute_batch("DROP TRIGGER fail_live").unwrap();
        let next = idx.reconcile_live(rev, mover(), &[]).unwrap();
        assert!(idx.reconcile_live(rev, mover(), &[]).is_none());
        drop(idx);
        let reopened = FolderIndex::default();
        reopened.enable_spilled(FolderDb::open(&path).unwrap());
        assert_eq!(reopened.live_revision(), next);
        for (p, n) in [("/r", 17), ("/r/a", 0), ("/r/b", 12)] {
            assert_eq!(reopened.list(p).revision, next);
            assert_eq!(reopened.size(p).revision, next);
            assert_eq!(reopened.size(p).size, Some(n));
        }
        assert_eq!(reopened.list("/r/b").entries, vec![file("/r/b", 12)]);
        assert_eq!(
            reopened.reconcile_live(next, vec![("/r".into(), vec![])], &[]),
            Some(next + 1)
        );
        assert_eq!(reopened.list("/r/b").state, ListingState::Missing);
        assert_eq!(reopened.size("/r").size, Some(0));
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
        assert_eq!(
            restored.node("/x/a").unwrap().purpose.as_deref(),
            Some("cache")
        );
        assert!(!restored.snapshot_dirty());
    }

    #[test]
    fn recompute_heals_the_4096_equals_child_sum_case() {
        // Item 187: a parent whose stored total merely equals its child sum
        // (4096 == 4096) used to be unfixable — the old heal rule only fired
        // on stored < child_sum. With the direct-file contribution tracked,
        // the recompute sees direct (4096) + child (4096) and repairs the
        // under-count even though stored == child sum.
        let index = FolderIndex::default();
        index.apply(
            "/p",
            "/p",
            vec![
                FolderEntry {
                    inode: 0,
                    name: "direct.bin".into(),
                    path: "/p/direct.bin".into(),
                    is_dir: false,
                    size: 4096,
                    modified_ms: None,
                },
                FolderEntry {
                    inode: 0,
                    name: "a".into(),
                    path: "/p/a".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                },
            ],
        );
        index.apply_size("/p/a", 4096, true);
        index.apply_size("/p", 4096, true);
        assert_eq!(index.size("/p").size, Some(4096));
        let healed = index.recompute_all_sizes();
        assert!(healed > 0, "the 4096 == 4096 under-count must be repaired");
        assert_eq!(index.size("/p").size, Some(8192));
        assert!(!index.size("/p").exact);
    }

    #[test]
    fn an_emptied_directory_reconciles_to_zero() {
        // A directory emptied on disk must display 0, not keep an old total:
        // the complete empty listing drops the vanished child edges and the
        // parent's size is debited by the removed subtree bytes.
        let index = FolderIndex::default();
        index.apply(
            "/p",
            "/p",
            vec![FolderEntry {
                inode: 0,
                name: "a".into(),
                path: "/p/a".into(),
                is_dir: true,
                size: 0,
                modified_ms: None,
            }],
        );
        index.apply_size("/p/a", 8192, true);
        index.apply_size("/p", 8192, true);
        assert_eq!(index.size("/p").size, Some(8192));
        index.apply("/p", "/p", vec![]);
        assert_eq!(index.size("/p").size, Some(0));
        index.recompute_all_sizes();
        assert_eq!(index.size("/p").size, Some(0));
        assert_eq!(index.list("/p").entries.len(), 0);
    }

    #[test]
    fn invalidate_drops_the_stale_size_record() {
        // Item 187 probe: invalidating a path must not leave its size served
        // as Fresh; the next read re-fetches instead of trusting a stale total.
        let index = FolderIndex::default();
        index.apply("/x", "/x", vec![entry("a")]);
        index.apply_size("/x/a", 4096, true);
        assert_eq!(index.size("/x/a").state, ListingState::Fresh);
        index.invalidate("/x/a");
        assert_eq!(index.size("/x/a").state, ListingState::Missing);
        assert_eq!(index.list("/x/a").state, ListingState::Missing);
    }

    #[test]
    fn a_spilled_relist_drops_stale_children_and_keeps_the_cleared_total() {
        // Probe scenario: a spilled index re-listed empty must not let the
        // stale child row resurrect the parent during recompute.
        let (index, _scratch) = spilled_index();
        index.apply(
            "/p",
            "/p",
            vec![FolderEntry {
                inode: 0,
                name: "a".into(),
                path: "/p/a".into(),
                is_dir: true,
                size: 0,
                modified_ms: None,
            }],
        );
        index.apply_size("/p/a", 8192, true);
        index.apply_size("/p", 4096, true);
        index.apply("/p", "/p", vec![]);
        index.apply_measured_size("/p", 0, true);
        index.recompute_all_sizes();
        // The stale child edge was reconciled away: the parent stays at 0 and
        // its listing is empty, matching the cleared directory (it must NOT
        // resurrect to the child's 8192, as it did before the fix). The only
        // healed row is the synthetic root "/" gaining a derived 0 total.
        assert_eq!(index.size("/p").size, Some(0));
        assert_eq!(index.list("/p").entries.len(), 0);
        assert!(index.validate().is_consistent());
    }

    #[test]
    fn an_exact_parent_is_not_replaced_by_child_sums() {
        let index = FolderIndex::default();
        index.apply(
            "/sum",
            "/sum",
            vec![
                FolderEntry {
                    inode: 0,
                    name: "file".into(),
                    path: "/sum/file".into(),
                    is_dir: false,
                    size: 10,
                    modified_ms: None,
                },
                FolderEntry {
                    inode: 0,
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
                    inode: 0,
                    name: "file".into(),
                    path: "/sum/file".into(),
                    is_dir: false,
                    size: 10,
                    modified_ms: None,
                },
                FolderEntry {
                    inode: 0,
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
                    inode: 0,
                    name: "xiaocy".into(),
                    path: "/Users/xiaocy".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                },
                FolderEntry {
                    inode: 0,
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
                    inode: 0,
                    name: "Data".into(),
                    path: "/System/Volumes/Data".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                },
                FolderEntry {
                    inode: 0,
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
                inode: 0,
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
                inode: 0,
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
                    inode: 0,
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
        // The derived parent total is direct files + directory children, so
        // the listing's file bytes are never lost to a child-only sum.
        assert_eq!(index.size("/x").size, Some(150));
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
                    inode: 0,
                    name: "xiaocy".into(),
                    path: "/Users/xiaocy".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                },
                FolderEntry {
                    inode: 0,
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
                    inode: 0,
                    name: "Library".into(),
                    path: "/Users/xiaocy/Library".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: None,
                },
                FolderEntry {
                    inode: 0,
                    name: "report.pdf".into(),
                    path: "/Users/xiaocy/report.pdf".into(),
                    is_dir: false,
                    size: 2048,
                    modified_ms: None,
                },
            ],
        );
        // The scan reports every directory's measured total. Measured totals
        // include the directory's direct files, so they are consistent with
        // the listing-derived numbers: xiaocy = report.pdf (2048) + Library
        // (4096); Users = notes.txt (12) + xiaocy (6144).
        index.apply_measured_size("/Users", 6156, true);
        index.apply_measured_size("/Users/xiaocy", 6144, true);
        index.apply_measured_size("/Users/xiaocy/Library", 4096, true);
        // Only the directories are indexed: two files in the listings must not
        // inflate nodes/sizes.
        assert_eq!(index.children("/Users").len(), 1);
        assert_eq!(index.children("/Users/xiaocy").len(), 1);
        assert!(index.node("/Users/notes.txt").is_none());
        assert!(index.node("/Users/xiaocy/report.pdf").is_none());
        assert_eq!(index.size("/Users/notes.txt").state, ListingState::Missing);
        assert_eq!(index.size("/Users/xiaocy").size, Some(6144));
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
                inode: 0,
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
    fn change_history_overflow_blocks_review_until_a_new_scan() {
        let index = FolderIndex::default();
        let dirs = (0..4096).map(|n| format!("/scan/{n}")).collect::<Vec<_>>();
        assert!(index.note_changed_dirs(&dirs));
        assert!(index.note_changed_dirs(&dirs[..1]));
        assert!(!index.review_blocked());
        assert!(!index.note_changed_dirs(&["/scan/overflow".into()]));
        assert!(index.review_blocked());
        assert_eq!(index.changed_dirs().len(), dirs.len());
        assert!(index.changed_within(Path::new("/scan/overflow")));
        index.reset_analysis_scope();
        assert!(!index.changed_within(Path::new("/scan/overflow")));
        assert!(index.changed_dirs().is_empty());
        assert!(index.review_blocked());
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
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut gate = index.spill.gate.lock().unwrap();
        while !index.is_spilled() {
            assert!(
                index.spill.draining.load(Ordering::Acquire),
                "spill stopped before completing"
            );
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "spill did not complete within 30 seconds");
            gate = index
                .spill
                .drained
                .wait_timeout(gate, remaining)
                .unwrap()
                .0;
        }
    }

    fn spilled_index() -> (FolderIndex, tempfile::TempDir) {
        let scratch = tempfile::tempdir().unwrap();
        let index = FolderIndex::default();
        index.spill(&scratch.path().join("index.sqlite")).unwrap();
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
        assert_eq!(
            reopened.node("/x/a").unwrap().purpose.as_deref(),
            Some("cache")
        );
        // Listings were not spilled; a miss falls back to the fetch queue.
        assert_eq!(reopened.list("/x").state, ListingState::Missing);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn cold_edges_are_reconciled_and_direct_bytes_propagate_after_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("nested.sqlite");
        let idx = FolderIndex::default();
        let row = |p: &str, is_dir| FolderEntry {
            inode: 0,
            name: node_name(p),
            path: p.to_owned(),
            is_dir,
            size: if is_dir { 0 } else { 4096 },
            modified_ms: None,
        };
        idx.apply("/x", "/x", vec![row("/x/a", true), row("/x/f", false)]);
        idx.apply(
            "/x/a",
            "/x/a",
            vec![row("/x/a/b", true), row("/x/a/f", false)],
        );
        for p in ["/x", "/x/a", "/x/a/b"] {
            idx.apply_measured_size(p, 4096, true);
        }
        idx.spill(&db_path).unwrap();
        spill_wait(&idx);
        idx.recompute_all_sizes();
        assert_eq!(idx.size("/x").size, Some(12288));
        drop(idx);
        let cold = FolderIndex::default();
        cold.enable_spilled(FolderDb::open(&db_path).unwrap());
        cold.apply("/x/a", "/x/a", vec![]);
        assert!(cold.commit_revision());
        let reopened = FolderIndex::default();
        reopened.enable_spilled(FolderDb::open(&db_path).unwrap());
        assert!(reopened.node("/x/a/b").is_none());
        assert_eq!(reopened.size("/x/a").size, Some(0));
        assert_eq!(reopened.size("/x").size, Some(4096));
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
        assert!(!index
            .snapshot_to(std::path::Path::new("/nonexistent/x.gz"))
            .unwrap());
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
        assert!(
            !db.is_complete(),
            "the stale index must not shadow a restore"
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn rejected_summary_cache_invalidates_on_set_changes() {
        let root = std::path::Path::new("/Synthetic/Cache");
        let other_root = std::path::Path::new("/Synthetic/Other");
        // Build every path through `Path::join` so the test uses the
        // platform's separator (Windows would otherwise mix `\` and `/`).
        let under_root = |suffix: &str| root.join(suffix).to_string_lossy().into_owned();
        let idx = FolderIndex::default();
        for i in 0..256 {
            idx.reject(&under_root(&format!("d{i:03}")));
        }
        let first = idx.rejected_summary_under(root);
        assert_eq!(first.count, 256);
        assert_eq!(idx.rejected_summary_under(root), first);
        // Rejecting an existing path is not a set change.
        idx.reject(&under_root("d000"));
        assert_eq!(idx.rejected_summary_under(root), first);

        idx.reject(&other_root.join("x").to_string_lossy());
        let other = idx.rejected_summary_under(other_root);
        assert_eq!(other.count, 1);
        assert_eq!(idx.rejected_summary_under(root), first);

        idx.reject(&under_root("extra"));
        let added = idx.rejected_summary_under(root);
        assert_eq!(added.count, 257);
        assert_ne!(added.digest, first.digest);

        // A refreshed listing removes the rejected path from the set.
        let d001 = under_root("d001");
        idx.apply(&d001, &d001, vec![]);
        let applied = idx.rejected_summary_under(root);
        assert_eq!(applied.count, 256);
        assert_ne!(applied.digest, added.digest);

        let d002 = under_root("d002");
        idx.reconcile_live(
            idx.live_revision(),
            vec![(d002.clone(), vec![])],
            &[],
        )
        .unwrap();
        let refreshed = idx.rejected_summary_under(root);
        assert_eq!(refreshed.count, 255);
        assert_ne!(refreshed.digest, applied.digest);

        idx.reconcile_observed(
            idx.live_revision(),
            vec![],
            &[d002],
            HashMap::new(),
        )
        .unwrap();
        let readded = idx.rejected_summary_under(root);
        assert_eq!(readded.count, 256);
        assert_ne!(readded.digest, refreshed.digest);

        idx.clear();
        let cleared = idx.rejected_summary_under(root);
        assert_eq!(cleared.count, 0);
        assert!(cleared.sample.is_empty());
        assert!(!cleared.truncated);
    }

    #[test]
    fn rejected_summary_invalidates_after_scan_writer_finish() {
        let scratch = unique_scratch("scan-finish-rejected");
        let db_path = scratch.join("index.sqlite");
        let root = std::path::Path::new("/Synthetic/Scan");
        let idx = FolderIndex::default();
        idx.enable_spilled(FolderDb::open(&db_path).unwrap());
        let old1 = root.join("old1").to_string_lossy().into_owned();
        let old2 = root.join("old2").to_string_lossy().into_owned();
        let new1 = root.join("new1").to_string_lossy().into_owned();
        idx.reject(&old1);
        idx.reject(&old2);
        let before = idx.rejected_summary_under(root);
        assert_eq!(before.count, 2);

        let mut writer = idx.begin_scan().unwrap().unwrap();
        writer.reject(&new1).unwrap();
        writer.finish().unwrap();

        assert_eq!(idx.rejected_under(root), vec![new1.clone()]);
        let after = idx.rejected_summary_under(root);
        assert_eq!(after.count, 1, "cached summary must not survive finish");
        assert_eq!(after.sample, vec![new1]);
        assert_ne!(after.digest, before.digest);
        assert_eq!(idx.rejected_summary_under(root), after);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn rejected_summary_is_bounded_order_independent_and_change_sensitive() {
        let root = std::path::Path::new("/Synthetic/Summary");
        let make = |forward: bool| {
            let idx = FolderIndex::default();
            let mut paths: Vec<String> = (0..300)
                .map(|i| root.join(format!("segment-{i:03}/child")).to_string_lossy().into_owned())
                .collect();
            if !forward {
                paths.reverse();
            }
            for path in paths {
                idx.reject(&path);
            }
            idx
        };
        let a = make(true);
        let b = make(false);
        let sa = a.rejected_summary_under(root);
        let sb = b.rejected_summary_under(root);
        assert_eq!(sa.count, 300);
        assert_eq!(sa.digest, sb.digest, "digest must not depend on hash iteration order");
        assert!(sa.truncated, "300 paths exceed the bounded sample");
        assert!(sa.sample.len() <= 64);
        assert!(sa
            .sample
            .iter()
            .map(|p| serde_json::to_string(p).unwrap().len())
            .sum::<usize>()
            <= 4096);
        assert!(a.has_rejected_under(root));
        assert!(!a.has_rejected_under(std::path::Path::new("/Synthetic/Other")));

        let before = sa.digest;
        a.reject("/Synthetic/Summary/segment-extra/child");
        let changed = a.rejected_summary_under(root);
        assert_eq!(changed.count, 301);
        assert_ne!(changed.digest, before);
        assert!(!a.rejected_under(root).is_empty());
    }

    #[test]
    fn rejected_summary_bounds_json_after_escapes_for_many_control_paths() {
        let root = std::path::Path::new("/Synthetic/Summary");
        for (label, suffix) in [
            ("control", format!("{}{}", "\u{1}".repeat(60), "tail")),
            ("quotes", format!("{}{}", "\"\\".repeat(60), "tail")),
            ("unicode", "控制\u{1}\"\\-路径".repeat(12)),
        ] {
            let idx = FolderIndex::default();
            for i in 0..5000 {
                idx.reject(&root.join(format!("{suffix}-{i:05}")).to_string_lossy());
            }
            let summary = idx.rejected_summary_under(root);
            assert_eq!(summary.count, 5000, "{label}");
            assert!(summary.truncated, "{label}");
            assert!(summary.sample.len() <= 64, "{label}");
            let encoded: usize = summary
                .sample
                .iter()
                .map(|p| serde_json::to_string(p).unwrap().len())
                .sum();
            assert!(
                encoded <= 4096,
                "{label}: serialized sample must stay within budget, got {encoded}"
            );
            let scope = serde_json::json!({
                "epoch": 7,
                "root": root,
                "bytes": 123u64,
                "exact": false,
                "rejected": summary.sample,
                "rejectedCount": summary.count,
                "rejectedTruncated": summary.truncated,
                "rejectedDigest": format!("{:016x}", summary.digest),
            });
            let json = serde_json::to_vec(&scope).unwrap();
            assert!(
                json.len() < 16_384,
                "{label}: scope JSON must stay below 16 KiB, got {}",
                json.len()
            );

            // Digest stays order-independent and change-sensitive for these
            // escaped paths as well.
            let other = FolderIndex::default();
            for i in (0..5000).rev() {
                other.reject(&root.join(format!("{suffix}-{i:05}")).to_string_lossy());
            }
            assert_eq!(
                summary.digest,
                other.rejected_summary_under(root).digest,
                "{label}: digest must be order-independent"
            );
            idx.reject(&root.join(format!("{suffix}-extra")).to_string_lossy());
            assert_ne!(
                idx.rejected_summary_under(root).digest,
                summary.digest,
                "{label}: digest must change when the set changes"
            );
        }
    }
}

#[path = "scan_write.rs"]
mod scan_write;
pub use scan_write::{ScanMetrics, ScanWrite};
