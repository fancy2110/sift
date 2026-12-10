//! Item 138 (B3) steady-state memory verification harness.
//!
//! Drives the real scan engine, the durable SQLite journal and the
//! `FolderIndex` spill the same way the app does — pump `DirectoryListed`
//! events into `apply_scan_nodes`, spill on `Finished` — then simulates
//! front-end drill browsing against the index while an external sampler
//! records RSS.
//!
//! Phases are printed as `PHASE <name> <epoch-ms>` lines; the companion
//! script `scripts/measure-steady-state.sh` samples the process RSS every
//! second and computes the median per phase window, so the numbers cover
//! scan-peak / spill / browse steady state on a real root (e.g. ~/Library).
//!
//! Modes:
//!   * default — fresh in-memory index: scan with journal, spill on finish,
//!     then browse (the theoretical cold first-run path; the app itself
//!     always starts spilled).
//!   * `--spilled-scan` — the real app flow: open an existing spilled index
//!     and scan into it (writes go straight to SQLite through bounded LRU
//!     caches, so the in-memory tree never grows).
//!   * `--serve` — reopen an existing spilled index in a new process and
//!     browse it (the "new process after restart" case, ~MiB steady state).
//!
//! Run: cargo run --release -p sift-store --example steady_state_bench -- \
//!        ~/Library /tmp/sift-steady-state [--browse-seconds 300] [--serve]
//!        [--spilled-scan]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sift_core::{ScanEvent, ScanId, ScanPolicy, ScanRequest};
use sift_scan::{ScanEngine, ScanHandle};
use sift_store::{FolderIndex, SqliteScanJournal, folder_db::FolderDb};

fn phase(name: &str) {
    use std::io::Write;
    let epoch_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    println!("PHASE {name} {epoch_ms}");
    std::io::stdout().flush().ok();
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut root: Option<PathBuf> = None;
    let mut scratch: Option<PathBuf> = None;
    let mut browse_seconds = 300u64;
    let mut serve = false;
    let mut spilled_scan = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--browse-seconds" => {
                browse_seconds = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(browse_seconds)
            }
            "--serve" => serve = true,
            "--spilled-scan" => spilled_scan = true,
            other if root.is_none() => root = Some(PathBuf::from(other)),
            other => scratch = Some(PathBuf::from(other)),
        }
    }
    let root = root.unwrap_or_else(|| PathBuf::from("/"));
    let scratch = scratch.unwrap_or_else(|| std::env::temp_dir().join("sift-steady-state"));
    std::fs::create_dir_all(&scratch).unwrap();

    let db_path = scratch.join("folder-index.sqlite");

    if spilled_scan {
        // The real app flow: the store is already spilled at startup, so the
        // scan writes straight into the SQLite index through the bounded LRU
        // caches and the in-memory tree never grows.
        let db = FolderDb::open(&db_path).expect("open spilled index");
        let folders = FolderIndex::default();
        folders.enable_spilled(db);
        let journal_path = scratch.join("scan-journal.sqlite");
        let journal = Arc::new(
            SqliteScanJournal::open(&journal_path).expect("open scan journal"),
        );
        let engine = ScanEngine::new();
        let request = ScanRequest::new(ScanId(1), root.clone())
            .with_focus(root.clone())
            .with_policy(ScanPolicy::thorough());
        phase("spilled-scan-start");
        let handle = engine
            .scan_with_journal(request, journal)
            .expect("start scan");
        let visits = pump(&handle, &folders);
        println!("scan visits: {visits}");
        // The scan is over: release the engine tree the way the app's pump
        // does once the last authorization decision is resolved.
        drop(handle);
        phase("spilled-scan-done");
        std::thread::sleep(Duration::from_secs(2));
        phase("browse-start");
        let visits = browse(&folders, &root, browse_seconds);
        println!("browse visits: {visits}");
        phase("browse-done");
        return;
    }

    if serve {
        // A fresh process serving an already-spilled index: the whole tree
        // stays in SQLite and the bounded LRU cache holds only the browse
        // working set.
        let db = FolderDb::open(&db_path).expect("open spilled index");
        let folders = FolderIndex::default();
        folders.enable_spilled(db);
        phase("serve-idle");
        std::thread::sleep(Duration::from_secs(10));
        phase("serve-browse");
        let visits = browse(&folders, &root, browse_seconds);
        println!("browse visits: {visits}");
        phase("serve-done");
        return;
    }

    let journal_path = scratch.join("scan-journal.sqlite");
    let journal = Arc::new(
        SqliteScanJournal::open(&journal_path).expect("open scan journal"),
    );
    let folders = FolderIndex::default();
    let engine = ScanEngine::new();
    let request = ScanRequest::new(ScanId(1), root.clone())
        .with_focus(root.clone())
        .with_policy(ScanPolicy::thorough());

    phase("scan-start");
    let handle = engine
        .scan_with_journal(request, journal)
        .expect("start scan");
    let visits = pump(&handle, &folders);
    println!("scan visits: {visits}");
    // The scan is over: release the engine tree the way the app's pump does
    // once the last authorization decision is resolved.
    drop(handle);
    phase("scan-done");

    // Mirror the app's post-analysis spill (store::spill_folders).
    phase("spill-start");
    folders.spill(&db_path).expect("spill folder index");
    while !folders.is_spilled() {
        std::thread::sleep(Duration::from_millis(50));
    }
    phase("spill-done");
    // The journal writer reclaims disk asynchronously after the engine's
    // complete(); give it a moment so the script's disk check sees the
    // finished state.
    std::thread::sleep(Duration::from_secs(2));

    phase("browse-start");
    let visits = browse(&folders, &root, browse_seconds);
    println!("browse visits: {visits}");
    phase("browse-done");
}

