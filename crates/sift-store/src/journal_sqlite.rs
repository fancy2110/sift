//! SQLite implementation of [`ScanJournal`].
//!
//! Writes never touch the scan hot path: the coordinator hands records to an
//! unbounded queue and one background writer owns the connection, so directory
//! discovery never waits on fsync. The writer drains everything queued and
//! applies it in a single transaction, which keeps commit/fsync frequency flat
//! no matter how fast the scan discovers directories. `load` is synchronous
//! through request/reply, so it observes every earlier write. WAL keeps writer
//! and reader from contending.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use sift_scan::{ClosedDir, DiscoveredDir, RestoredDir, RestoredScan, ScanJournal};

/// Maximum messages folded into one writer transaction. A cap bounds the work
/// of a single commit; further messages go into the next drain immediately.
const MAX_DRAIN: usize = 4096;

/// An empty journal normally fits in six 4 KiB pages. Reclaim smaller
/// leftovers at open too, while the writer has no active scan.
const OPEN_RECLAIM_THRESHOLD_BYTES: u64 = 64 * 1024;

/// Journals whose main database file grew past this size get a full `VACUUM`
/// rebuild when a scan completes cleanly, dropping the free pages a finished
/// scan left behind. Smaller journals only merge/truncate their WAL (cheap).
const RECLAIM_THRESHOLD_BYTES: u64 = 100 * 1024 * 1024;
/// A smaller journal is still rebuilt when its freelist is a meaningful
/// fraction of the file (e.g. after clearing stale rows on open), so disk
/// waste does not sit around just because the file is under the absolute
/// threshold.
const RECLAIM_MIN_FILE_BYTES: u64 = 1024 * 1024;
const RECLAIM_FREE_RATIO: u64 = 4; // 1/4 of pages free

/// Current on-disk schema version, stored in `PRAGMA user_version`. Bump and
/// add a step in [`migrate_schema`] whenever a table or column changes. An
/// older database opened by a newer binary migrates forward; a newer database
/// (version above this constant) is refused so an old binary can never run
/// against columns it does not understand.
const SCHEMA_VERSION: i64 = 2;

/// A durable, SQLite-backed scan journal. Cheap to clone (state is shared).
pub struct SqliteScanJournal {
    cmd: Sender<WriterMsg>,
    stats: Arc<WriterStats>,
}

/// Write-failure state shared with the background writer. Failures are never
/// silent: each one is logged, counted, and the last message is retained.
#[derive(Default)]
struct WriterStats {
    failed_writes: AtomicU64,
    last_error: Mutex<Option<String>>,
}

enum WriterMsg {
    Begin(DiscoveredDir),
    Discovered {
        root: String,
        dirs: Vec<DiscoveredDir>,
    },
    Closed {
        root: String,
        updates: Vec<ClosedDir>,
    },
    Load {
        root: String,
        reply: Sender<RestoredScan>,
    },
    PruneOpen(String),
    Complete(String),
    Shutdown,
}

impl SqliteScanJournal {
    /// Open (or create) the journal database at `path`.
    pub fn open(path: impl Into<PathBuf>) -> rusqlite::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = rusqlite::Connection::open(path)?;
        Self::with_conn(conn)
    }

    /// Create an in-memory journal for tests.
    pub fn memory() -> rusqlite::Result<Self> {
        Self::with_conn(rusqlite::Connection::open_in_memory()?)
    }

    fn with_conn(mut conn: rusqlite::Connection) -> rusqlite::Result<Self> {
        init_schema(&mut conn)?;
        // No continuity cursor survives a restart. Never expose an earlier
        // session, even if the reset fails and the caller must scan without us.
        let tx = conn.transaction()?;
        tx.execute_batch("DELETE FROM dirs; DELETE FROM scans;")?;
        tx.commit()?;
        let (cmd, rx) = channel::<WriterMsg>();
        let stats = Arc::<WriterStats>::default();
        let writer_stats = Arc::clone(&stats);
        std::thread::Builder::new()
            .name("sift-journal".into())
            .spawn(move || writer_loop(&conn, &rx, &writer_stats))
            .expect("spawn journal writer");
        Ok(Self { cmd, stats })
    }

    /// Number of background write failures since opening. A non-zero count
    /// means some scan diagnostics are missing and the disk may be failing.
    pub fn failed_write_count(&self) -> u64 {
        self.stats.failed_writes.load(Ordering::SeqCst)
    }

    /// The most recent background write error message, if any.
    pub fn last_write_error(&self) -> Option<String> {
        self.stats
            .last_error
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }
}

