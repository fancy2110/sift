//! The scan engine.
//!
//! ## Shape
//!
//! A coordinator thread owns the [`ScanTree`] and every byte counter; a pool of
//! dumb worker threads owns the I/O. Workers pull jobs from a priority queue
//! (owned by the coordinator, which is the only writer), read directories with
//! the platform's fastest bulk enumeration, and hand the raw entries back. The
//! coordinator never touches the filesystem and the workers never touch the
//! tree, so the tree needs no locks of its own — one `Mutex` around it exists
//! only for the UI to read live state.
//!
//! ```text
//!        priority queue (coordinator-owned)
//!           ▲      │ dispatch (bounded by worker count)
//!           │      ▼
//!      coordinator     workers ── read_dir / getattrlistbulk ──► raw entries
//!      (builds tree,   │  (N threads, I/O-bound)
//!       publishes)     └────────────────────────────────────────► coordinator
//! ```
//!
//! ## Priorities
//!
//! The focus directory is published within milliseconds of `scan()` returning
//! because the queue is a heap keyed by [`crate::priority::category`]: the
//! focus (0) beats its ancestors (1), which beat its siblings (2), which beat
//! its descendants (3), which beat everything else (4). The user's current
//! directory is usable long before the volume finishes.
//!
//! ## Budgets
//!
//! [`sift_core::TreeConfig`] caps node records and depth. A directory refused
//! by a budget is still walked — as a *size-only* job that sums bytes on the
//! worker without creating tree nodes — so totals stay exact while memory stays
//! bounded.
//!
//! ## Correctness notes
//!
//! * Hardlinked files are counted once per (device, inode) when enabled.
//! * Logical and physical bytes are tracked separately and never conflated.
//! * A directory's size is final the moment its last child closes, and it is
//!   rolled into its parent exactly once ([`sift_core::ScanTree::close_dir`] is
//!   idempotent).

use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use sift_core::id::{FileId, NodeKey};
use sift_core::tree::NONE;
use sift_core::{
    ByteSize, DirCloseStatus, DirectoryEntry, DirectorySummary, Progress, ScanEvent, ScanId,
    ScanOutcome, ScanPolicy, ScanRequest, ScanTree, TreeConfig,
};
#[cfg(unix)]
use sift_platform::dir::close_raw_fd;
use sift_platform::dir::{
    read_chunked, read_chunked_untracked, BulkBuffer, ChildFdMap, DirReader, PreviewRoot, RawEntry,
    ReadErrorKind, ReadOutcome,
};

use crate::priority::{category, JobKind, OrdDir, QueuedDir};

static WORKER_BUSY_NS: AtomicU64 = AtomicU64::new(0);
static COORD_PROCESS_NS: AtomicU64 = AtomicU64::new(0);

/// Diagnostics: aggregate worker busy time and coordinator processing time.
pub fn timing_stats() -> (u64, u64) {
    (
        WORKER_BUSY_NS.load(AtomicOrdering::Relaxed),
        COORD_PROCESS_NS.load(AtomicOrdering::Relaxed),
    )
}

/// Reset the timing accumulators (bench harness, before each run).
pub fn reset_timing_stats() {
    WORKER_BUSY_NS.store(0, AtomicOrdering::Relaxed);
    COORD_PROCESS_NS.store(0, AtomicOrdering::Relaxed);
}
use crate::journal::{ClosedDir, DiscoveredDir, NullJournal, ScanJournal};
use sift_core::scan::AdoptedNode;

/// How often the coordinator publishes interim progress and size updates.
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// The engine. Cheap to create and share.
#[derive(Debug, Clone)]
pub struct ScanEngine {
    #[cfg(test)]
    await_skip: bool,
    frames: usize,
    workers: usize,
}

/// A running scan: the event stream, the live tree, and the control handles.
pub struct ScanHandle {
    pub scan_id: ScanId,
    /// Events from the coordinator, drained by an adapter thread or task.
    pub events: EventStream,
    /// The tree as it grows. Lock briefly to read; the coordinator mutates
    /// under the same lock.
    pub tree: Arc<Mutex<ScanTree>>,
    cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    focus: Arc<Mutex<PathBuf>>,
    focus_generation: Arc<AtomicU64>,
    permission_tx: crossbeam_channel::Sender<PermissionDecision>,
    stop: Arc<AtomicBool>,
    /// Set when the coordinator thread exits. Kept public for cheap polling;
    /// [`ScanHandle::join`] blocks on the paired signal instead of spinning.
    pub finished: Arc<AtomicBool>,
    completion: Arc<CompletionSignal>,
}

/// A parking-lot completion signal: waiters block on a condvar instead of
/// burning a core with `yield_now` while a full-volume scan runs.
struct CompletionSignal {
    done: Mutex<bool>,
    notified: Condvar,
}

impl CompletionSignal {
    fn new() -> Self {
        Self {
            done: Mutex::new(false),
            notified: Condvar::new(),
        }
    }

    /// Idempotent; safe to call from every coordinator exit path.
    fn mark(&self) {
        let mut done = self.done.lock().unwrap();
        *done = true;
        self.notified.notify_all();
    }

    fn wait(&self) {
        let mut done = self.done.lock().unwrap();
        while !*done {
            done = self.notified.wait(done).unwrap();
        }
    }
}

/// A cloneable control handle for a running scan.
///
/// Separated from [`ScanHandle`] because the event receiver is single-consumer:
/// a supervisor (a UI state object, an IPC layer) needs to cancel and re-focus a
/// scan without owning the stream, and can hold this instead.
#[derive(Clone)]
pub struct ScanControl {
    scan_id: ScanId,
    cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    focus: Arc<Mutex<PathBuf>>,
    focus_generation: Arc<AtomicU64>,
    permission_tx: crossbeam_channel::Sender<PermissionDecision>,
    /// Set to make the lingering coordinator end its post-completion wait.
    stop: Arc<AtomicBool>,
}

/// A user decision fed back to an authorization-pending directory.
#[derive(Debug, Clone)]
pub struct PermissionDecision {
    /// Node key (the front end's node id) of the parked directory.
    pub key: String,
    /// `true` — access granted, re-walk the directory;
    /// `false` — the user explicitly skipped it.
    pub granted: bool,
    /// When granted, the folder the user actually selected in the panel. May be
    /// an ancestor of the parked directory (e.g. `~/Library`), in which case
    /// its TCC grant covers every other parked directory below it.
    pub granted_path: Option<String>,
}

impl ScanControl {
    /// The scan run this control belongs to; lets an adapter ignore stale
    /// handles from a scan that has since been replaced.
    pub fn scan_id(&self) -> ScanId {
        self.scan_id
    }

    /// End the coordinator's post-completion authorization wait, if it is in
    /// one. Used when a new scan replaces this one and the old handle lingers.
    pub fn shutdown(&self) {
        self.stop.store(true, AtomicOrdering::SeqCst);
    }

    /// Ask the scan to stop soon. Workers finish their current directory read,
    /// then drain; a `Finished { outcome: Cancelled }` event follows.
    pub fn cancel(&self) {
        self.cancel.store(true, AtomicOrdering::SeqCst);
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(AtomicOrdering::SeqCst)
    }

    /// Pause discovery. Jobs already dispatched finish (so sizes stay exact),
    /// but no new directories are dispatched until [`ScanControl::resume`].
    pub fn pause(&self) {
        self.paused.store(true, AtomicOrdering::SeqCst);
    }

    /// Resume a paused scan.
    pub fn resume(&self) {
        self.paused.store(false, AtomicOrdering::SeqCst);
    }

    /// Whether discovery is currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(AtomicOrdering::SeqCst)
    }

    /// Move the scan's priority to `focus` for directories not yet queued.
    pub fn set_focus(&self, focus: impl Into<PathBuf>) {
        *self.focus.lock().unwrap() = focus.into();
        self.focus_generation.fetch_add(1, AtomicOrdering::SeqCst);
    }

    /// The focus the scan is currently prioritizing.
    pub fn focus(&self) -> PathBuf {
        self.focus.lock().unwrap().clone()
    }

    /// Feed back the user's decision on an authorization prompt. Fails only
    /// when the scan has already ended.
    pub fn resolve_permission(
        &self,
        key: impl Into<String>,
        granted: bool,
        granted_path: Option<String>,
    ) -> Result<(), crossbeam_channel::SendError<PermissionDecision>> {
        self.permission_tx.send(PermissionDecision {
            key: key.into(),
            granted,
            granted_path,
        })
    }
}

impl std::fmt::Debug for ScanControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanControl")
            .field("focus", &self.focus())
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl ScanHandle {
    /// A cloneable control handle, for a supervisor that does not own the events.
    pub fn control(&self) -> ScanControl {
        ScanControl {
            scan_id: self.scan_id,
            cancel: Arc::clone(&self.cancel),
            paused: Arc::clone(&self.paused),
            focus: Arc::clone(&self.focus),
            focus_generation: Arc::clone(&self.focus_generation),
            permission_tx: self.permission_tx.clone(),
            stop: Arc::clone(&self.stop),
        }
    }

    /// Ask the scan to stop soon. Workers finish their current directory read,
    /// then drain; a `Finished { outcome: Cancelled }` event follows.
    pub fn cancel(&self) {
        self.control().cancel();
    }

    /// Move the scan's priority to `focus` for directories not yet queued.
    pub fn set_focus(&self, focus: impl Into<PathBuf>) {
        self.control().set_focus(focus);
    }

    /// Block until the coordinator finishes. Returns the outcome.
    pub fn join(&self) -> ScanOutcome {
        // Park on the condvar; a yield-loop here pins a (possibly main)
        // thread at 100% CPU for the minutes a full-volume scan takes.
        let mut last = ScanOutcome::Failed;
        while !self.finished.load(AtomicOrdering::Acquire) {
            if let Ok(ScanEvent::Finished { outcome, .. }) =
                self.events.recv_timeout(Duration::from_millis(5))
            {
                last = outcome;
                break;
            }
        }
        self.completion.wait();
        while let Ok(event) = self.events.try_recv() {
            if let ScanEvent::Finished { outcome, .. } = event {
                last = outcome;
            }
        }
        last
    }
}

impl Default for ScanEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ScanEngine {
    pub fn new() -> Self {
        Self {
            #[cfg(test)]
            await_skip: false,
            frames: 64,
            workers: sift_platform::recommended_scan_workers(),
        }
    }

    /// An engine pinned to `workers` threads, for tests and constrained boxes.
    pub fn with_workers(workers: usize) -> Self {
        Self {
            #[cfg(test)]
            await_skip: false,
            frames: 64,
            workers: workers.clamp(1, 64),
        }
    }

    /// Start scanning `request`. Returns immediately; events arrive on the
    /// handle's receiver from a background coordinator.
    pub fn scan(&self, request: ScanRequest) -> std::io::Result<ScanHandle> {
        self.scan_with_journal(request, Arc::new(NullJournal))
    }

    /// Start scanning with an explicit resume journal. With [`NullJournal`]
    /// this is a plain scan; with a durable journal an interrupted scan is
    /// reused only after the journal verifies event continuity and identity.
    pub fn scan_with_journal(
        &self,
        request: ScanRequest,
        journal: Arc<dyn ScanJournal>,
    ) -> std::io::Result<ScanHandle> {
        self.start(request, journal, None)
    }

    /// A pinned directory, no journal, no realpath focus lookup, no writable
    /// probe, and no post-scan permission refresh. Both worker paths use the
    /// same constrained reader, including subtrees beyond the arena budget.
    pub fn preview(&self, id: ScanId, scope: Arc<PreviewRoot>) -> std::io::Result<ScanHandle> {
        let request = ScanRequest::new(id, scope.path()).with_policy(ScanPolicy::thorough());
        self.start(request, Arc::new(NullJournal), Some(scope))
    }

    fn start(
        &self,
        request: ScanRequest,
        journal: Arc<dyn ScanJournal>,
        scope: Option<Arc<PreviewRoot>>,
    ) -> std::io::Result<ScanHandle> {
        let preview = scope.is_some();
        // An explicitly pinned policy wins; otherwise the engine's count (the
        // recommended performance-core count for a default engine) applies.
        let workers = if request.policy.threads > 0 {
            request.policy.threads as usize
        } else {
            self.workers.max(1)
        };
        let config = tree_config_for(&request.policy);

        let root_key = NodeKey::from_path(&request.root);
        let (root_dev, root_ino) = match &scope {
            // The Windows portable listing has no device field. The guarded
            // reader checks the actual serial on each opened directory.
            Some(root) if cfg!(unix) => root.identity(),
            Some(_) => (0, 0),
            None => root_identity(&request.root),
        };

        let root_text = request
            .root
            .to_str()
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "scan root is not UTF-8")
            })?
            .to_owned();
        // Neither directory mtimes nor the maximum child mtime prove
        // continuity (e.g. a rewrite with preserved timestamps). No current
        // journal has a durable filesystem event cursor. Discard the whole
        // interrupted session before begin, without even loading its rows.
        let restored = journal
            .restore_contiguous(&root_text, root_dev, root_ino)
            .filter(|scan| {
                let mut known = HashSet::from([root_key.to_string()]);
                scan.dirs.iter().all(|row| {
                    known.contains(&row.discovered.parent_key)
                        && known.insert(row.discovered.key.clone())
                })
            })
            .unwrap_or_default();
        let adopting = !restored.is_empty();
        if !adopting {
            journal.complete(&root_text);
        }
        let mut tree_inner = ScanTree::new(root_key, &request.root, config);

        // Maps a restored node key to its live index, plus the sets that tell
        // the re-list which children are already in the tree.
        let mut adopted_index: HashMap<String, u32> = HashMap::new();
        let mut adopted_closed: HashSet<String> = HashSet::new();
        let mut adopted_nodes: Vec<AdoptedNode> = Vec::new();
        let mut seed_pending: HashMap<u32, u32> = HashMap::new();

        if adopting {
            // The scan root index already exists (0) and stays open.
            adopted_index.insert(root_key.to_string(), 0);
            for restored_dir in &restored.dirs {
                let d = &restored_dir.discovered;
                let name_string = String::from_utf8_lossy(&d.name).into_owned();
                // Chain integrity was verified before adoption; a missing
                // parent here would mean the journal changed under us, and
                // attaching under the wrong parent (the root) would corrupt
                // the tree — skip the node instead.
                let Some(parent_index) = adopted_index.get(&d.parent_key).copied() else {
                    continue;
                };
                let aggregate = ByteSize::new(restored_dir.logical, restored_dir.physical);
                let node_index = tree_inner.adopt_node(
                    parent_index,
                    NodeKey::from_hex(&d.key).unwrap_or(root_key),
                    &d.name,
                    d.mtime_ms,
                    d.deletable,
                    d.is_symlink,
                    restored_dir.closed,
                    aggregate,
                    restored_dir.files,
                );
                if let Some(node_index) = node_index {
                    adopted_index.insert(d.key.clone(), node_index);
                    if restored_dir.closed {
                        adopted_closed.insert(d.key.clone());
                    } else {
                        *seed_pending.entry(parent_index).or_insert(0) += 1;
                    }
                    adopted_nodes.push(AdoptedNode::new(
                        d.key.clone(),
                        d.parent_key.clone(),
                        name_string,
                        d.path.clone(),
                        if restored_dir.physical > 0 {
                            restored_dir.physical
                        } else {
                            restored_dir.logical
                        },
                        d.mtime_ms,
                        d.deletable,
                        restored_dir.closed,
                    ));
                }
            }
        }

        // Seed the live counters from restored subtrees so a resumed scan's
        // progress starts where the previous run left off, instead of at zero.
        // Bytes are summed only over closed subtrees whose parent is not itself
        // closed: a closed parent's size already includes every closed child.
        // Those subtrees are never re-walked, so file accounting will not
        // count them again.
        let mut seed_bytes = ByteSize::ZERO;
        let mut seed_files: u64 = 0;
        let mut seed_dirs: u64 = 0;
        if adopting {
            for restored_dir in &restored.dirs {
                if !restored_dir.closed {
                    continue;
                }
                seed_dirs += 1;
                if !adopted_closed.contains(&restored_dir.discovered.parent_key) {
                    seed_bytes.logical = seed_bytes.logical.saturating_add(restored_dir.logical);
                    seed_bytes.physical = seed_bytes.physical.saturating_add(restored_dir.physical);
                    seed_files += restored_dir.files as u64;
                }
            }
        }

        let tree = Arc::new(Mutex::new(tree_inner));
        let cancel = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let focus = Arc::new(Mutex::new(request.focus.clone()));
        let focus_generation = Arc::new(AtomicU64::new(0));
        let finished = Arc::new(AtomicBool::new(false));
        let completion = Arc::new(CompletionSignal::new());
        let stop = Arc::new(AtomicBool::new(false));

        // One shared multi-producer/multi-consumer queue. Every idle worker
        // pulls the next job itself, giving dynamic load balancing without
        // serializing behind a mutex: a worker blocked in a long size-only
        // subtree walk does not get more jobs while the others stay fed.
        let (dispatch_tx, dispatch_rx) = crossbeam_channel::unbounded::<DirJob>();
        let (result_tx, result_rx) = mpsc::sync_channel::<DirResult>(workers);
        let (event_tx, event_rx) = event_pipe(self.frames);
        let (permission_tx, permission_rx) = crossbeam_channel::unbounded::<PermissionDecision>();

        // Workers: pull jobs, read directories, return raw entries. The MPMC
        // receiver is shared by clone; each worker blocks on it independently.
        let want_physical = request.policy.want_physical_size;
        for _ in 0..workers {
            let scope = scope.clone();
            let dispatch_rx = dispatch_rx.clone();
            let result_tx = result_tx.clone();
            let cancel = Arc::clone(&cancel);
            std::thread::Builder::new()
                .name("sift-worker".into())
                .spawn(move || {
                    promote_thread_qos();
                    let mut buffer = BulkBuffer::new();
                    loop {
                        let Ok(job) = dispatch_rx.recv() else { break };
                        if cancel.load(AtomicOrdering::SeqCst) {
                            break;
                        }
                        let busy_start = Instant::now();
                        let result = read_job(
                            job,
                            want_physical,
                            &cancel,
                            &mut buffer,
                            &result_tx,
                            scope.as_deref(),
                        );
                        let busy = busy_start.elapsed().as_nanos() as u64;
                        WORKER_BUSY_NS.fetch_add(busy, AtomicOrdering::Relaxed);
                        if result_tx.send(result).is_err() {
                            break;
                        }
                    }
                })?;
        }
        drop(result_tx);

        // Coordinator: owns the queue, the tree, and the event stream.
        let tree_co = Arc::clone(&tree);
        let cancel_co = Arc::clone(&cancel);
        let paused_co = Arc::clone(&paused);
        let focus_co = Arc::clone(&focus);
        let focus_generation_co = Arc::clone(&focus_generation);
        let finished_co = Arc::clone(&finished);
        let completion_co = Arc::clone(&completion);
        let stop_co = Arc::clone(&stop);
        #[cfg(test)]
        let await_skip = self.await_skip;
        std::thread::Builder::new()
            .name("sift-coordinator".into())
            .spawn(move || {
                promote_thread_qos();
                run_coordinator(CoordinatorInputs {
                    preview,
                    #[cfg(test)]
                    await_skip,
                    scan_id: request.id,
                    workers,
                    root_key,
                    root_text: root_text.clone(),
                    journal: Arc::clone(&journal),
                    adopted_nodes: std::mem::take(&mut adopted_nodes),
                    adopted_closed: std::mem::take(&mut adopted_closed),
                    adopted_index: std::mem::take(&mut adopted_index),
                    seed_pending: std::mem::take(&mut seed_pending),
                    seed_bytes,
                    seed_files,
                    seed_dirs,
                    root_dev,
                    root_ino,
                    root_path: request.root.clone(),
                    focus_path: request.focus.clone(),
                    tree: tree_co,
                    cancel: cancel_co,
                    paused: paused_co,
                    focus: focus_co,
                    focus_generation: focus_generation_co,
                    dispatch_tx,
                    result_rx,
                    event_tx,
                    // A preview cannot accept a grant or initiate a refresh.
                    permission_rx: if preview {
                        crossbeam_channel::never()
                    } else {
                        permission_rx
                    },
                    stop: stop_co,
                    finished: finished_co,
                    completion: completion_co,
                });
            })?;

        Ok(ScanHandle {
            scan_id: request.id,
            events: event_rx,
            tree,
            cancel,
            paused,
            focus,
            focus_generation,
            permission_tx,
            stop: Arc::clone(&stop),
            finished,
            completion,
        })
    }
}