/// Drain engine events into the store's folder index, batching discovered
/// directories exactly like the app's event pump does.
fn pump(handle: &ScanHandle, folders: &FolderIndex) -> u64 {
    const BATCH: usize = 512;
    let mut nodes = Vec::new();
    let mut visits = 0u64;
    loop {
        match handle.events.recv_timeout(Duration::from_millis(500)) {
            Ok(ScanEvent::DirectoryListed { dir, .. }) => {
                for entry in &dir.entries {
                    if !entry.is_dir {
                        continue;
                    }
                    let path = join_path(&dir.path, &entry.name);
                    nodes.push(sift_store::ScanNode {
                        path,
                        parent: Some(dir.path.clone()),
                        is_dir: true,
                        size: Some(entry.size.dominant()),
                        exact: false,
                    });
                    if nodes.len() >= BATCH {
                        folders.apply_scan_nodes(&nodes);
                        visits += nodes.len() as u64;
                        nodes.clear();
                    }
                }
            }
            Ok(ScanEvent::Finished { outcome, .. }) => {
                if !nodes.is_empty() {
                    folders.apply_scan_nodes(&nodes);
                    visits += nodes.len() as u64;
                }
                println!("scan outcome: {outcome:?}");
                break;
            }
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    visits
}

/// Simulate a user drilling through the tree: a repeated DFS walk that reads
/// each directory's children and size (the front end's drill + size reads),
/// for `seconds` of wall time.
fn browse(folders: &FolderIndex, root: &Path, seconds: u64) -> u64 {
    let root_text = root.to_string_lossy().into_owned();
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut visits = 0u64;
    while Instant::now() < deadline {
        let mut stack = vec![root_text.clone()];
        let mut guard = 0u64;
        while let Some(path) = stack.pop() {
            guard += 1;
            if guard > 2_000_000 {
                break;
            }
            visits += 1;
            let _ = folders.size(&path);
            for child in folders.children(&path) {
                if child.is_dir {
                    stack.push(child.path);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    visits
}

fn join_path(parent: &str, name: &str) -> String {
    if parent.ends_with('/') {
        format!("{parent}{name}")
    } else {
        format!("{parent}/{name}")
    }
}
