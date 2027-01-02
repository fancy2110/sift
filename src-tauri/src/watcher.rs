//! One subscription per scan. Start before walking, coalesce notifications
//! while the pump owns the tree and reconcile complete parent listings only.
#[cfg(test)]
use crate::explorer::read_entries;
use crate::{analyze::AppServices, fetch_queue::FetchQueue, scanner::ScanManager};
use sift_platform::watch::{FsEvent, FsWatcherHandle};
use sift_store::FolderIndex;
use sift_store::{FolderEntry, ListingState};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager, State};

/// Periodic background verification is incremental: a fixed number of
/// directories per slice, paced so a multi-million-directory tree cannot pin a
/// CPU core, and a bounded queue so its frontier stays small.
const WATCHDOG_SLICE: usize = 16;
const WATCHDOG_PACE: Duration = Duration::from_millis(500);
const WATCHDOG_QUEUE_CAP: usize = 65_536;
/// Bound on parent directories queued from live events. When a burst reaches
/// this cap we keep draining the transport (so it does not overflow) and defer
/// one full audit until the explicit pass finishes; previously the cap set
/// `stale` on every loop, restarting audits and emitting `fs://stale` forever.
const PENDING_CAP: usize = 4096;
/// At most this many pending parent directories enter one live work batch;
/// the rest stay queued for the next loop iteration.
const PENDING_WORK_LIMIT: usize = 64;

// Allow short interactive bursts. Once a backlog persists, charge elapsed
// work (including DB waits) against a conservative background duty cycle.
struct BackgroundPace {
    since: Instant,
    slice: Instant,
}

impl BackgroundPace {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            since: now,
            slice: now,
        }
    }

    fn yield_if_busy(&mut self, live: &AtomicBool, wide: bool) {
        let work = self.slice.elapsed();
        if work < Duration::from_millis(12) {
            return;
        }
        let pause = if !wide && self.since.elapsed() < Duration::from_secs(1) {
            Duration::from_millis(16)
        } else {
            (work * 16).min(Duration::from_millis(480))
        };
        let until = Instant::now() + pause;
        while live.load(Ordering::Acquire) {
            let Some(left) = until.checked_duration_since(Instant::now()) else {
                break;
            };
            std::thread::sleep(left.min(Duration::from_millis(80)));
        }
        self.slice = Instant::now();
    }
}

const WATCH_PAGE: usize = 2048;

#[derive(Default)]
struct Observation {
    rows: Vec<FolderEntry>,
    signature: u64,
    direct: u64,
    summarized: bool,
}

/// Keep directory edges, not millions of file DTOs. Use the same paged
/// metadata reader and signature as the scanner. Only EOF can publish a
/// summary. On a bulk failure restart from scratch with portable metadata.
#[cfg(unix)]
fn observe_wide(
    dir: &Path,
    links: &crate::scanner::LinkOwners,
    live: &AtomicBool,
    pace: &mut BackgroundPace,
    mut drain: impl FnMut(),
) -> Result<Option<Observation>, String> {
    use sift_platform::dir::{read_chunked_untracked, BulkBuffer, DirReader, RawEntry};
    let before = identity(dir).ok_or("directory identity changed")?;
    let mut last_drain = Instant::now();
    for portable in [false, true] {
        let mut result = Observation {
            summarized: true,
            ..Default::default()
        };
        let mut fold = |page: Vec<RawEntry>| {
            pace.yield_if_busy(live, true);
            if !live.load(Ordering::Acquire) {
                return false;
            }
            if last_drain.elapsed() >= Duration::from_millis(160) {
                drain();
                last_drain = Instant::now();
            }
            for item in page {
                if item.dev == 0 || item.ino == 0 || (!item.is_dir && item.nlink == 0 && !portable)
                {
                    return false;
                }
                if item.dev != before.0 {
                    continue;
                }
                let Ok(name) = std::str::from_utf8(&item.name) else {
                    return false;
                };
                if name == "." || name == ".." || name.contains('/') {
                    return false;
                }
                let linked = !item.is_dir && item.nlink > 1;
                let charge = if item.is_dir {
                    Some(0)
                } else if linked
                    && !links.counts(sift_core::FileId::new(item.dev, item.ino), &dir.join(name))
                {
                    None
                } else {
                    Some(item.physical_size)
                };
                result.signature ^= sift_core::scan::entry_signature(
                    &item.name,
                    item.is_dir,
                    item.ino,
                    item.mtime_ms,
                    item.logical_size,
                    charge,
                    linked,
                );
                result.direct = result.direct.saturating_add(charge.unwrap_or(0));
                if item.is_dir {
                    let path = dir.join(name).to_string_lossy().into_owned();
                    if !sift_store::is_special_volume(&path) {
                        result.rows.push(FolderEntry {
                            inode: item.ino,
                            name: name.into(),
                            path,
                            is_dir: true,
                            size: 0,
                            modified_ms: Some(item.mtime_ms),
                        });
                    }
                }
            }
            true
        };
        let tail = if portable {
            DirReader::portable_chunks(dir, true, WATCH_PAGE, &mut fold)
                .ok()
                .map(|reader| reader.into_parts().1)
        } else {
            read_chunked_untracked(dir, true, &mut BulkBuffer::new(), WATCH_PAGE, &mut fold).ok()
        };
        let complete = tail.is_some_and(fold);
        if !live.load(Ordering::Acquire) {
            return Ok(None);
        }
        if identity(dir) != Some(before) {
            return Err("directory identity changed".into());
        }
        if complete {
            return Ok(Some(result));
        }
    }
    Err("incomplete directory read".into())
}

/// Strictly bounded, resumable depth-first traversal for the periodic
/// watchdog. Unlike a plain BFS frontier, it never drops children when the
/// queue is full: a directory's remaining children stay attached to its frame
/// as a cursor (`next`) and are fetched in later slices. The total number of
/// buffered child entries across all frames is capped at `cap`; a single
/// fetch/extend never exceeds `cap` either. Because every frame remembers its
/// cursor, no subtree is skipped or starved when the frontier is wider than
/// the cap, and a full pass eventually visits every directory.
struct WatchdogTraversal {
    cap: usize,
    stack: Vec<WatchdogFrame>,
    buffered: usize,
    /// Root armed for the next pass; set when the traversal was empty at a
    /// periodic tick, consumed by the first `next` call of that pass.
    armed: Option<PathBuf>,
}

struct WatchdogFrame {
    dir: PathBuf,
    /// Next child index in the deterministic `children()` ordering.
    next: usize,
    /// Already fetched children waiting to be visited.
    chunk: VecDeque<PathBuf>,
    /// All children of `dir` have been fetched (or it has none).
    exhausted: bool,
}

impl WatchdogFrame {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            next: 0,
            chunk: VecDeque::new(),
            exhausted: false,
        }
    }
}

impl WatchdogTraversal {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            stack: Vec::new(),
            buffered: 0,
            armed: None,
        }
    }

    fn is_empty(&self) -> bool {
        self.stack.is_empty() && self.armed.is_none()
    }

    fn arm(&mut self, root: PathBuf) {
        if self.is_empty() {
            self.armed = Some(root);
        }
    }

    fn clear(&mut self) {
        self.stack.clear();
        self.buffered = 0;
        self.armed = None;
    }

    #[cfg(test)]
    fn buffered_len(&self) -> usize {
        self.buffered
    }

    /// Advance the traversal one directory. Returns `None` when the current
    /// pass has visited the whole tree (a new pass must be armed).
    fn next<F>(&mut self, children_of: &mut F) -> Option<PathBuf>
    where
        F: FnMut(&Path) -> Vec<PathBuf>,
    {
        loop {
            if self.stack.is_empty() {
                let root = self.armed.take()?;
                self.stack.push(WatchdogFrame::new(root.clone()));
                return Some(root);
            }
            let idx = self.stack.len() - 1;
            if !self.stack[idx].chunk.is_empty() {
                let child = self.stack[idx].chunk.pop_front().unwrap();
                self.buffered -= 1;
                self.stack.push(WatchdogFrame::new(child.clone()));
                return Some(child);
            }
            if self.stack[idx].exhausted {
                self.stack.pop();
                continue;
            }
            let dir = self.stack[idx].dir.clone();
            let kids = children_of(&dir);
            if self.stack[idx].next >= kids.len() {
                self.stack[idx].exhausted = true;
                self.stack.pop();
                continue;
            }
            let remaining_budget = self.cap.saturating_sub(self.buffered);
            let child = if remaining_budget > 0 && self.cap > 0 {
                // Reserve at most the global cap budget; one expansion is
                // therefore always <= cap and the queue never exceeds it.
                let take = (kids.len() - self.stack[idx].next)
                    .min(remaining_budget)
                    .min(self.cap);
                let start = self.stack[idx].next;
                self.stack[idx]
                    .chunk
                    .extend(kids.into_iter().skip(start).take(take));
                self.stack[idx].next += take;
                self.buffered += take;
                let child = self.stack[idx].chunk.pop_front().unwrap();
                self.buffered -= 1;
                child
            } else {
                // Budget is fully used by ancestor sibling chunks. Fetch one
                // child directly without buffering so this deep branch still
                // makes progress; it may re-list its parent next time.
                let child = kids.into_iter().nth(self.stack[idx].next).unwrap();
                self.stack[idx].next += 1;
                child
            };
            self.stack.push(WatchdogFrame::new(child.clone()));
            return Some(child);
        }
    }
}

#[derive(Default)]
pub struct FsWatcherState {
    active: Mutex<Option<Arc<AtomicBool>>>,
    focus: Mutex<Option<PathBuf>>,
    // A navigation (not a live listing refresh) can request one bounded
    // verification. The ticket also disambiguates A -> B -> A.
    cold: Mutex<Option<(PathBuf, u64)>>,
    pub(crate) scope: Mutex<Option<ScopeStatus>>,
    audit: AtomicBool,
    dirty: Mutex<HashSet<PathBuf>>,
    root: Mutex<Option<PathBuf>>,
    pub(crate) revision: std::sync::atomic::AtomicU64,
    pub(crate) stale: AtomicBool,
    #[cfg(test)]
    mute: AtomicBool,
    #[cfg(test)]
    audit_after_ms: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    passes: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    no_pace: AtomicBool,
}

/// Keep live observations separate from immutable scan counters. The
/// subscription also carries the last update in case it overtakes an event.
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ScopeStatus {
    epoch: u64,
    root: PathBuf,
    bytes: Option<u64>,
    exact: bool,
    /// Bounded sample of rejected paths; see `rejectedCount`/`rejectedTruncated`.
    rejected: Vec<String>,
    rejected_count: usize,
    rejected_truncated: bool,
    /// Digest of the complete rejected set, so the UI can detect any change
    /// even when the path sample is truncated.
    rejected_digest: String,
}

impl FsWatcherState {
    pub(crate) fn observe_scope(
        &self,
        folders: &FolderIndex,
        root: &Path,
        epoch: u64,
    ) -> Option<ScopeStatus> {
        if epoch == 0 {
            return None;
        }
        let size = folders.size(root.to_str()?);
        let summary = folders.rejected_summary_under(root);
        let status = ScopeStatus {
            epoch,
            root: root.to_owned(),
            bytes: size.size,
            exact: size.exact,
            rejected: summary.sample,
            rejected_count: summary.count,
            rejected_truncated: summary.truncated,
            rejected_digest: format!("{:016x}", summary.digest),
        };
        *self.scope.lock().unwrap() = Some(status.clone());
        Some(status)
    }

    pub(crate) fn request_audit(&self) {
        self.audit.store(true, Ordering::Release);
    }
    fn pace_enabled(&self) -> bool {
        #[cfg(test)]
        {
            !self.no_pace.load(Ordering::Acquire)
        }
        #[cfg(not(test))]
        {
            true
        }
    }
    /// App deletions and watcher echoes both trigger a fresh parent read.
    pub(crate) fn deleted(&self, path: &Path) -> bool {
        if let Some(p) = path.parent() {
            if self
                .root
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|root| p.starts_with(root))
            {
                self.dirty.lock().unwrap().insert(p.to_owned());
                return true;
            }
        }
        false
    }
}

#[tauri::command(async)]
pub fn watch_fs(
    app: AppHandle,
    state: State<'_, FsWatcherState>,
    root: String,
    recursive: bool,
    verify: Option<u64>,
) {
    let path = PathBuf::from(root);
    let manager = app.state::<ScanManager>();
    if manager.epoch() == 0 && path.is_absolute() {
        let _gate = manager.start_gate.lock().unwrap();
        if manager.epoch() == 0 {
            *state.cold.lock().unwrap() = verify.map(|id| (path.clone(), id));
            *state.focus.lock().unwrap() = Some(path.clone());
        }
        if manager.epoch() == 0
            && state
                .root
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|r| !path.starts_with(r))
        {
            subscribe(app.clone(), path.clone(), 0);
            state.audit.store(true, Ordering::Release);
        }
        if manager.epoch() == 0 {
            return;
        }
    }
    *state.focus.lock().unwrap() = Some(path);
    if recursive {
        state.audit.store(true, Ordering::Release);
    }
}

#[tauri::command]
pub fn unwatch_fs(state: State<'_, FsWatcherState>) {
    *state.root.lock().unwrap() = None;
    if let Some(old) = state.active.lock().unwrap().take() {
        old.store(false, Ordering::Release);
    }
}