struct CoordinatorInputs {
    preview: bool,
    #[cfg(test)]
    await_skip: bool,
    scan_id: ScanId,
    workers: usize,
    root_key: NodeKey,
    root_text: String,
    journal: Arc<dyn ScanJournal>,
    /// Restored nodes already published to the UI at adoption time.
    adopted_nodes: Vec<AdoptedNode>,
    adopted_closed: HashSet<String>,
    adopted_index: HashMap<String, u32>,
    /// Per-parent pending counts for adopted (already-in-tree) open dirs.
    seed_pending: HashMap<u32, u32>,
    /// Bytes/files/dirs already known from restored closed subtrees.
    seed_bytes: ByteSize,
    seed_files: u64,
    seed_dirs: u64,
    root_dev: u64,
    root_ino: u64,
    root_path: PathBuf,
    focus_path: PathBuf,
    tree: Arc<Mutex<ScanTree>>,
    cancel: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    focus: Arc<Mutex<PathBuf>>,
    focus_generation: Arc<AtomicU64>,
    dispatch_tx: crossbeam_channel::Sender<DirJob>,
    result_rx: mpsc::Receiver<DirResult>,
    event_tx: EventSink,
    permission_rx: crossbeam_channel::Receiver<PermissionDecision>,
    stop: Arc<AtomicBool>,
    /// Set once the main walk finishes and `Finished` is published, even while
    /// the coordinator lingers for post-completion grants.
    finished: Arc<AtomicBool>,
    /// Parks [`ScanHandle::join`] until `finished` flips.
    completion: Arc<CompletionSignal>,
}

struct CoordinatorState {
    streaming: HashSet<u32>,
    cancel_signal: Arc<AtomicBool>,
    queue: BinaryHeap<OrdDir>,
    /// Subdirectories of a tracked dir that are enqueued but not yet closed.
    pending_children: HashMap<u32, u32>,
    /// Size-only jobs in flight per parent; the parent must wait for them.
    size_only_pending: HashMap<u32, u32>,
    /// Tracked dirs whose size changed since the last progress flush.
    dirty: HashSet<u32>,
    /// Global counters published in `Progress`.
    progress: Progress,
    /// Tracked directory nodes currently open (created but not yet closed),
    /// including the root and parked/awaiting directories.
    open_dirs: u64,
    /// Total number of directories discovered for this scan so far, i.e. the
    /// progress denominator: every closed, open, queued, in-flight and
    /// budget-refused (size-only) directory. Grows while the frontier expands;
    /// the scan reaches 100% exactly when every discovered directory settles.
    discovered_dirs: u64,
    /// Directories whose readdir has completed (success, denied, or parked).
    read_dirs: u64,
    /// Sum of the *direct* file entries seen in every read directory. Together
    /// with `read_dirs` it gives a moving files-per-directory average used to
    /// weight unread directories, so one giant directory is worth proportionally
    /// more than an empty one in the progress estimate.
    files_in_read_dirs: u64,
    /// Highest coverage published so far; keeps the percent monotonic even
    /// when listing an open directory discovers a large new subtree.
    percent_peak: f64,
    /// Whether the initial 0%-ish progress frame after dispatching the first
    /// jobs has already been emitted.
    initial_progress_sent: bool,
    seq: u64,
    in_flight: usize,
    started: Instant,
    last_flush: Instant,
    focus: PathBuf,
    focus_seen_generation: u64,
    /// The focus the scan started with; until this directory is listed, the
    /// coordinator dispatches one job at a time so the user's view is
    /// deterministic-first instead of racing the rest of the volume.
    initial_focus: PathBuf,
    /// `realpath` of the initial focus, taken once at start so a focus spelled
    /// through a symlink can still match the paths the walker lists.
    initial_focus_real: Option<PathBuf>,
    focus_processed: bool,
    cancelled: bool,
    paused: bool,
    event_tx: EventSink,
    scan_id: ScanId,
    /// Device of the scan root; subdirectories on another device are skipped.
    root_dev: u64,
    /// (device, inode) of every directory already reached, so a directory
    /// encountered through a firmlink and again through its mount point is
    /// walked only once.
    visited_dirs: HashSet<(u64, u64)>,
    /// Per-directory latest direct-child mtime, computed when the directory is
    /// listed and persisted with the close record so a future resume can
    /// verify change continuity (a directory mtime cannot detect in-place
    /// file edits). Keyed by node index; removed when the directory closes.
    child_max_mtime: HashMap<u32, i64>,
    /// Durable resume journal.
    journal: Arc<dyn ScanJournal>,
    /// Absolute scan root text, used as the journal partition key.
    root_text: String,
    /// Restored node keys already installed. The re-list skips these when they
    /// are closed (no recount, no re-enqueue); open ones re-walk.
    adopted_closed: HashSet<String>,
    /// Restored nodes already published, so they are not re-published.
    adopted_set: HashSet<String>,
    /// Restored key → live index, so the re-list can re-enqueue adopted open
    /// dirs at their existing nodes.
    adopted_index: HashMap<String, u32>,
    /// Directories parked while the user decides an authorization prompt,
    /// keyed by their node-key string so decisions from a front end resolve
    /// without a key→index lookup.
    awaiting: HashMap<String, AwaitingDir>,
    /// Incoming user decisions for parked directories.
    permission_rx: crossbeam_channel::Receiver<PermissionDecision>,
    /// Granted subtrees currently being re-walked; their ancestor chain is
    /// already closed, so they close through the refresh path instead of the
    /// normal pending-slot bookkeeping.
    refresh_roots: HashSet<u32>,
    /// Every directory belonging to a refresh walk (the root + all reached or
    /// opened descendants). Listing one of these consults the existing-child
    /// cache so closed nodes are re-walked in place instead of duplicated.
    refresh_open: HashSet<u32>,
    /// Per-parent cache of existing children by raw name, built on demand. Lets
    /// a refresh walk find a node to reuse without O(n²) sibling scans on a
    /// giant flat directory.
    existing_cache: HashMap<u32, HashMap<Vec<u8>, u32>>,
    /// Set when a replacing scan asks this lingering coordinator to stop.
    stop: Arc<AtomicBool>,
}

/// One directory settled at zero while awaiting an authorization decision.
#[derive(Clone)]
struct AwaitingDir {
    index: u32,
    path: String,
    name: String,
}

fn run_coordinator(inputs: CoordinatorInputs) {
    let CoordinatorInputs {
        preview,
        #[cfg(test)]
        await_skip,
        scan_id,
        workers,
        root_key,
        root_text,
        journal,
        adopted_nodes,
        adopted_closed,
        adopted_index,
        seed_pending,
        seed_bytes,
        seed_files,
        seed_dirs,
        root_dev,
        root_ino,
        root_path,
        focus_path,
        tree,
        cancel,
        paused,
        focus,
        focus_generation,
        dispatch_tx,
        result_rx,
        event_tx,
        permission_rx,
        stop,
        finished,
        completion,
    } = inputs;

    // Every path comparison below assumes one spelling per directory:
    // collapse `.`/`..` and trailing separators once, at the boundary.
    let root_path = normalize(&root_path);
    let focus_path = normalize(&focus_path);

    // Root (index 0) is open from the start; every adopted node whose subtree
    // was unfinished is also open and will be re-walked.
    let seed_open = 1 + adopted_nodes.iter().filter(|node| !node.closed).count() as u64;
    // The progress denominator counts the root plus every restored node once;
    // the re-walk reuses adopted nodes (no re-discovery increments), and newly
    // reached directories enlarge it as normal.
    let seed_discovered = 1 + adopted_nodes.len() as u64;

    // Queue priorities compare paths lexically. The walker spells paths from
    // the real root, so a focus given through a symlink alias would never
    // match; canonicalize it once for priority comparisons. `initial_focus`
    // keeps the user's spelling for the focus-relation check.
    let initial_focus_real = if preview {
        None
    } else {
        std::fs::canonicalize(&focus_path).ok()
    };
    let priority_focus = initial_focus_real
        .clone()
        .unwrap_or_else(|| focus_path.clone());

    let mut state = CoordinatorState {
        streaming: HashSet::new(),
        cancel_signal: cancel.clone(),
        queue: BinaryHeap::new(),
        pending_children: HashMap::new(),
        size_only_pending: HashMap::new(),
        dirty: HashSet::new(),
        child_max_mtime: HashMap::new(),
        progress: {
            let mut progress = Progress::default();
            progress.bytes = seed_bytes;
            progress.files = seed_files;
            progress.dirs = seed_dirs;
            progress
        },
        open_dirs: seed_open,
        discovered_dirs: seed_discovered,
        read_dirs: seed_dirs,
        files_in_read_dirs: seed_files,
        percent_peak: 0.0,
        initial_progress_sent: false,
        seq: 0,
        in_flight: 0,
        started: Instant::now(),
        last_flush: Instant::now(),
        focus: priority_focus,
        focus_seen_generation: 0,
        initial_focus: focus_path.clone(),
        initial_focus_real,
        focus_processed: focus_path == root_path,
        cancelled: false,
        paused: false,
        event_tx,
        scan_id,
        root_dev,
        visited_dirs: if root_dev != 0 && root_ino != 0 {
            HashSet::from([(root_dev, root_ino)])
        } else {
            HashSet::new()
        },
        journal,
        root_text: root_text.clone(),
        adopted_set: adopted_nodes.iter().map(|node| node.key.clone()).collect(),
        adopted_closed,
        adopted_index,
        awaiting: HashMap::new(),
        permission_rx,
        refresh_roots: HashSet::new(),
        refresh_open: HashSet::new(),
        existing_cache: HashMap::new(),
        stop: Arc::clone(&stop),
    };

    // Resume: publish restored nodes before normal discovery, and tell each
    // parent which adopted (open) children it is still waiting for. Closed
    // adopted children are not pending — they already pre-charged the parent.
    //
    // Restore in chunks with a Progress event between each one: a large resume
    // can restore a million directories before the main walk emits anything,
    // which otherwise looks like a frozen scan with items stuck at zero.
    if !adopted_nodes.is_empty() {
        let total = adopted_nodes.len();
        let final_bytes = state.progress.bytes;
        let final_files = state.progress.files;
        let final_dirs = state.progress.dirs;
        let open_frontier = total - adopted_nodes.iter().filter(|node| node.closed).count();
        let restored_peak = if final_dirs + open_frontier as u64 > 0 {
            final_dirs as f64 / (final_dirs + open_frontier as u64) as f64
        } else {
            1.0
        };
        state.progress.bytes = ByteSize::ZERO;
        state.progress.files = 0;
        state.progress.dirs = 0;
        const ADOPT_CHUNK: usize = 256;
        for (i, chunk) in adopted_nodes.chunks(ADOPT_CHUNK).enumerate() {
            state.event_tx.send(ScanEvent::NodesAdopted {
                scan: state.scan_id,
                nodes: chunk.to_vec(),
            });
            let fraction = ((i + 1) * ADOPT_CHUNK).min(total) as f64 / total as f64;
            state.progress.bytes = ByteSize::new(
                (final_bytes.logical as f64 * fraction) as u64,
                (final_bytes.physical as f64 * fraction) as u64,
            );
            state.progress.files = (final_files as f64 * fraction) as u64;
            state.progress.dirs = (final_dirs as f64 * fraction) as u64;
            state.progress.elapsed_secs = state.started.elapsed().as_secs_f64();
            state.progress.coverage = restored_peak * fraction;
            state.event_tx.send(ScanEvent::Progress {
                scan: state.scan_id,
                progress: state.progress,
            });
            state.event_tx.drain(&cancel, &state.stop);
        }
        // Exact seed state for the main walk; hold the peak so the percent
        // cannot dip backwards between restoration and the first flush.
        state.progress.bytes = final_bytes;
        state.progress.files = final_files;
        state.progress.dirs = final_dirs;
        state.progress.coverage = restored_peak;
        state.percent_peak = restored_peak;
    }
    for (parent, count) in seed_pending {
        *state.pending_children.entry(parent).or_insert(0) += count;
    }

    // Journal the scan root to (re)open the resumable session.
    let root_name_bytes = root_path
        .file_name()
        .map(|name| name.as_encoded_bytes().to_vec())
        .unwrap_or_else(|| root_path.as_os_str().as_encoded_bytes().to_vec());
    state.journal.begin(&DiscoveredDir::new(
        root_key.to_string(),
        String::new(),
        root_name_bytes,
        root_text.clone(),
        0,
        0,
        root_dev,
        root_ino,
        false,
        false,
    ));

    // Seed the queue with the root.
    let root_seq = state.next_seq();
    state.queue.push(OrdDir {
        queued: QueuedDir {
            index: 0,
            path: root_path.clone(),
            depth: 0,
            seq: root_seq,
            kind: JobKind::Tracked,
            writable: !preview && DirReader::probe_writable(&root_path),
        },
        category: category(&root_path, &focus_path),
        focus: focus_path,
        preopened: None,
    });

    let outcome = coordinator_loop(
        &mut state,
        &tree,
        &cancel,
        &paused,
        &focus,
        &focus_generation,
        &dispatch_tx,
        &result_rx,
        workers,
    );

    // Test-only completion fence. No timing assumption about whether the
    // main walk finishes before the decision traverses the control channel.
    #[cfg(test)]
    if await_skip && !state.awaiting.is_empty() {
        let decision = state
            .permission_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("skip decision");
        apply_permission_decision(&mut state, &tree, decision);
    }
    // A clean completion clears the resume state; a cancellation leaves it for
    // the next scan to resume.
    if outcome == ScanOutcome::Completed {
        state.journal.complete(&state.root_text);
    }

    let final_progress = state.progress;
    let _ = (root_key,);

    state.event_tx.send(ScanEvent::Finished {
        scan: scan_id,
        outcome,
        progress: final_progress,
    });
    // The main walk is over even though this thread lingers; `join()` may
    // return and the UI may present results.
    finished.store(true, AtomicOrdering::SeqCst);
    completion.mark();
    state.event_tx.drain(&cancel, &state.stop);

    // Linger for post-completion authorization grants. Unauthorized dirs were
    // settled at zero during the walk; a grant now starts a small refresh walk,
    // driven through the same worker pool (which is why `dispatch_tx` is kept),
    // and the patched totals arrive as DirectorySized + RefreshFinished.
    while !preview && outcome == ScanOutcome::Completed && !state.stop.load(AtomicOrdering::SeqCst)
    {
        match state.permission_rx.recv_timeout(PROGRESS_INTERVAL) {
            Ok(decision) => {
                apply_permission_decision(&mut state, &tree, decision);
                while let Ok(extra) = state.permission_rx.try_recv() {
                    apply_permission_decision(&mut state, &tree, extra);
                }
                // Drive any refresh walks the decisions started. Idle with
                // other awaiting dirs still present returns immediately.
                let _ = coordinator_loop(
                    &mut state,
                    &tree,
                    &cancel,
                    &paused,
                    &focus,
                    &focus_generation,
                    &dispatch_tx,
                    &result_rx,
                    workers,
                );
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Dropping every dispatch sender makes idle workers exit.
    drop(dispatch_tx);
    // A `Vec` that grew by doubling can hold nearly twice the nodes it needs.
    // The scan is over, so pay the one-time copy and give the memory back.
    tree.lock().unwrap().shrink_to_fit();
    drop(state.event_tx);
}

#[allow(clippy::too_many_arguments)]
fn coordinator_loop(
    state: &mut CoordinatorState,
    tree: &Arc<Mutex<ScanTree>>,
    cancel: &Arc<AtomicBool>,
    paused: &Arc<AtomicBool>,
    focus: &Arc<Mutex<PathBuf>>,
    focus_generation: &Arc<AtomicU64>,
    dispatch_tx: &crossbeam_channel::Sender<DirJob>,
    result_rx: &mpsc::Receiver<DirResult>,
    workers: usize,
) -> ScanOutcome {
    let mut outcome = ScanOutcome::Completed;
    'outer: loop {
        state.event_tx.drain(cancel, &state.stop);
        // Re-prioritise if the focus moved.
        let generation = focus_generation.load(AtomicOrdering::SeqCst);
        if generation != state.focus_seen_generation {
            state.focus_seen_generation = generation;
            state.focus = normalize(&focus.lock().unwrap());
            rebuild_categories(state);
        }

        if cancel.load(AtomicOrdering::SeqCst) {
            state.cancelled = true;
            outcome = ScanOutcome::Cancelled;
            break;
        }

        // A replacing scan asked this (possibly lingering) coordinator to end.
        if state.stop.load(AtomicOrdering::SeqCst) {
            state.cancelled = true;
            outcome = ScanOutcome::Cancelled;
            break;
        }

        // Apply any authorization decisions the front end sent back.
        while let Ok(decision) = state.permission_rx.try_recv() {
            apply_permission_decision(state, tree, decision);
        }

        state.paused = paused.load(AtomicOrdering::SeqCst);

        // Dispatch work while workers are free. Until the focus directory is
        // listed, keep one job in flight so focus-first is deterministic.
        // While paused, let in-flight jobs finish but dispatch nothing new.
        let dispatch_limit = if state.paused {
            0
        } else if state.focus_processed {
            // Keep a second job ready while a result is being aggregated.
            // This remains bounded by the worker pool and only starts after
            // the requested focus has been served.
            workers * 2
        } else {
            1
        };
        while state.in_flight < dispatch_limit {
            let Some(mut job) = state.queue.pop() else {
                break;
            };
            let dispatch = match job.queued.kind {
                JobKind::Tracked => {
                    let preopened = job.preopened.take();
                    // The descriptor leaves the queue for a worker: it is now
                    // a transient slot, no longer counted against the queued
                    // cap.
                    if preopened.is_some() {
                        sift_platform::dir::adopt_queued_fd();
                    }
                    DirJob::Tracked {
                        index: job.queued.index,
                        path: std::mem::take(&mut job.queued.path),
                        writable: job.queued.writable,
                        preopened,
                    }
                }
                JobKind::SizeOnly => DirJob::SizeOnly {
                    parent: job.queued.index,
                    root_dev: state.root_dev,
                    path: std::mem::take(&mut job.queued.path),
                },
            };
            if dispatch_tx.send(dispatch).is_err() {
                outcome = ScanOutcome::Failed;
                break;
            }
            state.in_flight += 1;
        }

        // Emit an initial progress frame right after the first jobs are
        // dispatched, before any directory read returns. Without this the UI
        // stays frozen while a worker is blocked inside the first (possibly
        // very large or permission-gated) readdir, which reads as "nothing is
        // happening for the first few seconds".
        if !state.initial_progress_sent {
            state.initial_progress_sent = true;
            flush_progress(state, tree);
            state.last_flush = Instant::now();
        }

        if state.in_flight == 0 {
            if state.paused {
                // Paused with every in-flight job settled. Do not treat the
                // idle state as completion: wait here, polling for resume or
                // cancel, so an indefinitely paused scan never finishes.
                while !cancel.load(AtomicOrdering::SeqCst)
                    && !state.stop.load(AtomicOrdering::SeqCst)
                    && paused.load(AtomicOrdering::SeqCst)
                {
                    std::thread::sleep(std::time::Duration::from_millis(40));
                }
                state.last_flush = Instant::now();
                continue;
            }
            // Queue empty and nothing in flight: every reachable directory was
            // walked. Directories awaiting an authorization decision already
            // settled at zero, so they never hold the tree open.
            break;
        }

        // Wait for the next worker result, but never block past a short slice:
        // a worker can spend seconds in one giant directory (getattrlistbulk on
        // a flat million-entry folder, or a size-only subtree walk), and a
        // blocking `recv()` would delay cancellation/stop for all of it. Poll
        // the flags on each slice while still parking the thread otherwise.
        let result = 'wait: loop {
            match result_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => break 'wait result,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if cancel.load(AtomicOrdering::SeqCst)
                        || state.stop.load(AtomicOrdering::SeqCst)
                    {
                        state.cancelled = true;
                        outcome = ScanOutcome::Cancelled;
                        break 'outer;
                    }
                    // Re-prioritise on a focus move and pick up authorization
                    // decisions while waiting, same as the loop top does.
                    let generation = focus_generation.load(AtomicOrdering::SeqCst);
                    if generation != state.focus_seen_generation {
                        state.focus_seen_generation = generation;
                        state.focus = normalize(&focus.lock().unwrap());
                        rebuild_categories(state);
                    }
                    while let Ok(decision) = state.permission_rx.try_recv() {
                        apply_permission_decision(state, tree, decision);
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    outcome = if state.cancelled {
                        ScanOutcome::Cancelled
                    } else {
                        ScanOutcome::Failed
                    };
                    break 'outer;
                }
            }
        };
        if !matches!(
            result,
            DirResult::Tracked { more: true, .. } | DirResult::Link { .. }
        ) {
            state.in_flight -= 1;
        }

        // A tracked prefix has already published edges. It cannot be
        // settled at zero or retried in place without double accounting.
        if let DirResult::Tracked {
            index,
            entries: Err(_),
            ..
        } = &result
        {
            if state.streaming.contains(index) {
                tree.lock().unwrap().mark_partial(*index);
                state.progress.denied += 1;
                outcome = if cancel.load(AtomicOrdering::Acquire) {
                    ScanOutcome::Cancelled
                } else {
                    ScanOutcome::Failed
                };
                break;
            }
        }
        let process_start = Instant::now();
        process_result(state, tree, result);
        COORD_PROCESS_NS.fetch_add(
            process_start.elapsed().as_nanos() as u64,
            AtomicOrdering::Relaxed,
        );

        if state.last_flush.elapsed() >= PROGRESS_INTERVAL {
            flush_progress(state, tree);
            state.last_flush = Instant::now();
        }
    }

    flush_progress(state, tree);
    state.event_tx.drain(cancel, &state.stop);
    outcome
}

