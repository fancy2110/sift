//! Tauri adapter for the shared scan engine.
//!
//! This module contains no scanning logic. It starts a [`sift_scan::ScanEngine`]
//! scan, drains the engine's events, and re-emits them through the Svelte
//! front end's batched protocol (`scan://batch`, `scan://done`).
//!
//! The scanner, the tree, the accounting and the budgets live in
//! `sift-scan` / `sift-core`; this file only knows how to be a Tauri command.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Serialize;
use sift_core::id::NodeKey;
use sift_core::SizeQuality;
use sift_core::{
    DirCloseStatus, ScanEvent, ScanId, ScanOutcome, ScanPolicy, ScanRequest, ScanTree,
};
use sift_scan::{ScanControl, ScanEngine, ScanHandle};
use sift_store::{ScanNode, SqliteScanJournal, StorePaths};

use crate::analyze::AppServices;
use tauri::{AppHandle, Manager, State};

/// Interim progress cadence, matching what the front end animates against.
const PROGRESS_INTERVAL_MS: u128 = 250;

// ---- DTOs the Svelte front end consumes ------------------------------------

/// How a directory's size was obtained. Serialized as the lowercase string
/// the Svelte store renders badges from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeStatus {
    /// Walked and (once closed) measured exactly.
    Ok,
    /// Main scan skipped it; exact calibration is pending or in progress.
    Estimated,
    /// Unreadable or explicitly skipped by the user; size is unknown.
    Denied,
    /// Parked waiting for a macOS authorization decision.
    Awaiting,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeInfo {
    pub quality: SizeQuality,
    pub id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_ms: Option<i64>,
    pub deletable: bool,
    pub pending: bool,
    pub status: NodeStatus,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressInfo {
    pub files: u64,
    pub dirs: u64,
    /// Logical bytes accounted for so far.
    pub bytes: u64,
    /// Bytes in use on the scanned volume (the percent denominator).
    pub total_bytes: u64,
    /// `0..=100`, byte-coverage based.
    pub percent: f64,
    pub rate_bytes_per_sec: f64,
    /// Directories parked pending an authorization decision.
    pub awaiting: u64,
    pub denied: u64,
    pub tracked_nodes: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SizedInfo {
    pub quality: SizeQuality,
    pub id: String,
    /// Path of the sized directory, when the pump still knows it. Lets the
    /// front end update a node by path without maintaining a path→id map.
    pub path: Option<String>,
    /// New size, or `None` for a status-only update that must not change the
    /// last size the UI already showed.
    pub size: Option<u64>,
    pub pending: bool,
    pub status: NodeStatus,
}

/// A directory is parked pending macOS authorization; the front end shows a
/// card with "grant" / "skip" actions.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionInfo {
    pub id: String,
    pub path: String,
    pub name: String,
    /// `true` — grantable via an open panel (TCC); `false` — needs an admin.
    pub tcc: bool,
}

/// One batched scan update. The pump thread coalesces a time window of
/// engine events into a single emission so millions of files never mean
/// millions of IPC round-trips.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchUpdate {
    /// Id of the scan this batch belongs to. The front end drops batches whose
    /// epoch differs from the scan it is displaying, so late events from a
    /// cancelled/replaced scan cannot repopulate a freshly reset tree.
    pub epoch: u64,
    pub discovered: Vec<NodeInfo>,
    pub sized: Vec<SizedInfo>,
    pub permissions: Vec<PermissionInfo>,
    /// Attached only on the progress cadence.
    pub progress: Option<ProgressInfo>,
}

// ---- manager state ---------------------------------------------------------

/// Owns the control handles of the running scan, plus the tree of the last one
/// so analysis commands have something to work on after the scan ends.
#[derive(Default)]
pub struct ScanManager {
    /// Separate cancellation slot only. Formal epoch, root, tree and watcher
    /// are never installed by the preview path.
    pub(crate) quick: crate::quick_view::QuickViews,
    running: AtomicBool,
    paused: AtomicBool,
    /// Latest file count reported by the running scan, for the tray tooltip.
    files: AtomicU64,
    /// Whether a tray-menu refresh thread is currently running.
    menu_refreshing: AtomicBool,
    /// Epoch of the scan the counters below describe; the pump only counts
    /// events for the current scan so a replaced scan's stragglers cannot
    /// pollute a new scan's accounting.
    current_epoch: AtomicU64,
    analysis_stale: AtomicBool,
    links: Mutex<Arc<LinkOwners>>,
    statuses: Mutex<std::collections::HashMap<String, NodeStatus>>,
    pub(crate) visible: Mutex<PathBuf>,
    completed: Mutex<Option<(u64, bool)>>,
    final_progress: Mutex<Option<ProgressInfo>>,
    failed: AtomicBool,
    snapshot_error: Mutex<Option<String>>,
    /// Directories of the current scan parked pending an authorization
    /// decision (PermissionRequested, not yet resolved). A non-zero value
    /// keeps the scan tree resident so the post-completion grant → refresh →
    /// re-analysis chain still works.
    pending_permissions: AtomicU64,
    pub control: Mutex<Option<ScanControl>>,
    last_tree: Mutex<Option<Arc<Mutex<ScanTree>>>>,
    last_root: Mutex<Option<PathBuf>>,
    sequence: Mutex<u64>,
    journal: Mutex<Option<Arc<SqliteScanJournal>>>,
    /// Serializes start attempts. Starts used to be serialized accidentally by
    /// running on the main thread; now that they run on blocking-task threads,
    /// two concurrent starts (a UI click racing a tray-menu click) could
    /// otherwise both pass the `is_running` check and replace each other.
    pub(crate) start_gate: Mutex<()>,
}

/// Track independent permission debts, including explicitly denied branches.
/// A successful grant can release only that branch's share of its ancestors.
#[derive(Default)]
struct PermissionBranches {
    by_branch: std::collections::HashMap<String, std::collections::HashSet<String>>,
    counts: std::collections::HashMap<String, usize>,
}
impl PermissionBranches {
    fn add(&mut self, branch: String, ancestor: String) {
        if self
            .by_branch
            .entry(branch)
            .or_default()
            .insert(ancestor.clone())
        {
            *self.counts.entry(ancestor).or_default() += 1;
        }
    }
    fn granted(&mut self, branch: &str) {
        if let Some(keys) = self.by_branch.remove(branch) {
            for k in keys {
                let n = self.counts.get_mut(&k).unwrap();
                *n -= 1;
                if *n == 0 {
                    self.counts.remove(&k);
                }
            }
        }
    }
    fn contains(&self, key: &str) -> bool {
        self.counts.contains_key(key)
    }
}

/// First counted directory entry owns the allocated bytes for this scan.
/// A replaced scan gets a separate ledger, even if an old job is still running.
///
/// Owners are also indexed by their immediate parent. The watcher asks
/// `lost_owner` on every batch of pending directories; scanning the entire
/// ledger there is O(all hardlinks on the volume) and pinned a debug watcher
/// core at 100% CPU on a whole-volume scan. The parent index keeps that check
/// proportional to the pending directories instead.
#[derive(Default)]
pub(crate) struct LinkOwners(Mutex<LinkOwnerState>);

#[derive(Default)]
struct LinkOwnerState {
    // A reader may replace a vanished owner before its queued parent runs.
    #[cfg(unix)]
    reassigned: bool,
    owners: std::collections::HashMap<sift_core::FileId, PathBuf>,
    by_parent: std::collections::HashMap<PathBuf, std::collections::HashSet<sift_core::FileId>>,
}

impl LinkOwnerState {
    fn insert(&mut self, id: sift_core::FileId, path: PathBuf) {
        if !id.is_usable() {
            return;
        }
        if let Some(old) = self.owners.get(&id) {
            if old == &path {
                return;
            }
            if let Some(parent) = old.parent() {
                if let Some(ids) = self.by_parent.get_mut(parent) {
                    ids.remove(&id);
                    if ids.is_empty() {
                        self.by_parent.remove(parent);
                    }
                }
            }
        }
        if let Some(parent) = path.parent() {
            self.by_parent
                .entry(parent.to_owned())
                .or_default()
                .insert(id);
        }
        self.owners.insert(id, path);
    }

    fn remove(&mut self, id: &sift_core::FileId) -> Option<PathBuf> {
        let path = self.owners.remove(id)?;
        if let Some(parent) = path.parent() {
            if let Some(ids) = self.by_parent.get_mut(parent) {
                ids.remove(id);
                if ids.is_empty() {
                    self.by_parent.remove(parent);
                }
            }
        }
        Some(path)
    }
}

impl LinkOwners {
    /// Record the owners selected by a directory listing. Unlike `counts`, the
    /// scan engine has already decided which link is the owner.
    pub(crate) fn record_many(
        &self,
        owners: impl IntoIterator<Item = (sift_core::FileId, PathBuf)>,
    ) {
        let mut links = self.0.lock().unwrap();
        for (id, path) in owners {
            links.insert(id, path);
        }
    }

    /// A survivor can be outside the notifying parent. Schedule an audit so
    /// the remaining link gets charged even if its own path received no event.
    pub(crate) fn lost_owner(&self, parents: &[PathBuf]) -> bool {
        #[cfg(unix)]
        {
            self.check_owners(parents, Self::matches_owner)
        }
        #[cfg(not(unix))]
        {
            let _ = parents;
            false
        }
    }

    #[cfg(unix)]
    fn matches_owner(id: sift_core::FileId, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(path).is_ok_and(|m| m.dev() == id.device && m.ino() == id.inode)
    }

