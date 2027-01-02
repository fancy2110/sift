//! SQLite runtime index for the [`FolderIndex`](crate::folders::FolderIndex).
//!
//! A bounded read cache fronts the derived SQLite tree. Upgrades discard
//! obsolete scan results. The next scan builds a new generation, while user
//! decisions and settings remain in the store's separate documents.
//!
//! Concurrency follows [`journal_sqlite`]: one background thread owns the
//! connection, an unbounded channel carries messages, and each drained batch
//! commits in a single transaction so fsync frequency stays flat. Reads are
//! request/reply so a caller observes every earlier write. WAL lets the
//! checkpoint truncate without blocking later readers.
//!
//! The dump is paced: the caller sends one chunk at a time and waits for its
//! acknowledgement, so the channel never buffers the whole tree (that would
//! double the peak memory the spill is meant to relieve).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::OptionalExtension;

/// Maximum rows folded into one writer transaction before a commit. A cap
/// bounds the work of a single commit; more rows go into the next drain
/// immediately.
const MAX_DRAIN: usize = 4096;

/// How often an idle worker checks whether housekeeping is due. Reads arrive
/// in short bursts (the watchdog polls every ~500 ms); a 250 ms timeout still
/// finds the gaps between bursts without busy-waiting.
const IDLE_TICK: Duration = Duration::from_millis(250);

/// Cached watcher listings older than this are dropped by maintenance. They
/// are only a read-through cache: a missing row makes the next browse/audit
/// re-read the directory, while `sizes` + `signature` remain the durable proof.
const LIVE_LISTING_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// A full VACUUM rewrites the whole file, so only run it when the freelist is
/// both large in absolute terms and a meaningful fraction of the file.
const VACUUM_MIN_FREE_BYTES: u64 = 64 * 1024 * 1024;
const VACUUM_MIN_FREE_RATIO: u64 = 5; // 1/5 (20%) of pages free
/// Minimum spacing between automatic VACUUM rewrites.
const VACUUM_COOLDOWN: Duration = Duration::from_secs(10 * 60);
/// Bound the write-ahead log after a checkpoint without preventing normal
/// SQLite reuse of WAL frames (the explicit checkpoint handles the reset).
const JOURNAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;
/// Idle housekeeping truncates a WAL that grew past this size even without a
/// pending scan/prune.
const WAL_CHECKPOINT_MIN_BYTES: u64 = 8 * 1024 * 1024;

/// The index contains no durable decisions. A new layout starts empty.
const SCHEMA_VERSION: i64 = 6;

use crate::folders::FolderEntry;

/// One directory row. The API exposes paths even when the database stores
/// an integer parent edge. Files live in the in-memory listing cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeRow {
    pub path: String,
    pub parent: Option<String>,
    pub is_dir: bool,
    pub purpose: Option<String>,
}

/// One directory size row. Directories only — file bytes are summed into
/// their parent's total and reported through the listing cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeRow {
    pub path: String,
    pub size: u64,
    pub exact: bool,
    pub verified: bool,
    pub at_ms: i64,
    /// Sum of the directory's direct file bytes (from the listing that
    /// registered it). Recomputed totals are `direct_files + sum(children)`,
    /// so a parent whose measured value merely equals its child sum
    /// (4096 == 4096) is still repaired when it has direct files, and a
    /// derived parent never drops its own files.
    pub direct_files: u64,
}

/// State shared with the background worker: write-failure accounting.
#[derive(Default)]
struct WorkerStats {
    failed_writes: AtomicU64,
    last_error: Mutex<Option<String>>,
}

/// Summary of one maintenance pass (pruning + WAL truncation + optional
/// full VACUUM). Returned to diagnostics and regression tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub prune_applied: bool,
    pub pruned_nodes: u64,
    pub pruned_sizes: u64,
    pub pruned_live: u64,
    pub wal_truncated: bool,
    pub vacuumed: bool,
    pub page_count: u64,
    pub freelist_count: u64,
    pub file_bytes: u64,
}

enum Msg {
    Signature(String, Sender<Option<(i64, u64)>>),
    Page {
        path: String,
        dirs: Vec<String>,
        first: bool,
        direct: Option<u64>,
        reply: Sender<bool>,
    },
    Rejected(Sender<HashSet<String>>),
    Live {
        signatures: std::collections::HashMap<String, u64>,
        summaries: std::collections::HashMap<String, u64>,
        updates: Vec<(String, Vec<FolderEntry>)>,
        rejected: Vec<String>,
        revision: u64,
        reply: Sender<Option<Vec<String>>>,
    },
    Revision(Sender<u64>),
    LiveListing(String, Sender<Option<(Vec<FolderEntry>, i64, u64)>>),
    ForgetLive(Option<String>),
    Barrier(Sender<bool>),
    /// Upsert rows and return them via `reply` so the caller recycles the
    /// buffers: a scan produces millions of rows, and freeing them on the
    /// worker thread would leave the worker's malloc arena at the churn
    /// high-water (the RSS regression the always-spilled design must avoid).
    UpsertNodes {
        rows: Vec<NodeRow>,
        reply: Sender<Vec<NodeRow>>,
    },
    UpsertSizes {
        rows: Vec<SizeRow>,
        reply: Sender<Vec<SizeRow>>,
    },
    DeleteSizes(Vec<String>),
    DeleteSubtree {
        path: String,
        reply: Sender<Vec<String>>,
    },
    Clear {
        reply: Sender<Result<(), String>>,
    },
    IsComplete {
        reply: Sender<bool>,
    },
    HasRows {
        reply: Sender<bool>,
    },
    Counts {
        reply: Sender<(u64, u64)>,
    },
    GetNode {
        path: String,
        reply: Sender<Option<NodeRow>>,
    },
    GetSize {
        path: String,
        reply: Sender<Option<SizeRow>>,
    },
    GetChildren {
        path: String,
        reply: Sender<Vec<(NodeRow, bool)>>,
    },
    GetSizes {
        paths: Vec<String>,
        reply: Sender<Vec<(String, SizeRow)>>,
    },
    AllEdges {
        reply: Sender<Vec<(String, Option<String>)>>,
    },
    AllSizes {
        reply: Sender<Vec<(String, SizeRow)>>,
    },
    RecomputeDerived {
        reply: Sender<Vec<(String, u64)>>,
    },
    /// Drop direct child edges (and subtrees) of `parent` that a complete
    /// listing no longer contains, inside the writer's transaction, and
    /// return the total bytes of the removed subtree (so the caller can
    /// debit the parent's stale total).
    ReconcileChildren {
        parent: String,
        children: Vec<String>,
        reply: Sender<u64>,
    },
    DumpChunk {
        nodes: Vec<NodeRow>,
        sizes: Vec<SizeRow>,
        ack: Sender<()>,
    },
    DumpDone {
        reply: Sender<()>,
    },
    /// Run one explicit maintenance pass (prune stale rows, truncate the WAL,
    /// and compact with VACUUM when the freelist is large). `force_vacuum`
    /// skips the size/ratio guard and exists for tests and one-shot tools.
    Maintain {
        force_vacuum: bool,
        reply: Sender<MaintenanceReport>,
    },
}

/// A handle to the SQLite runtime index. Cheap to clone (the state is shared
/// with the background worker); cloning does not open a second connection.
#[derive(Clone)]
pub struct FolderDb {
    pub(crate) path: Option<std::path::PathBuf>,
    cmd: Sender<Msg>,
    stats: Arc<WorkerStats>,
    maintenance: Arc<MaintenanceState>,
}

impl std::fmt::Debug for FolderDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FolderDb")
            .field(
                "failed_writes",
                &self.stats.failed_writes.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl FolderDb {
    pub(crate) fn stage_page(
        &self,
        path: &str,
        dirs: Vec<String>,
        first: bool,
        direct: Option<u64>,
    ) -> bool {
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::Page {
            path: path.into(),
            dirs,
            first,
            direct,
            reply,
        });
        rx.recv().unwrap_or(false)
    }
    pub(crate) fn rejected(&self) -> HashSet<String> {
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::Rejected(reply));
        rx.recv().unwrap_or_default()
    }
    pub(crate) fn signature(&self, path: &str) -> Option<(i64, u64)> {
        let (tx, rx) = channel();
        self.cmd.send(Msg::Signature(path.into(), tx)).ok()?;
        rx.recv().ok()?
    }
    pub(crate) fn live(
        &self,
        signatures: std::collections::HashMap<String, u64>,
        summaries: std::collections::HashMap<String, u64>,
        updates: Vec<(String, Vec<FolderEntry>)>,
        rejected: Vec<String>,
        revision: u64,
    ) -> Option<Vec<String>> {
        let (reply, rx) = channel();
        self.cmd
            .send(Msg::Live {
                signatures,
                summaries,
                updates,
                rejected,
                revision,
                reply,
            })
            .ok()?;
        rx.recv().ok()?
    }
    pub fn revision(&self) -> u64 {
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::Revision(reply));
        rx.recv().unwrap_or_default()
    }
    pub(crate) fn live_listing(&self, p: &str) -> Option<(Vec<FolderEntry>, i64, u64)> {
        let (reply, rx) = channel();
        self.cmd.send(Msg::LiveListing(p.to_owned(), reply)).ok()?;
        rx.recv().ok()?
    }
    pub(crate) fn forget_live(&self, p: Option<String>) {
        let _ = self.cmd.send(Msg::ForgetLive(p));
    }

    /// Open the runtime index. Obsolete layouts start fresh, and a new scan
    /// populates the cache through the normal transactional writer.
    pub fn open(path: impl Into<std::path::PathBuf>) -> rusqlite::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = rusqlite::Connection::open(path)?;
        Self::with_conn(conn)
    }

    /// Create an in-memory runtime index for tests.
    pub fn memory() -> rusqlite::Result<Self> {
        Self::with_conn(rusqlite::Connection::open_in_memory()?)
    }

    fn with_conn(mut conn: rusqlite::Connection) -> rusqlite::Result<Self> {
        init_schema(&mut conn)?;
        let path = conn.path().filter(|p| !p.is_empty()).map(Into::into);
        let (cmd, rx) = channel::<Msg>();
        let stats = Arc::<WorkerStats>::default();
        let worker_stats = Arc::clone(&stats);
        let maintenance = Arc::new(MaintenanceState::new());
        let worker_maintenance = Arc::clone(&maintenance);
        std::thread::Builder::new()
            .name("sift-folder-db".into())
            .spawn(move || worker_loop(&conn, &rx, &worker_stats, &worker_maintenance))
            .expect("spawn folder db worker");
        Ok(Self {
            path,
            cmd,
            stats,
            maintenance,
        })
    }

    /// Ask an in-flight background maintenance pass to stop so a new scan can
    /// take the write lock immediately. Waits briefly for it to unwind.
    pub(crate) fn preempt_maintenance(&self) {
        self.maintenance.preempt_and_wait();
    }

    /// Whether the store holds a complete dumped index: the dump ran to
    /// completion (meta `completed` = 1) and at least one node row exists.
    /// An interrupted spill leaves `completed` unset, so a partial dump is
    /// never mistaken for a valid index.
    pub fn is_complete(&self) -> bool {
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::IsComplete { reply });
        rx.recv().unwrap_or_default()
    }

    /// Row counts for diagnostics: (nodes, sizes). `COUNT(*)` scans the
    /// tables; used only by reporting tools.
    pub fn counts(&self) -> (u64, u64) {
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::Counts { reply });
        rx.recv().unwrap_or_default()
    }

    /// Whether the index holds at least one node row (a live index from a
    /// previous session). Cheap: `EXISTS` on the primary key.
    pub fn has_rows(&self) -> bool {
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::HasRows { reply });
        rx.recv().unwrap_or_default()
    }

    /// Drop every row and mark the index incomplete. Blocks until the worker
    /// has committed so a following dump starts from an empty store.
    pub fn clear(&self) -> Result<(), String> {
        let (reply, rx) = channel();
        if self.cmd.send(Msg::Clear { reply }).is_err() {
            return Err("folder db worker stopped".to_string());
        }
        rx.recv()
            .unwrap_or_else(|_| Err("folder db worker stopped".to_string()))
    }

    /// Drop every row without waiting; used when the memory side is already
    /// authoritative and the next spill clears (and re-dumps) anyway.
    pub fn clear_async(&self) {
        let (reply, _rx) = channel::<Result<(), String>>();
        let _ = self.cmd.send(Msg::Clear { reply });
    }

    /// Commit every earlier message before returning success.
    pub fn commit_pending(&self) -> bool {
        let (tx, rx) = channel();
        self.cmd.send(Msg::Barrier(tx)).is_ok() && rx.recv().unwrap_or(false)
    }

    /// Run one maintenance pass synchronously: prune stale/orphan rows and
    /// expired live listings, truncate the WAL, and (when `force_vacuum` or
    /// the freelist thresholds are met) rebuild the file with VACUUM.
    pub fn maintain(&self, force_vacuum: bool) -> MaintenanceReport {
        let (reply, rx) = channel();
        if self
            .cmd
            .send(Msg::Maintain {
                force_vacuum,
                reply,
            })
            .is_err()
        {
            return MaintenanceReport::default();
        }
        rx.recv().unwrap_or_default()
    }

    /// Number of background write failures since opening.
    pub fn failed_write_count(&self) -> u64 {
        self.stats.failed_writes.load(Ordering::SeqCst)
    }

    // ---- writes (fire and forget; the worker commits in batches) ----------

    /// Upsert directory rows and wait for the worker to take them, then
    /// return the rows for the caller to recycle (clear and reuse). The
    /// worker inserts at its own pace and the caller recycles the buffers on
    /// its own thread, so neither thread's malloc arena grows with the churn
    /// of a full-volume scan.
    pub fn upsert_nodes(&self, rows: Vec<NodeRow>) -> Vec<NodeRow> {
        if rows.is_empty() {
            return rows;
        }
        let (reply, rx) = channel();
        if self.cmd.send(Msg::UpsertNodes { rows, reply }).is_err() {
            return Vec::new();
        }
        rx.recv().unwrap_or_default()
    }

    /// Upsert size rows, blocking and returning the rows for recycling.
    pub fn upsert_sizes(&self, rows: Vec<SizeRow>) -> Vec<SizeRow> {
        if rows.is_empty() {
            return rows;
        }
        let (reply, rx) = channel();
        if self.cmd.send(Msg::UpsertSizes { rows, reply }).is_err() {
            return Vec::new();
        }
        rx.recv().unwrap_or_default()
    }

    /// Drop size rows for the given paths. Fire-and-forget.
    pub fn delete_sizes(&self, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        let _ = self.cmd.send(Msg::DeleteSizes(paths));
    }

    /// Remove a directory and every descendant (nodes and sizes) and return
    /// the deleted paths so the caller can purge its caches. Blocks until the
    /// worker commits.
    pub fn delete_subtree(&self, path: &str) -> Vec<String> {
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::DeleteSubtree {
            path: path.to_string(),
            reply,
        });
        rx.recv().unwrap_or_default()
    }

    // ---- paced dump -------------------------------------------------------

    /// Apply one dump chunk and wait until it is durable. The caller paces
    /// chunks this way so the channel never buffers the whole tree.
    pub fn dump_chunk(&self, nodes: Vec<NodeRow>, sizes: Vec<SizeRow>) -> Result<(), String> {
        let (ack, rx) = channel();
        self.cmd
            .send(Msg::DumpChunk { nodes, sizes, ack })
            .map_err(|_| "folder db worker stopped".to_string())?;
        rx.recv()
            .map_err(|_| "folder db worker stopped".to_string())
    }

    /// Finish the dump: commit pending rows, truncate the WAL, and stamp the
    /// index complete. Blocks until done; the caller swaps to spilled mode
    /// only after this returns.
    pub fn dump_done(&self) -> Result<(), String> {
        let (reply, rx) = channel();
        if self.cmd.send(Msg::DumpDone { reply }).is_err() {
            return Err("folder db worker stopped".to_string());
        }
        rx.recv()
            .map_err(|_| "folder db worker stopped".to_string())
    }

    // ---- reads (request/reply: the caller observes every earlier write) ----

    /// One directory row, if present.
    pub fn get_node(&self, path: &str) -> Option<NodeRow> {
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::GetNode {
            path: path.to_string(),
            reply,
        });
        rx.recv().unwrap_or_default()
    }

    /// One size row, if present.
    pub fn get_size(&self, path: &str) -> Option<SizeRow> {
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::GetSize {
            path: path.to_string(),
            reply,
        });
        rx.recv().unwrap_or_default()
    }

    /// Direct child rows of `path` (`WHERE parent = ?`). Order is unspecified.
    pub fn get_children(&self, path: &str) -> Vec<NodeRow> {
        self.children_with_leaves(path)
            .into_iter()
            .map(|(row, _)| row)
            .collect()
    }
    pub(crate) fn children_with_leaves(&self, path: &str) -> Vec<(NodeRow, bool)> {
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::GetChildren {
            path: path.to_string(),
            reply,
        });
        rx.recv().unwrap_or_default()
    }

    /// Size rows for the given paths (a single IN-list query, not one SELECT
    /// per path). Order is unspecified; the caller maps by path.
    pub fn get_sizes(&self, paths: Vec<String>) -> Vec<(String, SizeRow)> {
        if paths.is_empty() {
            return Vec::new();
        }
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::GetSizes { paths, reply });
        rx.recv().unwrap_or_default()
    }

    /// Every (path, parent) edge. Used by full-tree audits (recompute,
    /// validate). Large; callers should treat the result as transient.
    pub fn all_edges(&self) -> Vec<(String, Option<String>)> {
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::AllEdges { reply });
        rx.recv().unwrap_or_default()
    }

    /// Every size row. Used by full-tree audits. Large; transient.
    pub fn all_sizes(&self) -> Vec<(String, SizeRow)> {
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::AllSizes { reply });
        rx.recv().unwrap_or_default()
    }

    /// Rebuild every directory total from its direct children, keeping
    /// measured (exact) totals authoritative. Runs in one SQL pass (no
    /// per-parent round trips) and returns the (path, size) pairs that
    /// changed, so the caller can update its cache and publish events.
    pub fn recompute_derived(&self) -> Vec<(String, u64)> {
        let (reply, rx) = channel();
        let _ = self.cmd.send(Msg::RecomputeDerived { reply });
        rx.recv().unwrap_or_default()
    }

    /// Remove direct child rows of `parent` (plus their subtrees) that are not
    /// in `children`, returning the bytes of the removed subtree. The worker
    /// commits the in-flight batch first, so the deletion observes every
    /// earlier write and is itself atomic with the batch commit.
    pub fn reconcile_children(&self, parent: &str, children: Vec<String>) -> u64 {
        let (reply, rx) = channel();
        if self
            .cmd
            .send(Msg::ReconcileChildren {
                parent: parent.to_string(),
                children,
                reply,
            })
            .is_err()
        {
            return 0;
        }
        rx.recv().unwrap_or_default()
    }
}

