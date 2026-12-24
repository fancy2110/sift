//! No native window, user Store, volume walk or application inventory.
//! Replay the serialized messages with scripts/scan-trace.cjs.
use super::*;
use crate::{fetch_queue::FetchQueue, pages::DirectoryPages, watcher::FsWatcherState};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::PermissionsExt, sync::mpsc, time::Duration};
use tauri::{ipc::*, test::*, Listener};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::set_permissions(
            self.0.join("scan/private"),
            fs::Permissions::from_mode(0o700),
        );
        fs::remove_dir_all(&self.0).unwrap();
    }
}

// Time the synchronous portion of Tauri dispatch separately from the reply.
// get_ipc_response alone would conflate waiting on the caller and the worker.
fn invoke(view: &tauri::Webview, cmd: &str, args: Value) -> (u128, String) {
    let (tx, rx) = mpsc::channel();
    let start = Instant::now();
    view.clone().on_message(
        tauri::webview::InvokeRequest {
            cmd: cmd.into(),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: "tauri://localhost".parse().unwrap(),
            body: InvokeBody::Json(args),
            headers: Default::default(),
            invoke_key: view.app_handle().invoke_key().into(),
        },
        Box::new(move |_, _, response, _, _| tx.send(response).unwrap()),
    );
    let dispatch = start.elapsed().as_micros();
    match rx.recv_timeout(Duration::from_secs(90)).unwrap() {
        InvokeResponse::Ok(InvokeResponseBody::Json(body)) => (dispatch, body),
        _ => panic!("{cmd} failed"),
    }
}

