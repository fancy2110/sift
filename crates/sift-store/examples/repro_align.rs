//! Item 141 reproduction harness: scan into a *spilled* FolderIndex (the
//! real app flow) with the app's exact event pump semantics, then validate.
//!
//! The app always starts with the FolderIndex spilled (`enable_spilled` at
//! startup), so a scan writes through bounded LRU caches straight into
//! SQLite. This mirrors `src-tauri/src/scanner.rs::pump_events` write calls:
//!   * NodesAdopted     -> apply_scan_nodes (size only if >0, exact=closed)
//!   * DirectoryListed  -> apply(path, path, entries)
//!   * DirectorySized !pending -> apply_measured_size(path, size, true)
//!   * Calibrated       -> apply_measured_size(path, size, true)
//!
//! Usage:
//!   cargo run --release -p sift-store --example repro_align -- \
//!       <synthetic-root> <scratch-dir> [--live-pump] [--browse]
//!
//!   * default: pump DirectoryListed children as ScanNodes (bench style)
//!   * --live-pump: replicate the app pump exactly (NodesAdopted +
//!     DirectoryListed + DirectorySized + Calibrated)
//!   * --browse: after the scan, drill-browse mid-scan style and compare
//!     scan_children-style reads against FolderIndex.size()

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sift_core::{ScanEvent, ScanId, ScanPolicy, ScanRequest};
use sift_scan::{ScanEngine, ScanHandle};
use sift_store::{FolderIndex, SqliteScanJournal, folder_db::FolderDb};

fn main() {
    let args = std::env::args().skip(1);
    let mut root: Option<PathBuf> = None;
    let mut scratch: Option<PathBuf> = None;
    let mut live_pump = false;
    let mut browse = false;
    let mut interrupt = false;
    let mut frontend_sim = false;
    let mut no_heal = false;
    let mut heal_only = false;
    for arg in args {
        match arg.as_str() {
            "--live-pump" => live_pump = true,
            "--browse" => browse = true,
            "--interrupt" => interrupt = true,
            "--frontend-sim" => frontend_sim = true,
            "--no-heal" => no_heal = true,
            "--heal-only" => heal_only = true,
            other if root.is_none() => root = Some(PathBuf::from(other)),
            other => scratch = Some(PathBuf::from(other)),
        }
    }
    let root = root.expect("usage: repro_align <root> <scratch> [--live-pump] [--browse] [--interrupt] [--frontend-sim]");
    let scratch = scratch.expect("usage: repro_align <root> <scratch>");
    std::fs::create_dir_all(&scratch).unwrap();

    let db_path = scratch.join("folder-index.sqlite");
    let journal_path = scratch.join("scan-journal.sqlite");

    if heal_only {
        // Open an existing (possibly polluted) index like a fresh app start
        // and run the self-heal pass once, then validate.
        let db = FolderDb::open(&db_path).expect("open existing index");
        let folders = FolderIndex::default();
        folders.enable_spilled(db);
        let before = folders.validate();
        println!(
            "HEAL-ONLY before: size_mismatches={} listing_mismatches={}",
            before.size_mismatches.len(),
            before.listing_mismatches
        );
        let changed = folders.recompute_all_sizes();
        println!("HEAL-ONLY recompute_all_sizes changed: {changed}");
        let after = folders.validate();
        println!(
            "HEAL-ONLY after: size_mismatches={} listing_mismatches={}",
            after.size_mismatches.len(),
            after.listing_mismatches
        );
        return;
    }

    // The real app flow: FolderIndex is already spilled at startup.
    let db = FolderDb::open(&db_path).expect("open spilled index");
    let folders = FolderIndex::default();
    folders.enable_spilled(db);

    if frontend_sim {
        run_frontend_sim(&root, &scratch);
        return;
    }

    if interrupt {
        run_interrupted_resume(&root, &scratch, &folders, no_heal);
        drop(folders);
        let healed = {
            // Reopen the index in a fresh spilled index (like a restart).
            let db2 = FolderDb::open(&db_path).expect("reopen");
            let folders2 = FolderIndex::default();
            folders2.enable_spilled(db2);
            if no_heal {
                println!("reopen recompute_all_sizes SKIPPED (--no-heal)");
                0
            } else {
                let n = folders2.recompute_all_sizes();
                println!("reopen recompute_all_sizes changed: {n}");
                n
            };
            let report = folders2.validate();
            println!(
                "VALIDATE(after restart) directories={} listing_mismatches={} size_mismatches={}",
                report.directories,
                report.listing_mismatches,
                report.size_mismatches.len()
            );
            for m in report.size_mismatches.iter().take(20) {
                println!(
                    "  mismatch path={} stored={:?} child_sum={} children={} missing_child_sizes={}",
                    m.path, m.stored, m.child_sum, m.children, m.missing_child_sizes
                );
            }
            report.size_mismatches.len()
        };
        println!("restart validate size_mismatches: {healed}");
        return;
    }

    let journal = Arc::new(
        SqliteScanJournal::open(&journal_path).expect("open scan journal"),
    );
    let engine = ScanEngine::new();
    let request = ScanRequest::new(ScanId(1), root.clone())
        .with_focus(root.clone())
        .with_policy(ScanPolicy::thorough());
    let handle = engine
        .scan_with_journal(request, journal)
        .expect("start scan");

    if live_pump {
        pump_live(&handle, &folders);
    } else {
        pump_bench(&handle, &folders);
    }
    drop(handle);
    std::thread::sleep(Duration::from_millis(300));

    // Mirror scan_index_ingest's final pass.
    let healed = folders.recompute_all_sizes();
    println!("recompute_all_sizes changed: {healed}");

    let report = folders.validate();
    println!(
        "VALIDATE directories={} listing_mismatches={} size_mismatches={}",
        report.directories,
        report.listing_mismatches,
        report.size_mismatches.len()
    );
    for m in report.size_mismatches.iter().take(20) {
        println!(
            "  mismatch path={} stored={:?} child_sum={} children={} missing_child_sizes={}",
            m.path, m.stored, m.child_sum, m.children, m.missing_child_sizes
        );
    }

    if browse {
        let mism = browse_compare(&folders, &root);
        println!("browse compare mismatches (frontend-style size vs store size): {mism}");
    }
}