/// Node and size writes can arrive in either order. Each path occupies one
/// row. NULL is_dir means no node yet, NULL size means no measurement. Views
/// keep these semantics explicit for reads without duplicating paths on disk.
/// The fallback edge covers a scan root outside its parent's indexed scope.
const SCHEMA: &str = "
    CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
    CREATE TABLE live(path TEXT PRIMARY KEY, revision INTEGER NOT NULL,
        listing BLOB, at_ms INTEGER NOT NULL, rejected INTEGER NOT NULL) WITHOUT ROWID;
    CREATE TABLE entries (
        id INTEGER PRIMARY KEY,
        path TEXT UNIQUE NOT NULL,
        parent_id INTEGER,
        parent_path TEXT,
        is_dir INTEGER,
        purpose TEXT,
        size INTEGER,
        exact INTEGER,
        verified INTEGER,
        at_ms INTEGER,
        direct_files INTEGER NOT NULL DEFAULT 0,
        signature INTEGER
    );
    CREATE INDEX entries_parent ON entries(parent_id);
    CREATE INDEX entries_parent_path ON entries(parent_path) WHERE parent_path IS NOT NULL;
    CREATE VIEW nodes AS SELECT id,path,parent_id,parent_path,is_dir,purpose,size,exact,verified
        FROM entries WHERE is_dir IS NOT NULL;
    CREATE VIEW sizes AS SELECT path,size,exact,verified,at_ms,direct_files,signature
        FROM entries WHERE size IS NOT NULL;";

fn current_schema(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(rusqlite::Error::ToSqlConversionFailure(
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("folder index schema version {version} is newer than this build supports ({SCHEMA_VERSION})"),
            ).into(),
        ));
    }
    // An earlier v6 prototype used separate physical tables.
    Ok(version == SCHEMA_VERSION
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='entries')",
            [],
            |r| r.get::<_, bool>(0),
        )?)
}

fn init_schema(conn: &mut rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "PRAGMA synchronous=NORMAL; PRAGMA cache_size=-1024; PRAGMA temp_store=FILE;
         PRAGMA journal_size_limit={JOURNAL_SIZE_LIMIT_BYTES};"
    ))?;
    if current_schema(conn)? {
        return Ok(());
    }
    conn.execute_batch("PRAGMA journal_mode=WAL;")?;
    // Serialize competing openers and publish the whole schema in one commit.
    // A crash before commit leaves the old version eligible for another reset.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if current_schema(&tx)? {
        return Ok(());
    }
    tx.execute_batch(
        "DROP TABLE IF EXISTS nodes; DROP TABLE IF EXISTS sizes;
         DROP TABLE IF EXISTS live; DROP TABLE IF EXISTS meta;",
    )?;
    tx.execute_batch(SCHEMA)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    // Compact only the empty database. If interrupted the usual idle pass
    // can reclaim remaining pages without resetting the new generation.
    if conn.path().is_some_and(|p| !p.is_empty()) && page_stats(conn)?.1 > 0 {
        if let Err(err) = conn.execute_batch("VACUUM") {
            eprintln!("sift folder index: post-reset VACUUM failed: {err}");
        }
        checkpoint_truncate(conn);
    }
    Ok(())
}

/// Commit the in-flight transaction, answer a read from the connection, and
/// reopen the transaction. All worker-locals are passed as arguments because
/// `macro_rules!` resolves free identifiers at the definition site.
macro_rules! read_answer {
    ($conn:expr, $tx:expr, $stats:expr, $buffered:expr, $query:expr, $reply:expr) => {{
        if let Err(err) = $tx.commit() {
            record_write_error($stats, "commit before read", err);
        }
        let _ = $reply.send($query);
        $tx = match $conn.unchecked_transaction() {
            Ok(tx) => tx,
            Err(err) => {
                record_write_error($stats, "reopen transaction", err);
                return;
            }
        };
        $buffered = 0;
    }};
}