    #[cfg(unix)]
    fn check_owners(
        &self,
        parents: &[PathBuf],
        mut valid: impl FnMut(sift_core::FileId, &Path) -> bool,
    ) -> bool {
        let mut lost = std::mem::take(&mut self.0.lock().unwrap().reassigned);
        for parent in parents {
            // Each ID has exactly one parent. Snapshot one bucket at a time
            // and never hold up size workers during filesystem calls.
            let candidates = {
                let links = self.0.lock().unwrap();
                let Some(ids) = links.by_parent.get(parent) else {
                    continue;
                };
                ids.iter()
                    .map(|&id| (id, links.owners[&id].clone()))
                    .collect::<Vec<_>>()
            };
            for (id, path) in candidates {
                if !valid(id, &path) {
                    let mut links = self.0.lock().unwrap();
                    if links.owners.get(&id) == Some(&path) {
                        links.remove(&id);
                    }
                    lost = true;
                }
            }
        }
        lost
    }

    pub fn counts(&self, id: sift_core::FileId, path: &Path) -> bool {
        if !id.is_usable() {
            return true;
        }
        let mut links = self.0.lock().unwrap();
        loop {
            let Some(owner) = links.owners.get(&id) else {
                links.insert(id, path.to_owned());
                return true;
            };
            if owner == path {
                return true;
            }
            #[cfg(not(unix))]
            return false;
            #[cfg(unix)]
            {
                let snapshot = owner.clone();
                drop(links);
                let valid = Self::matches_owner(id, &snapshot);
                links = self.0.lock().unwrap();
                if links.owners.get(&id) != Some(&snapshot) {
                    continue;
                }
                if valid {
                    return false;
                }
                links.insert(id, path.to_owned());
                links.reassigned = true;
                return true;
            }
        }
    }
}

impl ScanManager {
    #[cfg(test)]
    pub(crate) fn simulate_scan(&self, epoch: u64, running: bool) {
        let _gate = self.start_gate.lock().unwrap();
        self.current_epoch.store(epoch, Ordering::Release);
        self.running.store(running, Ordering::Release);
    }
    pub(crate) fn links(&self) -> Arc<LinkOwners> {
        self.links.lock().unwrap().clone()
    }
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Whether the running scan is currently paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    /// Latest file count reported by the running scan.
    pub fn file_count(&self) -> u64 {
        self.files.load(Ordering::SeqCst)
    }

    /// Remember a progress file count from the event pump.
    pub fn set_file_count(&self, files: u64) {
        self.files.store(files, Ordering::SeqCst);
    }

    /// Pause the scan running on this manager.
    pub fn pause_current(&self) {
        if let Some(control) = self.control.lock().unwrap().as_ref() {
            control.pause();
        }
        self.paused.store(true, Ordering::SeqCst);
    }

    /// Resume the scan running on this manager.
    pub fn resume_current(&self) {
        if let Some(control) = self.control.lock().unwrap().as_ref() {
            control.resume();
        }
        self.paused.store(false, Ordering::SeqCst);
    }

    /// Cancel the running scan.
    pub fn cancel_current(&self) {
        if let Some(control) = self.control.lock().unwrap().as_ref() {
            control.cancel();
        }
    }

    /// Atomically claim the tray-menu refresh role; false if another thread
    /// already holds it.
    pub fn try_start_menu_refresh(&self) -> bool {
        self.menu_refreshing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// Release the tray-menu refresh role.
    pub fn finish_menu_refresh(&self) {
        self.menu_refreshing.store(false, Ordering::SeqCst);
    }

    /// The tree produced by the most recent scan, if any.
    pub fn last_tree(&self) -> Option<Arc<Mutex<ScanTree>>> {
        if self.analysis_stale() {
            None
        } else {
            self.last_tree.lock().unwrap().clone()
        }
    }
    pub(crate) fn formal_complete(&self, epoch: u64) -> bool {
        crate::quick_view::ScanPurpose::Formal.formal(epoch)
            && !self.quick.active()
            && self.is_current_epoch(epoch)
            && !self.is_running()
            && !self.analysis_stale()
            && !self.failed.load(Ordering::Acquire)
            && *self.completed.lock().unwrap() == Some((epoch, false))
    }

    pub(crate) fn cleanup_ready(&self, epoch: u64) -> bool {
        self.formal_complete(epoch)
            && self.pending_permissions() == 0
            && self
                .final_progress
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|p| p.awaiting == 0 && p.denied == 0)
    }

    pub(crate) fn analysis_stale(&self) -> bool {
        self.analysis_stale.load(Ordering::Acquire)
    }
    pub(crate) fn invalidate_analysis(&self) {
        self.analysis_stale.store(true, Ordering::Release);
        let tree = self.last_tree.lock().unwrap().clone();
        if let Some(tree) = tree {
            self.release_scan_tree(&tree);
        }
    }

    /// Directories of the current scan still parked pending an authorization
    /// decision. The scan tree must stay resident while this is non-zero so
    /// the user can grant a card after the scan finished and the refresh walk
    /// plus re-analysis still works.
    pub fn pending_permissions(&self) -> u64 {
        self.pending_permissions.load(Ordering::SeqCst)
    }

    /// Whether `epoch` describes the currently installed scan. The pump uses
    /// this to ignore stragglers from a replaced scan.
    pub(crate) fn epoch(&self) -> u64 {
        self.current_epoch.load(Ordering::Acquire)
    }
    pub(crate) fn is_current_epoch(&self, epoch: u64) -> bool {
        self.current_epoch.load(Ordering::SeqCst) == epoch
    }

    /// Remember a directory parked pending an authorization decision.
    pub(crate) fn note_permission_pending(&self) {
        self.pending_permissions.fetch_add(1, Ordering::SeqCst);
    }

    /// Forget a directory whose authorization decision was resolved.
    #[allow(deprecated)] // fetch_update is the MSRV-1.85 form of try_update
    pub(crate) fn note_permission_resolved(&self) {
        let _ =
            self.pending_permissions
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                    Some(value.saturating_sub(1))
                });
    }

    /// End the lingering scan coordinator and release the last scan tree.
    ///
    /// Called after an analysis so the arena tree (up to hundreds of MiB on a
    /// full volume) is not retained for the lifetime of the app. Browsing and
    /// the size index keep working from the Store snapshot; a re-analysis
    /// needs a new scan. `expected` is the tree the caller just analysed: if
    /// a newer scan replaced it meanwhile, that scan is left untouched.
    pub fn release_scan_tree(&self, expected: &Arc<Mutex<ScanTree>>) {
        // Never kill a scan that is still walking: a mid-scan refresh analysis
        // must not shut the coordinator down under the engine.
        if self.running.load(Ordering::SeqCst) {
            return;
        }
        // While any authorization decision is still pending the tree must stay
        // resident: the user may grant a card after the scan finished, and the
        // refresh walk + re-analysis needs it.
        if self.pending_permissions.load(Ordering::SeqCst) != 0 {
            return;
        }
        let mut last = self.last_tree.lock().unwrap();
        let matches = last
            .as_ref()
            .map(|tree| Arc::ptr_eq(tree, expected))
            .unwrap_or(false);
        if !matches {
            return; // the scan was replaced or already released
        }
        *last = None;
        drop(last);
        if let Some(control) = self.control.lock().unwrap().take() {
            control.shutdown();
        }
    }

    pub fn last_root(&self) -> Option<PathBuf> {
        self.last_root.lock().unwrap().clone()
    }

    /// The durable scan journal, opened on first use. A failure to open it
    /// yields `None`, and the caller runs a plain (non-resumable) scan.
    fn journal(&self) -> Option<Arc<SqliteScanJournal>> {
        let mut guard = self.journal.lock().unwrap();
        if let Some(journal) = guard.as_ref() {
            return Some(Arc::clone(journal));
        }
        let path = StorePaths::discover()?;
        let journal = SqliteScanJournal::open(path.scan_journal()).ok()?;
        let journal = Arc::new(journal);
        *guard = Some(Arc::clone(&journal));
        Some(journal)
    }

    fn next_scan_id(&self) -> ScanId {
        let mut sequence = self.sequence.lock().unwrap();
        *sequence += 1;
        ScanId(*sequence)
    }
}

// ---- commands --------------------------------------------------------------

/// Start (or restart) a scan. Returns as soon as the engine is running; results
/// arrive as events. The returned value is the scan's epoch id, which tags
/// every event the scan emits.
///
/// Async and off-loaded to a blocking-task thread on purpose. The start path
/// refreshes every disk (`free_space`, which can block on a hung network
/// mount) and then prunes and loads the SQLite journal, adopting every
/// restored node into the tree — a resume can carry hundreds of thousands of
/// nodes (see the `NodesAdopted` handling in `pump_events`). Tauri runs a
/// synchronous command on the platform main thread, so starting inline froze
/// the whole app while that work ran.
#[tauri::command]
pub async fn start_scan(app: AppHandle, root: String, focus: String) -> Result<u64, String> {
    tauri::async_runtime::spawn_blocking(move || {
        // Resolve state inside the task: the injected `State` guard borrows from
        // the command and cannot move into a 'static closure, while an owned
        // AppHandle can.
        let manager = app.state::<ScanManager>();
        start_scan_with(&app, &manager, root, focus)
    })
    .await
    .unwrap_or_else(|err| Err(format!("scan start interrupted: {err}")))
}

/// Start a scan against a concrete manager, callable from non-command code.
/// Returns the new scan's epoch id on success.
pub fn start_scan_with(
    app: &AppHandle,
    manager: &ScanManager,
    root: String,
    focus: String,
) -> Result<u64, String> {
    start_formal(app, manager, root, focus, false)
}

/// Scheduled work may never displace a user selection or borrow a running scan.
pub(crate) fn start_daily(
    app: &AppHandle,
    manager: &ScanManager,
    mount: String,
) -> Result<u64, String> {
    start_formal(app, manager, mount.clone(), mount, true)
}

