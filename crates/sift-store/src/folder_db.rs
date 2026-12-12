//! SQLite runtime index for the [`FolderIndex`](crate::folders::FolderIndex).
//!
//! A full-volume scan leaves the index with ~4M directories, which stays
//! resident as HashMaps (~2.9 GiB extrapolated). After the scan and analysis
//! finish, [`FolderIndex::spill`] dumps those maps here and swaps the memory
//! side for a bounded LRU cache. Reads that miss the cache go to this store;
//! writes after the spill update it alongside the cache. The file is a
//! runtime index, not a backup: the compact `tree.snapshot.gz` remains the
//! startup recovery source when no complete index exists.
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

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

/// Maximum rows folded into one writer transaction before a commit. A cap
/// bounds the work of a single commit; more rows go into the next drain
/// immediately.
const MAX_DRAIN: usize = 4096;

/// Current on-disk schema version, stored in `PRAGMA user_version`. Bump and
/// add a step in [`migrate_schema`] whenever a table or column changes.
const SCHEMA_VERSION: i64 = 1;

/// One directory row in the runtime index. The parent column doubles as the
/// children edge: `children(path)` is `WHERE parent=?`, so no separate
/// children table is needed. File entries never enter this store; they live
/// in the in-memory listing cache.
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
}

/// State shared with the background worker: write-failure accounting.
#[derive(Default)]
struct WorkerStats {
    failed_writes: AtomicU64,
    last_error: Mutex<Option<String>>,
}

enum Msg {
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
        reply: Sender<Vec<NodeRow>>,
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
    DumpChunk {
        nodes: Vec<NodeRow>,
        sizes: Vec<SizeRow>,
        ack: Sender<()>,
    },
    DumpDone {
        reply: Sender<()>,
    },
}

/// A handle to the SQLite runtime index. Cheap to clone (the state is shared
/// with the background worker); cloning does not open a second connection.
#[derive(Clone)]
pub struct FolderDb {
    cmd: Sender<Msg>,
    stats: Arc<WorkerStats>,
}

impl std::fmt::Debug for FolderDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FolderDb")
            .field("failed_writes", &self.stats.failed_writes.load(Ordering::Relaxed))
            .finish()
    }
}

impl FolderDb {
    /// Open (or create) the runtime index at `path`. The background worker is
    /// started immediately; an existing incomplete (interrupted) dump is
    /// reported by [`is_complete`](Self::is_complete) so the caller can fall
    /// back to the snapshot.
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
        let (cmd, rx) = channel::<Msg>();
        let stats = Arc::<WorkerStats>::default();
        let worker_stats = Arc::clone(&stats);
        std::thread::Builder::new()
            .name("sift-folder-db".into())
            .spawn(move || worker_loop(&conn, &rx, &worker_stats))
            .expect("spawn folder db worker");
        Ok(Self { cmd, stats })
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
        rx.recv().unwrap_or_else(|_| Err("folder db worker stopped".to_string()))
    }

    /// Drop every row without waiting; used when the memory side is already
    /// authoritative and the next spill clears (and re-dumps) anyway.
    pub fn clear_async(&self) {
        let (reply, _rx) = channel::<Result<(), String>>();
        let _ = self.cmd.send(Msg::Clear { reply });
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
        rx.recv().map_err(|_| "folder db worker stopped".to_string())
    }

    /// Finish the dump: commit pending rows, truncate the WAL, and stamp the
    /// index complete. Blocks until done; the caller swaps to spilled mode
    /// only after this returns.
    pub fn dump_done(&self) -> Result<(), String> {
        let (reply, rx) = channel();
        if self.cmd.send(Msg::DumpDone { reply }).is_err() {
            return Err("folder db worker stopped".to_string());
        }
        rx.recv().map_err(|_| "folder db worker stopped".to_string())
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
}

// The worker exits on its own when every sender drops (the index is gone);
// a per-handle Drop is intentionally absent so a short-lived clone (e.g. the
// spill thread) does not shut the worker down under the still-alive index.
fn init_schema(conn: &mut rusqlite::Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(rusqlite::Error::ToSqlConversionFailure(
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "folder index schema version {version} is newer than this build supports ({SCHEMA_VERSION})"
                ),
            )
            .into(),
        ));
    }
    migrate_schema(conn, version)?;
    Ok(())
}