/// Own the connection until every sender disconnects (or a shutdown arrives).
/// Writes accumulate in one transaction and commit every [`MAX_DRAIN`] rows;
/// reads and dump chunks commit the in-flight transaction first so they
/// observe every earlier write.
fn worker_loop(
    conn: &rusqlite::Connection,
    rx: &Receiver<Msg>,
    stats: &WorkerStats,
    maintenance: &Arc<MaintenanceState>,
) {
    let mut tx = match conn.unchecked_transaction() {
        Ok(tx) => tx,
        Err(err) => {
            record_write_error(stats, "begin transaction", err);
            return;
        }
    };
    let mut buffered = 0usize;
    let mut dump_prepared = false;
    let mut acknowledged_errors = 0;
    let mut idle = IdleMaintenance::new();
    let file_backed = conn.path().is_some_and(|p| !p.is_empty());

    loop {
        let msg = match rx.recv_timeout(IDLE_TICK) {
            Ok(msg) => Some(msg),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break, // every sender dropped: the index is gone
        };
        // Deliver any finished async maintenance before handling new work.
        if let Some(report) = maintenance.take_result() {
            idle.finish(report);
        }
        if msg.is_none() {
            if !file_backed || dump_prepared || maintenance.is_active() {
                continue;
            }
            // Commit the open (deferred) transaction before touching the DB
            // for the due check: a read snapshot must not outlive the idle gap
            // or it would pin the WAL against checkpoints. With no pending
            // writes this commit is a no-op.
            if let Err(err) = tx.commit() {
                record_write_error(stats, "commit before maintenance", err);
            }
            let marker = meta_value(conn, "scan_at");
            let do_prune = idle.prune_pending || marker != idle.last_scan_at;
            if idle_due(conn, &idle, do_prune) {
                idle.pending_marker = Some(marker);
                let started = maintenance
                    .start(conn.path().unwrap_or("").to_owned(), false, do_prune)
                    .is_ok();
                if !started {
                    idle.pending_marker = None;
                    idle.prune_pending = true;
                }
            }
            tx = match conn.unchecked_transaction() {
                Ok(tx) => tx,
                Err(err) => {
                    record_write_error(stats, "reopen transaction", err);
                    return;
                }
            };
            buffered = 0;
            continue;
        }
        let msg = msg.unwrap();
        let writes = is_write_msg(&msg);
        if writes && maintenance.is_active() {
            maintenance.preempt_and_wait();
            if let Some(report) = maintenance.take_result() {
                idle.finish(report);
            }
        }
        match msg {
            Msg::Page {
                path,
                dirs,
                first,
                direct,
                reply,
            } => {
                let result = tx
                    .commit()
                    .and_then(|_| stage_page(conn, &path, dirs, first, direct));
                let _ = reply.send(
                    result
                        .map_err(|err| record_write_error(stats, "stream page", err))
                        .is_ok(),
                );
                tx = match conn.unchecked_transaction() {
                    Ok(t) => t,
                    Err(_) => return,
                };
                buffered = 0;
            }
            Msg::Signature(p, reply) => {
                read_answer!(
                    conn,
                    tx,
                    stats,
                    buffered,
                    conn.prepare_cached(
                        "SELECT signature,direct_files FROM sizes WHERE path=?1 AND exact AND verified",
                    )
                    .and_then(|mut stmt| stmt.query_row([p], |r| Ok((r.get(0)?, r.get(1)?))))
                    .ok(),
                    reply
                );
            }
            Msg::Live {
                signatures,
                summaries,
                updates,
                rejected,
                revision,
                reply,
            } => {
                let result = tx.commit().and_then(|_| {
                    let live = conn.unchecked_transaction()?;
                    let removed = write_live(
                        &live,
                        &signatures,
                        &summaries,
                        &updates,
                        &rejected,
                        revision,
                    )?;
                    live.commit()?;
                    Ok(removed)
                });
                let _ = reply.send(match result {
                    Ok(v) => Some(v),
                    Err(e) => {
                        record_write_error(stats, "live batch", e);
                        None
                    }
                });
                tx = match conn.unchecked_transaction() {
                    Ok(t) => t,
                    Err(_) => return,
                };
                buffered = 0;
            }
            Msg::Rejected(reply) => {
                read_answer!(
                    conn,
                    tx,
                    stats,
                    buffered,
                    conn.prepare("SELECT path FROM live WHERE rejected=1")
                        .and_then(|mut q| {
                            q.query_map([], |r| r.get(0))?
                                .collect::<rusqlite::Result<HashSet<String>>>()
                        })
                        .unwrap_or_default(),
                    reply
                );
            }
            Msg::Revision(reply) => {
                read_answer!(
                    conn,
                    tx,
                    stats,
                    buffered,
                    conn.query_row(
                        "SELECT CAST(value AS INTEGER) FROM meta WHERE key='revision'",
                        [],
                        |r| r.get(0)
                    )
                    .unwrap_or(0),
                    reply
                );
            }
            Msg::LiveListing(p, reply) => {
                read_answer!(conn,tx,stats,buffered,conn.query_row("SELECT listing,at_ms,revision FROM live WHERE path=?1 AND listing IS NOT NULL",[p],|r|Ok((r.get::<_,Vec<u8>>(0)?,r.get(1)?,r.get(2)?))).ok().and_then(|(b,t,v)|Some((serde_json::from_slice(&b).ok()?,t,v))),reply);
            }
            Msg::ForgetLive(p) => {
                let result = match p {
                    Some(p) => tx.execute("DELETE FROM live WHERE path=?1", [p]),
                    None => tx.execute("DELETE FROM live", []),
                };
                if let Err(e) = result {
                    record_write_error(stats, "discard old listing", e);
                }
                buffered += 1;
            }
            Msg::UpsertNodes { rows, reply } => {
                if let Err(err) = upsert_nodes(&tx, &rows) {
                    record_write_error(stats, "upsert nodes", err);
                }
                buffered += rows.len();
                let _ = reply.send(rows);
            }
            Msg::UpsertSizes { rows, reply } => {
                if let Err(err) = upsert_sizes(&tx, &rows) {
                    record_write_error(stats, "upsert sizes", err);
                }
                buffered += rows.len();
                let _ = reply.send(rows);
            }
            Msg::DeleteSizes(paths) => {
                if let Err(err) = delete_sizes(&tx, &paths) {
                    record_write_error(stats, "delete sizes", err);
                }
                buffered += paths.len();
            }
            Msg::Clear { reply } => {
                if let Err(err) = tx.commit() {
                    record_write_error(stats, "commit before clear", err);
                }
                let result = clear_all(conn);
                let _ = reply.send(result);
                tx = match conn.unchecked_transaction() {
                    Ok(tx) => tx,
                    Err(err) => {
                        record_write_error(stats, "reopen transaction", err);
                        return;
                    }
                };
                buffered = 0;
            }
            Msg::Barrier(reply) => {
                if let Err(err) = tx.commit() {
                    record_write_error(stats, "revision commit", err);
                }
                let errors = stats.failed_writes.load(Ordering::Acquire);
                let _ = reply.send(errors == acknowledged_errors);
                acknowledged_errors = errors;
                tx = match conn.unchecked_transaction() {
                    Ok(tx) => tx,
                    Err(err) => {
                        record_write_error(stats, "reopen transaction", err);
                        return;
                    }
                };
                buffered = 0;
            }
            Msg::IsComplete { reply } => {
                if let Err(err) = tx.commit() {
                    record_write_error(stats, "commit before is_complete", err);
                }
                let complete = is_complete(conn).unwrap_or(false);
                let _ = reply.send(complete);
                tx = match conn.unchecked_transaction() {
                    Ok(tx) => tx,
                    Err(err) => {
                        record_write_error(stats, "reopen transaction", err);
                        return;
                    }
                };
                buffered = 0;
            }
            Msg::HasRows { reply } => {
                if let Err(err) = tx.commit() {
                    record_write_error(stats, "commit before has_rows", err);
                }
                let rows = has_rows(conn).unwrap_or(false);
                let _ = reply.send(rows);
                tx = match conn.unchecked_transaction() {
                    Ok(tx) => tx,
                    Err(err) => {
                        record_write_error(stats, "reopen transaction", err);
                        return;
                    }
                };
                buffered = 0;
            }
            Msg::Counts { reply } => {
                if let Err(err) = tx.commit() {
                    record_write_error(stats, "commit before counts", err);
                }
                let counts = counts(conn).unwrap_or((0, 0));
                let _ = reply.send(counts);
                tx = match conn.unchecked_transaction() {
                    Ok(tx) => tx,
                    Err(err) => {
                        record_write_error(stats, "reopen transaction", err);
                        return;
                    }
                };
                buffered = 0;
            }
            Msg::GetNode { path, reply } => {
                read_answer!(conn, tx, stats, buffered, get_node(conn, &path), reply);
            }
            Msg::GetSize { path, reply } => {
                read_answer!(conn, tx, stats, buffered, get_size(conn, &path), reply);
            }
            Msg::GetChildren { path, reply } => {
                read_answer!(conn, tx, stats, buffered, get_children(conn, &path), reply);
            }
            Msg::GetSizes { paths, reply } => {
                read_answer!(conn, tx, stats, buffered, get_sizes(conn, &paths), reply);
            }
            Msg::AllEdges { reply } => {
                read_answer!(conn, tx, stats, buffered, all_edges(conn), reply);
            }
            Msg::AllSizes { reply } => {
                read_answer!(conn, tx, stats, buffered, all_sizes(conn), reply);
            }
            Msg::RecomputeDerived { reply } => {
                if let Err(err) = tx.commit() {
                    record_write_error(stats, "commit before recompute", err);
                }
                let changed = recompute_derived(conn).unwrap_or_else(|err| {
                    record_write_error(stats, "recompute", err);
                    Vec::new()
                });
                let _ = reply.send(changed);
                tx = match conn.unchecked_transaction() {
                    Ok(tx) => tx,
                    Err(err) => {
                        record_write_error(stats, "reopen transaction", err);
                        return;
                    }
                };
                buffered = 0;
            }
            Msg::ReconcileChildren {
                parent,
                children,
                reply,
            } => {
                if let Err(err) = tx.commit() {
                    record_write_error(stats, "commit before reconcile", err);
                }
                let removed = match reconcile_children(conn, &parent, &children) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        record_write_error(stats, "reconcile children", err);
                        0
                    }
                };
                let _ = reply.send(removed);
                tx = match conn.unchecked_transaction() {
                    Ok(tx) => tx,
                    Err(err) => {
                        record_write_error(stats, "reopen transaction", err);
                        return;
                    }
                };
                buffered = 0;
            }
            Msg::DeleteSubtree { path, reply } => {
                if let Err(err) = tx.commit() {
                    record_write_error(stats, "commit before delete_subtree", err);
                }
                let deleted = (|| -> rusqlite::Result<_> {
                    let txn = conn.unchecked_transaction()?;
                    let paths = delete_subtree(&txn, &path)?;
                    txn.commit()?;
                    Ok(paths)
                })()
                .unwrap_or_else(|err| {
                    record_write_error(stats, "delete subtree", err);
                    Vec::new()
                });
                let _ = reply.send(deleted);
                tx = match conn.unchecked_transaction() {
                    Ok(tx) => tx,
                    Err(err) => {
                        record_write_error(stats, "reopen transaction", err);
                        return;
                    }
                };
                buffered = 0;
            }
            Msg::DumpChunk { nodes, sizes, ack } => {
                // Each paced chunk commits on its own so the ack is a real
                // durability signal (the caller swaps only after the dump).
                // Chunks land in unindexed staging tables: appends stay fast
                // regardless of arrival order (the tree maps come out in hash
                // order), and the bulk `INSERT ... SELECT ... ORDER BY path`
                // in `finish_dump` feeds the indexed tables sequentially, which
                // keeps random-order B-tree page splits out of the dump.
                if !dump_prepared {
                    if let Err(err) = conn.execute_batch(
                        "DROP TABLE IF EXISTS staging_nodes;\n\
                         CREATE TEMP TABLE staging_nodes(\n\
                             path TEXT, parent TEXT, is_dir INTEGER, purpose TEXT\n\
                         );\n\
                         DROP TABLE IF EXISTS staging_sizes;\n\
                         CREATE TEMP TABLE staging_sizes(\n\
                             path TEXT, size INTEGER, exact INTEGER,\n\
                             verified INTEGER, at_ms INTEGER, direct_files INTEGER\n\
                         );\n\
                         PRAGMA wal_autocheckpoint=0;\n\
                         PRAGMA cache_size=-100000;",
                    ) {
                        record_write_error(stats, "prepare dump", err);
                    }
                    dump_prepared = true;
                }
                if let Err(err) = tx.commit() {
                    record_write_error(stats, "commit before dump chunk", err);
                }
                let result = (|| -> rusqlite::Result<()> {
                    let chunk_tx = conn.unchecked_transaction()?;
                    stage_nodes(&chunk_tx, &nodes)?;
                    stage_sizes(&chunk_tx, &sizes)?;
                    chunk_tx.commit()?;
                    Ok(())
                })();
                if let Err(err) = result {
                    record_write_error(stats, "dump chunk", err);
                }
                let _ = ack.send(());
                tx = match conn.unchecked_transaction() {
                    Ok(tx) => tx,
                    Err(err) => {
                        record_write_error(stats, "reopen transaction", err);
                        return;
                    }
                };
                buffered = 0;
            }
            Msg::DumpDone { reply } => {
                if let Err(err) = tx.commit() {
                    record_write_error(stats, "commit before dump done", err);
                }
                let result = finish_dump(conn);
                if let Err(err) = result {
                    record_write_error(stats, "finish dump", err);
                }
                let _ = reply.send(());
                dump_prepared = false;
                tx = match conn.unchecked_transaction() {
                    Ok(tx) => tx,
                    Err(err) => {
                        record_write_error(stats, "reopen transaction", err);
                        return;
                    }
                };
                buffered = 0;
            }
            Msg::Maintain {
                force_vacuum,
                reply,
            } => {
                let marker = meta_value(&tx, "scan_at");
                if let Err(err) = tx.commit() {
                    record_write_error(stats, "commit before maintenance", err);
                }
                let report = run_maintenance(conn, force_vacuum, true, now_ms_i64(), None);
                if report.prune_applied {
                    idle.last_scan_at = marker;
                }
                idle.finish(report.clone());
                let _ = reply.send(report);
                tx = match conn.unchecked_transaction() {
                    Ok(tx) => tx,
                    Err(err) => {
                        record_write_error(stats, "reopen transaction", err);
                        return;
                    }
                };
                buffered = 0;
            }
        }

        if buffered >= MAX_DRAIN {
            if let Err(err) = tx.commit() {
                record_write_error(stats, "commit batch", err);
            }
            tx = match conn.unchecked_transaction() {
                Ok(tx) => tx,
                Err(err) => {
                    record_write_error(stats, "reopen transaction", err);
                    return;
                }
            };
            buffered = 0;
        }
    }

    if let Err(err) = tx.commit() {
        record_write_error(stats, "commit", err);
    }
}

/// Idle-period bookkeeping for the background writer. Only timers and the last
/// observed scan marker live here; the connection itself stays owned by the
/// worker thread.
struct IdleMaintenance {
    last_scan_at: Option<String>,
    pending_marker: Option<Option<String>>,
    prune_pending: bool,
    last_vacuum: Option<Instant>,
}

impl IdleMaintenance {
    fn new() -> Self {
        Self {
            last_scan_at: None,
            pending_marker: None,
            prune_pending: true,
            last_vacuum: None,
        }
    }

    fn vacuum_allowed(&self) -> bool {
        self.last_vacuum
            .map_or(true, |last| last.elapsed() >= VACUUM_COOLDOWN)
    }

    /// Record the result of a maintenance pass (inline or async). A pass
    /// interrupted before pruning keeps `prune_pending` and the old marker so
    /// it is retried on the next quiet gap.
    fn finish(&mut self, report: MaintenanceReport) {
        if report.prune_applied {
            self.prune_pending = false;
            if let Some(marker) = self.pending_marker.take() {
                self.last_scan_at = marker;
            }
        } else {
            self.pending_marker = None;
        }
        if report.vacuumed {
            self.last_vacuum = Some(Instant::now());
        }
    }
}

/// Shared state between the writer thread and a short-lived maintenance
/// worker. Maintenance runs on its own connection so reads stay responsive
/// during a rebuild; any write (or a new scan) interrupts it cleanly.
struct MaintenanceState {
    active: AtomicBool,
    preempt: AtomicBool,
    interrupt: Mutex<Option<rusqlite::InterruptHandle>>,
    result: Mutex<Option<MaintenanceReport>>,
}

impl MaintenanceState {
    fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            preempt: AtomicBool::new(false),
            interrupt: Mutex::new(None),
            result: Mutex::new(None),
        }
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn take_result(&self) -> Option<MaintenanceReport> {
        if self.is_active() {
            return None;
        }
        self.result.lock().unwrap().take()
    }

    /// Interrupt an in-flight pass and wait briefly for its connection to
    /// close. Used before writes and new scans acquire the write lock.
    fn preempt_and_wait(&self) {
        if !self.is_active() {
            return;
        }
        self.preempt.store(true, Ordering::Release);
        if let Some(handle) = self.interrupt.lock().unwrap().as_ref() {
            handle.interrupt();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.is_active() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn start(
        self: &Arc<Self>,
        path: String,
        force_vacuum: bool,
        prune: bool,
    ) -> Result<(), String> {
        if self
            .active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err("maintenance already active".into());
        }
        self.preempt.store(false, Ordering::Release);
        *self.result.lock().unwrap() = None;
        let state = Arc::clone(self);
        std::thread::Builder::new()
            .name("sift-folder-db-maint".into())
            .spawn(move || {
                let report = (|| {
                    let Ok(conn) = rusqlite::Connection::open(&path) else {
                        return MaintenanceReport::default();
                    };
                    let _ = conn.execute_batch(
                        "PRAGMA synchronous=NORMAL; PRAGMA cache_size=-1024;\n\
                         PRAGMA temp_store=FILE; PRAGMA busy_timeout=0;",
                    );
                    let handle = conn.get_interrupt_handle();
                    *state.interrupt.lock().unwrap() = Some(handle);
                    if state.preempt.load(Ordering::Acquire) {
                        if let Some(handle) = state.interrupt.lock().unwrap().as_ref() {
                            handle.interrupt();
                        }
                    }
                    let report = run_maintenance(
                        &conn,
                        force_vacuum,
                        prune,
                        now_ms_i64(),
                        Some(&state.preempt),
                    );
                    *state.interrupt.lock().unwrap() = None;
                    report
                })();
                *state.result.lock().unwrap() = Some(report);
                state.active.store(false, Ordering::Release);
            })
            .map(|_| ())
            .map_err(|err| {
                self.active.store(false, Ordering::Release);
                err.to_string()
            })
    }
}

fn is_write_msg(msg: &Msg) -> bool {
    matches!(
        msg,
        Msg::Page { .. }
            | Msg::Live { .. }
            | Msg::ForgetLive(_)
            | Msg::UpsertNodes { .. }
            | Msg::UpsertSizes { .. }
            | Msg::DeleteSizes(_)
            | Msg::Clear { .. }
            | Msg::RecomputeDerived { .. }
            | Msg::ReconcileChildren { .. }
            | Msg::DeleteSubtree { .. }
            | Msg::DumpChunk { .. }
            | Msg::DumpDone { .. }
            | Msg::Maintain { .. }
    )
}

/// Whether the worker should wake its connection for housekeeping: a pending
/// prune/scan marker, a WAL that grew large, or a freelist that justifies a
/// VACUUM (subject to cooldown).
fn idle_due(conn: &rusqlite::Connection, idle: &IdleMaintenance, do_prune: bool) -> bool {
    if do_prune {
        return true;
    }
    let wal_bytes = conn
        .path()
        .map(|p| format!("{p}-wal"))
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    if wal_bytes >= WAL_CHECKPOINT_MIN_BYTES {
        return true;
    }
    let (page_count, freelist, page_size) = page_stats(conn).unwrap_or((0, 0, 0));
    should_vacuum(page_count, freelist, page_size) && idle.vacuum_allowed()
}

