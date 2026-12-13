//! Filesystem change notifications.
//!
//! The app detects deletions made *outside* it (Finder, Explorer, a terminal)
//! so a stale treemap never lingers. `notify` provides a cross-platform
//! backend; the seam here keeps the rest of the code independent of it.

use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};

use notify::{RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

/// A change the app cares about, already classified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub enum FsEvent {
    /// A path disappeared.
    Deleted(PathBuf),
    /// A path was created (files are counted on a later rescan anyway).
    Created(PathBuf),
    /// Something changed that does not map to create/delete cleanly.
    Changed(PathBuf),
    /// Lost or ambiguous notifications require reconciliation.
    Rescan,
}

/// Ownership handle for a running watcher; dropping it stops notifications.
///
/// Held by whoever owns the scan session (the engine or a front end).
#[derive(Debug)]
pub struct FsWatcherHandle {
    _watcher: notify::RecommendedWatcher,
    overflow: Arc<AtomicBool>,
}

impl FsWatcherHandle {
    /// Remains observable even when a full queue dropped the last event.
    pub fn take_overflow(&self) -> bool {
        self.overflow.swap(false, Ordering::AcqRel)
    }

    /// Start watching `root` recursively and return a handle plus a receiver
    /// of classified events.
    pub fn watch(root: PathBuf) -> std::io::Result<(Self, mpsc::Receiver<FsEvent>)> {
        Self::watch_with_mode(root, true)
    }

    /// Start watching `root` in the given recursion mode.
    ///
    /// A non-recursive watch on just the focused directory keeps the watch
    /// count at one even when the root is an entire volume; recursively
    /// watching a whole tree on Linux means one inotify watch per directory.
    pub fn watch_with_mode(
        root: PathBuf,
        recursive: bool,
    ) -> std::io::Result<(Self, mpsc::Receiver<FsEvent>)> {
        Self::watch_bounded(root, recursive, 4096)
    }
    fn watch_bounded(
        root: PathBuf,
        recursive: bool,
        capacity: usize,
    ) -> std::io::Result<(Self, mpsc::Receiver<FsEvent>)> {
        let (event_tx, event_rx) = mpsc::sync_channel::<FsEvent>(capacity);
        let overflow = Arc::new(AtomicBool::new(false));
        let lost = overflow.clone();
        // FSEvents reports absolute, physical prefixes (e.g. /private/tmp).
        // Keep the caller's spelling for the Store, including deleted paths.
        // Never canonicalize an event itself: that could follow a child link.
        #[cfg(target_os = "macos")]
        let watched = root.canonicalize()?;
        #[cfg(target_os = "macos")]
        let mapped = (watched != root).then(|| (watched.clone(), root.clone()));
        #[cfg(not(target_os = "macos"))]
        let watched = root;
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
                Ok(e) if !e.need_rescan() && !e.paths.is_empty() => {
                    for path in e.paths {
                        #[cfg(target_os = "macos")]
                        let path = mapped
                            .as_ref()
                            .and_then(|(physical, original)| {
                                path.strip_prefix(physical).ok().map(|p| original.join(p))
                            })
                            .unwrap_or(path);
                        if let Some(item) = classify_event(&e.kind, &path) {
                            if event_tx.try_send(item).is_err() {
                                lost.store(true, Ordering::Release);
                                break;
                            }
                        }
                    }
                }
                _ => {
                    if event_tx.try_send(FsEvent::Rescan).is_err() {
                        lost.store(true, Ordering::Release);
                    }
                }
            })
            .map_err(to_io_err)?;

        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        watcher.watch(&watched, mode).map_err(to_io_err)?;

        Ok((
            Self {
                _watcher: watcher,
                overflow,
            },
            event_rx,
        ))
    }
}

/// Translate one raw notify event into the app's vocabulary.
fn classify_event(kind: &notify::EventKind, path: &Path) -> Option<FsEvent> {
    use notify::EventKind;
    let owned = || path.to_path_buf();
    match kind {
        EventKind::Access(_) => None,
        EventKind::Create(_) => Some(FsEvent::Created(owned())),
        EventKind::Remove(_) => Some(FsEvent::Deleted(owned())),
        _ => Some(FsEvent::Changed(owned())),
    }
}

/// A helper that owns a watcher and drains its events into a caller-provided
/// callback, for front ends that prefer callbacks over a channel.
pub fn watch_root(
    root: PathBuf,
    on_event: impl Fn(FsEvent) + Send + 'static,
) -> std::io::Result<FsWatcherHandle> {
    let (handle, receiver) = FsWatcherHandle::watch(root)?;
    std::thread::spawn(move || {
        while let Ok(event) = receiver.recv() {
            on_event(event);
        }
    });
    Ok(handle)
}

fn to_io_err(err: notify::Error) -> std::io::Error {
    std::io::Error::other(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_maps_notify_kinds() {
        use notify::EventKind;
        let path = PathBuf::from("/tmp/x");
        assert_eq!(
            classify_event(&EventKind::Create(notify::event::CreateKind::File), &path),
            Some(FsEvent::Created(path.clone()))
        );
        assert_eq!(
            classify_event(&EventKind::Remove(notify::event::RemoveKind::File), &path),
            Some(FsEvent::Deleted(path.clone()))
        );
        assert_eq!(
            classify_event(
                &EventKind::Modify(notify::event::ModifyKind::Data(
                    notify::event::DataChange::Any
                )),
                &path
            ),
            Some(FsEvent::Changed(path))
        );
    }

    #[test]
    #[ignore = "requires a real platform notification stream"]
    fn real_events_overflow_is_observable_without_a_subsequent_event() {
        let p = std::env::temp_dir().join(format!("sift-overflow-{}", std::process::id()));
        std::fs::create_dir(&p).unwrap();
        // Shrink just the transport to make overflow deterministic, retaining
        // the actual OS watcher, classification and nonblocking callback.
        let (h, _rx) = FsWatcherHandle::watch_bounded(p.clone(), true, 1).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        for n in 0..128 {
            std::fs::write(p.join(n.to_string()), b"data").unwrap();
        }
        let t = std::time::Instant::now();
        while !h.take_overflow() {
            assert!(t.elapsed().as_secs() < 5);
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        drop(h);
        std::fs::remove_dir_all(p).unwrap();
    }

    /// End-to-end watcher check. FSEvents only fires for approved scopes, so
    /// this is ignored by default and enabled in a normal macOS session.
    #[test]
    #[ignore = "FSEvents requires real (non-sandboxed) session scopes"]
    fn watcher_detects_a_creation_and_deletion() {
        let base = std::env::temp_dir().join(format!("sift-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let (_handle, receiver) = FsWatcherHandle::watch(base.clone()).expect("watch to start");

        // FSEvents arms asynchronously; keep poking until the backend reports
        // our path, up to a generous deadline.
        let file = base.join("appear.txt");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut saw_our_path = false;
        while std::time::Instant::now() < deadline {
            let _ = std::fs::write(&file, b"x");
            match receiver.recv_timeout(std::time::Duration::from_millis(250)) {
                Ok(FsEvent::Rescan) => continue,
                Ok(FsEvent::Deleted(p)) | Ok(FsEvent::Created(p)) | Ok(FsEvent::Changed(p)) => {
                    if p == file {
                        saw_our_path = true;
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    let _ = std::fs::remove_file(&file);
                    continue;
                }
                Err(_) => break,
            }
        }
        assert!(saw_our_path, "watcher never reported our path");

        let _ = std::fs::remove_dir_all(&base);
    }
}