/// Own the connection until every sender disconnects (or a shutdown arrives).
/// Each pass applies all currently queued messages in one transaction.
fn writer_loop(conn: &rusqlite::Connection, rx: &Receiver<WriterMsg>, stats: &WriterStats) {
    // Reclaim before the first Begin so the new scan is never vacuumed.
    reclaim_after_complete(conn, OPEN_RECLAIM_THRESHOLD_BYTES);
    while let Ok(first) = rx.recv() {
        let mut batch = Vec::with_capacity(MAX_DRAIN.min(64));
        batch.push(first);
        while batch.len() < MAX_DRAIN {
            match rx.try_recv() {
                Ok(msg) => batch.push(msg),
                Err(_) => break,
            }
        }
        if apply_batch(conn, batch, stats) {
            break;
        }
    }
}

/// Apply one drained batch. Returns true when the writer should exit.
fn apply_batch(conn: &rusqlite::Connection, msgs: Vec<WriterMsg>, stats: &WriterStats) -> bool {
    let mut tx = match conn.unchecked_transaction() {
        Ok(tx) => tx,
        // Without a transaction the records cannot be applied; count one
        // failure per batch rather than per message and let the scan continue.
        Err(err) => {
            record_write_error(stats, "begin transaction", err);
            return false;
        }
    };

    let mut completed = false;
    let mut shutdown = false;
    for msg in msgs {
        match msg {
            WriterMsg::Begin(root) => {
                // A session belongs to one root; rows under any other root are
                // leftovers from an earlier interrupted scan, so drop them.
                let _ = tx.execute(
                    "DELETE FROM dirs WHERE root<>?1",
                    rusqlite::params![root.path],
                );
                let _ = tx.execute(
                    "DELETE FROM scans WHERE root<>?1",
                    rusqlite::params![root.path],
                );
                if let Err(err) = tx.execute(
                    "INSERT INTO scans(root, running) VALUES (?1, 1)\n\
                     ON CONFLICT(root) DO UPDATE SET running=1",
                    rusqlite::params![root.path],
                ) {
                    record_write_error(stats, "begin", err);
                }
                if let Err(err) = upsert_discovered(&tx, &root.path, &root) {
                    record_write_error(stats, "begin", err);
                }
            }
            WriterMsg::Discovered { root, dirs } => {
                for d in &dirs {
                    if let Err(err) = upsert_discovered(&tx, &root, d) {
                        record_write_error(stats, "discovered", err);
                    }
                }
            }
            WriterMsg::Closed { root, updates } => {
                for c in &updates {
                    if let Err(err) = tx
                        .prepare_cached(
                            "UPDATE dirs SET closed=1, logical=?3, physical=?4, files=?5,\
                         child_max_mtime_ms=?6\n\
                         WHERE root=?1 AND key=?2",
                        )
                        .and_then(|mut stmt| {
                            stmt.execute(rusqlite::params![
                                root,
                                c.key,
                                c.logical as i64,
                                c.physical as i64,
                                c.files as i64,
                                c.child_max_mtime_ms as i64
                            ])
                        })
                    {
                        record_write_error(stats, "closed", err);
                    }
                }
            }
            // A load must observe every write that preceded it: commit the
            // in-flight transaction, answer, then reopen for later messages.
            WriterMsg::Load { root, reply } => {
                if let Err(err) = tx.commit() {
                    record_write_error(stats, "commit before load", err);
                }
                let scan = load_scan(conn, &root).unwrap_or_default();
                let _ = reply.send(scan);
                tx = match conn.unchecked_transaction() {
                    Ok(tx) => tx,
                    Err(err) => {
                        record_write_error(stats, "reopen transaction", err);
                        return false;
                    }
                };
            }
            WriterMsg::PruneOpen(root) => {
                if let Err(err) = tx.execute(
                    "DELETE FROM dirs WHERE root=?1 AND closed=0",
                    rusqlite::params![root],
                ) {
                    record_write_error(stats, "prune_open", err);
                }
            }
            WriterMsg::Complete(root) => {
                if let Err(err) =
                    tx.execute("DELETE FROM dirs WHERE root=?1", rusqlite::params![root])
                {
                    record_write_error(stats, "complete", err);
                }
                if let Err(err) =
                    tx.execute("DELETE FROM scans WHERE root=?1", rusqlite::params![root])
                {
                    record_write_error(stats, "complete", err);
                }
                // A clean scan owns the whole journal: any rows for other
                // roots are leftovers from earlier interrupted sessions and
                // will never be loaded by this completed scan.
                if let Err(err) = tx.execute("DELETE FROM dirs", []) {
                    record_write_error(stats, "complete stale dirs", err);
                }
                if let Err(err) = tx.execute("DELETE FROM scans", []) {
                    record_write_error(stats, "complete stale scans", err);
                }
                // A clean completion empties the scan's rows; below, after the
                // batch commits, the disk is reclaimed (WAL merge + VACUUM).
                completed = true;
            }
            WriterMsg::Shutdown => shutdown = true,
        }
    }

    if let Err(err) = tx.commit() {
        record_write_error(stats, "commit", err);
    }
    // Off the hot path: nothing else waits on the writer while it reclaims.
    if completed {
        reclaim_after_complete(conn, RECLAIM_THRESHOLD_BYTES);
    }
    if shutdown {
        // Merge any still-pending WAL frames (e.g. an interrupted scan's
        // resume rows) so the `-wal` file does not linger large on disk.
        checkpoint(conn);
    }
    shutdown
}