fn meta_value(conn: &rusqlite::Connection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
        .ok()
}

fn page_stats(conn: &rusqlite::Connection) -> rusqlite::Result<(u64, u64, u64)> {
    let page_count: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    let freelist: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    Ok((
        page_count.max(0) as u64,
        freelist.max(0) as u64,
        page_size.max(0) as u64,
    ))
}

fn should_vacuum(page_count: u64, freelist: u64, page_size: u64) -> bool {
    if page_count == 0 || page_size == 0 || freelist == 0 {
        return false;
    }
    let free_bytes = freelist.saturating_mul(page_size);
    free_bytes >= VACUUM_MIN_FREE_BYTES
        && freelist.saturating_mul(VACUUM_MIN_FREE_RATIO) >= page_count
}

fn is_busy(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::DatabaseBusy
                || code.code == rusqlite::ErrorCode::DatabaseLocked
    )
}

fn is_interrupt(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::OperationInterrupted
    )
}

/// Merge the WAL into the main database and truncate the `-wal` file. Returns
/// true only when the checkpoint was not blocked by another connection and the
/// file is actually gone/empty afterward.
fn checkpoint_truncate(conn: &rusqlite::Connection) -> bool {
    let Some(path) = conn.path().filter(|p| !p.is_empty()) else {
        return false;
    };
    let result = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    });
    let Ok((busy, _log, _checkpointed)) = result else {
        return false;
    };
    if busy != 0 {
        return false;
    }
    let wal_path = format!("{path}-wal");
    std::fs::metadata(wal_path)
        .map(|m| m.len() == 0)
        .unwrap_or(true)
}

struct PruneCounts {
    nodes: u64,
    sizes: u64,
    live: u64,
}

/// Give Windows paths one separator spelling before doing string-boundary
/// checks in SQLite. Packed listings use `/`, while `Path::join` uses `\\`;
/// both spellings name the same path on Windows. On Unix, a backslash is a
/// legal filename character and must remain untouched.
pub(crate) fn normalize_scope_path(path: &str) -> String {
    if cfg!(windows) {
        let normalized = path.replace('/', "\\");
        let bytes = normalized.as_bytes();
        let is_drive_root = bytes.len() == 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\';
        if normalized == "\\" || is_drive_root {
            normalized
        } else {
            normalized.trim_end_matches('\\').to_owned()
        }
    } else {
        path.to_owned()
    }
}

pub(crate) fn scope_path_prefix(root: &str) -> String {
    let normalized = normalize_scope_path(root);
    let separator = if cfg!(windows) { '\\' } else { '/' };
    format!("{}{}", normalized.trim_end_matches(separator), separator)
}

fn path_key_expression(column: &str) -> String {
    if cfg!(windows) {
        let replaced = format!("replace({column},'/',char(92))");
        format!(
            "CASE WHEN {replaced}=char(92)\n\
             OR (length({replaced})=3 AND substr({replaced},1,1) GLOB '[A-Za-z]'\n\
                 AND substr({replaced},2,1)=':' AND substr({replaced},3,1)=char(92))\n\
             THEN {replaced} ELSE rtrim({replaced},char(92)) END"
        )
    } else {
        column.to_owned()
    }
}

fn live_dangling_sql() -> String {
    format!(
        "DELETE FROM live WHERE rejected=0\n\
         AND NOT EXISTS (SELECT 1 FROM live_node_keys k WHERE k.path_key = {})",
        path_key_expression("live.path")
    )
}

/// Remove rows that are no longer part of the active index: paths outside the
/// recorded scan scope (plus its ancestors), unreachable/orphan subtrees,
/// size rows with no node, and watcher listings older than [`LIVE_LISTING_TTL_MS`].
/// Rejected rows under the active scope stay: they are cleanup-safety evidence.
fn prune_stale(conn: &rusqlite::Connection, now_ms: i64) -> rusqlite::Result<PruneCounts> {
    let tx = conn.unchecked_transaction()?;
    let mut counts = PruneCounts {
        nodes: 0,
        sizes: 0,
        live: 0,
    };
    let mut scope = meta_value(&tx, "root").filter(|root| !root.is_empty());
    let mut inferred = false;
    if scope.is_none() {
        // Legacy index created before the scan root was recorded: adopt the
        // sole root node (the common single-scope case) instead of guessing.
        let roots: Vec<String> = tx
            .prepare(
                "SELECT path FROM nodes WHERE parent_id IS NULL AND parent_path IS NULL LIMIT 2",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if roots.len() == 1 && !roots[0].is_empty() {
            scope = Some(roots[0].clone());
            inferred = true;
        }
    }
    tx.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS keep_ancestors(path TEXT PRIMARY KEY) WITHOUT ROWID;\n\
         DELETE FROM keep_ancestors;",
    )?;
    if let Some(root) = &scope {
        let normalized_root = normalize_scope_path(root);
        {
            let mut insert = tx.prepare("INSERT OR IGNORE INTO keep_ancestors VALUES(?1)")?;
            for ancestor in std::path::Path::new(root).ancestors() {
                if let Some(path) = ancestor.to_str() {
                    insert.execute([normalize_scope_path(path)])?;
                }
            }
        }
        if inferred {
            tx.execute(
                "INSERT INTO meta(key,value) VALUES('root',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [root],
            )?;
        }
        let is_fs_root = std::path::Path::new(root).parent().is_none();
        let prior_root = meta_value(&tx, "pruned_root").map(|path| normalize_scope_path(&path));
        let scope_changed = prior_root.as_deref() != Some(normalized_root.as_str());
        if !is_fs_root && scope_changed {
            // Normalize both the indexed path and the scope to Windows
            // separators, so mixed spellings at any path depth still share
            // one component boundary. Keep the Unix comparison byte-for-byte
            // so a literal backslash filename is never treated as a child.
            let prefix = scope_path_prefix(root);
            let path_expr = path_key_expression("path");
            let keep = format!(
                "({path_expr} IN (SELECT path FROM keep_ancestors)\n\
                 OR substr({path_expr},1,?1) = ?2)"
            );
            let scope_params = vec![
                rusqlite::types::Value::Integer(prefix.chars().count() as i64),
                rusqlite::types::Value::Text(prefix),
            ];
            // A surviving in-scope node whose parent is out of scope keeps
            // its parent path as a parent_path edge before the parent row is
            // deleted (v5 kept the parent text verbatim).
            tx.execute(
                &format!(
                    "UPDATE entries SET parent_path=(SELECT p.path FROM nodes p WHERE p.id=entries.parent_id),\n\
                         parent_id=NULL\n\
                     WHERE parent_id IS NOT NULL AND {keep}\n\
                       AND parent_id IN (SELECT id FROM nodes WHERE NOT {keep})"
                ),
                rusqlite::params_from_iter(scope_params.clone()),
            )?;
            let outside = format!("NOT {keep}");
            let (nodes, sizes) = tx.query_row(
                &format!("SELECT count(is_dir),count(size) FROM entries WHERE {outside}"),
                rusqlite::params_from_iter(scope_params.clone()),
                |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?)),
            )?;
            counts.nodes += nodes;
            counts.sizes += sizes;
            counts.live += tx.execute(
                &format!("DELETE FROM live WHERE {outside}"),
                rusqlite::params_from_iter(scope_params.clone()),
            )? as u64;
            tx.execute(
                &format!("DELETE FROM entries WHERE {outside}"),
                rusqlite::params_from_iter(scope_params.clone()),
            )?;
        }
        if scope_changed {
            tx.execute(
                "INSERT INTO meta(key,value) VALUES('pruned_root',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [normalized_root],
            )?;
        }
        // The full structural audit (sizes without nodes, missing-parent
        // subtrees) scans millions of rows, so run it once for legacy/upgraded
        // indexes rather than on every scan's maintenance pass. Normal deletes
        // remove subtrees atomically and cannot create these leftovers.
        let full_cleanup = meta_value(&tx, "prune_version").as_deref() != Some("1");
        if full_cleanup {
            // Size rows with no node left (and not an ancestor kept for totals)
            // are stale leftovers; they cannot answer a node/children query.
            let entry_path_key = path_key_expression("path");
            counts.sizes += tx.execute(
                &format!(
                    "DELETE FROM entries WHERE is_dir IS NULL AND {entry_path_key} NOT IN (SELECT path FROM keep_ancestors)"
                ),
                [],
            )? as u64;
            // Compute reachability by row ID while using normalized path keys
            // only for parent_path and alias edges. Deleting by path key would
            // remove every spelling of one Windows path, including reachable
            // rows written by a later scan.
            tx.execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS cleanup_node_keys(\n\
                     id INTEGER PRIMARY KEY, path_key TEXT NOT NULL, parent_id INTEGER, parent_key TEXT\n\
                 );\n\
                 CREATE INDEX IF NOT EXISTS cleanup_node_keys_path ON cleanup_node_keys(path_key);\n\
                 CREATE INDEX IF NOT EXISTS cleanup_node_keys_parent_id ON cleanup_node_keys(parent_id);\n\
                 CREATE INDEX IF NOT EXISTS cleanup_node_keys_parent_path ON cleanup_node_keys(parent_key);\n\
                 CREATE TEMP TABLE IF NOT EXISTS reachable_node_ids(id INTEGER PRIMARY KEY);\n\
                 CREATE TEMP TABLE IF NOT EXISTS prune_node_ids(id INTEGER PRIMARY KEY);\n\
                 DELETE FROM cleanup_node_keys;\n\
                 DELETE FROM reachable_node_ids;\n\
                 DELETE FROM prune_node_ids;",
            )?;
            tx.execute(
                &format!(
                    "INSERT INTO cleanup_node_keys(id,path_key,parent_id,parent_key)\n\
                     SELECT n.id,{},n.parent_id,{} FROM nodes n",
                    path_key_expression("n.path"),
                    path_key_expression("n.parent_path")
                ),
                [],
            )?;
            // A row is a reachability anchor if it is on the active scan root's
            // ancestor chain or is a legacy parentless root. Alias rows then
            // inherit reachability in both directions so a later spelling
            // cannot make its earlier row, subtree, or rejection look orphaned.
            tx.execute(
                &format!(
                    "WITH RECURSIVE reachable(id,path_key) AS (\n\
                         SELECT k.id,k.path_key FROM cleanup_node_keys k\n\
                         WHERE k.path_key IN (SELECT path FROM keep_ancestors)\n\
                            OR (k.parent_id IS NULL AND k.parent_key IS NULL)\n\
                         UNION\n\
                         SELECT child.id,child.path_key FROM cleanup_node_keys child\n\
                           JOIN reachable parent ON child.parent_id=parent.id\n\
                         UNION\n\
                         SELECT child.id,child.path_key FROM cleanup_node_keys child\n\
                           JOIN reachable parent ON child.parent_key=parent.path_key\n\
                         UNION\n\
                         SELECT alias.id,alias.path_key FROM cleanup_node_keys alias\n\
                           JOIN reachable parent ON alias.path_key=parent.path_key\n\
                     )\n\
                     INSERT OR IGNORE INTO reachable_node_ids SELECT id FROM reachable"
                ),
                [],
            )?;
            let orphan_rows: u64 = tx.query_row(
                "SELECT count(*) FROM cleanup_node_keys k\n\
                 WHERE NOT EXISTS(SELECT 1 FROM reachable_node_ids r WHERE r.id=k.id)",
                [],
                |row| row.get(0),
            )?;
            if orphan_rows > 0 {
                tx.execute(
                    "INSERT INTO prune_node_ids\n\
                     SELECT k.id FROM cleanup_node_keys k\n\
                     WHERE NOT EXISTS(SELECT 1 FROM reachable_node_ids r WHERE r.id=k.id)",
                    [],
                )?;
                let path_key = path_key_expression("live.path");
                let orphan_live = tx.execute(
                    &format!(
                        "DELETE FROM live WHERE EXISTS(\n\
                             SELECT 1 FROM cleanup_node_keys k JOIN prune_node_ids p ON p.id=k.id\n\
                             WHERE k.path_key={path_key})\n\
                         AND NOT EXISTS(\n\
                             SELECT 1 FROM cleanup_node_keys k JOIN reachable_node_ids r ON r.id=k.id\n\
                             WHERE k.path_key={path_key})"
                    ),
                    [],
                )? as u64;
                let orphan_sizes: u64 = tx.query_row(
                    "SELECT count(e.size) FROM entries e JOIN prune_node_ids p ON p.id=e.id",
                    [],
                    |row| row.get(0),
                )?;
                let orphan_nodes = tx.execute(
                    "DELETE FROM entries WHERE id IN (SELECT id FROM prune_node_ids)",
                    [],
                )? as u64;
                counts.live += orphan_live;
                counts.sizes += orphan_sizes;
                counts.nodes += orphan_nodes;
            }
            tx.execute(
                "INSERT INTO meta(key,value) VALUES('prune_version','1') ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [],
            )?;
        }
    }
    // Live listing rows are a bounded read-through cache. Rejected rows are
    // intentionally excluded: they carry the cleanup-safety gate.
    let cutoff = now_ms.saturating_sub(LIVE_LISTING_TTL_MS);
    let live_cutoff =
        tx.execute("DELETE FROM live WHERE rejected=0 AND at_ms < ?1", [cutoff])? as u64;
    let live_dangling = if scope.is_some() {
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS live_node_keys(path_key TEXT PRIMARY KEY) WITHOUT ROWID;\n\
             DELETE FROM live_node_keys;",
        )?;
        tx.execute(
            &format!(
                "INSERT OR IGNORE INTO live_node_keys SELECT {} FROM nodes n",
                path_key_expression("n.path")
            ),
            [],
        )?;
        tx.execute(&live_dangling_sql(), [])? as u64
    } else {
        0
    };
    counts.live += live_cutoff + live_dangling;
    tx.commit()?;
    Ok(counts)
}

