//! One transient, read-only client. Neither the runner nor the classifier
//! receives an AppHandle, Store, watcher, adjudicator or permission broker.
//! There are no scan:// events: each invocation returns one root's result.
use crate::scanner::ScanManager;
use serde::{Deserialize, Serialize};
use sift_core::{ScanEvent, ScanId, ScanOutcome, ScanTree};
use sift_platform::dir::PreviewRoot;
use sift_scan::{ScanControl, ScanEngine};
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};
use tauri::State;

// Disjoint, exactly representable JS integers. Legacy batches that don't
// carry a purpose must also pass the epoch test.
pub(crate) const PREVIEW_BASE: u64 = 1 << 52;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ScanPurpose {
    #[default]
    Formal,
    Preview,
    /// A reviewed batch made only of paths the user explicitly marked from
    /// Browse. It is admitted without a completed scan, so it carries its own
    /// mark-time fingerprint and live re-verification instead of scan state.
    Manual,
}

impl ScanPurpose {
    pub(crate) fn formal(self, epoch: u64) -> bool {
        self == Self::Formal && (1..PREVIEW_BASE).contains(&epoch)
    }
}

#[derive(Default)]
pub(crate) struct QuickViews {
    inner: Mutex<Session>,
}

#[derive(Default)]
struct Session {
    sequence: u64,
    epoch: Option<u64>,
    revision: u64,
    control: Option<ScanControl>,
}

impl QuickViews {
    pub(crate) fn active(&self) -> bool {
        self.inner.lock().unwrap().epoch.is_some()
    }

    pub(crate) fn begin(&self) -> u64 {
        let mut state = self.inner.lock().unwrap();
        if let Some(old) = state.control.take() {
            old.cancel();
        }
        state.sequence += 1;
        let epoch = PREVIEW_BASE + state.sequence;
        state.epoch = Some(epoch);
        state.revision = 0;
        epoch
    }

    pub(crate) fn close(&self, expected: Option<u64>) {
        let mut state = self.inner.lock().unwrap();
        if expected.is_some() && expected != state.epoch {
            return;
        }
        state.epoch = None;
        if let Some(old) = state.control.take() {
            old.cancel();
        }
    }

    pub(crate) fn measure(
        &self,
        epoch: u64,
        revision: u64,
        root: String,
    ) -> Result<Measurement, QuickError> {
        self.measure_with(
            epoch,
            revision,
            root,
            sift_analyze::rules::preview_directory,
        )
    }

    fn measure_with(
        &self,
        epoch: u64,
        revision: u64,
        root: String,
        matches: impl FnMut(&str, &Path) -> bool,
    ) -> Result<Measurement, QuickError> {
        {
            let mut state = self.inner.lock().unwrap();
            if state.epoch != Some(epoch) || state.control.is_some() || revision <= state.revision {
                return Err(QuickError::Stopped);
            }
            state.revision = revision;
        }
        // Opening a protected or offline directory can block. Never hold the
        // session lock (or the formal start gate) across filesystem I/O.
        let scope = Arc::new(
            PreviewRoot::open(Path::new(&root)).map_err(|e| match e.kind() {
                std::io::ErrorKind::PermissionDenied => QuickError::Denied,
                _ => QuickError::Failed,
            })?,
        );
        let current = |s: &Session| s.epoch == Some(epoch) && s.revision == revision;
        let handle = {
            let mut state = self.inner.lock().unwrap();
            if !current(&state) {
                return Err(QuickError::Stopped);
            }
            let handle = ScanEngine::new()
                .preview(ScanId(epoch), scope.clone())
                .map_err(|_| QuickError::Failed)?;
            state.control = Some(handle.control());
            handle
        };
        let control = handle.control();
        let result = (|| {
            let (outcome, progress) = handle
                .events
                .iter()
                .find_map(|event| match event {
                    ScanEvent::Finished {
                        outcome, progress, ..
                    } => Some((outcome, progress)),
                    _ => None,
                })
                .ok_or(QuickError::Failed)?;
            if outcome == ScanOutcome::Cancelled || control.is_cancelled() {
                return Err(QuickError::Stopped);
            }
            if outcome != ScanOutcome::Completed || !scope.unchanged() {
                return Err(QuickError::Failed);
            }
            let mut tree = handle.tree.lock().map_err(|_| QuickError::Failed)?;
            let node = tree.node(tree.root()).ok_or(QuickError::Failed)?;
            let complete = !node.partial
                && !node.estimated()
                && !node.pending()
                && !node.denied()
                && !node.awaiting()
                && progress.denied == 0
                && progress.awaiting == 0
                && progress.boundary_skipped == 0
                && tree.total() == progress.bytes;
            let matches = if complete {
                Some(classify(&mut tree, scope.path(), &control, matches)?)
            } else {
                None
            };
            Ok(Measurement {
                purpose: ScanPurpose::Preview,
                epoch,
                revision,
                root,
                measured_at: chrono::Utc::now().timestamp_millis(),
                bytes: complete.then(|| progress.bytes.dominant()),
                files: complete.then_some(progress.files),
                denied: progress.denied,
                awaiting: progress.awaiting,
                skipped: progress.boundary_skipped,
                matches,
            })
        })();
        control.shutdown();
        let mut state = self.inner.lock().unwrap();
        if !current(&state) {
            return Err(QuickError::Stopped);
        }
        state.control = None;
        result
    }
}