fn migrate_schema(conn: &mut rusqlite::Connection, version: i64) -> rusqlite::Result<()> {
    let mut current = version;

    if current < 1 {
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
        let tx = conn.transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (\n\
                 key TEXT PRIMARY KEY,\n\
                 value TEXT NOT NULL\n\
             );\n\
             CREATE TABLE IF NOT EXISTS nodes (\n\
                 path TEXT PRIMARY KEY,\n\
                 parent TEXT,\n\
                 is_dir INTEGER NOT NULL,\n\
                 purpose TEXT\n\
             );\n\
             CREATE INDEX IF NOT EXISTS nodes_parent ON nodes(parent);\n\
             CREATE TABLE IF NOT EXISTS sizes (\n\
                 path TEXT PRIMARY KEY,\n\
                 size INTEGER NOT NULL,\n\
                 exact INTEGER NOT NULL,\n\
                 verified INTEGER NOT NULL,\n\
                 at_ms INTEGER NOT NULL\n\
             );",
        )?;
        tx.execute_batch("PRAGMA user_version=1;")?;
        tx.commit()?;
        current = 1;
    }

    debug_assert_eq!(current, SCHEMA_VERSION);
    // A small page cache bounds SQLite's in-process memory: the scan writes
    // millions of rows, and the default cache would grow with them.
    conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA cache_size=-64;")?;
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
fn worker_loop(conn: &rusqlite::Connection, rx: &Receiver<Msg>, stats: &WorkerStats) {
    let mut tx = match conn.unchecked_transaction() {
        Ok(tx) => tx,
        Err(err) => {
            record_write_error(stats, "begin transaction", err);
            return;
        }
    };
    let mut buffered = 0usize;
    let mut dump_prepared = false;

    loop {
        let msg = match rx.recv() {
            Ok(msg) => msg,
            Err(_) => break, // every sender dropped: the index is gone
        };
        match msg {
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
                let changed = recompute_derived(conn).unwrap_or_default();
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
            Msg::DeleteSubtree { path, reply } => {
                if let Err(err) = tx.commit() {
                    record_write_error(stats, "commit before delete_subtree", err);
                }
                let deleted = delete_subtree(conn, &path).unwrap_or_default();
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
                             verified INTEGER, at_ms INTEGER\n\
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



/// Log and record one background write failure.
fn record_write_error(stats: &WorkerStats, stage: &str, err: rusqlite::Error) {
    eprintln!("sift folder index: write failed during {stage}: {err}");
    stats.failed_writes.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut last) = stats.last_error.lock() {
        *last = Some(err.to_string());
    }
}

fn upsert_nodes(tx: &rusqlite::Transaction<'_>, rows: &[NodeRow]) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO nodes(path, parent, is_dir, purpose) VALUES (?1,?2,?3,?4)\n\
         ON CONFLICT(path) DO UPDATE SET parent=excluded.parent, is_dir=excluded.is_dir,\n\
         purpose=excluded.purpose",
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

fn upsert_sizes(tx: &rusqlite::Transaction<'_>, rows: &[SizeRow]) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO sizes(path, size, exact, verified, at_ms) VALUES (?1,?2,?3,?4,?5)\n\
         ON CONFLICT(path) DO UPDATE SET size=excluded.size, exact=excluded.exact,\n\
         verified=excluded.verified, at_ms=excluded.at_ms",
    )?;
    for row in rows {
        stmt.execute(rusqlite::params![
            row.path,
            row.size as i64,
            row.exact as i64,
            row.verified as i64,
            row.at_ms,
        ])?;
    }
    Ok(())
}

fn delete_sizes(tx: &rusqlite::Transaction<'_>, paths: &[String]) -> rusqlite::Result<()> {
    let mut stmt = tx.prepare_cached("DELETE FROM sizes WHERE path=?1")?;
    for path in paths {
        stmt.execute(rusqlite::params![path])?;
    }
    Ok(())
}

fn clear_all(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute_batch(
        "DELETE FROM nodes; DELETE FROM sizes; DELETE FROM meta;\n\
         DROP TABLE IF EXISTS staging_nodes; DROP TABLE IF EXISTS staging_sizes;\n\
         INSERT INTO meta(key, value) VALUES ('completed', '0');",
    )
    .map_err(|err| err.to_string())
}

fn is_complete(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    let completed: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key='completed'",
            [],
            |row| row.get(0),
        )
        .ok();
    if completed.as_deref() != Some("1") {
        return Ok(false);
    }
    has_rows(conn)
}

fn has_rows(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    let has_nodes: i64 = conn.query_row("SELECT EXISTS(SELECT 1 FROM nodes LIMIT 1)", [], |row| {
        row.get(0)
    })?;
    Ok(has_nodes != 0)
}

fn counts(conn: &rusqlite::Connection) -> rusqlite::Result<(u64, u64)> {
    let nodes: i64 = conn.query_row("SELECT COUNT(*) FROM nodes", [], |row| row.get(0))?;
    let sizes: i64 = conn.query_row("SELECT COUNT(*) FROM sizes", [], |row| row.get(0))?;
    Ok((nodes as u64, sizes as u64))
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
    })
}