fn start_formal(
    app: &AppHandle,
    manager: &ScanManager,
    root: String,
    focus: String,
    scheduled: bool,
) -> Result<u64, String> {
    // Hold the gate only while installing the scan; it drops at function end,
    // before the pump thread runs.
    let _gate = manager.start_gate.lock().unwrap();

    if manager.is_running() || (scheduled && manager.quick.active()) {
        return Err("err.scanAlreadyRunning".into());
    }

    manager.quick.close(None);

    // A previous scan's coordinator may be lingering so its authorization
    // cards stay usable. Stop it and take its control before installing the
    // replacement; the old pump then disconnects on its own.
    if let Some(old) = manager.control.lock().unwrap().take() {
        old.shutdown();
    }

    manager.paused.store(false, Ordering::SeqCst);
    manager.files.store(0, Ordering::SeqCst);
    let root_path = PathBuf::from(&root);

    // Bytes actually in use on the target volume: feeds the percent ring and
    // the engine's coverage. `free_space` only matches absolute paths.
    let volume_used = sift_platform::volume::free_space(&root_path)
        .map(|(total, available)| total.saturating_sub(available))
        .unwrap_or(0);

    let engine = ScanEngine::new();
    let mut request = ScanRequest::new(manager.next_scan_id(), root_path.clone())
        .with_focus(PathBuf::from(&focus))
        .with_policy(ScanPolicy::thorough());
    let epoch = request.id.0;
    // A fresh scan owns the permission accounting; a replaced scan's lingering
    // events are ignored by the epoch guard.
    app.state::<crate::fetch_queue::FetchQueue>().advance(|| {
        app.state::<AppServices>()
            .store
            .folders()
            .reset_analysis_scope();
        manager.current_epoch.store(epoch, Ordering::SeqCst);
        manager.analysis_stale.store(false, Ordering::Release);
        *manager.links.lock().unwrap() = Arc::default();
    });
    manager.pending_permissions.store(0, Ordering::SeqCst);
    manager.statuses.lock().unwrap().clear();
    *manager.visible.lock().unwrap() = if Path::new(&focus).starts_with(&root_path) {
        PathBuf::from(&focus)
    } else {
        root_path.clone()
    };
    *manager.completed.lock().unwrap() = None;
    *manager.final_progress.lock().unwrap() = None;
    *manager.last_root.lock().unwrap() = Some(root_path.clone());
    *manager.last_tree.lock().unwrap() = None;
    manager.failed.store(false, Ordering::Release);
    *manager.snapshot_error.lock().unwrap() = None;
    crate::watcher::subscribe(app.clone(), root_path.clone(), epoch);
    if volume_used > 0 {
        request = request.with_volume_used_bytes(volume_used);
    }

    // Once we publish the new epoch a failed start must also be terminal
    // in scan_subscription. Otherwise polling can resurrect the prior tree.
    let start_failed = |message: String| {
        manager.running.store(false, Ordering::SeqCst);
        manager.failed.store(true, Ordering::Release);
        *manager.completed.lock().unwrap() = Some((epoch, true));
        *manager.snapshot_error.lock().unwrap() = Some(message.clone());
        crate::watcher::unwatch_fs(app.state());
        message
    };
    let handle = match manager.journal() {
        Some(journal) => {
            engine.scan_with_journal(request, journal as Arc<dyn sift_scan::ScanJournal>)
        }
        None => engine.scan(request),
    }
    .map_err(|err| start_failed(err.to_string()))?;
    let control = handle.control();

    {
        let mut slot = manager.control.lock().unwrap();
        *slot = Some(control);
    }
    {
        let mut slot = manager.last_tree.lock().unwrap();
        *slot = Some(Arc::clone(&handle.tree));
    }
    manager.running.store(true, Ordering::SeqCst);
    let _ = crate::events::emit(&app, "scan://started", epoch);

    let app_for_pump = AppHandle::clone(app);
    std::thread::Builder::new()
        .name("sift-tauri-scan".into())
        .spawn(move || {
            // Finished sets running=false; the control is kept in the manager
            // after the pump exits so post-completion grants could still have
            // been accepted, and a replacing scan clears it in
            // `start_scan_with`.
            pump_events(app_for_pump, handle, root_path, volume_used);
        })
        .map_err(|err| {
            if let Some(control) = manager.control.lock().unwrap().take() {
                control.shutdown();
            }
            start_failed(err.to_string())
        })?;

    Ok(epoch)
}

/// Re-prioritize the running scan toward `focus`.
#[tauri::command]
pub fn set_scan_focus(manager: State<'_, ScanManager>, focus: String) {
    *manager.visible.lock().unwrap() = PathBuf::from(&focus);
    if let Some(control) = manager.control.lock().unwrap().as_ref() {
        control.set_focus(PathBuf::from(focus));
    }
}

/// Cancel the running scan; a `scan://done` with `cancelled: true` follows.
#[tauri::command]
pub fn cancel_scan(manager: State<'_, ScanManager>, epoch: Option<u64>) {
    // Match and cancel the same control without waiting for a scan commit
    // on the main thread or cancelling a replacement scan.
    if let Some(control) = manager.control.lock().unwrap().as_ref() {
        if epoch.is_none_or(|id| control.scan_id().0 == id) {
            control.cancel();
        }
    }
}

/// Pause the running scan. In-flight directory reads finish, then discovery
/// stops until [`resume_scan`].
#[tauri::command]
pub fn pause_scan(manager: State<'_, ScanManager>) {
    if let Some(control) = manager.control.lock().unwrap().as_ref() {
        control.pause();
    }
}

/// Resume a paused scan.
#[tauri::command]
pub fn resume_scan(manager: State<'_, ScanManager>) {
    if let Some(control) = manager.control.lock().unwrap().as_ref() {
        control.resume();
    }
}

/// The epoch id of the currently running scan, or `None` when idle. The front
/// end uses the id to accept events from a scan that survived a webview reload.
#[tauri::command]
pub fn scan_running(manager: State<'_, ScanManager>) -> Option<u64> {
    if !manager.is_running() {
        return None;
    }
    manager
        .control
        .lock()
        .unwrap()
        .as_ref()
        .map(|control| control.scan_id().0)
}

/// The pump and watcher publish under start_gate. Queue writers use the
/// queue fence, in that same lock order, so the cursor belongs to this root.
/// The webview requests this immediately after start and once per second.
/// A final index commit or a watcher reconciliation can hold both locks
/// for many frames. Keep the atomic snapshot, but wait on the blocking pool.
#[tauri::command]
pub async fn scan_subscription(
    app: AppHandle,
    known_epoch: Option<u64>,
    known_revision: Option<u64>,
) -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let manager = app.state::<ScanManager>();
        let services = app.state::<AppServices>();
        let watch = app.state::<crate::watcher::FsWatcherState>();
        let queue = app.state::<crate::fetch_queue::FetchQueue>();
        let _gate = manager.start_gate.lock().unwrap();
        queue.read_fenced(|| {
            let revision = watch.revision.load(Ordering::Acquire);
            serde_json::json!({
                "root": manager.last_root(),
                "epoch": manager.epoch(),
                "running": manager.is_running(),
                "storeRevision": services.store.folders().revision(),
                "revision": revision,
                "stale": watch.stale.load(Ordering::Acquire),
                "analysisStale": manager.analysis_stale(),
                "changedDirs": (known_epoch != Some(manager.epoch()) || known_revision != Some(revision))
                    .then(|| services.store.folders().changed_dirs()),
                "progress": manager.final_progress.lock().unwrap().clone(),
                "scope": watch.scope.lock().unwrap().clone(),
                "failed": manager.failed.load(Ordering::Acquire),
                "snapshotError": manager.snapshot_error.lock().unwrap().clone(),
                "cancelled": manager.completed.lock().unwrap().as_ref().is_some_and(|(_,c)| *c)
            })
        })
    })
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub fn scan_completion(manager: State<'_, ScanManager>) -> Option<(u64, bool)> {
    *manager.completed.lock().unwrap()
}

/// Feed the user's decision back to a directory parked pending authorization.
/// `granted = true` re-walks it; `false` closes it as denied/unknown. When the
/// user selected an ancestor folder in the panel, `granted_path` carries it.
/// May also wait for start_gate while the index is committed.
#[tauri::command(async)]
pub fn resolve_permission(
    manager: State<'_, ScanManager>,
    id: String,
    granted: bool,
    granted_path: Option<String>,
    epoch: Option<u64>,
) -> Result<(), String> {
    let _guard = manager.start_gate.lock().unwrap();
    if epoch.is_some_and(|v| !manager.is_current_epoch(v)) {
        return Err("err.noActiveScan".into());
    }
    let control = manager.control.lock().unwrap();
    let Some(control) = control.as_ref() else {
        return Err("err.noActiveScan".into());
    };
    control
        .resolve_permission(id, granted, granted_path)
        .map_err(|err| err.to_string())
}

// ---- event pump ------------------------------------------------------------

/// Drain engine events until the scan ends, re-emitting the legacy vocabulary.
fn store_scan_nodes(app: &AppHandle, nodes: &[ScanNode]) {
    if nodes.is_empty() {
        return;
    }
    if let Some(services) = app.try_state::<AppServices>() {
        services.store.folders().apply_scan_nodes(nodes);
    }
}

