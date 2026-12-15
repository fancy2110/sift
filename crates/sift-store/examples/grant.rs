#[cfg(not(unix))]
fn main() {
    eprintln!("This probe requires Unix metadata.");
}
#[cfg(unix)]
use sift_core::{ScanEvent, ScanId, ScanRequest};
#[cfg(unix)]
use sift_scan::ScanEngine;
#[cfg(unix)]
use std::{collections::HashMap, fs, os::unix::fs::PermissionsExt};
#[cfg(unix)]
fn main() {
    let scratch = tempfile::tempdir().unwrap();
    std::env::set_current_dir(scratch.path()).unwrap();
    fs::create_dir_all("grant_dir/a/x").unwrap();
    let root = fs::canonicalize("grant_dir").unwrap();
    let x = root.join("a/x");
    fs::write(x.join("f"), [1; 8192]).unwrap();
    fs::set_permissions(&x, fs::Permissions::from_mode(0o000)).unwrap();
    let h = ScanEngine::new()
        .scan(ScanRequest::new(ScanId(1), root.clone()))
        .unwrap();
    let mut retained = std::collections::HashSet::new();
    let mut paths = HashMap::new();
    let mut denied = String::new();
    while let Ok(ev) = h.events.recv_timeout(std::time::Duration::from_secs(2)) {
        match ev {
            ScanEvent::DirectoryListed { dir, .. } => {
                for child in &dir.entries {
                    if child.is_dir {
                        paths.insert(child.key.to_string(), child.name.clone());
                    }
                }
                paths.insert(dir.key.to_string(), dir.path);
            }
            ScanEvent::PermissionRequested { key, path, .. } => {
                denied = key.to_string();
                for p in std::path::Path::new(&path)
                    .ancestors()
                    .take_while(|p| p.starts_with(&root))
                {
                    let id = sift_core::NodeKey::from_path(p).to_string();
                    retained.insert(id.clone());
                    paths.insert(id, p.to_string_lossy().into_owned());
                }
            }
            ScanEvent::DirectorySized {
                key,
                size,
                pending: false,
                ..
            } => {
                let k = key.to_string();
                println!("size {:?} {:?} {:?}", k, paths.get(&k), size);
                if !retained.contains(&k) {
                    paths.remove(&k);
                }
                if size.physical > 0 {
                    assert!(paths.contains_key(&k));
                }
            }
            ScanEvent::Finished { .. } => {
                fs::set_permissions(&x, fs::Permissions::from_mode(0o755)).unwrap();
                println!("granted");
                h.control()
                    .resolve_permission(denied.clone(), true, None)
                    .unwrap();
            }
            ScanEvent::RefreshFinished { .. } => break,
            _ => {}
        }
    }
}