/// The exact write calls of the app's pump (scanner.rs pump_events).
fn pump_live(handle: &ScanHandle, folders: &FolderIndex) {
    let trace_prefix = std::env::var("TRACE_PREFIX").unwrap_or_default();    let mut dir_paths: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut awaiting: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut n_adopted = 0usize;
    let mut n_listed = 0usize;
    let mut n_sized = 0usize;
    let mut n_sized_skipped = 0usize;
    let mut n_calibrated = 0usize;
    let mut n_awaiting = 0usize;
    loop {
        match handle.events.recv_timeout(Duration::from_millis(500)) {
            Ok(ScanEvent::NodesAdopted { nodes, .. }) => {
                for node in &nodes {
                    if !trace_prefix.is_empty() && node.path.starts_with(&trace_prefix) {
                        println!("TRACE adopt path={} size={} closed={}", node.path, node.size, node.closed);
                    }
                    dir_paths.insert(node.key.clone(), node.path.clone());
                }
                let scan_nodes: Vec<sift_store::ScanNode> = nodes
                    .iter()
                    .map(|node| sift_store::ScanNode {
                        path: node.path.clone(),
                        parent: Path::new(&node.path)
                            .parent()
                            .map(|p| p.to_string_lossy().into_owned()),
                        is_dir: true,
                        size: (node.size > 0).then_some(node.size),
                        exact: node.closed,
                    })
                    .collect();
                folders.apply_scan_nodes(&scan_nodes);
                n_adopted += nodes.len();
            }
            Ok(ScanEvent::DirectoryListed { dir, .. }) => {
                if !trace_prefix.is_empty() && dir.path.starts_with(&trace_prefix) {
                    println!("TRACE listed path={} size={}", dir.path, dir.size.dominant());
                }
                dir_paths.insert(dir.key.to_string(), dir.path.clone());
                let entries: Vec<sift_store::FolderEntry> = dir
                    .entries
                    .iter()
                    .map(|e| sift_store::FolderEntry {
                        inode: e.inode,
                        name: e.name.clone(),
                        path: join_path(&dir.path, &e.name),
                        is_dir: e.is_dir,
                        size: e.size.dominant(),
                        modified_ms: Some(e.mtime_ms).filter(|v| *v != 0),
                    })
                    .collect();
                folders.apply(&dir.path, &dir.path, entries);
                n_listed += 1;
            }
            Ok(ScanEvent::DirectorySized {
                key,
                size,
                pending,
                ..
            }) => {
                let key_text = key.to_string();
                let path = dir_paths.get(&key_text).cloned();
                if !trace_prefix.is_empty()
                    && path.as_deref().map(|p| p.starts_with(&trace_prefix)).unwrap_or(false)
                {
                    println!(
                        "TRACE sized path={:?} size={} pending={}",
                        path, size.dominant(), pending
                    );
                }
                if !pending {
                    if let Some(path) = path.as_deref() {
                        folders.apply_measured_size(path, size.dominant(), true);
                        n_sized += 1;
                    } else {
                        n_sized_skipped += 1;
                    }
                    if !awaiting.contains(&key_text) {
                        dir_paths.remove(&key_text);
                    }
                }
            }
            Ok(ScanEvent::DirectoryClosed { key, status, .. }) => {
                let key_text = key.to_string();
                if !trace_prefix.is_empty()
                    && dir_paths.get(&key_text).map(|p| p.starts_with(&trace_prefix)).unwrap_or(false)
                {
                    println!("TRACE closed path={:?} status={status:?}", dir_paths.get(&key_text));
                }
                if !matches!(status, sift_core::DirCloseStatus::Awaiting)
                    && awaiting.remove(&key_text)
                {
                    n_awaiting += 1;
                }
            }
            Ok(ScanEvent::Calibrated { key, size, .. }) => {
                let key_text = key.to_string();
                if let Some(path) = dir_paths.get(&key_text).cloned() {
                    folders.apply_measured_size(&path, size.dominant(), true);
                }
                n_calibrated += 1;
            }
            Ok(ScanEvent::Finished { outcome, .. }) => {
                println!("scan outcome: {outcome:?}");
                break;
            }
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    println!(
        "pump_live: adopted={n_adopted} listed={n_listed} sized={n_sized} sized_skipped_no_path={n_sized_skipped} calibrated={n_calibrated} awaiting_resolved={n_awaiting}"
    );
}

/// The bench-style pump (DirectoryListed children as ScanNodes only).
fn pump_bench(handle: &ScanHandle, folders: &FolderIndex) {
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
    println!("pump_bench visits: {visits}");
}

/// Simulate a front-end drill read (scan_children semantics) against the
/// store and count how many directories' displayed size disagrees with the
/// store's own size() view (which the front end would show after a re-query).
fn browse_compare(folders: &FolderIndex, root: &Path) -> usize {
    let root_text = root.to_string_lossy().into_owned();
    let mut stack = vec![root_text];
    let mut guard = 0u64;
    let mut mism = 0usize;
    while let Some(path) = stack.pop() {
        guard += 1;
        if guard > 5_000_000 {
            break;
        }
        let children = folders.children(&path);
        let child_sum: u64 = children
            .iter()
            .filter(|c| !sift_store::is_special_volume(&c.path))
            .filter_map(|c| c.size)
            .sum();
        let have_sized_children = children.iter().any(|c| c.size.is_some());
        if have_sized_children {
            let view = folders.size(&path);
            match (view.size, view.exact) {
                (Some(stored), exact) => {
                    // A measured (exact) total legitimately includes direct
                    // files, so stored >= child_sum is fine; stored < child_sum
                    // is an under-count.
                    if stored < child_sum {
                        mism += 1;
                        println!(
                            "  BROWSE MISMATCH path={path} stored={stored} exact={exact} child_sum={child_sum} children={}",
                            children.len()
                        );
                    }
                }
                (None, _) => {
                    mism += 1;
                    println!(
                        "  BROWSE MISSING SIZE path={path} child_sum={child_sum} children={}",
                        children.len()
                    );
                }
            }
        }
        for child in children {
            if child.is_dir {
                stack.push(child.path);
            }
        }
    }
    mism
}

fn join_path(parent: &str, name: &str) -> String {
    if parent.ends_with('/') {
        format!("{parent}{name}")
    } else {
        format!("{parent}/{name}")
    }
}

/// Cancel a scan partway, then resume from the journal (the app's interrupted
/// scan flow) and validate the spilled index afterwards.
fn run_interrupted_resume(root: &Path, scratch: &Path, folders: &FolderIndex, no_heal: bool) {
    let journal_path = scratch.join("scan-journal.sqlite");
    let engine = ScanEngine::new();
    let mut listed_before_cancel = 0usize;
    let mut total_dirs = 0usize;
    {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            total_dirs += 1;
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    if e.path().is_dir() {
                        stack.push(e.path());
                    }
                }
            }
        }
    }
    // First run: cancel after roughly half the directories are listed.
    {
        let journal = Arc::new(
            SqliteScanJournal::open(&journal_path).expect("open scan journal"),
        );
        let request = ScanRequest::new(ScanId(1), root.to_path_buf())
            .with_focus(root.to_path_buf())
            .with_policy(ScanPolicy::thorough());
        let handle = engine
            .scan_with_journal(request, journal)
            .expect("start scan");
        let target = (total_dirs / 2).max(2);
        let mut done = false;
        while !done {
            match handle.events.recv_timeout(Duration::from_millis(200)) {
                Ok(ScanEvent::DirectoryListed { .. }) => {
                    listed_before_cancel += 1;
                    if listed_before_cancel >= target {
                        handle.cancel();
                        done = true;
                    }
                }
                Ok(ScanEvent::Finished { .. }) => {
                    println!("first run finished before cancel (listed={listed_before_cancel})");
                    done = true;
                }
                Ok(_) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    done = true;
                }
            }
        }
        // Drain remaining events briefly.
        for _ in 0..50 {
            match handle.events.recv_timeout(Duration::from_millis(50)) {
                Ok(_) => {}
                Err(_) => break,
            }
        }
        drop(handle);
    }
    std::thread::sleep(Duration::from_millis(300));
    println!("interrupted after {listed_before_cancel} listed dirs of ~{total_dirs}");

    // Resume with the app pump.
    let journal = Arc::new(
        SqliteScanJournal::open(&journal_path).expect("reopen scan journal"),
    );
    let request = ScanRequest::new(ScanId(2), root.to_path_buf())
        .with_focus(root.to_path_buf())
        .with_policy(ScanPolicy::thorough());
    let handle = engine
        .scan_with_journal(request, journal)
        .expect("resume scan");
    pump_live(&handle, folders);
    std::thread::sleep(Duration::from_millis(300));
    if no_heal {
        println!("after-resume recompute_all_sizes SKIPPED (--no-heal)");
    } else {
        let healed = folders.recompute_all_sizes();
        println!("after-resume recompute_all_sizes changed: {healed}");
    }
    let report = folders.validate();
    println!(
        "VALIDATE(after resume) directories={} listing_mismatches={} size_mismatches={}",
        report.directories,
        report.listing_mismatches,
        report.size_mismatches.len()
    );
    for m in report.size_mismatches.iter().take(20) {
        println!(
            "  mismatch path={} stored={:?} child_sum={} children={} missing_child_sizes={}",
            m.path, m.stored, m.child_sum, m.children, m.missing_child_sizes
        );
    }
    // Verify the engine-tree misparenting: restored closed children whose
    // parent was pruned get attached to the ROOT (unwrap_or(0)).
    {
        let mut tree = handle.tree.lock().unwrap();
        let root_ix = tree.root();
        let root_path = tree.path(root_ix);
        let mut root_kids = Vec::new();
        for kid in tree.children(root_ix) {
            let p = tree.path(kid);
            if p.contains("/sub") || p.contains("/nested") {
                root_kids.push(p);
            }
        }
        println!(
            "ENGINE-TREE root={root_path} has {} adopted-looking children under ROOT:",
            root_kids.len()
        );
        for p in root_kids.iter().take(6) {
            println!("  under-root: {p}");
        }
    }
    // Compare the engine scan-tree final sizes (what analysis/smart list
    // reads) against the FolderIndex (what the drill reads).
    {
        let mut tree = handle.tree.lock().unwrap();
        for m in report.size_mismatches.iter().take(10) {
            // Walk the tree to find the node for m.path.
            let mut found = None;
            let mut stack = vec![tree.root()];
            let mut guard = 0u32;
            while let Some(ix) = stack.pop() {
                guard += 1;
                if guard > 5_000_000 {
                    break;
                }
                if tree.path(ix) == m.path {
                    found = Some(ix);
                    break;
                }
                stack.extend(tree.children(ix));
            }
            if let Some(ix) = found {
                let node = tree.node(ix).unwrap();
                println!(
                    "  TREE-VS-STORE path={} engine_tree_size={} store={:?} child_sum={}",
                    m.path, node.size, m.stored, m.child_sum
                );
            }
        }
    }
}

