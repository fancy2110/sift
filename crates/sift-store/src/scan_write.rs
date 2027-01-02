//! One WAL writer per ordinary scan. The read connection continues serving the
//! previous generation until COMMIT. Dropping a cancelled or failed writer
//! rolls back the generation, including all EOF edge differences.
use super::{now_ms, FolderIndex, HashMap, HashSet, Ordering};
use rusqlite::{params, Connection, Result};
use sift_core::DirectorySummary;
use std::{path::Path, time::Instant};

#[derive(Default, Debug, serde::Serialize)]
pub struct ScanMetrics {
    pub directories: u64,
    pub selects: u64,
    pub select_ns: u64,
    pub writes: u64,
    pub write_ns: u64,
    pub commits: u64,
    pub commit_ns: u64,
    pub recompute_ns: u64,
    // No LRU reads or pending-buffer flushes in this writer.
    pub lru_misses: u64,
    pub flushes: u64,
}

#[derive(Default)]
struct Page {
    direct: u64,
    signature: u64,
    more: bool,
    node_id: Option<i64>,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct Packed {
    names: String,
    rows: Vec<(u32, bool, u64, u64, i64)>,
}
impl Packed {
    pub(super) fn expand(&self, parent: &str) -> Vec<super::FolderEntry> {
        let mut start = 0;
        let prefix = parent.trim_end_matches('/');
        self.rows
            .iter()
            .map(|&(end, is_dir, inode, size, mtime)| {
                let name = &self.names[start..end as usize];
                start = end as usize;
                let mut path = String::with_capacity(prefix.len() + 1 + name.len());
                path.push_str(prefix);
                path.push('/');
                path.push_str(name);
                super::FolderEntry {
                    path,
                    name: name.into(),
                    is_dir,
                    inode,
                    size,
                    modified_ms: Some(mtime),
                }
            })
            .collect()
    }
}

// Reserve space separately for root and focus, even on large scans.
// Budget counts payload and path overhead. The directory cap also bounds
// map overhead. Never publish a prefix when later pages exceed the budget.
#[derive(Default)]
struct Warm {
    focus: String,
    bytes: usize,
    listings: HashMap<String, Packed>,
}
impl Warm {
    fn page(&mut self, dir: &DirectorySummary, continuation: bool, root: &str) {
        let p = &dir.path;
        let priority = p == root || p == &self.focus;
        if continuation && !self.listings.contains_key(p) {
            return;
        }
        // If this directory is listed twice, drop its previous image even
        // when we cannot admit the new image.
        if !continuation && (self.listings.len() >= 512 || self.bytes >= 3 << 20) {
            self.listings.remove(p);
            if !priority || self.listings.len() >= 513 {
                return;
            }
        }
        let names = dir.entries.iter().map(|e| e.name.len()).sum::<usize>();
        let cost = dir.entries.len() * std::mem::size_of::<(u32, bool, u64, u64, i64)>()
            + names
            + 2 * p.len()
            + 256;
        if self.bytes + cost > if priority { 5 << 20 } else { 3 << 20 } {
            self.listings.remove(p);
            return;
        }
        self.bytes += cost;
        if !continuation {
            self.listings.insert(p.clone(), Packed::default());
        }
        let rows = self.listings.get_mut(p).unwrap();
        rows.names.reserve_exact(names);
        rows.rows.reserve_exact(dir.entries.len());
        for e in &dir.entries {
            rows.names.push_str(&e.name);
            rows.rows.push((
                rows.names.len() as u32,
                e.is_dir,
                e.inode,
                e.size.contribution(cfg!(unix)),
                e.mtime_ms,
            ));
        }
    }
}

pub struct ScanWrite<'a> {
    // One scan walks a single root. A rejected root never sends a listing.
    root: Option<String>,
    warm: Warm,
    index: &'a FolderIndex,
    conn: Connection,
    parents: HashSet<String>,
    live: HashSet<String>,
    pending: HashMap<String, Page>,
    metrics: ScanMetrics,
    failed: bool,
    now: i64,
}

impl FolderIndex {
    pub fn begin_scan(&self) -> Result<Option<ScanWrite<'_>>> {
        // The spill thread can still be waiting for its gate after the handle
        // is published. Starting a second writer then could race its CLEAR.
        if self.spill.draining.load(Ordering::Acquire) {
            let lock = self.spill.gate.lock().unwrap();
            drop(
                self.spill
                    .drained
                    .wait_while(lock, |_| self.spill.draining.load(Ordering::Acquire))
                    .unwrap(),
            );
        }
        let Some(db) = self.db() else {
            return Ok(None);
        };
        if !self.is_spilled() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let Some(path) = db.path.as_ref() else {
            return Ok(None);
        };
        // Acknowledge a failed *previous* batch. Start this one only after a
        // successful fresh barrier so a poison flag cannot cross generations.
        if !self.commit_revision() && !self.commit_revision() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        // Stop a background maintenance VACUUM before taking the write lock.
        db.preempt_maintenance();
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA synchronous=NORMAL;PRAGMA cache_size=-1024;PRAGMA temp_store=FILE;
            PRAGMA journal_size_limit=67108864;
            BEGIN IMMEDIATE; CREATE TEMP TABLE seen(parent TEXT,child TEXT,PRIMARY KEY(parent,child)) WITHOUT ROWID;")?;
        let start = Instant::now();
        let keys = |sql: &str| -> Result<HashSet<String>> {
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect()
        };
        // Indexed parent projection proves the absence of old edges for
        // leaves. Only actual parents need to fetch their previous set.
        let parents = keys(
            "SELECT p.path FROM nodes p
             JOIN (SELECT DISTINCT parent_id FROM entries WHERE parent_id IS NOT NULL) x
               ON x.parent_id = p.id
             UNION ALL
             SELECT DISTINCT parent_path FROM entries WHERE parent_path IS NOT NULL",
        )?;
        let live = keys("SELECT path FROM live")?;
        let metrics = ScanMetrics {
            selects: 2,
            select_ns: start.elapsed().as_nanos() as u64,
            ..Default::default()
        };
        Ok(Some(ScanWrite {
            root: None,
            warm: Warm::default(),
            index: self,
            conn,
            parents,
            live,
            pending: HashMap::new(),
            metrics,
            failed: false,
            now: now_ms(),
        }))
    }
}

