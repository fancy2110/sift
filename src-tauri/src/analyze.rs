//! Tauri commands for the analysis, persistence and monitoring layers.
//!
//! This is where the three product requirements meet the Tauri front end:
//!
//! 1. [`analyze_current`] judges the scanned tree — rebuildable caches, stale
//!    files, installers, duplicates — and returns a safety level, a confidence,
//!    and a reason for each candidate. When a remote provider is configured and
//!    consented to, the content-dependent candidates are reviewed by it through
//!    the same guardrails the native front end uses.
//! 2. The conclusions are written to the local store, so the definitively
//!    cleanable list survives a restart and feeds habit mining.
//! 3. [`monitor_status`] / [`start_monitor`] / [`stop_monitor`] expose the
//!    background watch whose policy can clean approved items unattended.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sift_analyze::cleanup::{display_command, plan_for};
use sift_analyze::{
    redact_path, Adjudicator, AnalysisPolicy, AnalysisStage, Analyzer, Decision, DecisionOutcome,
    Reason, RuleAdjudicator, Safety, VerdictSource,
};
use sift_monitor::{CleanupSource, Monitor, MonitorEvent};
use sift_store::{AutoCleanMode, Store, StoreWarning};
use tauri::{AppHandle, Manager, State};

use crate::scanner::ScanManager;

/// What the front end needs to know about one item from the last analysis.
#[derive(Debug, Clone)]
struct ReportItem {
    epoch: u64,
    identity: Option<String>,
    key: sift_core::NodeKey,
    name: String,
    display_path: String,
    is_dir: bool,
    /// Reclaimable (physical-preferred) bytes: display and session accounting.
    size: u64,
    /// Logical bytes (`st_size`), which is what a fingerprint must compare
    /// against: `fingerprint_still_matches` stats the path and reads
    /// `meta.len()`. Using `size` here rejected every ordinary file, because
    /// on APFS `blocks * 512` exceeds `st_size` for almost any file.
    fingerprint_size: u64,
    mtime_ms: i64,
    kind_token: String,
    safety: Safety,
}

/// Services the analysis commands need: durable state and the running monitor.
pub struct AppServices {
    pub store: Arc<Store>,
    pub monitor: Mutex<Option<sift_monitor::MonitorControl>>,
    /// Warnings collected while loading the store, drained by the front end.
    pub warnings: Mutex<Vec<StoreWarning>>,
    /// Set by the install-directory watcher; forces the next analysis to
    /// re-inventory instead of reusing the five-minute cache.
    pub environment_dirty: Arc<AtomicBool>,
    /// Items from the most recent analysis keyed by real path, so a cleanup can
    /// tell an explicitly confirmed review item from an unknown path.
    last_report: Mutex<HashMap<PathBuf, ReportItem>>,
    /// Cancellation flag for the currently running *interactive* cleanup.
    /// `None` when no interactive cleanup is in flight; automatic/scheduled
    /// cleanups never install a token and therefore cannot be cancelled by the
    /// UI (the user is not waiting on them and may not be present).
    cleanup_cancel: Mutex<Option<sift_platform::trash::TrashCancel>>,
}

impl AppServices {
    pub fn new() -> Self {
        let open_started = std::time::Instant::now();
        let (store, warnings) = Store::open_default();
        crate::startup_trace::mark(&format!(
            "services:store-open ({} ms)",
            open_started.elapsed().as_millis()
        ));
        Self {
            store: Arc::new(store),
            monitor: Mutex::new(None),
            warnings: Mutex::new(warnings),
            environment_dirty: Arc::new(AtomicBool::new(false)),
            last_report: Mutex::new(HashMap::new()),
            cleanup_cancel: Mutex::new(None),
        }
    }

    pub fn store(&self) -> Arc<Store> {
        Arc::clone(&self.store)
    }

    pub fn monitor_running(&self) -> bool {
        self.monitor
            .lock()
            .unwrap()
            .as_ref()
            .map(|handle| handle.is_running())
            .unwrap_or(false)
    }

    /// Test-only construction over an explicit store (typically
    /// [`Store::in_memory`]), so tests never open the platform data directory.
    #[cfg(test)]
    pub(crate) fn with_store_for_test(store: Arc<Store>) -> Self {
        Self {
            store,
            monitor: Mutex::new(None),
            warnings: Mutex::new(Vec::new()),
            environment_dirty: Arc::new(AtomicBool::new(false)),
            last_report: Mutex::new(HashMap::new()),
            cleanup_cancel: Mutex::new(None),
        }
    }
}

impl Default for AppServices {
    fn default() -> Self {
        Self::new()
    }
}

// ---- DTOs ------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FindingDto {
    pub fingerprint: String,
    pub id: String,
    pub name: String,
    pub path: String,
    pub display_path: String,
    pub size: u64,
    pub is_dir: bool,
    /// `safe` | `review` | `keep`.
    pub safety: String,
    pub confidence: f32,
    /// For a local verdict this is a translation key; for a model's verdict it
    /// is ready-to-display text. `reason_kind` says which.
    pub reason: String,
    pub reason_kind: String,
    pub reason_params: Vec<String>,
    pub source: String,
    pub kind: String,
    /// Remembered as definitively cleanable.
    pub known_cleanable: bool,
    /// Approved for unattended cleanup.
    pub approved_for_auto: bool,
    /// Toolchain-native command preferred for cleanup, when one exists.
    pub cleanup_command: Option<String>,
    /// How the item is cleaned: nativeCommand | trashItem | emptyTrash.
    pub cleanup_method: String,
    /// Deletion impact: translation key for local verdicts, ready text for a
    /// model's verdict.
    pub impact: String,
    pub impact_kind: String,
    pub impact_params: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalysisSummaryDto {
    pub findings: Vec<FindingDto>,
    pub changed_dirs: Vec<PathBuf>,
    pub reclaimable_bytes: u64,
    pub safe_bytes: u64,
    pub known_cleanable_bytes: u64,
    pub source_counts: BTreeMap<String, usize>,
    /// Whether a remote adjudicator took part.
    pub used_remote: bool,
    /// A provider that is configured but not consented to, so the UI can ask.
    pub remote_needs_consent: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorStatusDto {
    pub running: bool,
    pub enabled: bool,
    pub auto_mode: String,
    pub cleanable_items: usize,
    pub auto_eligible_items: usize,
    pub auto_eligible_bytes: u64,
    pub last_level: String,
    pub last_available_bytes: u64,
    pub last_total_bytes: u64,
    pub scheduled_cleanup_enabled: bool,
    pub scheduled_hour: u32,
    pub scheduled_auto_execute: bool,
    /// Directories that must never be cleaned.
    pub protected_paths: Vec<String>,
    /// `trash` | `delete`
    pub cleanup_method: String,
}

// ---- commands --------------------------------------------------------------

/// Analyze the most recent scan and persist the conclusions.
#[tauri::command]
pub async fn analyze_current(
    app: tauri::AppHandle,
) -> Result<AnalysisSummaryDto, String> {
    // Analysis walks the scan tree and may probe the environment; keep it off
    // the main thread so the first screen and cleanups never freeze.
    tauri::async_runtime::spawn_blocking(move || {
        let services = app.state::<AppServices>();
        let manager = app.state::<ScanManager>();
        analyze_current_with(&services, &manager)
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Analyse the last scan with concrete services, callable from non-command code.
pub(crate) fn analyze_current_with(
    services: &AppServices,
    manager: &ScanManager,
) -> Result<AnalysisSummaryDto, String> {
    let epoch = manager.epoch();
    if manager.quick.active() || !crate::quick_view::ScanPurpose::Formal.formal(epoch) {
        return Err("err.noScanYet".into());
    }
    let tree = manager
        .last_tree()
        .ok_or_else(|| "err.noScanYet".to_string())?;
    // Pending authorization decisions are what keep the tree alive after this
    // analysis: read them at the start so a card resolved while the analysis
    // runs cannot free the tree under an in-flight refresh walk.
    let pending_at_start = manager.pending_permissions();

    let settings = services.store.settings();
    let policy = AnalysisPolicy {
        min_candidate_bytes: settings.analysis.min_candidate_bytes,
        include_files: settings.analysis.include_files,
        ..AnalysisPolicy::default()
    }
    .with_min_bytes(settings.analysis.min_candidate_bytes);

    let analyzer = Analyzer::new(policy, dirs_home());
    let adjudicator = build_adjudicator(services);
    let used_remote = adjudicator.is_remote();

    // Refresh the environment snapshot for this analysis. Inventory is bounded
    // and read-only; a failure only leaves the context empty, never fails the
    // analysis. A five-minute cache keeps repeated analyses from re-probing
    // every app and package manager.
    let roots: Vec<PathBuf> = manager.last_root().into_iter().collect();
    let home = dirs_home();
    let cached = services.store.environment();
    let roots_redacted: Vec<String> = roots
        .iter()
        .map(|root| sift_apps::redact_path(root, home.as_deref()))
        .collect();
    let now = now_ms();
    let environment_changed = services.environment_dirty.swap(false, Ordering::Relaxed);
    let use_cached = !environment_changed
        && cached.updated_at_ms > 0
        && now.saturating_sub(cached.updated_at_ms) < 5 * 60 * 1000
        && cached.context.roots == roots_redacted
        && !cached.context.is_empty();
    let (context, hints) = if use_cached {
        (cached.context, cached.hints)
    } else {
        let context = sift_apps::detect(&roots, home.as_deref());
        let hints = sift_apps::hints_for(&context);
        (context, hints)
    };

    let mut report = {
        let mut guard = tree.lock().map_err(|err| err.to_string())?;
        analyzer.analyze_with_context(
            &*adjudicator,
            &mut guard,
            now_ms(),
            Some(&context),
            |_stage, _done, _total| {},
        )
    };

    // The scan may have been superseded while local or remote analysis ran.
    let _publish = manager.start_gate.lock().unwrap();
    if !manager.is_current_epoch(epoch) || manager.analysis_stale() {
        return Err("err.noScanYet".into());
    }
    // A recommendation the user removed from the delete queue must not come
    // back: drop it before it is persisted or turned into a finding. The
    // dismissal is keyed by path, so a rebuilt cache at the same path stays
    // dismissed too.
    let dismissed = services.store.dismissed_findings();
    if !dismissed.is_empty() {
        report
            .items
            .retain(|item| !dismissed.contains(&item.candidate.key));
    }

    // The scan tree is only needed to run this analysis; once the report is
    // in hand, release it (and the lingering coordinator) so the arena tree
    // is not pinned in memory until the next scan. Browsing and sizes keep
    // working from the Store snapshot. The tree stays while the scan is still
    // walking (a mid-scan refresh analysis) or while any authorization
    // decision is pending: the user may still grant a card after the scan
    // finished, and that refresh + re-analysis needs it.
    if pending_at_start == 0 && !manager.is_running() {
        manager.release_scan_tree(&tree);
    }

    // The scan's shared index is final: spill the FolderIndex to its SQLite
    // runtime index so a full-volume tree (≈2.9 GiB resident) drops to a
    // bounded LRU cache. Skipped while a scan is still walking (a mid-scan
    // refresh analysis must not stall the pump on the spill write barrier).
    if !manager.is_running() {
        services.store.spill_folders();
    }

    // Requirement 2: persist what is definitively cleanable plus the verdicts.
    let folders = services.store.folders();
    // A change may have arrived during analysis. Keep the scan snapshot
    // available for inspection but never persist affected verdicts.
    let mut changed = Vec::new();
    if folders.has_changed_dirs() {
        for item in std::mem::take(&mut report.items) {
            if folders.overlaps_change(&item.candidate.path) {
                changed.push(item);
            } else {
                report.items.push(item);
            }
        }
    }
    services.store.record_analysis(&report, now_ms());
    folders.mark_analysis_invalid(false);

    // Merge model-proposed maintenance into the catalog hints. The model can
    // refine the explanation of an existing action, but cannot invent a new
    // command or change the catalog's disposition.
    let mut hints = hints;
    for model_hint in std::mem::take(&mut report.maintenance) {
        if let Some(existing) = hints.iter_mut().find(|hint| hint.id == model_hint.id) {
            existing.model_reason = model_hint.model_reason;
            existing.model_impact = model_hint.model_impact;
        } else {
            hints.push(model_hint);
        }
    }
    services.store.record_environment(context, hints, now_ms());
    let _ = services.store.flush_if_dirty();

    let cleanable = services.store.cleanable();
    let mut findings: Vec<_> = {
        // Merge the fresh report into the remembered path map instead of
        // replacing it. Clearing first made every item that disappeared from
        // one analysis (a different focus subtree, a transient enumeration
        // error, a rule threshold change) temporarily un-cleanable: the user
        // sees the row from a previous scan but the cleanup guard refuses an
        // "unknown path". Old entries are only evicted when their path shows
        // up in a new report with a different verdict, so stale safety claims
        // can never survive an explicit re-analysis.
        let mut last_report = services.last_report.lock().unwrap();
        for item in &report.items {
            last_report.insert(
                item.candidate.path.clone(),
                ReportItem {
                    epoch,
                    identity: object_identity(&item.candidate.path),
                    key: item.candidate.key,
                    name: item.candidate.name.clone(),
                    display_path: item.candidate.display_path.clone(),
                    is_dir: item.candidate.is_dir,
                    size: item.candidate.reclaimable(),
                    fingerprint_size: item.candidate.size.logical,
                    mtime_ms: item.candidate.mtime_ms,
                    kind_token: item.candidate.kind.token().to_string(),
                    safety: item.verdict.safety,
                },
            );
        }
        report
            .sorted_by_size()
            .into_iter()
            .map(|item| {
                finding_dto(
                    item,
                    &cleanable,
                    last_report[&item.candidate.path].fingerprint(),
                )
            })
            .collect()
    };

    // Snapshot-only rows never enter the executable report or totals.
    // Send the change boundaries with them, even if the watcher event is
    // still queued behind the command response.
    for item in changed {
        let mut finding = finding_dto(&item, &cleanable, String::new());
        finding.known_cleanable = false;
        finding.approved_for_auto = false;
        findings.push(finding);
    }
    Ok(AnalysisSummaryDto {
        findings,
        changed_dirs: folders.changed_dirs(),
        reclaimable_bytes: report.reclaimable(),
        safe_bytes: report.safe_bytes(),
        known_cleanable_bytes: cleanable.total_bytes(),
        source_counts: report.source_counts.clone(),
        used_remote,
        remote_needs_consent: remote_configured_without_consent(services),
    })
}

/// The persisted known-cleanable list.
#[tauri::command]
pub fn list_cleanable(
    services: State<'_, AppServices>,
    manager: State<'_, ScanManager>,
) -> Vec<FindingDto> {
    if manager.analysis_stale() || services.store.folders().analysis_blocked() {
        return Vec::new();
    }
    let cleanable = services.store.cleanable();
    let mut entries: Vec<FindingDto> = cleanable
        .entries()
        .iter()
        .map(|entry| FindingDto {
            fingerprint: format!("{}:{}", entry.fingerprint.size, entry.fingerprint.mtime_ms),
            id: entry.key().to_string(),
            name: entry.name.clone(),
            path: entry.path.to_string_lossy().into_owned(),
            display_path: entry.display_path.clone(),
            size: entry.size,
            is_dir: entry.fingerprint.is_dir,
            safety: safety_token(entry.safety).to_string(),
            confidence: entry.confidence,
            reason: describe_reason(&entry.reason),
            reason_kind: reason_kind(&entry.reason).to_string(),
            reason_params: reason_params(&entry.reason),
            source: entry.source.label(),
            kind: entry.kind_token.clone(),
            known_cleanable: true,
            approved_for_auto: entry.approved_for_auto,
            cleanup_command: entry.cleanup_command.clone(),
            cleanup_method: entry.cleanup_method.clone(),
            impact: describe_reason(&entry.impact),
            impact_kind: reason_kind(&entry.impact).to_string(),
            impact_params: reason_params(&entry.impact),
        })
        .collect();
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.size));
    entries
}

/// Approve or revoke unattended cleanup for one remembered entry.
#[tauri::command]
pub fn set_cleanable_approval(
    services: State<'_, AppServices>,
    id: String,
    approved: bool,
) -> Result<bool, String> {
    let key = sift_core::NodeKey::from_hex(&id).ok_or_else(|| "err.invalidNodeId".to_string())?;
    let changed = services.store.set_auto_approval(key, approved);
    let _ = services.store.flush_if_dirty();
    Ok(changed)
}

/// Approve every structural (non-model) conclusion at once.
#[tauri::command]
pub fn approve_structural(services: State<'_, AppServices>) -> usize {
    let approved = services.store.approve_all_structural();
    let _ = services.store.flush_if_dirty();
    approved
}

/// Forget one remembered entry.
#[tauri::command]
pub fn forget_cleanable(services: State<'_, AppServices>, id: String) -> Result<bool, String> {
    let key = sift_core::NodeKey::from_hex(&id).ok_or_else(|| "err.invalidNodeId".to_string())?;
    let removed = services.store.forget_cleanable(key);
    let _ = services.store.flush_if_dirty();
    Ok(removed)
}

/// Stop recommending a path the user removed from the delete queue (or clear
/// that memory when they add it back).
#[tauri::command]
pub fn set_finding_dismissed(
    services: State<'_, AppServices>,
    path: String,
    dismissed: bool,
) -> Result<(), String> {
    let key = sift_core::NodeKey::from_path(std::path::Path::new(&path));
    services.store.set_finding_dismissed(key, dismissed);
    if dismissed {
        // Also leave the persisted cleanable list so the scheduler cannot pick
        // it up; the in-session report stays, so an explicit re-check can
        // still delete it.
        services.store.forget_cleanable(key);
    }
    let _ = services.store.flush_if_dirty();
    Ok(())
}

// Supplement the existing size/mtime guard so an inode replacement cannot
// inherit approval on Unix even when the timestamps and size are identical.
fn object_identity(path: &std::path::Path) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(format!(
            "{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec()
        ))
    }
    #[cfg(not(unix))]
    {
        metadata.created().ok().map(|time| format!("{time:?}"))
    }
}