#[cfg(unix)]
fn identity(root: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(root).ok()?;
    m.is_dir().then_some((m.dev(), m.ino()))
}
#[cfg(not(unix))]
fn identity(root: &Path) -> Option<std::time::SystemTime> {
    std::fs::symlink_metadata(root).ok()?.created().ok()
}

fn audit_period(layered: bool) -> Duration {
    Duration::from_secs(if layered { 15 } else { 120 })
}

#[cfg(test)]
fn needs_audit(elapsed: Duration, layered: bool, focus: &AtomicBool, lost: bool) -> bool {
    focus.swap(false, Ordering::AcqRel) || lost || elapsed >= audit_period(layered)
}

pub(crate) fn subscribe(app: AppHandle, root: PathBuf, epoch: u64) {
    *app.state::<FsWatcherState>().root.lock().unwrap() = Some(root.clone());
    *app.state::<FsWatcherState>().scope.lock().unwrap() = None;
    let live = Arc::new(AtomicBool::new(true));
    if let Some(old) = app
        .state::<FsWatcherState>()
        .active
        .lock()
        .unwrap()
        .replace(live.clone())
    {
        old.store(false, Ordering::Release);
    }
    app.state::<FsWatcherState>()
        .stale
        .store(false, Ordering::Release);
    let run = watch_job(root, epoch, live);
    std::thread::spawn(move || {
        let services = app.state::<AppServices>();
        run(
            &app.state::<ScanManager>(),
            &app.state::<FsWatcherState>(),
            &app.state::<FetchQueue>(),
            &services.store.folders(),
            services.store.root(),
            &|name, payload| {
                let _ = crate::events::emit(&app, name, payload);
            },
        );
    });
}