// ---- frontend (B2) simulation ---------------------------------------------

#[derive(Clone)]
struct FeNode {
    path: String,
    id: String,
    is_dir: bool,
    size: u64,
    pending: bool,
    status: u8, // 0 ok, 1 estimated, 2 denied, 3 awaiting
}

/// Mirror of src/lib/store.svelte.ts B2 rules: 256-node path-keyed LRU,
/// sized events update only cached nodes, scan_children materializes on
/// demand, the current folder's children and the breadcrumb chain are the
/// protected working set.
struct FrontendSim {
    node_by_path: std::collections::HashMap<String, FeNode>,
    child_ids: std::collections::HashMap<String, Vec<String>>,
    cache_order: Vec<String>,
    settled: std::collections::HashSet<String>,
    root_id: Option<String>,
    current_path: Option<String>,
    folders: FolderIndex,
    drill_count: usize,
}

const FE_CAP: usize = 256;

impl FrontendSim {
    fn new(folders: FolderIndex) -> Self {
        Self {
            node_by_path: std::collections::HashMap::new(),
            child_ids: std::collections::HashMap::new(),
            cache_order: Vec::new(),
            settled: std::collections::HashSet::new(),
            root_id: None,
            current_path: None,
            folders,
            drill_count: 0,
        }
    }

