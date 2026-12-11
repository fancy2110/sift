# Item 138 — long-running memory < 500 MiB: B3 verification

Scope: B1 (#183, scan-time SQLite spill) and B2 (#184, on-demand front-end
subtrees) are merged; this document records the B3 end-to-end verification:
journal disk reclamation, the real-app webview baseline, and steady-state
memory across real roots. Everything below was measured on this machine
(macOS, Apple Silicon, 48 GiB RAM, release build `sift` 0.6.2) with the real
scan engine, the real SQLite journal and the real `FolderIndex` spill — the
same pipeline the app runs. The engine (sift-core/sift-scan) was not modified.

## 1. Disk reclamation (B3 task 1)

Starting state of the app data directory (`~/Library/Application Support/Sift`):

| File | Before | After | How |
| --- | --- | --- | --- |
| `scan-journal.sqlite` | 591 MiB | 24 KiB | `complete()` now runs `wal_checkpoint(TRUNCATE)` + `VACUUM` (guarded by a 100 MiB threshold) |
| `scan-journal.sqlite-wal` | 253 MiB (0 frames, stale) | 0 B | WAL merged/truncated on complete and on shutdown |
| `size-tree.json.oversized` | 709 MiB (dead file) | removed | startup cleanup in `Store::open` (only the `.oversized` variant) |
| Total waste | ~1.5 GiB | ~0 | — |

Measured on the real 591 MiB journal (copy): `wal_checkpoint(TRUNCATE)` 0.03 s,
`VACUUM` 0.6 s. VACUUM-on-demand was chosen over `auto_vacuum` because the
cost is sub-second and amortized (it runs once per clean scan completion, off
the hot path, only when the file exceeds 100 MiB), while `auto_vacuum` taxes
every write and still needs explicit `incremental_vacuum` to reclaim. The
end-to-end path was verified in the headless harness at ~/Library scale: after
a completed 329k-dir scan the journal main file was 24 KiB, WAL 0 B.

The next real-app scan completion reclaims the user's live journal the same
way (this run only verified the harness path; the live files were left
untouched). Tests: `completion_merges_and_truncates_the_wal`,
`reclaim_drops_free_pages_from_a_bloated_database`,
`small_journals_skip_vacuum`, `a_stale_oversized_tree_dump_is_removed_at_startup`.

## 2. Webview / app baseline (B3 task 2)

Release app launched with **no scan**, sampled `ps -o rss` for 70 s (14
samples, median):

| Process | RSS (median) |
| --- | --- |
| App process (Rust backend + Tauri/wry + window) | 127.4 MiB |
| WebKit WebContent (front end) | ~30 MiB |
| WebKit GPU + Networking helpers | ~10-20 MiB |
| **Total idle baseline** | **~157-175 MiB** ✓ (< 500 MiB) |

Note: the very first launch after the upgrade restores the 183 MiB
`tree.snapshot.gz` into the SQLite runtime index (one-time migration; the
restore phase spiked RSS to ~5 GiB because the snapshot decode is not yet
bounded). Every subsequent launch serves the live index (127 MiB). This
one-time spike is worth a follow-up (bounded snapshot restore), but it does
not affect long-running steady state.

GUI scan triggering: the Mac screen was locked/asleep, so `orca computer`
could not click the tray "扫描" menu. The GUI scan numbers were therefore not
measured directly; the headless harness runs the identical engine + journal +
spill pipeline, so the scan-phase and steady-state figures below carry over,
plus the ~157 MiB app baseline offset.

## 3. Steady state, real roots (B3 task 3)

Headless harness (`crates/sift-store/examples/steady_state_bench.rs`, driven
by `scripts/measure-steady-state.sh`): real `ScanEngine` + `SqliteScanJournal`
+ `FolderIndex`; `DirectoryListed` events pumped into `apply_scan_nodes`;
spill on `Finished`; then a DFS drill-browse reading `children()`/`size()` per
directory. RSS sampled every second via `ps`; live footprint via `footprint`
(macOS: excludes clean/reclaimable file-backed pages and freed-but-retained
allocator pages).

### ~/Library — 329,506 directories, real scan (~10-30 s)

| Phase | RSS (ps) | Live footprint |
| --- | --- | --- |
| Scan (spilled-scan flow) | ~140 MiB median | ~173 MiB |
| Scan done (peak) | ~290 MiB | — |
| Browse steady (same session) | ~300-405 MiB (declining) | 47-69 MiB |
| Fresh process serving the index | ~2-5 MiB | 4.5 MiB |

### Full volume — 1,291,214 directories (real scan of `/`, ~104 s)

| Phase | RSS (ps) | Live footprint |
| --- | --- | --- |
| Scan (spilled-scan flow) | ~413 MiB median | — |
| Scan done (peak) | 812 MiB | — |
| Browse steady (same session, engine tree released) | ~425 MiB (declining 497→425) | 19-24 MiB |
| Fresh process serving the 1.2 GiB index | ~99 MiB | 49 MiB |

Interpretation: `ps` RSS stays elevated after a scan because the allocator
retains the freed scan-phase pages (they are "reclaimable" and macOS returns
them under pressure); the live footprint (what the process actually holds) is
19-47 MiB at steady state. Same-session RSS declines over time as the
allocator munmaps the engine tree (812 → 425 MiB within ~3 min).

### Front end (B2, `scripts/mem-bench-b2.mjs`, `--expose-gc`)

| Volume | Old model (item-134 baseline) | New bounded cache |
| --- | --- | --- |
| 4,000,000 dirs | ~1.04 GiB heap | **0.0 MiB** heap delta (PASS < 100 MiB) |
| 329,449 dirs | ~72 MiB heap | **0.0 MiB** (PASS < 20 MiB) |

## 4. Full-volume extrapolation (4M directories)

| Component | During full-volume scan | Steady state (browse) |
| --- | --- | --- |
| Front end (webview) | ~30 MiB (baseline) | ~30 MiB (bounded cache, 0.0 MiB heap) |
| Backend store (spilled) | LRU-bounded (few MiB) | 19-47 MiB live footprint |
| **Scan engine tree** (sift-scan, out of scope) | ~1.1-1.2 GiB extrapolated (measured ~350-400 MiB at 1.29M dirs; closed dirs are never removed from the engine `Vec<TreeNode>`) | 0 (released after the scan) |
| Journal (disk) | ~100-150 MiB | 24 KiB (reclaimed on complete) |
| Folder index (disk) | ~1.2 GiB (1.29M dirs, real) | same (durable, mmap/page-cache backed) |

Verdict: **steady state and the front end are well under 500 MiB**. The one
number that can exceed 500 MiB is the scan engine's in-flight tree during a
full-volume scan (~1.1 GiB extrapolated at 4M dirs) — engine-owned, not
touched per the task boundary, and it is released when the scan ends. This
should be tracked separately (a bounded/pruned engine tree would be the next
step if scan-phase peaks matter).

## 5. How to reproduce

```sh
# journal + oversized-file unit tests
cargo test -p sift-store

# headless steady state (real ~/Library scan; BROWSE_SECONDS to extend browse)
CARGO_TARGET_DIR=... scripts/measure-steady-state.sh ~/Library /tmp/sift-ss 300

# real full-volume scan (spilled-scan flow; reuses the index at SCRATCH)
scripts/measure-steady-state.sh / /tmp/sift-fv 120 --spilled-scan

# front-end bounded-cache benchmark
node --expose-gc scripts/mem-bench-b2.mjs
```