#[test]
#[ignore = "records a real scan of 130k temporary files for scripts/scan-trace.cjs"]
fn record_scan_trace() {
    let dir = std::env::temp_dir().join(format!("sift-trace-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let fixture = Fixture(dir);
    let root = fixture.0.join("scan");
    fs::create_dir(&root).unwrap();
    for i in 0..24000 {
        let mut folder = root.join(format!("project-{i:05}"));
        fs::create_dir(&folder).unwrap();
        if i % 4 == 0 {
            folder.push("node_modules");
            fs::create_dir(&folder).unwrap();
        }
        for j in 0..5 {
            fs::write(
                folder.join(format!("file-{j}")),
                vec![
                    1u8;
                    if j == 0 && i % 400 == 0 {
                        9 << 20
                    } else if j == 0 {
                        (i % 4 + 1) * 4096
                    } else {
                        0
                    }
                ],
            )
            .unwrap();
        }
    }
    for i in 0..10000 {
        fs::write(root.join(format!("loose-{i}.bin")), []).unwrap();
    }
    for i in 0..3 {
        fs::write(root.join(format!("archive-{i}.tmp")), vec![42u8; 16 << 20]).unwrap();
    }
    fs::create_dir(root.join("private")).unwrap();
    fs::set_permissions(root.join("private"), fs::Permissions::from_mode(0)).unwrap();

    let paths = StorePaths::at(fixture.0.join("store"));
    let (store, _) = sift_store::Store::open(paths.clone());
    assert!(!store.settings().ai.is_usable());
    let manager = ScanManager::new();
    *manager.journal.lock().unwrap() = Some(Arc::new(
        SqliteScanJournal::open(paths.scan_journal()).unwrap(),
    ));
    let app = tauri::Builder::default()
        .runtime(MockRuntimeInitAttrs::default())
        .enable_macos_default_menu(false)
        .manage(manager)
        .manage(AppServices::with_store_for_test(Arc::new(store)))
        .manage(FetchQueue::default())
        .manage(FsWatcherState::default())
        .manage(DirectoryPages::default())
        .invoke_handler(tauri::generate_handler![
            start_scan,
            scan_subscription,
            list_dir_files,
            scan_children,
            crate::explorer::list_dir_entries,
            crate::analyze::analyze_current
        ])
        .build(mock_context(noop_assets()))
        .unwrap();
    let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();
    let view: &tauri::Webview<_> = window.as_ref();
    let (tx, rx) = mpsc::channel();
    let clock = Instant::now();
    for name in ["scan://started", "scan://batch", "scan://done"] {
        let send = tx.clone();
        app.listen(name, move |e| {
            let _ = send.send((clock.elapsed().as_micros(), name, e.payload().to_owned()));
        });
    }
    let (dispatch, epoch) = invoke(view, "start_scan", json!({"root":root,"focus":root}));
    let returned = clock.elapsed().as_micros();
    assert_eq!(epoch, "1");
    let mut messages = vec![];
    let mut polls = vec![];
    let mut pages = vec![];
    let mut listings = vec![];
    let mut first = true;
    loop {
        let (time, name, body) = rx.recv_timeout(Duration::from_secs(90)).unwrap();
        let done = name == "scan://done";
        let batch = name == "scan://batch";
        let final_batch = batch && body.contains("\"percent\":100.");
        messages.push((time, name, body));
        if batch && first || final_batch {
            first = false;
            let at = clock.elapsed().as_micros();
            let (blocked, snapshot) = invoke(view, "scan_subscription", json!({}));
            polls.push((at, blocked, clock.elapsed().as_micros() - at, snapshot));
        }
        if (batch && pages.is_empty()) || done {
            let listing_start = Instant::now();
            let (_, listing) = invoke(view, "list_dir_entries", json!({"path":root}));
            listings.push((listing_start.elapsed().as_micros(), listing));
            let cmd = if done {
                "scan_children"
            } else {
                "list_dir_files"
            };
            let mut cursor = Value::Null;
            loop {
                let start = Instant::now();
                let (_, page) = invoke(view, cmd, json!({"path":root,"cursor":cursor}));
                let us = start.elapsed().as_micros();
                cursor = serde_json::from_str::<Value>(&page).unwrap()["cursor"].take();
                pages.push((cmd, us, page));
                if cursor.is_null() {
                    break;
                }
            }
        }
        if done {
            break;
        }
    }
    let done: Value = serde_json::from_str(&messages.last().unwrap().2).unwrap();
    assert!(polls.len() >= 2, "missing final commit probe");
    assert_eq!(done["failed"], false);
    assert_eq!(done["cancelled"], false);
    assert_eq!(done["progress"]["dirs"], 30002);
    assert_eq!(done["progress"]["files"], 130003);
    println!("done={done} dispatch_us={dispatch} returned_us={returned} subscription_us={polls:?}");
    if std::env::var_os("SIFT_ASSERT_DISPATCH").is_some() {
        assert!(dispatch < 16000 && polls.iter().all(|p| p.1 < 16000));
    }

    let manager = app.state::<ScanManager>();
    let services = app.state::<AppServices>();
    crate::watcher::unwatch_fs(app.state());
    // Exercise local rules + persistence using an isolated inventory.
    let redacted = sift_apps::redact_path(&root, dirs::home_dir().as_deref());
    let context = sift_apps::ScanContext {
        roots: vec![redacted.clone()],
        projects: vec![sift_apps::ProjectFact {
            root: redacted,
            pm: "npm".into(),
            manifest: "package.json".into(),
            lockfile: None,
            pm_version: None,
            dirty: false,
        }],
        ..Default::default()
    };
    services
        .store
        .record_environment(context, vec![], chrono::Utc::now().timestamp_millis());
    let start = Instant::now();
    let (_, analysis) = invoke(view, "analyze_current", json!({}));
    let analysis_us = start.elapsed().as_micros();
    let analysis: Value = serde_json::from_str(&analysis).unwrap();
    if let Some(control) = manager.control.lock().unwrap().take() {
        control.shutdown();
    }
    let output = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/scan-trace.json");
    fs::create_dir_all(output.parent().unwrap()).unwrap();
    fs::write(
        output,
        serde_json::to_vec(&json!({
            "root":root, "dispatch":dispatch,"returned":returned, "polls":polls,
            "events":messages,"pages":pages,"listings":listings,"analysis":analysis,"analysisUs":analysis_us,
        }))
        .unwrap(),
    )
    .unwrap();
}