    fn node_key(path: &str) -> String {
        sift_core::id::NodeKey::from_path(std::path::Path::new(path)).to_string()
    }

    fn touch(&mut self, path: &str) {
        if let Some(i) = self.cache_order.iter().position(|p| p == path) {
            self.cache_order.remove(i);
        }
        self.cache_order.push(path.to_string());
    }

    fn working_set(&self, path: &str) -> bool {
        if self.current_path.is_none() {
            return self.root_id.as_deref() == Some(path);
        }
        let current = self.current_path.as_deref().unwrap();
        // breadcrumb chain
        let mut cur = Some(current.to_string());
        let mut guard = 0;
        while let Some(p) = cur {
            if p == path {
                return true;
            }
            guard += 1;
            if guard > 64 {
                break;
            }
            cur = parent_path(&p);
        }
        if let Some(id) = self.child_ids.get(&Self::node_key(current)) {
            for c in id {
                if c == path {
                    return true;
                }
            }
        }
        false
    }

    fn evict(&mut self) {
        while self.node_by_path.len() > FE_CAP {
            let victim = self
                .cache_order
                .iter()
                .find(|p| !self.working_set(p))
                .cloned();
            let Some(victim) = victim else { break };
            self.drop_node(&victim);
        }
    }

    fn drop_node(&mut self, path: &str) {
        if let Some(node) = self.node_by_path.get(path) {
            self.child_ids.remove(&node.id);
        }
        self.node_by_path.remove(path);
        self.settled.remove(path);
        if let Some(i) = self.cache_order.iter().position(|p| p == path) {
            self.cache_order.remove(i);
        }
    }