impl ReportItem {
    fn fingerprint(&self) -> String {
        format!(
            "{}:{}:{}",
            self.fingerprint_size,
            self.mtime_ms,
            self.identity.as_deref().unwrap_or_default()
        )
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewedItem {
    path: String,
    fingerprint: String,
    size: u64,
    is_dir: bool,
    safety: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewedBatch {
    #[serde(default)]
    purpose: crate::quick_view::ScanPurpose,
    revision: u64,
    epoch: u64,
    root: PathBuf,
    setting: String,
    permanent: bool,
    items: Vec<ReviewedItem>,
}

#[derive(Serialize)]
pub struct CleanupReceipt {
    method: String,
    results: Vec<crate::cleanup::DeleteResultItem>,
}

const MANUAL_MARK_KIND: &str = "userMarked";

impl ReviewedBatch {
    fn admitted(&self, manager: &ScanManager) -> bool {
        self.purpose.formal(self.epoch)
            && manager.cleanup_ready(self.epoch)
            && manager.last_root().as_ref() == Some(&self.root)
    }

    fn validate(
        &self,
        report: &HashMap<PathBuf, ReportItem>,
        setting: &str,
        protected: &[String],
    ) -> Result<Vec<String>, String> {
        self.validate_items(report, setting, protected, None)
    }

    /// Called under start_gate, with the watcher cursor captured at submit.
    fn manual_paths(
        &self,
        manager: &ScanManager,
        watch: &crate::watcher::FsWatcherState,
        roots: &[PathBuf],
        report: &HashMap<PathBuf, ReportItem>,
        settings: &sift_store::MonitorSettings,
        folders: &sift_store::FolderIndex,
    ) -> Result<Vec<String>, String> {
        if !manual_admitted(
            self.purpose,
            self.epoch,
            &self.root,
            manager.is_running(),
            manager.quick.active(),
            watch.revision.load(Ordering::Acquire),
            watch.stale.load(Ordering::Acquire),
            self.revision,
            roots,
        ) {
            return Err("home.scan.outdated".into());
        }
        let paths = self.validate_manual(
            report,
            &settings.cleanup_method,
            &settings.protected_paths,
            manager.epoch(),
        )?;
        if paths
            .iter()
            .any(|p| manual_change_conflict(folders, p.as_ref(), manager.epoch()))
        {
            return Err("home.scan.outdated".into());
        }
        Ok(paths)
    }

    /// Validate a manual batch against the mark-time fingerprints. Every item
    /// must have been registered by `mark_path`; its live fingerprint and
    /// identity remain authoritative across scan epochs.
    fn validate_manual(
        &self,
        report: &HashMap<PathBuf, ReportItem>,
        setting: &str,
        protected: &[String],
        _current_epoch: u64,
    ) -> Result<Vec<String>, String> {
        self.validate_items(report, setting, protected, Some(self.epoch))
    }

    fn validate_items(
        &self,
        report: &HashMap<PathBuf, ReportItem>,
        setting: &str,
        protected: &[String],
        manual_epoch: Option<u64>,
    ) -> Result<Vec<String>, String> {
        if self.items.is_empty() || setting != self.setting || (self.permanent && setting != "delete")
        {
            return Err("err.deleteNotConfirmed".into());
        }
        let expected_epoch = match manual_epoch {
            Some(epoch) => {
                if self.purpose != crate::quick_view::ScanPurpose::Manual || self.epoch != epoch {
                    return Err("err.deleteNotConfirmed".into());
                }
                epoch
            }
            None => {
                if !self.purpose.formal(self.epoch) {
                    return Err("err.deleteNotConfirmed".into());
                }
                self.epoch
            }
        };
        let mut seen = std::collections::HashSet::new();
        for reviewed in &self.items {
            let path = std::path::Path::new(&reviewed.path);
            let item = report.get(path).ok_or("err.deleteNotConfirmed")?;
            if !path.is_absolute()
                || !path.starts_with(&self.root)
                || path == self.root
                || path
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
                || !seen.insert(path)
                || protected
                    .iter()
                    .any(|dir| path.starts_with(dir) || std::path::Path::new(dir).starts_with(path))
                || item.safety == Safety::Keep
                || safety_token(item.safety) != reviewed.safety
                || item.size != reviewed.size
                || item.is_dir != reviewed.is_dir
                || (item.epoch != expected_epoch
                    && !(manual_epoch.is_some() && item.kind_token == MANUAL_MARK_KIND))
                || item.identity.is_none()
                || reviewed.fingerprint != item.fingerprint()
                || (item.kind_token == "trash" && !self.permanent)
                || (manual_epoch.is_some()
                    && (item.kind_token != MANUAL_MARK_KIND
                        || item.safety != Safety::Review
                        || reviewed.safety != "review"))
            {
                return Err("err.deleteNotConfirmed".into());
            }
        }
        if seen
            .iter()
            .any(|path| path.ancestors().skip(1).any(|parent| seen.contains(parent)))
        {
            return Err("err.deleteNotConfirmed".into());
        }
        Ok(self.items.iter().map(|item| item.path.clone()).collect())
    }
}

/// Admission for a manual-only batch made without a completed scan. It binds
/// the current epoch, a mounted scope root, a quiet watcher revision and a
/// non-running scan; the item-level `mark_path` fingerprint/identity checks
/// happen on admission and again immediately before removal.
#[allow(clippy::too_many_arguments)]
fn manual_admitted(
    purpose: crate::quick_view::ScanPurpose,
    epoch: u64,
    root: &std::path::Path,
    running: bool,
    quick_active: bool,
    watch_revision: u64,
    watch_stale: bool,
    revision: u64,
    allowed_roots: &[PathBuf],
) -> bool {
    purpose == crate::quick_view::ScanPurpose::Manual
        && epoch < crate::quick_view::PREVIEW_BASE
        && root.is_absolute()
        && allowed_roots.iter().any(|allowed| allowed == root)
        && !running
        && !quick_active
        && !watch_stale
        && watch_revision == revision
}

/// Wait for an in-flight watcher pass to finish before manual admission.
/// Called without `start_gate`, because the watcher needs that gate to commit
/// the listing it is reading. A persistent stale flag rejects the batch.
fn wait_for_watcher_quiet(
    watch: &crate::watcher::FsWatcherState,
    deadline: std::time::Instant,
) -> bool {
    while watch.stale.load(Ordering::Acquire) {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    true
}

/// Before the first scan, a change in the parent listing can be the
/// creation of the marked directory itself. Still require the live object
/// checks below and never waive conflicts within the selected subtree.
fn manual_change_conflict(
    folders: &sift_store::FolderIndex,
    path: &std::path::Path,
    epoch: u64,
) -> bool {
    folders.rejected_conflicts(path)
        || if epoch == 0 {
            folders.changed_within(path)
        } else {
            folders.overlaps_change(path)
        }
}

struct CleanupGuard<'a>(&'a Mutex<Option<sift_platform::trash::TrashCancel>>);

impl Drop for CleanupGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().take();
    }
}

fn cleanup_scope_verified(folders: &sift_store::FolderIndex, root: &std::path::Path) -> bool {
    root.to_str().is_some_and(|path| {
        let view = folders.size(path);
        view.exact && view.verified
    }) && !folders.has_rejected_under(root)
        && !folders.review_blocked()
}

/// Admit a reviewed snapshot on the blocking worker. Never re-read the
/// removal method or substitute a remembered verdict after admission.
#[tauri::command]
pub async fn clean_paths(app: AppHandle, batch: ReviewedBatch) -> Result<CleanupReceipt, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let services = app.state::<AppServices>();
        let manager = app.state::<ScanManager>();
        let watch = app.state::<crate::watcher::FsWatcherState>();
        let store = services.store();
        let cancel = sift_platform::trash::TrashCancel::new();
        let manual = batch.purpose == crate::quick_view::ScanPurpose::Manual;
        // Volume enumeration can touch every mounted file system; do it before
        // taking the start gate or the report lock.
        let mut manual_roots: Vec<PathBuf> = if manual {
            sift_platform::volume::list_volumes()
                .into_iter()
                .map(|volume| volume.mount_point)
                .collect()
        } else {
            Vec::new()
        };
        let (report, paths) = {
            // A timer-only check can finish without advancing the revision.
            // Wait outside the gate and never adopt a newer cursor here.
            let wait = manual && batch.epoch == 0;
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1200);
            let _gate = loop {
                if wait && !wait_for_watcher_quiet(&watch, deadline) {
                    return Err("home.scan.outdated".into());
                }
                let gate = manager.start_gate.lock().unwrap();
                if !wait || !watch.stale.load(Ordering::Acquire) {
                    break gate;
                }
                if std::time::Instant::now() >= deadline {
                    return Err("home.scan.outdated".into());
                }
            };
            let folders = store.folders();
            let settings = store.settings().monitor;
            if manual {
                if let Some(root) = manager.last_root() {
                    if !manual_roots.contains(&root) {
                        manual_roots.push(root);
                    }
                }
            }
            let report = services.last_report.lock().unwrap();
            let paths = if manual {
                batch.manual_paths(
                    &manager,
                    &watch,
                    &manual_roots,
                    &report,
                    &settings,
                    &folders,
                )?
            } else {
                if !batch.admitted(&manager)
                    || watch.stale.load(Ordering::Acquire)
                    || watch.revision.load(Ordering::Acquire) != batch.revision
                    || !cleanup_scope_verified(&folders, &batch.root)
                {
                    return Err("home.scan.outdated".into());
                }
                let paths =
                    batch.validate(&report, &settings.cleanup_method, &settings.protected_paths)?;
                if paths.iter().any(|p| folders.overlaps_change(p.as_ref())) {
                    return Err("home.scan.outdated".into());
                }
                paths
            };
            let mut active = services.cleanup_cancel.lock().unwrap();
            if active.is_some() {
                return Err("err.deleteNotConfirmed".into());
            }
            *active = Some(cancel.clone());
            let selected = paths
                .iter()
                .map(|text| {
                    let path = PathBuf::from(text);
                    let item = report[&path].clone();
                    (path, item)
                })
                .collect();
            (selected, paths)
        };
        let _guard = CleanupGuard(&services.cleanup_cancel);
        let results = perform_cleanup_with(
            &store,
            &report,
            &paths,
            false,
            (!batch.permanent).then_some(&cancel),
            Some(batch.permanent),
            manual,
            manager.epoch(),
        );
        Ok(CleanupReceipt {
            method: if batch.permanent { "delete" } else { "trash" }.into(),
            results,
        })
    })
    .await
    .map_err(|_| "err.cleanupInterrupted".to_string())?
}

/// Ask the running interactive cleanup to stop after its current item.
/// Returns true when a cleanup was in flight to stop.
#[tauri::command]
pub fn cancel_cleanup(services: State<'_, AppServices>) -> bool {
    services
        .cleanup_cancel
        .lock()
        .unwrap()
        .as_ref()
        .map(|cancel| {
            cancel.cancel();
            true
        })
        .unwrap_or(false)
}

/// Run the blocking cleanup on a blocking-task thread, never on the async
/// runtime thread or the platform main thread.
async fn cleanup_off_thread(
    store: Arc<Store>,
    last_report: HashMap<PathBuf, ReportItem>,
    paths: Vec<String>,
    automatic: bool,
    cancel: Option<Arc<sift_platform::trash::TrashCancel>>,
) -> Vec<crate::cleanup::DeleteResultItem> {
    // Kept for the panic fallback: the closure takes ownership of `paths`.
    let requested = paths.clone();
    tauri::async_runtime::spawn_blocking(move || {
        perform_cleanup_with(&store, &last_report, &paths, automatic, cancel.as_deref(), None, false, 0)
    })
    .await
    .unwrap_or_else(|_| {
        // The task panicked without reporting. Never return nothing: answer
        // every requested path as an individual failure.
        requested
            .iter()
            .map(|path| crate::cleanup::DeleteResultItem {
                path: path.clone(),
                ok: false,
                error: Some("err.cleanupInterrupted".to_string()),
                cancelled: false,
            })
            .collect()
    })
}

/// One guardrail-checked cleanup, shared by the interactive command, the
/// routine runner and the daily schedule. A path is removable when it is a
/// remembered cleanable entry or part of the last analysis and is not a `Keep`;
/// an unknown path is refused and reported, never silently dropped.
pub(crate) fn perform_cleanup(
    services: &AppServices,
    paths: &[String],
    automatic: bool,
) -> Vec<crate::cleanup::DeleteResultItem> {
    let store = services.store();
    let last_report = services.last_report.lock().unwrap();
    // Only interactive invocations install a token; automatic runs pass None
    // and run to completion (the user is not waiting on them).
    perform_cleanup_with(&store, &last_report, paths, automatic, None, None, false, 0)
}

/// Does the filesystem object at `path` still match what was analysed?
///
/// Uses the stored *logical* size. `ReportItem::size` is the reclaimable
/// (physical-preferred) figure for display; comparing it with `st_size` — as
/// the guard originally did — rejects every ordinary file, because APFS
/// allocation rounds `blocks * 512` up past `st_size`.
fn still_describes_report_item(item: &ReportItem, path: &std::path::Path) -> bool {
    sift_monitor::policy::fingerprint_still_matches(
        path,
        item.fingerprint_size,
        item.mtime_ms,
        item.is_dir,
    )
}