// Open the platform subscription synchronously before starting the walk.
// Keep the actual event loop independently testable without a desktop runtime.
fn watch_job(
    root: PathBuf,
    epoch: u64,
    live: Arc<AtomicBool>,
) -> impl FnOnce(
    &ScanManager,
    &FsWatcherState,
    &FetchQueue,
    &FolderIndex,
    Option<&Path>,
    &dyn Fn(&str, serde_json::Value),
) {
    let recursive = epoch != 0 && !cfg!(target_os = "linux");
    let watch = FsWatcherHandle::watch_with_mode(root.clone(), recursive);
    let mut layered = !recursive || watch.is_err();
    let mut watched = identity(&root);
    let mut primary = watch
        .or_else(|_| FsWatcherHandle::watch_with_mode(root.clone(), false))
        .ok();
    move |manager, state, queue, folders, internal, emit| {
        let links = manager.links();
        let mut pending = Pending::default();
        let mut audit = VecDeque::new();
        let mut last = Instant::now();
        let mut secondary = None;
        let mut last_focus = None;
        let mut checked = None;
        let mut watchdog = WatchdogTraversal::new(WATCHDOG_QUEUE_CAP);
        let mut explicit_pass = false;
        let mut last_watchdog_work = Instant::now();

        let mut stale = primary.is_none();
        let mut again = false;
        let mut deferred_audit = false;
        let mut pace = BackgroundPace::new();
        while live.load(Ordering::Acquire) {
            // Debounce *new* notifications. Continue discovered descendants
            // without paying one debounce interval per level.
            if manager.is_running()
                || (pending.is_empty()
                    && audit.is_empty()
                    && !again
                    && (watchdog.is_empty() || last_watchdog_work.elapsed() < WATCHDOG_PACE))
            {
                std::thread::sleep(Duration::from_millis(160));
                pace = BackgroundPace::new();
            } else if state.pace_enabled() {
                pace.yield_if_busy(&live, false);
            }
            if !live.load(Ordering::Acquire) || !manager.is_current_epoch(epoch) {
                break;
            }
            let current = identity(&root);
            if current != watched {
                let _gate = manager.start_gate.lock().unwrap();
                if !manager.is_current_epoch(epoch) || !live.load(Ordering::Acquire) {
                    break;
                }
                if epoch != 0 {
                    folders.mark_analysis_invalid(true);
                    manager.invalidate_analysis();
                }
                drop(_gate);
                watched = current;
                checked = None;
                stale = true;
                audit.clear();
                watchdog.clear();
                explicit_pass = false;
                pending.clear();
                secondary = None;
                last_focus = None;
                primary = None;
                if watched.is_some() {
                    let watch = FsWatcherHandle::watch_with_mode(root.clone(), recursive);
                    layered = !recursive || watch.is_err();
                    primary = watch
                        .or_else(|_| FsWatcherHandle::watch_with_mode(root.clone(), false))
                        .ok();
                }
            }
            // Keep the scan subscription alive when Explorer leaves its root.
            // Only the explicitly opened directory gets a shallow watch there.
            let selected =
                state.focus.lock().unwrap().clone().filter(|p| {
                    p.is_absolute() && !internal.is_some_and(|base| p.starts_with(base))
                });
            let focus = selected.clone().filter(|p| p.starts_with(&root));
            let outside = selected.as_ref().filter(|p| !p.starts_with(&root));
            let target = selected
                .clone()
                .filter(|p| layered || !p.starts_with(&root));
            let mut refresh_outside = outside.is_some() && target != last_focus;
            if target != last_focus {
                secondary = target
                    .clone()
                    .filter(|p| safe_dir(p, p))
                    .and_then(|p| FsWatcherHandle::watch_with_mode(p, false).ok());
                last_focus = target;
            }
            // Keep draining the recursive transport during long reads. A
            // mutation after a page has passed must queue another observation.
            // Leave the separate outside-focus subscription for the next tick.
            let drain = |pending: &mut Pending,
                         deferred_audit: &mut bool,
                         stale: &mut bool,
                         refresh_outside: &mut bool,
                         primary_only: bool| {
                for (handle, rx) in primary
                    .iter()
                    .chain(secondary.iter().filter(|_| !primary_only))
                {
                    if handle.take_overflow() {
                        *deferred_audit = true;
                    }
                    for event in rx.try_iter().take(4096) {
                        #[cfg(test)]
                        if state.mute.load(Ordering::Acquire) {
                            continue;
                        }
                        ingest_fs_event(
                            pending,
                            deferred_audit,
                            stale,
                            event,
                            &root,
                            internal,
                            outside.map(PathBuf::as_path),
                            refresh_outside,
                        );
                    }
                }
            };
            drain(
                &mut pending,
                &mut deferred_audit,
                &mut stale,
                &mut refresh_outside,
                false,
            );
            let dirty = std::mem::take(&mut *state.dirty.lock().unwrap());
            pending.extend(dirty.into_iter().filter(|p| p.starts_with(&root)));
            if manager.is_running() {
                continue;
            }
            if !manager.is_current_epoch(epoch) {
                break;
            }
            // A capped event burst must not re-arm a full audit on every loop:
            // one explicit pass already marks the tree unknown, and any drops
            // that happened meanwhile are covered by a fresh pass once it ends.
            apply_deferred_audit(&mut deferred_audit, &mut stale, explicit_pass);
            let elapsed = last.elapsed();
            #[cfg(test)]
            let elapsed = match state.audit_after_ms.load(Ordering::Acquire) {
                ms if ms != 0 && elapsed >= Duration::from_millis(ms) => Duration::from_secs(120),
                _ => elapsed,
            };
            // No persisted continuous event cursor at launch. Only explicit
            // Explorer navigation can expand an epoch-zero audit below focus.
            let cold = if epoch == 0 {
                state
                    .cold
                    .lock()
                    .unwrap()
                    .clone()
                    .filter(|(path, id)| Some(path) == focus.as_ref() && Some(*id) != checked)
            } else {
                None
            };
            // Check only the live batch, before deciding whether to start an
            // audit. Cold verification must leave unrelated jobs queued.
            let mut work = pending.live_batch(focus.as_deref(), cold.is_some());
            stale |= links.lost_owner(&work);
            // Explicit requests (file changes, overflow, scan refresh,
            // focus verification) keep a full audit pass. The periodic timer
            // runs an incremental watchdog instead: it never restarts a pass
            // that is already in progress and never marks the whole tree
            // stale/unknown while it slowly circulates.
            let explicit_request =
                state.audit.swap(false, Ordering::AcqRel) || stale || cold.is_some();
            let periodic_due = elapsed >= audit_period(layered);
            let requested = explicit_request || periodic_due;
            if let Some(dir) = outside.filter(|_| refresh_outside || requested) {
                let _gate = manager.start_gate.lock().unwrap();
                if !manager.is_current_epoch(epoch) || !live.load(Ordering::Acquire) {
                    break;
                }
                if let Some(path) = dir.to_str() {
                    queue.invalidate_scope(path, || {});
                    queue.enqueue_list(path, crate::fetch_queue::PRIORITY_VISIBLE);
                }
            }
            if explicit_request && !audit.is_empty() {
                again = true;
            }
            let legacy_periodic = !explicit_request && periodic_due && epoch == 0;
            // Only a timer-only pass starting from an idle watcher can
            // finish silently. Never swallow the completion of a stale event.
            let silent_poll = legacy_periodic
                && work.is_empty()
                && pending.is_empty()
                && !deferred_audit
                && watched.is_some()
                && !state.stale.load(Ordering::Acquire);
            if explicit_request || legacy_periodic || (again && audit.is_empty()) {
                if audit.is_empty() {
                    again = false;
                }
                folders.mark_audit_unknown(true);
                explicit_pass = true;
                if epoch != 0 && audit.is_empty() {
                    #[cfg(test)]
                    state.passes.fetch_add(1, Ordering::Release);
                    audit.push_back(root.clone());
                    watchdog.clear();
                }
                if epoch != 0 || focus.is_none() {
                    work.push(root.clone());
                }
                if let Some(p) = focus.clone() {
                    work.push(p);
                }
                last = Instant::now();
                stale = false;
                // Cleanup must still wait while we read the directory.
                state.stale.store(true, Ordering::Release);
                if !silent_poll {
                    emit("fs://stale", epoch.into());
                }
            } else if !explicit_request
                && periodic_due
                && epoch != 0
                && audit.is_empty()
                && pending.is_empty()
                && work.is_empty()
                && !again
            {
                last = Instant::now();
                watchdog.arm(root.clone());
            }
            for _ in 0..16 {
                if let Some(p) = audit.pop_front() {
                    work.push(p.clone());
                    audit.extend(
                        folders
                            .children(&p.to_string_lossy())
                            .into_iter()
                            .map(|n| PathBuf::from(n.path))
                            .filter(|d| {
                                d.parent() == Some(p.as_path())
                                    && !internal.is_some_and(|base| d.starts_with(base))
                            }),
                    );
                } else {
                    break;
                }
            }
            let mut watchdog_only = false;
            if work.is_empty()
                && audit.is_empty()
                && !watchdog.is_empty()
                && last_watchdog_work.elapsed() >= WATCHDOG_PACE
            {
                let mut popped = 0usize;
                while popped < WATCHDOG_SLICE {
                    let Some(p) = watchdog.next(&mut |dir| {
                        folders
                            .children(&dir.to_string_lossy())
                            .into_iter()
                            .map(|n| PathBuf::from(n.path))
                            .filter(|d| {
                                d.parent() == Some(dir)
                                    && !internal.is_some_and(|base| d.starts_with(base))
                            })
                            .collect()
                    }) else {
                        break;
                    };
                    work.push(p);
                    popped += 1;
                }
                if popped > 0 {
                    watchdog_only = true;
                    last_watchdog_work = Instant::now();
                }
            }
            if work.is_empty() {
                continue;
            }
            let version = queue.version();
            let observed = folders.live_revision();
            let mut updates = Vec::new();
            let mut rejected = Vec::new();
            work.sort_by(|a, b| {
                a.components()
                    .count()
                    .cmp(&b.components().count())
                    .then(a.cmp(b))
            });
            work.dedup();
            let mut signatures = HashMap::new();
            let mut summaries = HashMap::new();
            let mut changed_dirs = Vec::new();
            let mut access_changed = false;
            let mut renew = Vec::new();
            let mut unverified = Vec::new();
            let mut bytes = 0usize;
            let slice = Instant::now();
            // A single transaction keeps siblings and ancestor sums coherent.
            // The limits count *all* entries, including filtered mount points.
            let mut work = VecDeque::from(work);
            const MAX_COLD_ROWS: usize = 4096;
            const MAX_COLD_DIRS: usize = 128;
            let mut remaining = MAX_COLD_ROWS;
            let mut visited = 0;
            let mut complete = true;
            let expired = || slice.elapsed() >= Duration::from_millis(500);
            while let Some(dir) = work.pop_front() {
                if cold.is_some()
                    && (visited >= MAX_COLD_DIRS || bytes >= 2 * 1024 * 1024 || expired())
                {
                    complete = false;
                    break;
                }
                visited += 1;
                if cold.is_none()
                    && bytes > 0
                    && (bytes >= 2 * 1024 * 1024 || slice.elapsed() >= Duration::from_millis(16))
                {
                    pending.insert(dir);
                    continue;
                }
                bytes += dir.as_os_str().len() + 1;
                if !safe_dir(&root, &dir) {
                    if cold.is_some() {
                        complete = false;
                    }
                    if dir == root {
                        rejected.push(root.to_string_lossy().into_owned());
                    }
                    continue;
                }
                let path = dir.to_string_lossy().into_owned();
                let summarize = cfg!(unix)
                    && cold.is_none()
                    && folders.is_spilled()
                    && focus.as_ref() != Some(&dir);
                let mut budget = WATCH_PAGE;
                let listing = crate::explorer::read_entries_while(&path, &links, || {
                    if cold.is_none() {
                        if summarize {
                            if budget == 0 {
                                return false;
                            }
                            budget -= 1;
                        }
                        return live.load(Ordering::Acquire);
                    }
                    if remaining == 0
                        || expired()
                        || !live.load(Ordering::Acquire)
                        || *state.cold.lock().unwrap() != cold
                    {
                        return false;
                    }
                    remaining -= 1;
                    true
                });
                let observation = match listing {
                    #[cfg(unix)]
                    Ok(None) if summarize && live.load(Ordering::Acquire) => {
                        observe_wide(&dir, &links, &live, &mut pace, || {
                            drain(
                                &mut pending,
                                &mut deferred_audit,
                                &mut stale,
                                &mut refresh_outside,
                                true,
                            );
                        })
                    }
                    other => other.map(|listing| {
                        listing.map(|listing| {
                            let rows = listing
                                .entries
                                .into_iter()
                                .filter(|e| !e.special)
                                .map(FolderEntry::from)
                                .collect::<Vec<_>>();
                            Observation {
                                direct: rows.iter().filter(|r| !r.is_dir).map(|r| r.size).sum(),
                                signature: listing.signature,
                                rows,
                                summarized: false,
                            }
                        })
                    }),
                };
                if !live.load(Ordering::Acquire) {
                    return;
                }
                match observation {
                    Ok(None) => {
                        complete = false;
                        break;
                    }
                    Ok(Some(Observation {
                        rows,
                        signature,
                        direct,
                        summarized,
                    })) => {
                        bytes += rows
                            .iter()
                            .map(|r| {
                                std::mem::size_of::<FolderEntry>() + r.path.len() + r.name.len()
                            })
                            .sum::<usize>();
                        if cold.is_some() {
                            // Use actual directory entries, not cached edges:
                            // moves and newly created directories have no edge.
                            for row in rows.iter().filter(|r| r.is_dir) {
                                let child = PathBuf::from(&row.path);
                                if internal.is_some_and(|base| child.starts_with(base))
                                    || visited + work.len() >= MAX_COLD_DIRS
                                {
                                    complete = false;
                                    continue;
                                }
                                work.push_back(child);
                            }
                        } else if epoch != 0 {
                            let dirs = rows
                                .iter()
                                .filter(|e| e.is_dir)
                                .map(|e| e.path.clone())
                                .collect::<Vec<_>>();
                            for size in folders.sizes_batch(&dirs) {
                                if size.state == ListingState::Missing
                                    && size.quality != sift_core::SizeQuality::Rejected
                                {
                                    let child = PathBuf::from(size.path);
                                    if internal.is_some_and(|base| child.starts_with(base))
                                        || !safe_dir(&root, &child)
                                    {
                                        continue;
                                    }
                                    pending.insert(child);
                                }
                            }
                        }
                        let old = folders.signature(&path);
                        let current = folders.size(&path);
                        let same = old == Some((signature as i64, direct));
                        // Unverified listings may lack a certified signature.
                        // Only compare full rows when no signature is available.
                        // Never override an actual signature mismatch.
                        let prior_same = old.is_none() && !summarized && {
                            let mut prior = folders.list(&path);
                            prior.state != ListingState::Missing && {
                                prior.entries.sort_by(|a, b| a.path.cmp(&b.path));
                                let mut sorted: Vec<_> = rows.iter().collect();
                                sorted.sort_by(|a, b| a.path.cmp(&b.path));
                                prior.entries.iter().eq(sorted)
                            }
                        };
                        if (same || (silent_poll && prior_same && !current.verified))
                            && current.size.is_some()
                            && (cold.is_none() || current.verified)
                        {
                            // An audit may visit millions of rows. Do not
                            // replace compact scan entries with full paths.
                            if focus.as_ref() == Some(&dir) {
                                renew.push((path, rows));
                            }
                            continue;
                        }
                        if current.quality == sift_core::SizeQuality::Rejected {
                            access_changed = true;
                        } else if !prior_same {
                            changed_dirs.push(path.clone());
                        }
                        if epoch != 0 && dir != root && !current.verified {
                            unverified.push(path.clone());
                        }
                        if summarized {
                            summaries.insert(path.clone(), direct);
                        }
                        signatures.insert(path.clone(), signature);
                        updates.push((path, rows));
                    }
                    Err(_) => {
                        if folders.size(&path).quality != sift_core::SizeQuality::Rejected {
                            access_changed = true;
                            rejected.push(path);
                        }
                    }
                }
            }
            let _gate = manager.start_gate.lock().unwrap();
            if !manager.is_current_epoch(epoch) || !live.load(Ordering::Acquire) {
                break;
            }
            if cold.is_some() && *state.cold.lock().unwrap() != cold {
                continue;
            }
            if identity(&root) != watched {
                stale = true;
                continue;
            }
            if manager.is_running() {
                pending.extend(updates.into_iter().map(|(p, _)| PathBuf::from(p)));
                continue;
            }

            if queue.version() != version || folders.live_revision() != observed {
                // A superseded, bounded cold pass is retried from focus;
                // never promote its descendants to unbounded normal jobs.
                if cold.is_some() {
                    continue;
                }
                pending.extend(updates.into_iter().map(|u| PathBuf::from(u.0)));
                pending.extend(renew.into_iter().map(|u| PathBuf::from(u.0)));
                pending.extend(rejected.into_iter().map(PathBuf::from));
                continue;
            }
            for (p, rows) in renew {
                folders.renew_listing(&p, &p, rows);
            }
            let listing_changed: Vec<_> = updates
                .iter()
                .map(|u| u.0.clone())
                .chain(rejected.iter().cloned())
                .collect();
            let mut changed = HashSet::new();
            let mut affected = Vec::new();
            let mut before = Vec::new();
            if !updates.is_empty() || !rejected.is_empty() {
                let result = queue.advance_if(version, || {
                    for path in updates.iter().map(|v| &v.0).chain(rejected.iter()) {
                        changed.extend(
                            Path::new(path)
                                .ancestors()
                                .take_while(|p| p.starts_with(&root))
                                .map(|p| p.to_string_lossy().into_owned()),
                        );
                    }
                    let visible = manager.visible.lock().unwrap().clone();
                    affected = changed
                        .iter()
                        .filter(|p| {
                            let path = Path::new(p);
                            path == root
                                || visible.starts_with(path)
                                || path.parent() == Some(&visible)
                                || focus.as_ref().is_some_and(|f| {
                                    f.starts_with(path) || path.parent() == Some(f)
                                })
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    before = folders.sizes_batch(&affected);
                    if folders
                        .reconcile_with_summaries(
                            observed,
                            std::mem::take(&mut updates),
                            &rejected,
                            signatures,
                            summaries,
                        )
                        .is_none()
                    {
                        folders.mark_audit_unknown(true);
                        return false;
                    }
                    // Draining edits queued during a scan must not discard the
                    // analysis tree before the UI even gets to analyze it.
                    // Only direct listings belong here, never ancestor sums.
                    let recorded = if cold.is_some() && epoch == 0 {
                        folders.note_baseline_dirs(&changed_dirs)
                    } else {
                        folders.note_changed_dirs(&changed_dirs)
                    };
                    if access_changed || !recorded {
                        folders.mark_analysis_invalid(true);
                        manager.invalidate_analysis();
                    }
                    true
                });
                if result == Some(false) {
                    if cold.is_none() {
                        pending.extend(changed.iter().map(PathBuf::from));
                    }
                    stale = true;
                    state.stale.store(true, Ordering::Release);
                    emit("fs://stale", epoch.into());
                    continue;
                }
                if result.is_none() {
                    if cold.is_some() {
                        continue;
                    }
                    pending.extend(updates.into_iter().map(|(p, _)| PathBuf::from(p)));
                    pending.extend(rejected.into_iter().map(PathBuf::from));
                    continue;
                }
            }
            // Imports and permission recovery can span multiple batches. A
            // newly verified child cannot certify its partial parent. Schedule
            // an actual parent read, keeping the usual live work limits.
            if !unverified.is_empty() {
                let parents = folders
                    .sizes_batch(&unverified)
                    .into_iter()
                    .filter(|row| row.exact && row.verified)
                    .filter_map(|row| Path::new(&row.path).parent().map(Path::to_path_buf))
                    .filter(|p| p.starts_with(&root))
                    .collect::<HashSet<_>>();
                for parent in parents {
                    if folders.size(&parent.to_string_lossy()).quality
                        == sift_core::SizeQuality::Partial
                    {
                        pending.insert(parent);
                    }
                }
            }
            if explicit_pass && pending.is_empty() && audit.is_empty() && !again && !stale {
                if watched.is_some() {
                    folders.mark_audit_unknown(!complete);
                }
                explicit_pass = false;
            }
            if silent_poll && changed.is_empty() && pending.is_empty() && !stale && !deferred_audit
            {
                state.stale.store(false, Ordering::Release);
                #[cfg(test)]
                state.passes.fetch_add(1, Ordering::Release);
                continue;
            }
            if !changed.is_empty() || (audit.is_empty() && !watchdog_only) {
                if let Some((_, id)) = &cold {
                    checked = Some(*id);
                }
                let sequence = state.revision.fetch_add(1, Ordering::AcqRel) + 1;
                let sizes = folders
                    .sizes_batch(&affected)
                    .into_iter()
                    .zip(before)
                    .filter_map(|(new, mut old)| {
                        old.revision = new.revision;
                        (new != old).then_some(new)
                    })
                    .collect::<Vec<_>>();
                let scope = (!changed.is_empty())
                    .then(|| state.observe_scope(folders, &root, epoch))
                    .flatten();
                let payload = serde_json::json!({
                    "epoch":epoch,
                    "scope":scope,
                    "verification":cold.as_ref().map(|(path, ticket)| serde_json::json!({
                        "path":path,"ticket":ticket,"complete":complete
                    })),
                    "revision":sequence,
                    "storeRevision":folders.revision(),
                    "analysisStale":manager.analysis_stale(),
                    "changedDirs":changed_dirs,
                    "listingChanged":listing_changed,
                    "sizes":sizes,
                    "rejected":rejected,
                    "stale":stale || deferred_audit || watched.is_none() || !audit.is_empty() || !pending.is_empty() || again
                });
                state
                    .stale
                    .store(payload["stale"] == true, Ordering::Release);
                emit("fs://revision", payload);
            }
        }
    }
}

/// Feed one transport event into the pending-directory set. Once the cap is
/// reached, events are dropped from the queue but flagged for one deferred
/// full audit; the transport is still drained so it cannot overflow.
fn ingest_fs_event(
    pending: &mut Pending,
    deferred_audit: &mut bool,
    stale: &mut bool,
    event: FsEvent,
    root: &Path,
    internal: Option<&Path>,
    outside: Option<&Path>,
    refresh_outside: &mut bool,
) {
    match event {
        FsEvent::Created(p) | FsEvent::Deleted(p) | FsEvent::Changed(p) if p.starts_with(root) => {
            if internal.is_some_and(|base| p.starts_with(base)) {
                return;
            }
            if pending.len() >= PENDING_CAP {
                *deferred_audit = true;
                return;
            }
            if let Some(parent) = p.parent().filter(|p| p.starts_with(root)) {
                if pending.len() < PENDING_CAP {
                    pending.insert(parent.to_owned());
                } else {
                    *deferred_audit = true;
                }
            }
            if p == root || p.is_dir() {
                if pending.len() < PENDING_CAP {
                    pending.insert(p);
                } else {
                    *deferred_audit = true;
                }
            }
        }
        FsEvent::Created(p) | FsEvent::Deleted(p) | FsEvent::Changed(p)
            if outside.is_some_and(|d| p.starts_with(d)) =>
        {
            *refresh_outside = true;
        }
        _ => *stale = true,
    }
}

/// Turn a deferred audit into one stale request only after the current
/// explicit pass ends. Returns whether a new stale request was raised.
fn apply_deferred_audit(deferred_audit: &mut bool, stale: &mut bool, explicit_pass: bool) -> bool {
    if *deferred_audit && !explicit_pass {
        *deferred_audit = false;
        *stale = true;
        true
    } else {
        false
    }
}

/// The transport cap does not apply to descendants discovered by listings
/// or retries. Keep a single path allocation with two indexes: exact lookup
/// for focus/coalescing and shallow-first FIFO for bounded batch removal.
#[derive(Default)]
struct Pending {
    paths: HashMap<Arc<Path>, (usize, u64)>,
    order: BTreeMap<(usize, u64), Arc<Path>>,
    sequence: u64,
}

impl Pending {
    fn len(&self) -> usize {
        self.paths.len()
    }

    fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    fn clear(&mut self) {
        *self = Self::default();
    }

    fn insert(&mut self, path: PathBuf) {
        if self.paths.contains_key(path.as_path()) {
            return;
        }
        let key = (pending_depth(&path), self.sequence);
        self.sequence += 1;
        let path = Arc::<Path>::from(path);
        self.order.insert(key, path.clone());
        self.paths.insert(path, key);
    }

    fn extend(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            self.insert(path);
        }
    }

    fn take(&mut self, path: &Path) -> Option<PathBuf> {
        let key = self.paths.remove(path)?;
        self.order.remove(&key).map(|p| p.to_path_buf())
    }

    fn live_batch(&mut self, focus: Option<&Path>, cold: bool) -> Vec<PathBuf> {
        let mut batch = Vec::new();
        if let Some(path) = focus.and_then(|p| self.take(p)) {
            batch.push(path);
        }
        if !cold {
            batch.extend(self.take_shallowest(PENDING_WORK_LIMIT));
        }
        batch
    }

    fn take_shallowest(&mut self, limit: usize) -> Vec<PathBuf> {
        let mut batch = Vec::with_capacity(limit.min(self.len()));
        while batch.len() < limit {
            let Some((_, path)) = self.order.pop_first() else {
                break;
            };
            self.paths.remove(&path);
            batch.push(path.to_path_buf());
        }
        batch
    }

    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = &Path> {
        self.order.values().map(AsRef::as_ref)
    }
}

fn pending_depth(p: &Path) -> usize {
    p.components().count()
}

fn safe_dir(root: &Path, path: &Path) -> bool {
    if !path.starts_with(root)
        || path
            .components()
            .any(|p| matches!(p, std::path::Component::ParentDir))
    {
        return false;
    }
    #[cfg(unix)]
    let device = {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(root).ok().map(|m| m.dev())
    };
    path.ancestors()
        .take_while(|p| p.starts_with(root))
        .all(|p| {
            let Ok(m) = std::fs::symlink_metadata(p) else {
                return false;
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if Some(m.dev()) != device {
                    return false;
                }
            }
            m.is_dir()
        })
}

#[cfg(test)]
fn reconcile(folders: &FolderIndex, path: &str, rows: Vec<FolderEntry>) {
    let direct = rows
        .iter()
        .filter(|e| !e.is_dir)
        .map(|e| e.size)
        .sum::<u64>();
    let children = rows
        .iter()
        .filter(|e| e.is_dir)
        .map(|e| e.path.clone())
        .collect::<Vec<_>>();
    folders.apply(path, path, rows);
    let sizes = folders.sizes_batch(&children);
    let total = sizes
        .iter()
        .filter_map(|v| v.size)
        .fold(direct, u64::saturating_add);
    folders.apply_size(path, total, sizes.iter().all(|v| v.exact));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::LinkOwners;
    struct Stop(Arc<AtomicBool>);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    use std::fs;

    fn refresh(idx: &FolderIndex, p: &Path, links: &LinkOwners) {
        let path = p.to_str().unwrap();
        let rows = read_entries(path, links)
            .unwrap()
            .entries
            .into_iter()
            .map(FolderEntry::from)
            .collect();
        reconcile(idx, path, rows);
    }

    #[test]
    #[cfg(unix)]
    fn missing_notification_focus_recovery_and_root_replacement() {
        let base = std::env::temp_dir().join(format!("sift-silent-{}", std::process::id()));
        let root = base.join("r");
        fs::create_dir_all(&root).unwrap();
        let idx = FolderIndex::default();
        let links = LinkOwners::default();
        let path = root.to_str().unwrap();
        let focus = AtomicBool::new(false);
        let before = identity(&root);
        refresh(&idx, &root, &links);
        fs::write(root.join("f"), [0; 8192]).unwrap(); // deliberately omit the notification
        assert_eq!(idx.size(path).size, Some(0));
        assert!(!needs_audit(Duration::from_secs(1), false, &focus, false));
        assert!(needs_audit(Duration::from_secs(120), false, &focus, false));
        refresh(&idx, &root, &links);
        assert_eq!(idx.size(path).size, Some(8192));
        fs::remove_file(root.join("f")).unwrap();
        focus.store(true, Ordering::Release);
        assert!(needs_audit(Duration::ZERO, false, &focus, false));
        refresh(&idx, &root, &links);
        assert_eq!(idx.size(path).size, Some(0));
        fs::rename(&root, base.join("old")).unwrap();
        assert_eq!(identity(&root), None);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("new"), [0; 4096]).unwrap();
        assert_ne!(identity(&root), before);
        assert!(needs_audit(Duration::ZERO, false, &focus, true));
        refresh(&idx, &root, &links);
        assert_eq!(idx.size(path).size, Some(4096));
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn outside_focus_keeps_the_scan_subscription() {
        let tmp = std::env::temp_dir().join(format!("sift-focus-{}", std::process::id()));
        let root = tmp.join("root");
        let sibling = tmp.join("peer");
        let _ = fs::remove_dir_all(&tmp);
        for dir in [&root, &sibling] {
            fs::create_dir_all(dir).unwrap();
        }
        let state = FsWatcherState::default();
        *state.focus.lock().unwrap() = Some(sibling.clone());
        *state.root.lock().unwrap() = Some(root.clone());
        let manager = ScanManager::default();
        manager.simulate_scan(9, false);
        let active = Arc::new(AtomicBool::new(true));
        let queue = FetchQueue::default();
        let idx = FolderIndex::default();
        let run = watch_job(root.clone(), 9, active.clone());
        std::thread::scope(|scope| {
            let _stop = Stop(active.clone());
            scope.spawn(|| run(&manager, &state, &queue, &idx, None, &|_, _| {}));
            // Phase 1: a change under the scan root must still be reconciled
            // while Explorer's focus is on the sibling directory. FSEvents
            // arms asynchronously, so keep poking until the update lands.
            let start = Instant::now();
            while idx.size(root.to_str().unwrap()).size != Some(4096) {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "root update never arrived: {:?}",
                    idx.size(root.to_str().unwrap())
                );
                fs::write(root.join("f"), [0; 20]).unwrap();
                std::thread::sleep(Duration::from_millis(20));
            }
            // Phase 2: the outside focus still gets a listing refresh. No
            // root update races this pass, so the queued task is observable
            // (a root commit advances the queue generation and clears it).
            let start = Instant::now();
            while !queue.is_queued(
                sibling.to_str().unwrap(),
                crate::fetch_queue::TaskKind::List,
            ) {
                assert!(
                    start.elapsed() < Duration::from_secs(10),
                    "outside focus was never refreshed"
                );
                fs::write(sibling.join("f"), [0; 20]).unwrap();
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        fs::remove_dir_all(tmp).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn subscription_import_replay_audit_and_replacement() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("sift-loop-{}", std::process::id()));
        let root = tmp.join("root");
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let idx = FolderIndex::default();
        let db = tmp.join("db");
        idx.enable_spilled(sift_store::folder_db::FolderDb::open(&db).unwrap());
        let manager = ScanManager::default();
        manager.simulate_scan(7, true);
        let state = FsWatcherState::default();
        // BackgroundPace deliberately throttles sustained work after one
        // second; keep this import-latency guard independent of runner speed
        // so it still measures the deep-import path itself.
        state.no_pace.store(true, Ordering::Release);
        let active = Arc::new(AtomicBool::new(true));
        *state.root.lock().unwrap() = Some(root.clone());
        let run = watch_job(root.clone(), 7, active.clone());
        let wait = |f: &dyn Fn() -> bool| {
            let until = Instant::now() + Duration::from_secs(10);
            while !f() {
                assert!(Instant::now() < until, "did not converge");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let size = |p: &Path| idx.size(p.to_str().unwrap()).size;
        std::thread::scope(|scope| {
            let _stop = Stop(active.clone());
            let handle = scope.spawn(|| {
                run(
                    &manager,
                    &state,
                    &FetchQueue::default(),
                    &idx,
                    None,
                    &|_, _| {},
                )
            });
            let a = root.join("foo");
            let b = root.join("foo ");
            fs::create_dir_all(&a).unwrap();
            fs::create_dir_all(&b).unwrap();
            fs::write(a.join("file"), [0; 4]).unwrap();
            fs::write(b.join("real"), [1; 8192]).unwrap();
            std::thread::sleep(Duration::from_millis(340));
            assert!(size(&root).is_none());
            manager.simulate_scan(7, false);
            wait(&|| size(&root) == Some(12288));
            assert_eq!(idx.list(b.to_str().unwrap()).entries[0].name, "real");
            let mut deep = tmp.join("outside");
            for _ in 0..27 {
                deep.push("x");
            }
            fs::create_dir_all(&deep).unwrap();
            fs::write(deep.join("f"), [1; 8192]).unwrap();
            let start = Instant::now();
            fs::rename(tmp.join("outside"), root.join("in")).unwrap();
            // The byte total can settle before all parent listings have
            // been re-read and certified after a multi-batch import.
            wait(&|| size(&root) == Some(20480) && idx.size(root.to_str().unwrap()).verified);
            let mut check = root.join("in");
            let mut levels = Vec::new();
            for _ in 0..28 {
                let row = idx.size(check.to_str().unwrap());
                assert!(row.exact);
                assert_eq!(row.size, Some(8192));
                let listing = idx.list(check.to_str().unwrap());
                assert_eq!(listing.entries.len(), 1);
                levels.push(serde_json::json!({"size":row.size,"path":check,"entries":listing.entries.iter().map(|r|
                    serde_json::json!({"name":r.name,"path":r.path,"isDir":r.is_dir,"size":if r.is_dir {size(Path::new(&r.path)).unwrap()} else {r.size},"quality":"exact","known":true,"sizeVerified":true})
                ).collect::<Vec<_>>() }));
                check.push("x");
            }
            println!(
                "27 level import through production loop {:?}",
                start.elapsed()
            );
            assert!(start.elapsed() < Duration::from_secs(2));
            if std::env::var_os("SIFT_IMPORT_FRAMES").is_some() {
                println!("IMPORT {}", serde_json::Value::Array(levels));
            }
            state.mute.store(true, Ordering::Release);
            state.audit_after_ms.store(400, Ordering::Release);
            fs::write(b.join("real"), []).unwrap();
            wait(&|| size(&root) == Some(12288));
            state.audit_after_ms.store(0, Ordering::Release);
            fs::rename(a.join("file"), b.join("moved")).unwrap();
            state.deleted(&a.join("file"));
            wait(&|| size(&a) == Some(0));
            state.deleted(&b.join("moved"));
            wait(&|| size(&b) == Some(4096) && size(&root) == Some(12288));
            fs::set_permissions(&b, fs::Permissions::from_mode(0o000)).unwrap();
            state.request_audit();
            wait(&|| idx.size(b.to_str().unwrap()).quality == sift_core::SizeQuality::Rejected);
            assert!(!idx.size(root.to_str().unwrap()).exact);
            wait(&|| {
                state.scope.lock().unwrap().as_ref().is_some_and(|s| {
                    s.epoch == 7
                        && s.root == root
                        && !s.exact
                        && s.rejected == [b.to_str().unwrap()]
                })
            });
            fs::set_permissions(&b, fs::Permissions::from_mode(0o755)).unwrap();
            state.request_audit();
            wait(&|| size(&b) == Some(4096));
            wait(&|| {
                state.scope.lock().unwrap().as_ref().is_some_and(|s| {
                    s.epoch == 7
                        && s.root == root
                        && s.exact
                        && s.bytes == Some(12288)
                        && s.rejected.is_empty()
                })
            });
            assert!(manager.analysis_stale());
            manager.simulate_scan(8, false);
            handle.join().unwrap();
            let revision = idx.live_revision();
            fs::remove_file(b.join("moved")).unwrap();
            assert_eq!(revision, idx.live_revision());
        });
        fs::remove_dir_all(tmp).unwrap();
    }

    #[cfg(unix)]
    fn scan_fixture(idx: &FolderIndex, root: &Path) {
        use sift_core::{ScanEvent, ScanId, ScanRequest};
        let mut w = idx.begin_scan().unwrap().unwrap();
        let h = sift_scan::ScanEngine::new()
            .scan(ScanRequest::new(ScanId(5), root.to_owned()))
            .unwrap();
        let mut paths = std::collections::HashMap::new();
        while let Ok(e) = h.events.recv() {
            match e {
                ScanEvent::DirectoryListed { dir, .. } => {
                    paths.insert(dir.key, dir.path.clone());
                    w.listed(&dir).unwrap();
                }
                ScanEvent::DirectorySized {
                    key,
                    size,
                    pending: false,
                    ..
                } => {
                    w.sized(&paths[&key], size.physical, true).unwrap();
                }
                ScanEvent::Finished { .. } => break,
                _ => {}
            }
        }
        h.control().shutdown();
        w.finish().unwrap();
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "isolated 4100 directory audit with real platform watcher"]
    fn audit_cold_unchanged_then_same_size_replace() {
        let tmp = std::env::temp_dir().join(format!("sift-audit-{}", std::process::id()));
        let root = tmp.join("tree");
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        for i in 0..4100 {
            fs::create_dir(root.join(i.to_string())).unwrap();
        }
        let neighbors = ["foo", "foo ", "近邻", "近邻\u{3000}"].map(|name| root.join(name));
        for (i, p) in neighbors.iter().enumerate() {
            fs::create_dir(p).unwrap();
            fs::write(
                p.join(if i % 2 == 0 { "file" } else { "real" }),
                vec![0; 4096 * (1 + i % 2)],
            )
            .unwrap();
        }
        let file = root.join("0").join("file");
        fs::write(&file, [0; 128]).unwrap();
        let idx = FolderIndex::default();
        idx.enable_spilled(sift_store::folder_db::FolderDb::open(tmp.join("db")).unwrap());
        scan_fixture(&idx, &root);
        let verify = |idx: &FolderIndex| {
            assert_eq!(idx.size(root.to_str().unwrap()).size, Some(28672));
            for (i, p) in neighbors.iter().enumerate() {
                let key = p.to_str().unwrap();
                assert_eq!(idx.size(key).size, Some(4096 * (1 + i as u64 % 2)));
                let rows = read_entries(key, &LinkOwners::default()).unwrap().entries;
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].name, if i % 2 == 0 { "file" } else { "real" });
                assert_eq!(Some(rows[0].size), idx.size(key).size);
            }
        };
        verify(&idx);
        let revision = idx.live_revision();
        let state = FsWatcherState::default();
        state.mute.store(true, Ordering::Release);
        let manager = ScanManager::default();
        manager.simulate_scan(7, false);
        let active = Arc::new(AtomicBool::new(true));
        *state.root.lock().unwrap() = Some(root.clone());
        let run = watch_job(root.clone(), 7, active.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let _stop = Stop(active.clone());
            let h = scope.spawn(|| {
                run(
                    &manager,
                    &state,
                    &FetchQueue::default(),
                    &idx,
                    None,
                    &|event, p| {
                        if event == "fs://revision" && p["stale"] == false {
                            let _ = tx.send(());
                        }
                    },
                )
            });
            let result = (|| {
                for _ in 0..2 {
                    state.request_audit();
                    rx.recv_timeout(Duration::from_secs(25)).ok()?;
                }
                assert!(!manager.analysis_stale());
                assert_eq!(idx.live_revision(), revision);
                let before = state.passes.load(Ordering::Acquire);
                state.request_audit();
                while state.passes.load(Ordering::Acquire) == before {
                    std::thread::sleep(Duration::from_millis(5));
                }
                fs::write(tmp.join("copy"), [1; 128]).unwrap();
                fs::rename(tmp.join("copy"), &file).unwrap();
                state.request_audit();
                rx.recv_timeout(Duration::from_secs(25)).ok()?;
                assert!(state.passes.load(Ordering::Acquire) >= before + 2);
                assert!(!manager.analysis_stale());
                assert!(idx.analysis_blocked() && idx.overlaps_change(&file));
                assert!(idx.overlaps_change(&root));
                assert!(!idx.overlaps_change(&neighbors[1]));
                Some(())
            })();
            active.store(false, Ordering::Release);
            h.join().unwrap();
            result.unwrap();
        });
        verify(&idx);
        drop(idx);
        let cold = FolderIndex::default();
        cold.enable_spilled(sift_store::folder_db::FolderDb::open(tmp.join("db")).unwrap());
        verify(&cold);
        fs::remove_dir_all(tmp).unwrap();
    }
    #[test]
    #[cfg(unix)]
    fn sibling_whitespace_unicode_live_and_cold() {
        let t = std::env::temp_dir().join(format!("sift-path-{}", std::process::id()));
        let root = t.join("root");
        let db = t.join("index");
        let paths = ["foo", "foo ", "近邻", "近邻\u{3000}"].map(|p| root.join(p));
        for (i, d) in paths.iter().enumerate() {
            fs::create_dir_all(d).unwrap();
            fs::write(
                d.join(if i % 2 == 0 { "file" } else { "real" }),
                vec![0; 4096 * (1 + i % 2)],
            )
            .unwrap();
        }
        let links = LinkOwners::default();
        for pass in 0..3 {
            let idx = FolderIndex::default();
            idx.enable_spilled(sift_store::folder_db::FolderDb::open(&db).unwrap());
            if pass < 2 {
                let updates = std::iter::once(&root)
                    .chain(paths.iter())
                    .map(|p| {
                        let listing = read_entries(p.to_str().unwrap(), &links).unwrap();
                        assert_eq!(Path::new(&listing.path), p);
                        (
                            listing.path,
                            listing.entries.into_iter().map(FolderEntry::from).collect(),
                        )
                    })
                    .collect();
                idx.reconcile_live(idx.live_revision(), updates, &[])
                    .unwrap();
            }
            for (i, p) in paths.iter().enumerate() {
                let key = p.to_str().unwrap();
                assert_eq!(
                    idx.list(key).entries[0].name,
                    if i % 2 == 0 { "file" } else { "real" }
                );
                assert_eq!(idx.size(key).size, Some(4096 * (1 + i as u64 % 2)));
            }
            assert_eq!(idx.size(root.to_str().unwrap()).size, Some(24576));
            let wrong = idx.list(paths[0].to_str().unwrap()).entries;
            assert!(idx
                .reconcile_live(
                    idx.live_revision(),
                    vec![(paths[1].to_string_lossy().into_owned(), wrong)],
                    &[]
                )
                .is_none());
        }
        fs::remove_dir_all(t).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn lost_owner_is_scoped_and_tracks_owner_replacement() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("sift-owner-index-{}", std::process::id()));
        let a = root.join("a");
        let b = root.join("b");
        let other = root.join("other");
        for d in [&a, &b, &other] {
            fs::create_dir_all(d).unwrap();
        }
        let live_a = a.join("live");
        let live_b = b.join("live");
        fs::write(&live_a, [0; 16]).unwrap();
        fs::hard_link(&live_a, &live_b).unwrap();
        let meta = fs::symlink_metadata(&live_a).unwrap();
        let id = sift_core::FileId::new(meta.dev(), meta.ino());

        let ledger = LinkOwners::default();
        // A vanished owner is only re-checked when its own parent is pending.
        ledger.record_many([(id, a.join("vanished"))]);
        assert!(!ledger.lost_owner(&[other.clone()]));
        assert!(!ledger.lost_owner(&[b.clone()]));
        assert!(ledger.lost_owner(&[a.clone()]));
        assert!(!ledger.lost_owner(&[a.clone()]));

        // Bulk scan updates replace an owner and move its parent index.
        ledger.record_many([(id, a.join("vanished"))]);
        ledger.record_many([(id, b.join("vanished"))]);
        assert!(!ledger.lost_owner(&[a.clone()]));
        assert!(ledger.lost_owner(&[b.clone()]));

        // `counts` only reassigns an invalid owner, and moves the index then.
        ledger.record_many([(id, a.join("vanished"))]);
        assert!(ledger.counts(id, &live_a));
        assert!(
            !ledger.counts(id, &live_b),
            "a valid owner must not be reassigned to another link"
        );
        fs::remove_file(&live_a).unwrap();
        assert!(ledger.counts(id, &live_b));
        assert!(
            ledger.lost_owner(&[]),
            "reassignment must trigger one audit"
        );
        assert!(
            !ledger.lost_owner(&[a.clone()]),
            "old parent must no longer reference the moved owner"
        );
        assert!(!ledger.lost_owner(&[b.clone()]));
        fs::remove_file(&live_b).unwrap();
        assert!(!ledger.lost_owner(&[a.clone()]));
        assert!(ledger.lost_owner(&[b.clone()]));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    #[cfg(unix)]
    fn owner_unlink_reassigns_once_across_generations() {
        let root = std::env::temp_dir().join(format!("sift-unlink-{}", std::process::id()));
        let dirs = ["a", "b", "c"].map(|p| root.join(p));
        for d in &dirs {
            fs::create_dir_all(d).unwrap();
        }
        let [a, b, c] = dirs.each_ref().map(|d| d.join("file"));
        fs::write(&a, [0; 8192]).unwrap();
        fs::hard_link(&a, &b).unwrap();
        fs::hard_link(&a, &c).unwrap();
        let ledger = LinkOwners::default();
        let measure = |l: &LinkOwners| {
            dirs.iter()
                .map(|d| crate::explorer::recursive_size(d.to_str().unwrap(), l, || false).size)
                .sum::<u64>()
        };
        assert_eq!(measure(&ledger), 8192);
        fs::remove_file(&a).unwrap();
        assert!(ledger.lost_owner(&[dirs[0].clone()]));
        assert_eq!(measure(&ledger), 8192);
        let next = LinkOwners::default();
        assert_eq!(
            crate::explorer::recursive_size(dirs[2].to_str().unwrap(), &next, || false).size,
            8192
        );
        assert_eq!(measure(&next), 8192);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn sparse_hardlinks_and_cycle() {
        let root = std::env::temp_dir().join(format!("sift-links-{}", std::process::id()));
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("file"), [9; 13]).unwrap();
        fs::hard_link(a.join("file"), a.join("link")).unwrap();
        fs::hard_link(a.join("file"), b.join("cross")).unwrap();
        fs::File::create(b.join("sparse"))
            .unwrap()
            .set_len(1 << 25)
            .unwrap();
        fs::write(b.join("empty"), []).unwrap();
        std::os::unix::fs::symlink(&root, b.join("cycle")).unwrap();
        let links = LinkOwners::default();
        let idx = FolderIndex::default();
        for p in [&a, &b, &root] {
            refresh(&idx, p, &links);
        }
        let measured = crate::explorer::recursive_size(root.to_str().unwrap(), &links, || false);
        assert!(!measured.partial);
        assert_eq!(idx.size(root.to_str().unwrap()).size, Some(measured.size));
        assert_eq!(idx.size(b.to_str().unwrap()).size, Some(0));
        assert!(!safe_dir(&root, &b.join("cycle")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(unix)]
    #[ignore = "real platform watcher, synthetic fixture only"]
    fn deep_change_latency() {
        use std::os::unix::fs::MetadataExt;
        let base = std::env::temp_dir().join(format!("sift-live-test-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let root = fs::canonicalize(&base).unwrap();
        let a = root.join("a");
        let deep = a.join("x");
        let b = root.join("b");
        fs::create_dir_all(&deep).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("direct"), [2; 17]).unwrap();
        let idx = FolderIndex::default();
        let db = base.with_extension("db");
        idx.enable_spilled(sift_store::folder_db::FolderDb::open(&db).unwrap());
        let links = LinkOwners::default();
        let (_watch, rx) = FsWatcherHandle::watch(root.clone()).unwrap();
        for p in [&deep, &a, &b, &root] {
            refresh(&idx, p, &links);
        }
        // Confirm delivery through the same deep directory before starting
        // the clock. A fixed sleep can race platform watcher registration.
        let marker = deep.join("ready");
        let ready = Instant::now();
        loop {
            fs::write(&marker, [1]).unwrap();
            match rx.recv_timeout(Duration::from_millis(150)) {
                Ok(FsEvent::Created(p) | FsEvent::Changed(p)) if p == marker => break,
                other => assert!(
                    ready.elapsed() < Duration::from_secs(5),
                    "watcher not ready: {other:?}"
                ),
            }
        }
        fs::remove_file(marker).unwrap();
        let mut timings = vec![];
        let f = deep.join("file");
        let g = b.join("moved");
        let soak = std::env::var("SIFT_SOAK_SECS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let start_run = Instant::now();
        let mut rounds = 0;
        while rounds < 4 || start_run.elapsed().as_secs() < soak {
            rounds += 1;
            for op in 0..6 {
                let wall = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis();
                let start = Instant::now();
                match op {
                    0 => fs::write(&f, [1; 128]).unwrap(),
                    1 => fs::write(&f, [2; 8192]).unwrap(),
                    2 => fs::write(&f, []).unwrap(),
                    3 => {
                        fs::write(deep.join("tmp"), [3; 12288]).unwrap();
                        fs::rename(deep.join("tmp"), &f).unwrap();
                    }
                    4 => fs::rename(&f, &g).unwrap(),
                    _ => fs::remove_file(&g).unwrap(),
                }
                let mut received = vec![];
                loop {
                    std::thread::sleep(Duration::from_millis(160));
                    let mut parents = HashSet::new();
                    for ev in rx.try_iter() {
                        received.push((start.elapsed(), ev.clone()));
                        match ev {
                            FsEvent::Changed(p) | FsEvent::Deleted(p) | FsEvent::Created(p) => {
                                parents.insert(p.parent().unwrap().to_owned());
                            }
                            _ => panic!("lost notification"),
                        }
                    }
                    if !parents.is_empty() {
                        let updates = parents
                            .into_iter()
                            .filter(|d| d.starts_with(&root))
                            .map(|dir| {
                                let path = dir.to_string_lossy().into_owned();
                                let rows = read_entries(&path, &links)
                                    .unwrap()
                                    .entries
                                    .into_iter()
                                    .map(FolderEntry::from)
                                    .collect();
                                (path, rows)
                            })
                            .collect();
                        idx.reconcile_live(idx.live_revision(), updates, &[])
                            .unwrap();
                        fn check(idx: &FolderIndex, p: &Path) -> (u64, bool) {
                            let mut sum = 0;
                            let mut ok = true;
                            let listing = idx.list(p.to_str().unwrap());
                            let mut count = 0;
                            for f in fs::read_dir(p).unwrap() {
                                let f = f.unwrap();
                                count += 1;
                                let m = f.metadata().unwrap();
                                let path = f.path();
                                if m.is_dir() {
                                    let (n, good) = check(idx, &path);
                                    sum += n;
                                    ok &= good;
                                } else {
                                    sum += m.blocks() * 512;
                                    ok &= listing.entries.iter().any(|e| {
                                        e.path == path.to_string_lossy()
                                            && e.size == m.blocks() * 512
                                    });
                                }
                            }
                            (
                                sum,
                                ok && listing.entries.len() == count
                                    && idx.size(p.to_str().unwrap()).size == Some(sum),
                            )
                        }
                        if check(&idx, &root).1 {
                            break;
                        }
                    }
                    assert!(
                        start.elapsed() < Duration::from_secs(3),
                        "op={op} events={received:?}"
                    );
                }
                timings.push(start.elapsed().as_micros());
                let paths = [&root, &a, &deep, &b].map(|p| p.to_string_lossy().into_owned());
                let listings = paths.iter().map(|p| idx.list(p)).collect::<Vec<_>>();
                println!(
                    "FRAME {}",
                    serde_json::json!({"epoch":1,"analysisStale":true,"wall":wall,"op":op,"revision":timings.len(),"storeRevision":idx.live_revision(),"stale":false,"rejected":[],"sizes":idx.sizes_batch(&paths),"listings":listings,"us":timings.last()})
                );
            }
        }
        timings.sort();
        println!(
            "{} mutations to verified Store in {:?} (us) {timings:?}",
            timings.len(),
            start_run.elapsed()
        );
        drop(idx);
        let _ = fs::remove_file(db);
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "isolated cold-start comparison"]
    fn cold_browse_cost() {
        let base = std::env::temp_dir().join(format!("sift-cost-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let base = fs::canonicalize(base).unwrap();
        for sample in 0..9 {
            let root = base.join(sample.to_string());
            let key = root.to_str().unwrap();
            let leaf = root.join("a/b/c");
            fs::create_dir_all(&leaf).unwrap();
            fs::write(root.join("file"), vec![7; 4096]).unwrap();
            fs::write(leaf.join("file"), vec![3; 4096]).unwrap();
            let db = base.join(format!("db-{sample}"));
            {
                let idx = FolderIndex::default();
                idx.enable_spilled(sift_store::folder_db::FolderDb::open(&db).unwrap());
                let mut signatures = std::collections::HashMap::new();
                let rows = leaf
                    .ancestors()
                    .take(4)
                    .map(|p| {
                        let l = read_entries(p.to_str().unwrap(), &LinkOwners::default()).unwrap();
                        signatures.insert(l.path.clone(), l.signature);
                        (
                            l.path,
                            l.entries.into_iter().map(FolderEntry::from).collect(),
                        )
                    })
                    .collect();
                idx.reconcile_observed(idx.live_revision(), rows, &[], signatures)
                    .unwrap();
            }
            fs::write(leaf.join("file"), vec![4; 16384]).unwrap();
            let start = Instant::now();
            let idx = FolderIndex::default();
            idx.enable_spilled(sift_store::folder_db::FolderDb::open(&db).unwrap());
            let opened = start.elapsed().as_micros();
            let state = FsWatcherState::default();
            let manager = ScanManager::default();
            let active = Arc::new(AtomicBool::new(true));
            *state.root.lock().unwrap() = Some(root.clone());
            *state.focus.lock().unwrap() = Some(root.clone());
            state.request_audit();
            *state.cold.lock().unwrap() = Some((root.clone(), 1));
            let run = watch_job(root.clone(), 0, active.clone());
            assert_eq!(idx.list(key).entries.len(), 2);
            assert_eq!(idx.size(key).size, Some(8192));
            let listed = start.elapsed().as_micros();
            crate::explorer::READS.store(0, Ordering::Relaxed);
            crate::explorer::ROWS.store(0, Ordering::Relaxed);
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                let _stop = Stop(active.clone());
                scope.spawn(|| {
                    run(
                        &manager,
                        &state,
                        &FetchQueue::default(),
                        &idx,
                        None,
                        &|name, p| {
                            if name == "fs://revision" && p["stale"] == false {
                                let _ = tx.send(());
                            }
                        },
                    )
                });
                rx.recv_timeout(Duration::from_secs(3)).unwrap();
                println!(
                    "cost {sample} {opened} {listed} {} {} {} {}",
                    start.elapsed().as_micros(),
                    crate::explorer::READS.load(Ordering::Relaxed),
                    crate::explorer::ROWS.load(Ordering::Relaxed),
                    idx.size(key).size.unwrap()
                );
            });
        }
        fs::remove_dir_all(base).unwrap();
    }

    // Watch the persisted tree like a freshly launched process. No platform
    // notifications from fixture mutations can arrive after this point.
    #[cfg(unix)]
    fn verify_cold(root: &Path, idx: &FolderIndex, repeat: bool) -> serde_json::Value {
        let state = FsWatcherState::default();
        let manager = ScanManager::default();
        let active = Arc::new(AtomicBool::new(true));
        let run = watch_job(root.to_owned(), 0, active.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        *state.focus.lock().unwrap() = Some(root.to_owned());
        *state.cold.lock().unwrap() = Some((root.to_owned(), 1));
        state.request_audit();
        std::thread::scope(|scope| {
            let _stop = Stop(active.clone());
            scope.spawn(|| {
                run(
                    &manager,
                    &state,
                    &FetchQueue::default(),
                    idx,
                    None,
                    &|name, p| {
                        if name == "fs://revision" && !p["verification"].is_null() {
                            let _ = tx.send(p);
                        }
                    },
                )
            });
            let first = rx.recv_timeout(Duration::from_secs(4)).unwrap();
            assert_eq!(first["verification"]["ticket"], 1);
            if repeat {
                let rev = idx.live_revision();
                *state.cold.lock().unwrap() = Some((root.to_owned(), 2));
                let second = rx.recv_timeout(Duration::from_secs(4)).unwrap();
                assert_eq!(second["verification"]["ticket"], 2);
                assert_eq!(second["verification"]["complete"], true);
                assert_eq!(
                    idx.live_revision(),
                    rev,
                    "unchanged focus must not rewrite the tree"
                );
            }
            first
        })
    }

    #[cfg(unix)]
    #[test]
    fn offline_reopen_reconciles_all_ancestors_and_real_branches() {
        use std::os::unix::fs::MetadataExt;
        let base = std::env::temp_dir().join(format!("sift-reopen-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let base = fs::canonicalize(base).unwrap();
        for (old, new) in [(24, 36), (28, 40), (60, 72)] {
            let root = base.join(format!("Live-{old}"));
            let db = base.join(format!("db-{old}"));
            let open = || {
                let idx = FolderIndex::default();
                idx.enable_spilled(sift_store::folder_db::FolderDb::open(&db).unwrap());
                idx
            };
            let leaf = |branch: &str| root.join(branch).join("二/三");
            let write = |p: PathBuf, k: usize| {
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, vec![7; k * 1024]).unwrap();
                assert_eq!(fs::metadata(p).unwrap().blocks() * 512, k as u64 * 1024);
            };
            write(leaf("grow").join("a"), 4);
            if old == 60 {
                write(root.join("base"), 32);
                write(leaf("delete").join("x"), 8);
                write(leaf("from").join("move"), 16);
                for name in ["add", "to"] {
                    fs::create_dir_all(leaf(name)).unwrap();
                }
            } else {
                write(root.join("base"), old - 4);
            }
            let key = root.to_str().unwrap();
            {
                let idx = open();
                scan_fixture(&idx, &root);
                assert_eq!(idx.size(key).size, Some(old as u64 * 1024));
            }
            write(leaf("grow").join("a"), 16);
            if old == 60 {
                fs::remove_file(leaf("delete").join("x")).unwrap();
                fs::rename(leaf("from").join("move"), leaf("to").join("move")).unwrap();
                write(leaf("add").join("new/f"), 8);
            }
            let idx = open();
            assert_eq!(idx.size(key).size, Some(old as u64 * 1024));
            let event = verify_cold(&root, &idx, true);
            assert_eq!(event["verification"]["complete"], true);
            assert_eq!(idx.size(key).size, Some(new * 1024));
            assert!(idx.size(key).exact);
            for (name, total) in [
                ("grow", 16),
                ("delete", 0),
                ("from", 0),
                ("to", 16),
                ("add", 8),
            ] {
                if old != 60 && name != "grow" {
                    continue;
                }
                for p in leaf(name).ancestors().take(3) {
                    assert_eq!(
                        idx.size(p.to_str().unwrap()).size,
                        Some(total * 1024),
                        "{}",
                        p.display()
                    );
                }
            }
            drop(idx);
            assert_eq!(open().size(key).size, Some(new * 1024));
            println!("offline {old} -> {new} KiB, all ancestors and reopen OK");
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn scoped_permissions_recover_independently() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("sift-perm-{}", std::process::id()));
        let root = base.join("Denied");
        let paths = [root.join("restricted"), root.join("second")];
        for (i, p) in paths.iter().enumerate() {
            fs::create_dir_all(p).unwrap();
            fs::write(p.join("file"), vec![7; 8192 + i * 4096]).unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(fs::read_dir(p).is_err());
        }
        fs::write(root.join("file"), vec![7; 4096]).unwrap();
        let idx = FolderIndex::default();
        idx.enable_spilled(sift_store::folder_db::FolderDb::open(base.join("db")).unwrap());
        let state = FsWatcherState::default();
        idx.reject(base.join("DeniedElsewhere").to_str().unwrap());
        for (i, bytes) in [4096, 12288, 24576].into_iter().enumerate() {
            if i > 0 {
                fs::set_permissions(&paths[i - 1], fs::Permissions::from_mode(0o700)).unwrap();
            }
            verify_cold(&root, &idx, false);
            let s = state.observe_scope(&idx, &root, 1).unwrap();
            assert_eq!(s.bytes, Some(bytes));
            assert_eq!(s.exact, i == 2);
            assert_eq!(s.rejected.len(), 2 - i);
            if i == 1 {
                assert_eq!(s.rejected[0], paths[1].to_str().unwrap());
            }
            println!(
                "permission {bytes} bytes, exact={}, remaining={}",
                s.exact,
                s.rejected.len()
            );
        }
        drop(idx);
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cold_budget_does_not_publish_a_truncated_listing() {
        let base = std::env::temp_dir().join(format!("sift-bound-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        for i in 0..4100 {
            fs::write(base.join(i.to_string()), []).unwrap();
        }
        let idx = FolderIndex::default();
        let event = verify_cold(&base, &idx, false);
        assert_eq!(event["verification"]["complete"], false);
        assert_eq!(
            idx.list(base.to_str().unwrap()).state,
            ListingState::Missing
        );
        assert!(event["rejected"].as_array().unwrap().is_empty());
        fs::remove_dir_all(&base).unwrap();
        for i in 0..150 {
            fs::create_dir_all(base.join(i.to_string())).unwrap();
        }
        let event = verify_cold(&base, &idx, false);
        assert_eq!(event["verification"]["complete"], false);
        assert!(event["listingChanged"].as_array().unwrap().len() <= 128);
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn epoch_zero_periodic_audit_skips_unchanged_unverified_listing() {
        let tmp = std::env::temp_dir().join(format!("sift-quiet-zero-{}", std::process::id()));
        let root = tmp.join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub").join("f"), [1; 4096]).unwrap();
        let root_key = root.to_string_lossy().into_owned();
        let listing = read_entries(&root_key, &LinkOwners::default()).unwrap();
        let signature = listing.signature;
        let rows: Vec<FolderEntry> = listing.entries.into_iter().map(FolderEntry::from).collect();
        let idx = FolderIndex::default();
        idx.enable_spilled(sift_store::folder_db::FolderDb::open(tmp.join("db")).unwrap());
        idx.reconcile_observed(
            0,
            vec![(root_key.clone(), rows)],
            &[],
            HashMap::from([(root_key.clone(), signature)]),
        )
        .unwrap();
        // The child has no measured size yet, so the parent is unverified and
        // has no stored signature — the real epoch-zero dev state.
        assert!(idx.size(&root_key).size.is_some());
        assert!(!idx.size(&root_key).verified);
        assert_eq!(idx.signature(&root_key), None);
        let revision = idx.live_revision();

        let state = FsWatcherState::default();
        state.no_pace.store(true, Ordering::Release);
        state.audit_after_ms.store(1, Ordering::Release);
        let manager = ScanManager::default();
        let active = Arc::new(AtomicBool::new(true));
        *state.root.lock().unwrap() = Some(root.clone());
        *state.focus.lock().unwrap() = Some(root.clone());
        let run = watch_job(root.clone(), 0, active.clone());
        let events = Mutex::new(Vec::<String>::new());
        std::thread::scope(|scope| {
            let _stop = Stop(active.clone());
            let handle = scope.spawn(|| {
                run(
                    &manager,
                    &state,
                    &FetchQueue::default(),
                    &idx,
                    None,
                    &|name, _| events.lock().unwrap().push(name.to_string()),
                )
            });
            let until = Instant::now() + Duration::from_secs(5);
            while state.passes.load(Ordering::Acquire) < 2 {
                assert!(Instant::now() < until, "timer polls did not settle");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(
                idx.live_revision(),
                revision,
                "unchanged epoch-zero audits must not rewrite the tree"
            );
            assert!(events.lock().unwrap().is_empty());

            // A real change is still reconciled and published live.
            fs::write(root.join("new.bin"), [7; 4096]).unwrap();
            let until = Instant::now() + Duration::from_secs(5);
            while idx.live_revision() == revision
                || !events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|name| name == "fs://revision")
                || !idx
                    .list(&root_key)
                    .entries
                    .iter()
                    .any(|entry| entry.name == "new.bin")
            {
                assert!(Instant::now() < until, "live change was not reconciled");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(idx.changed_within(&root));
            assert!(idx.overlaps_change(&root));
            active.store(false, Ordering::Release);
            handle.join().unwrap();
        });
        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn cold_replaced_focus_never_publishes_the_old_ticket() {
        let root = std::env::temp_dir().join(format!("sift-tickets-{}", std::process::id()));
        let next = root.join("next");
        fs::create_dir_all(&next).unwrap();
        fs::write(root.join("old"), [1; 4096]).unwrap();
        fs::write(next.join("file"), [1; 8192]).unwrap();
        let state = FsWatcherState::default();
        *state.focus.lock().unwrap() = Some(root.clone());
        *state.cold.lock().unwrap() = Some((root.clone(), 1));
        let live = Arc::new(AtomicBool::new(true));
        let idx = FolderIndex::default();
        let run = watch_job(root.clone(), 0, live.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let _stop = Stop(live.clone());
            scope.spawn(|| {
                run(
                    &ScanManager::default(),
                    &state,
                    &FetchQueue::default(),
                    &idx,
                    None,
                    &|name, p| {
                        if name == "fs://stale" {
                            *state.focus.lock().unwrap() = Some(next.clone());
                            *state.cold.lock().unwrap() = Some((next.clone(), 2));
                        } else if name == "fs://revision" {
                            let _ = tx.send(p);
                        }
                    },
                )
            });
            let event = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(event["verification"]["ticket"], 2);
            assert_eq!(event["listingChanged"], serde_json::json!([next]));
            assert!(idx.list(root.to_str().unwrap()).entries.is_empty());
            assert_eq!(idx.size(next.to_str().unwrap()).size, Some(8192));
        });
        fs::remove_dir_all(root).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn watchdog_period_makes_progress_without_restarting_or_pinning_audit() {
        let tmp = std::env::temp_dir().join(format!("sift-watchdog-{}", std::process::id()));
        let root = tmp.join("tree");
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        let mut leaf = root.clone();
        for i in 0..12 {
            let parent = root.join(format!("d{i:02}"));
            fs::create_dir(&parent).unwrap();
            for j in 0..8 {
                let child = parent.join(format!("c{j:02}"));
                fs::create_dir(&child).unwrap();
                if i == 0 && j == 0 {
                    leaf = child;
                }
            }
        }
        let idx = FolderIndex::default();
        idx.enable_spilled(sift_store::folder_db::FolderDb::open(tmp.join("idx.sqlite")).unwrap());
        scan_fixture(&idx, &root);
        let manager = ScanManager::default();
        manager.simulate_scan(7, false);
        let state = FsWatcherState::default();
        let active = Arc::new(AtomicBool::new(true));
        *state.root.lock().unwrap() = Some(root.clone());
        *state.focus.lock().unwrap() = Some(root.clone());
        // The test hook makes the periodic timer due almost immediately, so
        // the old implementation would set `again` during the pass and restart
        // it back-to-back forever.
        state.audit_after_ms.store(1, Ordering::Release);
        let run = watch_job(root.clone(), 7, active.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        let stale_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stale_count2 = stale_count.clone();
        std::thread::scope(|scope| {
            let _stop = Stop(active.clone());
            scope.spawn(|| {
                run(
                    &manager,
                    &state,
                    &FetchQueue::default(),
                    &idx,
                    None,
                    &|name, p| {
                        if name == "fs://stale" {
                            stale_count2.fetch_add(1, Ordering::Release);
                        }
                        if name == "fs://revision" && p["stale"] == false {
                            let _ = tx.send(());
                        }
                    },
                )
            });
            state.request_audit();
            rx.recv_timeout(Duration::from_secs(15))
                .expect("explicit audit pass should finish");
            let passes = state.passes.load(Ordering::Acquire);
            let stale_before = stale_count.load(Ordering::Acquire);
            std::thread::sleep(Duration::from_millis(1200));
            assert_eq!(
                state.passes.load(Ordering::Acquire),
                passes,
                "a periodic tick must not restart a full audit pass"
            );
            assert_eq!(
                stale_count.load(Ordering::Acquire),
                stale_before,
                "the periodic watchdog must not keep emitting fs://stale"
            );

            // The incremental watchdog still catches a missed deep change
            // without an explicit audit request.
            let file = leaf.join("new.bin");
            fs::write(&file, [7u8; 4096]).unwrap();
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                if idx.size(leaf.to_str().unwrap()).size == Some(4096)
                    && idx
                        .list(leaf.to_str().unwrap())
                        .entries
                        .iter()
                        .any(|entry| entry.name == "new.bin")
                    && idx.overlaps_change(&leaf)
                {
                    // A periodic watchdog hit must still feed live-change
                    // safety (#333): the changed listing blocks overlapping
                    // cleanup and unattended work without failing a reviewed
                    // batch for unrelated paths.
                    assert!(idx.analysis_blocked());
                    assert!(!idx.review_blocked());
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            panic!("watchdog did not verify the changed leaf in time");
        });
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn watchdog_traversal_is_bounded_fair_and_covers_deep_tree() {
        use std::collections::{HashMap, HashSet};
        let root = PathBuf::from("/watchdog-small");
        let mut tree: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        let mut all = HashSet::new();
        all.insert(root.clone());
        let mut top = Vec::new();
        for i in 0..100 {
            let child = root.join(format!("c{i:03}"));
            all.insert(child.clone());
            top.push(child.clone());
            let kids = (0..3)
                .map(|j| {
                    let grandchild = child.join(format!("g{j}"));
                    all.insert(grandchild.clone());
                    tree.insert(grandchild.clone(), Vec::new());
                    grandchild
                })
                .collect();
            tree.insert(child.clone(), kids);
        }
        // A deep branch on top of the wide frontier.
        let mut deep = top[0].join("g0");
        for i in 0..30 {
            let next = deep.join(format!("d{i}"));
            all.insert(next.clone());
            tree.insert(deep.clone(), vec![next.clone()]);
            deep = next;
        }
        tree.insert(deep.clone(), Vec::new());
        tree.insert(root.clone(), top);

        let cap = 7usize;
        let mut watchdog = WatchdogTraversal::new(cap);
        let mut children_of = |p: &Path| tree.get(p).cloned().unwrap_or_default();
        let mut seen = HashSet::new();
        for cycle in 0..2 {
            let mut visited = HashSet::new();
            let mut max_buffered = 0usize;
            let mut steps = 0usize;
            watchdog.arm(root.clone());
            while let Some(dir) = watchdog.next(&mut children_of) {
                steps += 1;
                assert!(steps <= all.len() + 1, "cycle {cycle} did not terminate");
                assert!(all.contains(&dir), "unexpected directory {dir:?}");
                assert!(
                    watchdog.buffered_len() <= cap,
                    "queue exceeded cap: {} > {cap}",
                    watchdog.buffered_len()
                );
                max_buffered = max_buffered.max(watchdog.buffered_len());
                visited.insert(dir);
            }
            assert_eq!(
                visited.len(),
                all.len(),
                "cycle {cycle} skipped directories"
            );
            assert_eq!(visited, all, "cycle {cycle} must cover every directory");
            assert!(max_buffered <= cap);
            seen.extend(visited);
        }
        assert_eq!(seen, all);
        assert!(watchdog.is_empty(), "a completed cycle leaves no backlog");
    }

    #[test]
    fn watchdog_traversal_covers_70000_child_frontier_without_skipping_grandchildren() {
        use std::collections::HashSet;
        let root = PathBuf::from("/watchdog-wide");
        let cap = WATCHDOG_QUEUE_CAP;
        let children = 70_000usize;
        let mut root_calls = 0usize;
        let mut list = |p: &Path| -> Vec<PathBuf> {
            let s = p.to_str().unwrap();
            if s == root.to_str().unwrap() {
                root_calls += 1;
                (0..children)
                    .map(|i| root.join(format!("c{i:05}")))
                    .collect()
            } else if !s.ends_with("/g") {
                vec![PathBuf::from(format!("{s}/g"))]
            } else {
                Vec::new()
            }
        };
        let mut watchdog = WatchdogTraversal::new(cap);
        watchdog.arm(root.clone());
        let mut visited = HashSet::new();
        let mut max_buffered = 0usize;
        let mut grandchild_visits = 0usize;
        let mut steps = 0usize;
        while let Some(dir) = watchdog.next(&mut list) {
            steps += 1;
            assert!(
                steps <= 1 + children * 2 + 1,
                "traversal did not terminate after {steps} steps"
            );
            assert!(
                watchdog.buffered_len() <= cap,
                "queue exceeded cap: {} > {cap}",
                watchdog.buffered_len()
            );
            max_buffered = max_buffered.max(watchdog.buffered_len());
            if dir.to_string_lossy().ends_with("/g") {
                grandchild_visits += 1;
            }
            visited.insert(dir);
        }
        assert!(
            root_calls >= 2,
            "wide directory must be resumed from its cursor, not dropped"
        );
        assert!(max_buffered <= cap);
        assert_eq!(
            visited.len(),
            1 + children * 2,
            "all directories and grandchildren must be visited"
        );
        assert_eq!(grandchild_visits, children, "no grandchild may be skipped");
        assert!(visited.contains(&root.join(format!("c{:05}/g", children - 1))));
        assert!(watchdog.is_empty());
    }

    #[test]
    fn scope_payload_stays_bounded_with_many_rejected_paths() {
        let root = PathBuf::from("/Synthetic/Memory332");
        let idx = FolderIndex::default();
        let mut paths = Vec::new();
        for i in 0..5000 {
            let path = root
                .join(format!("transient/nested/directory-{i:05}"))
                .to_string_lossy()
                .into_owned();
            idx.reject(&path);
            paths.push(path);
        }
        let state = FsWatcherState::default();
        let scope = state.observe_scope(&idx, &root, 7).unwrap();
        let payload = serde_json::json!({
            "epoch": 7,
            "scope": scope,
            "listingChanged": [],
            "sizes": [],
            "rejected": [],
            "stale": false,
        });
        let bytes = serde_json::to_vec(&payload).unwrap().len();
        assert!(
            bytes < 16_384,
            "scope payload must stay below WebKit's shared-memory threshold, got {bytes}"
        );
        let scope = payload["scope"].clone();
        assert_eq!(scope["rejectedCount"], 5000);
        assert_eq!(scope["rejectedTruncated"], true);
        assert!(scope["rejected"].as_array().unwrap().len() <= 64);
        let digest = scope["rejectedDigest"].as_str().unwrap().to_string();

        idx.reject(&root.join("transient/another").to_string_lossy());
        let scope2 = state.observe_scope(&idx, &root, 7).unwrap();
        let payload2 = serde_json::json!({ "scope": scope2 });
        assert_ne!(
            payload2["scope"]["rejectedDigest"].as_str().unwrap(),
            digest,
            "adding a rejected path must change the digest"
        );
        assert!(idx.has_rejected_under(&root));
        assert_eq!(idx.rejected_summary_under(&root).count, 5001);
        assert_eq!(idx.rejected_under(&root).len(), 5001);
    }

    #[test]
    fn scope_payload_stays_bounded_with_escaped_control_paths() {
        let root = PathBuf::from("/Synthetic/Memory332");
        let idx = FolderIndex::default();
        for i in 0..5000 {
            idx.reject(
                &root
                    .join(format!("{}\"\\-{i:05}", "\u{1}".repeat(60)))
                    .to_string_lossy(),
            );
        }
        let state = FsWatcherState::default();
        let scope = state.observe_scope(&idx, &root, 7).unwrap();
        let payload = serde_json::json!({
            "epoch": 7,
            "scope": scope,
            "listingChanged": [],
            "sizes": [],
            "rejected": [],
            "stale": false,
        });
        let bytes = serde_json::to_vec(&payload).unwrap().len();
        assert!(
            bytes < 16_384,
            "escaped scope payload must stay below WebKit's threshold, got {bytes}"
        );
        let scope = payload["scope"].clone();
        assert_eq!(scope["rejectedCount"], 5000);
        assert_eq!(scope["rejectedTruncated"], true);
        assert!(scope["rejected"].as_array().unwrap().len() <= 64);
    }

    #[cfg(unix)]
    #[test]
    fn wide_observation_matches_listing_and_never_caches_a_prefix() {
        let tmp = std::env::temp_dir().join(format!("sift-wide-{}", std::process::id()));
        let dir = tmp.join("tree");
        fs::create_dir_all(dir.join("child")).unwrap();
        let dir = dir.canonicalize().unwrap();
        let path = dir.to_str().unwrap();
        for i in 0..WATCH_PAGE + 5 {
            fs::write(dir.join(i.to_string()), [1; 3]).unwrap();
        }
        fs::hard_link(dir.join("0"), dir.join("hard")).unwrap();
        std::os::unix::fs::symlink("child", dir.join("sym")).unwrap();
        let manager = ScanManager::default();
        manager.simulate_scan(7, false);
        let links = manager.links();
        let full = read_entries(path, &links).unwrap();
        let active = Arc::new(AtomicBool::new(true));
        let wide = observe_wide(&dir, &links, &active, &mut BackgroundPace::new(), || {})
            .unwrap()
            .unwrap();
        assert_eq!(wide.signature, full.signature);
        assert_eq!(
            wide.direct,
            full.entries.iter().map(|e| e.size).sum::<u64>()
        );
        assert_eq!(wide.rows.len(), 1);
        assert_eq!(wide.rows[0].name, "child");
        assert!(observe_wide(
            &dir,
            &links,
            &AtomicBool::new(false),
            &mut BackgroundPace::new(),
            || {}
        )
        .unwrap()
        .is_none());

        let idx = FolderIndex::default();
        idx.enable_spilled(sift_store::folder_db::FolderDb::open(tmp.join("db")).unwrap());
        idx.reconcile_live(idx.live_revision(), vec![(path.into(), vec![])], &[])
            .unwrap();
        assert_ne!(idx.list(path).state, ListingState::Missing);
        let state = FsWatcherState::default();
        *state.root.lock().unwrap() = Some(dir.clone());
        state.mute.store(true, Ordering::Release);
        for _ in 0..10_000 {
            assert!(state.deleted(&dir.join("old")));
        }
        assert_eq!(state.dirty.lock().unwrap().len(), 1);
        let run = watch_job(dir.clone(), 7, active.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let _stop = Stop(active.clone());
            scope.spawn(|| {
                run(
                    &manager,
                    &state,
                    &FetchQueue::default(),
                    &idx,
                    None,
                    &|name, payload| {
                        if name == "fs://revision" && payload["stale"] == false {
                            let _ = tx.send(());
                        }
                    },
                )
            });
            rx.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(idx.size(path).size, Some(wide.direct));
            assert_eq!(idx.list(path).state, ListingState::Missing);
            assert_eq!(idx.children(path).len(), 1);
        });
        fs::remove_dir_all(tmp).unwrap();
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "100k temporary files, compare with SIFT_BENCH_FULL=1"]
    fn wide_file_cost() {
        let dir = std::env::temp_dir().join(format!("sift-wide-cost-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        for i in 0..100_000 {
            fs::File::create(dir.join(format!("synthetic-log-{i:08}.txt"))).unwrap();
        }
        let sentinel = dir.join("synthetic-log-00000000.txt");
        fs::write(&sentinel, [3; 4096]).unwrap();
        let expected = crate::explorer::size_of(&sentinel, &fs::metadata(&sentinel).unwrap());
        let links = LinkOwners::default();
        eprintln!("fixture ready");
        let start = Instant::now();
        if std::env::var_os("SIFT_BENCH_FULL").is_some() {
            let full = read_entries(dir.to_str().unwrap(), &links).unwrap();
            eprintln!("full {:?} retained={}", start.elapsed(), full.entries.len());
            assert_eq!(full.entries.len(), 100_000);
            assert_eq!(full.entries.iter().map(|e| e.size).sum::<u64>(), expected);
        } else {
            let mut pace = BackgroundPace::new();
            let mut pending = Pending::default();
            let mut drains = 0;
            let result = observe_wide(&dir, &links, &AtomicBool::new(true), &mut pace, || {
                drains += 1;
                ingest_fs_event(
                    &mut pending,
                    &mut false,
                    &mut false,
                    FsEvent::Changed(dir.join("synthetic-log-00000000.txt")),
                    &dir,
                    None,
                    None,
                    &mut false,
                );
            })
            .unwrap()
            .unwrap();
            eprintln!(
                "stream {:?} retained={}",
                start.elapsed(),
                result.rows.len()
            );
            assert!(result.rows.is_empty());
            assert_eq!(result.direct, expected);
            eprintln!("drains={drains}, pending={}", pending.len());
            assert!(drains > 1);
            assert_eq!(pending.take_shallowest(64), [dir.clone()]);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pending_coalesces_bursts_and_preserves_fifo_across_focus_and_retries() {
        let mut pending = Pending::default();
        let a = PathBuf::from("a");
        let b = PathBuf::from("b");
        let focus = PathBuf::from("x/y");
        pending.extend([a.clone(), b.clone(), focus.clone()]);
        for _ in 0..4096 {
            pending.insert(PathBuf::from("a/./"));
        }
        assert_eq!(pending.len(), 3);
        assert_eq!(pending.take(&focus), Some(focus.clone()));
        assert_eq!(pending.take(&focus), None);
        assert_eq!(pending.take_shallowest(1), [a.clone()]);
        pending.insert(a.clone());
        assert_eq!(pending.take_shallowest(64), [b, a]);
        assert!(pending.is_empty());
        pending.insert(focus);
        pending.clear();
        assert!(pending.is_empty());
        assert!(pending.take_shallowest(64).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn owner_check_follows_live_batch_and_cold_focus() {
        let root = std::env::temp_dir().join(format!("sift-owner-batch-{}", std::process::id()));
        let mut pending = Pending::default();
        pending.extend((0..PENDING_WORK_LIMIT).map(|i| root.join(i.to_string())));
        let last = root.join("last");
        let focus = root.join("nested/focus");
        pending.extend([last.clone(), focus.clone()]);
        let links = LinkOwners::default();
        links.record_many([(sift_core::FileId::new(1, 1), last.join("gone"))]);

        assert_eq!(pending.live_batch(Some(&focus), true), [focus]);
        let first = pending.live_batch(None, false);
        assert_eq!(first.len(), PENDING_WORK_LIMIT);
        assert!(!links.lost_owner(&first));
        let tail = pending.live_batch(None, false);
        assert_eq!(tail, [last]);
        assert!(links.lost_owner(&tail));
        assert!(!links.lost_owner(&tail));
    }

    #[test]
    #[ignore = "synthetic debug timing, run with --nocapture"]
    fn pending_batch_cost() {
        let root = std::env::temp_dir().join("sift-synthetic-backlog");
        let links = LinkOwners::default();
        links.record_many([(sift_core::FileId::new(1, 1), root.join("elsewhere/link"))]);
        for count in [4096, 100_000] {
            let mut pending = Pending::default();
            for i in 0..count {
                pending.insert(root.join(format!("nested/path/to/directory/{i}")));
            }
            let mut times = Vec::new();
            for _ in 0..21 {
                let start = Instant::now();
                let batch = pending.live_batch(None, false);
                assert!(!links.lost_owner(&batch));
                times.push(start.elapsed());
                assert_eq!(batch.len(), PENDING_WORK_LIMIT);
                pending.extend(batch);
                assert_eq!(pending.len(), count);
            }
            times.sort();
            eprintln!("pending={count} median={:?} p95={:?}", times[10], times[19]);
        }
    }

    #[test]
    #[ignore = "measure idle process CPU with time"]
    fn watcher_idle_cost() {
        let root = std::env::temp_dir().join(format!("sift-idle-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let manager = ScanManager::default();
        manager.simulate_scan(7, false);
        let state = FsWatcherState::default();
        let active = Arc::new(AtomicBool::new(true));
        let run = watch_job(root.clone(), 7, active.clone());
        let start = Instant::now();
        std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                run(
                    &manager,
                    &state,
                    &FetchQueue::default(),
                    &FolderIndex::default(),
                    None,
                    &|event, _| {
                        eprintln!("{event} at {:?}", start.elapsed());
                        // FSEvents can deliver creation of the fixture itself.
                        assert!(start.elapsed() < Duration::from_secs(1));
                    },
                )
            });
            std::thread::sleep(Duration::from_secs(5));
            assert!(!handle.is_finished());
            active.store(false, Ordering::Release);
        });
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn pending_cap_defers_one_audit_instead_of_repeating_stale() {
        let base =
            std::env::temp_dir().join(format!("sift-watcher-cap-missing-{}", std::process::id()));
        let root = base.join("root");
        let outside = base.join("outside");
        let mut pending = Pending::default();
        let mut deferred = false;
        let mut stale = false;
        let mut refresh_outside = false;
        let internal = root.join("internal");
        for i in 0..PENDING_CAP {
            ingest_fs_event(
                &mut pending,
                &mut deferred,
                &mut stale,
                FsEvent::Created(root.join(format!("d{i:05}")).join("file")),
                &root,
                Some(&internal),
                Some(&outside),
                &mut refresh_outside,
            );
        }
        assert_eq!(pending.len(), PENDING_CAP);
        assert!(!deferred, "filling up to the cap must not defer yet");
        assert!(!stale);
        assert!(!refresh_outside);

        // A capped burst is dropped from the queue but still schedules one
        // deferred audit; it must not set `stale` while an explicit pass runs.
        ingest_fs_event(
            &mut pending,
            &mut deferred,
            &mut stale,
            FsEvent::Created(root.join("overflow").join("file")),
            &root,
            Some(&internal),
            Some(&outside),
            &mut refresh_outside,
        );
        assert_eq!(pending.len(), PENDING_CAP);
        assert!(deferred);
        assert!(!stale);

        assert!(!apply_deferred_audit(&mut deferred, &mut stale, true));
        assert!(deferred, "explicit pass must keep the audit deferred");
        assert!(!stale, "cap hits must not restart an explicit pass");

        assert!(apply_deferred_audit(&mut deferred, &mut stale, false));
        assert!(!deferred);
        assert!(stale);
        // The loop consumes stale when it emits the explicit request; the
        // deferred flag is cleared, so later loops do not repeat fs://stale.
        stale = false;
        assert!(!apply_deferred_audit(&mut deferred, &mut stale, false));
        assert!(!stale);

        // Internal paths are ignored even when the queue has room, outside
        // paths only refresh their shallow focus, and Rescan marks stale.
        let mut small = Pending::default();
        let mut deferred = false;
        let mut stale = false;
        let mut refresh_outside = false;
        ingest_fs_event(
            &mut small,
            &mut deferred,
            &mut stale,
            FsEvent::Created(internal.join("cache.bin")),
            &root,
            Some(&internal),
            Some(&outside),
            &mut refresh_outside,
        );
        assert!(small.is_empty());
        assert!(!deferred && !stale && !refresh_outside);
        ingest_fs_event(
            &mut small,
            &mut deferred,
            &mut stale,
            FsEvent::Changed(outside.join("child")),
            &root,
            Some(&internal),
            Some(&outside),
            &mut refresh_outside,
        );
        assert!(small.is_empty());
        assert!(refresh_outside);
        assert!(!deferred && !stale);
        ingest_fs_event(
            &mut small,
            &mut deferred,
            &mut stale,
            FsEvent::Rescan,
            &root,
            Some(&internal),
            Some(&outside),
            &mut refresh_outside,
        );
        assert!(stale);
    }

    #[test]
    fn shallowest_pending_selection_is_bounded_and_keeps_deeper_work() {
        let root = PathBuf::from("/Synthetic/Shallow");
        let mut pending = Pending::default();
        for i in 0..10 {
            pending.insert(root.join(format!("s{i}")));
        }
        for i in 0..5 {
            for j in 0..20 {
                pending.insert(root.join(format!("s{i}")).join(format!("m{j}")));
            }
        }
        for i in 0..5 {
            for j in 0..20 {
                pending.insert(
                    root.join(format!("s{i}"))
                        .join(format!("m{j}"))
                        .join("deep"),
                );
            }
        }
        let original = pending.iter().map(Path::to_owned).collect::<HashSet<_>>();
        assert_eq!(pending.len(), 210);
        let shallow_depth = pending_depth(&root.join("s0"));
        let medium_depth = pending_depth(&root.join("s0").join("m0"));
        let deep_depth = pending_depth(&root.join("s0").join("m0").join("deep"));
        assert_eq!(
            (medium_depth - shallow_depth, deep_depth - shallow_depth),
            (1, 2)
        );
        assert_eq!((shallow_depth, medium_depth, deep_depth), (4, 5, 6));

        let first = pending.take_shallowest(64);
        assert_eq!(first.len(), 64);
        assert_eq!(
            first
                .iter()
                .filter(|p| pending_depth(p) == shallow_depth)
                .count(),
            10,
            "all shallow paths must be selected first"
        );
        assert_eq!(
            first
                .iter()
                .filter(|p| pending_depth(p) == medium_depth)
                .count(),
            54,
            "remaining slots go to the next depth"
        );
        assert!(
            first.iter().all(|p| pending_depth(p) <= medium_depth),
            "deep paths must not displace shallower work"
        );
        assert_eq!(pending.len(), 210 - 64);
        assert_eq!(
            pending
                .iter()
                .filter(|p| pending_depth(p) == deep_depth)
                .count(),
            100,
            "deeper paths stay queued instead of being dropped"
        );
        assert_eq!(
            pending
                .iter()
                .filter(|p| pending_depth(p) == medium_depth)
                .count(),
            46
        );

        // Repeated bounded batches drain the queue without losing or
        // duplicating any pending directory.
        let mut seen: HashSet<PathBuf> = first.into_iter().collect();
        while !pending.is_empty() {
            let batch = pending.take_shallowest(64);
            assert!(!batch.is_empty() && batch.len() <= 64);
            for p in batch {
                assert!(seen.insert(p), "a pending path must not be returned twice");
            }
        }
        assert_eq!(seen, original);

        let mut small = Pending::default();
        small.extend([root.join("s0"), root.join("s1")]);
        assert_eq!(small.take_shallowest(0).len(), 0);
        assert_eq!(small.len(), 2);
        assert_eq!(small.take_shallowest(64).len(), 2);
        assert!(small.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn pending_depth_handles_non_utf8_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        assert_eq!(pending_depth(Path::new("/")), 1);
        assert_eq!(pending_depth(Path::new("/a/b/c")), 4);
        let raw = PathBuf::from(OsString::from_vec(b"/tmp/\xff/child".to_vec()));
        assert_eq!(pending_depth(&raw), 4);
    }

    #[cfg(unix)]
    #[test]
    fn safe_dir_rejects_traversal_and_symlinked_children() {
        let base = std::env::temp_dir().join(format!("sift-safe-dir-{}", std::process::id()));
        let root = base.join("root");
        let outside = base.join("outside");
        fs::create_dir_all(root.join("child")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        assert!(safe_dir(&root, &root));
        assert!(safe_dir(&root, &root.join("child")));
        assert!(!safe_dir(&root, &root.join("link")));
        assert!(!safe_dir(&root, &root.join("../outside")));
        assert!(!safe_dir(&root, &outside));
        let _ = fs::remove_dir_all(&base);
    }
}