/// Merge the WAL into the main database and truncate the `-wal` file.
/// `wal_checkpoint(TRUNCATE)` returns one row (busy, log, checkpointed); a
/// busy result from a concurrent reader is fine — the frames still merge on
/// the next checkpoint — so any outcome is accepted.
fn checkpoint(conn: &rusqlite::Connection) {
    let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
}

/// Reclaim disk space after a clean completion. First the WAL is merged and
/// truncated so it cannot grow across scans. Then, when the main database has
/// ballooned (a finished scan deleted millions of rows but the file kept the
/// pages), a one-shot `VACUUM` rebuilds it and drops the free pages. VACUUM
/// rewrites the whole file, so it is guarded by a size threshold and runs only
/// after the whole batch committed — never on the scan hot path.
fn reclaim_after_complete(conn: &rusqlite::Connection, threshold: u64) {
    checkpoint(conn);
    let main_size = conn
        .path()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    let bloated = main_size > threshold || {
        let pages: i64 = conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap_or(0);
        let free: i64 = conn
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap_or(0);
        main_size >= RECLAIM_MIN_FILE_BYTES
            && pages > 0
            && free > 0
            && (free as u64).saturating_mul(RECLAIM_FREE_RATIO) >= pages as u64
    };
    if bloated {
        if let Err(err) = conn.execute_batch("VACUUM") {
            eprintln!("sift journal: VACUUM failed: {err}");
            return;
        }
        // In WAL mode VACUUM rewrites through the WAL; merge + truncate again
        // so the compacted database is what stays on disk.
        checkpoint(conn);
    }
}

/// Log and record one background write failure.
fn record_write_error(stats: &WriterStats, stage: &str, err: rusqlite::Error) {
    eprintln!("sift journal: write failed during {stage}: {err}");
    stats.failed_writes.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut last) = stats.last_error.lock() {
        *last = Some(err.to_string());
    }
}

