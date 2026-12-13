//! Notification-only comparison. Run from scripts/watch-ab.sh on a new fixture.
use sift_platform::watch::{FsEvent, FsWatcherHandle};
use std::{
    fs, thread,
    time::{Duration, Instant},
};

fn main() {
    let recursive = std::env::args().nth(1).unwrap() == "recursive";
    let root = fs::canonicalize("fixture").unwrap();
    let target = root.join("a/b/file");
    assert!(!target.exists());
    let (_guard, rx) = FsWatcherHandle::watch_with_mode(root, recursive).unwrap();
    thread::sleep(Duration::from_millis(400));
    let start = Instant::now();
    fs::write(&target, [1; 8192]).unwrap();
    let limit = Duration::from_secs(2);
    while start.elapsed() < limit {
        if let Ok(FsEvent::Created(p) | FsEvent::Changed(p)) =
            rx.recv_timeout(limit.saturating_sub(start.elapsed()))
        {
            if p == target {
                println!("{}", start.elapsed().as_micros());
                return;
            }
        }
    }
    println!("timeout");
}