fn account_file(
    state: &mut CoordinatorState,
    tree: &mut ScanTree,
    parent: u32,
    size: ByteSize,
    id: Option<FileId>,
) -> bool {
    let was_partial = id.is_some() && tree.node(parent).is_some_and(|n| n.partial);
    if !tree.record_file(parent, size, id) {
        state.progress.hardlinks_skipped += 1;
        return false;
    }
    if id.is_some() && !was_partial && tree.node(parent).is_some_and(|n| n.partial) {
        // The hardlink table ran out of space. Count this as an incomplete
        // directory once, even if many more claims fail in the same branch.
        state.progress.denied += 1;
    }
    state.progress.files += 1;
    state.progress.bytes += size;
    state.files_in_read_dirs += 1;
    true
}

fn process_result(state: &mut CoordinatorState, tree: &Arc<Mutex<ScanTree>>, result: DirResult) {
    match result {
        DirResult::Link { parent, id, size } => {
            account_file(state, &mut tree.lock().unwrap(), parent, size, Some(id));
        }
        DirResult::Tracked {
            more,
            index,
            writable,
            entries,
            child_fds,
        } => {
            if !more && state.streaming.remove(&index) {
                if let Some(n) = state.pending_children.get_mut(&index) {
                    *n -= 1;
                }
            }
            match entries {
                Ok(mut entries) => {
                    let mut tree_guard = tree.lock().unwrap();
                    // A sentinel prevents already dispatched children from
                    // closing a parent while the worker reads its next page.
                    if more && state.streaming.insert(index) {
                        *state.pending_children.entry(index).or_default() += 1;
                    }
                    process_dir_entries(
                        state,
                        &mut tree_guard,
                        index,
                        writable,
                        &mut entries,
                        child_fds,
                        more,
                    );
                    drop(tree_guard);
                    if more {
                        return;
                    }
                    // A directory is one readdir work unit and is "done" the
                    // moment its listing is in hand — not when its whole
                    // subtree has closed (BFS makes that much later).
                    state.progress.dirs += 1;
                    state.read_dirs += 1;
                }
                // Parked pending a user decision: do not close the directory
                // and do not touch pending_children, so its parent stays open.
                // TCC denials can be granted via an open panel; POSIX denials
                // are presented the same way but marked as needing an admin.
                Err(kind @ (ReadErrorKind::PermissionTcc | ReadErrorKind::PermissionPosix)) => {
                    park_for_permission(
                        state,
                        tree,
                        index,
                        child_fds,
                        matches!(kind, ReadErrorKind::PermissionTcc),
                    );
                    // The read finished (denied); count the unit so progress
                    // is not held open forever by an unresolved directory.
                    state.progress.dirs += 1;
                    state.read_dirs += 1;
                }
                // NotFound, Other, or any future variant: settle at zero.
                Err(_) => {
                    let mut tree_guard = tree.lock().unwrap();
                    state.progress.denied += 1;
                    state.progress.dirs += 1;
                    state.read_dirs += 1;
                    // Unreadable directory: mark it and settle it at zero.
                    tree_guard.mark_partial(index);
                    if let Some(node) = tree_guard.node_mut(index) {
                        node.set_denied(true);
                    }
                    drop(child_fds);
                    close_and_cascade(state, &mut tree_guard, index);
                    drop(tree_guard);
                }
            }
        }
        DirResult::Sized { parent, totals } => {
            let mut tree_guard = tree.lock().unwrap();
            let finished_all = {
                let entry = state.size_only_pending.entry(parent).or_insert(0);
                *entry = entry.saturating_sub(1);
                *entry == 0
            };
            if finished_all {
                state.size_only_pending.remove(&parent);
            }
            // The job root was discovered at dispatch. Deeper directories
            // become known and settle together with this result.
            state.discovered_dirs += totals.dirs.saturating_sub(1);
            state.read_dirs += totals.dirs;
            state.files_in_read_dirs += totals.files;
            state.progress.dirs += totals.dirs;
            state.progress.files += totals.files;
            state.progress.bytes += totals.bytes;
            state.progress.boundary_skipped += totals.boundary_skipped;
            if totals.denied > 0 {
                state.progress.denied += totals.denied;
                tree_guard.mark_partial(parent);
            }
            tree_guard.add_unrecorded(
                parent,
                totals.bytes,
                totals.files.try_into().unwrap_or(u32::MAX),
            );
            state.dirty.insert(parent);
            // If the parent is otherwise complete, close it now that its
            // unrecorded subtree bytes have arrived.
            if state.pending_children.get(&parent).copied().unwrap_or(0) == 0
                && !state.size_only_pending.contains_key(&parent)
            {
                close_and_cascade(state, &mut tree_guard, parent);
            }
            drop(tree_guard);
        }
    }
}

/// Settle a directory whose read failed with a permission error at zero, keep
/// an authorization card for it, and continue the scan.
///
/// The node keeps the awaiting flag and gets a [`ScanEvent::PermissionRequested`]
/// card, but its pending slot is released and it closes right away, so its
/// ancestors cascade: unauthorized directories never block the overall scan. A
/// later grant re-walks the subtree through the refresh path.
fn park_for_permission(
    state: &mut CoordinatorState,
    tree: &Arc<Mutex<ScanTree>>,
    index: u32,
    child_fds: ChildFdMap,
    tcc: bool,
) {
    let (key, path, name) = {
        let mut tree_guard = tree.lock().unwrap();
        let Some(node) = tree_guard.node_mut(index) else {
            // Node vanished; nothing to settle.
            return;
        };
        node.set_awaiting(true);
        let key = node.key;
        let path = tree_guard.path(index);
        let name = tree_guard.name_string(index);
        (key, path, name)
    };
    // Any preopened children (a read that failed after the directory itself was
    // opened) are closed: on grant the directory is walked again from scratch.
    drop(child_fds);

    state.awaiting.insert(
        key.to_string(),
        AwaitingDir {
            index,
            path: path.clone(),
            name: name.clone(),
        },
    );
    state.progress.awaiting += 1;

    state.event_tx.send(ScanEvent::PermissionRequested {
        scan: state.scan_id,
        key,
        path,
        name,
        tcc,
    });

    // Settle at zero now. The card above stays actionable — during the scan
    // and, via the lingering coordinator, after it completes.
    let mut tree_guard = tree.lock().unwrap();
    close_and_cascade(state, &mut tree_guard, index);
}

/// Decision key that skips every parked directory in one action.
pub const SKIP_ALL_KEY: &str = "*";

/// Mark every awaiting directory as explicitly skipped/denied.
///
/// Awaiting nodes were settled at zero when the scan passed them, so this only
/// flips their flags and publishes terminal `Denied` closes; nothing cascades
/// again.
fn skip_all_parked(state: &mut CoordinatorState, tree: &Arc<Mutex<ScanTree>>) {
    let all: Vec<AwaitingDir> = state.awaiting.drain().map(|(_, dir)| dir).collect();
    let count = all.len();
    state.progress.awaiting = 0;
    if count == 0 {
        return;
    }
    let mut tree_guard = tree.lock().unwrap();
    for waiting in all {
        state.progress.denied += 1;
        let key = if let Some(node) = tree_guard.node_mut(waiting.index) {
            node.set_awaiting(false);
            node.set_denied(true);
            node.key
        } else {
            continue;
        };
        state.event_tx.send(ScanEvent::DirectoryClosed {
            scan: state.scan_id,
            key,
            status: DirCloseStatus::Denied,
        });
    }
    drop(tree_guard);
    state.event_tx.send(ScanEvent::Warning {
        scan: state.scan_id,
        message: format!("已批量跳过 {count} 个未授权目录"),
    });
}

/// Apply one user decision to a parked directory.
fn apply_permission_decision(
    state: &mut CoordinatorState,
    tree: &Arc<Mutex<ScanTree>>,
    decision: PermissionDecision,
) {
    // Skip-all: close every parked directory as denied.
    if decision.key == SKIP_ALL_KEY && !decision.granted {
        skip_all_parked(state, tree);
        return;
    }

    let Some(waiting) = state.awaiting.get(&decision.key).cloned() else {
        // Unknown / already decided key: ignore stale decisions.
        return;
    };
    let AwaitingDir { index, path, name } = waiting;

    let mut tree_guard = tree.lock().unwrap();
    if decision.granted {
        // Default: re-walk the parked directory itself. When the user selected
        // an ancestor folder (e.g. ~/Library for a denied Mail subdirectory),
        // re-walk that folder's existing subtree instead; every child node is
        // reused in place, including awaiting dirs reached along the way.
        let granted_root = decision
            .granted_path
            .filter(|selected| selected != &path && path_is_within(&path, selected))
            .and_then(|selected| index_by_path(&tree_guard, Path::new(&selected)));
        let root_index = granted_root.unwrap_or(index);

        // If the refresh root was itself awaiting, its decision is resolved
        // now. Other awaiting dirs below it are cleared when the walk reaches
        // them; the named entry itself follows the same path when it is not
        // the root.
        let root_awaiting_key = tree_guard
            .node(root_index)
            .filter(|node| node.awaiting())
            .map(|node| node.key.to_string());
        if let Some(key) = root_awaiting_key {
            state.awaiting.remove(&key);
            state.progress.awaiting = state.progress.awaiting.saturating_sub(1);
        }
        let root_path = tree_guard.path(root_index);
        start_refresh(state, &mut tree_guard, root_index, &root_path);
    } else {
        // Explicit skip. The node was settled at zero when the scan passed it,
        // so resolve its awaiting entry and mark it denied.
        state.awaiting.remove(&decision.key);
        state.progress.awaiting = state.progress.awaiting.saturating_sub(1);
        state.progress.denied += 1;
        let key = if let Some(node) = tree_guard.node_mut(index) {
            node.set_awaiting(false);
            node.set_denied(true);
            node.key
        } else {
            return;
        };
        state.event_tx.send(ScanEvent::Warning {
            scan: state.scan_id,
            message: format!("已跳过未授权目录: {name}"),
        });
        state.event_tx.send(ScanEvent::DirectoryClosed {
            scan: state.scan_id,
            key,
            status: DirCloseStatus::Denied,
        });
    }
}