fn pump_events(app: AppHandle, handle: ScanHandle, root: PathBuf, volume_used: u64) {
    let root_text = root.to_string_lossy().to_string();
    let root_key = NodeKey::from_path(&root);

    // The front end treats the first node with no parent as the tree root. It
    // goes out in the first batch, before any engine events.
    let root_info = NodeInfo {
        quality: SizeQuality::Partial,
        id: root_key.to_string(),
        parent_id: None,
        name: root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| root_text.clone()),
        path: root_text.clone(),
        is_dir: true,
        size: 0,
        modified_ms: None,
        deletable: false,
        pending: true,
        status: NodeStatus::Ok,
    };

    let mut last_progress = Instant::now();
    let mut latest = sift_core::Progress::default();

    // Live index: the engine reports sizes by node key, so keep the path for
    // every directory it announces and feed the core size tree as they close.
    // Entries are removed as soon as a directory is sized (and not parked
    // awaiting a permission decision), so the map holds the scan frontier
    // instead of every directory ever announced.
    let mut pages: std::collections::HashMap<String, (u64, Vec<sift_store::FolderEntry>, bool)> =
        Default::default();
    let index = app.state::<AppServices>().store.folders();
    let mut stream_failed = false;
    let mut writer = match index.begin_scan() {
        Ok(writer) => writer,
        Err(e) => {
            eprintln!("scan writer: {e}");
            stream_failed = true;
            None
        }
    };
    let mut dir_paths: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    // Directories parked pending a permission decision. They are settled at
    // zero during the walk but may be re-measured by a refresh walk later, so
    // their dir_paths entry must survive until the decision resolves.
    let mut awaiting: std::collections::HashSet<String> = std::collections::HashSet::new();

    let mut retained = PermissionBranches::default();
    dir_paths.insert(root_key.to_string(), root_text.clone());
    let manager = app.state::<ScanManager>();
    let mut discovered: Vec<NodeInfo> = vec![root_info];
    let mut sized: Vec<SizedInfo> = Vec::new();
    let mut permissions: Vec<PermissionInfo> = Vec::new();
    let mut progress_due = false;

    let epoch = handle.scan_id.0;
    let flush = |discovered: &mut Vec<NodeInfo>,
                 sized: &mut Vec<SizedInfo>,
                 permissions: &mut Vec<PermissionInfo>,
                 progress: Option<ProgressInfo>,
                 last_flush: &mut Instant| {
        if discovered.is_empty() && sized.is_empty() && permissions.is_empty() && progress.is_none()
        {
            return;
        }
        let visible = manager.visible.lock().unwrap().clone();
        let visible_id = node_id(&visible.to_string_lossy());
        discovered.retain(|n| {
            n.parent_id.is_none()
                || n.parent_id.as_deref() == Some(&visible_id)
                || visible.starts_with(&n.path)
        });
        sized.retain(|n| {
            n.path
                .as_ref()
                .is_some_and(|p| visible.starts_with(p) || Path::new(p).parent() == Some(&visible))
        });
        if discovered.is_empty() && sized.is_empty() && permissions.is_empty() && progress.is_none()
        {
            return;
        }
        let result = crate::events::emit(
            &app,
            "scan://batch",
            BatchUpdate {
                epoch,
                discovered: std::mem::take(discovered),
                sized: std::mem::take(sized),
                permissions: std::mem::take(permissions),
                progress,
            },
        );
        if let Err(err) = result {
            eprintln!("scan batch emit failed: {err}");
        }
        *last_flush = Instant::now();
    };

    // Events are coalesced into one emission per BATCH_WINDOW_MS of wall clock,
    // and never beyond the per-batch caps. Flushing on a deadline (rather than
    // only on an idle gap, as an earlier version did) bounds IPC payloads even
    // when the engine streams events without pause — a full-volume burst would
    // otherwise become a single multi-million-node batch that pins the webview
    // for minutes and consumes gigabytes.
    const BATCH_WINDOW_MS: u64 = 64;
    const BATCH_WINDOW: std::time::Duration = std::time::Duration::from_millis(BATCH_WINDOW_MS);
    const MAX_DISCOVERED: usize = 2_000;
    const MAX_SIZED: usize = 2_000;
    let mut last_flush = Instant::now();
    let mut done_emitted = false;
    'pump: loop {
        let event = match handle
            .events
            .recv_timeout(std::time::Duration::from_millis(BATCH_WINDOW_MS))
        {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => {
                let progress = if progress_due {
                    Some(build_progress(&handle, latest, volume_used))
                } else {
                    None
                };
                progress_due = false;
                flush(
                    &mut discovered,
                    &mut sized,
                    &mut permissions,
                    progress,
                    &mut last_flush,
                );
                continue 'pump;
            }
            Err(RecvTimeoutError::Disconnected) => break 'pump,
        };
        let _guard = manager.start_gate.lock().unwrap();
        if !manager.is_current_epoch(epoch) {
            return;
        }
        // Once an external delta supersedes the scan tree, grant refresh
        // measurements are also stale. Reconcile them from disk on completion.
        if done_emitted && (manager.analysis_stale() || index.has_changed_dirs()) {
            match &event {
                ScanEvent::DirectoryListed { .. }
                | ScanEvent::DirectorySized { .. }
                | ScanEvent::Calibrated { .. } => continue,
                ScanEvent::RefreshFinished { .. } => {
                    app.state::<crate::watcher::FsWatcherState>()
                        .request_audit();
                    manager.invalidate_analysis();
                }
                _ => {}
            }
        }
        match event {
            ScanEvent::NodesAdopted { nodes, .. } => {
                for node in &nodes {
                    dir_paths.insert(node.key.clone(), node.path.clone());
                    discovered.push(NodeInfo {
                        quality: SizeQuality::observed(node.closed),
                        id: node.key.clone(),
                        parent_id: if node.parent_key.is_empty() {
                            None
                        } else {
                            Some(node.parent_key.clone())
                        },
                        name: node.name.clone(),
                        path: node.path.clone(),
                        is_dir: true,
                        size: node.size,
                        modified_ms: Some(node.mtime_ms).filter(|value| *value != 0),
                        deletable: node.deletable,
                        pending: !node.closed,
                        status: NodeStatus::Ok,
                    });
                    // A single restore can carry hundreds of thousands of nodes;
                    // never let one batch exceed the cap.
                    if discovered.len() >= MAX_DISCOVERED {
                        flush(
                            &mut discovered,
                            &mut sized,
                            &mut permissions,
                            None,
                            &mut last_flush,
                        );
                    }
                }
                let nodes: Vec<ScanNode> = nodes
                    .iter()
                    .map(|node| ScanNode {
                        path: node.path.clone(),
                        parent: Path::new(&node.path)
                            .parent()
                            .map(|parent| parent.to_string_lossy().into_owned()),
                        is_dir: true,
                        size: (node.size > 0).then_some(node.size),
                        exact: node.closed,
                    })
                    .collect();
                store_scan_nodes(&app, &nodes);
            }
            ScanEvent::DirectoryListed { dir, .. } => {
                if let Some(w) = writer.as_mut() {
                    if manager.visible.lock().unwrap().as_path() == Path::new(&dir.path) {
                        w.set_focus(Path::new(&dir.path));
                    }
                    if let Err(e) = w.listed(&dir) {
                        if !stream_failed {
                            eprintln!("scan listing: {e}");
                        }
                        stream_failed = true;
                    }
                }
                dir_paths.insert(dir.key.to_string(), dir.path.clone());
                if !dir.link_owners.is_empty() {
                    let ledger = manager.links();
                    ledger.record_many(
                        dir.link_owners
                            .into_iter()
                            .map(|(i, id)| (id, Path::new(&dir.path).join(&dir.entries[i].name))),
                    );
                }
                // The directory itself is known and still filling in.
                sized.push(SizedInfo {
                    quality: SizeQuality::Partial,
                    id: dir.key.to_string(),
                    path: Some(dir.path.clone()),
                    size: Some(dir.size.contribution(cfg!(unix))),
                    pending: true,
                    status: NodeStatus::Ok,
                });
                for entry in &dir.entries {
                    // Files are not retained on the front end; the explorer
                    // fetches an open folder's files on demand (list_dir_files).
                    if !entry.is_dir {
                        continue;
                    }
                    let path = join_path(&dir.path, &entry.name);
                    if !entry.untracked {
                        dir_paths.insert(entry.key.to_string(), path.clone());
                    } else if writer.is_none() && !stream_failed {
                        index.remove_path(&path);
                    }
                    discovered.push(NodeInfo {
                        quality: SizeQuality::observed(!entry.pending),
                        id: entry.key.to_string(),
                        parent_id: Some(dir.key.to_string()),
                        name: entry.name.clone(),
                        path,
                        is_dir: entry.is_dir,
                        size: entry.size.contribution(cfg!(unix)),
                        modified_ms: Some(entry.mtime_ms).filter(|value| *value != 0),
                        deletable: entry.deletable,
                        pending: entry.pending,
                        status: NodeStatus::Ok,
                    });
                    if discovered.len() >= MAX_DISCOVERED {
                        flush(
                            &mut discovered,
                            &mut sized,
                            &mut permissions,
                            None,
                            &mut last_flush,
                        );
                    }
                }
                if writer.is_some() || stream_failed {
                    continue;
                }
                if dir.more || pages.contains_key(&dir.path) {
                    let first = !pages.contains_key(&dir.path);
                    let folders = app.state::<AppServices>().store.folders();
                    let (direct, dirs, failed) = pages.entry(dir.path.clone()).or_default();
                    for e in dir.entries {
                        if e.is_dir {
                            dirs.push(sift_store::FolderEntry {
                                inode: 0,
                                path: join_path(&dir.path, &e.name),
                                name: e.name,
                                is_dir: true,
                                size: 0,
                                modified_ms: Some(e.mtime_ms),
                            });
                        } else {
                            *direct = direct.saturating_add(e.size.contribution(cfg!(unix)));
                        }
                    }
                    if folders.is_spilled() {
                        let paths = std::mem::take(dirs).into_iter().map(|e| e.path).collect();
                        if !*failed
                            && !folders.stage_scan_page(
                                &dir.path,
                                paths,
                                first,
                                (!dir.more).then_some(*direct),
                            )
                        {
                            *failed = true;
                            stream_failed = true;
                        }
                    } else if !dir.more {
                        folders.apply_streamed(&dir.path, std::mem::take(dirs), *direct);
                    }
                    if !dir.more {
                        pages.remove(&dir.path);
                    }
                    continue;
                }
                // Persist the complete directory listing, including files.
                // After a scan every directory can be served from Store without
                // another read_dir; the compact snapshot keeps the names cheap.
                let entries: Vec<sift_store::FolderEntry> = dir
                    .entries
                    .into_iter()
                    .map(|entry| sift_store::FolderEntry {
                        inode: entry.inode,
                        path: join_path(&dir.path, &entry.name),
                        name: entry.name,
                        is_dir: entry.is_dir,
                        size: entry.size.contribution(cfg!(unix)),
                        modified_ms: Some(entry.mtime_ms).filter(|value| *value != 0),
                    })
                    .collect();
                if let Some(services) = app.try_state::<AppServices>() {
                    services
                        .store
                        .folders()
                        .apply(&dir.path, &dir.path, entries);
                }
            }
            ScanEvent::DirectorySized {
                key,
                size: new_size,
                pending,
                partial,
                estimated,
                ..
            } => {
                let key_text = key.to_string();
                let path = dir_paths.get(&key_text).cloned();
                let status = manager
                    .statuses
                    .lock()
                    .unwrap()
                    .get(&key_text)
                    .copied()
                    .unwrap_or(if estimated {
                        NodeStatus::Estimated
                    } else {
                        NodeStatus::Ok
                    });
                let exact = !partial
                    && !pending
                    && status == NodeStatus::Ok
                    && !retained.contains(&key_text);
                if !pending {
                    if let Some(path) = path.as_deref() {
                        if let Some(services) = app.try_state::<AppServices>() {
                            let folders = services.store.folders();
                            let rejected =
                                matches!(status, NodeStatus::Denied | NodeStatus::Awaiting);
                            if let Some(w) = writer.as_mut() {
                                let result = if rejected {
                                    w.reject(path)
                                } else {
                                    w.sized(path, new_size.contribution(cfg!(unix)), exact)
                                };
                                if let Err(e) = result {
                                    if !stream_failed {
                                        eprintln!("scan size: {e}");
                                    }
                                    stream_failed = true;
                                }
                            } else if stream_failed {
                                continue;
                            } else if rejected {
                                folders.reject(path);
                            } else {
                                folders.apply_measured_size(
                                    path,
                                    new_size.contribution(cfg!(unix)),
                                    exact,
                                );
                            }
                        }
                    }
                    // A closed directory is done unless it is still parked
                    // awaiting a permission decision; release its path early
                    // so the scan does not retain every directory forever.
                    if !awaiting.contains(&key_text) && !retained.contains(&key_text) {
                        dir_paths.remove(&key_text);
                    }
                }
                sized.push(SizedInfo {
                    quality: match status {
                        NodeStatus::Denied | NodeStatus::Awaiting => SizeQuality::Rejected,
                        NodeStatus::Estimated => SizeQuality::Estimated,
                        NodeStatus::Ok => SizeQuality::observed(exact),
                    },
                    id: key_text,
                    path,
                    size: (!matches!(status, NodeStatus::Denied | NodeStatus::Awaiting))
                        .then_some(new_size.contribution(cfg!(unix))),
                    pending,
                    status,
                });
            }
            ScanEvent::DirectoryClosed { key, status, .. } => {
                // The final size arrives through the `DirectorySized` flush;
                // publish only the terminal status.
                let key_text = key.to_string();
                {
                    let mut statuses = manager.statuses.lock().unwrap();
                    match status {
                        DirCloseStatus::Denied => {
                            statuses.insert(key_text.clone(), NodeStatus::Denied);
                        }
                        DirCloseStatus::Awaiting => {
                            statuses.insert(key_text.clone(), NodeStatus::Awaiting);
                        }
                        DirCloseStatus::Ok => {
                            statuses.remove(&key_text);
                        }
                    }
                }
                if status == DirCloseStatus::Ok {
                    retained.granted(&key_text);
                }
                if status != DirCloseStatus::Awaiting {
                    // Only a directory that actually had a pending card is a
                    // resolution; a plain close (e.g. the root) must not
                    // decrement the pending count.
                    if awaiting.remove(&key_text) {
                        if let Some(manager) = app.try_state::<ScanManager>() {
                            if manager.is_current_epoch(epoch) {
                                manager.note_permission_resolved();
                            }
                        }
                    }
                }
                sized.push(SizedInfo {
                    quality: if status == DirCloseStatus::Ok {
                        SizeQuality::Partial
                    } else {
                        SizeQuality::Rejected
                    },
                    id: key_text.clone(),
                    path: dir_paths.get(&key_text).cloned(),
                    size: None,
                    pending: false,
                    status: match status {
                        DirCloseStatus::Denied => NodeStatus::Denied,
                        DirCloseStatus::Awaiting => NodeStatus::Awaiting,
                        DirCloseStatus::Ok => NodeStatus::Ok,
                    },
                });
            }
            ScanEvent::Progress { progress, .. } => {
                latest = progress;
                if done_emitted {
                    // A permission decision after the walk changes both the
                    // counters and the number of unreadable directories.
                    let info = build_progress(&handle, latest, volume_used);
                    *manager.final_progress.lock().unwrap() = Some(info);
                    progress_due = true;
                }
                if let Some(manager) = app.try_state::<ScanManager>() {
                    manager.set_file_count(progress.files);
                }
                if last_progress.elapsed().as_millis() >= PROGRESS_INTERVAL_MS {
                    progress_due = true;
                    last_progress = Instant::now();
                }
            }
            ScanEvent::Warning { message, .. } => {
                eprintln!("sift scan warning: {message}");
            }
            ScanEvent::Calibrated { key, size, .. } => {
                // Exact size of a previously predicted giant directory.
                let key_text = key.to_string();
                let path = dir_paths.get(&key_text).cloned();
                if let Some(path) = path.as_deref() {
                    if let Some(services) = app.try_state::<AppServices>() {
                        if let Some(w) = writer.as_mut() {
                            stream_failed |= w
                                .sized(
                                    path,
                                    size.contribution(cfg!(unix)),
                                    !retained.contains(&key_text),
                                )
                                .is_err();
                        } else if !stream_failed {
                            services.store.folders().apply_measured_size(
                                path,
                                size.contribution(cfg!(unix)),
                                !retained.contains(&key_text),
                            );
                        }
                    }
                }
                sized.push(SizedInfo {
                    quality: SizeQuality::Exact,
                    id: key_text,
                    path,
                    size: Some(size.contribution(cfg!(unix))),
                    pending: false,
                    status: NodeStatus::Ok,
                });
            }
            ScanEvent::PermissionRequested {
                key,
                path,
                name,
                tcc,
                ..
            } => {
                // Ask the front end to drive an NSOpenPanel grant or a skip;
                // mark the parked node without touching its last known size.
                for ancestor in Path::new(&path)
                    .ancestors()
                    .take_while(|a| a.starts_with(&root))
                {
                    let id = NodeKey::from_path(ancestor).to_string();
                    retained.add(key.to_string(), id.clone());
                    dir_paths.insert(id, ancestor.to_string_lossy().into_owned());
                }
                manager
                    .statuses
                    .lock()
                    .unwrap()
                    .insert(key.to_string(), NodeStatus::Awaiting);
                if awaiting.insert(key.to_string()) {
                    if let Some(manager) = app.try_state::<ScanManager>() {
                        if manager.is_current_epoch(epoch) {
                            manager.note_permission_pending();
                        }
                    }
                }
                permissions.push(PermissionInfo {
                    id: key.to_string(),
                    path,
                    name,
                    tcc,
                });
                sized.push(SizedInfo {
                    quality: SizeQuality::Rejected,
                    id: key.to_string(),
                    path: dir_paths.get(&key.to_string()).cloned(),
                    size: None,
                    pending: false,
                    status: NodeStatus::Awaiting,
                });
            }
            ScanEvent::CalibrationFinished { .. } => {
                // Predicted-giant calibration finished; the coordinator keeps
                // lingering for authorization grants, so keep pumping.
            }
            ScanEvent::Finished {
                scan: _,
                outcome: finished,
                progress: final_progress,
            } => {
                // Main walk done. Flush every buffered discovery/size and emit
                // done so the UI presents results; the coordinator stays alive
                // for post-completion grants, so the loop keeps pumping the
                // refresh events that follow.
                // A stop may cut a directory page short. Only a nominal
                // completion with missing pages is a failed scan.
                let mut outcome =
                    if stream_failed || (finished == ScanOutcome::Completed && !pages.is_empty()) {
                        ScanOutcome::Failed
                    } else {
                        finished
                    };
                latest = final_progress;
                progress_due = false;
                // A completed scan is 100% by definition: coverage counts
                // logical bytes against the volume's used space, so it can
                // stall below 1 even when every reachable directory was walked.
                let mut final_info = build_progress(&handle, latest, volume_used);
                if matches!(outcome, ScanOutcome::Completed) {
                    final_info.percent = 100.0;
                }
                flush(
                    &mut discovered,
                    &mut sized,
                    &mut permissions,
                    Some(final_info.clone()),
                    &mut last_flush,
                );
                *manager.final_progress.lock().unwrap() = Some(final_info.clone());
                let mut snapshot_error = None;
                if outcome == ScanOutcome::Completed {
                    let services = app.state::<AppServices>();
                    let committed = app.state::<crate::fetch_queue::FetchQueue>().advance(|| {
                        if let Some(w) = writer.take() {
                            w.finish_for_root(&root_text)
                                .map(|_| ())
                                .map_err(|e| e.to_string())
                        } else {
                            index.finish_memory_scan(&root)
                        }
                    });
                    if let Err(e) = committed {
                        eprintln!("scan commit failed: {e}");
                        outcome = ScanOutcome::Failed;
                    } else if let Err(e) = services.store.snapshot_tree(true) {
                        snapshot_error = Some(e.to_string());
                        outcome = ScanOutcome::Failed;
                    }
                }
                drop(writer.take());
                if outcome == ScanOutcome::Failed {
                    manager.failed.store(true, Ordering::Release);
                    *manager.snapshot_error.lock().unwrap() = snapshot_error.clone();
                    app.state::<crate::watcher::FsWatcherState>()
                        .stale
                        .store(true, Ordering::Release);
                    manager.invalidate_analysis();
                    let _ = crate::events::emit(&app, "fs://stale", epoch);
                }
                if outcome != ScanOutcome::Completed {
                    crate::watcher::unwatch_fs(app.state());
                }
                *manager.completed.lock().unwrap() =
                    Some((epoch, outcome != ScanOutcome::Completed));
                manager.running.store(false, Ordering::SeqCst);
                let _ = crate::events::emit(
                    &app,
                    "scan://done",
                    serde_json::json!({
                        "epoch": epoch,
                        "progress": final_info,
                        "failed":outcome==ScanOutcome::Failed,"snapshotError":snapshot_error,
                        "cancelled": outcome != ScanOutcome::Completed,
                        "root": root_text,
                    }),
                );
                done_emitted = true;
                if let Some(manager) = app.try_state::<ScanManager>() {
                    manager.running.store(false, Ordering::SeqCst);
                    manager.paused.store(false, Ordering::SeqCst);
                    manager.menu_refreshing.store(false, Ordering::SeqCst);
                }
            }
            ScanEvent::RefreshFinished { path, .. } => {
                let folders = app.state::<AppServices>().store.folders();
                if !folders.commit_revision() {
                    let _ = crate::events::emit(&app, "fs://stale", epoch);
                }
                flush(
                    &mut discovered,
                    &mut sized,
                    &mut permissions,
                    None,
                    &mut last_flush,
                );
                // A post-completion grant finished patching totals; tell the
                // front end to refresh analysis without a new full scan.
                let _ = crate::events::emit(
                    &app,
                    "scan://refreshed",
                    serde_json::json!({ "epoch": epoch, "path": path }),
                );
            }
            // `ScanEvent` is non-exhaustive; an unknown future variant is
            // ignored rather than mistaken for completion.
            _ => {}
        }

        // Bound payloads while events stream back-to-back: flush when the
        // coalescing window elapses or a buffer reaches its cap.
        if last_flush.elapsed() >= BATCH_WINDOW
            || discovered.len() >= MAX_DISCOVERED
            || sized.len() >= MAX_SIZED
        {
            let progress = if progress_due {
                Some(build_progress(&handle, latest, volume_used))
            } else {
                None
            };
            progress_due = false;
            flush(
                &mut discovered,
                &mut sized,
                &mut permissions,
                progress,
                &mut last_flush,
            );
        }
    }

    // Drain anything still buffered, with a final progress reading.
    flush(
        &mut discovered,
        &mut sized,
        &mut permissions,
        Some(build_progress(&handle, latest, volume_used)),
        &mut last_flush,
    );
    // Normal path: `Finished` already emitted done. Defensive fallback for an
    // unexpected early disconnect.
    if !done_emitted {
        let _gate = manager.start_gate.lock().unwrap();
        if !manager.is_current_epoch(epoch) {
            return;
        }
        *manager.final_progress.lock().unwrap() =
            Some(build_progress(&handle, latest, volume_used));
        manager.running.store(false, Ordering::SeqCst);
        manager.failed.store(true, Ordering::Release);
        app.state::<crate::watcher::FsWatcherState>()
            .stale
            .store(true, Ordering::Release);
        manager.invalidate_analysis();
        crate::watcher::unwatch_fs(app.state());
        *manager.completed.lock().unwrap() = Some((epoch, true));
        let _ = crate::events::emit(
            &app,
            "scan://done",
            serde_json::json!({
                "epoch": epoch,
                "failed":true,
                "cancelled":true,
                "root": root_text,
            }),
        );
    }
}

