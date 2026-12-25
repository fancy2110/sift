//! Exercise the engine and the transactional index together. The reference
//! counts come only from lstat and (device, inode) identities.
#![cfg(unix)]

use sift_core::{ByteSize, Progress, ScanEvent, ScanId, ScanOutcome, ScanRequest, SizeQuality};
use sift_scan::ScanEngine;
use sift_store::{FolderIndex, Store, StorePaths};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

fn measure(root: &Path) -> Progress {
    let mut expected = Progress::default();
    let mut seen = HashSet::new();
    let mut stack = vec![root.to_owned()];
    while let Some(path) = stack.pop() {
        expected.dirs += 1;
        let rows = match fs::read_dir(path) {
            Ok(rows) => rows,
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                expected.denied += 1;
                continue;
            }
            Err(err) => panic!("{err}"),
        };
        for row in rows {
            let path = row.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                stack.push(path);
            } else if seen.insert((meta.dev(), meta.ino())) {
                expected.files += 1;
                expected.bytes += ByteSize::new(meta.len(), meta.blocks() * 512);
            } else {
                expected.hardlinks_skipped += 1;
            }
        }
    }
    expected
}

fn scan(idx: &FolderIndex, root: &Path) -> Progress {
    let expected = measure(root);
    let h = ScanEngine::with_workers(3)
        .scan(ScanRequest::new(ScanId(idx.live_revision() + 1), root))
        .unwrap();
    let mut writer = idx.begin_scan().unwrap().unwrap();
    let mut paths = HashMap::new();
    let progress = loop {
        match h.events.recv().unwrap() {
            ScanEvent::DirectoryListed { dir, .. } => {
                for child in dir.entries.iter().filter(|e| e.untracked) {
                    assert!(!child.deletable);
                }
                paths.insert(dir.key, dir.path.clone());
                writer.listed(&dir).unwrap();
            }
            ScanEvent::DirectorySized {
                key,
                size,
                pending: false,
                estimated,
                partial,
                ..
            } => {
                writer
                    .sized(
                        &paths.remove(&key).unwrap(),
                        size.physical,
                        !partial && !estimated,
                    )
                    .unwrap();
            }
            ScanEvent::Finished {
                progress, outcome, ..
            } => {
                assert_eq!(outcome, ScanOutcome::Completed);
                break progress;
            }
            _ => {}
        }
    };
    h.control().shutdown();
    assert!(paths.is_empty());
    writer.finish_for_root(root.to_str().unwrap()).unwrap();
    assert_eq!(progress.files, expected.files);
    assert_eq!(progress.dirs, expected.dirs);
    assert_eq!(progress.bytes, expected.bytes);
    assert_eq!(progress.hardlinks_skipped, expected.hardlinks_skipped);
    assert_eq!((progress.denied, progress.awaiting), (expected.denied, 0));
    let mut tree = h.tree.lock().unwrap();
    assert_eq!(tree.total(), expected.bytes);
    assert_eq!(
        u64::from(tree.node(tree.root()).unwrap().file_count),
        expected.files
    );
    for i in 0..tree.node_count() {
        let view = idx.size(&tree.path(i));
        let node = tree.node(i).unwrap();
        assert_eq!(view.size, Some(node.size.physical));
        assert_eq!((view.exact, view.verified), (!node.partial, !node.partial));
        if expected.denied > 0 {
            // The denied fixture is a single chain. Every retained ancestor
            // must keep its accessible bytes and lose its proof.
            assert!(node.partial && !node.deletable());
            assert_eq!(view.quality, SizeQuality::Partial);
        }
    }
    progress
}

#[test]
fn failed_scan_root_without_a_listing_revokes_cached_sizes() {
    use sift_core::{DirCloseStatus, NodeKey};

    let t = tempfile::tempdir().unwrap();
    let state = StorePaths::at(t.path().join("state"));
    let (store, _) = Store::open(state.clone());
    let idx = store.folders();
    let outer = t.path().join("tree");
    let leaf = outer.join("mid/leaf");
    let path = leaf.to_str().unwrap();
    for replaced in [false, true] {
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join("blob"), b"x").unwrap();
        scan(&idx, &outer);
        assert!(idx.size(path).verified);
        fs::remove_dir_all(&leaf).unwrap();
        if replaced {
            fs::write(&leaf, b"no longer a directory").unwrap();
        }
        let writer = idx.begin_scan().unwrap().unwrap();
        let handle = ScanEngine::new()
            .scan(ScanRequest::new(ScanId(9), &leaf))
            .unwrap();
        let mut denied = false;
        let mut partial = false;
        loop {
            match handle.events.recv().unwrap() {
                ScanEvent::DirectoryListed { .. } => panic!("failed root was listed"),
                ScanEvent::DirectoryClosed { key, status, .. } => {
                    assert_eq!(key, NodeKey::from_path(&leaf));
                    denied = status == DirCloseStatus::Denied;
                }
                ScanEvent::DirectorySized {
                    partial: p,
                    pending: false,
                    ..
                } => partial = p,
                ScanEvent::Finished {
                    progress, outcome, ..
                } => {
                    assert_eq!(outcome, ScanOutcome::Completed);
                    assert_eq!((progress.denied, progress.awaiting), (1, 0));
                    break;
                }
                _ => {}
            }
        }
        handle.control().shutdown();
        assert!(denied && partial);
        // Simulate a consumer with no path mapping until DirectoryListed.
        writer.finish_for_root(path).unwrap();
        let (reopened, _) = Store::open(state.clone());
        for index in [&idx, &reopened.folders()] {
            assert_eq!(index.size(path).size, None);
            assert_eq!(index.size(path).quality, SizeQuality::Rejected);
            for parent in [leaf.parent().unwrap(), &outer] {
                let view = index.size(parent.to_str().unwrap());
                assert!(!view.exact && !view.verified);
                assert_eq!(view.size, Some(0));
            }
        }
    }
}