/// Re-open a settled awaiting node for a fresh walk of its subtree.
///
/// The node is marked pending again (its pending slot at the parent was
/// released at settle, so no parent slot is re-acquired — the refresh path
/// patches closed ancestors directly) and registered as a refresh root, so its
/// eventual close is routed through [`finish_refresh_root`].
fn start_refresh(state: &mut CoordinatorState, tree: &mut ScanTree, index: u32, path: &str) {
    if let Some(previous) = tree.node(index) {
        state.progress.bytes -= previous.size;
        state.progress.files = state
            .progress
            .files
            .saturating_sub(u64::from(previous.file_count));
        state.files_in_read_dirs = state
            .files_in_read_dirs
            .saturating_sub(u64::from(previous.file_count));
        // Remove the old subtree totals (zero for an awaiting leaf, nonzero
        // when the user grants an ancestor that contains scanned dirs) from
        // the node and its closed ancestors before the walk rebuilds them.
        tree.prep_refresh(index);
    }
    if let Some(node) = tree.node_mut(index) {
        node.set_awaiting(false);
        node.set_pending(true);
    }
    tree.bump_hardlink_epoch();
    state.open_dirs += 1;
    state.refresh_roots.insert(index);
    state.refresh_open.insert(index);
    let seq = state.next_seq();
    let depth = tree.depth_of(index);
    let writable = DirReader::probe_writable(Path::new(path));
    state.queue.push(OrdDir {
        queued: QueuedDir {
            index,
            path: PathBuf::from(path),
            depth,
            seq,
            kind: JobKind::Tracked,
            writable,
        },
        category: category(Path::new(path), &state.focus),
        focus: state.focus.clone(),
        preopened: None,
    });
}

/// Whether `child` is `ancestor` itself or a directory nested inside it.
fn path_is_within(child: &str, ancestor: &str) -> bool {
    child == ancestor || child.starts_with(&format!("{ancestor}/"))
}

/// Find an existing child node of `parent` by raw entry name, building and
/// caching the parent's name→index map on first use. Only consulted inside
/// refresh walks, so normal discovery pays nothing.
fn existing_child(
    state: &mut CoordinatorState,
    tree: &ScanTree,
    parent: u32,
    name: &[u8],
) -> Option<u32> {
    let map = state.existing_cache.entry(parent).or_insert_with(|| {
        tree.children(parent)
            .into_iter()
            .map(|index| (tree.name(index).to_vec(), index))
            .collect()
    });
    map.get(name).copied()
}

/// Resolve an absolute path to its node index by walking the tree from the
/// root. Used only when a grant selected an ancestor folder.
fn index_by_path(tree: &ScanTree, target: &Path) -> Option<u32> {
    let root = tree.root();
    let mut text = target.to_string_lossy().to_string();
    if text != "/" {
        text = text.trim_end_matches('/').to_string();
    }
    if tree.root_path().to_string_lossy() == text {
        return Some(root);
    }
    let mut relative = text.strip_prefix(&tree.root_path().to_string_lossy().to_string())?;
    if let Some(stripped) = relative.strip_prefix('/') {
        relative = stripped;
    }
    let mut cursor = root;
    for component in relative.split('/').filter(|part| !part.is_empty()) {
        let next = tree
            .children(cursor)
            .into_iter()
            .find(|index| tree.name_string(*index) == component);
        cursor = next?;
    }
    Some(cursor)
}

fn process_dir_entries(
    state: &mut CoordinatorState,
    tree: &mut ScanTree,
    index: u32,
    dir_writable: bool,
    entries: &mut [RawEntry],
    mut child_fds: ChildFdMap,
    more: bool,
) {
    let Some(dir) = tree.node(index) else {
        child_fds.close_remaining();
        return;
    };
    let dir_key = dir.key;
    let dir_path = tree.path(index);
    let parent_protected = sift_core::deletable::is_protected_location(Path::new(&dir_path));

    let mut child_dirs = 0u32;
    let mut dir_entries: Vec<DirectoryEntry> = Vec::with_capacity(entries.len());
    let mut signature = 0u64;
    let mut owners = Vec::new();
    let mut max_child_mtime = 0;
    let mut newly_discovered: Vec<DiscoveredDir> = Vec::new();

    for entry in entries.iter_mut() {
        if entry.name == b"." || entry.name == b".." {
            continue;
        }
        if entry.is_dir && cfg!(unix) && (state.root_dev == 0 || entry.file_id().is_none()) {
            tree.mark_partial(index);
            state.progress.denied += 1;
            continue;
        }
        let child_key = dir_key.child(&entry.name, dir_path.ends_with('/'));
        let policy = sift_core::deletable::classify_child(&dir_path, &entry.name, parent_protected);
        let name = if !entry.is_dir && entry.logical_size < tree.config().file_detail_min_bytes {
            std::mem::take(&mut entry.name)
        } else {
            entry.name.clone()
        };
        // Never address a different directory via a lossy replacement name.
        let Ok(name_string) = String::from_utf8(name) else {
            tree.mark_partial(index);
            state.progress.denied += 1;
            continue;
        };
        let mtime_ms = entry.mtime_ms;
        max_child_mtime = max_child_mtime.max(mtime_ms);

        let deletable = policy.is_yes() && dir_writable;

        if entry.is_dir && !entry.is_symlink {
            signature ^= sift_core::scan::entry_signature(
                &entry.name,
                true,
                entry.ino,
                mtime_ms,
                0,
                Some(0),
                false,
            );
            // Resume: this child was already restored into the tree.
            if !state.adopted_set.is_empty() && state.adopted_set.contains(&child_key.to_string()) {
                let key_text = child_key.to_string();
                if state.adopted_closed.contains(&key_text) {
                    // Closed subtree: skip it entirely — its aggregate already
                    // pre-charged the (open) parent at adoption, and the node
                    // is already closed, so do not recount or re-enqueue it.
                    // The restored node still renders in this listing so the
                    // front end sees the same child set a full scan would.
                    if let Some(existing_index) = state.adopted_index.get(&key_text).copied() {
                        let node = tree.node(existing_index);
                        dir_entries.push(DirectoryEntry::new(
                            child_key,
                            name_string,
                            true,
                            node.map(|n| n.size).unwrap_or_default(),
                            node.map(|n| n.mtime_ms).unwrap_or(entry.mtime_ms),
                            false,
                            deletable,
                        ));
                    }
                    child_dirs += 1;
                    continue;
                }
                // Open adopted subtree: re-walk it at its existing node so its
                // unfinished contents are discovered. It was counted as pending
                // at adoption; that single pending slot is reused, and its
                // directory was already included in the discovered seed.
                if let Some(existing_index) = state.adopted_index.get(&key_text).copied() {
                    let preopened = child_fds.take(&entry.name);
                    let child_seq = state.next_seq();
                    state.queue.push(OrdDir {
                        queued: QueuedDir {
                            index: existing_index,
                            path: PathBuf::from(&join_bytes(&dir_path, &entry.name)),
                            depth: tree.depth_of(existing_index),
                            seq: child_seq,
                            kind: JobKind::Tracked,
                            writable: entry.writable_by_us(),
                        },
                        category: category(
                            Path::new(&join_bytes(&dir_path, &entry.name)),
                            &state.focus,
                        ),
                        focus: state.focus.clone(),
                        preopened,
                    });
                    child_dirs += 1;
                    // The re-walked child also renders in this listing, pending
                    // until its own re-walk publishes its subtree.
                    dir_entries.push(DirectoryEntry::new(
                        child_key,
                        name_string,
                        true,
                        ByteSize::ZERO,
                        entry.mtime_ms,
                        true,
                        deletable,
                    ));
                }
                continue;
            }
            if state.root_dev != 0 && entry.dev != 0 && entry.dev != state.root_dev {
                // Another mounted filesystem (VM, Preboot, an external disk):
                // do not cross the boundary.
                state.progress.boundary_skipped += 1;
                continue;
            }
            let child_path = join_bytes(&dir_path, &entry.name);

            // Inside a refresh walk, reuse an existing child node — a normal
            // closed directory when an ancestor was granted, or an awaiting
            // leaf — so the subtree is never recorded twice. This must precede
            // the visited-dir dedup: a re-walked directory was visited in the
            // original walk and would otherwise be skipped as a duplicate.
            if state.refresh_open.contains(&index) {
                if let Some(existing) = existing_child(state, tree, index, &entry.name) {
                    let was_awaiting = tree.node(existing).is_some_and(|node| node.awaiting());
                    if let Some(node) = tree.node_mut(existing) {
                        node.set_awaiting(false);
                        node.set_pending(true);
                        // Count the subtree from a clean base.
                        node.size = ByteSize::ZERO;
                        node.file_count = 0;
                    }
                    if was_awaiting {
                        state.awaiting.remove(&child_key.to_string());
                        state.progress.awaiting = state.progress.awaiting.saturating_sub(1);
                    }
                    state.open_dirs += 1;
                    state.refresh_open.insert(existing);
                    let preopened = child_fds.take(&entry.name);
                    *state.pending_children.entry(index).or_insert(0) += 1;
                    let child_seq = state.next_seq();
                    state.queue.push(OrdDir {
                        queued: QueuedDir {
                            index: existing,
                            path: PathBuf::from(&child_path),
                            depth: tree.depth_of(existing),
                            seq: child_seq,
                            kind: JobKind::Tracked,
                            writable: entry.writable_by_us(),
                        },
                        category: category(Path::new(&child_path), &state.focus),
                        focus: state.focus.clone(),
                        preopened,
                    });
                    child_dirs += 1;
                    dir_entries.push(DirectoryEntry::new(
                        child_key,
                        name_string,
                        true,
                        ByteSize::ZERO,
                        mtime_ms,
                        true,
                        deletable,
                    ));
                    continue;
                }
            }

            if entry.dev != 0
                && entry.ino != 0
                && !state.visited_dirs.insert((entry.dev, entry.ino))
            {
                // Already reached through another path (firmlink vs. mount
                // point): walk it only once.
                state.progress.boundary_skipped += 1;
                continue;
            }

            // Real directory: open in the tree, enqueue its read.
            let in_refresh = state.refresh_open.contains(&index);
            let tracked = tree.open_dir(index, child_key, &entry.name, mtime_ms, deletable, false);
            if let Some(child_ix) = tracked {
                state.open_dirs += 1;
                // A fresh (non-refresh) directory is one more unit of work the
                // scan must settle; refresh walks reuse already-counted nodes.
                if !in_refresh {
                    state.discovered_dirs += 1;
                }
                if in_refresh {
                    // The new node belongs to the refresh walk; record it so the
                    // cache knows the child now exists for later lookups.
                    state.refresh_open.insert(child_ix);
                    state
                        .existing_cache
                        .entry(index)
                        .or_default()
                        .insert(entry.name.clone(), child_ix);
                }
                let preopened = child_fds.take(&entry.name);
                let count = state.pending_children.entry(index).or_insert(0);
                *count += 1;
                // Giant detection happens in the worker via one `fstat` on
                // this preopened descriptor (directory size does not come back
                // in the bulk result on APFS).
                let child_seq = state.next_seq();
                state.queue.push(OrdDir {
                    queued: QueuedDir {
                        index: child_ix,
                        path: PathBuf::from(&child_path),
                        depth: tree.depth_of(child_ix),
                        seq: child_seq,
                        kind: JobKind::Tracked,
                        writable: entry.writable_by_us(),
                    },
                    category: category(Path::new(&child_path), &state.focus),
                    focus: state.focus.clone(),
                    preopened,
                });
                newly_discovered.push(DiscoveredDir::new(
                    child_key.to_string(),
                    dir_key.to_string(),
                    entry.name.clone(),
                    child_path.clone(),
                    tree.depth_of(child_ix),
                    mtime_ms,
                    entry.dev,
                    entry.ino,
                    entry.is_symlink,
                    deletable,
                ));
            } else {
                // Budget refused: still count the bytes via a size-only job.
                // It is still one directory the scan must settle, so it stays
                // in the progress denominator.
                state.discovered_dirs += 1;
                let count = state.size_only_pending.entry(index).or_insert(0);
                *count += 1;
                let size_seq = state.next_seq();
                state.queue.push(OrdDir {
                    queued: QueuedDir {
                        index,
                        path: PathBuf::from(&child_path),
                        depth: u16::MAX,
                        seq: size_seq,
                        kind: JobKind::SizeOnly,
                        writable: false,
                    },
                    category: 4,
                    focus: state.focus.clone(),
                    preopened: None,
                });
            }
            child_dirs += 1;
            let mut child = DirectoryEntry::new(
                child_key,
                name_string,
                true,
                ByteSize::ZERO,
                mtime_ms,
                true,
                deletable && tracked.is_some(),
            );
            child.untracked = tracked.is_none();
            dir_entries.push(child);
        } else {
            // File (or symlink): count its bytes into the parent.
            //
            // Only a file with more than one link can be a hardlink duplicate, so
            // only those are offered to the dedupe table. A platform that does
            // not report a link count (`nlink == 0`) simply over-counts a
            // hardlinked file, which is the safe direction.
            let size = entry.size();
            let file_id = if entry.nlink > 1 {
                entry.file_id()
            } else {
                None
            };
            if entry.nlink > 1 && file_id.is_none() {
                tree.mark_partial(index);
                state.progress.denied += 1;
            }
            let counted = account_file(state, tree, index, size, file_id);
            signature ^= sift_core::scan::entry_signature(
                name_string.as_bytes(),
                false,
                entry.ino,
                mtime_ms,
                entry.logical_size,
                counted.then(|| size.contribution(cfg!(unix))),
                entry.nlink > 1,
            );
            if counted {
                if let Some(id) = file_id {
                    owners.push((dir_entries.len(), id));
                }
                let retain_threshold = tree.config().file_detail_min_bytes;
                if size.logical >= retain_threshold {
                    tree.retain_file(index, child_key, &entry.name, size, mtime_ms, deletable);
                }
            }
            dir_entries.push(DirectoryEntry::new(
                child_key,
                name_string,
                false,
                if counted { size } else { ByteSize::ZERO },
                mtime_ms,
                false,
                deletable,
            ));
            dir_entries.last_mut().unwrap().inode = entry.ino;
        }
    }

    if !newly_discovered.is_empty() {
        state.journal.discovered(&state.root_text, newly_discovered);
    }

    // Diagnostic only. Never use mtimes as an event cursor.
    state
        .child_max_mtime
        .entry(index)
        .and_modify(|v| *v = (*v).max(max_child_mtime))
        .or_insert(max_child_mtime);

    // Focus determinism: once the initial focus is listed (or found to be
    // unreachable), the coordinator may open the throttle to full parallelism.
    if !more && !state.focus_processed {
        match focus_relation(
            Path::new(&dir_path),
            &state.initial_focus,
            state.initial_focus_real.as_deref(),
        ) {
            FocusRelation::AtTarget => state.focus_processed = true,
            FocusRelation::Ancestor { next } => {
                // If the next chain component is not among this directory's
                // entries, the focus does not exist — release the throttle.
                let reachable = entries
                    .iter()
                    .any(|e| e.is_dir && e.name == next.as_bytes());
                if !reachable {
                    state.focus_processed = true;
                }
            }
            FocusRelation::Unrelated => {}
        }
    }

    child_fds.close_remaining();
    state.dirty.insert(index);

    // A directory with no subdirectories is complete the moment it is listed.
    if state.pending_children.get(&index).copied().unwrap_or(0) == 0
        && !state.size_only_pending.contains_key(&index)
    {
        close_and_cascade(state, tree, index);
    }

    let mut summary = {
        let node = tree.node(index);
        DirectorySummary::new(
            dir_key,
            dir_path,
            node.map(|n| n.size).unwrap_or_default(),
            node.map(|n| n.file_count).unwrap_or(0),
            child_dirs,
            dir_entries,
        )
    };
    summary.signature = signature;
    summary.more = more;
    summary.link_owners = owners;
    state.event_tx.send(ScanEvent::DirectoryListed {
        scan: state.scan_id,
        dir: summary,
    });
}

/// Close `index` and cascade upward while parents become complete.
fn close_and_cascade(state: &mut CoordinatorState, tree: &mut ScanTree, index: u32) {
    let mut cursor = index;
    let mut newly_closed: Vec<ClosedDir> = Vec::new();
    loop {
        let Some(node) = tree.node(cursor) else {
            state.journal.closed(&state.root_text, newly_closed);
            return;
        };
        let parent = node.parent;
        let key = node.key;

        // A refresh root closes through the refresh path: its measured subtree
        // is re-credited to itself and its (closed) ancestors instead of being
        // rolled into the parent a second time or decrementing the pending slot
        // released when the node was first settled as awaiting.
        if state.refresh_roots.contains(&cursor) {
            finish_refresh_root(state, tree, cursor);
            state.journal.closed(&state.root_text, newly_closed);
            return;
        }

        let final_size = tree.node(cursor).map(|node| node.size).unwrap_or_default();
        let final_files = tree.node(cursor).map(|node| node.file_count).unwrap_or(0);
        let status = close_status(tree, cursor);

        tree.close_dir(cursor);
        state.open_dirs = state.open_dirs.saturating_sub(1);
        state.dirty.insert(cursor);
        // `progress.dirs` already counted this directory when its readdir
        // completed (in the Tracked result handler); closing is bookkeeping,
        // not another work unit.
        newly_closed.push(
            ClosedDir::new(
                key.to_string(),
                final_size.logical,
                final_size.physical,
                final_files,
            )
            .with_child_max_mtime(state.child_max_mtime.remove(&cursor).unwrap_or(0)),
        );

        state.event_tx.send(ScanEvent::DirectoryClosed {
            scan: state.scan_id,
            key,
            status,
        });

        if parent == NONE {
            state.journal.closed(&state.root_text, newly_closed);
            return;
        }
        let remaining = {
            let entry = state.pending_children.entry(parent).or_insert(0);
            *entry = entry.saturating_sub(1);
            *entry
        };
        if remaining == 0 {
            state.pending_children.remove(&parent);
        }
        if remaining > 0 || state.size_only_pending.contains_key(&parent) {
            state.journal.closed(&state.root_text, newly_closed);
            return;
        }
        cursor = parent;
    }
}