fn build_progress(
    handle: &ScanHandle,
    progress: sift_core::Progress,
    volume_used: u64,
) -> ProgressInfo {
    let tracked = handle
        .tree
        .lock()
        .map(|tree| tree.node_count() as usize)
        .unwrap_or(0);
    ProgressInfo {
        files: progress.files,
        dirs: progress.dirs,
        bytes: progress.bytes.contribution(cfg!(unix)),
        total_bytes: volume_used,
        percent: progress.coverage * 100.0,
        rate_bytes_per_sec: progress.bytes_per_sec(),
        awaiting: progress.awaiting,
        denied: progress.denied,
        tracked_nodes: tracked,
    }
}

/// Join a directory path with an entry name, tolerating a trailing separator.
fn join_path(dir: &str, name: &str) -> String {
    if dir.ends_with(std::path::MAIN_SEPARATOR) {
        format!("{dir}{name}")
    } else {
        format!("{dir}{}{name}", std::path::MAIN_SEPARATOR)
    }
}

/// Compatibility shim for the old `node_id` helper used by the watcher module.
pub fn node_id(path: &str) -> String {
    NodeKey::from_path(Path::new(path)).to_string()
}

/// One directory's direct subdirectories, read on demand from the scan index.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanChildrenDto {
    pub cursor: Option<crate::pages::Cursor>,
    pub path: String,
    pub children: Vec<NodeInfo>,
    /// True when the folder is not yet recorded in the Store tree (the scan
    /// has not listed it yet, or it was never scanned). The front end keeps
    /// the pending affordance and re-queries when `store://folders-changed`
    /// fires for this path.
    pub pending: bool,
}