/// One maintenance pass. Must be called with no open transaction on `conn`.
/// Pruning and VACUUM are best-effort when another connection (an active scan)
/// holds the write lock; the caller retries after the next quiet period.
fn run_maintenance(
    conn: &rusqlite::Connection,
    force_vacuum: bool,
    prune: bool,
    now_ms: i64,
    cancel: Option<&AtomicBool>,
) -> MaintenanceReport {
    let cancelled = || cancel.is_some_and(|flag| flag.load(Ordering::Acquire));
    let mut report = MaintenanceReport::default();
    if prune && !cancelled() {
        match prune_stale(conn, now_ms) {
            Ok(counts) => {
                report.prune_applied = true;
                report.pruned_nodes = counts.nodes;
                report.pruned_sizes = counts.sizes;
                report.pruned_live = counts.live;
            }
            Err(err) if is_busy(&err) || is_interrupt(&err) => {
                if is_interrupt(&err) || cancelled() {
                    return report;
                }
            }
            Err(err) => eprintln!("sift folder index: prune failed: {err}"),
        }
    }
    if cancelled() {
        return report;
    }
    let file_backed = conn.path().is_some_and(|p| !p.is_empty());
    if file_backed {
        // A clean checkpoint reset becomes the WAL high-water mark; truncate
        // it explicitly so a single huge scan transaction cannot pin 1+ GiB.
        report.wal_truncated = checkpoint_truncate(conn);
    }
    if cancelled() {
        return report;
    }
    let (page_count, freelist, page_size) = page_stats(conn).unwrap_or((0, 0, 4096));
    if force_vacuum || should_vacuum(page_count, freelist, page_size) {
        match conn.execute_batch("VACUUM") {
            Ok(()) => {
                report.vacuumed = true;
                if file_backed {
                    let _ = checkpoint_truncate(conn);
                }
            }
            Err(err) if is_busy(&err) || is_interrupt(&err) => {}
            Err(err) => eprintln!("sift folder index: VACUUM failed: {err}"),
        }
    }
    let (page_count, freelist, _) = page_stats(conn).unwrap_or((page_count, freelist, page_size));
    report.page_count = page_count;
    report.freelist_count = freelist;
    report.file_bytes = conn
        .path()
        .filter(|p| !p.is_empty())
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    report
}

/// Log and record one background write failure.
fn record_write_error(stats: &WorkerStats, stage: &str, err: rusqlite::Error) {
    eprintln!("sift folder index: write failed during {stage}: {err}");
    stats.failed_writes.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut last) = stats.last_error.lock() {
        *last = Some(err.to_string());
    }
}

pub(crate) fn node_id(conn: &rusqlite::Connection, path: &str) -> rusqlite::Result<Option<i64>> {
    conn.prepare_cached("SELECT id FROM nodes WHERE path=?1")?
        .query_row([path], |r| r.get(0))
        .optional()
}

fn upsert_nodes(tx: &rusqlite::Transaction<'_>, rows: &[NodeRow]) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO entries(path,parent_id,parent_path,is_dir,purpose)
         VALUES (?1,?2,?3,?4,?5)
         ON CONFLICT(path) DO UPDATE SET parent_id=excluded.parent_id,
             parent_path=excluded.parent_path, is_dir=excluded.is_dir, purpose=excluded.purpose",
    )?;
    // Most rows in a batch are siblings. Cache only resolved ids because
    // a missing parent can arrive later in the same batch.
    let mut parents = HashMap::new();
    for row in rows {
        let (parent_id, parent_path) = match row.parent.as_deref() {
            None => (None, None),
            Some(parent) => match parents.get(parent) {
                Some(&id) => (Some(id), None),
                None => match node_id(tx, parent)? {
                    Some(id) => {
                        parents.insert(parent, id);
                        (Some(id), None)
                    }
                    None => (None, Some(parent)),
                },
            },
        };
        stmt.execute(rusqlite::params![
            row.path,
            parent_id,
            parent_path,
            row.is_dir as i64,
            row.purpose,
        ])?;
    }
    Ok(())
}

fn upsert_sizes(tx: &rusqlite::Transaction<'_>, rows: &[SizeRow]) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO entries(path, size, exact, verified, at_ms, direct_files) VALUES (?1,?2,?3,?4,?5,?6)\n\
         ON CONFLICT(path) DO UPDATE SET size=excluded.size, exact=excluded.exact,\n\
         verified=excluded.verified, at_ms=excluded.at_ms,\n\
         direct_files=excluded.direct_files,
         signature=CASE WHEN entries.exact AND entries.verified AND excluded.exact AND excluded.verified
                        THEN entries.signature END",
    )?;
    for row in rows {
        stmt.execute(rusqlite::params![
            row.path,
            row.size as i64,
            row.exact as i64,
            row.verified as i64,
            row.at_ms,
            row.direct_files as i64,
        ])?;
    }
    Ok(())
}

/// Removing a measurement must not erase its edge or purpose.
pub(crate) fn forget_size(conn: &rusqlite::Connection, path: &str) -> rusqlite::Result<()> {
    conn.prepare_cached("DELETE FROM entries WHERE path=?1 AND is_dir IS NULL")?
        .execute([path])?;
    conn.prepare_cached(
        "UPDATE entries SET size=NULL,exact=NULL,verified=NULL,at_ms=NULL,direct_files=0,signature=NULL
         WHERE path=?1 AND size IS NOT NULL",
    )?.execute([path])?;
    Ok(())
}

fn delete_sizes(tx: &rusqlite::Transaction<'_>, paths: &[String]) -> rusqlite::Result<()> {
    for path in paths {
        forget_size(tx, path)?;
    }
    Ok(())
}

fn clear_all(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(
        "DELETE FROM entries; DELETE FROM live; DELETE FROM meta WHERE key!='revision';\n\
         DROP TABLE IF EXISTS staging_nodes; DROP TABLE IF EXISTS staging_sizes;\n\
         INSERT INTO meta(key, value) VALUES ('completed', '0');",
    )
    .map_err(|err| err.to_string())
}

fn is_complete(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    let completed: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key='completed'", [], |row| {
            row.get(0)
        })
        .ok();
    if completed.as_deref() != Some("1") {
        return Ok(false);
    }
    has_rows(conn)
}

fn has_rows(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    let has_nodes: i64 =
        conn.query_row("SELECT EXISTS(SELECT 1 FROM nodes LIMIT 1)", [], |row| {
            row.get(0)
        })?;
    Ok(has_nodes != 0)
}

fn counts(conn: &rusqlite::Connection) -> rusqlite::Result<(u64, u64)> {
    conn.query_row(
        "SELECT count(is_dir), count(size) FROM entries",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

fn node_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<NodeRow> {
    Ok(NodeRow {
        path: row.get(0)?,
        parent: row.get(1)?,
        is_dir: row.get::<_, i64>(2)? != 0,
        purpose: row.get(3)?,
    })
}

fn size_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SizeRow> {
    Ok(SizeRow {
        path: row.get(0)?,
        size: row.get::<_, i64>(1)? as u64,
        exact: row.get::<_, i64>(2)? != 0,
        verified: row.get::<_, i64>(3)? != 0,
        at_ms: row.get(4)?,
        direct_files: row.get::<_, i64>(5)? as u64,
    })
}

fn get_node(conn: &rusqlite::Connection, path: &str) -> Option<NodeRow> {
    let sql = "SELECT n.path, COALESCE(p.path,n.parent_path), n.is_dir, n.purpose
         FROM nodes n LEFT JOIN nodes p ON p.id=n.parent_id WHERE n.path=?1";
    conn.prepare_cached(sql)
        .ok()?
        .query_row([path], node_row)
        .ok()
}

fn get_size(conn: &rusqlite::Connection, path: &str) -> Option<SizeRow> {
    conn.prepare_cached(
        "SELECT path, size, exact, verified, at_ms, direct_files FROM sizes WHERE path=?1",
    )
    .ok()?
    .query_row([path], size_row)
    .ok()
}

fn get_children(conn: &rusqlite::Connection, path: &str) -> Vec<(NodeRow, bool)> {
    let sql = "SELECT n.path,?1,n.is_dir,n.purpose,
                NOT EXISTS(SELECT 1 FROM nodes c WHERE c.parent_id=n.id OR c.parent_path=n.path)
         FROM nodes n
         WHERE n.parent_id=(SELECT id FROM nodes WHERE path=?1) OR n.parent_path=?1";
    let Ok(mut stmt) = conn.prepare_cached(sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([path], |r| Ok((node_row(r)?, r.get(4)?))) else {
        return Vec::new();
    };
    rows.filter_map(|row| row.ok()).collect()
}

/// Size rows for a path list. Chunked IN-lists stay under SQLite's parameter
/// limit; one query per chunk, never one per path.
fn get_sizes(conn: &rusqlite::Connection, paths: &[String]) -> Vec<(String, SizeRow)> {
    const MAX_IN: usize = 500;
    let mut out = Vec::with_capacity(paths.len());
    for chunk in paths.chunks(MAX_IN) {
        let mut sql = String::from(
            "SELECT path, size, exact, verified, at_ms, direct_files FROM sizes WHERE path IN (",
        );
        for i in 0..chunk.len() {
            if i > 0 {
                sql.push(',');
            }
            sql.push('?');
        }
        sql.push(')');
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return out;
        };
        let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), size_row) else {
            return out;
        };
        for row in rows.filter_map(|row| row.ok()) {
            out.push((row.path.clone(), row));
        }
    }
    out
}

fn all_edges(conn: &rusqlite::Connection) -> Vec<(String, Option<String>)> {
    let sql = "SELECT n.path,COALESCE(p.path,n.parent_path)
         FROM nodes n LEFT JOIN nodes p ON p.id=n.parent_id";
    let Ok(mut stmt) = conn.prepare(sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    }) else {
        return Vec::new();
    };
    rows.filter_map(|row| row.ok()).collect()
}

fn all_sizes(conn: &rusqlite::Connection) -> Vec<(String, SizeRow)> {
    let Ok(mut stmt) =
        conn.prepare("SELECT path, size, exact, verified, at_ms, direct_files FROM sizes")
    else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], size_row) else {
        return Vec::new();
    };
    rows.filter_map(|row| row.ok())
        .map(|row| (row.path.clone(), row))
        .collect()
}

/// Delete a directory and every descendant. The recursive CTE walks the
/// parent edges; node and size rows are removed, and the deleted paths are
/// returned so the caller can purge its caches.
pub(crate) fn delete_subtree(
    conn: &rusqlite::Connection,
    path: &str,
) -> rusqlite::Result<Vec<String>> {
    // A missing root can still have a size, a live row or children with
    // fallback edges. Seed it even when its id is NULL, as v5 did.
    const CTE: &str = "WITH RECURSIVE sub(id, path) AS (
             SELECT (SELECT id FROM nodes WHERE path=?1), ?1
             UNION
             SELECT n.id, n.path FROM nodes n JOIN sub ON n.parent_id = sub.id
             UNION
             SELECT n.id, n.path FROM nodes n JOIN sub ON n.parent_path = sub.path
         )";
    let mut stmt = conn.prepare(&format!("{CTE} SELECT path FROM sub"))?;
    let deleted = stmt
        .query_map([path], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Live rows first: the CTE walks the node edges, which the entry delete
    // removes below.
    conn.execute(
        &format!("{CTE} DELETE FROM live WHERE path IN (SELECT path FROM sub)"),
        [path],
    )?;
    conn.execute(
        &format!("{CTE} DELETE FROM entries WHERE path IN (SELECT path FROM sub)"),
        [path],
    )?;
    Ok(deleted)
}

/// Rebuild every directory total from its direct children, then iterate
/// bottom-up until the totals stop changing.
///
/// Measured (exact) totals are authoritative and normally untouched. They are
/// repaired only when they *under-count*: a measured total includes the
/// directory's direct files, so with every child sized, a stored value below
/// `direct_files + sum(children)` is by definition a corrupt/under-counted
/// total (a journal-resumed scan can close a parent before its late child
/// bytes arrive — including the 4096 == 4096 case where the stored total only
/// equals the child sum because the direct files were never folded in). It is
/// healed to the computed total as a derived row. Missing and derived parents
/// always become `direct_files + sum(children)`, so a directory never loses
/// its own files to a child-only sum.
///
/// A single SQL pass computes every parent from the *current* rows, so a
/// child healed in the same pass would not be visible to its parent yet; the
/// fixpoint loop re-runs the statement until no row changes (at most the tree
/// depth iterations, and empty/stable trees exit after one pass).
fn recompute_derived(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<(String, u64)>> {
    let tx = conn.unchecked_transaction()?;
    let changed = recompute_in_transaction(&tx)?;
    tx.commit()?;
    Ok(changed)
}

/// Refresh only existing ancestors outside this scan, nearest first. Even
/// equal totals cannot prove that direct files and siblings are current.
/// Invalidate the listing signature too, so a later watcher audit must read
/// the directory before it can certify that baseline again.
pub(crate) fn refresh_scan_ancestors(
    conn: &rusqlite::Connection,
    root: &std::path::Path,
) -> rusqlite::Result<()> {
    for parent in root.ancestors().skip(1) {
        let path = parent.to_str().ok_or(rusqlite::Error::InvalidQuery)?;
        let pid = node_id(conn, path)?;
        conn.prepare_cached(
            "UPDATE entries SET exact=0,verified=0,signature=NULL,
                size=direct_files + (SELECT COALESCE(SUM(n.size),0)
                    FROM nodes n
                    WHERE (n.parent_id=?1 OR n.parent_path=?2)
                      AND n.path NOT IN ('/System/Volumes/Data','/System/Volumes/Data/'))
             WHERE path=?2 AND size IS NOT NULL",
        )?
        .execute(rusqlite::params![pid, path])?;
        conn.prepare_cached("DELETE FROM live WHERE path=?1 AND rejected=0")?
            .execute([path])?;
    }
    Ok(())
}

fn recompute_in_transaction(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<(String, u64)>> {
    const STATEMENT: &str = "WITH sums AS (\n\
             SELECT COALESCE(p.path, n.parent_path) AS par,\n\
                    COALESCE(SUM(n.size), 0) AS total,\n\
                    COALESCE((SELECT direct_files FROM sizes WHERE path = COALESCE(p.path, n.parent_path)), 0) AS parent_direct,\n\
                    COUNT(*) - COUNT(n.size) AS missing\n\
             FROM nodes n\n\
             LEFT JOIN nodes p ON p.id = n.parent_id\n\
             WHERE (n.parent_id IS NOT NULL OR n.parent_path IS NOT NULL)\n\
               AND n.path NOT IN ('/System/Volumes/Data', '/System/Volumes/Data/')\n\
             GROUP BY COALESCE(p.path, n.parent_path)\n\
         )\n\
         SELECT sums.par, sums.total + sums.parent_direct AS computed\n\
         FROM sums\n\
         WHERE sums.par IS NOT NULL\n\
           AND NOT EXISTS(SELECT 1 FROM live WHERE path=sums.par AND rejected=1) AND (NOT EXISTS (SELECT 1 FROM sizes WHERE sizes.path = sums.par)\n\
            OR EXISTS (SELECT 1 FROM sizes WHERE sizes.path = sums.par\n\
                       AND sizes.exact = 0 AND sizes.size != sums.total + sums.parent_direct)\n\
            OR (sums.missing = 0\n\
                AND EXISTS (SELECT 1 FROM sizes WHERE sizes.path = sums.par\n\
                            AND sizes.exact = 1\n\
                            AND sizes.size < sums.total + sums.parent_direct)))";
    let mut changed = Vec::new();
    loop {
        let mut select = conn.prepare(STATEMENT)?;
        let rows = select.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        })?;
        let mut batch: Vec<(String, u64)> = Vec::new();
        for row in rows {
            let (path, size) = row?;
            batch.push((path, size));
        }
        if batch.is_empty() {
            break;
        }
        let mut upsert = conn.prepare_cached(
            "INSERT INTO entries(path, size, exact, verified, at_ms, direct_files)\n\
             VALUES (?1,?2,0,0,?3,0)\n\
             ON CONFLICT(path) DO UPDATE SET size=excluded.size, exact=0, verified=0, signature=NULL,\n\
             at_ms=excluded.at_ms",
        )?;
        for (path, size) in &batch {
            upsert.execute(rusqlite::params![path, *size as i64, now_ms_i64()])?;
            changed.push((path.clone(), *size));
        }
        // Rows rewritten this pass are re-read with the new values; stop when
        // a pass changes nothing.
    }
    Ok(changed)
}

