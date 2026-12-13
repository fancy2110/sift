//! Immutable directory snapshots. A cursor names a specific snapshot, never
//! an offset into a newly edited directory. Keep the two most recent large
//! views so a concurrent refresh need not tear down an active reader.
use crate::{explorer::DirEntryDto, scanner::NodeInfo};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
};
const PAGE: usize = 300;
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Cursor {
    snapshot: u64,
    revision: u64,
    offset: usize,
}
#[derive(Default, Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub count: usize,
    pub bytes: u64,
    pub unknown: usize,
    pub rejected: usize,
    pub estimated: usize,
}
impl Summary {
    pub fn entries(rows: &[DirEntryDto]) -> Self {
        use sift_core::SizeQuality::*;
        let mut s = Self {
            count: rows.len(),
            ..Default::default()
        };
        for row in rows.iter().filter(|e| !e.special) {
            match row.quality {
                Rejected => {
                    s.rejected += 1;
                    continue;
                }
                Estimated => s.estimated += 1,
                Partial => s.unknown += 1,
                Exact => {}
            }
            s.bytes = s.bytes.saturating_add(row.size);
        }
        s
    }
}
struct Snapshot<T> {
    id: u64,
    revision: u64,
    path: String,
    rows: Vec<T>,
    summary: Summary,
}
pub struct Pages<T> {
    seq: AtomicU64,
    views: Mutex<VecDeque<Snapshot<T>>>,
}
impl<T> Default for Pages<T> {
    fn default() -> Self {
        Self {
            seq: AtomicU64::new(1),
            views: Mutex::default(),
        }
    }
}
pub type Rows<T> = (Vec<T>, Option<Cursor>, Summary);
impl<T: Clone> Pages<T> {
    pub fn first(&self, path: &str, revision: u64, rows: Vec<T>, summary: Summary) -> Rows<T> {
        if rows.len() <= PAGE {
            return (rows, None, summary);
        }
        let id = self.seq.fetch_add(1, Ordering::Relaxed);
        let head = rows[..PAGE].to_vec();
        let mut views = self.views.lock().unwrap();
        if views.len() >= 2 {
            views.pop_front();
        }
        views.push_back(Snapshot {
            id,
            revision,
            path: path.into(),
            rows,
            summary,
        });
        (
            head,
            Some(Cursor {
                snapshot: id,
                revision,
                offset: PAGE,
            }),
            summary,
        )
    }
    pub fn next(&self, path: &str, cursor: Cursor) -> Result<Rows<T>, String> {
        let views = self.views.lock().unwrap();
        let v = views
            .iter()
            .find(|v| {
                v.id == cursor.snapshot
                    && v.path == path
                    && v.revision == cursor.revision
                    && cursor.offset < v.rows.len()
            })
            .ok_or("expired directory snapshot")?;
        let end = cursor.offset.saturating_add(PAGE).min(v.rows.len());
        let next = (end < v.rows.len()).then_some(Cursor {
            offset: end,
            ..cursor
        });
        Ok((v.rows[cursor.offset..end].to_vec(), next, v.summary))
    }
}
#[derive(Default)]
pub struct DirectoryPages {
    pub explorer: Pages<DirEntryDto>,
    pub drill: Pages<NodeInfo>,
    pub files: Pages<NodeInfo>,
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stable_hundred_thousand_with_concurrent_insert_and_delete() {
        let pages = Pages::default();
        let rows = (0..100000)
            .map(|i| DirEntryDto {
                inode: 0,
                known: true,
                name: i.to_string(),
                path: format!("/fixture/{i}"),
                is_dir: false,
                size: 4096,
                size_verified: true,
                special: false,
                modified_ms: Some(42),
                quality: sift_core::SizeQuality::Exact,
            })
            .collect::<Vec<_>>();
        let summary = Summary::entries(&rows);
        let (head, mut cursor, _) = pages.first("/fixture", 1, rows, summary);
        assert_eq!(summary.bytes, 409600000);
        assert_eq!(head.len(), PAGE);
        assert!(pages.next("/other", cursor.unwrap()).is_err());
        let mut replacement = head.clone();
        replacement.remove(0);
        for i in 0..2 {
            let mut r = head[0].clone();
            r.path = format!("/fixture/new-{i}");
            replacement.push(r);
        }
        let mut peak = 0;
        let mut count = head.len();
        std::thread::scope(|scope| {
            let refresh =
                scope.spawn(|| pages.first("/fixture", 2, replacement, Summary::default()));
            while let Some(c) = cursor {
                let (rows, next, s) = pages.next("/fixture", c).unwrap();
                let bytes=serde_json::to_vec(&serde_json::json!({"entries":rows,"path":"/fixture","pending":false,"cursor":next,"summary":s})).unwrap().len();
                peak = peak.max(bytes);
                for row in rows {
                    assert_eq!(row.name, count.to_string());
                    count += 1;
                }
                cursor = next;
            }
            assert_eq!(refresh.join().unwrap().0[0].name, "1");
        });
        assert_eq!(count, 100000);
        println!("page payload max {peak} B");
    }
}