    fn cache_node(&mut self, path: &str, id: &str, is_dir: bool, size: u64, pending: bool, status: u8) {
        let existing = self.node_by_path.get(path).cloned();
        if let Some(mut n) = existing {
            n.size = size;
            n.pending = pending;
            n.status = status;
            self.node_by_path.insert(path.to_string(), n);
            self.touch(path);
            return;
        }
        self.node_by_path.insert(
            path.to_string(),
            FeNode {
                path: path.to_string(),
                id: id.to_string(),
                is_dir,
                size,
                pending,
                status,
            },
        );
        self.touch(path);
        self.evict();
    }

    fn current_id(&self) -> Option<String> {
        self.current_path
            .as_deref()
            .and_then(|p| self.node_by_path.get(p))
            .map(|n| n.id.clone())
    }

    /// scan_children semantics.
    fn scan_children(&self, path: &str) -> (Vec<FeNode>, bool) {
        let pending = self.folders.node(path).is_none();
        let mut out = Vec::new();
        for child in self.folders.children(path) {
            if !child.is_dir || sift_store::is_special_volume(&child.path) {
                continue;
            }
            out.push(FeNode {
                path: child.path.clone(),
                id: Self::node_key(&child.path),
                is_dir: true,
                size: child.size.unwrap_or(0),
                pending: child.size.is_none(),
                status: 0,
            });
        }
        (out, pending)
    }

