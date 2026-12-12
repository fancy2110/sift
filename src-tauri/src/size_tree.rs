//! Directory-size entry points.
//!
//! Sizes are owned by the Store's [`sift_store::FolderIndex`]; this module
//! only adapts the Tauri commands that read and write it (peek, lazy walks,
//! cleanup debits, scan ingest). There is deliberately no second in-process
//! size tree: the FolderIndex `sizes` map is the shared read model, so a scan
//! does not duplicate its directory totals in memory.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use tauri::State;

use crate::analyze::AppServices;
use crate::explorer::{DirSizeDto, MAX_ENTRIES_PER_WALK};

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SizeDebitItem {
    pub path: String,
    pub bytes: u64,
}

/// Subtract bytes removed by a cleanup from paths and every ancestor.
///
/// Batched because one interactive cleanup can remove hundreds of items, and
/// each item must update the same in-memory tree.
#[tauri::command]
pub fn dir_size_debit(services: State<'_, AppServices>, items: Vec<SizeDebitItem>) {
    let folders = services.store.folders();
    for item in items {
        folders.debit(&item.path, item.bytes);
    }
}

fn walk(path: &str) -> (u64, bool) {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let mut size = 0u64;
    let mut visited = 0u64;
    let mut partial = false;
    // Count a hardlinked file once, like Finder and du.
    #[cfg(unix)]
    let mut seen: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();
    let mut stack = vec![std::path::PathBuf::from(path)];
    while let Some(dir) = stack.pop() {
        let Ok(reader) = std::fs::read_dir(&dir) else {
            partial = true;
            continue;
        };
        for item in reader.flatten() {
            visited += 1;
            if visited > MAX_ENTRIES_PER_WALK {
                partial = true;
                break;
            }
            let Ok(meta) = std::fs::symlink_metadata(item.path()) else {
                continue;
            };
            if meta.is_dir() {
                // /System/Volumes/Data is an independent volume. Do not fold
                // it into the system-volume total; it is measured directly
                // when the user opens it.
                if !sift_store::is_special_volume(&item.path().to_string_lossy()) {
                    stack.push(item.path());
                }
            } else if meta.is_file() {
                #[cfg(unix)]
                if meta.nlink() > 1 && !seen.insert((meta.dev(), meta.ino())) {
                    continue;
                }
                size = size.saturating_add(crate::explorer::size_of(item.path().as_path(), &meta));
            }
        }
    }
    (size, !partial)
}

/// Measure independent directories on a small worker pool. Explorer asks for
/// all missing child totals in one batch; doing those walks serially made the
/// first paint wait on the largest child.
fn measure_paths(paths: Vec<String>) -> Vec<(String, u64, bool)> {
    if paths.is_empty() {
        return Vec::new();
    }
    let workers = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(1)
        .clamp(1, 4)
        .min(paths.len());
    let queue = Arc::new(Mutex::new(VecDeque::from(paths)));
    let results = Arc::new(Mutex::new(Vec::new()));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let queue = Arc::clone(&queue);
            let results = Arc::clone(&results);
            scope.spawn(move || loop {
                let path = queue.lock().unwrap().pop_front();
                let Some(path) = path else { break };
                let (size, full) = walk(&path);
                results.lock().unwrap().push((path, size, full));
            });
        }
    });
    Arc::try_unwrap(results)
        .ok()
        .and_then(|mutex| mutex.into_inner().ok())
        .unwrap_or_default()
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanEntryDto {
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
}