/// Transactionally remove direct child edges (and their subtrees) of `parent`
/// that are no longer present in `new_children`. Called when a *complete*
/// listing replaces an earlier one: the previous scan's rows for directories
/// that disappeared on disk must not keep participating in SQL sums (and must
/// not keep a cleared directory showing a stale total). Partial listings must
/// never call this — the caller decides completeness.
fn reconcile_children(
    conn: &rusqlite::Connection,
    parent: &str,
    new_children: &[String],
) -> rusqlite::Result<u64> {
    let tx = conn.unchecked_transaction()?;
    let kept: HashSet<_> = new_children.iter().collect();
    let mut removed = 0u64;
    let pid = node_id(&tx, parent)?;
    let old = {
        let mut stmt = tx.prepare(
            "SELECT n.path,COALESCE(n.size,0) FROM nodes n\n\
             WHERE n.parent_id=?1 OR n.parent_path=?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![pid, parent], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (path, size) in old {
        if !kept.contains(&path) {
            delete_subtree(&tx, &path)?;
            removed = removed.saturating_add(size as u64);
        }
    }
    tx.commit()?;
    Ok(removed)
}

/// Only directory names go to the temporary table. A cancelled or failed
/// page stream cannot delete old edges, and restarting the stream resets it.
fn stage_page(
    conn: &rusqlite::Connection,
    path: &str,
    dirs: Vec<String>,
    first: bool,
    direct: Option<u64>,
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS scan_page(parent TEXT,child TEXT,PRIMARY KEY(parent,child)) WITHOUT ROWID;")?;
    if first {
        tx.execute("DELETE FROM scan_page WHERE parent=?1", [path])?;
    }
    {
        let mut insert = tx.prepare_cached("INSERT OR IGNORE INTO scan_page VALUES(?1,?2)")?;
        for p in dirs {
            insert.execute([path, &p])?;
        }
    }
    if let Some(bytes) = direct {
        let parent = std::path::Path::new(path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned());
        upsert_nodes(
            &tx,
            &[NodeRow {
                path: path.into(),
                parent,
                is_dir: true,
                purpose: None,
            }],
        )?;
        let pid = node_id(&tx, path)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        // Use an indexed SQL set for removed edges, not a vector proportional
        // to the width or size of the previous tree.
        tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS scan_removed(path TEXT PRIMARY KEY);DELETE FROM scan_removed;")?;
        tx.execute(
            "INSERT INTO scan_removed WITH RECURSIVE gone(id, path) AS (
                 SELECT id, path FROM nodes
                 WHERE (parent_id=?1 OR parent_path=?2)
                   AND path NOT IN (SELECT child FROM scan_page WHERE parent=?2)
                 UNION
                 SELECT n.id, n.path FROM nodes n JOIN gone g ON n.parent_id = g.id
                 UNION
                 SELECT n.id, n.path FROM nodes n JOIN gone g ON n.parent_path = g.path
             )
             SELECT path FROM gone",
            rusqlite::params![pid, path],
        )?;
        tx.execute_batch(
            "DELETE FROM live WHERE path IN scan_removed;
                          DELETE FROM entries WHERE path IN scan_removed;
                          DELETE FROM scan_removed;",
        )?;
        tx.execute(
            "INSERT INTO entries(path,parent_id,is_dir)
             SELECT child,?1,1 FROM scan_page WHERE parent=?2
             ON CONFLICT(path) DO UPDATE SET parent_id=excluded.parent_id,is_dir=1
             WHERE entries.is_dir IS NULL",
            rusqlite::params![pid, path],
        )?;
        tx.execute("DELETE FROM live WHERE path=?1", [path])?;
        upsert_sizes(
            &tx,
            &[SizeRow {
                path: path.into(),
                size: bytes,
                exact: false,
                verified: false,
                at_ms: now_ms_i64(),
                direct_files: bytes,
            }],
        )?;
        tx.execute("DELETE FROM scan_page WHERE parent=?1", [path])?;
    }
    tx.commit()
}