    fn handle_batch(&mut self, discovered: &[BatchDisc], sized: &[BatchSized]) {
        for inc in discovered {
            if !inc.is_dir {
                continue;
            }
            if self.root_id.is_none() && inc.parent_id.is_none() {
                self.root_id = Some(inc.id.clone());
                self.current_path = Some(inc.path.clone());
                self.cache_node(&inc.path, &inc.id, true, inc.size, inc.pending, inc.status);
                self.settled.insert(inc.path.clone());
                continue;
            }
            let cached = self.node_by_path.get(&inc.path).cloned();
            if let Some(mut n) = cached {
                n.size = inc.size;
                n.pending = inc.pending;
                n.status = inc.status;
                self.node_by_path.insert(inc.path.clone(), n);
                self.touch(&inc.path);
            } else if let Some(cur_id) = self.current_id() {
                if inc.parent_id.as_deref() == Some(cur_id.as_str()) {
                    self.cache_node(&inc.path, &inc.id, inc.is_dir, inc.size, inc.pending, inc.status);
                    let id = Self::node_key(&inc.path);
                    let list = self.child_ids.entry(id.clone()).or_default();
                    if !list.contains(&inc.path) {
                        list.push(inc.path.clone());
                    }
                }
            }
            if inc.path == self.current_path.as_deref().unwrap_or("") {
                self.settled.insert(inc.path.clone());
            }
        }
        for sz in sized {
            let Some(path) = sz.path.as_deref() else { continue };
            let node = self.node_by_path.get(path).cloned();
            if let Some(mut n) = node {
                if let Some(size) = sz.size {
                    n.size = size;
                }
                n.pending = sz.pending;
                n.status = sz.status;
                self.node_by_path.insert(path.to_string(), n);
            }
        }
    }