/// Direct subdirectories of `path`, from the Store's [`FolderIndex`].
///
/// The arena scan tree is released after analysis, so drill navigation goes
/// through the same read model as the explorer. Directory sizes prefer the
/// measured total (list + size semantics); a child whose total is not yet
/// measured reports size 0 with `pending = true`, the same affordance the
/// scan stream used, so the front end reuses its pending UI unchanged.
#[tauri::command]
pub async fn scan_children(
    manager: State<'_, ScanManager>,
    services: State<'_, AppServices>,
    path: String,
    pages: State<'_, crate::pages::DirectoryPages>,
    cursor: Option<crate::pages::Cursor>,
) -> Result<ScanChildrenDto, String> {
    if let Some(cursor) = cursor {
        let (children, cursor, _) = pages.drill.next(&path, cursor)?;
        return Ok(ScanChildrenDto {
            path,
            cursor,
            children,
            pending: false,
        });
    }
    let folders = services.store.folders();
    let Some(parent) = folders.node(&path) else {
        return Ok(ScanChildrenDto {
            cursor: None,
            path,
            children: Vec::new(),
            pending: true,
        });
    };
    if !parent.is_dir {
        return Ok(ScanChildrenDto {
            cursor: None,
            path,
            children: Vec::new(),
            pending: false,
        });
    }
    let parent_key = NodeKey::from_path(Path::new(&path));
    let mut children = Vec::new();
    for child in folders.children(&path) {
        // The tree records directories only; the data volume is an embedded
        // root and must not appear as an ordinary child (same rule as the
        // explorer's listing overlay).
        if !child.is_dir || sift_store::is_special_volume(&child.path) {
            continue;
        }
        let key = NodeKey::from_path(Path::new(&child.path));
        let status = manager
            .statuses
            .lock()
            .unwrap()
            .get(&key.to_string())
            .copied();
        children.push(NodeInfo {
            quality: if matches!(status, Some(NodeStatus::Denied | NodeStatus::Awaiting)) {
                SizeQuality::Rejected
            } else {
                child.quality
            },
            id: key.to_string(),
            parent_id: Some(parent_key.to_string()),
            name: child.name.clone(),
            path: child.path.clone(),
            is_dir: true,
            size: child.size.unwrap_or(0),
            modified_ms: None,
            deletable: true,
            pending: child.size.is_none()
                && status.is_none()
                && child.quality != SizeQuality::Rejected,
            status: status.unwrap_or(if child.quality == SizeQuality::Rejected {
                NodeStatus::Denied
            } else if !child.exact && child.size.is_some() {
                NodeStatus::Estimated
            } else {
                NodeStatus::Ok
            }),
        });
    }
    let (children, cursor, _) =
        pages
            .drill
            .first(&path, folders.revision(), children, Default::default());
    Ok(ScanChildrenDto {
        cursor,
        path,
        children,
        pending: false,
    })
}