/// Apply a complete watcher batch in one writer transaction. An error in
/// any listing, edge, ancestor or revision rolls the whole batch back.
fn write_live(
    tx: &rusqlite::Transaction<'_>,
    signatures: &std::collections::HashMap<String, u64>,
    summaries: &std::collections::HashMap<String, u64>,
    updates: &[(String, Vec<FolderEntry>)],
    rejected: &[String],
    revision: u64,
) -> rusqlite::Result<Vec<String>> {
    let current: u64 = tx.query_row(
        "SELECT COALESCE((SELECT CAST(value AS INTEGER) FROM meta WHERE key='revision'),0)",
        [],
        |r| r.get(0),
    )?;
    if revision <= current {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let now = now_ms_i64();
    let mut affected = HashSet::new();
    let mut removed = Vec::new();
    let mut direct = std::collections::HashMap::new();
    for (path, rows) in updates {
        let dirs: HashSet<&str> = rows
            .iter()
            .filter(|e| e.is_dir)
            .map(|e| e.path.as_str())
            .collect();
        let pid = node_id(tx, path)?;
        let old = tx
            .prepare_cached("SELECT path FROM nodes WHERE parent_id=?1 OR parent_path=?2")?
            .query_map(rusqlite::params![pid, path], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for p in old {
            if !dirs.contains(p.as_str()) {
                removed.extend(delete_subtree(tx, &p)?);
            }
        }
        let mut nodes = vec![NodeRow {
            path: path.clone(),
            parent: std::path::Path::new(path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned()),
            is_dir: true,
            purpose: None,
        }];
        nodes.extend(dirs.iter().map(|p| NodeRow {
            path: p.to_string(),
            parent: Some(path.clone()),
            is_dir: true,
            purpose: None,
        }));
        upsert_nodes(tx, &nodes)?;
        // A complete streamed observation has all child edges but only
        // aggregate file bytes. Invalidate any older cached listing atomically.
        if let Some(&bytes) = summaries.get(path) {
            direct.insert(path.clone(), bytes);
            tx.execute("DELETE FROM live WHERE path=?1", [path])?;
            continue;
        }
        direct.insert(
            path.clone(),
            rows.iter()
                .filter(|e| !e.is_dir)
                .map(|e| e.size)
                .fold(0u64, u64::saturating_add),
        );
        let json = serde_json::to_vec(rows)
            .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        tx.execute("INSERT OR REPLACE INTO live(path,revision,listing,at_ms,rejected) VALUES(?1,?2,?3,?4,0)",rusqlite::params![path,revision,json,now])?;
    }
    for p in rejected {
        forget_size(tx, p)?;
        tx.execute("INSERT OR REPLACE INTO live(path,revision,listing,at_ms,rejected) VALUES(?1,?2,NULL,?3,1)",rusqlite::params![p,revision,now])?;
    }
    for p in updates.iter().map(|r| &r.0).chain(rejected.iter()) {
        affected.extend(
            std::path::Path::new(p)
                .ancestors()
                .map(|p| p.to_string_lossy().into_owned()),
        );
    }
    let mut affected: Vec<_> = affected.into_iter().collect();
    affected.sort_by_key(|p| std::cmp::Reverse(std::path::Path::new(p).components().count()));
    for p in affected {
        if rejected.contains(&p) {
            continue;
        }
        let (own, baseline) = if let Some(v) = direct.get(&p) {
            (*v, true)
        } else {
            let Some(n) = tx
                .query_row(
                    // A cached listing describes direct entries only. A child
                    // update cannot restore proof lost by a partial scan.
                    "SELECT direct_files, exact AND verified FROM sizes WHERE path=?1",
                    [&p],
                    |r| Ok((r.get::<_, u64>(0)?, r.get::<_, bool>(1)?)),
                )
                .optional()?
            else {
                continue;
            };
            n
        };
        let pid = node_id(tx, &p)?;
        let (sum, unknown): (u64, u64) = tx.query_row(
            "SELECT COALESCE(SUM(n.size),0),COUNT(*)-COALESCE(SUM(n.exact AND n.verified),0)
             FROM nodes n
             WHERE (n.parent_id=?1 OR n.parent_path=?2) AND n.path!='/System/Volumes/Data'",
            rusqlite::params![pid, p],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let exact = baseline && unknown == 0;
        upsert_sizes(
            tx,
            &[SizeRow {
                path: p.clone(),
                size: sum.saturating_add(own),
                exact,
                verified: exact,
                direct_files: own,
                at_ms: now,
            }],
        )?;
        if exact && direct.contains_key(&p) {
            tx.execute(
                "UPDATE entries SET signature=?2 WHERE path=?1",
                rusqlite::params![p, signatures.get(&p).map(|v| *v as i64)],
            )?;
        }
        tx.execute("INSERT INTO live(path,revision,at_ms,rejected) VALUES(?1,?2,0,0) ON CONFLICT(path) DO UPDATE SET revision=excluded.revision",rusqlite::params![p,revision])?;
    }
    tx.execute("INSERT INTO meta(key,value) VALUES('revision',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[revision.to_string()])?;
    Ok(removed)
}

fn now_ms_i64() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// Commit the last dump chunk, truncate the WAL so the file stops growing,
/// and stamp the index complete.
fn finish_dump(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    // The ORDER BY keeps the B-tree appends sequential.
    // An empty dump (no chunks) still needs the staging tables to exist.
    // Upsert without replacing ids, then resolve the parent edges once all
    // nodes exist. The staging order need not put parents first.
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS staging_nodes(\n\
             path TEXT, parent TEXT, is_dir INTEGER, purpose TEXT\n\
         );\n\
         CREATE TEMP TABLE IF NOT EXISTS staging_sizes(\n\
             path TEXT, size INTEGER, exact INTEGER, verified INTEGER, at_ms INTEGER,\n\
             direct_files INTEGER\n\
         );\n\
         INSERT INTO entries(path, is_dir, purpose)\n\
             SELECT path, is_dir, purpose FROM staging_nodes WHERE 1 ORDER BY path\n\
             ON CONFLICT(path) DO UPDATE SET is_dir=excluded.is_dir, purpose=excluded.purpose;\n\
         UPDATE entries AS c\n\
             SET parent_id = p.id,\n\
                 parent_path = CASE WHEN p.id IS NULL AND s.parent IS NOT NULL\n\
                                    THEN s.parent ELSE NULL END\n\
             FROM staging_nodes s\n\
             LEFT JOIN nodes p ON p.path = s.parent\n\
             WHERE s.path = c.path;\n\
         INSERT INTO entries(path,size,exact,verified,at_ms,direct_files)
             SELECT path,size,exact,verified,at_ms,direct_files FROM staging_sizes WHERE 1 ORDER BY path
             ON CONFLICT(path) DO UPDATE SET size=excluded.size,exact=excluded.exact,
                 verified=excluded.verified,at_ms=excluded.at_ms,direct_files=excluded.direct_files,signature=NULL;
         DROP TABLE IF EXISTS staging_nodes;\n\
         DROP TABLE IF EXISTS staging_sizes;\n\
         INSERT INTO meta(key, value) VALUES('completed', '1')\n\
         ON CONFLICT(key) DO UPDATE SET value='1';\n\
         PRAGMA wal_autocheckpoint=1000;\n\
         PRAGMA cache_size=-1024;\n\
         PRAGMA journal_size_limit=67108864;\n\
         PRAGMA wal_checkpoint(TRUNCATE);",
    )?;
    Ok(())
}

fn stage_nodes(tx: &rusqlite::Transaction<'_>, rows: &[NodeRow]) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO staging_nodes(path, parent, is_dir, purpose) VALUES (?1,?2,?3,?4)",
    )?;
    for row in rows {
        stmt.execute(rusqlite::params![
            row.path,
            row.parent,
            row.is_dir as i64,
            row.purpose,
        ])?;
    }
    Ok(())
}

fn stage_sizes(tx: &rusqlite::Transaction<'_>, rows: &[SizeRow]) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO staging_sizes(path, size, exact, verified, at_ms, direct_files) VALUES (?1,?2,?3,?4,?5,?6)",
    )?;
    for row in rows {
        stmt.execute(rusqlite::params![
            row.path,
            row.size as i64,
            row.exact as i64,
            row.verified as i64,
            row.at_ms,
            row.direct_files as i64,
        ])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_dangling_cleanup_uses_indexed_temp_path_keys() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE live(path TEXT PRIMARY KEY, rejected INTEGER NOT NULL);\n\
             CREATE TEMP TABLE live_node_keys(path_key TEXT PRIMARY KEY) WITHOUT ROWID;",
        )
        .unwrap();
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {}", live_dangling_sql()))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map([], |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|detail| detail.contains("SEARCH k USING PRIMARY KEY")),
            "live dangling query must perform indexed key lookups, got {plan:?}"
        );
    }

    fn node(path: &str, parent: Option<&str>) -> NodeRow {
        NodeRow {
            path: path.to_string(),
            parent: parent.map(|p| p.to_string()),
            is_dir: true,
            purpose: None,
        }
    }

    fn size(path: &str, value: u64) -> SizeRow {
        SizeRow {
            path: path.to_string(),
            size: value,
            exact: true,
            verified: true,
            at_ms: 1,
            direct_files: 0,
        }
    }

    fn create_legacy(path: &std::path::Path, version: i64) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE nodes(path TEXT PRIMARY KEY, parent TEXT, is_dir INTEGER, purpose TEXT);
             CREATE TABLE sizes(path TEXT PRIMARY KEY, size INTEGER);
             CREATE TABLE live(path TEXT PRIMARY KEY, revision INTEGER, listing BLOB, at_ms INTEGER, rejected INTEGER);
             CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO nodes VALUES('/old',NULL,1,NULL);
             INSERT INTO sizes VALUES('/old',123);
             INSERT INTO live VALUES('/old',42,NULL,10,1);
             INSERT INTO meta VALUES('revision','42'),('completed','1'),('root','/old');",
        ).unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
    }

    #[test]
    fn old_layouts_reset_once_and_rescan_survives_reopen() {
        for version in [1, 4, 5, 6] {
            let scratch = tempfile::tempdir().unwrap();
            let path = scratch.path().join("index.sqlite");
            create_legacy(&path, version);
            let db = FolderDb::open(&path).unwrap();
            assert_eq!(db.counts(), (0, 0));
            assert!(!db.is_complete());
            assert_eq!(db.revision(), 0);
            assert!(db.rejected().is_empty());
            let index = crate::FolderIndex::default();
            index.enable_spilled(db.clone());
            assert!(index.size("/old").size.is_none());
            let mut scan = index.begin_scan().unwrap().unwrap();
            scan.listed(&sift_core::DirectorySummary::new(
                sift_core::NodeKey::from_path(std::path::Path::new("/new")),
                "/new",
                sift_core::ByteSize::ZERO,
                0,
                0,
                vec![],
            ))
            .unwrap();
            scan.sized("/new", 42, true).unwrap();
            scan.reject("/new/blocked").unwrap();
            scan.finish_for_root("/new").unwrap();
            assert!(index.rejected_conflicts(std::path::Path::new("/new/blocked/child")));
            assert!(!index.rejected_conflicts(std::path::Path::new("/new/blocked2")));
            drop(index);
            drop(db);
            let db = FolderDb::open(&path).unwrap();
            assert!(db.get_node("/new").is_some());
            assert_eq!(db.get_size("/new").unwrap().size, 42);
            assert!(db.rejected().contains("/new/blocked"));
            let conn = rusqlite::Connection::open(&path).unwrap();
            assert!(current_schema(&conn).unwrap());
            assert_eq!(
                conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                    .unwrap(),
                "ok"
            );
        }
    }

    #[test]
    fn concurrent_openers_do_not_reset_a_new_generation_twice() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("index.sqlite");
        create_legacy(&path, 5);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for key in ["/one", "/two"] {
                let start = &start;
                let path = &path;
                scope.spawn(move || {
                    start.wait();
                    let db = FolderDb::open(path).unwrap();
                    db.upsert_nodes(vec![node(key, None)]);
                    assert!(db.commit_pending());
                });
            }
        });
        let db = FolderDb::open(&path).unwrap();
        assert_eq!(db.counts(), (2, 0));
        assert!(db.get_node("/one").is_some());
        assert!(db.get_node("/two").is_some());
    }

    #[test]
    fn failed_schema_creation_cannot_publish_a_mixed_layout() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("index.sqlite");
        create_legacy(&path, 5);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE entries(x)").unwrap();
        assert!(FolderDb::open(&path).is_err());
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            5
        );
        assert!(conn.prepare("SELECT path FROM nodes").is_ok());
        conn.execute_batch("DROP TABLE entries").unwrap();
        assert_eq!(FolderDb::open(&path).unwrap().counts(), (0, 0));
    }

    #[test]
    fn edges_survive_parent_updates_and_mixed_subtree_deletes() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("edges.sqlite");
        let db = FolderDb::open(&path).unwrap();
        db.upsert_nodes(vec![
            node("/", None),
            node("/Users", Some("/")),
            node("/other", Some("/")),
            node("/Users/test", Some("/Users")),
            node("/Users/test/a", Some("/Users/test")),
            node("/Users/test/a/b", Some("/Users/test/a")),
            node("/lost", Some("/missing")),
        ]);
        db.upsert_sizes(vec![size("/lost", 5)]);
        db.upsert_nodes(vec![node("/ghost/kid", Some("/ghost"))]);
        db.upsert_sizes(vec![size("/ghost", 3)]);
        assert_eq!(db.delete_subtree("/ghost"), vec!["/ghost", "/ghost/kid"]);
        assert!(db.get_size("/ghost").is_none());
        let mut parent = node("/Users/test/a", Some("/Users/test"));
        parent.purpose = Some("cache".into());
        db.upsert_nodes(vec![
            parent.clone(),
            node("/missing", Some("/")),
            node("/lost/child", Some("/lost")),
        ]);
        assert_eq!(db.get_node(&parent.path), Some(parent));
        assert_eq!(db.get_children("/Users/test/a")[0].path, "/Users/test/a/b");
        assert_eq!(db.get_children("/missing")[0].path, "/lost");
        let removed: HashSet<_> = db.delete_subtree("/missing").into_iter().collect();
        assert_eq!(
            removed,
            HashSet::from(["/missing".into(), "/lost".into(), "/lost/child".into()])
        );
        assert!(db.get_size("/lost").is_none());
        assert_eq!(db.get_children("/").len(), 2);
        assert_eq!(db.failed_write_count(), 0);
    }

    #[test]
    fn nodes_and_measurements_share_a_row_but_have_independent_lifetimes() {
        let db = FolderDb::memory().unwrap();
        db.upsert_sizes(vec![size("/a", 1), size("/b", 2)]);
        assert_eq!(db.counts(), (0, 2));
        assert!(!db.has_rows());
        db.upsert_nodes(vec![node("/a", None)]);
        assert_eq!(db.get_size("/a").unwrap().size, 1);
        db.delete_sizes(vec!["/a".into(), "/b".into()]);
        assert_eq!(db.counts(), (1, 0));
        assert!(db.get_node("/a").is_some());
        assert!(db.get_size("/a").is_none());
        db.upsert_sizes(vec![size("/a", 3)]);
        assert_eq!(db.counts(), (1, 1));
        assert_eq!(db.get_size("/a").unwrap().size, 3);
    }

    #[test]
    fn a_fresh_index_is_not_complete_until_dumped() {
        let db = FolderDb::memory().unwrap();
        assert!(!db.is_complete());
        db.upsert_nodes(vec![node("/a", None)]);
        assert!(
            !db.is_complete(),
            "writes alone must not mark the index complete"
        );
        db.dump_chunk(vec![node("/a", None)], vec![size("/a", 10)])
            .unwrap();
        db.dump_done().unwrap();
        assert!(db.is_complete());
        assert_eq!(db.counts(), (1, 1));
    }

    #[test]
    fn children_come_from_the_parent_edge() {
        let db = FolderDb::memory().unwrap();
        db.upsert_nodes(vec![
            node("/", None),
            node("/a", Some("/")),
            node("/b", Some("/")),
            node("/a/deep", Some("/a")),
        ]);
        let kids = db.get_children("/");
        assert_eq!(kids.len(), 2);
        assert!(kids.iter().any(|row| row.path == "/a"));
        assert!(kids.iter().any(|row| row.path == "/b"));
        assert_eq!(db.get_children("/a").len(), 1);
        assert_eq!(db.get_children("/missing").len(), 0);
        assert_eq!(db.get_node("/a").unwrap().parent.as_deref(), Some("/"));
        assert!(db.get_node("/missing").is_none());
    }

    #[test]
    fn batch_size_reads_use_one_query_per_chunk() {
        let db = FolderDb::memory().unwrap();
        let rows: Vec<SizeRow> = (0..1_200)
            .map(|i| size(&format!("/d{i:04}"), i as u64))
            .collect();
        db.upsert_sizes(rows.clone());
        let paths: Vec<String> = rows.iter().map(|row| row.path.clone()).collect();
        let found = db.get_sizes(paths);
        assert_eq!(found.len(), 1_200);
        // Missing paths are simply absent from the result.
        let partial = db.get_sizes(vec!["/d0000".into(), "/nope".into()]);
        assert_eq!(partial.len(), 1);
        assert_eq!(partial[0].0, "/d0000");
    }

    #[test]
    fn delete_subtree_removes_descendants_and_sizes() {
        let db = FolderDb::memory().unwrap();
        db.upsert_nodes(vec![
            node("/", None),
            node("/a", Some("/")),
            node("/a/b", Some("/a")),
            node("/a/b/c", Some("/a/b")),
            node("/other", Some("/")),
        ]);
        db.upsert_sizes(vec![
            size("/a", 1),
            size("/a/b", 2),
            size("/a/b/c", 3),
            size("/other", 4),
        ]);
        let deleted = db.delete_subtree("/a");
        assert_eq!(deleted.len(), 3);
        assert!(db.get_node("/a").is_none());
        assert!(db.get_node("/a/b/c").is_none());
        assert!(db.get_size("/a/b").is_none());
        // Siblings are untouched.
        assert!(db.get_node("/other").is_some());
        assert_eq!(db.get_size("/other").unwrap().size, 4);
        assert_eq!(db.get_children("/").len(), 1);
    }

    #[test]
    fn clear_resets_rows_and_completion() {
        let db = FolderDb::memory().unwrap();
        db.upsert_nodes(vec![node("/a", None)]);
        db.dump_chunk(vec![node("/a", None)], vec![size("/a", 5)])
            .unwrap();
        db.dump_done().unwrap();
        assert!(db.is_complete());
        db.clear().unwrap();
        assert!(!db.is_complete());
        assert_eq!(db.counts(), (0, 0));
    }

    #[test]
    fn upserts_overwrite_previous_rows() {
        let db = FolderDb::memory().unwrap();
        db.upsert_nodes(vec![node("/a", Some("/"))]);
        db.upsert_nodes(vec![NodeRow {
            path: "/a".into(),
            parent: Some("/other".into()),
            is_dir: false,
            purpose: Some("cache".into()),
        }]);
        let row = db.get_node("/a").unwrap();
        assert_eq!(row.parent.as_deref(), Some("/other"));
        assert!(!row.is_dir);
        assert_eq!(row.purpose.as_deref(), Some("cache"));
        db.upsert_sizes(vec![size("/a", 10)]);
        db.upsert_sizes(vec![size("/a", 20)]);
        assert_eq!(db.get_size("/a").unwrap().size, 20);
    }

    #[test]
    fn all_rows_stream_for_audits() {
        let db = FolderDb::memory().unwrap();
        db.upsert_nodes(vec![node("/", None), node("/a", Some("/"))]);
        db.upsert_sizes(vec![size("/", 1), size("/a", 2)]);
        let edges = db.all_edges();
        assert_eq!(edges.len(), 2);
        assert_eq!(edges[1].1.as_deref(), Some("/"));
        let sizes = db.all_sizes();
        assert_eq!(sizes.len(), 2);
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let scratch = std::env::temp_dir().join(format!(
            "sift-folder-db-future-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&scratch).unwrap();
        let db_path = scratch.join("index.sqlite");
        {
            let probe = rusqlite::Connection::open(&db_path).unwrap();
            probe.execute_batch("PRAGMA user_version=999;").unwrap();
        }
        let err = match FolderDb::open(&db_path) {
            Ok(_) => panic!("a newer schema must be refused"),
            Err(err) => err,
        };
        assert!(
            err.to_string().contains("newer than this build"),
            "unexpected error: {err}"
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn recompute_derived_heals_an_undercounted_exact_parent() {
        let db = FolderDb::memory().unwrap();
        // /a is measured (exact) but under-counts its children — the shape a
        // journal-resumed scan leaves when a parent closes before late child
        // bytes arrive. /ok is a healthy exact parent whose total legitimately
        // exceeds the child sum (it holds direct files).
        db.upsert_nodes(vec![
            node("/", None),
            node("/a", Some("/")),
            node("/a/b", Some("/a")),
            node("/a/c", Some("/a")),
            node("/a/d", Some("/a")),
            node("/ok", Some("/")),
            node("/ok/x", Some("/ok")),
            node("/ok/y", Some("/ok")),
        ]);
        db.upsert_sizes(vec![
            size("/", 2_000),
            size("/a", 10),
            size("/a/b", 40),
            size("/a/c", 30),
            size("/a/d", 20),
            size("/ok", 1_000),
            size("/ok/x", 60),
            size("/ok/y", 40),
        ]);
        let changed = db.recompute_derived();
        // /a is healed to the child sum; the healthy exact parent is untouched.
        assert_eq!(changed, vec![("/a".to_string(), 90)]);
        let healed = db.get_size("/a").unwrap();
        assert_eq!(healed.size, 90);
        assert!(!healed.exact, "a healed parent becomes a derived total");
        let ok = db.get_size("/ok").unwrap();
        assert_eq!(ok.size, 1_000);
        assert!(ok.exact, "a healthy exact parent must not be touched");
    }

    #[test]
    fn recompute_derived_skips_an_exact_parent_with_missing_children() {
        let db = FolderDb::memory().unwrap();
        // /a is exact and under-counts, but one child has no size row: the
        // child sum is incomplete, so the exact total is left alone (the
        // missing child remains the anomaly to resolve first).
        db.upsert_nodes(vec![
            node("/", None),
            node("/a", Some("/")),
            node("/a/b", Some("/a")),
            node("/a/c", Some("/a")),
        ]);
        db.upsert_sizes(vec![
            size("/", 2_000),
            size("/a", 10),
            size("/a/b", 40),
            // /a/c deliberately has no size row.
        ]);
        let changed = db.recompute_derived();
        assert!(
            changed.is_empty(),
            "must not heal from an incomplete child sum"
        );
        let stored = db.get_size("/a").unwrap();
        assert_eq!(stored.size, 10);
        assert!(stored.exact);
    }

    #[test]
    fn recompute_derived_heals_and_then_stays_stable() {
        let db = FolderDb::memory().unwrap();
        db.upsert_nodes(vec![
            node("/", None),
            node("/a", Some("/")),
            node("/a/b", Some("/a")),
            node("/a/c", Some("/a")),
        ]);
        db.upsert_sizes(vec![
            size("/", 2_000),
            size("/a", 10),
            size("/a/b", 40),
            size("/a/c", 50),
        ]);
        let first = db.recompute_derived();
        assert_eq!(first, vec![("/a".to_string(), 90)]);
        // A second pass sees the healed (derived) total equal to the child
        // sum: nothing more to change.
        let second = db.recompute_derived();
        assert!(second.is_empty());
    }

    #[test]
    fn a_dumped_index_survives_reopen() {
        let scratch = std::env::temp_dir().join(format!(
            "sift-folder-db-reopen-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&scratch).unwrap();
        let db_path = scratch.join("index.sqlite");
        {
            let db = FolderDb::open(&db_path).unwrap();
            db.upsert_nodes(vec![node("/a", Some("/"))]);
            db.dump_chunk(vec![node("/a", Some("/"))], vec![size("/a", 7)])
                .unwrap();
            db.dump_done().unwrap();
        }
        // Reopening sees the completed index and its rows.
        let reopened = FolderDb::open(&db_path).unwrap();
        assert!(reopened.is_complete());
        assert_eq!(reopened.get_size("/a").unwrap().size, 7);
        let _ = std::fs::remove_dir_all(&scratch);
    }

    fn insert_raw(db_path: &std::path::Path, sql: &str) {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        conn.execute_batch(sql).unwrap();
    }

    fn live_count(db_path: &std::path::Path, sql: &str) -> i64 {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn db_total_bytes(db_path: &std::path::Path) -> u64 {
        let main = std::fs::metadata(db_path).map(|m| m.len()).unwrap_or(0);
        let wal = std::fs::metadata(format!("{}-wal", db_path.display()))
            .map(|m| m.len())
            .unwrap_or(0);
        main + wal
    }

    #[test]
    fn maintenance_prunes_stale_scope_orphans_and_expired_live_rows() {
        let scratch = tempfile::tempdir().unwrap();
        let db_path = scratch.path().join("index.sqlite");
        let db = FolderDb::open(&db_path).unwrap();
        let mut nodes = vec![
            node("/", None),
            node("/a", Some("/")),
            node("/a/keep", Some("/a")),
            node("/a/orphan", Some("/a/missing")),
            node("/a/orphan/child", Some("/a/orphan")),
            node("/b", Some("/")),
            node("/b/old", Some("/b")),
        ];
        let mut sizes = vec![
            size("/", 1),
            size("/a", 2),
            size("/a/keep", 3),
            size("/a/orphan", 4),
            size("/a/orphan/child", 5),
            size("/b", 6),
            size("/b/old", 7),
            size("/stale-no-node", 9),
        ];
        #[cfg(windows)]
        {
            // Path::join can emit a backslash under a slash-prefixed root.
            nodes.push(node("/a\\native-separator", Some("/a")));
            sizes.push(size("/a\\native-separator", 8));
        }
        #[cfg(not(windows))]
        {
            // A backslash after the root name is a literal Unix filename
            // character, not a descendant separator.
            nodes.push(node("/a\\sibling", Some("/")));
            sizes.push(size("/a\\sibling", 8));
            nodes.push(node("/a/with\\backslash", Some("/a")));
            sizes.push(size("/a/with\\backslash", 10));
        }
        db.upsert_nodes(nodes);
        db.upsert_sizes(sizes);
        assert!(db.commit_pending());
        // Simulate an upgraded index: scope root recorded, but no structural
        // prune stamp yet. Live rows cover kept/rejected/expired/out-of-scope.
        let now = now_ms_i64();
        insert_raw(
            &db_path,
            &format!(
                "INSERT INTO meta(key,value) VALUES('root','/a');
\
                 INSERT INTO live(path,revision,listing,at_ms,rejected) VALUES('/a/keep',1,X'5b5d',{now},0);
\
                 INSERT INTO live(path,revision,listing,at_ms,rejected) VALUES('/a/expired',1,X'5b5d',0,0);
\
                 INSERT INTO live(path,revision,listing,at_ms,rejected) VALUES('/a/rejected',1,NULL,0,1);
\
                 INSERT INTO live(path,revision,listing,at_ms,rejected) VALUES('/b/old',1,X'5b5d',0,0);"
            ),
        );
        let report = db.maintain(true);
        assert!(report.prune_applied);
        assert!(report.vacuumed);
        assert_eq!(report.freelist_count, 0);
        assert_eq!(
            report.pruned_nodes,
            if cfg!(windows) { 4 } else { 5 },
            "out-of-scope nodes and orphan + child"
        );
        assert_eq!(
            report.pruned_sizes,
            if cfg!(windows) { 5 } else { 6 },
            "pruned out-of-scope, orphan, and stale sizes"
        );
        assert_eq!(report.pruned_live, 2, "/a/expired and /b/old");
        assert!(db.get_node("/a/keep").is_some());
        #[cfg(windows)]
        {
            assert!(db.get_node("/a\\native-separator").is_some());
            assert_eq!(
                db.get_size("/a\\native-separator").map(|row| row.size),
                Some(8)
            );
        }
        #[cfg(not(windows))]
        {
            assert!(db.get_node("/a\\sibling").is_none());
            assert!(db.get_size("/a\\sibling").is_none());
            assert!(db.get_node("/a/with\\backslash").is_some());
            assert_eq!(
                db.get_size("/a/with\\backslash").map(|row| row.size),
                Some(10)
            );
        }
        assert!(db.get_node("/").is_some(), "ancestors stay for totals");
        assert!(db.get_node("/a").is_some());
        assert!(db.get_node("/a/orphan").is_none());
        assert!(db.get_node("/a/orphan/child").is_none());
        assert!(db.get_node("/b").is_none());
        assert!(db.get_size("/stale-no-node").is_none());
        assert!(db.get_size("/a/keep").is_some());
        assert_eq!(
            live_count(
                &db_path,
                "SELECT COUNT(*) FROM live WHERE path='/a/rejected' AND rejected=1"
            ),
            1,
            "rejected rows under the active scope are safety evidence"
        );
        assert_eq!(
            live_count(
                &db_path,
                "SELECT COUNT(*) FROM live WHERE path IN ('/a/expired','/b/old')"
            ),
            0
        );
        assert_eq!(
            live_count(
                &db_path,
                "SELECT COUNT(*) FROM meta WHERE key='prune_version' AND value='1'"
            ),
            1
        );
        // Idempotent: a second pass changes nothing and keeps the rows intact.
        let before = db.counts();
        let second = db.maintain(true);
        assert!(second.prune_applied);
        assert_eq!(
            (second.pruned_nodes, second.pruned_sizes, second.pruned_live),
            (0, 0, 0)
        );
        assert_eq!(db.counts(), before);
        assert_eq!(before, (4, 4)); // "/", "/a", and the two kept descendants
    }

    #[test]
    #[cfg(windows)]
    fn maintenance_keeps_mixed_separator_descendants_and_drive_ancestors() {
        let scratch = tempfile::tempdir().unwrap();
        let db_path = scratch.path().join("index.sqlite");
        let db = FolderDb::open(&db_path).unwrap();
        let root = r"C:\dir\sub";
        db.upsert_nodes(vec![
            node(r"C:/", None),
            node("C:/dir", Some("C:/")),
            node(root, Some("C:/dir")),
            node("C:/dir/sub/locked", Some(root)),
            node("C:/dir/submarine", Some("C:/dir")),
        ]);
        db.upsert_sizes(vec![
            size(r"C:/", 1),
            size("C:/dir", 2),
            size(root, 3),
            size("C:/dir/sub/locked", 4),
            size("C:/dir/submarine", 5),
        ]);
        assert!(db.commit_pending());
        insert_raw(
            &db_path,
            &format!(
                "INSERT INTO meta(key,value) VALUES('root','{root}');\n\
                 INSERT INTO live(path,revision,listing,at_ms,rejected) VALUES('C:/dir/sub/locked',1,NULL,1,1);\n\
                 INSERT INTO live(path,revision,listing,at_ms,rejected) VALUES('C:/dir/submarine/old',1,NULL,1,1);"
            ),
        );

        let report = db.maintain(true);
        assert!(report.prune_applied);
        assert!(db.get_node("C:/").is_some(), "drive root ancestor stays");
        assert!(
            db.get_node("C:/dir").is_some(),
            "mixed-spelling ancestor stays"
        );
        assert!(db.get_node(root).is_some());
        assert!(db.get_node("C:/dir/sub/locked").is_some());
        assert!(db.get_size("C:/dir/sub/locked").is_some());
        assert!(db.get_node("C:/dir/submarine").is_none());
        assert!(db.get_size("C:/dir/submarine").is_none());
        assert_eq!(
            live_count(
                &db_path,
                "SELECT COUNT(*) FROM live WHERE path='C:/dir/sub/locked' AND rejected=1"
            ),
            1,
            "in-scope rejected evidence stays across separator spellings"
        );
        assert_eq!(
            live_count(
                &db_path,
                "SELECT COUNT(*) FROM live WHERE path='C:/dir/submarine/old' AND rejected=1"
            ),
            0,
            "same-prefix sibling is outside the scope"
        );
        assert_eq!(normalize_scope_path(r"C:\dir\sub\"), r"C:\dir\sub");
        assert_eq!(normalize_scope_path("C:/"), r"C:\");
        assert_eq!(scope_path_prefix(r"C:/"), r"C:\");
    }

    #[test]
    fn maintenance_reclaims_free_pages_and_truncates_the_wal() {
        let scratch = tempfile::tempdir().unwrap();
        let db_path = scratch.path().join("index.sqlite");
        let before_bytes;
        {
            let db = FolderDb::open(&db_path).unwrap();
            let nodes: Vec<NodeRow> = (0..3000)
                .map(|i| {
                    node(
                        &format!(
                            "/data/{}/a-directory-name-designed-to-fill-pages-{i:05}",
                            "x".repeat(50)
                        ),
                        Some("/data"),
                    )
                })
                .collect();
            let sizes: Vec<SizeRow> = (0..3000)
                .map(|i| {
                    size(
                        &format!(
                            "/data/{}/a-directory-name-designed-to-fill-pages-{i:05}",
                            "x".repeat(50)
                        ),
                        i as u64,
                    )
                })
                .collect();
            db.upsert_nodes(nodes);
            db.upsert_sizes(sizes);
            assert!(db.commit_pending());
            db.delete_subtree("/data");
            assert!(db.commit_pending());
            before_bytes = db_total_bytes(&db_path);
            assert!(
                before_bytes > 1_000_000,
                "fixture must be meaningful: {before_bytes}"
            );
            let report = db.maintain(true);
            assert!(report.vacuumed, "freelist must trigger compaction");
            assert_eq!(report.freelist_count, 0);
            assert_eq!(db.counts(), (0, 0));
            let after_bytes = db_total_bytes(&db_path);
            assert!(
                after_bytes * 4 < before_bytes,
                "VACUUM must shrink the file: {before_bytes} -> {after_bytes}"
            );
            let wal = std::fs::metadata(format!("{}-wal", db_path.display()))
                .map(|m| m.len())
                .unwrap_or(0);
            assert_eq!(wal, 0, "WAL must be truncated");
        }
        // Reopen still works and is empty.
        let reopened = FolderDb::open(&db_path).unwrap();
        assert_eq!(reopened.counts(), (0, 0));
    }

    #[test]
    fn idle_maintenance_reclaims_bloat_without_requests() {
        let scratch = tempfile::tempdir().unwrap();
        let db_path = scratch.path().join("index.sqlite");
        let before_bytes;
        {
            let db = FolderDb::open(&db_path).unwrap();
            let mut nodes = vec![node("/keep", None)];
            let mut sizes = vec![size("/keep", 1)];
            // Enough rows to cross the 64 MiB auto-compaction threshold.
            for i in 0..190_000 {
                let path = format!("/bulk/{}/entry-with-a-long-name-{i:06}", "y".repeat(175));
                nodes.push(node(&path, Some("/bulk")));
                sizes.push(size(&path, i as u64));
            }
            db.upsert_nodes(nodes);
            db.upsert_sizes(sizes);
            assert!(db.commit_pending());
            db.delete_subtree("/bulk");
            assert!(db.commit_pending());
            insert_raw(
                &db_path,
                "INSERT INTO meta(key,value) VALUES('root','/keep')\n\
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value;",
            );
            before_bytes = db_total_bytes(&db_path);
            assert!(
                before_bytes > 64 * 1024 * 1024,
                "fixture too small: {before_bytes}"
            );
        }
        // Wait for the first worker to finish closing its connection.
        std::thread::sleep(std::time::Duration::from_millis(100));
        let db = FolderDb::open(&db_path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut shrunk = false;
        while Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let bytes = db_total_bytes(&db_path);
            if bytes * 4 < before_bytes {
                shrunk = true;
                break;
            }
        }
        assert!(
            shrunk,
            "idle worker should VACUUM a badly fragmented index: before={before_bytes} main={} wal={} counts={:?} pages={:?}",
            std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0),
            std::fs::metadata(format!("{}-wal", db_path.display())).map(|m| m.len()).unwrap_or(0),
            db.counts(),
            {
                let c = rusqlite::Connection::open(&db_path).unwrap();
                let pc: i64 = c.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap_or(0);
                let fl: i64 = c.query_row("PRAGMA freelist_count", [], |r| r.get(0)).unwrap_or(0);
                (pc, fl)
            }
        );
        assert!(db.get_node("/keep").is_some());
    }
}
