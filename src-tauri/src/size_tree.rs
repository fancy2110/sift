//! Directory-size entry points.
//!
//! Sizes are owned by the Store's [`sift_store::FolderIndex`]; this module
//! only adapts the Tauri commands that read and write it (peek, lazy walks,
//! cleanup debits, scan ingest). There is deliberately no second in-process
//! size tree: the FolderIndex `sizes` map is the shared read model, so a scan
//! does not duplicate its directory totals in memory.

use crate::fetch_queue::{FetchQueue, PRIORITY_VISIBLE};
use tauri::State;

use crate::analyze::AppServices;
use crate::explorer::DirSizeDto;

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
pub fn dir_size_debit(
    watcher: State<'_, crate::watcher::FsWatcherState>,
    services: State<'_, AppServices>,
    items: Vec<SizeDebitItem>,
) {
    let folders = services.store.folders();
    for item in items {
        if !watcher.deleted(std::path::Path::new(&item.path)) {
            folders.debit(&item.path, item.bytes);
        }
    }
}

/// Cached totals only (no walking); used to paint instantly.
#[tauri::command(async)]
pub fn dir_size_peek(services: State<'_, AppServices>, paths: Vec<String>) -> Vec<DirSizeDto> {
    let folders = services.store.folders();
    let views = folders.sizes_batch(&paths);
    paths
        .into_iter()
        .zip(views)
        .map(|(path, view)| {
            if view.state == sift_store::ListingState::Fresh {
                DirSizeDto {
                    quality: view.quality,
                    path,
                    size: view.size.unwrap_or(0),
                    partial: !view.exact,
                    verified: view.verified,
                }
            } else {
                DirSizeDto {
                    quality: view.quality,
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
    queue: State<'_, FetchQueue>,
    services: State<'_, AppServices>,
    paths: Vec<String>,
    force: bool,
) -> Result<Vec<DirSizeDto>, String> {
    let store = services.store.clone();
    let queue = queue.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let folders = store.folders();
        if force {
            for path in &paths {
                queue.invalidate_scope(path, || {});
            }
        }
        let generation = queue.version();
        for view in folders.sizes_batch(&paths) {
            if force || !view.verified || view.state != sift_store::ListingState::Fresh {
                queue.enqueue_at(
                    &view.path,
                    crate::fetch_queue::TaskKind::Size,
                    PRIORITY_VISIBLE,
                    Some(generation),
                );
            }
        }
        if !queue.wait_sizes(&paths, generation) {
            return Vec::new();
        }
        folders
            .sizes_batch(&paths)
            .into_iter()
            .filter_map(|v| {
                Some(DirSizeDto {
                    quality: v.quality,
                    path: v.path,
                    size: v.size.unwrap_or_default(),
                    partial: !v.exact,
                    verified: v.verified,
                })
            })
            .collect()
    })
    .await
    .map_err(|error| error.to_string())
}

/// Invalidate outstanding measurements only. Never truncate the folder index.
#[tauri::command]
pub fn dir_sizes_clear(queue: State<'_, FetchQueue>) {
    queue.advance(|| ());
}

#[cfg(test)]
mod tests {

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
        let mut results: Vec<_> = vec![
            a.to_string_lossy().into_owned(),
            b.to_string_lossy().into_owned(),
        ]
        .into_iter()
        .map(|p| {
            let v = crate::explorer::recursive_size(&p, &Default::default(), || false);
            (p, v.size, !v.partial)
        })
        .collect();
        results.sort_by(|left, right| left.0.cmp(&right.0));
        assert!(results[0].1 >= 11);
        assert!(results[0].2);
        assert!(results[1].1 >= 7);
        assert!(results[1].2);
        let _ = std::fs::remove_dir_all(&base);
    }
}