/// Count patterns only. Even a match has no path, verdict, authorization or
/// estimated savings in the response. Ignore the root and protected bundles.
fn classify(
    tree: &mut ScanTree,
    root: &Path,
    control: &ScanControl,
    mut matches: impl FnMut(&str, &Path) -> bool,
) -> Result<u32, QuickError> {
    let mut count = 0;
    for i in 1..tree.node_count() {
        if control.is_cancelled() {
            return Err(QuickError::Stopped);
        }
        if !tree.node(i).is_some_and(|n| {
            n.is_dir()
                && !n.is_symlink()
                && !n.partial
                && !n.estimated()
                && !n.pending()
                && !n.awaiting()
                && !n.denied()
        }) {
            continue;
        }
        let text = tree.path(i);
        let path = Path::new(&text);
        if !path.strip_prefix(root).is_ok_and(|p| {
            p.file_name().is_some() && p.components().all(|c| matches!(c, Component::Normal(_)))
        }) || sift_core::deletable::inside_bundle(path)
            || sift_core::deletable::is_protected_location(path)
        {
            continue;
        }
        if matches(&tree.name_string(i), path) {
            count += 1;
        }
    }
    Ok(count)
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum QuickError {
    Denied,
    Failed,
    Stopped,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Measurement {
    purpose: ScanPurpose,
    epoch: u64,
    revision: u64,
    root: String,
    measured_at: i64,
    bytes: Option<u64>,
    files: Option<u64>,
    denied: u64,
    awaiting: u64,
    skipped: u64,
    matches: Option<u32>,
}

#[tauri::command]
pub fn quick_locations() -> Vec<String> {
    // Resolve platform known folders only. No probing for existence before
    // selection, no home walks, no default selection (including cloud paths).
    let mut paths = Vec::new();
    for path in [dirs::download_dir(), dirs::desktop_dir(), dirs::cache_dir()]
        .into_iter()
        .flatten()
    {
        if let Ok(text) = path.into_os_string().into_string() {
            if Path::new(&text).is_absolute() && !paths.contains(&text) {
                paths.push(text);
            }
        }
    }
    paths
}

#[tauri::command]
pub async fn begin_quick_view(app: tauri::AppHandle, formal_epoch: u64) -> Result<u64, QuickError> {
    use tauri::Manager;
    tauri::async_runtime::spawn_blocking(move || {
        let manager = app.state::<ScanManager>();
        let _gate = manager.start_gate.lock().unwrap();
        if manager.is_running() || manager.epoch() != formal_epoch {
            return Err(QuickError::Stopped);
        }
        Ok(manager.quick.begin())
    })
    .await
    .map_err(|_| QuickError::Failed)?
}

#[tauri::command]
pub fn close_quick_view(manager: State<'_, ScanManager>, epoch: u64) {
    manager.quick.close(Some(epoch));
}

#[tauri::command]
pub async fn measure_folder(
    app: tauri::AppHandle,
    epoch: u64,
    revision: u64,
    root: String,
) -> Result<Measurement, QuickError> {
    use tauri::Manager;
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<ScanManager>()
            .quick
            .measure(epoch, revision, root)
    })
    .await
    .map_err(|_| QuickError::Failed)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::{analyze_current_with, AppServices};
    use sift_store::Store;
    use std::{fs, path::PathBuf};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new(tag: &str) -> Self {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .join("target")
                .join(format!("quick-{}-{tag}", std::process::id()));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn text(&self) -> String {
            self.0.to_str().unwrap().to_string()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn isolated_from_formal_store_tray_schedule_and_monitor() {
        let fixture = Fixture::new("isolated");
        let root = fixture.text();
        fs::create_dir(fixture.0.join("node_modules")).unwrap();
        fs::write(fixture.0.join("node_modules/file"), [0; 8192]).unwrap();
        let services = AppServices::with_store_for_test(Arc::new(Store::in_memory()));
        let store = services.store();
        let folders = store.folders();
        folders.apply_measured_size(&root, 1234, true);
        let before = (
            folders.revision(),
            folders.live_revision(),
            store.change_revision(),
            store.environment().updated_at_ms,
        );
        let m = ScanManager::new();
        let epoch = m.quick.begin();
        let result = m.quick.measure(epoch, 1, root.clone()).unwrap();
        assert_eq!(result.purpose, ScanPurpose::Preview);
        assert!(!result.purpose.formal(result.epoch));
        assert_eq!(result.matches, Some(1));
        assert_eq!(result.files, Some(1));
        assert!(result.bytes.unwrap() > 0);
        assert!(analyze_current_with(&services, &m).is_err());
        m.quick.close(Some(epoch));
        assert!(m.last_root().is_none()); // tray and monitor startup
        assert_eq!(m.epoch(), 0);
        assert!(m.last_tree().is_none());
        assert!(!m.cleanup_ready(epoch));
        assert_eq!(m.pending_permissions(), 0);
        assert_eq!(folders.size(&root).size, Some(1234));
        assert_eq!(
            before,
            (
                folders.revision(),
                folders.live_revision(),
                store.change_revision(),
                store.environment().updated_at_ms
            )
        );
        assert_eq!(store.verdict_count(), 0);
        assert_eq!(store.cleanable_len(), 0);
        assert!(store.history().is_empty());
        let source: &dyn sift_monitor::CleanupSource = store.as_ref();
        let entries = source.cleanable();
        assert!(entries.entries().is_empty());
        assert!(
            crate::schedule::select_approved_paths(entries.entries(), Some(&fixture.0)).is_empty()
        );
    }

    #[test]
    fn patterns_receive_only_in_scope_real_directories() {
        let fixture = Fixture::new("patterns");
        let root = fixture.0.join("target");
        for name in ["node_modules", ".Trash", "App.app/build", "plain"] {
            fs::create_dir_all(root.join(name)).unwrap();
        }
        fs::write(root.join("plain/installer.dmg"), "one").unwrap();
        fs::create_dir(fixture.0.join("Downloads")).unwrap();
        fs::write(fixture.0.join("Downloads/installer.dmg"), "two").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(fixture.0.join("Downloads"), root.join("cache")).unwrap();
        let quick = QuickViews::default();
        let mut seen = vec![];
        let measured = quick
            .measure_with(
                quick.begin(),
                1,
                root.to_str().unwrap().into(),
                |name, path| {
                    assert_eq!(path.parent(), Some(root.as_path()));
                    seen.push(name.to_string());
                    sift_analyze::rules::preview_directory(name, path)
                },
            )
            .unwrap();
        seen.sort();
        assert_eq!(seen, [".Trash", "node_modules", "plain"]);
        assert_eq!(measured.matches, Some(1));
        assert_eq!(measured.files, Some(if cfg!(unix) { 2 } else { 1 }));
    }

    #[cfg(unix)]
    #[test]
    fn alias_escape_and_root_replacement_fail_closed() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new("alias");
        let root = fixture.0.join("root");
        fs::create_dir(&root).unwrap();
        let outside = fixture.0.join("other");
        fs::create_dir_all(outside.join("child")).unwrap();
        symlink(&outside, root.join("escape")).unwrap();
        for invalid in [
            PathBuf::from("relative"),
            root.join("../other"),
            root.join("escape"),
            root.join("escape/child"),
        ] {
            assert!(PreviewRoot::open(&invalid).is_err());
        }
        let pinned = PreviewRoot::open(&root).unwrap();
        let mut buf = sift_platform::dir::BulkBuffer::new();
        for invalid in [
            root.join("../other"),
            outside.clone(),
            root.join("escape/child"),
        ] {
            assert!(pinned
                .read(&invalid, &mut buf, |_| panic!("escaped scope"))
                .is_err());
        }
        fs::rename(&root, fixture.0.join("renamed")).unwrap();
        symlink(&outside, &root).unwrap();
        assert!(!pinned.unchanged());
        assert!(pinned
            .read(&root.join("child"), &mut buf, |_| panic!(
                "read replacement"
            ))
            .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn deep_denial_has_no_zero_or_permission_proof() {
        use std::os::unix::fs::PermissionsExt;
        let fixture = Fixture::new("denial");
        let locked = (0..85).fold(fixture.0.clone(), |p, _| p.join("d"));
        fs::create_dir_all(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0)).unwrap();
        let denied = fs::read_dir(&locked).is_err();
        let quick = QuickViews::default();
        let result = quick.measure(quick.begin(), 1, fixture.text());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        if denied {
            let row = result.unwrap();
            assert_eq!((row.bytes, row.files, row.matches), (None, None, None));
            assert!(row.denied > 0);
        }
        let row = quick.measure(quick.begin(), 1, fixture.text()).unwrap();
        assert_eq!((row.bytes, row.files), (Some(0), Some(0)));
    }

    #[test]
    fn close_cancels_the_engine_not_the_formal_control() {
        let fixture = Fixture::new("worker");
        for i in 0..200 {
            fs::create_dir(fixture.0.join(i.to_string())).unwrap();
        }
        let m = ScanManager::new();
        let epoch = m.quick.begin();
        let pin = Arc::new(PreviewRoot::open(&fixture.0).unwrap());
        let handle = ScanEngine::with_workers(1)
            .preview(ScanId(epoch), pin)
            .unwrap();
        m.quick.inner.lock().unwrap().control = Some(handle.control());
        m.cancel_current(); // formal/tray control cannot target a preview
        assert!(!handle.control().is_cancelled());
        m.quick.close(Some(epoch));
        assert!(handle.control().is_cancelled());
        handle.join();
        assert!(m.control.lock().unwrap().is_none());
        assert_eq!(m.pending_permissions(), 0);
    }

    #[test]
    fn replacement_cancels_running_analysis_and_fences_old_commands() {
        let fixture = Fixture::new("cancel");
        fs::create_dir(fixture.0.join("build")).unwrap();
        let quick = QuickViews::default();
        let old = quick.begin();
        let mut next = 0;
        let result = quick.measure_with(old, 1, fixture.text(), |_, _| {
            next = quick.begin();
            true
        });
        assert_eq!(result.unwrap_err(), QuickError::Stopped);
        quick.close(Some(old));
        assert_eq!(
            quick.measure(old, 2, fixture.text()).unwrap_err(),
            QuickError::Stopped
        );
        assert_eq!(
            quick.measure(next, 1, fixture.text()).unwrap().matches,
            Some(1)
        );
        assert_eq!(
            quick.measure(next, 1, fixture.text()).unwrap_err(),
            QuickError::Stopped
        );
        quick.close(None);
        assert_eq!(
            quick.measure(next, 2, fixture.text()).unwrap_err(),
            QuickError::Stopped
        );
    }
}
