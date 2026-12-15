//! On-demand directory browsing, independent of a scan.
//!
//! The Explorer must work before (or without) a full scan: it lists one
//! directory at a time and computes child-folder totals lazily. Sizes are
//! bounded per directory so a huge folder cannot pin the UI forever.

use std::path::{Path, PathBuf};

use serde::Serialize;
use sift_core::SizeQuality;
use tauri::State;

use crate::analyze::AppServices;
use crate::fetch_queue::{FetchQueue, TaskKind, PRIORITY_ACTIVE, PRIORITY_STALE, PRIORITY_VISIBLE};

/// Immediate children of one directory.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DirEntryDto {
    #[serde(serialize_with = "serialize_inode")]
    pub inode: u64,
    pub known: bool,
    #[serde(default)]
    pub quality: SizeQuality,
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    /// File size for files; 0 for directories until `dir_sizes` fills it.
    pub size: u64,
    /// Last modification time in Unix ms; `None` when unavailable.
    pub modified_ms: Option<i64>,
    /// True when this directory's size was recursively verified (not a
    /// derived partial sum).
    #[serde(default)]
    pub size_verified: bool,
    /// Independent volume embedded in the tree; excluded from parent sums.
    #[serde(default)]
    pub special: bool,
}

// Keep native reads allocation-free and avoid JS number precision loss.
fn serialize_inode<S: serde::Serializer>(inode: &u64, s: S) -> Result<S::Ok, S::Error> {
    if *inode == 0 {
        s.serialize_none()
    } else {
        s.collect_str(inode)
    }
}

/// One file below a directory (recursive listing for the right pane).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileEntryDto {
    #[serde(default)]
    pub quality: SizeQuality,
    /// Path relative to the listed directory, using `/` separators.
    pub relative: String,
    pub name: String,
    pub path: String,
    pub size: u64,
}

/// One directory listing with the resolved absolute path.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirListingDto {
    pub selected: Option<DirEntryDto>,
    pub rejected: bool,
    pub cursor: Option<crate::pages::Cursor>,
    pub summary: crate::pages::Summary,
    #[serde(skip)]
    pub signature: u64,
    pub path: String,
    pub entries: Vec<DirEntryDto>,
    /// True when the Store has no fresh listing yet; the fetch queue is
    /// filling it and will publish `store://folders-changed`.
    #[serde(default)]
    pub pending: bool,
}

/// Recursive total for one directory (or one file).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DirSizeDto {
    #[serde(default)]
    pub quality: SizeQuality,
    pub path: String,
    pub size: u64,
    /// True when the walk hit the per-directory cap.
    pub partial: bool,
    /// A complete same-policy scan or recursive measurement.
    #[serde(default)]
    pub verified: bool,
}

/// Upper bound on entries visited per directory during a size walk.
pub(crate) const MAX_ENTRIES_PER_WALK: u64 = 20_000_000;

fn resolve(path: &str) -> Result<PathBuf, String> {
    let path = if path.is_empty() {
        dirs::home_dir().ok_or_else(|| "err.noHome".to_string())?
    } else {
        PathBuf::from(path)
    };
    if !path.is_absolute() {
        return Err("err.pathNotAbsolute".to_string());
    }
    Ok(path)
}

/// Overlay Store totals onto a listing. Directory rows arrive with size 0;
/// the Store may already know the total from a scan or a size task. Sizes are
/// read in one batch so a spilled index does not run one query per entry.
fn entries_with_store_sizes(
    folders: &sift_store::FolderIndex,
    entries: Vec<sift_store::FolderEntry>,
    queue: Option<&FetchQueue>,
) -> Vec<DirEntryDto> {
    let dir_paths: Vec<String> = entries
        .iter()
        .filter(|entry| entry.is_dir && !sift_store::is_special_volume(&entry.path))
        .map(|entry| entry.path.clone())
        .collect();
    let views = folders.sizes_batch(&dir_paths);
    if let Some(queue) = queue {
        for view in &views {
            if view.quality == SizeQuality::Rejected
                || (view.state == sift_store::ListingState::Fresh && view.verified)
            {
                continue;
            }
            let priority = if view.verified {
                PRIORITY_STALE
            } else {
                PRIORITY_ACTIVE
            };
            queue.enqueue(&view.path, TaskKind::Size, priority);
        }
    }
    // sizes_batch preserves input order, including missing children.
    let mut sizes = views.into_iter();
    entries
        .into_iter()
        .filter(|entry| !sift_store::is_special_volume(&entry.path))
        .map(|entry| {
            let size = entry
                .is_dir
                .then(|| sizes.next().expect("one size per directory"));
            DirEntryDto {
                inode: entry.inode,
                known: size.as_ref().is_none_or(|v| v.size.is_some()),
                quality: size.as_ref().map_or(SizeQuality::Exact, |v| v.quality),
                name: entry.name,
                path: entry.path,
                is_dir: entry.is_dir,
                size: size.as_ref().and_then(|v| v.size).unwrap_or(entry.size),
                size_verified: size.is_none_or(|v| v.verified),
                special: false,
                modified_ms: entry.modified_ms,
            }
        })
        .collect()
}