impl Drop for SqliteScanJournal {
    fn drop(&mut self) {
        // The queue is unbounded, so send never blocks. The writer applies all
        // messages ahead of the shutdown and exits immediately afterwards.
        let _ = self.cmd.send(WriterMsg::Shutdown);
    }
}

fn init_schema(conn: &mut rusqlite::Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        // No dedicated rusqlite variant for "database is from a newer build";
        // carry the message through the conversion-failure channel, which
        // open() surfaces to the caller unchanged.
        return Err(rusqlite::Error::ToSqlConversionFailure(
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "journal schema version {version} is newer than this build supports ({SCHEMA_VERSION})"
                ),
            )
            .into(),
        ));
    }
    migrate_schema(conn, version)?;
    Ok(())
}

/// Bring a database at `version` up to [`SCHEMA_VERSION`]. Each step runs in a
/// transaction and stamps `user_version` before the next step begins, so an
/// interrupted migration leaves a consistent (old or next-version) database.
fn migrate_schema(conn: &mut rusqlite::Connection, version: i64) -> rusqlite::Result<()> {
    let mut current = version;

    // Version 1: the original scans/dirs layout.
    if current < 1 {
        // journal_mode cannot be switched inside a transaction.
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
        let tx = conn.transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS scans (\n\
                 root TEXT PRIMARY KEY,\n\
                 running INTEGER NOT NULL DEFAULT 1\n\
             );\n\
             CREATE TABLE IF NOT EXISTS dirs (\n\
                 root TEXT NOT NULL,\n\
                 key TEXT NOT NULL,\n\
                 parent_key TEXT NOT NULL,\n\
                 name BLOB NOT NULL,\n\
                 path TEXT NOT NULL,\n\
                 depth INTEGER NOT NULL,\n\
                 mtime_ms INTEGER NOT NULL,\n\
                 dev INTEGER NOT NULL,\n\
                 ino INTEGER NOT NULL,\n\
                 is_symlink INTEGER NOT NULL,\n\
                 deletable INTEGER NOT NULL,\n\
                 closed INTEGER NOT NULL DEFAULT 0,\n\
                 logical INTEGER NOT NULL DEFAULT 0,\n\
                 physical INTEGER NOT NULL DEFAULT 0,\n\
                 files INTEGER NOT NULL DEFAULT 0,\n\
                 PRIMARY KEY (root, key)\n\
             );\n\
             CREATE INDEX IF NOT EXISTS dirs_root_depth ON dirs(root, depth);",
        )?;
        // `PRAGMA user_version` cannot use a bound parameter.
        tx.execute_batch("PRAGMA user_version=1;")?;
        tx.commit()?;
        current = 1;
    }

    // Version 2: per-closed-directory child-mtime watermark for resume
    // validation. A directory mtime cannot detect in-place file edits, so
    // closed subtrees record the latest mtime among their direct children;
    // a resume that finds a changed child re-validates the subtree instead of
    // trusting a stale aggregate.
    if current < 2 {
        let tx = conn.transaction()?;
        tx.execute_batch(
            "ALTER TABLE dirs ADD COLUMN child_max_mtime_ms INTEGER NOT NULL DEFAULT 0;",
        )?;
        tx.execute_batch("PRAGMA user_version=2;")?;
        tx.commit()?;
        current = 2;
    }

    debug_assert_eq!(current, SCHEMA_VERSION);
    // Durability settings are cheap to re-assert on an already-migrated DB.
    conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
    Ok(())
}

fn upsert_discovered(
    conn: &rusqlite::Connection,
    scan_root: &str,
    d: &DiscoveredDir,
) -> rusqlite::Result<()> {
    // Cached across drain transactions: with millions of directories this
    // avoids recompiling the statement for every row.
    let mut stmt = conn.prepare_cached(
        "INSERT INTO dirs\n\
         (root, key, parent_key, name, path, depth, mtime_ms, dev, ino,\n\
          is_symlink, deletable, closed)\n\
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,0)\n\
         ON CONFLICT(root, key) DO UPDATE SET\n\
          parent_key=excluded.parent_key, name=excluded.name, path=excluded.path,\n\
          depth=excluded.depth, mtime_ms=excluded.mtime_ms, dev=excluded.dev,\n\
          ino=excluded.ino, is_symlink=excluded.is_symlink,\n\
          deletable=excluded.deletable",
    )?;
    stmt.execute(rusqlite::params![
        scan_root,
        d.key,
        d.parent_key,
        d.name,
        d.path,
        d.depth,
        d.mtime_ms,
        d.dev as i64,
        d.ino as i64,
        d.is_symlink as i64,
        d.deletable as i64,
    ])?;
    Ok(())
}

