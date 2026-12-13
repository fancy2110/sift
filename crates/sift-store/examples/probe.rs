use sift_store::{FolderEntry, FolderIndex};
use std::{fs, thread::sleep, time::Duration};
fn main() {
    let scratch = tempfile::tempdir().unwrap();
    std::env::set_current_dir(scratch.path()).unwrap();
    let idx = FolderIndex::default();
    idx.spill("probe.db".as_ref()).unwrap();
    let p = "/synthetic";
    let c = "/synthetic/a";
    idx.apply(
        p,
        p,
        vec![FolderEntry {
            inode: 0,
            name: "a".into(),
            path: c.into(),
            is_dir: true,
            size: 0,
            modified_ms: None,
        }],
    );
    idx.apply_measured_size(c, 4096, true);
    idx.apply_measured_size(p, 4096, true);
    idx.apply_size(c, 8192, true);
    println!("growth parent {:?}, child {:?}", idx.size(p), idx.size(c));
    idx.invalidate(c);
    idx.invalidate(p);
    println!(
        "invalidate parent {:?}, child {:?}",
        idx.size(p),
        idx.size(c)
    );
    idx.apply(p, p, vec![]);
    idx.apply_measured_size(p, 0, true);
    println!("relist empty before {:?}", idx.size(p));
    println!(
        "healed {} after {:?} listed {}",
        idx.recompute_all_sizes(),
        idx.size(p),
        idx.list(p).entries.len()
    );
    idx.apply_size(c, 10, false);
    println!("partial {:?}", idx.size(c));
    fs::create_dir_all("tree/a/b").unwrap();
    let root = fs::canonicalize("tree").unwrap();
    let (_h, r) =
        sift_platform::watch::FsWatcherHandle::watch_with_mode(root.clone(), true).unwrap();
    sleep(Duration::from_millis(400));
    for name in ["direct", "a/b/deep"] {
        let f = root.join(name);
        let g = f.with_file_name("renamed");
        for action in 0..4 {
            match action {
                0 => fs::write(&f, [1]).unwrap(),
                1 => fs::write(&f, [1; 8192]).unwrap(),
                2 => fs::rename(&f, &g).unwrap(),
                _ => fs::remove_file(&g).unwrap(),
            }
            sleep(Duration::from_millis(650));
            println!("{} {} {:?}", name, action, r.try_iter().collect::<Vec<_>>());
        }
    }
}