/// How an ordinary close should be presented, from the node's current flags.
fn close_status(tree: &ScanTree, cursor: u32) -> DirCloseStatus {
    let Some(node) = tree.node(cursor) else {
        return DirCloseStatus::Ok;
    };
    if node.denied() {
        DirCloseStatus::Denied
    } else if node.awaiting() {
        DirCloseStatus::Awaiting
    } else {
        DirCloseStatus::Ok
    }
}

/// Finish the re-walk of a granted subtree at its root node.
///
/// The walk accumulated the subtree into `index` through normal
/// `record_file` / child closes, exactly as in a regular walk. That base is now
/// reset and credited once: to the node itself and to every ancestor up to the
/// first still open (its later close carries the bytes higher). Final sizes are
/// published for the root and each changed ancestor, then `RefreshFinished`
/// tells the front end the totals changed without a new full scan.
fn finish_refresh_root(state: &mut CoordinatorState, tree: &mut ScanTree, index: u32) {
    state.refresh_roots.remove(&index);

    let measured = tree.node(index).map(|node| node.size).unwrap_or_default();
    let files = tree.node(index).map(|node| node.file_count).unwrap_or(0);
    let key = tree
        .node(index)
        .map(|node| node.key)
        .unwrap_or_else(|| NodeKey::from_path(Path::new("")));
    let path = tree.path(index);

    // The root's base was zeroed by prep_refresh; the walk's accumulation in
    // `measured` is credited to its closed ancestors.
    let changed = tree.refresh_propagate(index, measured, files);

    state.open_dirs = state.open_dirs.saturating_sub(1);
    // Do not increment progress.dirs here: this directory was already counted
    // when it first closed in the main walk; a refresh re-settles the same
    // work unit. Counting it again would push coverage past its denominator.
    state.dirty.insert(index);

    state.event_tx.send(ScanEvent::DirectoryClosed {
        scan: state.scan_id,
        key,
        status: DirCloseStatus::Ok,
    });
    let final_size = tree.node(index).map(|node| node.size).unwrap_or(measured);
    state.event_tx.send(ScanEvent::DirectorySized {
        scan: state.scan_id,
        key,
        size: final_size,
        files: tree
            .node(index)
            .map(|node| node.file_count)
            .unwrap_or(files),
        pending: false,
        partial: tree.node(index).is_some_and(|n| n.partial),
        estimated: false,
    });
    for ancestor in changed {
        let Some(node) = tree.node(ancestor) else {
            continue;
        };
        state.event_tx.send(ScanEvent::DirectorySized {
            scan: state.scan_id,
            key: node.key,
            size: node.size,
            files: node.file_count,
            pending: node.pending(),
            partial: node.partial,
            estimated: node.estimated(),
        });
    }

    state.event_tx.send(ScanEvent::RefreshFinished {
        scan: state.scan_id,
        path,
    });
}

/// Recompute every queued category against the current focus.
fn rebuild_categories(state: &mut CoordinatorState) {
    let items: Vec<OrdDir> = state.queue.drain().collect();
    for mut item in items {
        item.category = category(&item.queued.path, &state.focus);
        item.focus = state.focus.clone();
        state.queue.push(item);
    }
}

fn flush_progress(state: &mut CoordinatorState, tree: &Arc<Mutex<ScanTree>>) {
    state.progress.elapsed_secs = state.started.elapsed().as_secs_f64();
    state.progress.queue_depth = state.queue.len() as u64 + state.in_flight as u64;

    let tree_guard = tree.lock().unwrap();
    let total = tree_guard.total();

    // Progress weights work by *file entries*, not by directory count.
    //
    // A pure "directories read / directories discovered" fraction stalls at
    // the tail: by the time only a few thousand directories remain they can be
    // the giant ones (system caches, mail stores) holding a disproportionate
    // share of the files, so the ring sits near 99% for a long time. Files are
    // leaves and dominate the actual readdir work, so weighting by them keeps
    // a huge directory proportional.
    //
    // The total file count is unknown ahead of time, so estimate the work still
    // pending by extrapolating a moving average — files observed per read
    // directory — over the directories not yet read. A floor of 1 keeps a
    // pending directory on the denominator even if every dir seen was empty.
    let unread_dirs = state.discovered_dirs.saturating_sub(state.read_dirs);
    let files_so_far = state.progress.files;
    let avg_files_per_dir = if state.read_dirs > 0 {
        state.files_in_read_dirs as f64 / state.read_dirs as f64
    } else {
        0.0
    };
    let estimated_remaining = unread_dirs as f64 * avg_files_per_dir.max(1.0);
    let file_coverage = if files_so_far > 0 {
        let denom = files_so_far as f64 + estimated_remaining;
        (files_so_far as f64 / denom).clamp(0.0, 1.0)
    } else {
        // No files observed yet (e.g. a tree of empty dirs): fall back to the
        // directory-read fraction so progress still moves off zero.
        if state.discovered_dirs > 0 {
            state.read_dirs as f64 / state.discovered_dirs as f64
        } else {
            0.0
        }
    };
    let coverage = if state.open_dirs > 0 || state.in_flight > 0 {
        // 100% is reserved for a fully settled tree.
        file_coverage.min(0.99)
    } else {
        1.0
    };
    // Hold the peak. The estimate is conservative while unread dirs remain;
    // once they settle it converges to 1.0, which overrides the clamp.
    state.percent_peak = state.percent_peak.max(coverage);
    state.progress.coverage = state.percent_peak;

    // Interim size updates for directories whose totals changed.
    let mut tree_guard = tree_guard;
    let dirty: Vec<u32> = state.dirty.iter().copied().collect();
    state.dirty.clear();
    for (i, index) in dirty.into_iter().enumerate() {
        if i > 0 && i % 1024 == 0 {
            drop(tree_guard);
            state.event_tx.drain(&state.cancel_signal, &state.stop);
            tree_guard = tree.lock().unwrap();
        }
        let Some(node) = tree_guard.node(index) else {
            continue;
        };
        state.event_tx.send(ScanEvent::DirectorySized {
            scan: state.scan_id,
            key: node.key,
            size: node.size,
            files: node.file_count,
            pending: node.pending(),
            partial: node.partial,
            estimated: node.estimated(),
        });
    }
    drop(tree_guard);
    let _ = total;

    state.event_tx.send(ScanEvent::Progress {
        scan: state.scan_id,
        progress: state.progress,
    });
}

// Bounded transport. Charge vector capacities and owned strings, not just
// enum sizes. A receiver holds at most one extra frame while draining it.
const FRAME_EVENTS: usize = 256;
const FRAME_BYTES: usize = 128 * 1024;
const PIPE_BYTES: usize = 8 * 1024 * 1024;
#[derive(Default)]
struct Meter {
    live: AtomicU64,
    peak: AtomicU64,
}
struct Frame {
    events: Vec<ScanEvent>,
    bytes: usize,
}
pub struct EventStream {
    rx: mpsc::Receiver<Frame>,
    meter: Arc<Meter>,
    local: std::cell::RefCell<std::vec::IntoIter<ScanEvent>>,
}
impl<'a> IntoIterator for &'a EventStream {
    type Item = ScanEvent;
    type IntoIter = Box<dyn Iterator<Item = ScanEvent> + 'a>;
    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}
impl EventStream {
    pub fn peak_bytes(&self) -> u64 {
        self.meter.peak.load(AtomicOrdering::Relaxed)
    }
    fn pop(&self) -> Option<ScanEvent> {
        self.local.borrow_mut().next()
    }
    fn open(&self, frame: Frame) -> ScanEvent {
        self.meter
            .live
            .fetch_sub(frame.bytes as u64, AtomicOrdering::Release);
        *self.local.borrow_mut() = frame.events.into_iter();
        self.pop().expect("nonempty event frame")
    }
    pub fn recv(&self) -> Result<ScanEvent, mpsc::RecvError> {
        self.pop()
            .map_or_else(|| self.rx.recv().map(|f| self.open(f)), Ok)
    }
    pub fn recv_timeout(&self, timeout: Duration) -> Result<ScanEvent, mpsc::RecvTimeoutError> {
        self.pop()
            .map_or_else(|| self.rx.recv_timeout(timeout).map(|f| self.open(f)), Ok)
    }
    pub fn try_recv(&self) -> Result<ScanEvent, mpsc::TryRecvError> {
        self.pop()
            .map_or_else(|| self.rx.try_recv().map(|f| self.open(f)), Ok)
    }
    pub fn iter(&self) -> impl Iterator<Item = ScanEvent> + '_ {
        std::iter::from_fn(|| self.recv().ok())
    }
    pub fn try_iter(&self) -> impl Iterator<Item = ScanEvent> + '_ {
        std::iter::from_fn(|| self.try_recv().ok())
    }
}

struct EventSink {
    tx: mpsc::SyncSender<Frame>,
    meter: Arc<Meter>,
    current: Vec<ScanEvent>,
    heap: usize,
    queued: Vec<Frame>,
    first: bool,
    last: Instant,
}
fn event_pipe(frames: usize) -> (EventSink, EventStream) {
    let (tx, rx) = mpsc::sync_channel(frames);
    let meter = Arc::new(Meter::default());
    (
        EventSink {
            tx,
            meter: meter.clone(),
            current: Vec::new(),
            heap: 0,
            queued: Vec::new(),
            first: true,
            last: Instant::now(),
        },
        EventStream {
            rx,
            meter,
            local: std::cell::RefCell::new(Vec::new().into_iter()),
        },
    )
}

fn event_heap(event: &ScanEvent) -> usize {
    use std::mem::size_of;
    match event {
        ScanEvent::DirectoryListed { dir, .. } => {
            dir.path.capacity()
                + dir.entries.capacity() * size_of::<DirectoryEntry>()
                + dir.entries.iter().map(|e| e.name.capacity()).sum::<usize>()
                + dir.link_owners.capacity() * size_of::<(usize, FileId)>()
        }
        ScanEvent::NodesAdopted { nodes, .. } => {
            nodes.capacity() * size_of::<AdoptedNode>()
                + nodes
                    .iter()
                    .map(|n| {
                        n.path.capacity()
                            + n.name.capacity()
                            + n.key.capacity()
                            + n.parent_key.capacity()
                    })
                    .sum::<usize>()
        }
        ScanEvent::PermissionRequested { path, name, .. } => path.capacity() + name.capacity(),
        ScanEvent::RefreshFinished { path, .. } => path.capacity(),
        ScanEvent::Warning { message, .. } => message.capacity(),
        _ => 0,
    }
}
impl EventSink {
    fn seal(&mut self) {
        if self.current.is_empty() {
            return;
        }
        let events = std::mem::take(&mut self.current);
        let bytes =
            std::mem::take(&mut self.heap) + events.capacity() * std::mem::size_of::<ScanEvent>();
        self.queued.push(Frame { events, bytes });
        self.last = Instant::now();
    }
    fn send(&mut self, event: ScanEvent) {
        let heap = event_heap(&event);
        if self.heap + heap > FRAME_BYTES {
            self.seal();
        }
        let immediate = match &event {
            ScanEvent::DirectoryListed { .. } if self.first => {
                self.first = false;
                true
            }
            ScanEvent::Progress { .. }
            | ScanEvent::Finished { .. }
            | ScanEvent::RefreshFinished { .. }
            | ScanEvent::PermissionRequested { .. } => true,
            _ => false,
        };
        self.current.push(event);
        self.heap += heap;
        if immediate || self.current.len() >= FRAME_EVENTS || self.heap >= FRAME_BYTES {
            self.seal();
        }
    }
    // Never wait while holding the tree lock. Only one producer reserves
    // bytes, so a concurrent dequeue can only make more space available.
    fn drain(&mut self, cancel: &AtomicBool, stop: &AtomicBool) {
        if !self.current.is_empty() && self.last.elapsed() >= Duration::from_millis(8) {
            self.seal();
        }
        for mut frame in self.queued.drain(..) {
            let terminal = matches!(frame.events.last(), Some(ScanEvent::Finished { .. }));
            let bytes = frame.bytes as u64;
            assert!(bytes <= PIPE_BYTES as u64);
            loop {
                if stop.load(AtomicOrdering::Relaxed)
                    || (!terminal && cancel.load(AtomicOrdering::Relaxed))
                {
                    break;
                }
                if self.meter.live.load(AtomicOrdering::Acquire) + bytes <= PIPE_BYTES as u64 {
                    let live = self.meter.live.fetch_add(bytes, AtomicOrdering::AcqRel) + bytes;
                    match self.tx.try_send(frame) {
                        Ok(()) => {
                            self.meter.peak.fetch_max(live, AtomicOrdering::Relaxed);
                            break;
                        }
                        Err(mpsc::TrySendError::Disconnected(_)) => return,
                        Err(mpsc::TrySendError::Full(f)) => frame = f,
                    }
                    self.meter.live.fetch_sub(bytes, AtomicOrdering::Release);
                }
                std::thread::sleep(Duration::from_micros(50));
            }
        }
    }
}
impl CoordinatorState {
    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }
}

// ---- worker-side reading ---------------------------------------------------

enum DirJob {
    Tracked {
        index: u32,
        path: PathBuf,
        /// Whether this directory is writable for us, already determined
        /// from the mode bits in its parent's bulk result (or by a one-time
        /// probe for the root). Workers never fstat for this.
        writable: bool,
        /// Descriptor inherited from the parent's read. `None` opens by path.
        preopened: Option<i32>,
    },
    SizeOnly {
        parent: u32,
        root_dev: u64,
        path: PathBuf,
    },
}

/// Close an inherited descriptor if a dispatched job is ever dropped
/// undelivered (a drained channel on shutdown). Jobs destructured by a
/// worker move the descriptor out, so this does not double-close.
#[cfg(unix)]
impl Drop for DirJob {
    fn drop(&mut self) {
        if let DirJob::Tracked {
            preopened: Some(fd),
            ..
        } = self
        {
            close_raw_fd(*fd);
        }
    }
}

enum DirResult {
    Link {
        parent: u32,
        id: FileId,
        size: ByteSize,
    },
    Tracked {
        more: bool,
        index: u32,
        writable: bool,
        entries: Result<Vec<RawEntry>, ReadErrorKind>,
        /// Preopened subdirectory descriptors, keyed by child name. Empty when
        /// the directory itself could not be opened.
        child_fds: ChildFdMap,
    },
    Sized {
        parent: u32,
        totals: WalkTotals,
    },
}

#[cfg(test)]
static INJECT_TCC: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[cfg(test)]
fn inject_read_error(path: &Path, entries: &mut Result<Vec<RawEntry>, ReadErrorKind>) {
    let mut faults = INJECT_TCC.lock().unwrap();
    if let Some(i) = faults.iter().position(|p| p == path) {
        faults.swap_remove(i);
        *entries = Err(ReadErrorKind::PermissionTcc);
    }
}

fn read_job(
    mut job: DirJob,
    want_physical: bool,
    cancel: &AtomicBool,
    buffer: &mut BulkBuffer,
    tx: &mpsc::SyncSender<DirResult>,
    scope: Option<&PreviewRoot>,
) -> DirResult {
    match &mut job {
        DirJob::Tracked {
            index,
            path,
            writable,
            preopened,
        } => {
            // Every directory — including giant flat ones — is read inline so
            // the finished tree is exact with every parent equal to the sum of
            // its children. A tied worker is hidden by the rest of the pool.
            let index = *index;
            let writable = scope.is_none() && *writable;
            let mut preopened = preopened.take();
            let path = std::mem::take(path);
            let emit = |entries| {
                !cancel.load(AtomicOrdering::Acquire)
                    && tx
                        .send(DirResult::Tracked {
                            index,
                            writable,
                            entries: Ok(entries),
                            child_fds: ChildFdMap::default(),
                            more: true,
                        })
                        .is_ok()
            };
            let outcome = match scope {
                Some(root) => ReadOutcome {
                    entries: root.read(&path, buffer, emit),
                    child_fds: ChildFdMap::default(),
                },
                None => read_chunked(preopened.take(), &path, want_physical, buffer, 8192, emit),
            };
            #[cfg(test)]
            let outcome = {
                let mut result = outcome;
                inject_read_error(&path, &mut result.entries);
                result
            };
            DirResult::Tracked {
                more: false,
                index,
                writable,
                entries: outcome.entries,
                child_fds: outcome.child_fds,
            }
        }
        DirJob::SizeOnly {
            parent,
            root_dev,
            path,
        } => {
            let parent = *parent;
            let path = std::mem::take(path);
            // All size-only branches and tracked jobs must claim an inode in
            // the same scan tree. Link claims precede the terminal Sized.
            let totals = walk_untracked(
                &path,
                *root_dev,
                want_physical,
                cancel,
                buffer,
                scope,
                |id, size| {
                    let _ = tx.send(DirResult::Link { parent, id, size });
                    false
                },
            );
            DirResult::Sized { parent, totals }
        }
    }
}