/// The blocking cleanup over owned/shared data. Split out so the same work can
/// run on a spawned thread (an async command, the tray menu) without borrowing
/// [`AppServices`]: the `Arc<Store>` gives shared ownership of persistence, and
/// the last-report map is snapshotted by the caller before spawning.
fn perform_cleanup_with(
    store: &Arc<Store>,
    last_report: &HashMap<PathBuf, ReportItem>,
    paths: &[String],
    automatic: bool,
    cancel: Option<&sift_platform::trash::TrashCancel>,
    reviewed_method: Option<bool>,
    manual_review: bool,
    manual_current_epoch: u64,
) -> Vec<crate::cleanup::DeleteResultItem> {
    let folders = store.folders();
    // Only an explicitly reviewed batch has epoch/revision and identity
    // checks. Automatic and remembered actions still fail on any change.
    // Manual-only batches are governed by their mark-time fingerprints,
    // overlapping live changes and rejected-branch conflicts; the whole-scope
    // audit gate belongs to scan-backed recommendations.
    let blocked = if reviewed_method.is_some() && !automatic {
        (!manual_review && folders.review_blocked())
            || paths.iter().any(|p| {
                let path = std::path::Path::new(p);
                if manual_review {
                    last_report.get(path).is_none_or(|_| {
                        manual_change_conflict(
                            &folders,
                            path,
                            manual_current_epoch,
                        )
                    })
                } else {
                    folders.overlaps_change(path)
                }
            })
    } else {
        folders.analysis_blocked()
    };
    if blocked {
        return paths.iter().map(|path|crate::cleanup::DeleteResultItem{path:path.clone(),ok:false,error:Some("err.scanNotReady".into()),cancelled:false}).collect();
    }
    let cleanable = store.cleanable();
    let now = now_ms();

    struct Allowed {
        path: PathBuf,
        remembered: bool,
        item: ReportItem,
    }

    let mut allowed: Vec<Allowed> = Vec::new();
    let mut results: Vec<crate::cleanup::DeleteResultItem> = Vec::new();

    for text in paths {
        // Stop admitting new items once cancellation was requested. Items
        // already `allowed` are still attempted (the trash layer itself stops
        // between items); every other requested path is reported as
        // cancelled so the front end can keep its row.
        if cancel.is_some_and(sift_platform::trash::TrashCancel::is_cancelled) {
            results.push(crate::cleanup::DeleteResultItem {
                path: text.clone(),
                ok: false,
                error: Some("err.cleanupCancelled".into()),
                cancelled: true,
            });
            continue;
        }
        let path = PathBuf::from(text);
        let on_cleanable = cleanable.entries().iter().find(|entry| entry.path == path);

        let item = if let Some(entry) = on_cleanable.filter(|_| reviewed_method.is_none()) {
            ReportItem {
                epoch: 0,
                identity: None,
                key: entry.key(),
                name: entry.name.clone(),
                display_path: entry.display_path.clone(),
                is_dir: entry.fingerprint.is_dir,
                size: entry.size,
                // The stored fingerprint already carries the logical size;
                // `entry.size` is the reclaimable (physical) figure used for
                // display and must not be compared with `st_size`.
                fingerprint_size: entry.fingerprint.size,
                mtime_ms: entry.fingerprint.mtime_ms,
                kind_token: entry.kind_token.clone(),
                safety: entry.safety,
            }
        } else if let Some(item) = last_report.get(&path) {
            item.clone()
        } else {
            results.push(crate::cleanup::DeleteResultItem {
                path: text.clone(),
                ok: false,
                error: Some("err.deleteNotConfirmed".into()),
                cancelled: false,
            });
            continue;
        };

        if manual_review
            && (item.kind_token != MANUAL_MARK_KIND || item.safety != Safety::Review)
        {
            results.push(crate::cleanup::DeleteResultItem {
                path: text.clone(),
                ok: false,
                error: Some("err.deleteNotConfirmed".into()),
                cancelled: false,
            });
            continue;
        }
        if item.safety == Safety::Keep {
            results.push(crate::cleanup::DeleteResultItem {
                path: text.clone(),
                ok: false,
                error: Some("err.keepRefused".into()),
                cancelled: false,
            });
            continue;
        }
        // Re-verify the fingerprint immediately before deletion: the approval
        // described the object as analysed. A replacement or rewrite since then
        // is skipped, not deleted. Compare the *logical* size: the guard stats
        // the path and reads `st_size`, never the allocated blocks.
        if !still_describes_report_item(&item, &path)
            || (reviewed_method.is_some()
                && (object_identity(&path) != item.identity
                    || !sift_core::deletable::classify_with_permissions(&path).is_yes()))
        {
            results.push(crate::cleanup::DeleteResultItem {
                path: text.clone(),
                ok: false,
                error: Some("err.fingerprintChanged".into()),
                cancelled: false,
            });
            continue;
        }
        allowed.push(Allowed {
            path,
            remembered: on_cleanable.is_some(),
            item,
        });
    }

    // A changed object invalidates the whole review before any removal.
    if reviewed_method.is_some() && results.iter().any(|r| !r.cancelled) {
        results.extend(
            allowed
                .into_iter()
                .map(|entry| crate::cleanup::DeleteResultItem {
                    path: entry.path.to_string_lossy().into_owned(),
                    ok: false,
                    error: Some("err.deleteNotConfirmed".into()),
                    cancelled: false,
                }),
        );
        return results;
    }
    let as_paths: Vec<PathBuf> = allowed.iter().map(|entry| entry.path.clone()).collect();
    let permanent =
        reviewed_method.unwrap_or_else(|| store.settings().monitor.cleanup_method == "delete");
    let trash_results = if permanent {
        as_paths
            .iter()
            .map(|path| {
                if reviewed_method.is_some() {
                    let item = &last_report[path];
                    if object_identity(path) != item.identity
                        || !still_describes_report_item(item, path)
                    {
                        return sift_platform::trash::TrashResult::direct(
                            path.clone(),
                            false,
                            Some("err.fingerprintChanged".into()),
                        );
                    }
                }
                let result = if path.is_dir() {
                    std::fs::remove_dir_all(path)
                } else {
                    std::fs::remove_file(path)
                };
                sift_platform::trash::TrashResult::direct(
                    path.clone(),
                    result.is_ok(),
                    result.err().map(|error| error.to_string()),
                )
            })
            .collect()
    } else {
        sift_platform::trash::trash_paths_cancellable(&as_paths, cancel)
    };

    let mut session_bytes: u64 = 0;
    let mut session_titles: Vec<String> = Vec::new();
    for (entry, result) in allowed.into_iter().zip(trash_results) {
        if result.ok && entry.remembered {
            if let Some(cleanable_entry) = cleanable
                .entries()
                .iter()
                .find(|cleanable_entry| cleanable_entry.path == entry.path)
            {
                store.note_removed(cleanable_entry, now);
            }
        } else if result.ok {
            // A confirmed review item that never entered the cleanable list:
            // record the removal directly so habits still see it.
            let decision = Decision::new(
                sift_analyze::PathFingerprint::new(
                    entry.item.key,
                    entry.item.size,
                    entry.item.mtime_ms,
                    entry.item.is_dir,
                ),
                entry.item.display_path,
                entry.item.name.clone(),
                entry.item.kind_token,
                entry.item.size,
                DecisionOutcome::Removed,
                now,
            );
            store.record_decision(decision);
        }
        if result.ok {
            session_bytes = session_bytes.saturating_add(entry.item.size);
            session_titles.push(entry.item.name.clone());
        }
        results.push(crate::cleanup::DeleteResultItem {
            path: result.path.to_string_lossy().into_owned(),
            ok: result.ok,
            error: result.error,
            cancelled: result.cancelled,
        });
    }
    if !session_titles.is_empty() {
        store.note_cleanup_session(&session_titles, session_bytes, automatic, now);
    }

    let _ = store.flush_if_dirty();
    results
}

/// Current monitor state, for the status area.
#[tauri::command(async)]
pub fn monitor_status(
    services: State<'_, AppServices>,
    manager: State<'_, ScanManager>,
) -> MonitorStatusDto {
    let settings = services.store.settings();
    let confidence = sift_analyze::ConfidencePolicy::default();
    let cleanable = services.store.cleanable();
    let auto_eligible = cleanable.auto_eligible(&confidence);
    let root = manager.last_root().or_else(|| {
        manager
            .last_tree()
            .map(|tree| tree.lock().unwrap().root_path().to_path_buf())
    });
    let (available, total) = root
        .as_deref()
        .and_then(sift_platform::volume::free_space)
        .unwrap_or((0, 0));

    MonitorStatusDto {
        running: services.monitor_running(),
        enabled: settings.monitor.enabled,
        auto_mode: auto_mode_token(settings.monitor.auto_mode).to_string(),
        cleanable_items: cleanable.len(),
        auto_eligible_items: auto_eligible.len(),
        auto_eligible_bytes: cleanable.auto_eligible_bytes(&confidence),
        last_level: "unknown".to_string(),
        last_available_bytes: available,
        last_total_bytes: total,
        scheduled_cleanup_enabled: settings.monitor.scheduled_cleanup_enabled,
        scheduled_hour: settings.monitor.scheduled_hour,
        scheduled_auto_execute: settings.monitor.scheduled_auto_execute,
        protected_paths: settings.monitor.protected_paths.clone(),
        cleanup_method: settings.monitor.cleanup_method.clone(),
    }
}

/// Configure the daily unattended cleanup: whether it runs and at which hour.
#[tauri::command]
pub fn set_scheduled_cleanup(
    services: State<'_, AppServices>,
    enabled: bool,
    hour: u32,
    auto_execute: bool,
) -> Result<(), String> {
    if hour > 23 {
        return Err("err.invalidHour".to_string());
    }
    services.store.update_settings(|settings| {
        settings.monitor.scheduled_cleanup_enabled = enabled;
        settings.monitor.scheduled_hour = hour;
        settings.monitor.scheduled_auto_execute = auto_execute;
    });
    Ok(())
}

/// Start watching free space for the volume of the last scan.
#[tauri::command]
pub fn start_monitor(
    app: AppHandle,
    services: State<'_, AppServices>,
    manager: State<'_, ScanManager>,
) -> Result<(), String> {
    start_monitor_with(&app, &services, &manager)
}