    /// Drill into the current folder's first known child (scan_children
    /// materialization + fast-path behavior), once per call.
    fn drill(&mut self) -> bool {
        let Some(cur) = self.current_path.clone() else {
            return false;
        };
        // pick the largest known child, or the first
        let kids = {
            let (children, _) = self.scan_children(&cur);
            children
        };
        if kids.is_empty() {
            return false;
        }
        let target = kids
            .iter()
            .max_by_key(|k| k.size)
            .unwrap()
            .clone();
        self.current_path = Some(target.path.clone());
        self.drill_count += 1;
        // rememberChildren
        let folder = self.node_by_path.get(&cur).cloned();
        if let Some(folder) = folder {
            for child in &kids {
                self.cache_node(&child.path, &child.id, true, child.size, child.pending, child.status);
            }
            let list = self.child_ids.entry(folder.id.clone()).or_default();
            for child in &kids {
                if !list.contains(&child.path) {
                    list.push(child.path.clone());
                }
            }
        }
        self.settled.insert(target.path.clone());
        true
    }

    fn reconcile(&self, label: &str) -> usize {
        let mut mism = 0usize;
        let mut checked = 0usize;
        let mut paths: Vec<String> = self.node_by_path.keys().cloned().collect();
        paths.sort();
        println!(
            "FE-SIM {label}: cache holds {} nodes (current={:?}, drills={})",
            paths.len(),
            self.current_path,
            self.drill_count
        );
        for path in paths {
            let node = self.node_by_path.get(&path).unwrap();
            if node.is_dir && !node.pending && node.status == 0 {
                let view = self.folders.size(&path);
                if let Some(size) = view.size {
                    checked += 1;
                    if size != node.size {
                        mism += 1;
                        if mism <= 15 {
                            println!(
                                "  FE-SIM {label} MISMATCH path={path} fe_size={} store_size={size} (fe_pending={}, store_exact={})",
                                node.size, node.pending, view.exact
                            );
                        }
                    }
                }
            }
        }
        println!("FE-SIM {label}: checked {checked} cached non-pending dirs vs store, mismatches {mism}");
        mism
    }
}

#[derive(Clone)]
struct BatchDisc {
    path: String,
    id: String,
    parent_id: Option<String>,
    is_dir: bool,
    size: u64,
    pending: bool,
    status: u8,
}

#[derive(Clone)]
struct BatchSized {
    path: Option<String>,
    size: Option<u64>,
    pending: bool,
    status: u8,
}

fn parent_path(path: &str) -> Option<String> {
    std::path::Path::new(path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_string_lossy().into_owned())
}

