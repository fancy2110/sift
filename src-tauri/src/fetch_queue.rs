//! Store fill queue.
//!
//! Views never read the filesystem. A missing or stale listing/size is enqueued
//! here; workers perform the OS read, write the result back into the Store and
//! publish a revision. Listing jobs run before size jobs, and a listing that
//! discovers unseen child folders schedules them for measurement.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex};

use tauri::{AppHandle, Manager};

use crate::analyze::AppServices;
use crate::explorer::{read_entries, recursive_size};

pub const PRIORITY_VISIBLE: u8 = 100;
pub const PRIORITY_ACTIVE: u8 = 80;
pub const PRIORITY_CHILD: u8 = 50;
pub const PRIORITY_STALE: u8 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskKind {
    List,
    Size,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Task {
    generation: u64,
    priority: u8,
    sequence: u64,
    path: String,
    kind: TaskKind,
}

impl Ord for Task {
    fn cmp(&self, other: &Self) -> Ordering {
        // BinaryHeap is a max-heap: higher priority first, then FIFO.
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.sequence.cmp(&self.sequence))
    }
}

impl PartialOrd for Task {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Default)]
struct QueueState {
    measured: std::collections::HashMap<String, std::time::Instant>,
    generation: u64,
    lists: BinaryHeap<Task>,
    active_sizes: BinaryHeap<Task>,
    background_sizes: BinaryHeap<Task>,
    queued: HashMap<(String, TaskKind), u64>,
    sequence: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    List,
    ActiveSize,
    BackgroundSize,
}

struct Shared {
    state: Mutex<QueueState>,
    wake: Condvar,
}

/// Deduplicating priority queue of folders that need an OS read.
#[derive(Clone)]
pub struct FetchQueue {
    shared: Arc<Shared>,
}

impl Default for FetchQueue {
    fn default() -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(QueueState::default()),
                wake: Condvar::new(),
            }),
        }
    }
}

impl QueueState {
    fn current(&self, task: &Task) -> bool {
        self.generation == task.generation
            && self.queued.get(&(task.path.clone(), task.kind)) == Some(&task.sequence)
    }
}

impl FetchQueue {
    /// Queue a folder. Returns false when the same kind is already queued.
    pub fn enqueue(&self, path: &str, kind: TaskKind, priority: u8) -> bool {
        self.enqueue_at(path, kind, priority, None)
    }

    pub fn enqueue_at(
        &self,
        path: &str,
        kind: TaskKind,
        priority: u8,
        expected: Option<u64>,
    ) -> bool {
        let mut state = self.shared.state.lock().unwrap();
        if expected.is_some_and(|v| v != state.generation) {
            return false;
        }
        if kind == TaskKind::Size
            && state
                .measured
                .get(path)
                .is_some_and(|at| at.elapsed().as_secs() < 30)
        {
            return false;
        }
        if state.queued.contains_key(&(path.to_string(), kind)) {
            return false;
        }
        let sequence = state.sequence.fetch_add(1, AtomicOrdering::AcqRel);
        state.queued.insert((path.to_owned(), kind), sequence);
        let task = Task {
            generation: state.generation,
            priority,
            sequence,
            path: path.to_string(),
            kind,
        };
        match kind {
            TaskKind::List => state.lists.push(task),
            TaskKind::Size if priority >= PRIORITY_ACTIVE => state.active_sizes.push(task),
            TaskKind::Size => state.background_sizes.push(task),
        }
        self.shared.wake.notify_all();
        true
    }

    pub fn enqueue_list(&self, path: &str, priority: u8) -> bool {
        self.enqueue(path, TaskKind::List, priority)
    }

    #[cfg(test)]
    pub fn enqueue_size(&self, path: &str, priority: u8) -> bool {
        self.enqueue(path, TaskKind::Size, priority)
    }