impl ScanWrite<'_> {
    pub fn set_focus(&mut self, path: &Path) {
        self.warm.focus = path.to_string_lossy().into_owned();
    }
    pub fn listed(&mut self, dir: &DirectorySummary) -> Result<()> {
        if self.failed {
            return Err(rusqlite::Error::InvalidQuery);
        }
        self.failed = true;
        let start = Instant::now();
        let path = &dir.path;
        let page = self.pending.entry(path.clone()).or_default();
        let root = self.root.get_or_insert_with(|| path.clone());
        self.warm.page(dir, page.more, root);
        let streamed = page.more || dir.more;
        // Only the scan root lacks a parent listing to announce it. Avoid
        // an extra point read for leaves and reuse the id across pages.
        if !page.more {
            self.metrics.directories += 1;
            if self.metrics.directories == 1 {
                let parent = Path::new(path).parent().and_then(Path::to_str);
                self.conn
                    .prepare_cached(
                        "INSERT INTO entries(path,parent_id,parent_path,is_dir)
                     SELECT ?1,id,CASE WHEN id IS NULL THEN ?2 END,1
                     FROM (SELECT (SELECT id FROM nodes WHERE path=?2) AS id) WHERE 1
                     ON CONFLICT(path) DO UPDATE SET parent_id=excluded.parent_id,
                       parent_path=excluded.parent_path,is_dir=1 WHERE entries.is_dir IS NULL",
                    )?
                    .execute(params![path, parent])?;
                self.metrics.writes += 1;
            }
            if self.live.remove(path) {
                self.conn
                    .prepare_cached("DELETE FROM live WHERE path=?1")?
                    .execute([path])?;
                self.metrics.writes += 1;
            }
        }
        let mut read_ns = 0;
        if page.node_id.is_none() && (dir.dir_count != 0 || self.parents.contains(path)) {
            let t = Instant::now();
            page.node_id = crate::folder_db::node_id(&self.conn, path)?;
            if page.node_id.is_none() {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            read_ns = t.elapsed().as_nanos() as u64;
            self.metrics.selects += 1;
            self.metrics.select_ns += read_ns;
        }
        let path_id = page.node_id;
        page.signature ^= dir.signature;
        page.more = dir.more;
        let mut dirs = HashSet::new();
        if dir.dir_count != 0 {
            let mut insert = self.conn.prepare_cached(
                "INSERT INTO entries(path,parent_id,parent_path,is_dir) VALUES(?1,?2,NULL,1)
                 ON CONFLICT(path) DO UPDATE SET parent_id=excluded.parent_id,is_dir=1
                 WHERE entries.is_dir IS NULL",
            )?;

            for e in &dir.entries {
                if e.name.is_empty()
                    || e.name == "."
                    || e.name == ".."
                    || e.name.contains(std::path::MAIN_SEPARATOR)
                {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                if e.is_dir {
                    let child = Path::new(path).join(&e.name);
                    let child = child.to_str().ok_or(rusqlite::Error::InvalidQuery)?;
                    // A size-only job has no per-path measurements. Drop any
                    // older subtree (e.g. from a narrower scan) before keeping
                    // just this edge. Its aggregate is in the measured parent.
                    if e.untracked {
                        crate::folder_db::delete_subtree(&self.conn, child)?;
                    }
                    insert.execute(params![child, path_id])?;
                    self.metrics.writes += 1;
                    if streamed {
                        self.conn
                            .prepare_cached("INSERT OR IGNORE INTO seen VALUES(?1,?2)")?
                            .execute(params![path, child])?;
                        self.metrics.writes += 1;
                    } else if self.parents.contains(path) {
                        dirs.insert(child.to_owned());
                    }
                } else {
                    page.direct = page.direct.saturating_add(e.size.contribution(cfg!(unix)));
                }
            }
        } else {
            for e in &dir.entries {
                page.direct = page.direct.saturating_add(e.size.contribution(cfg!(unix)));
            }
        }
        if !dir.more && self.parents.remove(path) {
            let t = Instant::now();
            let sql = if streamed {
                "SELECT path FROM nodes WHERE (parent_id=?1 OR parent_path=?2)\n\
                 AND path NOT IN (SELECT child FROM seen WHERE parent=?2)"
            } else {
                "SELECT path FROM nodes WHERE parent_id=?1 OR parent_path=?2"
            };
            let mut stmt = self.conn.prepare_cached(sql)?;
            let gone = stmt
                .query_map(params![path_id, path], |r| r.get::<_, String>(0))?
                .filter(|p| !p.as_ref().is_ok_and(|p| dirs.contains(p)))
                .collect::<Result<Vec<_>>>()?;
            let elapsed = t.elapsed().as_nanos() as u64;
            read_ns += elapsed;
            self.metrics.selects += 1;
            self.metrics.select_ns += elapsed;
            for child in gone {
                for removed in crate::folder_db::delete_subtree(&self.conn, &child)? {
                    self.warm.listings.remove(&removed);
                }
            }
        }
        self.metrics.write_ns += start.elapsed().as_nanos() as u64 - read_ns;
        self.failed = false;
        Ok(())
    }
    pub fn sized(&mut self, path: &str, size: u64, exact: bool) -> Result<()> {
        if self.failed {
            return Err(rusqlite::Error::InvalidQuery);
        }
        self.failed = true;
        let start = Instant::now();
        self.root.get_or_insert_with(|| path.to_owned());
        if let Some(page) = self.pending.remove(path) {
            if page.more {
                return Err(rusqlite::Error::InvalidQuery);
            }
            self.conn.prepare_cached("INSERT INTO entries(path,size,exact,verified,at_ms,direct_files,signature)
             VALUES(?1,?2,?3,?3,?4,?5,?6) ON CONFLICT(path) DO UPDATE SET size=excluded.size,exact=excluded.exact,verified=excluded.verified,at_ms=excluded.at_ms,direct_files=excluded.direct_files,signature=excluded.signature")?
             .execute(params![path,size,exact,self.now,page.direct,exact.then_some(page.signature as i64)])?;
        } else {
            self.conn.prepare_cached("INSERT INTO entries(path,size,exact,verified,at_ms,direct_files) VALUES(?1,?2,?3,?3,?4,0) ON CONFLICT(path) DO UPDATE SET size=excluded.size,exact=excluded.exact,verified=excluded.verified,at_ms=excluded.at_ms,signature=NULL")?.execute(params![path,size,exact,self.now])?;
        }
        self.metrics.writes += 1;
        self.metrics.write_ns += start.elapsed().as_nanos() as u64;
        self.failed = false;
        Ok(())
    }
    pub fn reject(&mut self, path: &str) -> Result<()> {
        if self.failed {
            return Err(rusqlite::Error::InvalidQuery);
        }
        self.failed = true;
        self.root.get_or_insert_with(|| path.to_owned());
        self.warm.listings.remove(path);
        if self.pending.remove(path).is_some_and(|p| p.more) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        crate::folder_db::forget_size(&self.conn, path)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO live(path,revision,at_ms,rejected) VALUES(?1,?2,?3,1)",
            params![path, self.index.revision() + 1, self.now],
        )?;
        self.failed = false;
        Ok(())
    }
    /// Commit a completed engine scan against its requested root. An unreadable
    /// root may produce no listing, so do not depend on a key-to-path mapping
    /// from listing events to revoke the previous measurement.
    pub fn finish_for_root(mut self, root: &str) -> Result<ScanMetrics> {
        match self.root.as_deref() {
            None => self.reject(root)?,
            Some(observed) if observed != root => return Err(rusqlite::Error::InvalidQuery),
            Some(_) => {}
        }
        self.finish_with_root(Some(root.to_owned()))
    }

    pub fn finish(self) -> Result<ScanMetrics> {
        let root = self.root.clone();
        self.finish_with_root(root)
    }

    fn finish_with_root(mut self, scope_root: Option<String>) -> Result<ScanMetrics> {
        if self.failed || !self.pending.is_empty() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let t = Instant::now();
        // In-scope measurements already include direct files, deduplicated
        // links and untracked branches. Child rows alone cannot rebuild them.
        if let Some(root) = &self.root {
            crate::folder_db::refresh_scan_ancestors(&self.conn, Path::new(root))?;
        }
        self.metrics.recompute_ns = t.elapsed().as_nanos() as u64;
        // Record the completed scope so maintenance can prune rows left by a
        // previous root and infer stale rows. Rejected entries under this root
        // that this scan did not re-report are leftovers from older sessions;
        // they must not keep blocking cleanup forever.
        if let Some(root) = &scope_root {
            self.conn.execute(
                "INSERT INTO meta(key,value) VALUES('root',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [root],
            )?;
            self.conn.execute(
                "INSERT INTO meta(key,value) VALUES('scan_at',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [self.now.to_string()],
            )?;
            let normalized_root = crate::folder_db::normalize_scope_path(root);
            let scope_prefix = crate::folder_db::scope_path_prefix(root);
            let scope_params = vec![
                rusqlite::types::Value::Integer(self.now),
                rusqlite::types::Value::Text(normalized_root),
                rusqlite::types::Value::Integer(scope_prefix.chars().count() as i64),
                rusqlite::types::Value::Text(scope_prefix),
            ];
            let scope = if cfg!(windows) {
                "replace(path,'/','\\')=?2 OR substr(replace(path,'/','\\'),1,?3)=?4"
            } else {
                "path=?2 OR substr(path,1,?3)=?4"
            };
            self.conn.execute(
                &format!("DELETE FROM live WHERE rejected=1 AND at_ms < ?1 AND ({scope})"),
                rusqlite::params_from_iter(scope_params),
            )?;
        }
        let idx = self.index;
        let _view = idx.visibility.write().unwrap();
        let _gate = idx.spill.gate.lock().unwrap();
        let rev = idx
            .revision()
            .max(idx.size_revision.load(Ordering::Acquire))
            + 1;
        self.conn.execute(
            "INSERT OR REPLACE INTO meta(key,value) VALUES('revision',?1)",
            [rev.to_string()],
        )?;
        let t = Instant::now();
        self.conn.execute_batch("COMMIT")?;
        self.metrics.commits = 1;
        self.metrics.commit_ns = t.elapsed().as_nanos() as u64;
        // Best effort: a long scan commits a large WAL; truncate it now when
        // no other connection is holding the write lock. The idle worker
        // maintenance retries if this returns busy.
        let _ = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        idx.evict_scan_cache();
        for (path, rows) in self.warm.listings {
            idx.cache_listing(
                &path,
                &path,
                super::ListingRows::Scan(std::sync::Arc::new(rows)),
                self.now,
            );
        }
        idx.has_live.store(true, Ordering::Release);
        idx.live.store(rev, Ordering::Release);
        idx.revision.store(rev, Ordering::Release);
        idx.size_revision.store(rev, Ordering::Release);
        {
            let mut denied = idx.rejected.lock().unwrap();
            *denied = idx.db().unwrap().rejected();
            idx.rejected_generation.fetch_add(1, Ordering::AcqRel);
        }
        Ok(self.metrics)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder_db::FolderDb;
    use sift_core::{ByteSize, NodeKey};
    fn open(path: &Path) -> FolderIndex {
        let i = FolderIndex::default();
        i.enable_spilled(FolderDb::open(path).unwrap());
        i
    }
    fn listing(path: &str) -> DirectorySummary {
        DirectorySummary::new(
            NodeKey::from_path(Path::new(path)),
            path,
            ByteSize::ZERO,
            0,
            0,
            vec![],
        )
    }

    #[cfg(windows)]
    fn assert_first_maintenance_keeps_scan_scope(root: &str) {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("db");
        let index = open(&db);
        assert!(index.commit_revision());

        let child = Path::new(root).join("kept").to_string_lossy().into_owned();
        let expired_child = Path::new(root)
            .join("expired")
            .to_string_lossy()
            .into_owned();
        let denied = Path::new(root).join("denied").to_string_lossy().into_owned();
        let stale = Path::new(root).join("stale").to_string_lossy().into_owned();
        let mixed_child = Path::new(root)
            .join("locked")
            .to_string_lossy()
            .into_owned();
        let mixed_parent = if root.contains('\\') {
            root.replace('\\', "/")
        } else {
            root.replace('/', "\\")
        };
        let orphan = Path::new(root).join("orphan").to_string_lossy().into_owned();
        let orphan_parent_alias = if orphan.contains('\\') {
            orphan.replace('\\', "/")
        } else {
            orphan.replace('/', "\\")
        };
        let missing_parent = Path::new(root)
            .join("missing-parent")
            .to_string_lossy()
            .into_owned();
        let orphan_child = Path::new(&orphan)
            .join("child")
            .to_string_lossy()
            .into_owned();
        // Same textual prefix, but no separator boundary after the root.
        let outside = format!("{root}marine");
        let parent = Path::new(root)
            .parent()
            .and_then(Path::to_str)
            .unwrap()
            .to_owned();

        {
            let c = Connection::open(&db).unwrap();
            c.execute(
                "INSERT INTO entries(path,parent_path,is_dir,size,exact,verified,at_ms,direct_files)
                 VALUES (?1,?2,1,5,1,1,1,0), (?3,?4,1,7,1,1,1,0),
                        (?5,?6,1,3,1,1,1,0), (?7,NULL,1,11,1,1,1,0)",
                rusqlite::params![
                    expired_child,
                    root,
                    orphan,
                    missing_parent,
                    orphan_child,
                    orphan_parent_alias,
                    outside,
                ],
            )
            .unwrap();
            c.execute(
                "INSERT INTO live(path,revision,listing,at_ms,rejected) VALUES
                 (?1,1,NULL,1,0), (?2,1,NULL,1,0), (?3,1,NULL,1,1), (?4,1,NULL,9223372036854775807,1)",
                rusqlite::params![expired_child, stale, outside, orphan],
            )
            .unwrap();
        }

        let mut root_listing = listing(root);
        root_listing.dir_count = 2;
        root_listing.entries.push(sift_core::DirectoryEntry::new(
            root_listing.key,
            "kept",
            true,
            ByteSize::ZERO,
            0,
            true,
            false,
        ));
        root_listing.entries.push(sift_core::DirectoryEntry::new(
            root_listing.key,
            "expired",
            true,
            ByteSize::ZERO,
            0,
            true,
            false,
        ));
        let mut writer = index.begin_scan().unwrap().unwrap();
        writer.listed(&root_listing).unwrap();
        writer.sized(root, 100, true).unwrap();
        writer.listed(&listing(&child)).unwrap();
        writer.sized(&child, 40, true).unwrap();
        writer.reject(&denied).unwrap();
        writer.finish_for_root(root).unwrap();

        // Keep a valid legacy parent_path edge whose spelling differs from
        // the root written by this scan. Both strings are the same Windows
        // path, just as when a previous scan mixed Path::join and packed keys.
        let mixed_live = crate::folder_db::normalize_scope_path(&mixed_child);
        let c = Connection::open(&db).unwrap();
        c.execute(
            "INSERT INTO entries(path,parent_path,is_dir,size,exact,verified,at_ms,direct_files)
             VALUES (?1,?2,1,23,1,1,1,0)",
            rusqlite::params![mixed_child, mixed_parent],
        )
        .unwrap();
        c.execute(
            "INSERT INTO live(path,revision,listing,at_ms,rejected) VALUES (?1,1,NULL,?2,0)",
            rusqlite::params![mixed_live, now_ms()],
        )
        .unwrap();
        drop(c);

        let before = Connection::open(&db).unwrap();
        let edge: (Option<i64>, Option<String>) = before
            .query_row(
                "SELECT parent_id,parent_path FROM entries WHERE path=?1",
                [root],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(edge, (None, Some(parent)), "scan root has no indexed parent");
        let prune_version: i64 = before
            .query_row(
                "SELECT COUNT(*) FROM meta WHERE key='prune_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(prune_version, 0, "fixture must exercise first maintenance");
        drop(before);

        let first = index.maintain(false).expect("spilled index");
        assert!(first.prune_applied);
        assert!(
            index.node(root).is_some(),
            "scan root was pruned: {root:?}"
        );
        assert_eq!(index.size(root).size, Some(100), "root size was pruned");
        assert!(
            index.node(&child).is_some(),
            "scan child was pruned: {child:?}"
        );
        assert_eq!(index.size(&child).size, Some(40), "child size was pruned");
        assert!(
            index.node(&mixed_child).is_some(),
            "equivalent mixed-separator parent edge was treated as orphan"
        );
        assert_eq!(index.size(&mixed_child).size, Some(23));

        let c = Connection::open(&db).unwrap();
        let rejected = |path: &str| -> i64 {
            c.query_row(
                "SELECT COUNT(*) FROM live WHERE path=?1 AND rejected=1",
                [path],
                |row| row.get(0),
            )
            .unwrap()
        };
        let live = |path: &str| -> i64 {
            c.query_row("SELECT COUNT(*) FROM live WHERE path=?1", [path], |row| {
                row.get(0)
            })
            .unwrap()
        };
        assert_eq!(rejected(&denied), 1, "current rejected path was pruned");
        assert_eq!(
            live(&mixed_live),
            1,
            "equivalent live listing was treated as dangling"
        );
        assert_eq!(live(&stale), 0, "expired in-scope listing must clear");
        assert_eq!(rejected(&outside), 0, "same-prefix out-of-scope row must clear");
        assert_eq!(rejected(&orphan), 0, "orphan rejection must clear");
        assert_eq!(live(&expired_child), 0, "expired listing must clear");
        assert!(
            index.node(&expired_child).is_some(),
            "live expiry keeps node data"
        );
        assert!(index.node(&orphan).is_none(), "genuine orphan must clear");
        assert!(
            index.node(&orphan_child).is_none(),
            "orphan descendants must clear"
        );
        assert_eq!(index.size(&orphan).size, None, "orphan size must clear");
        assert_eq!(
            index.size(&orphan_child).size,
            None,
            "orphan descendant size must clear"
        );
        assert!(index.node(&outside).is_none(), "same-prefix sibling must clear");
        assert_eq!(index.size(&outside).size, None, "outside size must clear");

        let second = index.maintain(false).expect("second maintenance");
        assert!(second.prune_applied);
        assert_eq!(
            (second.pruned_nodes, second.pruned_sizes, second.pruned_live),
            (0, 0, 0),
            "first-maintenance cleanup must be idempotent"
        );
    }

    #[test]
    #[cfg(windows)]
    fn first_maintenance_preserves_non_native_root_with_unindexed_parent() {
        assert_first_maintenance_keeps_scan_scope("/a");
    }

    #[test]
    #[cfg(windows)]
    fn first_maintenance_preserves_native_root_with_unindexed_parent() {
        assert_first_maintenance_keeps_scan_scope(r"C:\dir\sub");
    }

    #[test]
    #[cfg(windows)]
    fn first_maintenance_preserves_forward_slash_root_with_unindexed_parent() {
        assert_first_maintenance_keeps_scan_scope("C:/dir/sub");
    }

    #[test]
    #[cfg(windows)]
    fn first_maintenance_preserves_mixed_slash_root_with_unindexed_parent() {
        assert_first_maintenance_keeps_scan_scope(r"C:\dir/sub");
    }

    #[test]
    #[cfg(windows)]
    fn first_maintenance_preserves_reachable_aliases_after_trailing_root_switch() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("db");
        let index = open(&db);
        assert!(index.commit_revision());

        let old_root = "C:/dir/sub/current";
        let root = r"C:\dir\sub\";
        let current = Path::new(root)
            .join("current")
            .to_string_lossy()
            .into_owned();

        let mut first_scan = index.begin_scan().unwrap().unwrap();
        first_scan.listed(&listing(old_root)).unwrap();
        first_scan.sized(old_root, 71, true).unwrap();
        first_scan.finish_for_root(old_root).unwrap();

        let mut root_listing = listing(root);
        root_listing.dir_count = 1;
        root_listing.entries.push(sift_core::DirectoryEntry::new(
            root_listing.key,
            "current",
            true,
            ByteSize::ZERO,
            0,
            true,
            false,
        ));
        let mut second_scan = index.begin_scan().unwrap().unwrap();
        second_scan.listed(&root_listing).unwrap();
        second_scan.sized(root, 93, true).unwrap();
        second_scan.reject(&current).unwrap();
        second_scan.finish_for_root(root).unwrap();

        let before = Connection::open(&db).unwrap();
        let aliases: i64 = before
            .query_row(
                "SELECT COUNT(*) FROM entries WHERE path IN (?1,?2)",
                rusqlite::params![old_root, current],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(aliases, 2, "both scan spellings exist before maintenance");
        let rejected_before: i64 = before
            .query_row(
                "SELECT COUNT(*) FROM live WHERE path=?1 AND rejected=1",
                [&current],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rejected_before, 1, "second scan recorded current rejection");
        let prune_version: i64 = before
            .query_row(
                "SELECT COUNT(*) FROM meta WHERE key='prune_version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(prune_version, 0, "fixture must exercise first maintenance");
        drop(before);

        let first_maintenance = index.maintain(false).expect("first maintenance");
        assert!(first_maintenance.prune_applied);
        assert_eq!(
            (
                first_maintenance.pruned_nodes,
                first_maintenance.pruned_sizes,
                first_maintenance.pruned_live,
            ),
            (0, 0, 0),
            "reachable aliases and their current rejection are not cleanup rows"
        );
        assert!(index.node(root).is_some(), "trailing-separator root was pruned");
        assert!(index.node(old_root).is_some(), "reachable old alias was pruned");
        assert!(index.node(&current).is_some(), "new current node was pruned");
        assert_eq!(index.size(old_root).size, Some(71), "old alias size was pruned");

        let after = Connection::open(&db).unwrap();
        let rejected_after: i64 = after
            .query_row(
                "SELECT COUNT(*) FROM live WHERE path=?1 AND rejected=1",
                [&current],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rejected_after, 1, "current rejection was pruned");
        drop(after);

        drop(index);
        let reopened = open(&db);
        assert!(reopened.node(root).is_some(), "root did not survive reopen");
        assert!(reopened.node(old_root).is_some(), "old alias did not survive reopen");
        assert!(reopened.node(&current).is_some(), "current did not survive reopen");
        assert_eq!(reopened.size(old_root).size, Some(71));
        let second_maintenance = reopened.maintain(false).expect("maintenance after reopen");
        assert!(second_maintenance.prune_applied);
        assert_eq!(
            (
                second_maintenance.pruned_nodes,
                second_maintenance.pruned_sizes,
                second_maintenance.pruned_live,
            ),
            (0, 0, 0),
            "maintenance after reopen must be idempotent"
        );
        let reopened_db = Connection::open(&db).unwrap();
        let rejected_after_reopen: i64 = reopened_db
            .query_row(
                "SELECT COUNT(*) FROM live WHERE path=?1 AND rejected=1",
                [&current],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rejected_after_reopen, 1, "current rejection survived reopen");
    }

    #[test]
    fn bounded_priority_and_no_prefix_on_overflow() {
        let mut warm = Warm::default();
        for i in 0..600 {
            warm.page(&listing(&format!("/d{i}")), false, "/d0");
        }
        assert_eq!(warm.listings.len(), 512);
        warm.focus = "/focus".into();
        warm.page(&listing("/focus"), false, "/d0");
        assert!(warm.listings.contains_key("/focus"));
        assert!(warm.listings.contains_key("/d0"));
        warm.bytes = 5 << 20;
        warm.page(&listing("/focus"), true, "/d0");
        assert!(!warm.listings.contains_key("/focus"));
    }

    #[test]
    fn warm_pages_publish_only_on_commit_and_yield_to_live() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("db");
        let i = open(&path);
        let p = "/test";
        let mut d = listing(p);
        d.entries.push(sift_core::DirectoryEntry::new(
            d.key,
            "a",
            false,
            ByteSize::ZERO,
            42,
            false,
            false,
        ));
        d.entries[0].inode = u64::MAX;
        d.more = true;
        let mut w = i.begin_scan().unwrap().unwrap();
        w.listed(&d).unwrap();
        assert!(i.list(p).entries.is_empty());
        d.entries[0].name = "b".into();
        d.more = false;
        w.listed(&d).unwrap();
        w.sized(p, 0, true).unwrap();
        w.finish().unwrap();
        let rows = i.list(p).entries;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].path, "/test/b");
        assert_eq!(rows[0].inode, u64::MAX);
        let mut w = i.begin_scan().unwrap().unwrap();
        w.listed(&d).unwrap();
        drop(w);
        assert_eq!(i.list(p).entries, rows);
        i.reconcile_live(i.live_revision(), vec![(p.into(), vec![])], &[])
            .unwrap();
        assert!(i.list(p).entries.is_empty());
        assert!(i.size(p).verified);
        assert!(open(&path).size(p).verified);
    }
    #[test]
    fn spill_gate_precedes_generation() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("db");
        let i = FolderIndex::default();
        let lock = i.spill.gate.lock().unwrap();
        i.spill(&path).unwrap();
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            let i = &i;
            let h = scope.spawn(move || {
                tx.send(()).unwrap();
                let mut w = i.begin_scan().unwrap().unwrap();
                w.listed(&listing("/test")).unwrap();
                w.sized("/test", 42, true).unwrap();
                w.finish().unwrap();
            });
            rx.recv().unwrap();
            drop(lock);
            h.join().unwrap();
        });
        assert_eq!(i.size("/test").size, Some(42));
        assert_eq!(open(&path).size("/test").size, Some(42));
    }
    #[test]
    fn single_last_page_commit_and_recovery() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("db");
        let i = open(&path);
        let c = Connection::open(&path).unwrap();
        let p = "/test/a";
        c.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON entries WHEN new.size IS NOT NULL AND new.path='/test/a' BEGIN SELECT RAISE(ABORT,'injected'); END;").unwrap();
        for paged in [false, true] {
            let mut w = i.begin_scan().unwrap().unwrap();
            let mut d = listing(p);
            if paged {
                d.more = true;
                w.listed(&d).unwrap();
                d.more = false;
            }
            w.listed(&d).unwrap();
            assert!(w.sized(p, 4096, true).is_err());
            assert!(w.finish().is_err());
            assert_eq!(i.size(p).size, None);
            assert_eq!(open(&path).size(p).size, None);
        }
        i.apply(p, p, Vec::new());
        i.apply_measured_size(p, 4096, true);
        assert!(i.finish_scan().is_err());
        assert!(!i.size(p).verified);
        c.execute_batch("DROP TRIGGER fail").unwrap();
        let save = |bytes| {
            let mut w = i.begin_scan()?.unwrap();
            w.listed(&listing(p))?;
            w.sized(p, bytes, true)?;
            w.finish()
        };
        save(4096).unwrap();
        c.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON meta WHEN new.key='revision' BEGIN SELECT RAISE(ABORT,'commit'); END;").unwrap();
        assert!(save(8192).is_err());
        assert_eq!(i.size(p).size, Some(4096));
        assert_eq!(open(&path).size(p).size, Some(4096));
        c.execute_batch("DROP TRIGGER fail").unwrap();
        save(8192).unwrap();
        assert_eq!(open(&path).size(p).size, Some(8192));
        // Deferred FK fails at COMMIT itself, after every write succeeded.
        let w = i.begin_scan().unwrap().unwrap();
        w.conn.execute_batch("CREATE TEMP TABLE required(id INTEGER PRIMARY KEY);CREATE TEMP TABLE dep(ref INTEGER REFERENCES required(id) DEFERRABLE INITIALLY DEFERRED);INSERT INTO dep VALUES(1);").unwrap();
        assert!(w.finish().is_err());
        assert_eq!(open(&path).size(p).size, Some(8192));
        let memory = FolderIndex::default();
        memory.apply(p, p, vec![]);
        assert!(memory.snapshot_to(&path.join("not-a-directory")).is_err());
        assert!(memory.snapshot_dirty());
        assert!(memory.snapshot_to(&t.path().join("good.gz")).unwrap());
    }
    #[test]
    #[cfg(unix)]
    fn partial_scan_cannot_regain_proof_from_a_child_live_update() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("db");
        let index = open(&db);
        let mut root = listing("/");
        root.dir_count = 1;
        root.signature = 123;
        root.entries.push(sift_core::DirectoryEntry::new(
            NodeKey::from_path(Path::new("/a")),
            "a",
            true,
            ByteSize::ZERO,
            0,
            true,
            false,
        ));
        let scan = |exact| {
            let mut w = index.begin_scan().unwrap().unwrap();
            w.listed(&root).unwrap();
            w.listed(&listing("/a")).unwrap();
            w.sized("/a", 4096, true).unwrap();
            w.sized("/", 4096, exact).unwrap();
            w.finish().unwrap();
        };
        scan(true);
        assert_eq!(index.signature("/"), Some((123, 0)));
        scan(false);
        assert_eq!(index.signature("/"), None);
        let sql = Connection::open(&db).unwrap();
        let signature_cleared = || {
            sql.query_row(
                "SELECT signature IS NULL FROM sizes WHERE path='/'",
                [],
                |r| r.get::<_, bool>(0),
            )
            .unwrap()
        };
        assert!(signature_cleared());
        let child_event = || {
            index
                .reconcile_live(index.live_revision(), vec![("/a".into(), vec![])], &[])
                .unwrap();
            assert!(index.size("/a").verified);
            let after = index.size("/");
            assert_eq!(after.size, Some(0));
            assert!(!after.exact && !after.verified);
            assert_eq!(after.quality, sift_core::SizeQuality::Partial);
        };
        assert!(!index.size("/").exact);
        child_event();
        assert_eq!(index.signature("/"), None);

        // A pre-fix database can contain a stale signature even if the
        // corresponding measurement was never verified.
        for exact in [false, true] {
            sql.execute(
                "UPDATE entries SET exact=?1,verified=0,signature=123 WHERE path='/'",
                [exact],
            )
            .unwrap();
            assert_eq!(index.signature("/"), None);
            child_event();
            assert!(signature_cleared());
        }
        scan(true);
        assert!(index.size("/").verified);
        // A measurement without a fresh listing cannot borrow its old signature.
        let mut w = index.begin_scan().unwrap().unwrap();
        w.sized("/", 0, false).unwrap();
        w.finish_for_root("/").unwrap();
        assert!(signature_cleared());
        child_event();
    }

    #[test]
    #[cfg(unix)]
    fn scoped_proof_is_atomic_persistent_and_not_revived_by_a_leaf_event() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("db");
        let i = open(&db);
        let mut w = i.begin_scan().unwrap().unwrap();
        for path in ["/", "/a", "/a/b"] {
            let mut page = listing(path);
            if path != "/a/b" {
                page.dir_count = 1;
                page.entries.push(sift_core::DirectoryEntry::new(
                    page.key,
                    if path == "/" { "a" } else { "b" },
                    true,
                    ByteSize::ZERO,
                    0,
                    true,
                    false,
                ));
            }
            w.listed(&page).unwrap();
        }
        for path in ["/a/b", "/a", "/"] {
            w.sized(path, 42, true).unwrap();
        }
        w.finish().unwrap();
        let sql = Connection::open(&db).unwrap();
        sql.execute_batch("CREATE TRIGGER fail BEFORE UPDATE OF size ON entries WHEN NEW.path='/' BEGIN SELECT RAISE(ABORT,'rollback'); END;").unwrap();
        let leaf = |size| {
            let mut w = i.begin_scan()?.unwrap();
            w.listed(&listing("/a/b"))?;
            w.sized("/a/b", size, true)?;
            w.finish()
        };
        assert!(leaf(7).is_err());
        assert_eq!(open(&db).size("/a/b").size, Some(42));
        assert!(i.size("/a").verified);
        sql.execute_batch("DROP TRIGGER fail").unwrap();
        // Even equal bytes cannot prove that the rest of the tree is current.
        leaf(42).unwrap();
        i.reconcile_live(i.live_revision(), vec![("/a/b".into(), vec![])], &[])
            .unwrap();
        let reopened = open(&db);
        for p in ["/a", "/"] {
            let view = reopened.size(p);
            assert!(!view.exact && !view.verified);
            assert_eq!(view.size, Some(0));
            assert_eq!(reopened.signature(p), None);
        }
        let mut w = i.begin_scan().unwrap().unwrap();
        w.reject("/a/b").unwrap();
        assert!(w.finish_for_root("/a").is_err());
        assert!(open(&db).size("/a/b").verified);
        let mut w = i.begin_scan().unwrap().unwrap();
        w.reject("/a/b").unwrap();
        w.finish_for_root("/a/b").unwrap();
        assert_eq!(i.size("/a/b").quality, sift_core::SizeQuality::Rejected);
        assert!(!i.size("/").exact);
    }

    #[test]
    fn interrupted_page_preserves_children_and_scoped_refresh_keeps_sibling() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("db");
        let i = open(&path);
        let root = "/test";
        // Match the separator `listed()` uses when joining child names, so the
        // same keys are checked on Windows and Unix.
        let a = Path::new(root).join("a").to_string_lossy().into_owned();
        let b = Path::new(root).join("b").to_string_lossy().into_owned();
        let mut w = i.begin_scan().unwrap().unwrap();
        let mut d = listing(root);
        d.dir_count = 2;
        for p in ["a", "b"] {
            d.entries.push(sift_core::DirectoryEntry::new(
                NodeKey::from_path(Path::new(p)),
                p,
                true,
                ByteSize::ZERO,
                0,
                true,
                false,
            ));
        }
        w.listed(&d).unwrap();
        for p in [&a, &b] {
            w.listed(&listing(p)).unwrap();
            w.sized(p, 4096, true).unwrap();
        }
        w.sized(root, 8192, true).unwrap();
        w.finish().unwrap();
        i.invalidate(&a);
        assert!(i.commit_revision());
        assert_eq!(i.size(&b).size, Some(4096));
        assert_eq!(open(&path).size(&b).size, Some(4096));
        let mut w = i.begin_scan().unwrap().unwrap();
        let mut page = listing(root);
        page.more = true;
        w.listed(&page).unwrap();
        assert!(w.finish().is_err());
        assert_eq!(open(&path).size(&b).size, Some(4096));
        let mut w = i.begin_scan().unwrap().unwrap();
        w.listed(&page).unwrap();
        page.more = false;
        w.listed(&page).unwrap();
        w.sized(root, 0, true).unwrap();
        w.finish().unwrap();
        assert_eq!(open(&path).size(&b).size, None);
    }

    #[test]
    fn finish_records_scope_and_drops_stale_rejected_rows() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("db");
        let index = open(&db);
        assert!(index.commit_revision());
        let root = if cfg!(windows) {
            r"C:\dir\a"
        } else {
            "/a"
        };
        let current = Path::new(root)
            .join("current")
            .to_string_lossy()
            .into_owned();
        let stale = if cfg!(windows) {
            "C:/dir/a/old"
        } else {
            "/a/old"
        };
        let native_separator_stale = if cfg!(windows) {
            "C:/dir/a\\sibling"
        } else {
            "/a\\sibling"
        };
        let outside = if cfg!(windows) {
            "C:/dir/other/old"
        } else {
            "/b/old"
        };
        {
            let c = Connection::open(&db).unwrap();
            c.execute(
                "INSERT INTO entries(path,size,exact,verified,at_ms,direct_files,signature)
                 VALUES(?1,30,1,1,1,10,123),(?2,20,1,1,1,20,456)",
                rusqlite::params![root, current],
            )
            .unwrap();
            c.execute(
                "INSERT INTO live(path,revision,listing,at_ms,rejected) VALUES
                 (?1,1,NULL,1,1), (?2,1,NULL,1,1), (?3,1,NULL,1,1)",
                rusqlite::params![stale, native_separator_stale, outside],
            )
            .unwrap();
        }
        let mut page = listing(root);
        page.dir_count = 1;
        page.entries.push(sift_core::DirectoryEntry::new(
            page.key,
            "current",
            true,
            ByteSize::ZERO,
            0,
            true,
            false,
        ));
        let mut w = index.begin_scan().unwrap().unwrap();
        w.listed(&page).unwrap();
        w.sized(root, 0, true).unwrap();
        w.reject(&current).unwrap();
        w.finish_for_root(root).unwrap();

        let c = Connection::open(&db).unwrap();
        let meta = |key: &str| -> Option<String> {
            c.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
                .ok()
        };
        assert_eq!(meta("root").as_deref(), Some(root));
        assert!(meta("scan_at").is_some());
        let rejected = |path: &str| -> i64 {
            c.query_row(
                "SELECT COUNT(*) FROM live WHERE path=?1 AND rejected=1",
                [path],
                |r| r.get(0),
            )
            .unwrap()
        };
        // Both paths had size-only rows before the scan. A new listing
        // creates the edge, and rejection clears every piece of size proof.
        assert_eq!(index.size(root).size, Some(0));
        assert_eq!(index.size(&current).size, None);
        assert_eq!(index.children(root)[0].path, current);
        let cleared: bool = c
            .query_row(
                "SELECT size IS NULL AND exact IS NULL AND verified IS NULL
                        AND at_ms IS NULL AND direct_files=0 AND signature IS NULL
                 FROM entries WHERE path=?1",
                [current.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(cleared);
        assert_eq!(rejected(stale), 0, "stale rejected row under scope goes");
        assert_eq!(
            rejected(native_separator_stale),
            if cfg!(windows) { 0 } else { 1 },
            "backslash is a scope separator only on Windows"
        );
        assert_eq!(
            rejected(&current),
            1,
            "a rejection reported by this scan stays"
        );
        assert_eq!(rejected(outside), 1, "outside scope waits for prune");

        let report = index.maintain(true).expect("spilled index");
        assert!(report.prune_applied);
        assert_eq!(rejected(outside), 0, "out-of-scope rejected row pruned");
        assert_eq!(rejected(native_separator_stale), 0);
        assert_eq!(
            rejected(&current),
            1,
            "current scan path: {current:?}; scope root: {root:?}"
        );
        assert!(index.get_node(&current).is_some());
    }

    #[test]
    #[cfg(windows)]
    fn finish_scope_cleans_mixed_separator_rejections_at_component_boundaries() {
        let t = tempfile::tempdir().unwrap();
        let db = t.path().join("db");
        let index = open(&db);
        assert!(index.commit_revision());
        let root = r"C:\dir\sub";
        {
            let c = Connection::open(&db).unwrap();
            c.execute(
                "INSERT INTO live(path,revision,listing,at_ms,rejected) VALUES
                 ('C:/dir/sub/old',1,NULL,1,1),
                 ('C:/dir/submarine/keep',1,NULL,1,1),
                 ('C:/dir/submarine',1,NULL,1,1)",
                [],
            )
            .unwrap();
        }
        let mut w = index.begin_scan().unwrap().unwrap();
        w.listed(&listing(root)).unwrap();
        w.sized(root, 0, true).unwrap();
        w.finish_for_root(root).unwrap();

        let c = Connection::open(&db).unwrap();
        let rejected = |path: &str| -> i64 {
            c.query_row(
                "SELECT COUNT(*) FROM live WHERE path=?1 AND rejected=1",
                [path],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(rejected("C:/dir/sub/old"), 0);
        assert_eq!(
            rejected("C:/dir/submarine/keep"),
            1,
            "a same-prefix sibling is outside the scope"
        );
        assert_eq!(rejected("C:/dir/submarine"), 1);
        assert_eq!(crate::folder_db::scope_path_prefix(r"C:/"), r"C:\");
    }
}