/// On-demand snapshot of a folder's entries for the explorer.
///
/// The scan tree records directories permanently, but individual file entries
/// are not retained by the front end (a full-volume scan has millions), so the
/// explorer reads the folder live when it is opened. Returns every immediate
/// entry; the front end already holds the directory children.
#[tauri::command]
pub(crate) async fn list_dir_files(
    manager: State<'_, ScanManager>,
    path: String,
    pages: State<'_, crate::pages::DirectoryPages>,
    cursor: Option<crate::pages::Cursor>,
) -> Result<ScanChildrenDto, String> {
    if let Some(cursor) = cursor {
        let (children, cursor, _) = pages.files.next(&path, cursor)?;
        return Ok(ScanChildrenDto {
            path,
            cursor,
            children,
            pending: false,
        });
    }
    let dir = PathBuf::from(&path);
    let reader = sift_platform::dir::DirReader::read(&dir, true).map_err(|err| err.to_string())?;
    let parent_key = NodeKey::from_path(&dir);
    let mut entries = Vec::new();
    let links = manager.links();
    for raw in reader.entries() {
        if raw.name == b"." || raw.name == b".." {
            continue;
        }
        let name = String::from_utf8_lossy(&raw.name).into_owned();
        let child_path = join_path(&path, &name);
        let key = NodeKey::from_path(Path::new(&child_path));
        let duplicate = !raw.is_dir
            && raw.nlink > 1
            && raw
                .file_id()
                .is_some_and(|id| !links.counts(id, Path::new(&child_path)));
        entries.push(NodeInfo {
            quality: SizeQuality::observed(!raw.is_dir),
            id: key.to_string(),
            parent_id: Some(parent_key.to_string()),
            name,
            path: child_path,
            is_dir: raw.is_dir,
            size: if duplicate {
                0
            } else {
                raw.size().contribution(cfg!(unix))
            },
            modified_ms: Some(raw.mtime_ms).filter(|value| *value != 0),
            deletable: raw.writable_by_us(),
            pending: false,
            status: NodeStatus::Ok,
        });
    }
    let (children, cursor, _) =
        pages
            .files
            .first(&path, manager.epoch(), entries, Default::default());
    Ok(ScanChildrenDto {
        children,
        path,
        pending: false,
        cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn stale_owner_probe_cannot_remove_a_concurrent_replacement() {
        let ledger = LinkOwners::default();
        let id = sift_core::FileId::new(1, 42);
        let old = PathBuf::from("old/file");
        let new = PathBuf::from("new/file");
        ledger.record_many([(id, old.clone())]);
        assert!(
            ledger.check_owners(&[PathBuf::from("old")], |candidate, path| {
                assert_eq!((candidate, path), (id, old.as_path()));
                assert!(ledger.0.try_lock().is_ok(), "probe held the ledger mutex");
                ledger.record_many([(id, new.clone())]);
                false
            })
        );
        let links = ledger.0.lock().unwrap();
        assert_eq!(links.owners.get(&id), Some(&new));
        assert!(links.by_parent[Path::new("new")].contains(&id));
        assert!(!links.by_parent.contains_key(Path::new("old")));
    }

    #[test]
    #[ignore = "creates 120080 temporary files"]
    fn stop_then_rescan_large_fixture() {
        use std::fs;
        let root = std::env::temp_dir().join(format!("sift-feedback-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        for i in 0..12008 {
            let dir = root.join(i.to_string());
            fs::create_dir(&dir).unwrap();
            for j in 0..10 {
                fs::write(
                    dir.join(j.to_string()),
                    if j == 0 { b"x".as_slice() } else { b"" },
                )
                .unwrap();
            }
        }
        for epoch in [1, 2] {
            let scan = ScanEngine::with_workers(2)
                .scan(
                    ScanRequest::new(ScanId(epoch), root.clone())
                        .with_policy(ScanPolicy::thorough()),
                )
                .unwrap();
            loop {
                match scan
                    .events
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .unwrap()
                {
                    ScanEvent::Progress { progress, .. } if epoch == 1 && progress.files > 0 => {
                        scan.cancel()
                    }
                    ScanEvent::Finished {
                        outcome, progress, ..
                    } => {
                        let info = build_progress(&scan, progress, 0);
                        println!("epoch={epoch} {outcome:?} {info:?}");
                        if epoch == 1 {
                            assert_eq!(outcome, ScanOutcome::Cancelled);
                            assert!(info.files < 120080);
                        } else {
                            assert_eq!(outcome, ScanOutcome::Completed);
                            assert_eq!((info.files, info.dirs), (120080, 12009));
                            assert_eq!((info.denied, info.awaiting), (0, 0));
                            assert!(info.bytes > 0);
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn node_ids_are_stable_and_path_derived() {
        assert_eq!(node_id("/a/b"), node_id("/a/b"));
        assert_ne!(node_id("/a/b"), node_id("/a/c"));
        assert_eq!(
            NodeKey::from_hex(&node_id("/a/b")).unwrap(),
            NodeKey::from_path(Path::new("/a/b"))
        );
    }

    #[test]
    fn joining_paths_handles_both_separator_cases() {
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(
            join_path("/Users/me", "Downloads"),
            format!("/Users/me{sep}Downloads")
        );
        assert_eq!(join_path(&sep.to_string(), "Users"), format!("{sep}Users"));
        // A root that already ends in a separator must not double it.
        let with_sep = format!("/tmp{sep}");
        assert_eq!(join_path(&with_sep, "x"), format!("/tmp{sep}x"));
    }

    #[test]
    fn the_manager_starts_idle() {
        let manager = ScanManager::new();
        assert!(!manager.is_running());
        assert!(manager.last_tree().is_none());
        assert!(manager.last_root().is_none());
        assert_eq!(manager.next_scan_id(), ScanId(1));
        assert_eq!(manager.next_scan_id(), ScanId(2));
        assert_eq!(manager.pending_permissions(), 0);
    }

    fn sample_tree() -> Arc<Mutex<ScanTree>> {
        let root = std::path::PathBuf::from("/tmp");
        let key = NodeKey::from_path(&root);
        Arc::new(Mutex::new(ScanTree::new(
            key,
            &root,
            sift_core::TreeConfig::default(),
        )))
    }

    #[test]
    fn granting_one_sibling_keeps_unresolved_or_denied_parent_partial() {
        let mut retained = PermissionBranches::default();
        for sibling in ["a", "b"] {
            for path in ["root", "parent", sibling] {
                retained.add(sibling.into(), path.into());
            }
        }
        retained.granted("a");
        retained.granted("a");
        assert!(!retained.contains("a"));
        for p in ["root", "parent", "b"] {
            assert!(retained.contains(p));
        }
        retained.granted("b");
        assert!(!retained.contains("root"));
    }

    #[test]
    fn preview_cannot_replace_tray_root_or_satisfy_a_daily_pass() {
        let m = ScanManager::new();
        m.simulate_scan(7, false);
        let root = PathBuf::from("/formal");
        let tree = sample_tree();
        *m.completed.lock().unwrap() = Some((7, false));
        *m.last_root.lock().unwrap() = Some(root.clone());
        *m.last_tree.lock().unwrap() = Some(tree.clone());
        let services = AppServices::with_store_for_test(Arc::new(sift_store::Store::in_memory()));
        assert!(crate::schedule::daily_current(&m, 7, &root));
        assert!(!crate::schedule::daily_current(&m, 7, Path::new("/other")));
        let epoch = m.quick.begin();
        assert!(!crate::schedule::daily_current(&m, 7, &root));
        assert!(!crate::schedule::daily_current(&m, epoch, &root));
        assert!(crate::analyze::analyze_current_with(&services, &m).is_err());
        assert_eq!(m.last_root().as_ref(), Some(&root));
        m.quick.close(Some(epoch));
        assert!(Arc::ptr_eq(&tree, &m.last_tree().unwrap()));
        assert!(crate::schedule::daily_current(&m, 7, &root));
        assert!(!crate::schedule::daily_current(&m, epoch, &root));
    }

    #[test]
    fn cleanup_requires_complete_current_readable_scan() {
        let m = ScanManager::new();
        m.simulate_scan(7, false);
        assert!(!m.cleanup_ready(7));
        *m.completed.lock().unwrap() = Some((7, false));
        *m.final_progress.lock().unwrap() = Some(ProgressInfo {
            files: 0,
            dirs: 1,
            bytes: 0,
            total_bytes: 0,
            percent: 100.,
            rate_bytes_per_sec: 0.,
            awaiting: 0,
            denied: 0,
            tracked_nodes: 1,
        });
        assert!(m.cleanup_ready(7));
        assert!(!m.cleanup_ready(6));
        let preview = m.quick.begin();
        assert!(!m.cleanup_ready(7));
        assert!(!m.cleanup_ready(preview));
        m.quick.close(Some(preview));
        assert!(m.cleanup_ready(7));
        assert!(!m.cleanup_ready(preview));
        m.final_progress.lock().unwrap().as_mut().unwrap().denied = 1;
        assert!(!m.cleanup_ready(7));
        m.final_progress.lock().unwrap().as_mut().unwrap().denied = 0;
        m.invalidate_analysis();
        assert!(!m.cleanup_ready(7));
    }

    #[test]
    fn live_changes_reject_stale_analysis_even_during_a_grant() {
        let m = ScanManager::default();
        *m.last_tree.lock().unwrap() = Some(sample_tree());
        m.note_permission_pending();
        m.invalidate_analysis();
        assert!(m.last_tree().is_none());
        assert!(m.analysis_stale());
        assert!(m.last_tree.lock().unwrap().is_some());
        m.note_permission_resolved();
        m.invalidate_analysis();
        assert!(m.last_tree.lock().unwrap().is_none());
    }
    #[test]
    fn releasing_the_scan_tree_drops_tree_and_control() {
        let manager = ScanManager::new();
        let tree = sample_tree();
        *manager.last_tree.lock().unwrap() = Some(Arc::clone(&tree));
        assert!(manager.last_tree().is_some());
        manager.release_scan_tree(&tree);
        assert!(manager.last_tree().is_none());
        assert!(manager.control.lock().unwrap().is_none());
    }

    #[test]
    fn pending_permissions_keep_the_tree_for_post_completion_grants() {
        let manager = ScanManager::new();
        let tree = sample_tree();
        *manager.last_tree.lock().unwrap() = Some(Arc::clone(&tree));
        // A directory was parked pending an authorization decision.
        manager.note_permission_pending();
        assert_eq!(manager.pending_permissions(), 1);
        // The analysis decision must keep the tree resident.
        assert_ne!(manager.pending_permissions(), 0);
        manager.release_scan_tree(&tree);
        assert!(manager.last_tree().is_some());
        // The user grants the card; the refresh re-settles the directory and
        // the pump reports the resolution. The next analysis may release.
        manager.note_permission_resolved();
        assert_eq!(manager.pending_permissions(), 0);
        manager.release_scan_tree(&tree);
        assert!(manager.last_tree().is_none());
    }

    #[test]
    fn a_scan_without_pending_permissions_releases_after_analysis() {
        let manager = ScanManager::new();
        let tree = sample_tree();
        *manager.last_tree.lock().unwrap() = Some(Arc::clone(&tree));
        assert_eq!(manager.pending_permissions(), 0);
        manager.release_scan_tree(&tree);
        assert!(manager.last_tree().is_none());
    }

    #[test]
    fn a_still_running_scan_is_never_released() {
        let manager = ScanManager::new();
        let tree = sample_tree();
        *manager.last_tree.lock().unwrap() = Some(Arc::clone(&tree));
        // A mid-scan refresh analysis must not shut the coordinator down.
        manager.running.store(true, Ordering::SeqCst);
        manager.release_scan_tree(&tree);
        assert!(manager.last_tree().is_some());
        manager.running.store(false, Ordering::SeqCst);
        manager.release_scan_tree(&tree);
        assert!(manager.last_tree().is_none());
    }

    #[test]
    fn releasing_does_not_kill_a_replacement_scan() {
        let manager = ScanManager::new();
        let old_tree = sample_tree();
        let new_tree = sample_tree();
        *manager.last_tree.lock().unwrap() = Some(Arc::clone(&new_tree));
        // A stale analysis that ran against the old tree must not release the
        // replacement scan's tree.
        manager.release_scan_tree(&old_tree);
        assert!(manager.last_tree().is_some());
        assert!(Arc::ptr_eq(&manager.last_tree().unwrap(), &new_tree,));
    }

    #[test]
    fn permission_accounting_never_underflows_and_tracks_the_current_epoch() {
        let manager = ScanManager::new();
        manager.current_epoch.store(7, Ordering::SeqCst);
        assert!(manager.is_current_epoch(7));
        assert!(!manager.is_current_epoch(5));
        manager.note_permission_pending();
        assert_eq!(manager.pending_permissions(), 1);
        manager.note_permission_resolved();
        assert_eq!(manager.pending_permissions(), 0);
        // An extra resolution (a straggler or a double event) never underflows.
        manager.note_permission_resolved();
        assert_eq!(manager.pending_permissions(), 0);
    }

    // ---- end-to-end: real engine + pump-equivalent accounting ---------------

    #[cfg(unix)]
    extern "C" {
        fn geteuid() -> u32;
    }

    /// chmod-based permission tests are meaningless for root, which bypasses
    /// mode bits.
    #[cfg(unix)]
    fn running_as_root() -> bool {
        unsafe { geteuid() == 0 }
    }

    #[cfg(unix)]
    #[test]
    fn deep_denial_blocks_cleanup_without_a_permission_card() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return;
        }
        let root = std::env::temp_dir().join(format!("sift-deep-denied-{}", std::process::id()));
        let mut locked = root.clone();
        for _ in 0..100 {
            locked.push("d");
        }
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0)).unwrap();
        let scan = ScanEngine::new()
            .scan(ScanRequest::new(ScanId(7), &root))
            .unwrap();
        let progress = loop {
            if let ScanEvent::Finished {
                outcome, progress, ..
            } = scan.events.recv().unwrap()
            {
                assert_eq!(outcome, ScanOutcome::Completed);
                break build_progress(&scan, progress, 0);
            }
        };
        scan.control().shutdown();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!((progress.denied, progress.awaiting), (1, 0));
        let manager = ScanManager::new();
        manager.simulate_scan(7, false);
        *manager.completed.lock().unwrap() = Some((7, false));
        *manager.final_progress.lock().unwrap() = Some(progress);
        assert!(!manager.cleanup_ready(7));
    }

    #[cfg(unix)]
    #[test]
    fn a_pending_authorization_holds_the_tree_until_the_post_completion_grant_resolves() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return;
        }

        let base = std::env::temp_dir().join(format!("sift-grant-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("keep.bin"), vec![0u8; 200]).unwrap();
        let locked = base.join("x");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("data.bin"), vec![0u8; 400]).unwrap();
        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&locked, perms).unwrap();

        let scan_id = ScanId(21);
        let engine = sift_scan::ScanEngine::with_workers(2);
        let handle = engine
            .scan(sift_core::ScanRequest::new(scan_id, base.clone()))
            .unwrap();
        let manager = ScanManager::new();
        manager.current_epoch.store(scan_id.0, Ordering::SeqCst);
        let tree = Arc::clone(&handle.tree);
        *manager.last_tree.lock().unwrap() = Some(Arc::clone(&tree));

        // Drive the pump-equivalent accounting until the main walk finishes.
        let mut requested_key: Option<String> = None;
        let mut awaiting: std::collections::HashSet<String> = std::collections::HashSet::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        'pump: loop {
            assert!(
                std::time::Instant::now() < deadline,
                "scan did not finish in time"
            );
            match handle
                .events
                .recv_timeout(std::time::Duration::from_millis(100))
            {
                Ok(ScanEvent::PermissionRequested { key, .. }) => {
                    awaiting.insert(key.to_string());
                    manager.note_permission_pending();
                    requested_key = Some(key.to_string());
                }
                Ok(ScanEvent::DirectoryClosed { key, status, .. }) => {
                    // Only a directory that actually had a pending card is a
                    // resolution (mirrors the real pump's awaiting set).
                    let key_text = key.to_string();
                    if status != DirCloseStatus::Awaiting
                        && awaiting.remove(&key_text)
                        && manager.is_current_epoch(scan_id.0)
                    {
                        manager.note_permission_resolved();
                    }
                }
                Ok(ScanEvent::Finished { progress, .. }) => {
                    let info = build_progress(&handle, progress, 0);
                    assert_eq!(info.awaiting, 1);
                    assert_eq!(info.files, 1);
                    break 'pump;
                }
                Ok(_) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("scan disconnected early")
                }
            }
        }

        // The locked directory is still awaiting: the analysis decision must
        // keep the tree (and the lingering coordinator) resident.
        assert_eq!(manager.pending_permissions(), 1);
        manager.release_scan_tree(&tree);
        assert!(
            manager.last_tree().is_some(),
            "a pending authorization keeps the tree for the grant flow"
        );

        // Post-completion grant: restore access, resolve, drain to refresh.
        let mut perms = std::fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&locked, perms).unwrap();
        let key = requested_key.expect("a permission request must have arrived");
        handle
            .control()
            .resolve_permission(key, true, None)
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut refreshed = false;
        while std::time::Instant::now() < deadline {
            match handle
                .events
                .recv_timeout(std::time::Duration::from_millis(100))
            {
                Ok(ScanEvent::DirectoryClosed { key, status, .. }) => {
                    let key_text = key.to_string();
                    if status != DirCloseStatus::Awaiting
                        && awaiting.remove(&key_text)
                        && manager.is_current_epoch(scan_id.0)
                    {
                        manager.note_permission_resolved();
                    }
                }
                Ok(ScanEvent::RefreshFinished { .. }) => {
                    refreshed = true;
                    break;
                }
                Ok(_) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(refreshed, "the grant must complete a refresh walk");
        assert_eq!(
            manager.pending_permissions(),
            0,
            "the resolved directory frees the tree"
        );
        manager.release_scan_tree(&tree);
        assert!(manager.last_tree().is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Probe the on-demand child-read path on a large index (item 138 browse
    /// latency budget: a single `scan_children` round trip should stay well
    /// under 10 ms). Run with `cargo test -p sift --lib -- --ignored
    /// scan_children_latency_probe --nocapture`; needs a couple of seconds.
    #[test]
    #[ignore]
    fn scan_children_latency_probe() {
        use sift_store::FolderIndex;

        // Build a wide index of ~1M directories (fan-out 10, 6 levels) with
        // measured sizes, mirroring a post-scan FolderIndex.
        let index = FolderIndex::default();
        let mut nodes = Vec::new();
        const FANOUT: usize = 10;
        const LEVELS: u32 = 6;
        // Root plus every level's fan-out expansion (geometric sum).
        let mut paths: Vec<String> = vec!["/".to_string()];
        let mut level_start = 0usize;
        for _level in 1..=LEVELS {
            let end = paths.len();
            for parent in level_start..end {
                for child in 0..FANOUT {
                    paths.push(join_path(&paths[parent], &format!("d{child}")));
                }
            }
            level_start = end;
        }
        let total_paths = paths.len();
        for (i, path) in paths.iter().enumerate() {
            let parent = if i == 0 {
                None
            } else {
                let slash = path.rfind('/').unwrap();
                // A single leading slash (a direct child of the root) means
                // the parent is the volume root itself.
                if slash == 0 {
                    Some("/".to_string())
                } else {
                    Some(path[..slash].to_string())
                }
            };
            let size = (i as u64 % 1_000_000_000) + 1;
            nodes.push(sift_store::ScanNode {
                path: path.clone(),
                parent,
                is_dir: true,
                size: Some(size),
                exact: true,
            });
        }
        // Apply in chunks so the tree is registered progressively.
        for chunk in nodes.chunks(200_000) {
            index.apply_scan_nodes(chunk);
        }

        // Time 1000 `children` reads at a mid-depth folder, the dominant cost
        // of one `scan_children` reply (plus the size overlay it does).
        let probe = format!("/d0/d0/d0");
        let started = std::time::Instant::now();
        let mut count = 0usize;
        for _ in 0..1000 {
            count += index.children(&probe).len();
        }
        let per_read_us = started.elapsed().as_micros() as f64 / 1000.0;
        println!(
            "scan_children probe: {} children/folder, {:.0} µs per children() read ({} folders indexed, {} total)",
            count as f64 / 1000.0,
            per_read_us,
            total_paths,
            nodes.len()
        );
        // The budget is 10 ms per round trip; even an order of magnitude of
        // serialization/transport margin keeps this far inside.
        assert!(per_read_us < 10_000.0, "children() took {per_read_us} µs");
    }
}