fn get_node(conn: &rusqlite::Connection, path: &str) -> Option<NodeRow> {
    conn.query_row(
        "SELECT path, parent, is_dir, purpose FROM nodes WHERE path=?1",
        rusqlite::params![path],
        node_row,
    )
    .ok()
}

fn get_size(conn: &rusqlite::Connection, path: &str) -> Option<SizeRow> {
    conn.query_row(
        "SELECT path, size, exact, verified, at_ms FROM sizes WHERE path=?1",
        rusqlite::params![path],
        size_row,
    )
    .ok()
}

fn get_children(conn: &rusqlite::Connection, path: &str) -> Vec<NodeRow> {
    let Ok(mut stmt) = conn.prepare(
        "SELECT path, parent, is_dir, purpose FROM nodes WHERE parent=?1",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(rusqlite::params![path], node_row) else {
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
        let mut sql = String::from("SELECT path, size, exact, verified, at_ms FROM sizes WHERE path IN (");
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
    let Ok(mut stmt) = conn.prepare("SELECT path, parent FROM nodes") else {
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
    let Ok(mut stmt) = conn.prepare("SELECT path, size, exact, verified, at_ms FROM sizes") else {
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
fn delete_subtree(conn: &rusqlite::Connection, path: &str) -> rusqlite::Result<Vec<String>> {
    const CTE: &str = "WITH RECURSIVE sub(path) AS (\n\
             SELECT ?1\n\
             UNION\n\
             SELECT n.path FROM nodes n JOIN sub ON n.parent = sub.path\n\
         )";
    let mut stmt = conn.prepare(&format!("{CTE}\n SELECT path FROM sub"))?;
    let rows = stmt.query_map(rusqlite::params![path], |row| row.get::<_, String>(0))?;
    let mut deleted = Vec::new();
    for row in rows {
        deleted.push(row?);
    }
    // Sizes first: the CTE walks the node edges, which the node delete
    // removes below.
    let mut del_sizes = conn.prepare(&format!(
        "{CTE}\n DELETE FROM sizes WHERE path IN (SELECT path FROM sub)"
    ))?;
    del_sizes.execute(rusqlite::params![path])?;
    let mut del_nodes = conn.prepare(&format!(
        "{CTE}\n DELETE FROM nodes WHERE path IN (SELECT path FROM sub)"
    ))?;
    del_nodes.execute(rusqlite::params![path])?;
    Ok(deleted)
}

/// Rebuild every derived directory total from its direct children. Measured
/// (exact) totals are authoritative and untouched; a missing or derived parent
/// becomes the sum of its known children. Returns the changed (path, size)
/// pairs. One pass over the tables, so it is cheap enough to run after every
/// scan-ingest chunk even when the index is spilled.
fn recompute_derived(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<(String, u64)>> {
    // Rebuild every derived directory total from its direct children.
    // Measured (exact) totals are authoritative and normally untouched; the
    // one exception is an exact total that *under-counts* its children: a
    // measured total includes direct files, so with every child sized,
    // stored < child_sum is by definition a corrupt/under-counted value (a
    // journal-resumed scan can close a parent before its late child bytes
    // arrive), and it is healed to the child sum as a derived total. The
    // audit (`FolderIndex::audit`) flags the same condition as an anomaly.
    let mut select = conn.prepare(
        "WITH sums AS (\n\
             SELECT n.parent AS p,\n\
                    COALESCE(SUM(s.size), 0) AS total,\n\
                    SUM(CASE WHEN s.path IS NULL THEN 1 ELSE 0 END) AS missing\n\
             FROM nodes n LEFT JOIN sizes s ON s.path = n.path\n\
             WHERE n.parent IS NOT NULL\n\
               AND n.path NOT IN ('/System/Volumes/Data', '/System/Volumes/Data/')\n\
             GROUP BY n.parent\n\
         )\n\
         SELECT p, total FROM sums\n\
         WHERE total > 0 AND (\n\
           NOT EXISTS (SELECT 1 FROM sizes WHERE sizes.path = sums.p)\n\
           OR EXISTS (SELECT 1 FROM sizes WHERE sizes.path = sums.p\n\
                      AND sizes.exact = 0 AND sizes.size != sums.total)\n\
           OR (missing = 0 AND EXISTS (SELECT 1 FROM sizes WHERE sizes.path = sums.p\n\
                      AND sizes.exact = 1 AND sizes.size < sums.total))\n\
         )",
    )?;
    let rows = select.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
    })?;
    let mut changed = Vec::new();
    for row in rows {
        changed.push(row?);
    }
    let mut upsert = conn.prepare_cached(
        "INSERT INTO sizes(path, size, exact, verified, at_ms) VALUES (?1,?2,0,0,?3)\n\
         ON CONFLICT(path) DO UPDATE SET size=excluded.size, exact=0, verified=0,\
         at_ms=excluded.at_ms",
    )?;
    for (path, size) in &changed {
        upsert.execute(rusqlite::params![path, *size as i64, now_ms_i64()])?;
    }
    Ok(changed)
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
    // The tables were emptied by the pre-dump clear, so a plain insert is a
    // full reload; the ORDER BY keeps the B-tree appends sequential.
    // An empty dump (no chunks) still needs the staging tables to exist.
    // OR REPLACE keeps the reload correct even if rows were written directly
    // before the dump (tests do this); the real spill clears first, so
    // conflicts are absent there.
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS staging_nodes(\n\
             path TEXT, parent TEXT, is_dir INTEGER, purpose TEXT\n\
         );\n\
         CREATE TEMP TABLE IF NOT EXISTS staging_sizes(\n\
             path TEXT, size INTEGER, exact INTEGER, verified INTEGER, at_ms INTEGER\n\
         );\n\
         INSERT OR REPLACE INTO nodes SELECT path, parent, is_dir, purpose\n\
             FROM staging_nodes ORDER BY path;\n\
         INSERT OR REPLACE INTO sizes SELECT path, size, exact, verified, at_ms\n\
             FROM staging_sizes ORDER BY path;\n\
         DROP TABLE IF EXISTS staging_nodes;\n\
         DROP TABLE IF EXISTS staging_sizes;\n\
         INSERT INTO meta(key, value) VALUES('completed', '1')\n\
         ON CONFLICT(key) DO UPDATE SET value='1';\n\
         PRAGMA wal_autocheckpoint=1000;\n\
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
        "INSERT INTO staging_sizes(path, size, exact, verified, at_ms) VALUES (?1,?2,?3,?4,?5)",
    )?;
    for row in rows {
        stmt.execute(rusqlite::params![
            row.path,
            row.size as i64,
            row.exact as i64,
            row.verified as i64,
            row.at_ms,
        ])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        }
    }

    #[test]
    fn a_fresh_index_is_not_complete_until_dumped() {
        let db = FolderDb::memory().unwrap();
        assert!(!db.is_complete());
        db.upsert_nodes(vec![node("/a", None)]);
        assert!(!db.is_complete(), "writes alone must not mark the index complete");
        db.dump_chunk(vec![node("/a", None)], vec![size("/a", 10)]).unwrap();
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
        db.dump_chunk(vec![node("/a", None)], vec![size("/a", 5)]).unwrap();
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
        assert!(changed.is_empty(), "must not heal from an incomplete child sum");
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
            db.dump_chunk(vec![node("/a", Some("/"))], vec![size("/a", 7)]).unwrap();
            db.dump_done().unwrap();
        }
        // Reopening sees the completed index and its rows.
        let reopened = FolderDb::open(&db_path).unwrap();
        assert!(reopened.is_complete());
        assert_eq!(reopened.get_size("/a").unwrap().size, 7);
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