/// Sum a subtree without building any tree nodes, deduping hardlinks in a
/// local set the same way the tracked walk does. Iterative so worker stack
/// usage is bounded regardless of tree depth.
///
/// Cancellation: a size-only subtree can hold one worker for a long time, so
/// the cancel flag is polled before each directory and periodically inside a
/// large flat one. On cancel the partial totals are returned; the coordinator
/// discards results after it observes cancellation.
#[cfg(test)]
fn size_only_walk(
    path: &Path,
    want_physical: bool,
    cancel: &AtomicBool,
    buffer: &mut BulkBuffer,
) -> (ByteSize, u32) {
    let mut seen_links = HashSet::new();
    let totals = walk_untracked(
        path,
        root_identity(path).0,
        want_physical,
        cancel,
        buffer,
        None,
        |id, _| seen_links.insert(id),
    );
    (totals.bytes, totals.files.try_into().unwrap())
}

/// Non-link contributions only. Link claims are settled on the coordinator
/// before this result, against the same table as tracked files.
#[derive(Default)]
struct WalkTotals {
    bytes: ByteSize,
    files: u64,
    dirs: u64,
    denied: u64,
    boundary_skipped: u64,
}

fn walk_untracked(
    path: &Path,
    root_dev: u64,
    want_physical: bool,
    cancel: &AtomicBool,
    buffer: &mut BulkBuffer,
    scope: Option<&PreviewRoot>,
    mut charge: impl FnMut(FileId, ByteSize) -> bool,
) -> WalkTotals {
    let mut totals = WalkTotals::default();
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.load(AtomicOrdering::SeqCst) {
            break;
        }
        totals.dirs += 1;
        let mut incomplete = false;
        let mut fold = |entries: Vec<RawEntry>| {
            for (seen, entry) in entries.into_iter().enumerate() {
                if seen % CANCEL_CHECK_EVERY == 0 && cancel.load(AtomicOrdering::Acquire) {
                    return false;
                }
                if entry.name == b"." || entry.name == b".." {
                    continue;
                }
                let Ok(name) = std::str::from_utf8(&entry.name) else {
                    incomplete = true;
                    continue;
                };
                if entry.is_dir && !entry.is_symlink {
                    if cfg!(unix) && (root_dev == 0 || entry.file_id().is_none()) {
                        incomplete = true;
                        continue;
                    }
                    if root_dev != 0 && entry.dev != root_dev {
                        totals.boundary_skipped += 1;
                        continue;
                    }
                    stack.push(dir.join(name));
                } else {
                    if entry.nlink > 1 {
                        match entry.file_id() {
                            Some(id) if !charge(id, entry.size()) => continue,
                            None => incomplete = true,
                            _ => {}
                        }
                    }
                    totals.bytes += entry.size();
                    totals.files += 1;
                }
            }
            true
        };
        // A failed tail does not undo already emitted pages or their link
        // claims. Keep the observed totals, but never certify the prefix.
        let tail = match scope {
            Some(root) => root.read(&dir, buffer, &mut fold),
            None => read_chunked_untracked(&dir, want_physical, buffer, 8192, &mut fold),
        };
        #[cfg(test)]
        let tail = {
            let mut tail = tail;
            inject_read_error(&dir, &mut tail);
            tail
        };
        match tail {
            Ok(tail) => {
                fold(tail);
            }
            Err(_) => incomplete = true,
        }
        if incomplete {
            totals.denied += 1;
        }
    }
    totals
}

/// Poll cancellation once per this many entries while summing a flat directory.
const CANCEL_CHECK_EVERY: usize = 4096;

// ---- path helpers ----------------------------------------------------------

/// The next path component of `focus` after `ancestor`, as a `String`, or an
/// empty string when `focus` is not under `ancestor`.
/// How a listed directory sits relative to the initial focus.
#[derive(Debug, PartialEq, Eq)]
enum FocusRelation {
    Unrelated,
    /// The listed directory is the focus itself.
    AtTarget,
    /// The listed directory contains the focus; `next` is the entry name to
    /// follow, exposed so callers can test whether the chain still exists.
    Ancestor {
        next: String,
    },
}

/// Decide the relation of a just-listed `dir` to the initial focus.
///
/// Both the lexical view (normalized components) and, when available, the
/// realpath view are tested: a focus given as `/tmp/x` while the walker
/// reached `/private/tmp/x` matches through the canonical path.
fn focus_relation(dir: &Path, focus: &Path, real_focus: Option<&Path>) -> FocusRelation {
    let norm_dir = normalize(dir);
    let norm_focus = normalize(focus);
    if norm_dir == norm_focus {
        return FocusRelation::AtTarget;
    }

    if let Some(real_focus) = real_focus {
        if let Ok(real_dir) = std::fs::canonicalize(&norm_dir) {
            if real_dir == real_focus {
                return FocusRelation::AtTarget;
            }
            if let Some(next) = next_path_component(&real_dir, real_focus) {
                return FocusRelation::Ancestor { next };
            }
        }
    }

    if let Some(next) = next_path_component(&norm_dir, &norm_focus) {
        return FocusRelation::Ancestor { next };
    }
    FocusRelation::Unrelated
}

/// The entry name immediately below `dir` on the component chain to `focus`,
/// when `dir` is a proper ancestor of `focus`. Component-level comparison
/// instead of string splitting, so trailing separators cannot fool it.
fn next_path_component(dir: &Path, focus: &Path) -> Option<String> {
    let mut chain = focus.components();
    for component in dir.components() {
        let ahead = chain.next()?;
        if ahead != component {
            return None;
        }
    }
    chain
        .next()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
}

/// Collapse `.`/`..` components and trailing separators without touching the
/// filesystem. A `..` that escapes the path's own root is left in place.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn join_bytes(dir: &str, name: &[u8]) -> String {
    let mut out = String::with_capacity(dir.len() + name.len() + 1);
    out.push_str(dir);
    // Use the platform separator: the front end compares these strings with
    // `PathBuf::to_string_lossy()`, which is "\\" on Windows and "/" elsewhere.
    let sep = std::path::MAIN_SEPARATOR;
    if !out.ends_with(sep) {
        out.push(sep);
    }
    out.push_str(&String::from_utf8_lossy(name));
    out
}

/// Promote the calling thread to `USER_INITIATED` QoS on macOS so the scan
/// pool is scheduled onto the performance cores instead of sharing the
/// efficiency cluster. Rust-spawned threads otherwise inherit a default tier
/// that the scheduler is free to park on the low-power cores. Best effort:
/// any failure is ignored because priority is only a performance hint.
#[cfg(target_os = "macos")]
fn promote_thread_qos() {
    use std::ffi::c_void;
    use std::os::raw::c_int;

    // <sys/qos.h>. Directory walking is I/O-bound and runs alongside the
    // user's apps: default to the background-friendly UTILITY tier instead of
    // USER_INITIATED, so a full-volume scan never starves the foreground.
    // SIFT_SCAN_QOS=user restores the old behavior.
    const QOS_CLASS_UTILITY: u32 = 0x20;
    const QOS_CLASS_USER_INITIATED: u32 = 0x25;

    // `pthread_t` is an opaque pointer on macOS; declare just what we need so
    // this crate does not have to link libc directly.
    type PthreadT = *mut c_void;

    extern "C" {
        fn pthread_self() -> PthreadT;
        fn pthread_set_qos_class_np(
            thread: PthreadT,
            qos_class: u32,
            relative_priority: c_int,
        ) -> c_int;
    }

    let class = if std::env::var("SIFT_SCAN_QOS").as_deref() == Ok("user") {
        QOS_CLASS_USER_INITIATED
    } else {
        QOS_CLASS_UTILITY
    };
    unsafe {
        let _ = pthread_set_qos_class_np(pthread_self(), class, 0);
    }
}

/// Non-macOS: no thread QoS concept to tune.
#[cfg(not(target_os = "macos"))]
fn promote_thread_qos() {}

fn tree_config_for(policy: &ScanPolicy) -> TreeConfig {
    TreeConfig::from_scan_policy(policy)
}