fn run_frontend_sim(root: &Path, scratch: &Path) {
    let db_path = scratch.join("folder-index.sqlite");
    let journal_path = scratch.join("scan-journal.sqlite");
    let db = FolderDb::open(&db_path).expect("open spilled index");
    let folders = FolderIndex::default();
    folders.enable_spilled(db.clone());

    let journal = Arc::new(
        SqliteScanJournal::open(&journal_path).expect("open scan journal"),
    );
    let engine = ScanEngine::new();
    let request = ScanRequest::new(ScanId(1), root.to_path_buf())
        .with_focus(root.to_path_buf())
        .with_policy(ScanPolicy::thorough());
    let handle = engine
        .scan_with_journal(request, journal)
        .expect("start scan");

    let mut sim = FrontendSim::new(folders);
    let mut listed = 0usize;
    let mut drills = 0usize;
    let mut done = false;
    // Reuse dir_paths like the pump so sized events carry paths.
    let mut dir_paths: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut awaiting: std::collections::HashSet<String> = std::collections::HashSet::new();
    while !done {
        match handle.events.recv_timeout(Duration::from_millis(300)) {
            Ok(ScanEvent::NodesAdopted { nodes, .. }) => {
                for node in &nodes {
                    dir_paths.insert(node.key.clone(), node.path.clone());
                }
                let scan_nodes: Vec<sift_store::ScanNode> = nodes
                    .iter()
                    .map(|node| sift_store::ScanNode {
                        path: node.path.clone(),
                        parent: Path::new(&node.path)
                            .parent()
                            .map(|p| p.to_string_lossy().into_owned()),
                        is_dir: true,
                        size: (node.size > 0).then_some(node.size),
                        exact: node.closed,
                    })
                    .collect();
                sim.folders.apply_scan_nodes(&scan_nodes);
            }
            Ok(ScanEvent::DirectoryListed { dir, .. }) => {
                listed += 1;
                dir_paths.insert(dir.key.to_string(), dir.path.clone());
                let entries: Vec<sift_store::FolderEntry> = dir
                    .entries
                    .iter()
                    .map(|e| sift_store::FolderEntry {
                        inode: e.inode,
                        name: e.name.clone(),
                        path: join_path(&dir.path, &e.name),
                        is_dir: e.is_dir,
                        size: e.size.dominant(),
                        modified_ms: Some(e.mtime_ms).filter(|v| *v != 0),
                    })
                    .collect();
                sim.folders.apply(&dir.path, &dir.path, entries);
                let mut disc = Vec::new();
                disc.push(BatchDisc {
                    path: dir.path.clone(),
                    id: FrontendSim::node_key(&dir.path),
                    parent_id: if dir.path == root.to_string_lossy() {
                        None
                    } else {
                        parent_path(&dir.path)
                    },
                    is_dir: true,
                    size: dir.size.dominant(),
                    pending: true,
                    status: 0,
                });
                for e in &dir.entries {
                    if !e.is_dir {
                        continue;
                    }
                    let path = join_path(&dir.path, &e.name);
                    dir_paths.insert(e.key.to_string(), path.clone());
                    disc.push(BatchDisc {
                        path: path.clone(),
                        id: FrontendSim::node_key(&path),
                        parent_id: Some(FrontendSim::node_key(&dir.path)),
                        is_dir: true,
                        size: e.size.dominant(),
                        pending: e.pending,
                        status: 0,
                    });
                }
                sim.handle_batch(&disc, &[]);
                // Drill twice during the scan.
                if listed == 200 || listed == 800 {
                    sim.drill();
                    drills += 1;
                }
            }
            Ok(ScanEvent::DirectorySized {
                key,
                size,
                pending,
                estimated,
                ..
            }) => {
                let key_text = key.to_string();
                let path = dir_paths.get(&key_text).cloned();
                if !pending {
                    if let Some(path) = path.as_deref() {
                        sim.folders.apply_measured_size(path, size.dominant(), true);
                    }
                    if !awaiting.contains(&key_text) {
                        dir_paths.remove(&key_text);
                    }
                }
                sim.handle_batch(
                    &[],
                    &[BatchSized {
                        path,
                        size: Some(size.dominant()),
                        pending,
                        status: if estimated { 1 } else { 0 },
                    }],
                );
            }
            Ok(ScanEvent::DirectoryClosed { key, status, .. }) => {
                let key_text = key.to_string();
                if !matches!(status, sift_core::DirCloseStatus::Awaiting) {
                    awaiting.remove(&key_text);
                }
            }
            Ok(ScanEvent::Calibrated { key, size, .. }) => {
                let key_text = key.to_string();
                if let Some(path) = dir_paths.get(&key_text).cloned() {
                    sim.folders.apply_measured_size(&path, size.dominant(), true);
                }
            }
            Ok(ScanEvent::Finished { outcome, .. }) => {
                println!("scan outcome: {outcome:?}; drills during scan: {drills}");
                done = true;
            }
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => done = true,
        }
    }
    drop(handle);
    std::thread::sleep(Duration::from_millis(300));
    sim.folders.recompute_all_sizes();
    let report = sim.folders.validate();
    println!(
        "FE-SIM backend validate: directories={} size_mismatches={}",
        report.directories,
        report.size_mismatches.len()
    );
    let _ = sim.reconcile("after-scan");
    let _ = db;
}