    fn pop(&self, lane: Lane) -> Task {
        let mut state = self.shared.state.lock().unwrap();
        loop {
            let task = match lane {
                Lane::List => state.lists.pop(),
                Lane::ActiveSize => state.active_sizes.pop(),
                Lane::BackgroundSize => state.background_sizes.pop(),
            };
            if let Some(task) = task {
                return task;
            }
            state = self.shared.wake.wait(state).unwrap();
        }
    }

    /// Release the dedupe slot after the worker finished.
    fn finish(&self, task: &Task) {
        let mut state = self.shared.state.lock().unwrap();
        if state.current(task) {
            state.queued.remove(&(task.path.clone(), task.kind));
        }
        self.shared.wake.notify_all();
    }

    /// The mutex is also the commit fence. A result read before a scan,
    /// explicit clear or filesystem revision cannot land after that revision.
    pub fn advance<T>(&self, commit: impl FnOnce() -> T) -> T {
        self.advance_inner(None, commit).unwrap()
    }
    pub fn advance_if<T>(&self, version: u64, commit: impl FnOnce() -> T) -> Option<T> {
        self.advance_inner(Some(version), commit)
    }
    fn advance_inner<T>(&self, version: Option<u64>, commit: impl FnOnce() -> T) -> Option<T> {
        let mut state = self.shared.state.lock().unwrap();
        if version.is_some_and(|v| v != state.generation) {
            return None;
        }
        state.generation += 1;
        state.lists.clear();
        state.active_sizes.clear();
        state.background_sizes.clear();
        state.queued.clear();
        state.measured.clear();
        self.shared.wake.notify_all();
        Some(commit())
    }

    /// Detach only jobs under the requested directory, including in-flight
    /// reads. A late worker cannot release a replacement's sequence slot.
    pub fn invalidate_scope(&self, root: &str, invalidate: impl FnOnce()) {
        let mut state = self.shared.state.lock().unwrap();
        // Ancestor measurements include the refreshed subtree as well.
        let keep = |p: &str| {
            !std::path::Path::new(p).starts_with(root) && !std::path::Path::new(root).starts_with(p)
        };
        state.queued.retain(|(p, _), _| keep(p));
        state.measured.retain(|p, _| keep(p));
        state.lists.retain(|t| keep(&t.path));
        state.active_sizes.retain(|t| keep(&t.path));
        state.background_sizes.retain(|t| keep(&t.path));
        invalidate();
        self.shared.wake.notify_all();
    }

    pub fn read_fenced<T>(&self, read: impl FnOnce() -> T) -> T {
        let _fence = self.shared.state.lock().unwrap();
        read()
    }
    pub fn version(&self) -> u64 {
        self.shared.state.lock().unwrap().generation
    }

    pub fn wait_sizes(&self, paths: &[String], generation: u64) -> bool {
        let mut state = self.shared.state.lock().unwrap();
        while state.generation == generation
            && paths
                .iter()
                .any(|p| state.queued.contains_key(&(p.clone(), TaskKind::Size)))
        {
            state = self.shared.wake.wait(state).unwrap();
        }
        state.generation == generation
    }

    #[cfg(test)]
    pub(crate) fn is_queued(&self, path: &str, kind: TaskKind) -> bool {
        self.shared
            .state
            .lock()
            .unwrap()
            .queued
            .contains_key(&(path.to_string(), kind))
    }
}

/// Start the worker pool. Workers use the AppHandle to obtain the current
/// `AppServices` on every job, so they always write to the active Store.
pub fn start_workers(app: AppHandle, workers: usize) {
    let queue = app.state::<FetchQueue>().inner().clone();
    let count = workers.max(1);
    for (lane, label, workers) in [
        (Lane::List, "list", 1),
        (Lane::ActiveSize, "size-active", 1),
        (Lane::BackgroundSize, "size-bg", count),
    ] {
        for index in 0..workers {
            let app = app.clone();
            let queue = queue.clone();
            std::thread::Builder::new()
                .name(format!("sift-store-{label}-{index}"))
                .spawn(move || loop {
                    let task = queue.pop(lane);
                    let manager = app.state::<crate::scanner::ScanManager>();
                    // An active scan owns its subtree. Its completion invalidates
                    // these jobs and the visible view re-reads from the Store.
                    if manager.is_running()
                        && manager
                            .last_root()
                            .is_some_and(|p| std::path::Path::new(&task.path).starts_with(p))
                    {
                        queue.finish(&task);
                        continue;
                    }
                    match task.kind {
                        TaskKind::List => fetch_list(&app, &queue, &task),
                        TaskKind::Size => fetch_size(&app, &queue, &task),
                    }
                    queue.finish(&task);
                })
                .ok();
        }
    }
}