#[tauri::command]
pub async fn list_dir_entries(
    app: tauri::AppHandle,
    selected_path: Option<String>,
    services: State<'_, AppServices>,
    queue: State<'_, FetchQueue>,
    path: String,
    force: Option<bool>,
    pages: State<'_, crate::pages::DirectoryPages>,
    cursor: Option<crate::pages::Cursor>,
    manager: State<'_, crate::scanner::ScanManager>,
) -> Result<DirListingDto, String> {
    // Ordinary misses are queued. Explicit refresh waits for reconciliation.
    let requested = resolve(&path)?.to_string_lossy().into_owned();
    if let Some(cursor) = cursor {
        let (entries, cursor, summary) = pages.explorer.next(&requested, cursor)?;
        return Ok(DirListingDto {
            selected: None,
            rejected: false,
            path: requested,
            entries,
            cursor,
            summary,
            pending: false,
            signature: 0,
        });
    }
    let folders = services.store.folders();
    if force.unwrap_or(false) && !manager.is_running() {
        let target = requested.clone();
        let epoch = manager.epoch();
        tauri::async_runtime::spawn_blocking(move || {
            crate::fetch_queue::refresh_listing(&app, &target, epoch)
        })
        .await
        .map_err(|e| e.to_string())??;
    }
    let view = folders.list(&requested);
    let rejected = folders.size(&requested).quality == SizeQuality::Rejected;
    let pending = !rejected
        && match view.state {
            sift_store::ListingState::Fresh => false,
            sift_store::ListingState::Stale | sift_store::ListingState::Missing => {
                queue.enqueue_list(&requested, PRIORITY_VISIBLE);
                true
            }
        };
    // Browsing a cold snapshot uses the bounded focus audit, never an
    // implicit recursive size job for every expired or missing child.
    let mut entries = entries_with_store_sizes(
        &folders,
        view.entries,
        (manager.epoch() != 0).then_some(&queue),
    );
    entries.sort_unstable_by(|a, b| {
        b.size
            .cmp(&a.size)
            .then_with(|| b.is_dir.cmp(&a.is_dir))
            .then_with(|| a.path.cmp(&b.path))
    });
    // Resolve the selection against the same snapshot even after a re-sort
    // moves the row outside the first page.
    let selected = selected_path.and_then(|p| entries.iter().find(|e| e.path == p).cloned());
    let summary = crate::pages::Summary::entries(&entries);
    let (entries, cursor, summary) =
        pages
            .explorer
            .first(&view.resolved, view.revision, entries, summary);
    Ok(DirListingDto {
        selected,
        rejected,
        cursor,
        summary,
        signature: 0,
        path: view.resolved,
        entries,
        pending,
    })
}

/// Audit the Store tree against its listings and parent sums. Read-only; a
/// mismatch is repaired by the next recompute/scan.
#[tauri::command]
pub fn store_validate(services: State<'_, AppServices>) -> sift_store::TreeValidation {
    services.store.folders().validate()
}

/// One node from the Store tree, for pages that need structure rather than a
/// single directory listing.
#[tauri::command]
pub fn store_node(services: State<'_, AppServices>, path: String) -> Option<sift_store::NodeView> {
    services.store.folders().node(&path)
}

/// Direct children recorded in the Store tree.
#[tauri::command]
pub fn store_children(services: State<'_, AppServices>, path: String) -> Vec<sift_store::NodeView> {
    services.store.folders().children(&path)
}

/// Drop every folder listing so the next read is a miss (manual rescan).
#[tauri::command]
pub fn folders_clear(queue: State<'_, FetchQueue>, services: State<'_, AppServices>) {
    queue.advance(|| services.store.folders().evict_listings());
}

/// Raw OS read for the fetch queue. Deliberately not a Tauri command: only the
/// queue may call it, so the Store remains the only read surface for views.
pub(crate) fn read_entries(
    path: &str,
    links: &crate::scanner::LinkOwners,
) -> Result<DirListingDto, String> {
    read_entries_while(path, links, || true)?.ok_or_else(|| "listing interrupted".into())
}