/// Start the monitor from code outside a command handler (the tray menu).
pub fn start_monitor_with(
    app: &AppHandle,
    services: &AppServices,
    manager: &ScanManager,
) -> Result<(), String> {
    if services.monitor_running() {
        return Ok(());
    }
    let root = manager
        .last_root()
        .ok_or_else(|| "err.noDiskSelected".to_string())?;
    let volume = sift_platform::volume::list_volumes()
        .into_iter()
        .find(|volume| root.starts_with(&volume.mount_point))
        .ok_or_else(|| "err.diskNotFound".to_string())?;

    let source: Arc<dyn CleanupSource> = services.store.clone();
    let handle = Monitor::start(volume, source, dirs_home()).map_err(|err| err.to_string())?;
    let (events, control) = handle.into_parts();

    // Forward monitor events to the front end. The control keeps the watch alive.
    let app_for_pump = app.clone();
    let receiver_handle = events;
    std::thread::spawn(move || {
        use std::sync::mpsc::RecvTimeoutError;
        loop {
            match receiver_handle.recv_timeout(std::time::Duration::from_millis(250)) {
                Ok(event) => {
                    let _ = crate::events::emit(&app_for_pump, "monitor://event", monitor_event_json(&event));
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });

    *services.monitor.lock().unwrap() = Some(control);
    Ok(())
}

/// Stop the monitor.
#[tauri::command]
pub fn stop_monitor(services: State<'_, AppServices>) {
    if let Some(control) = services.monitor.lock().unwrap().take() {
        control.cancel();
    }
}

/// Switch the unattended cleanup mode: `off` | `notify` | `auto`.
#[tauri::command]
pub fn set_auto_clean_mode(services: State<'_, AppServices>, mode: String) -> Result<(), String> {
    let parsed = match mode.as_str() {
        "off" => AutoCleanMode::Off,
        "notify" => AutoCleanMode::NotifyOnly,
        "auto" => AutoCleanMode::AutoApproved,
        other => return Err(format!("err.unknownAutoMode|{other}")),
    };
    services
        .store
        .update_settings(|settings| settings.monitor.auto_mode = parsed);
    let _ = services.store.flush_if_dirty();
    Ok(())
}

/// Mark one path as a user-chosen cleanup candidate.
///
/// The path still runs through the same deletion policy as every other
/// candidate: a protected location, a bundle or an unreadable parent is
/// refused here. User-marked items are `Review` — a manual choice never
/// becomes a standing `Safe` approval.
#[tauri::command]
pub fn mark_path(
    manager: State<'_, ScanManager>,
    services: State<'_, AppServices>,
    path: String,
    bytes: Option<u64>,
) -> Result<FindingDto, String> {
    mark_path_in(manager.inner(), services.inner(), path, bytes)
}

fn mark_path_in(
    manager: &ScanManager,
    services: &AppServices,
    path: String,
    bytes: Option<u64>,
) -> Result<FindingDto, String> {
    use sift_core::deletable::classify_with_permissions;

    if manager.quick.active() {
        return Err("err.deleteNotConfirmed".into());
    }
    let as_path = PathBuf::from(&path);
    let verdict = classify_with_permissions(&as_path);
    if !verdict.is_yes() {
        let reason = verdict.refusal_key().unwrap_or("delete.refused.unknown");
        return Err(reason.to_string());
    }

    let meta = std::fs::symlink_metadata(&as_path).map_err(|err| err.to_string())?;
    let is_dir = meta.is_dir();

    #[cfg(unix)]
    let measured = {
        use std::os::unix::fs::MetadataExt;
        meta.len().max(meta.blocks() * 512)
    };
    #[cfg(not(unix))]
    let measured = meta.len();
    // For a directory, `symlink_metadata` only yields the directory inode's
    // own size, not its subtree. The caller supplies the measured subtree
    // size (display/accounting only; deletion is gated by mtime + type).
    let size = if is_dir {
        measured.max(bytes.unwrap_or(0))
    } else {
        measured
    };

    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);

    let key = sift_core::NodeKey::from_path(&as_path);
    // Adding a path back to the queue is an explicit override of an earlier
    // "stop recommending this".
    services.store.set_finding_dismissed(key, false);
    let name = as_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or(path.clone());
    let home = dirs_home();
    let display = redact_path(&as_path, home.as_deref(), None);

    let item = ReportItem {
        epoch: manager.epoch(),
        identity: object_identity(&as_path),
        key,
        name: name.clone(),
        display_path: display.clone(),
        is_dir,
        size,
        // `size` is the display figure (max of logical and allocation); the
        // pre-delete guard compares `st_size`, so keep that separately.
        fingerprint_size: meta.len(),
        mtime_ms,
        kind_token: "userMarked".into(),
        safety: Safety::Review,
    };

    {
        let mut last_report = services.last_report.lock().unwrap();
        last_report.insert(as_path.clone(), item.clone());
    }

    Ok(FindingDto {
        fingerprint: item.fingerprint(),
        id: key.to_string(),
        name,
        path,
        display_path: display,
        size,
        is_dir,
        safety: "review".into(),
        confidence: 1.0,
        reason: "reason.userMarked".into(),
        reason_kind: "key".into(),
        reason_params: Vec::new(),
        source: "user".into(),
        kind: "userMarked".into(),
        known_cleanable: false,
        approved_for_auto: false,
        cleanup_command: None,
        cleanup_method: "trashItem".into(),
        impact: "cleanup.impact.markedInTrash".into(),
        impact_kind: "key".into(),
        impact_params: Vec::new(),
    })
}

/// Warnings collected while loading local state, drained once.
#[tauri::command]
pub fn take_store_warnings(services: State<'_, AppServices>) -> Vec<StoreWarning> {
    std::mem::take(&mut *services.warnings.lock().unwrap())
}

/// The directory local state lives in, for a "reveal" affordance.
#[tauri::command]
pub fn store_location(services: State<'_, AppServices>) -> String {
    services.store.root_display()
}

/// Read the persisted interface language tag.
#[tauri::command]
pub fn get_language(services: State<'_, AppServices>) -> String {
    services.store.settings().language
}

/// Persist the interface language tag.
///
/// The list must stay in sync with `LOCALES` in `src/lib/i18n.svelte.ts`;
/// `zh-TW` is the only regional tag (Traditional Chinese).
#[tauri::command]
pub fn set_language(services: State<'_, AppServices>, language: String) -> Result<(), String> {
    let tag = match language.as_str() {
        "zh" | "zh-TW" | "en" | "ja" | "ko" | "hi" | "id" | "ru" => language,
        other => return Err(format!("err.unknownLanguage|{other}")),
    };
    services
        .store
        .update_settings(|settings| settings.language = tag);
    let _ = services.store.flush_if_dirty();
    Ok(())
}

/// Accept a base URL as well as the full completions URL.
///
/// Users commonly paste `https://api.openai.com/v1` (the base) instead of
/// `https://api.openai.com/v1/chat/completions`; posting to the base answers
/// 404, which looks like a model problem. Append only the well-known suffix
/// for base-style URLs and leave anything deeper (Azure deployments, custom
/// proxies, URLs with a query string) untouched.
/// Provider-aware variant: DeepSeek's documented route is `/chat/completions`
/// without a `/v1` prefix, while OpenAI's base is `/v1`.
pub(crate) fn normalize_endpoint_for(raw: &str, provider: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return trimmed.to_string();
    }
    let lower = trimmed.trim_end_matches('/').to_ascii_lowercase();
    if lower.ends_with("/chat/completions") || lower.ends_with("/completions") {
        return trimmed.to_string();
    }
    let after_scheme = trimmed.split("://").nth(1).unwrap_or(trimmed);
    let path = match after_scheme.find('/') {
        Some(index) => after_scheme[index..].trim_end_matches('/').to_string(),
        None => String::new(),
    };
    let base = trimmed.trim_end_matches('/');
    if path.is_empty() || path == "/" {
        // DeepSeek documents https://api.deepseek.com/chat/completions;
        // OpenAI documents the /v1 base. Everything else follows OpenAI.
        let deepseek = provider.eq_ignore_ascii_case("deepseek")
            || base.to_ascii_lowercase().contains("deepseek.com");
        return if deepseek {
            format!("{base}/chat/completions")
        } else {
            format!("{base}/v1/chat/completions")
        };
    }
    if path.ends_with("/v1") || path.ends_with("/v3") {
        return format!("{base}/chat/completions");
    }
    trimmed.to_string()
}

/// Free-form question to the configured model (the assistant tab).
///
/// Only the user's own text is sent: no file contents, paths, or scan data.
/// The tab is hidden unless AI is configured, but the command re-checks.
#[tauri::command]
pub async fn ai_prompt(
    services: State<'_, AppServices>,
    prompt: String,
) -> Result<String, String> {
    // `reqwest::blocking` plus a 45 s timeout and a 401 retry must not run on
    // the main thread: doing so froze the whole window while the model was
    // thinking.
    let store = Arc::clone(&services.store);
    tauri::async_runtime::spawn_blocking(move || ai_prompt_blocking(&store, prompt))
        .await
        .map_err(|_| "err.aiRequest|[worker]".to_string())?
}

fn ai_prompt_blocking(store: &sift_store::Store, prompt: String) -> Result<String, String> {
    let prompt = prompt.trim().to_string();
    if prompt.is_empty() {
        return Err("err.promptEmpty".into());
    }
    if prompt.chars().count() > 8000 {
        return Err("err.promptTooLong".into());
    }
    let ai = store.settings().ai;
    if !ai.is_usable() {
        return Err("err.aiNotConfigured".into());
    }
    #[cfg(feature = "remote-ai")]
    {
        let profile = ai.active().ok_or("err.aiNotConfigured")?;
        let config =
            crate::ai_provider::config(&ai)?.with_timeout(std::time::Duration::from_secs(120));
        let config_endpoint = config.endpoint.clone();
        let plan_key = config.protocol == sift_analyze::Protocol::OpenAi
            && config
                .api_key
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("ark-");
        let client = sift_analyze::OpenAiCompatibleAdjudicator::new(config)
            .map_err(|error| format!("err.aiRequest|{error}"))?;
        let system = "You are the built-in assistant of Sift, a disk space manager. Answer concisely in the user's language with practical, safe advice. You cannot delete files yourself and must never claim to have done so; suggest which Sift features or steps the user can use instead.";
        let answer = client.complete(system, &prompt);
        if let Err(error) = &answer {
            let text = error.to_string();
            let plan_endpoint = agent_plan_endpoint(&config_endpoint);
            let platform_ark = config_endpoint.contains("ark.cn-beijing.volces.com/api/v3")
                && !config_endpoint.contains("/api/plan/");
            if plan_key && platform_ark && (text.contains("HTTP 401") || text.contains("HTTP 403"))
            {
                if let Some(endpoint) = plan_endpoint {
                    // The user is holding an Agent Plan key but the profile
                    // still points at the platform gateway. Retry once on the
                    // plan route and, if it works, heal the stored profile so
                    // the next request goes straight there.
                    if store.settings().ai != ai {
                        return Err("err.aiNotConfigured".into());
                    }
                    let mut retry_config = client.config().clone();
                    retry_config.endpoint = endpoint.clone();
                    retry_config.model = "ark-code-latest".into();
                    if let Ok(retry) = sift_analyze::OpenAiCompatibleAdjudicator::new(retry_config)
                    {
                        if let Ok(recovered) = retry.complete(system, &prompt) {
                            store.update_settings(|settings| {
                                if let Some(stored) = settings
                                    .ai
                                    .profiles
                                    .iter_mut()
                                    .find(|stored| stored.id == profile.id)
                                {
                                    stored.endpoint = endpoint.clone();
                                    stored.model = "ark-code-latest".to_string();
                                }
                            });
                            let _ = store.flush_if_dirty();
                            return Ok(recovered);
                        }
                    }
                }
            }
        }
        answer.map_err(|error| {
            let text = error.to_string();
            if plan_key
                && config_endpoint.contains("ark.cn-beijing.volces.com/api/v3")
                && (text.contains("HTTP 401") || text.contains("HTTP 403"))
            {
                "err.aiArkPlanKey".to_string()
            } else {
                crate::ai_provider::request_error(&error, &ai)
            }
        })
    }
    #[cfg(not(feature = "remote-ai"))]
    {
        let _ = &ai;
        Err("err.aiNotConfigured".into())
    }
}

/// Suggest routines from the persisted decisions.
#[tauri::command(async)]
pub fn routine_suggestions(services: State<'_, AppServices>) -> Vec<RoutineSuggestionDto> {
    // Mined suggestions become ordinary (disabled) routines in the list
    // instead of a separate "suggested" block. They start disabled, so a
    // new suggestion can never clean anything until the user enables it.
    for suggestion in services.store.decisions().suggest_routines(3, 3) {
        let id = sift_store::suggestion_key(&suggestion.name, &suggestion.kind_token);
        if services.store.routines().is_ignored(&id) {
            continue;
        }
        if !services
            .store
            .routines()
            .entries()
            .iter()
            .any(|entry| entry.id == id)
        {
            services.store.upsert_routine(sift_store::RoutineEntry {
                id: id.clone(),
                title: suggestion.name,
                kind: suggestion.kind_token,
                cadence: suggestion.cadence.label_key().to_string(),
                average_bytes: suggestion.average_bytes,
                mode: sift_store::RoutineMode::Approve,
                paths: Vec::new(),
                enabled: false,
            });
        }
        // Insert once: deleting the row must not bring it back.
        services.store.ignore_routine_suggestion(id);
    }
    let _ = services.store.flush_if_dirty();
    Vec::new()
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineSuggestionDto {
    pub name: String,
    pub kind: String,
    pub occurrences: usize,
    pub distinct_days: usize,
    pub average_bytes: u64,
    pub total_bytes: u64,
    /// Whether accepting it would delete anything.
    pub destructive: bool,
    pub reason: String,
    pub cadence: String,
}

/// One provider configuration sent to the settings sheet.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiProfileDto {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub endpoint: String,
    pub model: String,
    pub wire_api: sift_store::AiWireApi,
    pub requires_openai_auth: bool,
    pub header_names: Vec<String>,
    pub has_token: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiConfigDto {
    pub enabled: bool,
    pub active_profile: String,
    pub profiles: Vec<AiProfileDto>,
    pub language: String,
    pub batch_size: usize,
    /// Extra instructions used when analysing directories.
    pub analysis_prompt: String,
    /// Whether the active profile has validly configured credentials.
    pub has_token: bool,
}

/// Rewrite an ARK platform endpoint to its Agent Plan gateway.
fn agent_plan_endpoint(endpoint: &str) -> Option<String> {
    if endpoint.contains("/api/plan/") {
        return None;
    }
    let index = endpoint.find("/api/v3")?;
    Some(format!(
        "{}/api/plan/v3/chat/completions",
        &endpoint[..index]
    ))
}

fn ai_config_dto(ai: &sift_store::AiSettings) -> AiConfigDto {
    let profiles: Vec<AiProfileDto> = ai
        .profiles
        .iter()
        .map(|profile| {
            let (has_token, header_names) = crate::ai_provider::status(ai, profile);
            AiProfileDto {
                id: profile.id.clone(),
                name: profile.name.clone(),
                provider: profile.provider.clone(),
                endpoint: profile.endpoint.clone(),
                model: profile.model.clone(),
                wire_api: profile.protocol(),
                requires_openai_auth: profile.requires_openai_auth,
                header_names,
                has_token,
            }
        })
        .collect();
    let has_token = profiles
        .iter()
        .find(|profile| profile.id == ai.active_profile)
        .map(|profile| profile.has_token)
        .unwrap_or(false);
    AiConfigDto {
        enabled: ai.enabled,
        active_profile: ai.active_profile.clone(),
        profiles,
        language: ai.language.clone(),
        batch_size: ai.batch_size,
        analysis_prompt: ai.analysis_prompt.clone(),
        has_token,
    }
}

fn next_profile_id(ai: &sift_store::AiSettings) -> String {
    (1..=sift_store::MAX_AI_PROFILES)
        .map(|index| format!("profile-{index}"))
        .find(|id| !ai.profiles.iter().any(|profile| &profile.id == id))
        .unwrap_or_else(|| format!("profile-{}", ai.profiles.len() + 1))
}

/// Read every AI provider configuration for the settings sheet.
#[tauri::command]
pub fn get_ai_config(services: State<'_, AppServices>) -> AiConfigDto {
    ai_config_dto(&services.store.settings().ai)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveAiProfileInput {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    pub provider: String,
    pub endpoint: String,
    pub model: String,
    /// `Some` replaces (empty clears), `None` keeps the stored key.
    pub token: Option<String>,
    #[serde(alias = "wire_api")]
    pub wire_api: Option<sift_store::AiWireApi>,
    #[serde(alias = "requires_openai_auth")]
    pub requires_openai_auth: Option<bool>,
    #[serde(default)]
    pub headers: Vec<crate::ai_provider::HeaderInput>,
}

/// Create or update one provider configuration and (optionally) its key.
#[tauri::command]
pub fn save_ai_profile(
    services: State<'_, AppServices>,
    profile: SaveAiProfileInput,
) -> Result<AiConfigDto, String> {
    save_profile(&services.store, profile)
}

fn save_profile(store: &Store, profile: SaveAiProfileInput) -> Result<AiConfigDto, String> {
    let provider = profile.provider.trim().to_ascii_lowercase();
    let endpoint = profile.endpoint.trim().to_string();
    let model = profile.model.trim().to_string();
    if endpoint.is_empty() || model.is_empty() {
        return Err("err.aiEndpointRequired".to_string());
    }

    let ai = store.settings().ai;
    let id = match profile
        .id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(id) => id.to_string(),
        None => {
            if ai.profiles.len() >= sift_store::MAX_AI_PROFILES {
                return Err("err.aiProfileLimit".to_string());
            }
            next_profile_id(&ai)
        }
    };
    let previous = ai.profiles.iter().find(|p| p.id == id);
    if profile.id.is_some() && previous.is_none() {
        return Err("err.aiProfileMissing".into());
    }
    let mut updated = sift_store::AiProfile {
        id: id.clone(),
        name: profile.name.trim().to_string(),
        provider,
        endpoint,
        model,
        wire_api: profile
            .wire_api
            .or_else(|| previous.and_then(|p| p.wire_api)),
        requires_openai_auth: profile
            .requires_openai_auth
            .unwrap_or_else(|| previous.is_none_or(|p| p.requires_openai_auth)),
        api_key_env: previous.map(|p| p.api_key_env.clone()).unwrap_or_default(),
    };
    updated.endpoint =
        crate::ai_provider::endpoint(&updated.endpoint, &updated.provider, updated.protocol());
    crate::ai_provider::validate_endpoint(&updated.endpoint, updated.requires_openai_auth)?;
    if updated.name.is_empty() {
        updated.name = updated.endpoint.clone();
    }
    crate::ai_provider::save(
        &updated,
        previous,
        profile.token.as_deref(),
        profile.headers,
    )?;
    store.update_settings(|settings| {
        let ai = &mut settings.ai;
        let creating = !ai.profiles.iter().any(|existing| existing.id == id);
        match ai.profiles.iter_mut().find(|existing| existing.id == id) {
            Some(existing) => *existing = updated,
            None => ai.profiles.push(updated),
        }
        // A just-added configuration is almost certainly the one the user
        // wants to use; leaving an older profile active made "add" look like
        // a no-op and kept requests on the previous endpoint.
        if creating {
            ai.active_profile = id.clone();
        }
    });
    store.flush_if_dirty().map_err(|_| "err.aiCredentials")?;
    Ok(ai_config_dto(&store.settings().ai))
}

/// Switch which configuration requests use.
#[tauri::command]
pub fn select_ai_profile(
    services: State<'_, AppServices>,
    id: String,
) -> Result<AiConfigDto, String> {
    let known = services
        .store
        .settings()
        .ai
        .profiles
        .iter()
        .any(|profile| profile.id == id);
    if !known {
        return Err("err.aiProfileMissing".to_string());
    }
    services.store.update_settings(|settings| {
        settings.ai.active_profile = id.clone();
    });
    let _ = services.store.flush_if_dirty();
    Ok(ai_config_dto(&services.store.settings().ai))
}

/// Remove a configuration and its stored key.
#[tauri::command]
pub fn delete_ai_profile(
    services: State<'_, AppServices>,
    id: String,
) -> Result<AiConfigDto, String> {
    let account = crate::credentials::account_for(&id);
    crate::credentials::delete_token(&account).map_err(|_| "err.aiCredentials")?;
    crate::credentials::delete_token(&crate::credentials::headers_account(&id))
        .map_err(|_| "err.aiCredentials")?;
    if id == "default" {
        let _ = crate::credentials::delete_token(crate::credentials::legacy_account());
    }
    services.store.update_settings(|settings| {
        let ai = &mut settings.ai;
        ai.profiles.retain(|profile| profile.id != id);
        if ai.active_profile == id {
            ai.active_profile = ai
                .profiles
                .first()
                .map(|profile| profile.id.clone())
                .unwrap_or_default();
        }
    });
    let _ = services.store.flush_if_dirty();
    Ok(ai_config_dto(&services.store.settings().ai))
}

/// Turn model use on or off. Enabling is the explicit consent step.
#[tauri::command]
pub fn set_ai_enabled(
    services: State<'_, AppServices>,
    enabled: bool,
) -> Result<AiConfigDto, String> {
    if enabled {
        let ai = services.store.settings().ai;
        let Some(profile) = ai.active() else {
            return Err("err.aiNotConfigured".to_string());
        };
        if profile.endpoint.is_empty() || profile.model.is_empty() {
            return Err("err.aiEndpointRequired".to_string());
        }
        if !crate::ai_provider::status(&ai, profile).0 {
            return Err(if profile.requires_openai_auth {
                "err.aiTokenRequired"
            } else {
                "err.aiHeadersInvalid"
            }
            .into());
        }
    }
    services.store.update_settings(|settings| {
        let ai = &mut settings.ai;
        ai.enabled = enabled;
        if enabled {
            ai.consent_granted = true;
        }
    });
    let _ = services.store.flush_if_dirty();
    Ok(ai_config_dto(&services.store.settings().ai))
}

/// Persist the custom analysis instructions ("skill").
#[tauri::command]
pub fn set_ai_prompt(
    services: State<'_, AppServices>,
    prompt: String,
) -> Result<AiConfigDto, String> {
    let prompt = prompt.trim().to_string();
    if prompt.chars().count() > 4000 {
        return Err("err.aiPromptTooLong".to_string());
    }
    services.store.update_settings(|settings| {
        settings.ai.analysis_prompt = prompt.clone();
    });
    let _ = services.store.flush_if_dirty();
    Ok(ai_config_dto(&services.store.settings().ai))
}

/// Seed the built-in uploads/screenshots routines once per install. They are
/// ordinary rows: the user can disable, edit or delete them.
pub fn seed_default_routines(store: &sift_store::Store) {
    if store.settings().monitor.defaults_seeded {
        return;
    }
    let Some(home) = dirs::home_dir() else {
        return;
    };
    let defaults = [
        (home.join("Downloads"), "Downloads"),
        (home.join("Desktop"), "Screenshots"),
    ];
    for (path, title) in defaults {
        if !path.is_dir() {
            continue;
        }
        let id = format!("default:{}", title.to_lowercase());
        if store
            .routines()
            .entries()
            .iter()
            .any(|entry| entry.id == id)
        {
            continue;
        }
        store.upsert_routine(sift_store::RoutineEntry {
            id,
            title: title.to_string(),
            kind: CUSTOM_PATH_KIND.to_string(),
            cadence: "routine.cadence.weekly".to_string(),
            average_bytes: 0,
            mode: sift_store::RoutineMode::Approve,
            paths: vec![path.to_string_lossy().into_owned()],
            enabled: true,
        });
    }
    store.update_settings(|settings| {
        settings.monitor.defaults_seeded = true;
    });
    let _ = store.flush_if_dirty();
}

/// Choose what cleanup does: move to the Trash (recoverable) or delete for good.
#[tauri::command]
pub fn set_cleanup_method(
    services: State<'_, AppServices>,
    scans: State<'_, ScanManager>,
    method: String,
) -> Result<MonitorStatusDto, String> {
    if method != "trash" && method != "delete" {
        return Err("err.cleanupMethod".to_string());
    }
    services.store.update_settings(|settings| {
        settings.monitor.cleanup_method = method.clone();
    });
    let _ = services.store.flush_if_dirty();
    Ok(monitor_status(services, scans))
}

/// Replace the protected-directory list. Paths must be absolute; the store
/// normalizes (dedupes, caps at 50) and the cleaner skips anything inside.
#[tauri::command]
pub fn set_protected_paths(
    services: State<'_, AppServices>,
    scans: State<'_, ScanManager>,
    paths: Vec<String>,
) -> Result<MonitorStatusDto, String> {
    if paths
        .iter()
        .any(|path| !std::path::Path::new(path.trim()).is_absolute())
    {
        return Err("err.protectedPathRelative".to_string());
    }
    services.store.update_settings(|settings| {
        settings.monitor.protected_paths = paths.clone();
    });
    let _ = services.store.flush_if_dirty();
    Ok(monitor_status(services, scans))
}

/// Persist the language model reasons should be written in.
#[tauri::command]
pub fn set_ai_language(
    services: State<'_, AppServices>,
    language: String,
) -> Result<AiConfigDto, String> {
    let language = language.trim().to_string();
    if language.is_empty() {
        return Err("err.languageRequired".to_string());
    }
    services.store.update_settings(|settings| {
        settings.ai.language = language.clone();
    });
    let _ = services.store.flush_if_dirty();
    Ok(ai_config_dto(&services.store.settings().ai))
}

// ---- helpers ---------------------------------------------------------------

/// Build the adjudicator: local rules, plus a remote provider when the user has
/// configured one and consented to it.
fn build_adjudicator(services: &AppServices) -> Box<dyn Adjudicator> {
    let ai = services.store.settings().ai;

    #[cfg(feature = "remote-ai")]
    {
        if let Ok(config) = crate::ai_provider::config(&ai) {
            if let Ok(remote) = sift_analyze::OpenAiCompatibleAdjudicator::new(config) {
                let store = Arc::clone(&services.store);
                let signals = sift_analyze::RetrySignals::default().with_consent_check(move || {
                    let current = store.settings().ai;
                    current.is_usable() && current.active() == ai.active()
                });
                let remote = remote.with_retry_signals(signals);
                return Box::new(sift_analyze::HabitAdjudicator::new(
                    sift_analyze::RoutingAdjudicator::with_remote(
                        RuleAdjudicator::new(),
                        remote,
                        sift_analyze::Guardrails::default(),
                    ),
                    services.store.decisions(),
                    sift_analyze::HabitPolicy::default(),
                ));
            }
        }
    }
    let _ = &ai;
    // No usable real provider (no token configured): run the same pipeline
    // against the offline simulated adjudicator, so model-adjudicable families
    // still receive an AI-style judgment and impact without network access.
    Box::new(sift_analyze::HabitAdjudicator::new(
        sift_analyze::RoutingAdjudicator::with_remote(
            RuleAdjudicator::new(),
            sift_analyze::SimulatedAdjudicator::new(),
            sift_analyze::Guardrails::default(),
        ),
        services.store.decisions(),
        sift_analyze::HabitPolicy::default(),
    ))
}

fn remote_configured_without_consent(services: &AppServices) -> bool {
    let ai = services.store.settings().ai;
    (ai.enabled || !ai.endpoint.trim().is_empty()) && !ai.is_usable()
}

fn finding_dto(
    item: &sift_analyze::AnalyzedItem,
    cleanable: &sift_store::CleanableList,
    fingerprint: String,
) -> FindingDto {
    let key = item.candidate.key;
    let remembered = cleanable.get(key);
    FindingDto {
        fingerprint,
        id: key.to_string(),
        name: item.candidate.name.clone(),
        path: item.candidate.path.to_string_lossy().into_owned(),
        display_path: item.candidate.display_path.clone(),
        size: item.candidate.reclaimable(),
        is_dir: item.candidate.is_dir,
        safety: safety_token(item.verdict.safety).to_string(),
        confidence: item.verdict.confidence,
        reason: describe_reason(&item.verdict.reason),
        reason_kind: reason_kind(&item.verdict.reason).to_string(),
        reason_params: reason_params(&item.verdict.reason),
        source: item.verdict.source.label(),
        kind: item.candidate.kind.token().to_string(),
        known_cleanable: item.verdict.safety == Safety::Safe,
        approved_for_auto: remembered
            .map(|entry| entry.approved_for_auto)
            .unwrap_or(false),
        cleanup_command: {
            let plan = plan_for(&item.candidate.kind, &item.candidate.display_path);
            plan.command.as_ref().map(display_command)
        },
        cleanup_method: {
            plan_for(&item.candidate.kind, &item.candidate.display_path)
                .method
                .token()
                .to_string()
        },
        impact: {
            let impact = item.verdict.impact.clone().unwrap_or_else(|| {
                Reason::key(plan_for(&item.candidate.kind, &item.candidate.display_path).impact_key)
            });
            describe_reason(&impact)
        },
        impact_kind: {
            let impact = item.verdict.impact.clone().unwrap_or_else(|| {
                Reason::key(plan_for(&item.candidate.kind, &item.candidate.display_path).impact_key)
            });
            reason_kind(&impact).to_string()
        },
        impact_params: {
            let impact = item.verdict.impact.clone().unwrap_or_else(|| {
                Reason::key(plan_for(&item.candidate.kind, &item.candidate.display_path).impact_key)
            });
            reason_params(&impact)
        },
    }
}

// ---- history & saved routines ---------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntryDto {
    pub id: String,
    pub at_ms: i64,
    pub bytes: u64,
    pub items: usize,
    pub automatic: bool,
    pub titles: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineDto {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub cadence: String,
    pub average_bytes: u64,
    /// `auto` | `approve`.
    pub mode: String,
    /// Explicit targets of a path-based routine; empty for a kind-based one.
    pub paths: Vec<String>,
    /// Disabled routines stay listed but never run.
    pub enabled: bool,
}

/// Read the user-facing cleanup timeline, newest first.
#[tauri::command]
pub fn list_history(services: State<'_, AppServices>) -> Vec<HistoryEntryDto> {
    services
        .store
        .history()
        .entries()
        .iter()
        .map(|entry| HistoryEntryDto {
            id: entry.id.clone(),
            at_ms: entry.at_ms,
            bytes: entry.bytes,
            items: entry.items,
            automatic: entry.automatic,
            titles: entry.titles.clone(),
        })
        .collect()
}

/// Read every saved routine.
#[tauri::command]
pub fn list_routines(services: State<'_, AppServices>) -> Vec<RoutineDto> {
    services
        .store
        .routines()
        .entries()
        .iter()
        .map(|entry| RoutineDto {
            id: entry.id.clone(),
            title: entry.title.clone(),
            kind: entry.kind.clone(),
            cadence: entry.cadence.clone(),
            average_bytes: entry.average_bytes,
            mode: routine_mode_token(entry.mode).to_string(),
            paths: entry.paths.clone(),
            enabled: entry.enabled,
        })
        .collect()
}

/// Persist one mined suggestion as a standing routine (approve mode default).
#[tauri::command]
pub fn accept_routine_suggestion(
    services: State<'_, AppServices>,
    name: String,
    kind: String,
) -> Result<(), String> {
    let suggestion = services
        .store
        .decisions()
        .suggest_routines(3, 3)
        .into_iter()
        .find(|suggestion| suggestion.name == name && suggestion.kind_token == kind)
        .ok_or_else(|| "err.routineSuggestionGone".to_string())?;

    let id = sift_store::suggestion_key(&suggestion.name, &suggestion.kind_token);
    services.store.upsert_routine(sift_store::RoutineEntry {
        enabled: true,
        id,
        title: suggestion.name,
        kind: suggestion.kind_token,
        cadence: suggestion.cadence.label_key().to_string(),
        average_bytes: suggestion.average_bytes,
        mode: sift_store::RoutineMode::Approve,
        paths: Vec::new(),
    });
    let _ = services.store.flush_if_dirty();
    Ok(())
}

/// Save a routine directly from the Smart list (a finding's cleanable family)
/// or from the Explorer (one explicit path). New routines start in approve
/// mode, so nothing is ever removed without a later confirmation.
#[tauri::command]
pub fn save_routine(
    services: State<'_, AppServices>,
    title: String,
    kind: String,
    average_bytes: u64,
    path: Option<String>,
) -> Result<(), String> {
    if let Some(path) = path {
        // One path-based routine per target, so adding it again updates rather
        // than duplicates.
        let key = sift_core::NodeKey::from_path(std::path::Path::new(&path));
        let id = format!("custom:{key}");
        services.store.upsert_routine(sift_store::RoutineEntry {
        enabled: true,
            id,
            title,
            kind: CUSTOM_PATH_KIND.to_string(),
            cadence: "routine.cadence.weekly".to_string(),
            average_bytes,
            mode: sift_store::RoutineMode::Approve,
            paths: vec![path],
        });
    } else {
        if kind.is_empty() {
            return Err("err.routineKindMissing".to_string());
        }
        let id = sift_store::suggestion_key(&title, &kind);
        services.store.upsert_routine(sift_store::RoutineEntry {
        enabled: true,
            id,
            title,
            kind: kind.clone(),
            cadence: "routine.cadence.weekly".to_string(),
            average_bytes,
            mode: sift_store::RoutineMode::Approve,
            paths: Vec::new(),
        });
        // The user chose this family as a routine; let a later manual run act on
        // its currently known Safe conclusions without another approval prompt.
        let safe_keys: Vec<sift_core::NodeKey> = services
            .store
            .cleanable()
            .entries()
            .iter()
            .filter(|entry| entry.kind_token == kind && entry.safety == Safety::Safe)
            .map(|entry| entry.key())
            .collect();
        for key in safe_keys {
            services.store.set_auto_approval(key, true);
        }
    }
    let _ = services.store.flush_if_dirty();
    Ok(())
}

/// Family token for a routine that targets explicit user-chosen paths.
pub(crate) const CUSTOM_PATH_KIND: &str = "customPath";

/// Dismiss one mined suggestion; it is not suggested again.
#[tauri::command]
pub fn dismiss_routine_suggestion(
    services: State<'_, AppServices>,
    name: String,
    kind: String,
) -> Result<(), String> {
    let key = sift_store::suggestion_key(&name, &kind);
    services.store.ignore_routine_suggestion(key);
    let _ = services.store.flush_if_dirty();
    Ok(())
}

/// Delete one saved routine.
#[tauri::command]
pub fn delete_routine(services: State<'_, AppServices>, id: String) -> Result<bool, String> {
    let removed = services.store.delete_routine(&id);
    let _ = services.store.flush_if_dirty();
    Ok(removed)
}
/// Flip one saved routine between auto-run and approve-before-run.
#[tauri::command]
pub fn toggle_routine_mode(services: State<'_, AppServices>, id: String) -> Result<bool, String> {
    let changed = services.store.toggle_routine_mode(&id);
    let _ = services.store.flush_if_dirty();
    Ok(changed)
}

/// Enable or disable one routine; disabled routines never run.
#[tauri::command]
pub fn set_routine_enabled(
    services: State<'_, AppServices>,
    id: String,
    enabled: bool,
) -> Result<(), String> {
    let mut entry = services
        .store
        .routines()
        .get(&id)
        .cloned()
        .ok_or_else(|| "err.routineNotFound".to_string())?;
    entry.enabled = enabled;
    services.store.upsert_routine(entry);
    let _ = services.store.flush_if_dirty();
    Ok(())
}

/// Run one saved routine now: trash every remembered, individually approved
/// `safe` item of its kind.
#[tauri::command]
pub async fn run_routine(
    services: State<'_, AppServices>,
    id: String,
) -> Result<Vec<crate::cleanup::DeleteResultItem>, String> {
    let routine = services
        .store
        .routines()
        .get(&id)
        .cloned()
        .ok_or_else(|| "err.routineNotFound".to_string())?;
    if !routine.enabled {
        return Err("err.routineDisabled".to_string());
    }

    let paths = if !routine.paths.is_empty() {
        // A path-based routine: act only on targets that still exist, leaving
        // the stored paths intact so missing ones are simply skipped.
        routine
            .paths
            .iter()
            .filter(|path| std::path::Path::new(path).exists())
            .cloned()
            .collect()
    } else {
        select_routine_paths(services.store.cleanable().entries(), &routine.kind)
    };

    if paths.is_empty() {
        return Ok(Vec::new());
    }
    // Finder IPC runs on a blocking-task thread, like clean_paths.
    let store = services.store();
    let last_report = services.last_report.lock().unwrap().clone();
    Ok(cleanup_off_thread(store, last_report, paths, true, None).await)
}

/// Select remembered entries a "run routine now" may act on: matching the
/// routine's family, `Safe`, and individually approved for automatic cleanup.
pub(crate) fn select_routine_paths(
    entries: &[sift_store::CleanableEntry],
    kind: &str,
) -> Vec<String> {
    entries
        .iter()
        .filter(|entry| {
            entry.kind_token == kind
                && entry.safety == Safety::Safe
                && entry.approved_for_auto
        })
        .map(|entry| entry.path.to_string_lossy().into_owned())
        .collect()
}

fn safety_token(safety: Safety) -> &'static str {
    match safety {
        Safety::Safe => "safe",
        Safety::Review => "review",
        Safety::Keep => "keep",
    }
}

fn auto_mode_token(mode: AutoCleanMode) -> &'static str {
    match mode {
        AutoCleanMode::Off => "off",
        AutoCleanMode::NotifyOnly => "notify",
        AutoCleanMode::AutoApproved => "auto",
    }
}