/// The (device, inode) of the scan root, used to keep the walk on one volume
/// and to detect directories reached through more than one path. `(0, 0)`
/// when unavailable. On Unix an unknown device prevents safe descent.
fn root_identity(root: &Path) -> (u64, u64) {
    let Some(dev) = sift_platform::volume::device_id(root) else {
        return (0, 0);
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let ino = std::fs::metadata(root).map(|meta| meta.ino()).unwrap_or(0);
        (dev, ino)
    }
    #[cfg(not(unix))]
    {
        // Inode identity is not available through stable std on Windows; the
        // walk still stays on the root device via `dev` when it is known.
        let _ = root;
        (dev, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RestoredDir, RestoredScan};
    use sift_core::ScanId;
    use std::time::Duration;

    /// A unique temp tree per test: tests in one process share a pid, so a
    /// fixed name would let them delete each other's fixtures.
    fn temp_tree(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("sift-scan-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("a/b/c")).unwrap();
        std::fs::create_dir_all(base.join("x")).unwrap();
        std::fs::write(base.join("a/one.bin"), vec![b'1'; 100]).unwrap();
        std::fs::write(base.join("a/b/two.bin"), vec![b'2'; 200]).unwrap();
        std::fs::write(base.join("a/b/c/three.bin"), vec![b'3'; 300]).unwrap();
        std::fs::write(base.join("x/skip.bin"), vec![b'4'; 400]).unwrap();
        base
    }

    fn drain(handle: &ScanHandle) -> Vec<ScanEvent> {
        let mut events = Vec::new();
        while let Ok(event) = handle.events.recv() {
            let finished = matches!(event, ScanEvent::Finished { .. });
            events.push(event);
            if finished {
                break;
            }
        }
        events
    }

    /// Permission decisions can be handled by the coordinator's post-completion
    /// linger loop, whose warning/denied-close can land *after* `Finished` (the
    /// main walk is done but the thread waits on the permission channel). Drain
    /// those trailing events with a bounded deadline instead of racing them.
    fn drain_including_lingering(handle: &ScanHandle) -> Vec<ScanEvent> {
        let mut events = drain(handle);
        let deadline = Instant::now() + Duration::from_millis(1_500);
        while Instant::now() < deadline {
            match handle.events.recv_timeout(Duration::from_millis(50)) {
                Ok(event) => events.push(event),
                Err(_) => {
                    // Stop once the denied close and its warning are both seen,
                    // so the common path never pays the full deadline.
                    let closed = events
                        .iter()
                        .any(|e| matches!(e, ScanEvent::DirectoryClosed { .. }));
                    let warned = events
                        .iter()
                        .any(|e| matches!(e, ScanEvent::Warning { .. }));
                    if closed && warned {
                        break;
                    }
                }
            }
        }
        events
    }

    #[test]
    fn scans_a_tree_and_rolls_sizes_up() {
        let base = temp_tree("rollup");
        let engine = ScanEngine::with_workers(2);
        let handle = engine
            .scan(
                ScanRequest::new(ScanId(1), base.clone())
                    .with_focus(base.join("a"))
                    .with_volume_used_bytes(1000),
            )
            .unwrap();
        let events = drain(&handle);
        handle.join();

        // A DirectoryListed for the root and for "a".
        assert!(events
            .iter()
            .any(|e| matches!(e, ScanEvent::DirectoryListed { dir, .. } if dir.path == base.to_string_lossy())));
        assert!(events.iter().any(|e| matches!(
            e,
            ScanEvent::DirectoryListed { dir, .. } if dir.path == base.join("a").to_string_lossy()
        )));

        // Final totals: 100 + 200 + 300 + 400 = 1000 logical bytes.
        let tree = handle.tree.lock().unwrap();
        assert_eq!(tree.total().logical, 1000);
        assert_eq!(tree.node(0).unwrap().file_count, 4);
        drop(tree);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn focus_directory_beats_non_ancestors() {
        let base = temp_tree("focus");
        let engine = ScanEngine::with_workers(4);
        let focus = base.join("a");
        let handle = engine
            .scan(ScanRequest::new(ScanId(2), base.clone()).with_focus(focus.clone()))
            .unwrap();

        // Tree-building walks open a parent before its children, so the root is
        // necessarily listed first. The priority contract is that the focus
        // directory is published before any sibling or unrelated subtree.
        let mut focus_index: Option<usize> = None;
        let mut sibling_index: Option<usize> = None;
        let mut listed: Vec<String> = Vec::new();
        loop {
            match handle.events.recv() {
                Ok(ScanEvent::DirectoryListed { dir, .. }) => {
                    if dir.path == focus.to_string_lossy() {
                        focus_index = Some(listed.len());
                    }
                    // The "x" directory is a sibling of focus; it must lose.
                    if dir.path == base.join("x").to_string_lossy() {
                        sibling_index = Some(listed.len());
                    }
                    listed.push(dir.path.clone());
                }
                Ok(ScanEvent::Finished { .. }) => break,
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        let focus_ix = focus_index.expect("focus directory was listed");
        if let Some(sib_ix) = sibling_index {
            assert!(
                focus_ix < sib_ix,
                "focus ({focus_ix}) must be listed before sibling ({sib_ix}); order: {listed:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unreadable_directory_is_denied_not_fatal() {
        let base = temp_tree("denied");
        let engine = ScanEngine::with_workers(2);
        let handle = engine
            .scan(ScanRequest::new(ScanId(3), base.clone()))
            .unwrap();
        let events = drain(&handle);
        handle.join();

        let finished = events
            .iter()
            .find_map(|e| match e {
                ScanEvent::Finished { outcome, .. } => Some(*outcome),
                _ => None,
            })
            .expect("Finished event");
        assert_eq!(finished, ScanOutcome::Completed);
        assert!(events
            .iter()
            .any(|e| matches!(e, ScanEvent::Progress { progress, .. } if progress.dirs >= 3)));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    extern "C" {
        fn geteuid() -> u32;
    }

    /// chmod-based permission tests are meaningless for root, which bypasses
    /// mode bits. Non-Unix platforms never run those tests.
    fn running_as_root() -> bool {
        #[cfg(unix)]
        {
            unsafe { geteuid() == 0 }
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Pull events until a `PermissionRequested` arrives (or the scan ends /
    /// ten seconds elapse).
    fn next_permission_request(handle: &ScanHandle) -> Option<(NodeKey, String)> {
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while Instant::now() < deadline {
            match handle
                .events
                .recv_timeout(std::time::Duration::from_millis(200))
            {
                Ok(ScanEvent::PermissionRequested { key, path, .. }) => {
                    return Some((key, path));
                }
                Ok(ScanEvent::Finished { .. }) => return None,
                Ok(_) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
            }
        }
        None
    }

    /// Drain events until `Finished`, with an overall timeout. Returns whether
    /// it arrived.
    fn wait_for_finished(handle: &ScanHandle) -> bool {
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            match handle
                .events
                .recv_timeout(remaining.min(Duration::from_millis(50)))
            {
                Ok(ScanEvent::Finished { .. }) => return true,
                Ok(_) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return false,
            }
        }
    }

    /// Drain events until a post-completion refresh finishes.
    fn wait_for_refresh(handle: &ScanHandle) -> bool {
        let deadline = Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            match handle
                .events
                .recv_timeout(remaining.min(Duration::from_millis(50)))
            {
                Ok(ScanEvent::RefreshFinished { .. }) => return true,
                Ok(_) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return false,
            }
        }
    }

    #[test]
    fn injected_tcc_denial_and_post_scan_grant() {
        let base = temp_tree("denial-tcc");
        let locked = base.join("x");
        INJECT_TCC.lock().unwrap().push(locked.clone());
        let h = ScanEngine::with_workers(2)
            .scan(ScanRequest::new(ScanId(90), base.clone()))
            .unwrap();
        let mut denied = None;
        for e in &h.events {
            match e {
                ScanEvent::PermissionRequested { key, path, tcc, .. } => {
                    assert!(tcc);
                    assert_eq!(path, locked.to_string_lossy());
                    denied = Some(key);
                }
                ScanEvent::DirectoryListed { dir, .. } => {
                    assert_ne!(dir.path, locked.to_string_lossy())
                }
                ScanEvent::Finished { .. } => break,
                _ => {}
            }
        }
        assert_eq!(h.tree.lock().unwrap().total().logical, 600);
        h.control()
            .resolve_permission(denied.unwrap().to_string(), true, None)
            .unwrap();
        assert!(wait_for_refresh(&h));
        assert_eq!(h.tree.lock().unwrap().total().logical, 1000);
        h.control().shutdown();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn scan_completes_with_awaiting_dir_then_grant_rewalks_it() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return;
        }

        let base = temp_tree("permgrant");
        let locked = base.join("x");
        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&locked, perms).unwrap();

        let engine = ScanEngine::with_workers(2);
        let handle = engine
            .scan(ScanRequest::new(ScanId(10), base.clone()))
            .unwrap();
        let (key, path) = next_permission_request(&handle)
            .expect("an unreadable directory must request permission");
        assert_eq!(path, locked.to_string_lossy());

        // The scan completes despite the unresolved directory: it was settled
        // at zero so the tree fully closes.
        assert!(
            wait_for_finished(&handle),
            "the scan must not wait for authorization"
        );
        assert_eq!(
            handle.tree.lock().unwrap().total().logical,
            600,
            "the awaiting subtree contributes nothing"
        );

        // User grants after completion: restore access and send the decision.
        // The directory is refresh-walked and its 400 bytes patch the totals.
        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&locked, perms).unwrap();
        handle
            .control()
            .resolve_permission(key.to_string(), true, None)
            .unwrap();
        assert!(
            wait_for_refresh(&handle),
            "the grant must finish a refresh walk"
        );

        let tree = handle.tree.lock().unwrap();
        assert_eq!(
            tree.total().logical,
            1000,
            "x's 400 bytes counted after grant"
        );
        assert_eq!(
            tree.node(0).unwrap().size.logical,
            1000,
            "the refreshed subtree reaches the root"
        );
        drop(tree);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn explicit_skip_marks_awaiting_directory_denied() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return;
        }

        let base = temp_tree("permskip");
        let locked = base.join("x");
        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&locked, perms).unwrap();

        let mut engine = ScanEngine::with_workers(2);
        engine.await_skip = true;
        let handle = engine
            .scan(ScanRequest::new(ScanId(11), base.clone()))
            .unwrap();
        let (key, path) = next_permission_request(&handle)
            .expect("an unreadable directory must request permission");
        assert_eq!(path, locked.to_string_lossy());

        // Explicit skip: the already-settled node is marked denied; the scan
        // completes without the x subtree.
        handle
            .control()
            .resolve_permission(key.to_string(), false, None)
            .unwrap();
        let events = drain_including_lingering(&handle);

        assert!(events.iter().any(|e| matches!(
            e,
            ScanEvent::Finished {
                outcome: ScanOutcome::Completed,
                ..
            }
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            ScanEvent::Warning { message, .. } if message.contains("x")
        )));
        let denied = events.iter().find_map(|e| match e {
            ScanEvent::Finished { progress, .. } => Some(progress.denied),
            _ => None,
        });
        assert!(
            denied.unwrap_or(0) >= 1,
            "the skip is counted as denied: {denied:?}"
        );
        let tree = handle.tree.lock().unwrap();
        assert_eq!(
            tree.total().logical,
            600,
            "the skipped subtree contributes nothing"
        );
        drop(tree);

        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&locked, perms).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn one_grant_then_one_skip_after_finished() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return;
        }
        let root = temp_tree("two-pending");
        let a = root.join("x");
        let b = root.join("second");
        std::fs::create_dir(&b).unwrap();
        for d in [&a, &b] {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        let h = ScanEngine::with_workers(2)
            .scan(ScanRequest::new(ScanId(45), root.clone()))
            .unwrap();
        let events = drain(&h);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ScanEvent::PermissionRequested { .. }))
                .count(),
            2
        );
        assert!(events
            .iter()
            .any(|e| matches!(e,ScanEvent::Finished{progress,..} if progress.awaiting==2)));
        std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o755)).unwrap();
        h.control()
            .resolve_permission(NodeKey::from_path(&a).to_string(), true, None)
            .unwrap();
        assert!(wait_for_refresh(&h));
        let key = NodeKey::from_path(&b);
        h.control()
            .resolve_permission(key.to_string(), false, None)
            .unwrap();
        loop {
            if matches!(h.events.recv_timeout(Duration::from_secs(3)).unwrap(),ScanEvent::DirectoryClosed{key:k,status:DirCloseStatus::Denied,..} if k==key)
            {
                break;
            }
        }
        h.control().shutdown();
        std::fs::set_permissions(&b, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn ancestor_grant_rewalks_every_awaiting_directory_inside() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return;
        }

        let base = std::env::temp_dir().join(format!("sift-scan-fanout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("x")).unwrap();
        std::fs::create_dir_all(base.join("y")).unwrap();
        std::fs::write(base.join("x/xb.bin"), vec![b'x'; 400]).unwrap();
        std::fs::write(base.join("y/yb.bin"), vec![b'y'; 700]).unwrap();

        let lock = |path: &Path| {
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o000);
            std::fs::set_permissions(path, perms).unwrap();
        };
        lock(&base.join("x"));
        lock(&base.join("y"));

        let engine = ScanEngine::with_workers(2);
        let handle = engine
            .scan(ScanRequest::new(ScanId(20), base.clone()).with_volume_used_bytes(1100))
            .unwrap();

        // Both siblings settle as awaiting before any decision.
        let (first_key, _) = next_permission_request(&handle)
            .expect("an unreadable directory must request permission");
        let mut awaiting_seen = 0u64;
        let mut finished_seen = false;
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while Instant::now() < deadline {
            match handle
                .events
                .recv_timeout(std::time::Duration::from_millis(200))
            {
                Ok(ScanEvent::Progress { progress, .. }) => {
                    awaiting_seen = awaiting_seen.max(progress.awaiting);
                    if awaiting_seen >= 2 {
                        break;
                    }
                }
                Ok(ScanEvent::Finished { .. }) => {
                    finished_seen = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(
            awaiting_seen >= 2,
            "both locked dirs must await: {awaiting_seen}"
        );

        // The scan finishes with both dirs unresolved.
        if !finished_seen {
            assert!(
                wait_for_finished(&handle),
                "the scan must complete on its own"
            );
        }
        assert_eq!(
            handle.tree.lock().unwrap().total().logical,
            0,
            "nothing counted while both subtrees await"
        );

        // User unlocks both and grants the parent folder. A single decision
        // refresh-walks the root, reusing both awaiting nodes in place.
        let unlock = |path: &Path| {
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        };
        unlock(&base.join("x"));
        unlock(&base.join("y"));
        handle
            .control()
            .resolve_permission(
                first_key.to_string(),
                true,
                Some(base.to_string_lossy().into()),
            )
            .unwrap();
        assert!(
            wait_for_refresh(&handle),
            "the ancestor grant must finish a refresh walk"
        );

        let tree = handle.tree.lock().unwrap();
        assert_eq!(
            tree.total().logical,
            1100,
            "both subtrees counted after one ancestor grant"
        );
        drop(tree);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn awaiting_directory_completes_at_100_then_grant_stays_at_100() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return;
        }

        let base = temp_tree("pctpark");
        let locked = base.join("x");
        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&locked, perms).unwrap();

        let engine = ScanEngine::with_workers(2);
        let handle = engine
            .scan(
                ScanRequest::new(ScanId(21), base.clone())
                    // Accessible bytes (600) equal the declared volume usage.
                    // The unresolved dir no longer holds the tree open.
                    .with_volume_used_bytes(600),
            )
            .unwrap();
        let (key, _) = next_permission_request(&handle)
            .expect("an unreadable directory must request permission");

        // Scan completes with the tree fully closed: coverage reaches 100%
        // even though the x subtree is unresolved.
        let events = drain(&handle);
        let final_coverage = events.iter().rev().find_map(|e| match e {
            ScanEvent::Finished { progress, .. } => Some(progress.coverage),
            _ => None,
        });
        assert_eq!(final_coverage, Some(1.0), "a closed tree reports 100%");

        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&locked, perms).unwrap();
        handle
            .control()
            .resolve_permission(key.to_string(), true, None)
            .unwrap();
        assert!(
            wait_for_refresh(&handle),
            "the grant must finish a refresh walk"
        );

        let tree = handle.tree.lock().unwrap();
        assert_eq!(tree.total().logical, 1000);
        assert_eq!(tree.node(0).unwrap().size.logical, 1000);
        drop(tree);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn progress_is_driven_by_directories_without_a_volume_byte_hint() {
        // No `with_volume_used_bytes`: a single-folder or focus scan has no
        // trustworthy whole-volume denominator. Progress must still start at
        // zero, advance strictly inside (0,1) while walking, and end at
        // exactly 1.0 on completion — it must not sit at 0% and jump to 100.
        let tag = "pct-dirlen";
        let base = std::env::temp_dir().join(format!("sift-scan-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        const DIRS: u32 = 8000;
        for i in 0..DIRS {
            let dir = base.join(format!("d{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            // A few files each: scan time is dominated by thousands of
            // directory enumerations, while keeping fixture creation cheap.
            for j in 0..3u32 {
                std::fs::write(dir.join(format!("f{j}")), vec![5u8; 100]).unwrap();
            }
        }

        // One worker keeps many directories open at once, so a mid-scan flush
        // sees both settled and unsettled work units.
        let engine = ScanEngine::with_workers(1);
        let handle = engine
            .scan(ScanRequest::new(ScanId(81), base.clone()))
            .unwrap();

        let mut interim = Vec::new();
        let mut final_cov = None;
        while let Ok(event) = handle.events.recv_timeout(Duration::from_secs(30)) {
            match event {
                ScanEvent::Progress { progress, .. } => interim.push(progress.coverage),
                ScanEvent::Finished { progress, .. } => {
                    final_cov = Some(progress.coverage);
                    break;
                }
                _ => {}
            }
        }
        handle.join();

        assert_eq!(final_cov, Some(1.0), "completion must align with 100%");
        assert!(
            interim.iter().any(|&c| c > 0.0 && c < 1.0),
            "progress must advance through the middle, got {interim:?}"
        );
        for c in &interim {
            assert!((0.0..=1.0).contains(c), "coverage out of range: {c}");
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn progress_final_is_100_with_one_file_heavy_directory() {
        // Regression for the long 99% plateau: thousands of empty directories
        // plus one directory holding almost every file. Whatever the interim
        // estimate looks like, completion must report exactly 1.0 and interim
        // frames must stay within (0,1] without overflowing past the clamp.
        let tag = "pct-heavy";
        let base = std::env::temp_dir().join(format!("sift-scan-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        const EMPTY_DIRS: u32 = 2000;
        for i in 0..EMPTY_DIRS {
            std::fs::create_dir_all(base.join(format!("empty{i}"))).unwrap();
        }
        let heavy = base.join("heavy");
        std::fs::create_dir_all(&heavy).unwrap();
        for i in 0..20_000u32 {
            std::fs::write(heavy.join(format!("f{i}")), vec![6u8; 100]).unwrap();
        }

        let engine = ScanEngine::with_workers(4);
        let handle = engine
            .scan(ScanRequest::new(ScanId(82), base.clone()))
            .unwrap();

        let mut interim = Vec::new();
        let mut final_files = 0;
        let mut final_cov = None;
        while let Ok(event) = handle.events.recv_timeout(Duration::from_secs(30)) {
            match event {
                ScanEvent::Progress { progress, .. } => interim.push(progress),
                ScanEvent::Finished { progress, .. } => {
                    final_files = progress.files;
                    final_cov = Some(progress.coverage);
                    break;
                }
                _ => {}
            }
        }
        handle.join();

        assert_eq!(final_cov, Some(1.0), "a settled tree reports 100%");
        assert_eq!(
            final_files, 20_000,
            "every file in the heavy dir is counted"
        );
        for p in &interim {
            assert!(
                (0.0..=1.0).contains(&p.coverage),
                "coverage out of range: {}",
                p.coverage
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cancel_stops_with_partial_results() {
        let base = temp_tree("cancel");
        let engine = ScanEngine::with_workers(4);
        let handle = engine
            .scan(ScanRequest::new(ScanId(4), base.clone()))
            .unwrap();
        // Cancel quickly; the coordinator must emit Cancelled eventually.
        handle.cancel();
        let events = drain(&handle);
        handle.join();
        let outcome = events.iter().find_map(|e| match e {
            ScanEvent::Finished { outcome, .. } => Some(*outcome),
            _ => None,
        });
        assert_eq!(outcome, Some(ScanOutcome::Cancelled));

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cancellation while workers are busy must reach `Finished(Cancelled)`
    /// promptly: the coordinator polls the flag on every 50 ms wait slice and
    /// workers observe it between directories, so a cancel pressed mid-scan must
    /// never wait for the whole volume walk to finish.
    #[test]
    fn cancel_during_an_active_scan_finishes_within_a_short_bound() {
        // A wide flat directory keeps a worker inside one bulk enumeration,
        // reproducing the "cancel pressed while reading a huge folder" case.
        let tag = "cancel-latency";
        let base = std::env::temp_dir().join(format!("sift-scan-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let big = base.join("big");
        std::fs::create_dir_all(&big).unwrap();
        for i in 0..20_000u32 {
            std::fs::write(big.join(format!("f{i}")), b"x").unwrap();
        }

        let engine = ScanEngine::with_workers(2);
        let handle = engine
            .scan(ScanRequest::new(ScanId(71), base.clone()))
            .unwrap();

        // Wait for the first progress frame (emitted right after the first jobs
        // are dispatched, before any read returns), then cancel. A fixed sleep
        // is racy: on a fast runner the 20k-entry scan can finish first, so the
        // outcome is Completed and the cancel flag arrives too late.
        let first = handle
            .events
            .recv_timeout(Duration::from_secs(10))
            .expect("the scan must emit an initial progress frame");
        if matches!(first, ScanEvent::Finished { .. }) {
            // The machine finished before we could cancel; nothing to assert.
            handle.join();
            let _ = std::fs::remove_dir_all(&base);
            return;
        }

        handle.cancel();
        let started = Instant::now();
        let mut cancelled = false;
        while let Ok(event) = handle.events.recv_timeout(Duration::from_secs(10)) {
            if let ScanEvent::Finished {
                outcome: ScanOutcome::Cancelled,
                ..
            } = event
            {
                cancelled = true;
                break;
            }
        }
        let elapsed = started.elapsed();
        handle.join();

        assert!(cancelled, "the scan must end as Cancelled");
        assert!(
            elapsed < Duration::from_secs(1),
            "cancel took {elapsed:?}, longer than the responsiveness bound"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// A cancel already set before the walk starts must return at once, with
    /// no directories read.
    #[test]
    fn size_only_walk_returns_immediately_when_precancelled() {
        let base = temp_tree("precancel");
        let cancel = AtomicBool::new(true);
        let mut buffer = BulkBuffer::new();
        let (size, files) = size_only_walk(&base, false, &cancel, &mut buffer);
        assert_eq!(size, ByteSize::ZERO);
        assert_eq!(files, 0);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Cancel must land in the middle of a long walk, and the returned totals
    /// must be a strict subset of the uncancelled totals.
    #[test]
    fn size_only_walk_stops_mid_tree_when_cancelled() {
        let tag = "walkcancel";
        let base = std::env::temp_dir().join(format!("sift-scan-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // Many leaf directories: hundreds of readdir calls give the cancel
        // flip a wide window to land mid-walk.
        const DIRS: u32 = 500;
        const PER_DIR: u32 = 40;
        for i in 0..DIRS {
            let dir = base.join(format!("d{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            for j in 0..PER_DIR {
                std::fs::write(dir.join(format!("f{j}")), b"x").unwrap();
            }
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_c = Arc::clone(&cancel);
        let root = base.clone();
        let walker = std::thread::spawn(move || {
            let mut buffer = BulkBuffer::new();
            size_only_walk(&root, false, &cancel_c, &mut buffer)
        });
        std::thread::sleep(Duration::from_millis(5));
        cancel.store(true, AtomicOrdering::SeqCst);
        let (partial, partial_files) = walker.join().unwrap();

        // The same tree uncancelled gives the true totals.
        let idle = AtomicBool::new(false);
        let mut buffer = BulkBuffer::new();
        let (full, full_files) = size_only_walk(&base, false, &idle, &mut buffer);
        assert_eq!(full_files, DIRS * PER_DIR);
        assert!(
            partial_files < full_files,
            "the walk must have stopped early: {partial_files}/{full_files}"
        );
        assert_eq!(
            partial.logical,
            u64::from(partial_files),
            "each file is 1 byte"
        );
        assert!(partial.logical < full.logical);

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Hardlinked files must be counted once, through the real walk: the
    /// platform reports the link count, the engine only offers multiply-linked
    /// files to the dedupe table, and the tree sums the bytes once.
    #[cfg(unix)]
    #[test]
    fn a_hardlinked_file_is_counted_once_end_to_end() {
        let base = temp_tree("hardlink");
        // Two names, one inode, 4096 bytes of payload.
        let original = base.join("a/original.bin");
        std::fs::write(&original, vec![3u8; 4096]).unwrap();
        std::fs::hard_link(&original, base.join("a/linked.bin")).unwrap();
        let extra = base.join("x/other.bin");
        std::fs::write(&extra, vec![4u8; 1024]).unwrap();

        let engine = ScanEngine::with_workers(2);
        let handle = engine
            .scan(ScanRequest::new(ScanId(9), base.clone()).with_policy(ScanPolicy::thorough()))
            .unwrap();
        let events = drain(&handle);
        handle.join();

        let progress = events
            .iter()
            .find_map(|event| match event {
                ScanEvent::Finished { progress, .. } => Some(*progress),
                _ => None,
            })
            .expect("a Finished event");

        // The fixture's files (100 + 200 + 300 + 400) plus 4096 for the hardlink
        // pair and 1024 for the extra file. Were the second name counted too, the
        // total would be 10216.
        let expected = 100 + 200 + 300 + 400 + 4096 + 1024;
        assert_eq!(
            expected, 6120,
            "the fixture arithmetic is the point of the test"
        );
        let tree = handle.tree.lock().unwrap();
        assert_eq!(tree.total().logical, expected);
        assert!(
            progress.hardlinks_skipped >= 1,
            "the second name of a hardlinked file must be skipped, got {progress:?}"
        );
        assert_eq!(tree.stats().hardlink_entries, 1, "one inode remembered");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Hardlinked files must be counted once on the size-only walk too. A
    /// subtree the coordinator does not track is summed by [`size_only_walk`],
    /// and its total must agree with the deduped total the tracked walk
    /// produces for the same tree — even when the two names live in different
    /// directories.
    #[cfg(unix)]
    #[test]
    fn size_only_walk_dedupes_hardlinks_like_the_tracked_walk() {
        let base = temp_tree("sizeonly-hardlink");
        // One inode with names in two different directories, plus a plain file.
        let original = base.join("a/original.bin");
        std::fs::write(&original, vec![5u8; 4096]).unwrap();
        std::fs::hard_link(&original, base.join("x/linked.bin")).unwrap();
        std::fs::write(base.join("a/plain.bin"), vec![6u8; 1024]).unwrap();

        let mut buffer = BulkBuffer::new();
        let (size, files) = size_only_walk(&base, false, &AtomicBool::new(false), &mut buffer);

        // Fixture files (100 + 200 + 300 + 400) plus 4096 once and 1024.
        // Were the second name counted too, size would be 10216 and files 7.
        let expected = 100 + 200 + 300 + 400 + 4096 + 1024;
        assert_eq!(size.logical, expected);
        assert_eq!(files, 6);

        // The tracked walk must reach the same answer on the same fixture.
        let engine = ScanEngine::with_workers(2);
        let handle = engine
            .scan(ScanRequest::new(ScanId(10), base.clone()).with_policy(ScanPolicy::thorough()))
            .unwrap();
        let _events = drain(&handle);
        handle.join();
        let tree = handle.tree.lock().unwrap();
        assert_eq!(
            tree.total().logical,
            expected,
            "size-only and tracked totals must use the same hardlink rule"
        );
        drop(tree);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pause_holds_completion_until_resume() {
        // A broad tree (many leaf dirs) so a scan is still in flight when we
        // pause immediately after `scan()` returns.
        let tag = "pause";
        let base = std::env::temp_dir().join(format!("sift-scan-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for i in 0..60 {
            let dir = base.join(format!("d{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("f.bin"), vec![b'z'; 4000]).unwrap();
        }

        let engine = ScanEngine::with_workers(2);
        let handle = engine
            .scan(ScanRequest::new(ScanId(6), base.clone()))
            .unwrap();
        let control = handle.control();
        control.pause();
        assert!(control.is_paused());

        // Give the in-flight jobs time to settle; the scan must NOT finish.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            !handle.finished.load(AtomicOrdering::SeqCst),
            "a paused scan must never complete"
        );

        control.resume();
        let events = drain(&handle);
        handle.join();
        assert!(events.iter().any(|e| matches!(
            e,
            ScanEvent::Finished {
                outcome: ScanOutcome::Completed,
                ..
            }
        )));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn stalled_byte_budget_reserves_space_and_cancels_without_a_receiver() {
        let (mut sink, rx) = event_pipe(64);
        let cancel = Arc::new(AtomicBool::new(false));
        let signal = cancel.clone();
        let sender = std::thread::spawn(move || {
            for _ in 0..64 {
                sink.send(ScanEvent::Warning {
                    scan: ScanId(1),
                    message: "x".repeat(512 * 1024),
                });
                sink.drain(&signal, &AtomicBool::new(false));
            }
        });
        let start = Instant::now();
        while rx.peak_bytes() < 7 * 1024 * 1024 && start.elapsed() < Duration::from_secs(3) {
            std::thread::yield_now();
        }
        assert!(rx.peak_bytes() >= 7 * 1024 * 1024 && rx.peak_bytes() <= PIPE_BYTES as u64);
        assert!(!sender.is_finished());
        cancel.store(true, AtomicOrdering::Release);
        sender.join().unwrap();
        assert!(rx.try_iter().count() < 16);
    }

    #[test]
    fn very_wide_flat_listing_is_chunked_and_closes_once() {
        let root = temp_tree("chunked");
        for i in 0..8300 {
            std::fs::write(root.join(i.to_string()), b"1").unwrap();
        }
        let h = ScanEngine::with_workers(2)
            .scan(ScanRequest::new(ScanId(90), root.clone()))
            .unwrap();
        let mut pages = vec![];
        for event in &h.events {
            match event {
                ScanEvent::DirectoryListed { dir, .. } if dir.path == root.to_string_lossy() => {
                    pages.push((dir.entries.len(), dir.more))
                }
                ScanEvent::Finished { .. } => break,
                _ => {}
            }
        }
        assert_eq!(pages[0], (8192, true));
        assert_eq!(pages.len(), 2);
        assert!(!pages[1].1);
        assert_eq!(h.tree.lock().unwrap().total().logical, 9300);
        assert!(h.events.peak_bytes() <= PIPE_BYTES as u64);
        h.control().shutdown();

        // Failure after an emitted page must never publish a complete prefix.
        INJECT_TCC.lock().unwrap().push(root.clone());
        let h = ScanEngine::with_workers(2)
            .scan(ScanRequest::new(ScanId(91), root.clone()))
            .unwrap();
        assert!(drain(&h).iter().any(|event| matches!(
            event,
            ScanEvent::Finished {
                outcome: ScanOutcome::Failed,
                ..
            }
        )));
        h.control().shutdown();
        INJECT_TCC.lock().unwrap().push(root.clone());
        let totals = walk_untracked(
            &root,
            root_identity(&root).0,
            true,
            &AtomicBool::new(false),
            &mut BulkBuffer::new(),
            None,
            |_, _| true,
        );
        assert_eq!(totals.denied, 1);
        assert!(totals.files >= 8192 && totals.files < 8304);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn depth_limit_preserves_counts_and_propagates_a_failed_branch() {
        let root = temp_tree("shallow-budget");
        let mut policy = ScanPolicy::thorough();
        policy.max_depth = 1;
        INJECT_TCC.lock().unwrap().push(root.join("a/b/c"));
        let h = ScanEngine::with_workers(2)
            .scan(ScanRequest::new(ScanId(97), &root).with_policy(policy))
            .unwrap();
        let events = drain(&h);
        assert!(events.iter().any(|event| matches!(event,
            ScanEvent::Finished { progress, .. } if (progress.files, progress.dirs, progress.denied) == (3, 5, 1)
                && progress.bytes.logical == 700)));
        let tree = h.tree.lock().unwrap();
        assert_eq!(tree.node_count(), 3);
        assert!(tree.node(tree.root()).unwrap().partial);
        assert_eq!(tree.total().logical, 700);
        drop(tree);
        h.control().shutdown();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn tracked_and_two_over_depth_branches_share_an_inode() {
        let root = temp_tree("mixed-links");
        let f = root.join("owner");
        std::fs::write(&f, [0; 128]).unwrap();
        for p in ["a", "x"] {
            let mut dir = root.join(p);
            for _ in 0..66 {
                dir.push("d");
            }
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::hard_link(&f, dir.join("link")).unwrap();
        }
        for gen in 0..2 {
            let h = ScanEngine::with_workers(3)
                .scan(ScanRequest::new(ScanId(gen), root.clone()))
                .unwrap();
            let events = drain(&h);
            let progress = events
                .iter()
                .find_map(|e| match e {
                    ScanEvent::Finished { progress, .. } => Some(progress),
                    _ => None,
                })
                .unwrap();
            assert_eq!(progress.files, 5);
            assert_eq!(progress.hardlinks_skipped, 2 - gen);
            assert_eq!(progress.bytes.logical, 1128);
            assert_eq!(progress.bytes, h.tree.lock().unwrap().total());
            h.control().shutdown();
            if gen == 0 {
                std::fs::remove_file(&f).unwrap();
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stalled_consumer_can_read_the_tree_and_cancel() {
        let root = temp_tree("slow-pump");
        for i in 0..200 {
            std::fs::create_dir(root.join(format!("d{i}"))).unwrap();
        }
        let h = ScanEngine {
            workers: 2,
            await_skip: false,
            frames: 1,
        }
        .scan(ScanRequest::new(ScanId(99), root.clone()))
        .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!h.finished.load(AtomicOrdering::Acquire));
        assert!(h.tree.try_lock().is_ok());
        h.cancel();
        let start = Instant::now();
        while !h.finished.load(AtomicOrdering::Acquire) && start.elapsed() < Duration::from_secs(2)
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(h.finished.load(AtomicOrdering::Acquire));
        assert!(h.events.iter().any(|e| matches!(
            e,
            ScanEvent::Finished {
                outcome: ScanOutcome::Cancelled,
                ..
            }
        )));
        h.control().shutdown();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interruption_without_event_continuity_forces_a_full_walk() {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let base = temp_tree("resume");
        let journal = TestJournal::default();
        let (root_dev, root_ino) = root_identity(&base);
        #[cfg(unix)]
        let ino_of = |path: &Path| std::fs::metadata(path).unwrap().ino();
        #[cfg(not(unix))]
        let ino_of = |_path: &Path| 0u64;

        // Simulate the state an interrupted scan persisted:
        //  - root discovered
        //  - `a` fully closed (its 100+200+300 = 600 logical bytes, 3 files)
        //  - `x` discovered but not yet closed (the unfinished frontier)
        let root_key_text = NodeKey::from_path(&base).to_string();
        let a_path = base.join("a");
        let x_path = base.join("x");
        let a_key_text = NodeKey::from_path(&a_path).to_string();
        let x_key_text = NodeKey::from_path(&x_path).to_string();
        let root_text = base.to_string_lossy().to_string();

        let root_dir = DiscoveredDir::new(
            root_key_text.clone(),
            String::new(),
            base.file_name().unwrap().as_encoded_bytes().to_vec(),
            root_text.clone(),
            0,
            0,
            root_dev,
            root_ino,
            false,
            false,
        );
        journal.begin(&root_dir);

        let mk = |path: &Path, key: String, name: &str, depth: u16| {
            // `modified()` is portable; `.mtime()` only exists on Unix.
            let mtime_ms = std::fs::metadata(path)
                .ok()
                .and_then(|meta| meta.modified().ok())
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|elapsed| elapsed.as_millis() as i64)
                .unwrap_or(0);
            DiscoveredDir::new(
                key,
                root_key_text.clone(),
                name.as_bytes().to_vec(),
                path.to_string_lossy().to_string(),
                depth,
                mtime_ms,
                root_dev,
                ino_of(path),
                false,
                false,
            )
        };
        let a_dir = mk(&a_path, a_key_text.clone(), "a", 1);
        let x_dir = mk(&x_path, x_key_text.clone(), "x", 1);
        journal.discovered(&root_text, vec![a_dir, x_dir]);
        journal.closed(
            &root_text,
            vec![ClosedDir::new(a_key_text.clone(), 600, 600, 3)],
        );

        // Neither subtree is trusted without an event cursor.
        let engine = ScanEngine::with_workers(2);
        let handle = engine
            .scan_with_journal(ScanRequest::new(ScanId(8), base.clone()), Arc::new(journal))
            .unwrap();
        let events = drain(&handle);
        handle.join();

        let outcome = events.iter().find_map(|e| match e {
            ScanEvent::Finished { outcome, .. } => Some(*outcome),
            _ => None,
        });
        assert_eq!(outcome, Some(ScanOutcome::Completed));
        let tree = handle.tree.lock().unwrap();
        assert!(!events
            .iter()
            .any(|e| matches!(e, ScanEvent::NodesAdopted { .. })));
        assert_eq!(tree.total().logical, 1000);
        assert_eq!(tree.node(0).unwrap().file_count, 4);
        drop(tree);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn normalization_collapses_components_lexically() {
        assert_eq!(normalize(Path::new("/a/b/")), PathBuf::from("/a/b"));
        assert_eq!(normalize(Path::new("/a/./b")), PathBuf::from("/a/b"));
        assert_eq!(normalize(Path::new("/a/b/../c")), PathBuf::from("/a/c"));
        assert_eq!(normalize(Path::new("/a/b/../../c")), PathBuf::from("/c"));
        // An escape past the root cannot be resolved and survives.
        assert_eq!(normalize(Path::new("/../a")), PathBuf::from("/../a"));
    }

    #[test]
    fn focus_relation_matches_despite_spelling_differences() {
        let focus = Path::new("/root/a/b");
        // Trailing slash and `.`/`..` on the listed path still name the focus.
        assert_eq!(
            focus_relation(Path::new("/root/a/b/"), focus, None),
            FocusRelation::AtTarget
        );
        assert_eq!(
            focus_relation(Path::new("/root/a/./b"), focus, None),
            FocusRelation::AtTarget
        );
        assert_eq!(
            focus_relation(Path::new("/root/a/c/../b"), focus, None),
            FocusRelation::AtTarget
        );
        // Ancestor exposes the next chain entry by name, not raw substring.
        assert_eq!(
            focus_relation(Path::new("/root"), focus, None),
            FocusRelation::Ancestor {
                next: "a".to_string()
            }
        );
        assert_eq!(
            focus_relation(Path::new("/root/a"), focus, None),
            FocusRelation::Ancestor {
                next: "b".to_string()
            }
        );
        // Prefix-shaped siblings are caught at the component level.
        assert_eq!(
            focus_relation(Path::new("/root/ab"), focus, None),
            FocusRelation::Unrelated
        );
    }

    #[cfg(unix)]
    #[test]
    fn focus_relation_matches_through_symlink_spelling() {
        let base = std::env::temp_dir().join(format!("sift-scan-symrel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real = base.join("real");
        std::fs::create_dir_all(real.join("a")).unwrap();
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();

        // Focus given through the alias spelling; the walker lists real paths.
        let focus = alias.join("a");
        let real_focus = std::fs::canonicalize(&focus).ok();

        assert_eq!(
            focus_relation(&real.join("a"), &focus, real_focus.as_deref()),
            FocusRelation::AtTarget,
            "realpath must reveal the focus under its alias spelling"
        );
        assert_eq!(
            focus_relation(&real, &focus, real_focus.as_deref()),
            FocusRelation::Ancestor {
                next: "a".to_string()
            }
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn scan_with_symlink_spelled_focus_keeps_priority_and_finishes() {
        let base = temp_tree("focus-sym");
        let alias = base
            .parent()
            .unwrap()
            .join(format!("sift-scan-alias-{}", std::process::id()));
        let _ = std::fs::remove_file(&alias);
        std::os::unix::fs::symlink(&base, &alias).unwrap();

        // Walker spells paths from the real root; the focus arrives in the
        // alias spelling. Before the fix these never compared and the
        // coordinator stayed single-threaded for the whole scan.
        let engine = ScanEngine::with_workers(4);
        let handle = engine
            .scan(ScanRequest::new(ScanId(9), base.clone()).with_focus(alias.join("a")))
            .unwrap();

        let mut listed: Vec<String> = Vec::new();
        let mut focus_index = None;
        let mut sibling_index = None;
        loop {
            match handle.events.recv() {
                Ok(ScanEvent::DirectoryListed { dir, .. }) => {
                    if dir.path == base.join("a").to_string_lossy() {
                        focus_index = Some(listed.len());
                    }
                    if dir.path == base.join("x").to_string_lossy() {
                        sibling_index = Some(listed.len());
                    }
                    listed.push(dir.path.clone());
                }
                Ok(ScanEvent::Finished { outcome, .. }) => {
                    assert_eq!(outcome, ScanOutcome::Completed);
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        handle.join();

        let focus_ix = focus_index.expect("focus found through alias spelling");
        if let Some(sib_ix) = sibling_index {
            assert!(focus_ix < sib_ix, "focus-first ordering; {listed:?}");
        }
        assert_eq!(handle.tree.lock().unwrap().total().logical, 1000);

        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_file(&alias);
    }

    /// Synchronous in-memory journal used by the resume test.
    #[derive(Default)]
    struct TestJournal {
        discovered: Mutex<HashMap<String, Vec<DiscoveredDir>>>,
        closed: Mutex<HashMap<String, Vec<ClosedDir>>>,
    }

    impl ScanJournal for TestJournal {
        fn begin(&self, root: &DiscoveredDir) {
            self.discovered
                .lock()
                .unwrap()
                .entry(root.path.clone())
                .or_default()
                .push(root.clone());
        }

        fn discovered(&self, scan_root: &str, dirs: Vec<DiscoveredDir>) {
            self.discovered
                .lock()
                .unwrap()
                .entry(scan_root.to_string())
                .or_default()
                .extend(dirs);
        }

        fn closed(&self, scan_root: &str, updates: Vec<ClosedDir>) {
            self.closed
                .lock()
                .unwrap()
                .entry(scan_root.to_string())
                .or_default()
                .extend(updates);
        }

        fn load(&self, root: &str) -> RestoredScan {
            let mut dirs: Vec<RestoredDir> = self
                .discovered
                .lock()
                .unwrap()
                .get(root)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|d| RestoredDir::new(d, false, 0, 0, 0))
                .collect();
            let closed = self.closed.lock().unwrap();
            if let Some(updates) = closed.get(root) {
                for update in updates {
                    if let Some(slot) = dirs.iter_mut().find(|d| d.discovered.key == update.key) {
                        *slot = RestoredDir::new(
                            slot.discovered.clone(),
                            true,
                            update.logical,
                            update.physical,
                            update.files,
                        );
                    }
                }
            }
            dirs.sort_by_key(|d| d.discovered.depth);
            RestoredScan::new(dirs)
        }

        fn complete(&self, root: &str) {
            self.discovered.lock().unwrap().remove(root);
            self.closed.lock().unwrap().remove(root);
        }
    }
}