/// Return None on cancellation/budget exhaustion. Never publish a prefix as
/// a complete listing or misreport cancellation as permission denial.
pub(crate) fn read_entries_while(
    path: &str,
    links: &crate::scanner::LinkOwners,
    mut allowed: impl FnMut() -> bool,
) -> Result<Option<DirListingDto>, String> {
    #[cfg(test)]
    READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = Path::new(path);
    if !dir.is_absolute() {
        return Err("err.pathNotAbsolute".into());
    }
    let before = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if !before.is_dir() {
        return Err("directory identity changed".into());
    }
    #[cfg(unix)]
    let device = {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(&dir)
            .map_err(|e| e.to_string())?
            .dev()
    };
    let reader = std::fs::read_dir(&dir).map_err(|error| error.to_string())?;
    let mut entries = Vec::new();
    let mut signature = 0;
    for item in reader {
        if !allowed() {
            return Ok(None);
        }
        #[cfg(test)]
        ROWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let item = item.map_err(|e| e.to_string())?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| "invalid UTF-8 entry")?;
        let entry_path = item.path();
        let meta = std::fs::symlink_metadata(&entry_path).map_err(|e| e.to_string())?;
        // A symlinked directory is shown as a file-like entry: following it
        // could leave the subtree the user is browsing.
        let is_dir = meta.is_dir();
        let size = if is_dir {
            0
        } else {
            size_of(&entry_path, &meta)
        };
        #[cfg(unix)]
        let (charge, linked) = {
            use std::os::unix::fs::MetadataExt;
            if device != meta.dev() {
                continue;
            }
            let linked = !is_dir && meta.nlink() > 1;
            let charge = if linked
                && !links.counts(sift_core::FileId::new(meta.dev(), meta.ino()), &entry_path)
            {
                None
            } else {
                Some(size)
            };
            (charge, linked)
        };
        #[cfg(not(unix))]
        let (charge, linked) = (Some(size), false);
        let size = charge.unwrap_or(0);
        // Folder listings belong to the Store. The size index is updated by
        // its own scan/measure paths, not by a listing read.
        #[cfg(not(unix))]
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|age| age.as_millis() as i64);
        #[cfg(unix)]
        let (ino, modified_ms) = {
            use std::os::unix::fs::MetadataExt;
            (
                meta.ino(),
                Some(
                    meta.mtime()
                        .saturating_mul(1000)
                        .saturating_add(meta.mtime_nsec() / 1_000_000),
                ),
            )
        };
        #[cfg(not(unix))]
        let ino = 0;
        signature ^= sift_core::scan::entry_signature(
            name.as_bytes(),
            is_dir,
            ino,
            modified_ms.unwrap_or(0),
            meta.len(),
            charge,
            linked,
        );
        entries.push(DirEntryDto {
            inode: ino,
            known: !is_dir,
            quality: SizeQuality::observed(!is_dir),
            name,
            path: entry_path.to_string_lossy().into_owned(),
            is_dir,
            size,
            modified_ms,
            size_verified: !is_dir,
            special: is_dir && sift_store::is_special_volume(&entry_path.to_string_lossy()),
        });
    }
    let after = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (before.dev(), before.ino()) != (after.dev(), after.ino()) {
            return Err("directory identity changed".into());
        }
    }
    if !after.is_dir()
        || entries.iter().any(|e| {
            dir.join(&e.name).as_os_str() != Path::new(&e.path).as_os_str()
                || Path::new(&e.path).parent() != Some(dir)
        })
    {
        return Err("invalid direct child".into());
    }

    entries.sort_unstable_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
    Ok(Some(DirListingDto {
        selected: None,
        rejected: false,
        cursor: None,
        summary: Default::default(),
        signature,
        path: dir.to_string_lossy().into_owned(),
        entries,
        pending: false,
    }))
}

#[tauri::command]
pub async fn dir_sizes(
    queue: State<'_, FetchQueue>,
    services: State<'_, AppServices>,
    paths: Vec<String>,
) -> Result<Vec<DirSizeDto>, String> {
    crate::size_tree::dir_sizes_tree(queue, services, paths, false).await
}

/// Finder reports allocated bytes; APFS compression makes `len()` larger.
#[cfg(windows)]
extern "system" {
    /// Allocated size on the volume, including compression/sparse handling.
    fn GetCompressedFileSizeW(file: *const u16, high: *mut u32) -> u32;
}

#[cfg(windows)]
fn allocated_windows(path: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut high: u32 = 0;
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    // 0xFFFFFFFF without a high part means INVALID_FILE_SIZE.
    if low == u32::MAX && high == 0 {
        return None;
    }
    Some(((high as u64) << 32) | low as u64)
}