/// Explicit refresh keeps the last committed generation available throughout
/// enumeration. Competing watcher commits cause a re-read, never a late write.
pub(crate) fn refresh_listing(app: &AppHandle, path: &str, epoch: u64) -> Result<(), String> {
    use crate::{scanner::ScanManager, watcher::FsWatcherState};
    use std::sync::atomic::Ordering as Order;
    let manager = app.state::<ScanManager>();
    let state = app.state::<FsWatcherState>();
    let queue = app.state::<FetchQueue>();
    let services = app.state::<AppServices>();
    let folders = services.store.folders();
    for _ in 0..3 {
        let expected = folders.live_revision();
        let version = queue.version();
        let listing = read_entries(path, &manager.links());
        let _gate = manager.start_gate.lock().unwrap();
        if manager.epoch() != epoch || manager.is_running() {
            return Err("scan generation changed".into());
        }
        if queue.version() != version || expected != folders.live_revision() {
            continue;
        }
        let mut updates = vec![];
        let mut rejected = vec![];
        let mut signatures = HashMap::new();
        let prior = folders.signature(path);
        let was_rejected = folders.size(path).quality == sift_core::SizeQuality::Rejected;
        let changed = match listing {
            Ok(listing) => {
                let signature = listing.signature;
                let rows: Vec<_> = listing
                    .entries
                    .into_iter()
                    .filter(|e| !e.special)
                    .map(sift_store::FolderEntry::from)
                    .collect();
                let direct = rows.iter().filter(|r| !r.is_dir).map(|r| r.size).sum();
                signatures.insert(path.to_owned(), signature);
                updates.push((path.to_owned(), rows));
                prior != Some((signature as i64, direct))
            }
            Err(_) => {
                rejected.push(path.to_owned());
                folders.size(path).quality != sift_core::SizeQuality::Rejected
            }
        };
        let mut committed = None;
        queue.invalidate_scope(path, || {
            committed = folders.reconcile_observed(expected, updates, &rejected, signatures);
        });
        let revision = committed.ok_or("listing transaction failed")?;
        let target = std::path::Path::new(path);
        let root = manager.last_root();
        let mut changed_dirs = Vec::new();
        if changed && root.as_ref().is_some_and(|p| target.starts_with(p)) {
            changed_dirs.push(path.to_owned());
            if was_rejected || !rejected.is_empty() || !folders.note_changed_dirs(&changed_dirs) {
                folders.mark_analysis_invalid(true);
                manager.invalidate_analysis();
            }
        }
        let scope = root
            .as_deref()
            .filter(|r| target.starts_with(r))
            .and_then(|root| state.observe_scope(&folders, root, epoch));
        let paths = target
            .ancestors()
            .take_while(|p| root.as_ref().is_none_or(|r| p.starts_with(r)))
            .map(|p| p.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let _ = crate::events::emit(app,
            "fs://revision",
            serde_json::json!({
                "epoch":epoch,"revision":state.revision.fetch_add(1,Order::AcqRel)+1,
                "storeRevision":revision,"analysisStale":manager.analysis_stale(),
                "changedDirs":changed_dirs,
                "scope":scope,
                "listingChanged":if changed{vec![path]}else{vec![]},
                "sizes":folders.sizes_batch(&paths),"rejected":rejected,
                "stale":state.stale.load(Order::Acquire)
            }),
        );
        return Ok(());
    }
    Err("listing changed during refresh".into())
}

impl From<crate::explorer::DirEntryDto> for sift_store::FolderEntry {
    fn from(entry: crate::explorer::DirEntryDto) -> Self {
        Self {
            inode: entry.inode,
            name: entry.name,
            path: entry.path,
            is_dir: entry.is_dir,
            size: entry.size,
            modified_ms: entry.modified_ms,
        }
    }
}

fn fetch_list(app: &AppHandle, queue: &FetchQueue, task: &Task) {
    let path = task.path.as_str();
    let services = app.state::<AppServices>();
    let store = services.store.clone();
    let links = app.state::<crate::scanner::ScanManager>().links();
    if queue.version() != task.generation {
        return;
    }
    match read_entries(path, &links) {
        Ok(listing) => {
            let children: Vec<String> = listing
                .entries
                .iter()
                .filter(|entry| entry.is_dir)
                .map(|entry| entry.path.clone())
                .collect();
            let entries: Vec<_> = listing
                .entries
                .into_iter()
                .map(sift_store::FolderEntry::from)
                .collect();
            let guard = queue.shared.state.lock().unwrap();
            if !guard.current(task) {
                return;
            }
            let folders = store.folders();
            let direct = entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
            let revision = if folders.signature(path) == Some((listing.signature as i64, direct)) {
                folders.renew_listing(path, &listing.path, entries);
                folders.revision()
            } else {
                folders.apply(path, &listing.path, entries).revision
            };
            let epoch = app.state::<crate::scanner::ScanManager>().epoch();
            let _ = crate::events::emit(app, "store://folders-changed", serde_json::json!({"revision":revision,"path":path,"resolved":listing.path,"epoch":epoch}));
            drop(guard);
            if epoch == 0 {
                // The focused, bounded cold audit owns these totals.
                return;
            }
            // The listing is cheap and already visible; child totals are the
            // expensive part. Schedule only folders the Store does not have a
            // fresh total for, at a lower priority than the visible listing.
            // Sizes are read in one batch so a spilled index runs one query.
            let views = store.folders().sizes_batch(&children);
            let sizes: std::collections::HashMap<&str, &sift_store::SizeView> = views
                .iter()
                .map(|view| (view.path.as_str(), view))
                .collect();
            for child in children {
                let Some(view) = sizes.get(child.as_str()) else {
                    continue;
                };
                if view.quality == sift_core::SizeQuality::Rejected {
                    continue;
                }
                // Derived means "sum of what we know so far", not a recursive
                // measurement; keep it on the queue until exact.
                if view.state != sift_store::ListingState::Fresh || !view.verified {
                    let priority =
                        if view.state == sift_store::ListingState::Missing || !view.verified {
                            PRIORITY_CHILD
                        } else {
                            PRIORITY_STALE
                        };
                    queue.enqueue_at(&child, TaskKind::Size, priority, Some(task.generation));
                }
            }
        }
        Err(error) => {
            let guard = queue.shared.state.lock().unwrap();
            if !guard.current(task) {
                return;
            }
            let _ = crate::events::emit(app,
                "store://folders-failed",
                serde_json::json!({ "path": path, "error": error,"epoch":app.state::<crate::scanner::ScanManager>().epoch(),"revision":store.folders().revision() }),
            );
        }
    }
}

fn fetch_size(app: &AppHandle, queue: &FetchQueue, task: &Task) {
    let path = task.path.as_str();
    let services = app.state::<AppServices>();
    let store = services.store.clone();
    let links = app.state::<crate::scanner::ScanManager>().links();
    let measured = recursive_size(path, &links, || {
        !queue.shared.state.lock().unwrap().current(task)
    });
    let mut guard = queue.shared.state.lock().unwrap();
    if !guard.current(task) {
        return;
    }
    if guard.measured.len() >= 4096 {
        guard.measured.clear();
    }
    guard
        .measured
        .insert(path.to_owned(), std::time::Instant::now());
    if measured.quality == sift_core::SizeQuality::Rejected {
        store.folders().reject(path);
        let _ = crate::events::emit(app,
            "store://folders-failed",
            serde_json::json!({"path":path,"epoch":app.state::<crate::scanner::ScanManager>().epoch(),"revision":store.folders().revision(),"error":"permission denied","quality":measured.quality}),
        );
        return;
    }
    let change = store
        .folders()
        .apply_size(path, measured.size, !measured.partial);
    let epoch = app.state::<crate::scanner::ScanManager>().epoch();
    for ancestor in std::path::Path::new(path).ancestors() {
        let v = store.folders().size(&ancestor.to_string_lossy());
        if let Some(size) = v.size {
            let _ = crate::events::emit(app, "store://sizes-changed",serde_json::json!({"path":v.path,"size":size,"quality":v.quality,"exact":v.exact,"epoch":epoch,"revision":change.revision}));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_completion_cannot_release_a_new_slot() {
        let queue = FetchQueue::default();
        queue.enqueue_size("/same", PRIORITY_ACTIVE);
        let old = queue.pop(Lane::ActiveSize);
        queue.advance(|| ());
        queue.enqueue_size("/same", PRIORITY_ACTIVE);
        queue.finish(&old);
        assert!(queue.is_queued("/same", TaskKind::Size));
        assert!(!queue.wait_sizes(&["/same".into()], old.generation));
        assert!(queue
            .advance_if(old.generation, || panic!("late write"))
            .is_none());
    }

    #[test]
    fn refresh_keeps_siblings_and_detaches_inflight_reads() {
        let queue = FetchQueue::default();
        queue.enqueue_list("/a", PRIORITY_VISIBLE);
        let old = queue.pop(Lane::List);
        queue.enqueue_size("/a/nested", PRIORITY_ACTIVE);
        queue.enqueue_size("/ab", PRIORITY_ACTIVE);
        queue.invalidate_scope("/a", || {});
        assert!(queue.enqueue_list("/a", PRIORITY_VISIBLE));
        assert!(!queue.shared.state.lock().unwrap().current(&old));
        queue.finish(&old);
        assert!(queue.is_queued("/a", TaskKind::List));
        assert!(!queue.is_queued("/a/nested", TaskKind::Size));
        assert!(queue.is_queued("/ab", TaskKind::Size));
    }

    #[test]
    fn duplicate_requests_share_one_slot() {
        let queue = FetchQueue::default();
        assert!(queue.enqueue_list("/a", PRIORITY_VISIBLE));
        assert!(!queue.enqueue_list("/a", PRIORITY_VISIBLE));
        assert!(queue.is_queued("/a", TaskKind::List));
        let task = queue.pop(Lane::List);
        assert_eq!(task.path, "/a");
        assert_eq!(task.kind, TaskKind::List);
        queue.finish(&task);
        assert!(!queue.is_queued("/a", TaskKind::List));
        assert!(queue.enqueue_list("/a", PRIORITY_VISIBLE));
    }

    #[test]
    fn a_listing_and_a_size_for_one_path_are_distinct() {
        let queue = FetchQueue::default();
        assert!(queue.enqueue_list("/a", PRIORITY_VISIBLE));
        assert!(queue.enqueue_size("/a", PRIORITY_ACTIVE));
        let first = queue.pop(Lane::List);
        assert_eq!(first.kind, TaskKind::List);
        let second = queue.pop(Lane::ActiveSize);
        assert_eq!(second.kind, TaskKind::Size);
    }

    #[test]
    fn higher_priority_runs_first() {
        let queue = FetchQueue::default();
        queue.enqueue_size("/low", PRIORITY_STALE);
        queue.enqueue_list("/visible", PRIORITY_VISIBLE);
        assert_eq!(queue.pop(Lane::List).path, "/visible");
    }
}