fn load_scan(conn: &rusqlite::Connection, root: &str) -> rusqlite::Result<RestoredScan> {
    let running: Option<i64> = conn
        .query_row(
            "SELECT running FROM scans WHERE root=?1",
            rusqlite::params![root],
            |row| row.get(0),
        )
        .ok();
    if running == Some(0) {
        return Ok(RestoredScan::default());
    }

    let mut stmt = conn.prepare(
        "SELECT key, parent_key, name, path, depth, mtime_ms, dev, ino,\n\
         is_symlink, deletable, closed, logical, physical, files,\
         child_max_mtime_ms\n\
         FROM dirs WHERE root=?1 ORDER BY depth ASC, rowid ASC",
    )?;
    let rows = stmt.query_map(rusqlite::params![root], |row| {
        let name: Vec<u8> = row.get(2)?;
        let discovered = DiscoveredDir::new(
            row.get(0)?,
            row.get(1)?,
            name,
            row.get(3)?,
            row.get::<_, i64>(4)? as u16,
            row.get(5)?,
            row.get::<_, i64>(6)? as u64,
            row.get::<_, i64>(7)? as u64,
            row.get::<_, i64>(8)? != 0,
            row.get::<_, i64>(9)? != 0,
        );
        Ok(RestoredDir::new(
            discovered,
            row.get::<_, i64>(10)? != 0,
            row.get::<_, i64>(11)? as u64,
            row.get::<_, i64>(12)? as u64,
            row.get::<_, i64>(13)? as u32,
        )
        .with_child_max_mtime(row.get::<_, i64>(14)?))
    })?;

    let mut dirs = Vec::new();
    for row in rows {
        dirs.push(row?);
    }
    Ok(RestoredScan::new(dirs))
}

impl ScanJournal for SqliteScanJournal {
    fn begin(&self, root: &DiscoveredDir) {
        let _ = self.cmd.send(WriterMsg::Begin(root.clone()));
    }

    fn discovered(&self, scan_root: &str, dirs: Vec<DiscoveredDir>) {
        if dirs.is_empty() {
            return;
        }
        let _ = self.cmd.send(WriterMsg::Discovered {
            root: scan_root.to_string(),
            dirs,
        });
    }

    fn closed(&self, scan_root: &str, updates: Vec<ClosedDir>) {
        if updates.is_empty() {
            return;
        }
        let _ = self.cmd.send(WriterMsg::Closed {
            root: scan_root.to_string(),
            updates,
        });
    }

    fn prune_open(&self, root: &str) {
        let _ = self.cmd.send(WriterMsg::PruneOpen(root.to_string()));
    }

    fn load(&self, root: &str) -> RestoredScan {
        let (reply, rx) = channel();
        if self
            .cmd
            .send(WriterMsg::Load {
                root: root.to_string(),
                reply,
            })
            .is_err()
        {
            return RestoredScan::default();
        }
        rx.recv().unwrap_or_default()
    }