fn routine_mode_token(mode: sift_store::RoutineMode) -> &'static str {
    match mode {
        sift_store::RoutineMode::Auto => "auto",
        sift_store::RoutineMode::Approve => "approve",
    }
}

fn reason_kind(reason: &Reason) -> &'static str {
    if reason.is_text() {
        "text"
    } else {
        "key"
    }
}

fn describe_reason(reason: &Reason) -> String {
    match reason {
        Reason::Key { key, .. } => key.clone(),
        Reason::Text(text) => text.clone(),
    }
}

fn reason_params(reason: &Reason) -> Vec<String> {
    match reason {
        Reason::Key { params, .. } => params.clone(),
        Reason::Text(_) => Vec::new(),
    }
}

fn monitor_event_json(event: &MonitorEvent) -> serde_json::Value {
    match event {
        MonitorEvent::Sampled {
            level,
            sample,
            reclaimable_bytes,
            entry_count,
        } => serde_json::json!({
            "kind": "sampled",
            "level": level_token(*level),
            "availableBytes": sample.available_bytes,
            "totalBytes": sample.total_bytes,
            "reclaimableBytes": reclaimable_bytes,
            "entryCount": entry_count,
        }),
        MonitorEvent::Notify {
            level,
            available_bytes,
            reclaimable_bytes,
            entry_count,
        } => serde_json::json!({
            "kind": "notify",
            "level": level_token(*level),
            "availableBytes": available_bytes,
            "reclaimableBytes": reclaimable_bytes,
            "entryCount": entry_count,
        }),
        MonitorEvent::ConfirmationNeeded {
            level,
            reason,
            reclaimable_bytes,
            entry_count,
        } => serde_json::json!({
            "kind": "confirmationNeeded",
            "level": level_token(*level),
            "reason": reason.label_key(),
            "reclaimableBytes": reclaimable_bytes,
            "entryCount": entry_count,
        }),
        MonitorEvent::CleanupStarted { entry_count, bytes } => serde_json::json!({
            "kind": "cleanupStarted",
            "entryCount": entry_count,
            "bytes": bytes,
        }),
        MonitorEvent::CleanupFinished {
            removed,
            skipped,
            failed,
            bytes,
            paths,
        } => serde_json::json!({
            "kind": "cleanupFinished",
            "removed": removed,
            "skipped": skipped,
            "failed": failed,
            "bytes": bytes,
            "paths": paths,
        }),
        MonitorEvent::Warning(message) => serde_json::json!({
            "kind": "warning",
            "message": message,
        }),
        // `MonitorEvent` is non-exhaustive: a future variant must not break the
        // front end, and must not be silently dropped either.
        _ => serde_json::json!({ "kind": "unknown" }),
    }
}

