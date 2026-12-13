#[cfg(not(unix))]
fn main() {
    eprintln!("This probe requires Unix metadata.");
}
#[cfg(unix)]
use sift_core::{NodeKey, ScanEvent, ScanId, ScanRequest};
#[cfg(unix)]
use sift_scan::{ClosedDir, DiscoveredDir, ScanEngine, ScanJournal};
#[cfg(unix)]
use sift_store::SqliteScanJournal;
#[cfg(unix)]
use std::{fs, os::unix::fs::MetadataExt, sync::Arc};
#[cfg(unix)]
fn main() {
    let scratch = tempfile::tempdir().unwrap();
    std::env::set_current_dir(scratch.path()).unwrap();
    fs::create_dir_all("resume_dir/a").unwrap();
    let root = fs::canonicalize("resume_dir").unwrap();
    let a = root.join("a");
    let f = a.join("f");
    fs::write(&f, [1; 128]).unwrap();
    let mk = |path: &std::path::Path, parent: String, d| {
        let m = fs::metadata(path).unwrap();
        DiscoveredDir::new(
            NodeKey::from_path(path).to_string(),
            parent,
            path.file_name().unwrap().as_encoded_bytes().to_vec(),
            path.to_str().unwrap().into(),
            d,
            m.mtime() * 1000 + m.mtime_nsec() / 1000000,
            m.dev(),
            m.ino(),
            false,
            true,
        )
    };
    let j = Arc::new(SqliteScanJournal::open("resume.db").unwrap());
    let r = mk(&root, String::new(), 0);
    let c = mk(&a, r.key.clone(), 1);
    j.begin(&r);
    j.discovered(&r.path, vec![c.clone()]);
    j.closed(&r.path, vec![ClosedDir::new(c.key, 128, 4096, 1)]);
    fs::write(&f, [1; 8192]).unwrap();
    let e = ScanEngine::new();
    for i in 1..=2 {
        let h = e
            .scan_with_journal(ScanRequest::new(ScanId(i), root.clone()), j.clone())
            .unwrap();
        while let Ok(ev) = h.events.recv() {
            match ev {
                ScanEvent::NodesAdopted { nodes, .. } => println!("adopted {}", nodes.len()),
                ScanEvent::DirectoryListed { dir, .. } => {
                    println!("listed {} rows {}", dir.path, dir.entries.len())
                }
                ScanEvent::Finished { outcome, .. } => {
                    println!(
                        "{} {:?} total {:?}",
                        i,
                        outcome,
                        h.tree.lock().unwrap().total()
                    );
                    break;
                }
                _ => {}
            }
        }
        h.control().shutdown();
        h.join();
    }
}