/// Post-scan self-heal entry point (item 141, fix B).
///
/// The scan pump applies each directory's measured size to the shared index
/// as it closes, so no entry list needs to be pushed back after a scan. This
/// command runs the final reconciliation pass: `recompute_all_sizes` rebuilds
/// every parent total from its direct children, which repairs the
/// under-counted exact totals a journal-resumed scan can leave behind, and
/// persists the shared tree. The front end calls it once after `scan://done`
/// (with an empty entry list) so a resumed scan self-heals in one pass.
#[tauri::command]
pub async fn scan_index_ingest(
    services: State<'_, AppServices>,
    entries: Vec<ScanEntryDto>,
) -> Result<(), String> {
    let store = services.store.clone();
    tauri::async_runtime::spawn_blocking(move || {
        // Optional legacy entries: apply any measured sizes still handed in
        // (unused by the current front end, which heals with an empty list).
        for entry in &entries {
            if !entry.is_dir || !std::path::Path::new(&entry.path).is_absolute() {
                continue;
            }
            // Scan totals are useful immediately, but a scan can stop at a
            // mount/permission boundary. Mark them unverified so Explorer's
            // size pass can obtain the recursive value before trusting them.
            store
                .folders()
                .apply_measured_size(&entry.path, entry.size, true);
        }
        // Fill missing/derived parent totals from their direct children and
        // repair under-counted exact totals; a measured total is kept as
        // reported unless it under-counts (see folder_db::recompute_derived).
        // Runs even with no entries so every scan completion self-heals.
        store.folders().recompute_all_sizes();
        // Persist the shared tree after the scan's final ingest, so a restart
        // can restore listings/sizes without a fresh walk.
        let _ = store.snapshot_tree(true);
    })
    .await
    .map_err(|error| error.to_string())
}

/// Cached totals only (no walking); used to paint instantly.
#[tauri::command]
pub fn dir_size_peek(services: State<'_, AppServices>, paths: Vec<String>) -> Vec<DirSizeDto> {
    let folders = services.store.folders();
    let views = folders.sizes_batch(&paths);
    paths
        .into_iter()
        .zip(views)
        .map(|(path, view)| {
            if view.state != sift_store::ListingState::Missing {
                DirSizeDto {
                    path,
                    size: view.size.unwrap_or(0),
                    partial: !view.exact,
                    verified: view.verified,
                }
            } else {
                DirSizeDto {
                    path,
                    size: 0,
                    partial: true,
                    verified: false,
                }
            }
        })
        .collect()
}

/// Measure missing folders (or all when `force`), updating the shared index.
#[tauri::command]
pub async fn dir_sizes_tree(
    services: State<'_, AppServices>,
    paths: Vec<String>,
    force: bool,
) -> Result<Vec<DirSizeDto>, String> {
    let store = services.store.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut out = Vec::new();
        let mut measured = Vec::new();
        {
            let folders = store.folders();
            let views = folders.sizes_batch(&paths);
            for (path, view) in paths.iter().zip(views) {
                // A partial walk (permissions) must not freeze the value: only
                // exact totals are reused without re-measuring.
                let reuse = view.state != sift_store::ListingState::Missing
                    && view.exact
                    && !force;
                if reuse {
                    out.push(DirSizeDto {
                        path: path.clone(),
                        size: view.size.unwrap_or(0),
                        partial: false,
                        verified: view.verified,
                    });
                } else {
                    measured.push(path.clone());
                }
            }
        }
        let results = measure_paths(measured);
        {
            let folders = store.folders();
            for (path, size, full) in &results {
                folders.apply_size(path, *size, *full);
                out.push(DirSizeDto {
                    path: path.clone(),
                    size: *size,
                    partial: !*full,
                    verified: *full,
                });
            }
        }
        out
    })
    .await
    .map_err(|error| error.to_string())
}

/// Drop the whole shared index (manual rescan).
#[tauri::command]
pub fn dir_sizes_clear(services: State<'_, AppServices>) {
    services.store.folders().clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measures_independent_directories_in_one_batch() {
        let base = std::env::temp_dir().join(format!("sift-measure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let a = base.join("a");
        let b = base.join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("one.bin"), vec![0u8; 11]).unwrap();
        std::fs::write(b.join("two.bin"), vec![0u8; 7]).unwrap();
        let mut results = measure_paths(vec![
            a.to_string_lossy().into_owned(),
            b.to_string_lossy().into_owned(),
        ]);
        results.sort_by(|left, right| left.0.cmp(&right.0));
        assert!(results[0].1 >= 11);
        assert!(results[0].2);
        assert!(results[1].1 >= 7);
        assert!(results[1].2);
        let _ = std::fs::remove_dir_all(&base);
    }
}