fn level_token(level: sift_monitor::AlertLevel) -> &'static str {
    match level {
        sift_monitor::AlertLevel::Normal => "normal",
        sift_monitor::AlertLevel::Warning => "warning",
        sift_monitor::AlertLevel::Critical => "critical",
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

fn dirs_home() -> Option<PathBuf> {
    dirs::home_dir()
}

/// Compatibility re-export so `lib.rs` can clear state on shutdown.
pub fn shutdown(app: &AppHandle) {
    if let Some(services) = app.try_state::<AppServices>() {
        if let Some(control) = services.monitor.lock().unwrap().take() {
            control.cancel();
        }
        let _ = services.store.flush_if_dirty();
    }
    let _ = AnalysisStage::Done;
    let _ = VerdictSource::Cached;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Isolated services for tests: settings and persisted state must not
    /// come from (or leak into) the developer's real app data. `AppServices::new`
    /// opens the default store, which made assertions like "AI is off by
    /// default" depend on whatever the machine had configured.
    fn test_services() -> AppServices {
        AppServices {
            store: Arc::new(Store::in_memory()),
            monitor: Mutex::new(None),
            warnings: Mutex::new(Vec::new()),
            environment_dirty: Arc::new(AtomicBool::new(false)),
            last_report: Mutex::new(HashMap::new()),
            cleanup_cancel: Mutex::new(None),
        }
    }

    #[test]
    fn scoped_rescan_blocks_cleanup_of_the_previous_root() {
        let index = sift_store::FolderIndex::default();
        let root = std::path::Path::new("/scope");
        index.apply_measured_size("/scope", 8192, true);
        assert!(cleanup_scope_verified(&index, root));
        index.apply_measured_size("/scope/leaf", 4096, true);
        index.finish_memory_scan(&root.join("leaf")).unwrap();
        assert!(!cleanup_scope_verified(&index, root));
        index.apply_measured_size("/scope", 4096, false);
        assert!(!cleanup_scope_verified(&index, root));
        index.apply_measured_size("/scope", 4096, true);
        assert!(cleanup_scope_verified(&index, root));
    }

    #[test]
    fn cleanup_scope_combines_rejected_summary_gate_and_live_change_safety() {
        let index = sift_store::FolderIndex::default();
        let root = std::path::Path::new("/scope");
        index.apply_measured_size("/scope", 8192, true);
        assert!(cleanup_scope_verified(&index, root));
        index.reject("/scope/locked");
        assert!(index.has_rejected_under(root));
        assert!(!cleanup_scope_verified(&index, root));

        // Live changes keep their #333 semantics: direct listing changes
        // block unattended cleanup and overlapping reviewed paths, while a
        // reviewed batch for unrelated paths can still pass the global scope
        // gate (never weakened to analysis_blocked).
        let changed = sift_store::FolderIndex::default();
        changed.apply_measured_size("/scope", 8192, true);
        assert!(changed.note_changed_dirs(&["/scope/active".to_owned()]));
        assert!(!changed.review_blocked());
        assert!(changed.analysis_blocked());
        assert!(changed.overlaps_change(std::path::Path::new("/scope/active/file")));
        assert!(!changed.overlaps_change(std::path::Path::new("/scope/other")));
        assert!(cleanup_scope_verified(&changed, root));

        let gated = sift_store::FolderIndex::default();
        gated.apply_measured_size("/scope", 8192, true);
        gated.mark_audit_unknown(true);
        assert!(gated.review_blocked());
        assert!(!cleanup_scope_verified(&gated, root));
    }

    #[test]
    fn services_load_without_warnings_on_a_clean_machine() {
        let services = AppServices::new();
        assert!(!services.monitor_running());
        assert!(!services.store.root_display().is_empty());
    }

    #[test]
    fn agent_plan_endpoint_rewrites_only_the_platform_gateway() {
        assert_eq!(
            agent_plan_endpoint("https://ark.cn-beijing.volces.com/api/v3/chat/completions")
                .as_deref(),
            Some("https://ark.cn-beijing.volces.com/api/plan/v3/chat/completions")
        );
        assert_eq!(
            agent_plan_endpoint("https://ark.cn-beijing.volces.com/api/plan/v3/chat/completions"),
            None
        );
        assert_eq!(
            agent_plan_endpoint("https://api.deepseek.com/chat/completions"),
            None
        );
    }

    #[test]
    #[cfg(feature = "remote-ai")]
    fn header_profile_roundtrip_keeps_secrets_out_of_settings_and_ipc() {
        use crate::credentials::{headers_account, token_result, TEST_DIRECTORY};
        use serde_json::json;
        let root = std::env::temp_dir().join(format!(
            "sift-ai-profile-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        TEST_DIRECTORY.set(Some(root.clone()));
        let data = root.join("store");
        let (store, _) = Store::open(sift_store::StorePaths::at(&data));
        store.update_settings(|settings| settings.ai.api_key_env.clear());
        let document_paths = [
            "verdicts.json",
            "cleanable.json",
            "decisions.json",
            "settings.json",
            "history.json",
            "routines.json",
            "environment.json",
        ]
        .map(|name| data.join(name));
        let assert_documents_have_no_credentials = || {
            for path in &document_paths {
                let bytes = std::fs::read(path).unwrap_or_else(|error| {
                    panic!("read Store document {}: {error}", path.display())
                });
                assert!(
                    !bytes
                        .windows(b"dummy-".len())
                        .any(|window| window == b"dummy-"),
                    "credential marker found in Store document {}",
                    path.display()
                );
            }
        };
        let mut draft = json!({
            "name":"Test", "provider":"custom", "model":"test", "endpoint":"https://example.invalid/v1/",
            "requiresOpenaiAuth":false, "wireApi":"responses",
            "headers":[{"name":"X-User-Api-Key","value":"dummy-secret"}, {"name":"Byted-Authorization","value":"Bearer dummy-token"}]
        });
        let save = |value: &serde_json::Value| {
            save_profile(&store, serde_json::from_value(value.clone()).unwrap())
        };
        let dto = save(&draft).unwrap();
        assert_documents_have_no_credentials();
        assert!(dto.has_token && !dto.enabled);
        assert_eq!(
            dto.profiles[0].endpoint,
            "https://example.invalid/v1/responses"
        );
        let account = headers_account(&dto.active_profile);
        let private = token_result(&account).unwrap().unwrap();
        assert!(private.contains("dummy-secret"));
        let public = serde_json::to_string(&dto).unwrap();
        assert!(public.contains("Byted-Authorization"));
        assert!(!public.contains("dummy"));
        assert!(!format!("{dto:?}").contains("dummy"));
        assert!(!serde_json::to_string(&store.settings())
            .unwrap()
            .contains("dummy"));
        assert!(ai_prompt_blocking(&store, "ping".into()).is_err());
        let mut ai = store.settings().ai;
        ai.enabled = true;
        assert!(crate::ai_provider::config(&ai).is_err());
        ai.consent_granted = true;
        let config = crate::ai_provider::config(&ai).unwrap();
        assert!(config.api_key.is_empty());
        assert_eq!(config.protocol, sift_analyze::Protocol::Responses);
        assert!(!format!("{config:?}").contains("dummy"));

        draft["id"] = json!(dto.active_profile);
        draft["headers"] = json!([{"name":"x-user-api-key","value":null}]);
        let saved = save(&draft).unwrap();
        assert_documents_have_no_credentials();
        assert_eq!(saved.profiles[0].header_names, ["x-user-api-key"]);
        let private = token_result(&account).unwrap().unwrap();
        assert!(private.contains("dummy-secret") && !private.contains("dummy-token"));
        draft["endpoint"] = json!("https://different.invalid");
        assert_eq!(save(&draft).unwrap_err(), "err.aiHeadersInvalid");
        draft["headers"] = json!([{"name":"Host","value":"dummy-secret"}]);
        assert_eq!(save(&draft).unwrap_err(), "err.aiHeadersInvalid");
        assert_eq!(token_result(&account).unwrap().unwrap(), private);

        draft["headers"] = json!([]);
        draft["requiresOpenaiAuth"] = json!(true);
        draft["token"] = json!("dummy-replacement");
        let saved = save(&draft).unwrap();
        assert_documents_have_no_credentials();
        assert!(saved.has_token && saved.profiles[0].header_names.is_empty());
        assert!(token_result(&account).unwrap().is_none());
        assert!(!serde_json::to_string(&saved).unwrap().contains("dummy"));
        store.save().unwrap();
        let folders = store.folders();
        assert!(folders.commit_revision(), "folder index writes must commit");
        let report = folders.maintain(false).expect("file-backed folder index");
        assert!(
            report.wal_truncated,
            "checkpoint must fold persisted WAL pages into the database"
        );
        drop(folders);
        drop(store);
        TEST_DIRECTORY.set(None);
        // Once the Store has saved all documents and its SQLite writer has
        // checkpointed, wait for the worker to close before reading the whole
        // directory. Windows denies raw reads while that writer still owns the
        // file (sharing violation 33); retries are bounded and every final
        // file must be readable, so no Store file is skipped on error.
        let read_store_files = || -> std::io::Result<Vec<(std::path::PathBuf, Vec<u8>)>> {
            let mut pending = vec![data.clone()];
            let mut files = Vec::new();
            while let Some(directory) = pending.pop() {
                for entry in std::fs::read_dir(directory)? {
                    let entry = entry?;
                    let path = entry.path();
                    let kind = entry.file_type()?;
                    if kind.is_dir() {
                        pending.push(path);
                    } else if kind.is_file() {
                        files.push((path.clone(), std::fs::read(&path)?));
                    } else {
                        return Err(std::io::Error::other(format!(
                            "unexpected non-file in isolated Store fixture: {}",
                            path.display()
                        )));
                    }
                }
            }
            Ok(files)
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let store_files = loop {
            match read_store_files() {
                Ok(files) => break files,
                Err(error)
                    if std::time::Instant::now() < deadline
                        && (matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                        ) || error.raw_os_error() == Some(33)) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => panic!("read every closed Store file: {error}"),
            }
        };
        let file_paths: std::collections::HashSet<_> =
            store_files.iter().map(|(path, _)| path.clone()).collect();
        for name in document_paths {
            assert!(
                file_paths.contains(&name),
                "missing Store document {}",
                name.display()
            );
        }
        let db_path = data.join("folder-index.sqlite");
        assert!(
            file_paths.contains(&db_path),
            "missing folder index database"
        );
        for (path, bytes) in &store_files {
            assert!(
                !bytes
                    .windows(b"dummy-".len())
                    .any(|window| window == b"dummy-"),
                "credential marker found in Store file {}",
                path.display()
            );
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn endpoint_normalization_fills_the_completions_route() {
        assert_eq!(
            normalize_endpoint_for("https://api.openai.com/v1", ""),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            normalize_endpoint_for("https://ark.cn-beijing.volces.com/api/v3/", ""),
            "https://ark.cn-beijing.volces.com/api/v3/chat/completions"
        );
        assert_eq!(
            normalize_endpoint_for("https://api.openai.com/v1/chat/completions", ""),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            normalize_endpoint_for("https://api.example.com", ""),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            normalize_endpoint_for("https://api.deepseek.com", "deepseek"),
            "https://api.deepseek.com/chat/completions"
        );
        assert_eq!(
            normalize_endpoint_for("https://api.deepseek.com/v1", "deepseek"),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(
            normalize_endpoint_for("https://api.deepseek.com", ""),
            "https://api.deepseek.com/chat/completions"
        );
        // Custom routes and Azure-style query strings are left alone.
        assert_eq!(
            normalize_endpoint_for("https://host/custom/route", ""),
            "https://host/custom/route"
        );
        assert_eq!(
            normalize_endpoint_for("https://x/openai/deployments/d/chat/completions?api-version=1", ""),
            "https://x/openai/deployments/d/chat/completions?api-version=1"
        );
    }

    #[test]
    fn safety_and_auto_mode_tokens_are_stable() {
        assert_eq!(safety_token(Safety::Safe), "safe");
        assert_eq!(safety_token(Safety::Review), "review");
        assert_eq!(safety_token(Safety::Keep), "keep");
        assert_eq!(auto_mode_token(AutoCleanMode::Off), "off");
        assert_eq!(auto_mode_token(AutoCleanMode::NotifyOnly), "notify");
        assert_eq!(auto_mode_token(AutoCleanMode::AutoApproved), "auto");
    }

    #[test]
    fn reasons_are_transported_with_their_kind() {
        let keyed = Reason::key_with("reason.rebuildableCache", vec!["npm".into()]);
        assert_eq!(reason_kind(&keyed), "key");
        assert_eq!(describe_reason(&keyed), "reason.rebuildableCache");
        assert_eq!(reason_params(&keyed), vec!["npm".to_string()]);

        let text = Reason::text("an old installer");
        assert_eq!(reason_kind(&text), "text");
        assert_eq!(describe_reason(&text), "an old installer");
        assert!(reason_params(&text).is_empty());
    }

    #[test]
    fn monitor_events_serialise_with_a_kind_tag() {
        let event = MonitorEvent::CleanupFinished {
            removed: 2,
            skipped: 1,
            failed: 0,
            bytes: 4096,
            paths: vec![PathBuf::from("/tmp/a")],
        };
        let json = monitor_event_json(&event);
        assert_eq!(json["kind"], "cleanupFinished");
        assert_eq!(json["removed"], 2);
        assert_eq!(json["skipped"], 1);
        assert_eq!(json["bytes"], 4096);
    }

    #[test]
    fn a_local_adjudicator_is_built_without_configuration() {
        let services = test_services();
        // Default settings have AI disabled, so the local rules are used and
        // nothing is transmitted.
        assert!(!services.store.settings().ai.is_usable());
        assert!(!remote_configured_without_consent(&services));
    }

    #[test]
    fn reviewed_batch_binds_method_epoch_scope_and_object() {
        let path = std::env::temp_dir().join(format!("sift-review-{}", std::process::id()));
        let item = ReportItem {
            epoch: 7,
            identity: Some("a".into()),
            key: sift_core::NodeKey::from_path(&path),
            name: "a".into(),
            display_path: "a".into(),
            is_dir: false,
            size: 12,
            fingerprint_size: 12,
            mtime_ms: 42,
            kind_token: "userMarked".into(),
            safety: Safety::Review,
        };
        let mut batch = ReviewedBatch {
            purpose: crate::quick_view::ScanPurpose::Formal,
            revision: 0,
            epoch: 7,
            root: std::env::temp_dir(),
            setting: "trash".into(),
            permanent: false,
            items: vec![ReviewedItem {
                path: path.to_string_lossy().into_owned(),
                fingerprint: item.fingerprint(),
                size: 12,
                is_dir: false,
                safety: "review".into(),
            }],
        };
        let report = HashMap::from([(path.clone(), item)]);
        assert!(batch.validate(&report, "trash", &[]).is_ok());
        batch.purpose = crate::quick_view::ScanPurpose::Preview;
        assert!(!batch.admitted(&ScanManager::new()));
        assert!(batch.validate(&report, "trash", &[]).is_err());
        batch.purpose = crate::quick_view::ScanPurpose::Formal;
        assert!(batch.validate(&report, "delete", &[]).is_err());
        batch.permanent = true;
        assert!(batch.validate(&report, "trash", &[]).is_err());
        batch.setting = "delete".into();
        assert!(batch.validate(&report, "delete", &[]).is_ok());
        assert!(batch
            .validate(&report, "delete", &[path.to_string_lossy().into_owned()])
            .is_err());
        batch.epoch += 1;
        assert!(batch.validate(&report, "delete", &[]).is_err());
        batch.epoch -= 1;
        batch.items[0].fingerprint.push('x');
        assert!(batch.validate(&report, "delete", &[]).is_err());
    }

    #[test]
    fn mark_path_accepts_directories_and_reports_recursive_metadata() {
        let manager = ScanManager::new();
        let services = test_services();
        let root =
            std::env::temp_dir().join(format!("sift-mark-dir-{}-{}", std::process::id(), now_ms()));
        let folder = root.join("folder").join("nested");
        let bundle = root.join("Demo.app");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&bundle).unwrap();
        let bytes = 8 * 1024 * 1024;
        let finding = mark_path_in(
            &manager,
            &services,
            folder.to_string_lossy().into_owned(),
            Some(bytes),
        )
        .expect("ordinary directory is markable");
        assert!(finding.is_dir);
        assert_eq!(finding.path, folder.to_string_lossy());
        assert!(
            finding.size >= bytes,
            "directory keeps the supplied subtree size"
        );
        assert_eq!(finding.safety, "review");
        assert_eq!(finding.source, "user");
        assert!(!finding.fingerprint.is_empty());
        {
            let report = services.last_report.lock().unwrap();
            let item = report
                .get(&folder)
                .expect("directory is registered for review validation");
            assert!(item.is_dir);
            assert_eq!(item.safety, Safety::Review);
        }
        let refused = mark_path_in(
            &manager,
            &services,
            bundle.to_string_lossy().into_owned(),
            None,
        );
        assert_eq!(refused.unwrap_err(), "delete.refused.bundle");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn live_changes_block_related_targets_and_all_unattended_cleanup() {
        let store = Arc::new(Store::in_memory());
        let folders = store.folders();
        let changed = "/scan/cache/active";
        assert!(folders.note_changed_dirs(&[changed.to_owned()]));
        assert!(folders.analysis_blocked());
        assert!(!folders.review_blocked());
        assert!(folders.overlaps_change("/scan/cache".as_ref()));
        assert!(folders.overlaps_change("/scan/cache/active/entry".as_ref()));
        assert!(!folders.overlaps_change("/scan/cache/active-old".as_ref()));
        let paths = vec!["/scan/other".to_owned(), changed.to_owned()];
        let report = HashMap::new();
        let results = perform_cleanup_with(&store, &report, &paths, false, None, Some(false), false, 0);
        assert_eq!(results.len(), 2);
        assert!(results
            .iter()
            .all(|r| r.error.as_deref() == Some("err.scanNotReady")));
        let automatic = perform_cleanup_with(&store, &report, &paths[..1], true, None, None, false, 0);
        assert_eq!(automatic[0].error.as_deref(), Some("err.scanNotReady"));
        folders.mark_audit_unknown(true);
        assert!(folders.review_blocked());
        folders.reset_analysis_scope();
        folders.mark_audit_unknown(false);
        assert!(folders.review_blocked());
        folders.mark_analysis_invalid(false);
        assert!(!folders.analysis_blocked() && !folders.overlaps_change(changed.as_ref()));
        // A cold epoch-zero baseline diff still blocks unattended cleanup but
        // is not a live change against a freshly marked manual target.
        assert!(folders.note_baseline_dirs(&[changed.to_owned()]));
        assert!(folders.analysis_blocked());
        assert!(!folders.review_blocked());
        assert!(!folders.overlaps_change(changed.as_ref()));
        folders.reset_analysis_scope();
        folders.mark_analysis_invalid(false);
        assert!(!folders.analysis_blocked());
    }

    #[test]
    fn reviewed_permanent_batch_preflights_all_objects_and_uses_bound_method() {
        let store = Arc::new(Store::in_memory());
        let root =
            std::env::temp_dir().join(format!("sift-batch-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir(&root).unwrap();
        let mut report = HashMap::new();
        let mut paths = Vec::new();
        for name in ["a", "b"] {
            let path = root.join(name);
            std::fs::write(&path, b"fixture").unwrap();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            paths.push(path.to_string_lossy().into_owned());
            report.insert(
                path.clone(),
                ReportItem {
                    epoch: 1,
                    identity: object_identity(&path),
                    key: sift_core::NodeKey::from_path(&path),
                    name: name.into(),
                    display_path: name.into(),
                    is_dir: false,
                    size: meta.len(),
                    fingerprint_size: meta.len(),
                    mtime_ms: meta_mtime_ms(&meta),
                    kind_token: "userMarked".into(),
                    safety: Safety::Review,
                },
            );
        }
        std::fs::write(root.join("b"), b"different").unwrap();
        assert!(store
            .folders()
            .note_changed_dirs(&[root.join("other").to_string_lossy().into_owned()]));
        let results = perform_cleanup_with(&store, &report, &paths, false, None, Some(true), false, 0);
        assert!(results.iter().all(|r| !r.ok));
        assert!(root.join("a").exists() && root.join("b").exists());
        let results = perform_cleanup_with(&store, &report, &paths[..1], false, None, Some(true), false, 0);
        assert!(results[0].ok, "{results:?}");
        assert!(!root.join("a").exists() && root.join("b").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn perform_cleanup_skips_items_whose_fingerprint_changed() {
        let services = test_services();
        let dir = std::env::temp_dir().join(format!("sift-cleanup-fp-{:?}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let path = dir.join("stale.bin");
        std::fs::write(&path, b"hello").unwrap();
        let original = std::fs::symlink_metadata(&path).unwrap();

        // Register the item in the last report with its ORIGINAL fingerprint.
        let item = ReportItem {
            epoch: 1,
            identity: object_identity(&path),
            key: sift_core::NodeKey::from_bytes(b"stale"),
            name: "stale.bin".into(),
            display_path: "~/tmp/stale.bin".into(),
            is_dir: false,
            size: original.len(),
            fingerprint_size: original.len(),
            mtime_ms: meta_mtime_ms(&original),
            kind_token: "installer".into(),
            safety: Safety::Review,
        };
        services
            .last_report
            .lock()
            .unwrap()
            .insert(path.clone(), item);

        // Rewrite after analysis: same path, different object.
        std::fs::write(&path, b"a much longer replacement body").unwrap();

        let text = path.to_string_lossy().into_owned();
        let results = perform_cleanup(&services, &[text], false);

        assert_eq!(results.len(), 1);
        assert!(!results[0].ok);
        assert_eq!(results[0].error.as_deref(), Some("err.fingerprintChanged"));
        assert!(path.exists(), "the changed file must not be deleted");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unchanged_file_passes_the_guard_despite_allocation_rounding() {
        // Regression: the guard used to be called with the reclaimable
        // (physical) size while `fingerprint_still_matches` reads `st_size`.
        // For a 1000-byte file APFS reports 4096 allocated, so every ordinary
        // file was refused as "changed" and never deleted.
        let dir = std::env::temp_dir().join(format!("sift-guard-{:?}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("download.apk");
        std::fs::write(&path, vec![7u8; 1000]).unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();

        #[cfg(unix)]
        let physical = {
            use std::os::unix::fs::MetadataExt;
            meta.blocks() * 512
        };
        #[cfg(not(unix))]
        let physical = meta.len();

        let item = ReportItem {
            epoch: 1,
            identity: object_identity(&path),
            key: sift_core::NodeKey::from_path(&path),
            name: "download.apk".into(),
            display_path: "~/Downloads/download.apk".into(),
            is_dir: false,
            size: physical,
            fingerprint_size: meta.len(),
            mtime_ms: meta_mtime_ms(&meta),
            kind_token: "packageInstaller".into(),
            safety: Safety::Safe,
        };

        assert!(
            still_describes_report_item(&item, &path),
            "an unchanged file must pass; physical={physical} logical={}",
            meta.len()
        );
        // A different logical size at the same path is a different object.
        std::fs::write(&path, vec![7u8; 2000]).unwrap();
        assert!(!still_describes_report_item(&item, &path));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End-to-end through the real trash: an unchanged, non-block-aligned
    /// file must actually leave its original location. Ignored by default
    /// because it writes to the real `~/.Trash` (a sandboxed CI may forbid
    /// that); run with `cargo test -p sift -- --ignored`.
    #[test]
    #[ignore = "requires writing to the real ~/.Trash"]
    fn cleanup_trashes_an_unchanged_file_end_to_end() {
        let services = test_services();
        let dir = std::env::temp_dir()
            .join(format!("sift-cleanup-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let path = dir.join("download.apk");
        std::fs::write(&path, vec![9u8; 1000]).unwrap();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        #[cfg(unix)]
        let physical = {
            use std::os::unix::fs::MetadataExt;
            meta.blocks() * 512
        };
        #[cfg(not(unix))]
        let physical = meta.len();

        let item = ReportItem {
            epoch: 1,
            identity: object_identity(&path),
            key: sift_core::NodeKey::from_path(&path),
            name: "download.apk".into(),
            display_path: "~/Downloads/download.apk".into(),
            is_dir: false,
            size: physical,
            fingerprint_size: meta.len(),
            mtime_ms: meta_mtime_ms(&meta),
            kind_token: "packageInstaller".into(),
            safety: Safety::Safe,
        };
        services
            .last_report
            .lock()
            .unwrap()
            .insert(path.clone(), item);

        let text = path.to_string_lossy().into_owned();
        let results = perform_cleanup(&services, &[text], false);

        assert_eq!(results.len(), 1);
        assert!(
            results[0].ok,
            "cleanup must succeed, got {:?}",
            results[0].error
        );
        assert!(!path.exists(), "the file must leave its original location");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn meta_mtime_ms(meta: &std::fs::Metadata) -> i64 {
        // `modified()` matches sift_monitor::policy::modified_ms on every
        // platform, including Windows FILETIME.
        meta.modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0)
    }

    fn routine_entry(kind: &str, safety: Safety, approved: bool) -> sift_store::CleanableEntry {
        sift_store::CleanableEntry {
            fingerprint: sift_analyze::PathFingerprint::new(
                sift_core::NodeKey::from_bytes(kind.as_bytes()),
                1,
                0,
                true,
            ),
            path: PathBuf::from(format!("/Users/me/project/{kind}")),
            display_path: format!("~/project/{kind}"),
            name: kind.to_string(),
            kind_token: kind.into(),
            size: 1,
            safety,
            confidence: 0.9,
            reason: Reason::key("reason.rebuildableCache"),
            source: VerdictSource::rule("dir.node_modules"),
            first_seen_ms: 0,
            last_seen_ms: 0,
            times_seen: 1,
            approved_for_auto: approved,
            cleanup_command: None,
            cleanup_method: "trashItem".into(),
            impact: Reason::key("reason.rebuildableCache"),
        }
    }

    #[test]
    fn routine_runs_only_safe_approved_items_of_its_kind() {
        let entries = vec![
            routine_entry("rebuildableCache", Safety::Safe, true),
            routine_entry("rebuildableCache", Safety::Safe, false),
            routine_entry("rebuildableCache", Safety::Review, true),
            routine_entry("otherKind", Safety::Safe, true),
        ];
        let paths = select_routine_paths(&entries, "rebuildableCache");
        assert_eq!(paths, vec!["/Users/me/project/rebuildableCache"]);
    }

    fn reviewed_from_finding(finding: &FindingDto) -> ReviewedItem {
        ReviewedItem {
            path: finding.path.clone(),
            fingerprint: finding.fingerprint.clone(),
            size: finding.size,
            is_dir: finding.is_dir,
            safety: finding.safety.clone(),
        }
    }

    fn manual_batch(root: &std::path::Path, items: Vec<ReviewedItem>) -> ReviewedBatch {
        ReviewedBatch {
            purpose: crate::quick_view::ScanPurpose::Manual,
            revision: 0,
            epoch: 0,
            root: root.to_path_buf(),
            setting: "trash".into(),
            permanent: false,
            items,
        }
    }

    #[test]
    fn manual_batch_admits_only_current_user_marked_fingerprints() {
        let manager = ScanManager::new();
        let services = test_services();
        let root =
            std::env::temp_dir().join(format!("sift-manual-{}-{}", std::process::id(), now_ms()));
        let folder = root.join("folder");
        let nested = folder.join("nested");
        let file = root.join("a.txt");
        let auto = root.join("auto-cache");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(&file, b"fixture").unwrap();
        std::fs::create_dir_all(&auto).unwrap();

        let folder_finding = mark_path_in(
            &manager,
            &services,
            folder.to_string_lossy().into_owned(),
            Some(8 * 1024 * 1024),
        )
        .unwrap();
        let nested_finding = mark_path_in(
            &manager,
            &services,
            nested.to_string_lossy().into_owned(),
            Some(4 * 1024 * 1024),
        )
        .unwrap();
        let file_finding = mark_path_in(
            &manager,
            &services,
            file.to_string_lossy().into_owned(),
            None,
        )
        .unwrap();
        let report = services.last_report.lock().unwrap().clone();

        let batch = manual_batch(
            &root,
            vec![
                reviewed_from_finding(&folder_finding),
                reviewed_from_finding(&file_finding),
            ],
        );
        assert!(batch.validate_manual(&report, "trash", &[], 0).is_ok());
        // The visible scan epoch can outlive the manager's internal epoch
        // after an unverified scan. The manual item remains bound by its mark-time fingerprint.
        let mut unverified_epoch_batch =
            manual_batch(&root, vec![reviewed_from_finding(&folder_finding)]);
        unverified_epoch_batch.epoch = 1;
        assert!(unverified_epoch_batch
            .validate_manual(&report, "trash", &[], 0)
            .is_ok());
        // Protected paths, ancestors of protected paths and wrong settings fail.
        assert!(batch
            .validate_manual(&report, "trash", &[folder.to_string_lossy().into_owned()], 0)
            .is_err());
        assert!(batch
            .validate_manual(&report, "trash", &[root.to_string_lossy().into_owned()], 0)
            .is_err());
        assert!(batch.validate_manual(&report, "delete", &[], 0).is_err());

        // A manual batch cannot include a nested child when its parent is also listed.
        let nested_batch = manual_batch(
            &root,
            vec![
                reviewed_from_finding(&folder_finding),
                reviewed_from_finding(&nested_finding),
            ],
        );
        assert!(nested_batch.validate_manual(&report, "trash", &[], 0).is_err());

        // A changed fingerprint is refused.
        let mut stale_item = reviewed_from_finding(&file_finding);
        stale_item.fingerprint.push('x');
        let stale_batch = manual_batch(&root, vec![stale_item]);
        assert!(stale_batch.validate_manual(&report, "trash", &[], 0).is_err());

        // An analysis-produced finding never rides a manual batch, even when its
        // DTO safety says review.
        let mut auto_item = ReportItem {
            epoch: 0,
            identity: object_identity(&auto),
            key: sift_core::NodeKey::from_path(&auto),
            name: "auto-cache".into(),
            display_path: "auto-cache".into(),
            is_dir: true,
            size: 4096,
            fingerprint_size: 4096,
            mtime_ms: meta_mtime_ms(&std::fs::symlink_metadata(&auto).unwrap()),
            kind_token: "cacheDirectory".into(),
            safety: Safety::Review,
        };
        let auto_fingerprint = auto_item.fingerprint();
        auto_item.identity = object_identity(&auto);
        let mut auto_report = report.clone();
        auto_report.insert(auto.clone(), auto_item);
        let auto_batch = manual_batch(
            &root,
            vec![ReviewedItem {
                path: auto.to_string_lossy().into_owned(),
                fingerprint: auto_fingerprint,
                size: 4096,
                is_dir: true,
                safety: "review".into(),
            }],
        );
        assert!(auto_batch
            .validate_manual(&auto_report, "trash", &[], 0)
            .is_err());
        // Formal batches cannot use manual purpose either.
        let mut formal_batch = manual_batch(&root, vec![reviewed_from_finding(&file_finding)]);
        formal_batch.purpose = crate::quick_view::ScanPurpose::Formal;
        assert!(formal_batch.validate(&report, "trash", &[]).is_err());

        // Paths outside the scope root and traversal are refused.
        let outside = std::env::temp_dir().join(format!(
            "sift-manual-outside-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::write(&outside, b"outside").unwrap();
        let outside_finding =
            mark_path_in(&manager, &services, outside.to_string_lossy().into_owned(), None)
                .unwrap();
        let outside_report = services.last_report.lock().unwrap().clone();
        let outside_batch = manual_batch(&root, vec![reviewed_from_finding(&outside_finding)]);
        assert!(outside_batch
            .validate_manual(&outside_report, "trash", &[], 0)
            .is_err());
        let _ = std::fs::remove_file(outside);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn manual_admission_binds_scope_revision_and_idle_watcher() {
        // Use a host-absolute path: `/scope` is absolute on Unix but only
        // root-relative on Windows, where `Path::is_absolute` also requires a
        // drive or UNC prefix.
        let root = std::env::temp_dir().join("sift-manual-admission-scope");
        assert!(root.is_absolute());
        let other = root.with_file_name("sift-manual-admission-other");
        let allowed = vec![root.clone()];
        let manual = crate::quick_view::ScanPurpose::Manual;
        assert!(manual_admitted(
            manual, 0, &root, false, false, 7, false, 7, &allowed
        ));
        let relative = PathBuf::from("scope");
        assert!(!manual_admitted(
            manual,
            0,
            &relative,
            false,
            false,
            7,
            false,
            7,
            std::slice::from_ref(&relative)
        ));
        assert!(!manual_admitted(
            crate::quick_view::ScanPurpose::Formal,
            0,
            &root,
            false,
            false,
            7,
            false,
            7,
            &allowed
        ));
        assert!(!manual_admitted(
            manual, 0, &root, true, false, 7, false, 7, &allowed
        ));
        assert!(!manual_admitted(
            manual, 0, &root, false, true, 7, false, 7, &allowed
        ));
        assert!(!manual_admitted(
            manual, 0, &root, false, false, 7, true, 7, &allowed
        ));
        assert!(!manual_admitted(
            manual, 0, &root, false, false, 8, false, 7, &allowed
        ));
        assert!(!manual_admitted(
            manual, 0, &other, false, false, 7, false, 7, &allowed
        ));
        assert!(!manual_admitted(
            manual,
            crate::quick_view::PREVIEW_BASE,
            &root,
            false,
            false,
            7,
            false,
            7,
            &allowed
        ));
    }

    #[test]
    fn manual_admission_waits_for_watcher_quiescence_and_times_out() {
        let watch = crate::watcher::FsWatcherState::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(40);
        assert!(wait_for_watcher_quiet(&watch, deadline));
        watch.stale.store(true, Ordering::Release);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(30);
        let started = std::time::Instant::now();
        assert!(!wait_for_watcher_quiet(&watch, deadline));
        assert!(started.elapsed() >= std::time::Duration::from_millis(25));
        let watch = std::sync::Arc::new(watch);
        let clearer = watch.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            clearer.stale.store(false, Ordering::Release);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        assert!(wait_for_watcher_quiet(&watch, deadline));
        handle.join().unwrap();
    }

    #[test]
    fn manual_target_guard_scopes_ancestor_sibling_changes_but_blocks_target_changes() {
        let manager = ScanManager::new();
        let services = test_services();
        let store = services.store();
        let root = std::env::temp_dir().join(format!(
            "sift-manual-scope-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let ancestor = root.join("home");
        let target = ancestor.join("target");
        let target_child = target.join("nested");
        std::fs::create_dir_all(&target_child).unwrap();
        std::fs::write(target.join("dummy.bin"), vec![0u8; 64 * 1024]).unwrap();
        let finding = mark_path_in(
            &manager,
            &services,
            target.to_string_lossy().into_owned(),
            Some(64 * 1024),
        )
        .unwrap();
        let mut batch = manual_batch(&root, vec![reviewed_from_finding(&finding)]);
        let report = services.last_report.lock().unwrap().clone();
        let folders = store.folders();
        let watch = crate::watcher::FsWatcherState::default();
        let admit = |batch: &ReviewedBatch| {
            batch.manual_paths(
                &manager,
                &watch,
                std::slice::from_ref(&root),
                &report,
                &store.settings().monitor,
                &folders,
            )
        };
        let outdated = Err("home.scan.outdated".to_string());
        watch.revision.store(3, Ordering::Release);
        assert_eq!(admit(&batch), outdated);
        batch.revision = 3;
        watch.stale.store(true, Ordering::Release);
        assert_eq!(admit(&batch), outdated);
        watch.stale.store(false, Ordering::Release);

        // A descendant edit invalidates the batch at both checkpoints,
        // even though the directory's own fingerprint still matches.
        let paths = admit(&batch).unwrap();
        batch.epoch = 1;
        assert_eq!(admit(&batch), Ok(paths.clone()));
        batch.epoch = 0;
        assert!(folders.note_changed_dirs(&[target_child.to_string_lossy().into_owned()]));
        assert_eq!(admit(&batch), outdated);
        let blocked = perform_cleanup_with(&store, &report, &paths, false, None, Some(true), true, 0);
        assert_eq!(blocked[0].error.as_deref(), Some("err.scanNotReady"));
        assert!(target.exists());

        folders.reset_analysis_scope();
        folders.mark_analysis_invalid(false);
        assert!(folders.note_baseline_dirs(&[target.to_string_lossy().into_owned()]));
        std::fs::create_dir(ancestor.join("sibling")).unwrap();
        assert!(folders.note_changed_dirs(&[ancestor.to_string_lossy().into_owned()]));
        assert!(folders.overlaps_change(&target));
        assert!(!folders.changed_within(&target));
        assert!(manual_change_conflict(&folders, &target, 1));
        let formal = perform_cleanup_with(&store, &report, &paths, false, None, Some(true), false, 0);
        let stale_zero_epoch = perform_cleanup_with(&store, &report, &paths, false, None, Some(true), true, 1);
        assert_eq!(stale_zero_epoch[0].error.as_deref(), Some("err.scanNotReady"));
        assert_eq!(formal[0].error.as_deref(), Some("err.scanNotReady"));
        assert!(target.exists());

        watch.revision.store(4, Ordering::Release);
        assert_eq!(admit(&batch), outdated);
        batch.revision = 4;
        assert_eq!(admit(&batch).unwrap(), paths);
        // Exercise the trash path without modifying the system trash.
        let cancel = sift_platform::trash::TrashCancel::new();
        cancel.cancel();
        let cancelled = perform_cleanup_with(
            &store,
            &report,
            &paths,
            false,
            Some(&cancel),
            Some(false),
            true,
            0,
        );
        assert!(cancelled[0].cancelled && target.exists());

        // Exercise actual removal only on the isolated fixture.
        store.update_settings(|s| s.monitor.cleanup_method = "delete".into());
        batch.setting = "delete".into();
        batch.permanent = true;
        let paths = admit(&batch).unwrap();
        let removed = perform_cleanup_with(
            &store,
            &report,
            &paths,
            false,
            None,
            Some(batch.permanent),
            true,
            0,
        );
        assert!(removed[0].ok, "{removed:?}");
        assert!(!target.exists());
        assert!(ancestor.join("sibling").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn manual_cleanup_ignores_unrelated_audit_unknown_but_keeps_live_and_fingerprint_guards() {
        let manager = ScanManager::new();
        let services = test_services();
        let store = services.store();
        let root =
            std::env::temp_dir().join(format!("sift-manual-run-{}-{}", std::process::id(), now_ms()));
        let folder = root.join("folder");
        let file = root.join("changed.bin");
        let rejected = folder.join("nested");
        std::fs::create_dir_all(&rejected).unwrap();
        std::fs::write(&file, b"original").unwrap();

        let folder_finding = mark_path_in(
            &manager,
            &services,
            folder.to_string_lossy().into_owned(),
            Some(4096),
        )
        .unwrap();
        let file_finding =
            mark_path_in(&manager, &services, file.to_string_lossy().into_owned(), None).unwrap();
        let rejected_finding = mark_path_in(
            &manager,
            &services,
            rejected.to_string_lossy().into_owned(),
            None,
        )
        .unwrap();
        assert_eq!(folder_finding.safety, "review");
        assert_eq!(file_finding.safety, "review");
        assert_eq!(rejected_finding.safety, "review");
        let report = services.last_report.lock().unwrap().clone();

        // An incomplete epoch-zero cold audit marks the whole index unknown;
        // scan-backed cleanup stays blocked, manual cleanup stays scoped to
        // the marked target and its fingerprint.
        store.folders().mark_audit_unknown(true);
        assert!(store
            .folders()
            .note_baseline_dirs(&[rejected.to_string_lossy().into_owned()]));
        assert!(store.folders().review_blocked());
        let formal = perform_cleanup_with(
            &store,
            &report,
            &[folder.to_string_lossy().into_owned()],
            false,
            None,
            Some(false),
            false,
            0,
        );
        assert!(formal
            .iter()
            .all(|row| !row.ok && row.error.as_deref() == Some("err.scanNotReady")));

        // A live change overlapping the target still blocks manual cleanup.
        assert!(store
            .folders()
            .note_changed_dirs(&[folder.join("nested").to_string_lossy().into_owned()]));
        let changed = perform_cleanup_with(
            &store,
            &report,
            &[folder.to_string_lossy().into_owned()],
            false,
            None,
            Some(true),
            true,
            0,
        );
        assert!(changed
            .iter()
            .all(|row| !row.ok && row.error.as_deref() == Some("err.scanNotReady")));
        assert!(folder.exists());

        // A rejected branch (target or ancestor) blocks manual cleanup.
        store.folders().reject(&rejected.to_string_lossy());
        assert!(store
            .folders()
            .rejected_conflicts(std::path::Path::new(&rejected)));
        assert!(store
            .folders()
            .rejected_conflicts(std::path::Path::new(&folder)));
        assert!(store
            .folders()
            .rejected_conflicts(&folder.join("nested").join("deep")));
        assert!(!store
            .folders()
            .rejected_conflicts(std::path::Path::new(&file)));

        // A rewritten file is refused and left on disk.
        std::fs::write(&file, b"a different body").unwrap();
        let rewritten = perform_cleanup_with(
            &store,
            &report,
            &[file.to_string_lossy().into_owned()],
            false,
            None,
            Some(true),
            true,
            0,
        );
        assert_eq!(
            rewritten[0].error.as_deref(),
            Some("err.fingerprintChanged")
        );
        assert!(file.exists());

        // An unchanged manual file is accepted even while the index is unknown.
        let clean_file = root.join("keep.bin");
        std::fs::write(&clean_file, b"unchanged").unwrap();
        let clean_finding =
            mark_path_in(&manager, &services, clean_file.to_string_lossy().into_owned(), None)
                .unwrap();
        let clean_report = services.last_report.lock().unwrap().clone();
        let mut clean_report_guard = report.clone();
        clean_report_guard.insert(clean_file.clone(), clean_report[&clean_file].clone());
        let cleaned = perform_cleanup_with(
            &store,
            &clean_report_guard,
            &[clean_file.to_string_lossy().into_owned()],
            false,
            None,
            Some(true),
            true,
            0,
        );
        assert!(cleaned[0].ok, "{cleaned:?}");
        assert!(!clean_file.exists());
        assert_eq!(clean_finding.safety, "review");

        // A manual batch refuses an automatic finding even if it somehow
        // reaches the executor with the same path.
        let mut mixed = report.clone();
        mixed.insert(
            root.join("auto").clone(),
            ReportItem {
                epoch: 0,
                identity: Some("identity".into()),
                key: sift_core::NodeKey::from_bytes(b"auto"),
                name: "auto".into(),
                display_path: "auto".into(),
                is_dir: false,
                size: 1,
                fingerprint_size: 1,
                mtime_ms: 0,
                kind_token: "installer".into(),
                safety: Safety::Review,
            },
        );
        let auto_path = root.join("auto");
        std::fs::write(&auto_path, b"x").unwrap();
        mixed.get_mut(&auto_path).unwrap().identity = object_identity(&auto_path);
        let auto_results = perform_cleanup_with(
            &store,
            &mixed,
            &[auto_path.to_string_lossy().into_owned()],
            false,
            None,
            Some(true),
            true,
            0,
        );
        assert!(!auto_results[0].ok);
        assert!(auto_path.exists());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejected_conflicts_cover_target_ancestors_and_descendants() {
        let index = sift_store::FolderIndex::default();
        index.reject("/scope/a/denied");
        assert!(index.rejected_conflicts(std::path::Path::new("/scope/a")));
        assert!(index.rejected_conflicts(std::path::Path::new("/scope/a/denied")));
        assert!(index.rejected_conflicts(std::path::Path::new("/scope/a/denied/deep")));
        assert!(!index.rejected_conflicts(std::path::Path::new("/scope/a/other")));
        assert!(!index.rejected_conflicts(std::path::Path::new("/scope/ab")));
    }
}