    fn complete(&self, root: &str) {
        let _ = self.cmd.send(WriterMsg::Complete(root.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(key: &str, parent: &str, name: &str, path: &str, depth: u16) -> DiscoveredDir {
        DiscoveredDir::new(
            key.into(),
            parent.into(),
            name.as_bytes().to_vec(),
            path.into(),
            depth,
            0,
            1,
            depth as u64 + 1,
            false,
            false,
        )
    }

    #[test]
    fn nothing_restoreable_initially() {
        let journal = SqliteScanJournal::memory().unwrap();
        assert!(journal.load("/root").is_empty());
    }

    #[test]
    fn current_session_loads_frontier_without_proving_continuity() {
        let journal = SqliteScanJournal::memory().unwrap();
        let scan_root = "/root";
        let root = dir("R", "", "root", scan_root, 0);
        journal.begin(&root);
        let a = dir("A", "R", "a", "/root/a", 1);
        let b = dir("B", "R", "b", "/root/b", 1);
        journal.discovered(scan_root, vec![a.clone(), b.clone()]);
        // `a` fully closed; `b` discovered but not closed.
        journal.closed(scan_root, vec![ClosedDir::new("A".into(), 100, 200, 4)]);

        assert!(journal.restore_contiguous(scan_root, 1, 1).is_none());
        let restored = journal.load(scan_root);
        assert_eq!(restored.dirs.len(), 3, "root, a, b");
        let by = |k: &str| {
            restored
                .dirs
                .iter()
                .find(|d| d.discovered.key == k)
                .unwrap()
        };
        assert!(by("A").closed);
        assert_eq!(by("A").logical, 100);
        assert!(!by("B").closed, "b stays in the unfinished frontier");
    }

    #[test]
    fn completion_clears_resume_state() {
        let journal = SqliteScanJournal::memory().unwrap();
        let root = dir("R", "", "root", "/root", 0);
        journal.begin(&root);
        journal.discovered("/root", vec![dir("A", "R", "a", "/root/a", 1)]);
        journal.complete("/root");
        assert!(journal.load("/root").is_empty());
    }

    /// A clean completion must merge the WAL into the main database and
    /// truncate the `-wal` file, so repeated scans cannot leave WAL frames
    /// accumulating on disk.
    #[test]
    fn completion_merges_and_truncates_the_wal() {
        let scratch = unique_scratch("complete-wal");
        let db = scratch.join("journal.db");
        {
            let journal = SqliteScanJournal::open(&db).unwrap();
            let scan_root = "/root";
            journal.begin(&dir("R", "", "root", scan_root, 0));
            // Enough rows that the WAL holds un-checkpointed frames.
            let chunk: Vec<DiscoveredDir> = (0..10_000)
                .map(|i| {
                    dir(
                        &format!("D{i}"),
                        "R",
                        &format!("d{i}"),
                        &format!("/root/d{i}"),
                        1,
                    )
                })
                .collect();
            journal.discovered(scan_root, chunk);
            journal.complete(scan_root);
            // Dropping sends Shutdown; the writer drains the complete message
            // (reclaiming disk) and then checkpoints on exit.
            drop(journal);
            wait_for_quiet(&db);
        }
        let wal_size = std::fs::metadata(db.with_extension("wal"))
            .map(|m| m.len())
            .unwrap_or(0);
        assert_eq!(wal_size, 0, "WAL must be truncated after completion");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// Reclaiming must rebuild a bloated database: rows deleted by a completed
    /// scan leave free pages that `VACUUM` drops, shrinking the file.
    #[test]
    fn reclaim_drops_free_pages_from_a_bloated_database() {
        let scratch = unique_scratch("reclaim-vacuum");
        let db = scratch.join("journal.db");
        {
            let mut conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x TEXT);")
                .unwrap();
            // ~25 MiB of rows, then delete them all: the file keeps the pages.
            let payload = "x".repeat(512);
            {
                let tx = conn.transaction().unwrap();
                {
                    let mut stmt = tx.prepare("INSERT INTO t(x) VALUES (?1)").unwrap();
                    for i in 0..50_000 {
                        stmt.execute(rusqlite::params![format!("{payload}{i}")])
                            .unwrap();
                    }
                }
                tx.commit().unwrap();
            }
            conn.execute_batch("DELETE FROM t; PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
            let before = std::fs::metadata(&db).unwrap().len();
            assert!(
                before > 10 * 1024 * 1024,
                "fixture must be meaningfully large"
            );
            reclaim_after_complete(&conn, 0);
            let after = std::fs::metadata(&db).unwrap().len();
            assert!(
                after * 10 < before,
                "VACUUM must reclaim free pages: {before} -> {after}"
            );
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// A small journal must NOT be vacuumed (only checkpointed): the threshold
    /// guards a wasteful full rewrite of a database that never ballooned.
    #[test]
    fn small_journals_skip_vacuum() {
        let scratch = unique_scratch("reclaim-threshold");
        let db = scratch.join("journal.db");
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x TEXT);")
                .unwrap();
            conn.execute("INSERT INTO t(x) VALUES ('a')", []).unwrap();
            // Settle the file: merge the insert's WAL frame before measuring.
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
            let before = std::fs::metadata(&db).unwrap().len();
            // Threshold far above the file size: checkpoint only, no VACUUM.
            reclaim_after_complete(&conn, u64::MAX);
            let after = std::fs::metadata(&db).unwrap().len();
            assert_eq!(after, before, "no vacuum below the threshold");
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// Thousands of records queued back-to-back must all survive: this is the
    /// case the old bounded channel blocked on, freezing the coordinator.
    #[test]
    fn a_burst_of_records_is_fully_persisted() {
        let journal = SqliteScanJournal::memory().unwrap();
        let scan_root = "/root";
        journal.begin(&dir("R", "", "root", scan_root, 0));

        const BURST: usize = 10_000;
        let chunk: Vec<DiscoveredDir> = (0..BURST)
            .map(|i| {
                dir(
                    &format!("D{i}"),
                    "R",
                    &format!("d{i}"),
                    &format!("/root/d{i}"),
                    1,
                )
            })
            .collect();
        journal.discovered(scan_root, chunk);

        let restored = journal.load(scan_root);
        assert_eq!(restored.dirs.len(), BURST + 1, "root + every bursted dir");
        assert!(journal.failed_write_count() == 0, "no write failures");
    }

    /// A write failure in the background writer must be observable: logged,
    /// counted exactly once, and its message retained.
    #[test]
    fn write_failures_are_counted_and_retained() {
        let scratch = std::env::temp_dir().join(format!(
            "sift-journal-err-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&scratch).unwrap();
        let db = scratch.join("journal.db");
        let journal = SqliteScanJournal::open(&db).unwrap();

        assert!(journal.load("/root").is_empty());
        // A second connection removes the table the writer inserts into.
        let saboteur = rusqlite::Connection::open(&db).unwrap();
        saboteur.execute_batch("DROP TABLE dirs").unwrap();

        // The scans-row insert succeeds; the dirs insert fails: one error.
        journal.begin(&dir("R", "", "root", "/root", 0));

        let mut observed = false;
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            if journal.failed_write_count() > 0 {
                observed = true;
                break;
            }
        }
        assert!(observed, "the failed write must be counted");
        assert_eq!(journal.failed_write_count(), 1);
        assert!(
            journal.last_write_error().is_some(),
            "the error message must be retained"
        );

        drop(saboteur);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn fresh_database_is_stamped_with_schema_version() {
        let scratch = unique_scratch("schema-stamp");
        let db = scratch.join("journal.db");
        {
            let _journal = SqliteScanJournal::open(&db).unwrap();
        }
        let probe = rusqlite::Connection::open(&db).unwrap();
        let version: i64 = probe
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn opening_twice_migrates_idempotently_and_clears_previous_rows() {
        let scratch = unique_scratch("schema-reopen");
        let db = scratch.join("journal.db");
        {
            let journal = SqliteScanJournal::open(&db).unwrap();
            journal.begin(&dir("R", "", "root", "/root", 0));
            // load() is a synchronous request/reply that happens after the
            // begin write, so the row is durable before the writer is dropped.
            assert_eq!(journal.load("/root").dirs.len(), 1);
        }
        // Reopening the existing database must not error, and a previous
        // process's rows are stale residue (never restorable), so they are
        // cleared by the open-time reclaim.
        let journal = SqliteScanJournal::open(&db).unwrap();
        let restored = journal.load("/root");
        assert!(restored.dirs.is_empty());
        assert_eq!(journal.failed_write_count(), 0);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn a_failed_reset_cannot_expose_an_old_session() {
        let scratch = tempfile::tempdir().unwrap();
        let db = scratch.path().join("journal.db");
        let mut conn = rusqlite::Connection::open(&db).unwrap();
        init_schema(&mut conn).unwrap();
        conn.execute_batch(
            "INSERT INTO scans(root) VALUES('/old');
             CREATE TRIGGER fail BEFORE DELETE ON scans
             BEGIN SELECT RAISE(ABORT,'injected'); END;",
        )
        .unwrap();
        assert!(SqliteScanJournal::open(&db).is_err());
        conn.execute_batch("DROP TRIGGER fail").unwrap();
        let _journal = SqliteScanJournal::open(&db).unwrap();
        let roots: i64 = conn
            .query_row("SELECT count(*) FROM scans", [], |r| r.get(0))
            .unwrap();
        assert_eq!(roots, 0);
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let scratch = unique_scratch("schema-future");
        let db = scratch.join("journal.db");
        {
            let probe = rusqlite::Connection::open(&db).unwrap();
            probe.execute_batch("PRAGMA user_version=999;").unwrap();
        }
        let err = match SqliteScanJournal::open(&db) {
            Ok(_) => panic!("a newer schema must be refused"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("newer than this build"),
            "unexpected error: {err}"
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// The writer reclaims asynchronously; wait until the WAL is quiet so
    /// file-size assertions observe the finished reclaim.
    fn wait_for_quiet(db: &std::path::Path) {
        for _ in 0..200 {
            let wal = db.with_extension("wal");
            let size = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
            if size == 0 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    fn unique_scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sift-journal-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn opening_clears_all_stale_roots_and_reclaims_the_file() {
        let scratch = unique_scratch("stale-roots");
        let db = scratch.join("journal.db");
        {
            let mut probe = rusqlite::Connection::open(&db).unwrap();
            init_schema(&mut probe).unwrap();
            probe
                .execute_batch("INSERT INTO scans(root,running) VALUES('/one',1),('/two',1);")
                .unwrap();
            let tx = probe.transaction().unwrap();
            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO dirs(root,key,parent_key,name,path,depth,mtime_ms,dev,ino,\n\
                             is_symlink,deletable,closed)\n\
                         VALUES(?1,?2,'',?3,?4,1,0,1,1,0,0,1)",
                    )
                    .unwrap();
                let payload = vec![b'x'; 256];
                for root in ["/one", "/two"] {
                    for i in 0..2500 {
                        let name = format!("{}{i:05}", "n".repeat(240));
                        let key = format!("{i:05}");
                        stmt.execute(rusqlite::params![
                            root,
                            key,
                            payload,
                            format!("{root}/{name}")
                        ])
                        .unwrap();
                    }
                }
            }
            tx.commit().unwrap();
        }
        let before = std::fs::metadata(&db).unwrap().len();
        assert!(
            before > 1024 * 1024,
            "fixture must be large enough to vacuum"
        );
        let journal = SqliteScanJournal::open(&db).unwrap();
        // The synchronous loads wait for the open-time reclaim.
        assert!(
            journal.load("/one").is_empty(),
            "older stale root must be cleared"
        );
        assert!(
            journal.load("/two").is_empty(),
            "even the most recent stale root is cleared on open"
        );
        let after = std::fs::metadata(&db).unwrap().len();
        assert!(after <= 64 * 1024, "open-time reclaim: {before} -> {after}");
        assert_eq!(journal.failed_write_count(), 0);
        let probe = rusqlite::Connection::open(&db).unwrap();
        let dirs: i64 = probe
            .query_row("SELECT COUNT(*) FROM dirs", [], |r| r.get(0))
            .unwrap();
        let scans: i64 = probe
            .query_row("SELECT COUNT(*) FROM scans", [], |r| r.get(0))
            .unwrap();
        assert_eq!((dirs, scans), (0, 0));
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
