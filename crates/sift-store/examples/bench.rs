use sift_core::{ScanEvent, ScanId, ScanRequest};
use sift_scan::ScanEngine;
use sift_store::{FolderEntry, FolderIndex, SqliteScanJournal};
use std::{collections::HashMap, sync::Arc, time::Instant};
// The baseline has only a std receiver with no byte meter.
#[allow(dead_code)]
trait QueueMeter {
    fn peak_bytes(&self) -> u64 {
        0
    }
}
impl QueueMeter for std::sync::mpsc::Receiver<ScanEvent> {}
// The baseline lacks begin_scan. Its normal apply / measured / recompute
// sequence below stays unchanged. Both binaries compile this same adapter.
#[allow(dead_code)]
struct Legacy;
#[allow(dead_code)]
trait LegacyPump {
    fn begin_scan(&self) -> Result<Option<Legacy>, String> {
        Ok(None)
    }
}
impl LegacyPump for FolderIndex {}
#[allow(dead_code)]
impl Legacy {
    fn listed(&mut self, _: &sift_core::DirectorySummary) -> Result<(), String> {
        unreachable!()
    }
    fn sized(&mut self, _: &str, _: u64, _: bool) -> Result<(), String> {
        unreachable!()
    }
    fn finish(self) -> Result<(), String> {
        unreachable!()
    }
}
fn main() {
    let mode = std::env::args().nth(1).unwrap_or_default();
    let root = std::fs::canonicalize("fixture").unwrap();
    let idx = FolderIndex::default();
    if mode == "store" {
        if std::env::var_os("EXISTING").is_some() {
            idx.enable_spilled(sift_store::folder_db::FolderDb::open("bench.db").unwrap());
        } else {
            idx.spill("bench.db".as_ref()).unwrap();
        }
    }
    let journal = SqliteScanJournal::open("journal.db").unwrap();
    let e = std::env::var("PIN_WORKERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map(ScanEngine::with_workers)
        .unwrap_or_default();
    let req = ScanRequest::new(ScanId(1), root.clone()).with_focus(root.clone());
    let t = Instant::now();
    let h = if mode == "store" {
        e.scan_with_journal(req, Arc::new(journal))
    } else {
        e.scan(req)
    }
    .unwrap();
    let returned = t.elapsed();
    let mut listing_bytes = 0;
    let mut nlists = 0;
    if std::env::var_os("SLOW").is_some() {
        std::thread::sleep(std::time::Duration::from_millis(
            std::env::var("STALL_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(150),
        ));
    }
    let backlog = h.finished.load(std::sync::atomic::Ordering::SeqCst);
    if std::env::var_os("CANCEL").is_some() {
        let c = Instant::now();
        h.cancel();
        while !h.finished.load(std::sync::atomic::Ordering::Acquire) {
            std::thread::yield_now();
        }
        let stop = c.elapsed();
        let mut bytes = 0;
        for event in h.events.try_iter() {
            if let ScanEvent::DirectoryListed { dir, .. } = event {
                bytes += dir
                    .entries
                    .iter()
                    .map(|e| std::mem::size_of_val(e) + e.name.len())
                    .sum::<usize>();
            }
        }
        print!("peak={} ", h.events.peak_bytes());
        println!(
            "backlog={} cancel_us={:.3} complete={}",
            bytes,
            stop.as_secs_f64() * 1e6,
            backlog
        );
        h.control().shutdown();
        return;
    }
    let mut writer = if mode == "store" {
        idx.begin_scan().unwrap()
    } else {
        None
    };
    let mut paths = HashMap::new();
    let mut unique = std::collections::HashSet::new();
    let mut engine_elapsed = 0.0;
    let mut rows = 0;
    let mut first = false;
    while let Ok(ev) = h.events.recv() {
        match ev {
            ScanEvent::DirectoryListed { dir, .. } => {
                if !first {
                    print!("first={:?} ", t.elapsed());
                    first = true;
                }
                nlists += 1;
                unique.insert(dir.path.clone());
                listing_bytes += dir
                    .entries
                    .iter()
                    .map(|e| std::mem::size_of_val(e) + e.name.len())
                    .sum::<usize>();
                rows += dir.entries.len();
                if mode == "store" {
                    paths.insert(dir.key, dir.path.clone());
                    if let Some(w) = writer.as_mut() {
                        w.listed(&dir).unwrap();
                        continue;
                    }
                    let entries = dir
                        .entries
                        .iter()
                        .map(|x| FolderEntry {
                            inode: 0,
                            name: x.name.clone(),
                            path: format!("{}/{}", dir.path, x.name),
                            is_dir: x.is_dir,
                            size: x.size.dominant(),
                            modified_ms: Some(x.mtime_ms),
                        })
                        .collect();
                    idx.apply(&dir.path, &dir.path, entries);
                }
            }
            ScanEvent::DirectorySized {
                key,
                size,
                pending: false,
                ..
            } => {
                if let Some(path) = paths.remove(&key) {
                    if let Some(w) = writer.as_mut() {
                        w.sized(&path, size.dominant(), true).unwrap();
                    } else {
                        idx.apply_measured_size(&path, size.dominant(), true);
                    }
                }
            }
            ScanEvent::Finished { progress, .. } => {
                engine_elapsed = progress.elapsed_secs;
                break;
            }
            _ => {}
        }
    }
    h.join();
    let elapsed = t.elapsed();
    if let Some(w) = writer {
        let metrics = w.finish().unwrap();
        println!("sql={}", serde_json::to_string(&metrics).unwrap());
    } else if mode == "store" {
        idx.recompute_all_sizes();
    }
    print!("peak={} ", h.events.peak_bytes());
    print!(
        "engine_ms={:.4} repeats={} ",
        engine_elapsed * 1000.,
        nlists - unique.len()
    );
    println!("returned={:?} finished_before_drain={} listing_bytes={} lists={} rows={} done={:?} total={:?} tree={:?} idx={:?}",returned,backlog,listing_bytes,nlists,rows,elapsed,t.elapsed(),h.tree.lock().unwrap().total(),idx.size(root.to_str().unwrap()).size);

    if std::env::var_os("BROWSE").is_some() {
        // Use the same path order on both sides. Misses include enumeration
        // and metadata only. Exclude preparation, sort, paging and IPC.
        let mut paths = unique.into_iter().collect::<Vec<_>>();
        paths.sort_unstable();
        let serve = |label: &str, paths: &[String]| {
            let mut hot = 0;
            let mut count = 0;
            let start = Instant::now();
            for path in paths {
                let view = idx.list(path);
                if view.state == sift_store::ListingState::Fresh {
                    hot += 1;
                    count += std::hint::black_box(view.entries).len();
                } else {
                    for row in std::fs::read_dir(path).unwrap() {
                        std::hint::black_box(row.unwrap().metadata().unwrap());
                        count += 1;
                    }
                }
            }
            println!(
                "{label}_ms={} {label}_hits={hot} {label}_rows={count}",
                start.elapsed().as_secs_f64() * 1000.
            );
        };
        serve("root", &paths[..1]);
        let front = &paths[1..paths.len().min(33)];
        serve("front", front);
        serve("repeat", front);
        serve("all", &paths);
    }
}