#[test]
fn deep_counts_denial_and_recovery() {
    let t = tempfile::tempdir().unwrap();
    let (store, _) = Store::open(StorePaths::at(t.path().join("state")));
    let idx = store.folders();
    let root = t.path().join("tree");
    fs::create_dir(&root).unwrap();
    let mut path = root.clone();
    let mut retained_prefix = Vec::new();
    let mut prefix = 0;
    let mut restricted = None;
    let mut boundary = None;
    for depth in 1..=200 {
        path.push("d");
        fs::create_dir(&path).unwrap();
        if depth == 65 {
            boundary = Some(path.clone());
        }
        if depth == 100 {
            restricted = Some(path.clone());
        }
        if depth <= 64 {
            retained_prefix.push((path.clone(), prefix));
        }
        for i in 0..100 {
            let file = path.join(i.to_string());
            fs::write(&file, b"x").unwrap();
            prefix += fs::symlink_metadata(file).unwrap().blocks() * 512;
        }
    }
    let boundary = boundary.unwrap();
    let restricted = restricted.unwrap();
    let check_chain = |total: u64, exact: bool| {
        for (path, prior) in &retained_prefix {
            let view = idx.size(path.to_str().unwrap());
            assert_eq!(view.size, Some(total - prior));
            assert_eq!((view.exact, view.verified), (exact, exact));
        }
    };
    let full = scan(&idx, &root);
    check_chain(prefix, true);
    assert_eq!(
        (full.files, full.dirs, full.bytes.logical),
        (20000, 201, 20000)
    );
    // A previous narrower scan must not leak stale child measurements
    // through the depth boundary when this generation cannot see them.
    scan(&idx, &boundary);
    let original = fs::metadata(&restricted).unwrap().permissions();
    fs::set_permissions(&restricted, fs::Permissions::from_mode(0)).unwrap();
    let restricted_scan = if fs::read_dir(&restricted).is_err() {
        Some(scan(&idx, &root))
    } else {
        None // Privileged test runners can bypass mode bits.
    };
    fs::set_permissions(&restricted, original).unwrap();
    if let Some(p) = restricted_scan {
        assert_eq!((p.files, p.dirs, p.denied), (9900, 101, 1));
        check_chain(p.bytes.physical, false);
        assert!(!idx.size(boundary.to_str().unwrap()).verified);
    }
    let restored = scan(&idx, &root);
    assert_eq!(restored.bytes, full.bytes);
    check_chain(prefix, true);
    assert!(idx.size(root.to_str().unwrap()).verified);
    assert_eq!(idx.size(boundary.to_str().unwrap()).size, None);
}

#[test]
fn scoped_shrink_invalidates_the_whole_chain_then_full_scan_recovers() {
    let t = tempfile::tempdir().unwrap();
    let (store, _) = Store::open(StorePaths::at(t.path().join("state")));
    let idx = store.folders();
    let root = t.path().join("tree");
    let parent = root.join("parent");
    let leaf = parent.join("mid/leaf");
    let sibling = parent.join("sibling");
    fs::create_dir_all(&leaf).unwrap();
    fs::create_dir(&sibling).unwrap();
    let blob = leaf.join("blob");
    fs::write(&blob, vec![1; 1024 * 1024]).unwrap();
    fs::write(leaf.join("small"), b"x").unwrap();
    fs::write(parent.join("direct"), b"y").unwrap();
    fs::write(sibling.join("other"), b"z").unwrap();
    scan(&idx, &root);
    for remove in [false, true] {
        if remove {
            fs::remove_file(&blob).unwrap();
        } else {
            fs::write(&blob, b"s").unwrap();
        }
        scan(&idx, &leaf);
        for dir in leaf
            .ancestors()
            .skip(1)
            .take_while(|p| p.starts_with(&root))
        {
            let view = idx.size(dir.to_str().unwrap());
            assert_eq!(view.size, Some(measure(dir).bytes.physical));
            assert!(!view.exact && !view.verified);
            assert_eq!(view.quality, SizeQuality::Partial);
        }
        assert!(idx.size(sibling.to_str().unwrap()).verified);
        scan(&idx, &root);
        assert!(idx.size(root.to_str().unwrap()).verified);
    }
    fs::hard_link(leaf.join("small"), sibling.join("link")).unwrap();
    fs::rename(&leaf, parent.join("renamed")).unwrap();
    fs::create_dir(root.join("new")).unwrap();
    let p = scan(&idx, &root);
    assert_eq!(p.hardlinks_skipped, 1);
    assert_eq!(idx.size(leaf.to_str().unwrap()).size, None);
    assert!(idx.size(root.to_str().unwrap()).verified);
}