pub(crate) fn size_of(path: &std::path::Path, meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        let _ = path;
        use std::os::unix::fs::MetadataExt;
        let blocks = meta.blocks();
        return blocks.saturating_mul(512);
    }
    #[cfg(windows)]
    if let Some(size) = allocated_windows(path) {
        return size;
    }
    #[cfg(not(unix))]
    meta.len()
}

pub(crate) fn recursive_size(
    path: &str,
    links: &crate::scanner::LinkOwners,
    cancelled: impl Fn() -> bool,
) -> DirSizeDto {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let mut size = 0u64;
    let mut visited = 0u64;
    let mut partial = false;
    let mut rejected = false;
    // Hardlinked files consume one copy on disk; Finder (and du) counts them
    // once. Only multi-link files need tracking, which keeps this small.
    #[cfg(unix)]
    let mut seen: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();
    let mut stack: Vec<PathBuf> = vec![Path::new(path).to_path_buf()];

    #[cfg(unix)]
    let device = std::fs::symlink_metadata(path).ok().map(|m| m.dev());
    while let Some(dir) = stack.pop() {
        if cancelled() {
            partial = true;
            break;
        }
        if std::fs::symlink_metadata(&dir).map_or(true, |m| !m.is_dir()) {
            partial = true;
            continue;
        }
        let Ok(reader) = std::fs::read_dir(&dir) else {
            rejected |= dir == Path::new(path);

            partial = true;
            continue;
        };
        for item in reader {
            let Ok(item) = item else {
                partial = true;
                continue;
            };
            visited += 1;
            if visited > MAX_ENTRIES_PER_WALK {
                partial = true;
                break;
            }
            let Ok(meta) = std::fs::symlink_metadata(item.path()) else {
                partial = true;
                continue;
            };
            #[cfg(unix)]
            if Some(meta.dev()) != device {
                continue;
            }
            if meta.is_dir() {
                // The data volume is an independent root; never fold it into
                // the enclosing system-volume total.
                if !sift_store::is_special_volume(&item.path().to_string_lossy()) {
                    stack.push(item.path());
                }
            } else {
                #[cfg(unix)]
                if meta.nlink() > 1
                    && (!links.counts(sift_core::FileId::new(meta.dev(), meta.ino()), &item.path())
                        || !seen.insert((meta.dev(), meta.ino())))
                {
                    continue;
                }
                size = size.saturating_add(size_of(&item.path(), &meta));
            }
        }
        if partial && visited > MAX_ENTRIES_PER_WALK {
            break;
        }
    }

    DirSizeDto {
        quality: if rejected {
            SizeQuality::Rejected
        } else {
            SizeQuality::observed(!partial)
        },
        path: path.to_string(),
        size,
        partial,
        verified: !partial,
    }
}

/// Upper bound on files returned for the right pane.
const MAX_FILES_PER_LIST: usize = 2_000;

#[tauri::command]
pub async fn list_files_under(
    path: String,
    limit: Option<usize>,
) -> Result<Vec<FileEntryDto>, String> {
    let limit = limit.unwrap_or(MAX_FILES_PER_LIST).min(MAX_FILES_PER_LIST);
    tauri::async_runtime::spawn_blocking(move || list_files(&path, limit))
        .await
        .map_err(|error| error.to_string())?
}

fn list_files(path: &str, limit: usize) -> Result<Vec<FileEntryDto>, String> {
    let root = resolve(path)?;
    let mut files = Vec::new();
    let mut stack: Vec<PathBuf> = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(reader) = std::fs::read_dir(&dir) else {
            continue;
        };
        for item in reader.flatten() {
            if files.len() >= limit {
                break;
            }
            let Ok(meta) = std::fs::symlink_metadata(item.path()) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(item.path());
                continue;
            }
            let path = item.path();
            let relative = path
                .strip_prefix(&root)
                .map(|rest| {
                    rest.to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/")
                })
                .unwrap_or_else(|_| path.to_string_lossy().into_owned());
            files.push(FileEntryDto {
                quality: SizeQuality::Exact,
                relative,
                name: item.file_name().to_string_lossy().into_owned(),
                path: path.to_string_lossy().into_owned(),
                size: meta.len(),
            });
        }
    }
    files.sort_by(|a, b| {
        b.size
            .cmp(&a.size)
            .then_with(|| a.relative.cmp(&b.relative))
    });
    Ok(files)
}

// Test-only counters for the isolated cold_browse_cost benchmark.
#[cfg(test)]
pub(crate) static READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
pub(crate) static ROWS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("sift-explorer-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/nested")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::write(root.join("a/one.txt"), b"12345").unwrap();
        std::fs::write(root.join("a/nested/two.txt"), b"123").unwrap();
        std::fs::write(root.join("b/three.txt"), b"1234567").unwrap();
        std::fs::write(root.join("top.txt"), b"1").unwrap();
        root
    }

    #[test]
    fn lists_directories_first_and_sizes_files() {
        let root = fixture("list");
        let listing = read_entries(root.to_str().unwrap(), &Default::default()).unwrap();
        let entries = &listing.entries;
        assert_eq!(entries[0].name, "a");
        assert!(entries[0].is_dir);
        let top = entries
            .iter()
            .find(|entry| entry.name == "top.txt")
            .unwrap();
        assert_eq!(
            top.size,
            size_of(
                &root.join("top.txt"),
                &std::fs::metadata(root.join("top.txt")).unwrap()
            )
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn recursive_size_sums_without_following_links() {
        let root = fixture("size");
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("b"), root.join("a/link")).unwrap();
        let total = recursive_size(
            root.join("a").to_str().unwrap(),
            &Default::default(),
            || false,
        );
        // Physical allocation per file (blocks), not logical bytes; the
        // symlink's target must not be counted.
        let expected = [root.join("a/one.txt"), root.join("a/nested/two.txt")]
            .iter()
            .map(|path| size_of(path, &std::fs::metadata(path).unwrap()))
            .sum::<u64>();
        #[cfg(unix)]
        let expected = expected
            + size_of(
                &root.join("a/link"),
                &std::fs::symlink_metadata(root.join("a/link")).unwrap(),
            );
        assert_eq!(total.size, expected, "symlink target skipped");
        assert!(!total.partial);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn files_are_listed_recursively_with_relative_paths() {
        let root = fixture("files");
        let files = list_files(root.to_str().unwrap(), 100).unwrap();
        assert_eq!(files.len(), 4);
        assert!(files.iter().any(|file| file.relative == "a/nested/two.txt"));
        assert!(files.iter().any(|file| file.name == "top.txt"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    #[ignore]
    fn walk_probe() {
        let path = std::env::var("SIFT_WALK_PATH").expect("SIFT_WALK_PATH");
        let started = std::time::Instant::now();
        let dto = recursive_size(&path, &Default::default(), || false);
        println!(
            "size={} partial={} elapsed_ms={}",
            dto.size,
            dto.partial,
            started.elapsed().as_millis()
        );
    }

    #[test]
    fn a_raw_listing_can_fill_the_store_index() {
        let root = fixture("store-fill");
        let listing = read_entries(root.to_str().unwrap(), &Default::default()).unwrap();
        let index = sift_store::FolderIndex::default();
        let entries = listing
            .entries
            .into_iter()
            .map(sift_store::FolderEntry::from)
            .collect();
        let change = index.apply(root.to_str().unwrap(), &listing.path, entries);
        assert_eq!(change.revision, 1);
        let view = index.list(root.to_str().unwrap());
        assert_eq!(view.state, sift_store::ListingState::Fresh);
        assert!(!view.entries.is_empty());
    }

    #[test]
    fn the_data_volume_is_not_listed_as_a_volumes_child() {
        let index = sift_store::FolderIndex::default();
        index.apply(
            "/System/Volumes",
            "/System/Volumes",
            vec![sift_store::FolderEntry {
                inode: 0,
                name: "Data".into(),
                path: "/System/Volumes/Data".into(),
                is_dir: true,
                size: 0,
                modified_ms: None,
            }],
        );
        let listing = index.list("/System/Volumes");
        let rows = entries_with_store_sizes(&index, listing.entries, None);
        assert!(rows.is_empty());
    }

    #[test]
    fn a_parent_listing_overlays_child_totals_from_store() {
        let index = sift_store::FolderIndex::default();
        index.apply(
            "/__sift_store_test__",
            "/__sift_store_test__",
            vec![sift_store::FolderEntry {
                inode: 0,
                name: "child".into(),
                path: "/__sift_store_test__/child".into(),
                is_dir: true,
                size: 0,
                modified_ms: None,
            }],
        );
        index.apply_size("/__sift_store_test__/child", 653_000, true);
        let listing = index.list("/__sift_store_test__");
        let rows = entries_with_store_sizes(&index, listing.entries, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].size, 653_000);
    }

    #[test]
    fn relative_paths_are_rejected() {
        assert!(read_entries("relative/dir", &Default::default()).is_err());
    }
}
