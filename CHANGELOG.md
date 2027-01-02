# Changelog

All notable changes to this project are documented here.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.1.0] - 2027-01-02

Sift 1.1.0 improves Browse as a manual cleanup entry point, makes pending listings recover automatically, keeps notifications clear of bottom actions, and reduces the on-disk size of the SQLite folder index.

### Added

- Manual items selected in Browse can be reviewed and cleaned even before a full scan has completed. The existing per-batch review, protected-path checks, target validation and live-change checks still apply.

### Changed

- Browse retries pending directory listings with capped backoff and keeps row actions disabled until a listing is ready; navigating to another directory resets the retry.
- Removed the redundant parent-navigation button from Browse; breadcrumbs and the column path remain available for navigation.
- Toasts reposition around the bottom action area so notifications do not cover cleanup controls.
- Moved the SQLite folder index to schema v6. The first open atomically rebuilds the disposable scan index and clears stale scan-journal state; run a new scan to repopulate scan results. Preferences, saved decisions, routines and cleanup history remain in their separate files.

### Fixed

- Manual cleanup review now stays available across idle and stale scan epochs while target changes and other cleanup guardrails continue to block affected items.
- Browse no longer remains indefinitely in a loading state after its earlier listing retries are exhausted.

## [1.0.2] - 2026-12-30

Sift 1.0.2 is a patch release that reduces background watcher CPU and memory churn under sustained file activity and very wide directory listings, and paces sustained background audits. Cleanup safety boundaries, dependencies, build configuration and release workflows are unchanged.

### Changed

- Background watcher pending queue: pending directories are indexed by path and depth/arrival order, so each batch selects up to 64 shallowest entries in bounded time with same-depth FIFO order instead of traversing the whole backlog twice per loop; focus extraction, retries and clears update the index together.
- Link-owner checks: `lost_owner` snapshots one parent bucket at a time and runs filesystem metadata probes outside the lock, then revalidates the path before removing or reassigning owners; an audit is requested before starting one only for the live batch, while cold verification leaves unrelated jobs queued.
- Sustained bursts: when a backlog persists, the watcher charges elapsed work against a conservative background duty cycle instead of sleeping a fixed 2 ms after 16 ms of work, giving other threads room to run.
- Wide background listings: non-focused Unix directory reads stream in pages of up to 2048 entries using the scanner's chunked metadata reader (with a portable fallback), keeping directory edges and direct file bytes without serializing a giant file listing; only a complete, identity-consistent EOF observation publishes a summary and superseded live listings are invalidated atomically in the same transaction.
- Long reads drain notifications at page boundaries (up to 4096 events, about every 160 ms or longer) so mutations on already-read pages queue another observation; focused reads, cold verification, overflow audit requests and explicit audit traversal keep their existing behavior.
- Bumped every version source to `1.0.2`: `Cargo.toml` workspace version, workspace members through `version.workspace = true`, `Cargo.lock` workspace package versions, `package.json` and `src-tauri/tauri.conf.json`; updated current-version references, download asset names and release-note links in `README.md`, `README.en.md` and `docs/product/description.{zh,en}.md`; added `docs/release/v1.0.2/github-release.{zh,en}.md`.

### Fixed

- Background watcher no longer performs two full pending-backlog traversals per batch, eliminating the sustained CPU churn when many directories are pending.
- Hard-link owner probes no longer hold the scanner store lock during filesystem calls, removing lock contention with size workers while preserving concurrent reassignment.
- Very wide background directory listings no longer build and serialize a full file-row DTO in memory, lowering the temporary memory peak and avoiding repeated full re-reads after overflow.
- Regression tests cover concurrent owner reassignment, pending batching/FIFO/focus/retries, wide observation matching the full listing without caching prefixes, and idle watcher behavior.

### Performance

- Synthetic microbenchmarks: batch selection plus owner checks for 4096 pending directories drops from about 6.3 ms to 0.14 ms median, and for 100,000 pending from about 160 ms to 0.14 ms median.
- Streaming a 100,000-file directory in the background test binary uses about 5% of one core and about 1 MB additional RSS instead of roughly one core and 22 MB, retaining directory edges instead of 100,000 file rows.
- Isolated dev idle measurements are about 1.2–1.4% CPU with RSS stable around 140 MB.

### Notes

- No dependency versions, non-version `Cargo.lock` content, build configuration or release workflows were modified.
- Background watching and wide listings were not re-verified in a real Tauri window or during long full-volume runs; a running app needs a restart to pick up the changes. Explicit browsing of very wide directories, the memory backend and non-Unix platforms keep the full listing path.

## [1.0.1] - 2026-12-27

Sift 1.0.1 focuses on scan correctness, isolated read-only quick views, AI authentication extensions and background watcher stability, and fixes window dragging, startup sizing and scan performance. Cleanup safety boundaries are unchanged.

### Added

- Isolated read-only quick views and a folder picker: multiple roots scan independently in order with restricted directory descriptors, a separate scan generation and read-only gates; unknown sizes are not shown as zero; results never enter review or cleanup; quick views can be stopped, re-picked or promoted to a full volume scan.
- Custom request-header authentication and the Responses API for AI profiles, alongside API Key, Chat Completions and Claude Messages; legacy configurations keep working; custom mode never reads the API Key, sensitive header values live only in the private local credential file (`0600` on Unix), and settings echo only names and masks.
- Live listing change tracking for browsing and review: affected directories, overlap checks and review blocking keep stale analysis or selections out of cleanup while concrete targets remain gated by fingerprints, batch revisions and identity; the cleanup scope also conservatively rejects any directory with rejected entries.
- Regression tests for deferred single watcher audit after `PENDING_CAP`, bounded shallowest pending selection, non-UTF-8 path depth, `safe_dir` traversal and symlink-child rejection, `lost_owner` parent scoping and owner replacement, rejected-summary cache invalidation, and summary refresh after scan-writer completion.

### Changed

- Window: restored main-window title-bar dragging and static drag regions on home, sub-page and dashboard titles; default 1080×680 centered, clamped to the work area at startup, minimum 980×640, keeping native decorations, resizing and maximizing.
- Scan switch: the outer arc idles slowly and ramps smoothly on start/stop/completion/failure; reduced motion pauses both rings while keeping numbers, progress line and focus.
- Scan performance: subscription lock waits and related synchronous commands moved off the Tauri sync dispatch path; the frontend reads on demand, coalesces list notifications, mounts progressively, skips hidden-panel updates and streams wide directories in pages.
- Smart suggestions now focus on scan suggestions with consolidated read-only stale, unverified and rescan states; manual items remain reviewable. Folder usage is consolidated in Browse; the home screen adds quick-view and folder-picker entries; the environment panel moves below routines and the dashboard route is removed.
- Background watcher: when the event drain hits `PENDING_CAP` it keeps draining and defers a single audit instead of restarting a full audit every loop; pending selection uses a bounded max-heap of at most 64 shallowest paths; the watchdog traverses with a bounded recoverable DFS cursor; event emission checks WebView liveness before sending and replaces every app event emission.
- `lost_owner` is indexed by parent directory and only checks owners under pending parents; batched scan writes use a single locked `record_many`; rejected summaries gain a generation and per-root cache invalidated only when the set actually changes, and the scan writer replaces the set and increments the generation in the same critical section.
- Bumped every version source to `1.0.1`: `Cargo.toml` workspace version, workspace members through `version.workspace = true`, `Cargo.lock` workspace package versions, `package.json` and `src-tauri/tauri.conf.json`; updated current-version references, download asset names and release-note links in `README.md`, `README.en.md` and `docs/product/description.{zh,en}.md`; added `docs/release/v1.0.1/github-release.{zh,en}.md`.

### Fixed

- Deep full scans: scoped rescans invalidate ancestor proofs; roots that are deleted, replaced or unreadable revoke their proofs; a scan completing without a root record is rejected for the requested root; parent proofs cannot be restored through old signatures or listings; deep progress is recoverable.
- Watcher no longer re-enters full audits on every overflow loop, eliminating the sustained CPU churn from audit restarts; rejected-summary guard races removed.
- Cleanup scope combines the rejected-summary gate with live-change safety (`review_blocked`/`overlaps_change`); rejected summary truncation keeps the permission card and stale digests block cleanup.
- Window startup no longer overflows small work areas and title bars drag again.

### Performance

- Watcher hot paths: bounded shallowest pending selection, parent-indexed `lost_owner`, cached rejected summaries and deferred single audit; synthetic microbenchmarks show roughly 2x faster pending selection, 1.9–5x faster `lost_owner` and 500–1400x faster rejected-summary recomputation, and a 3-second write storm drops `fs://stale` emissions from 64 to 1.
- Scan progress subscriptions no longer block the UI thread and streamed directory rendering is bounded; the scan switch runs on a Web Animations timeline.

### Notes

- No dependency versions, non-version `Cargo.lock` content, build configuration or release workflows were modified.

## [1.0.0] - 2026-12-23

Sift 1.0.0 is the first stable open-source release. Product behavior is unchanged from 0.7.0 (which already shipped the full-circle scan switch, folder usage, cleanup review rework and scan main-thread optimizations); 1.0.0 adds the MIT license, rewrites the README and product documentation, adds real product screenshots, and aligns release metadata for the 1.0.0 release.

### Added

- Added the MIT License in `LICENSE` (`Copyright (c) 2026 Fancy2110`) and changed license metadata to MIT across the Cargo workspace and `package.json`.
- Rewrote `README.md` and `README.en.md` as the open-source project home: project positioning, feature highlights verified against the implementation, real product screenshots with synthetic data, GitHub Releases download/install and signature status, usage and AI/privacy boundaries, safety notes and known limitations, source build, tests and release checks, contributing, and MIT license.
- Added `docs/screenshots/` with ten product screenshots taken from the current production frontend using synthetic example data and a mock Tauri bridge: home idle/scanning/ready, folder usage, smart suggestions, cleanup review and receipt, explorer preview, permission read-only state and dark theme.
- Added `docs/release/v1.0.0/github-release.zh.md` and `docs/release/v1.0.0/github-release.en.md`.

### Changed

- Bumped every version source to `1.0.0`: `Cargo.toml` workspace version, workspace members through `version.workspace = true`, `Cargo.lock`, `package.json` and `src-tauri/tauri.conf.json`.
- Updated `docs/product/description.zh.md` and `docs/product/description.en.md` for 1.0.0 and the MIT license, correcting stale macOS-only, trash-only and AI-key wording to match the current cross-platform implementation.
- Documented the current safety model accurately: manual cleanup goes through a per-batch review and defaults to the OS Trash; permanent deletion requires enabling it in settings plus per-batch opt-in and cannot be interrupted; partial results, stale analysis, unverified receipts and unfinished scans stay read-only; permission recovery requires a manual rescan.
- Documented AI as explicitly optional: local rules work fully offline, remote adjudication is gated by the `remote-ai` feature plus runtime consent, keys live in a local `0600` file or environment variable, and only redacted path metadata is sent — never real absolute paths or file contents.

### Notes

- 0.7.0 already contains the full-circle scan switch, folder usage, cleanup review rework and scan main-thread performance work; 1.0.0 does not alter product logic or cleanup safety behavior.
- macOS release builds are signed and notarized when the Apple Developer secrets are configured; Windows and Linux installers remain unsigned and are verified by SHA256 checksums.
- The macOS arm64 release build runs on the `macos-15-intel` runner via `--target aarch64-apple-darwin` and scans the target-specific bundle directory for checksums, avoiding cancellations when GitHub cannot acquire an Apple Silicon hosted runner; the published `aarch64` asset names and architecture are unchanged.

## [0.6.2] - 2026-12-10

### Performance

- Long-running steady-state memory is now bounded well under 500 MiB: scan results are spilled to a SQLite index as the scan progresses instead of accumulating in RAM, and the front end browses the tree through on-demand subtree loads instead of holding the full scan result. A full-volume scan no longer keeps the whole tree resident on the backend or the front end.
- The folder index is served continuously from SQLite (`folder_db`): tree access is routed through a spillable store, the spill bulk-loads through unindexed staging tables, and explorer size reads are batched into one query so a spilled index still answers listings quickly.
- The front end keeps only a bounded browse cache (new `scan_children` command for drill browsing), with `pathToId` merged into a single path-keyed node map. Verified on a 4,000,000-directory benchmark: 0 MiB heap delta vs the ~1 GiB full-tree model it replaces.
- Stored directory nodes are slimmed (name/parentId derived, `ext` and `mtimeMs` dropped), file entries are no longer registered into `FolderIndex` during scan ingest, and listing eviction uses a min-heap LRU instead of a full scan.
- The in-memory scan tree (and the lingering coordinator) is released as soon as analysis finishes, and per-directory path entries are freed as directories are sized.
- Scan and browse behavior is unchanged: the scan engine was not modified and existing benchmarks show no regression.

### Changed

- Scan journal disk is reclaimed after a clean scan completion: `wal_checkpoint(TRUNCATE)` plus a guarded `VACUUM` (only when the file exceeds 100 MiB) shrink a 591 MiB journal to 24 KiB, the stale WAL is merged/truncated on completion and shutdown, and the dead `size-tree.json.oversized` dump is removed at startup — roughly 1.5 GiB of disk waste reclaimed.
- The duplicate global tree is gone: `size-tree` is merged into `FolderIndex`, which now owns the folder tree, directory listings, sizes and purpose.

### Fixed

- The scan tree is kept while authorization cards are pending, so the authorization flow stays usable.
- No more "no scan yet" toast once the scan tree has been released.

## [0.6.3] - 2026-12-12

### Fixed

- Fixed a data misalignment after a scan-interrupt recovery (journal resume): some parent directories reported a total size below the sum of their children. The fix adds a storage-side self-heal — once a scan completes, abnormal parent directories whose stored size is smaller than the sum of their children are recomputed to the children's sum, and previously polluted indexes are repaired on the next scan.

## [0.6.4] - 2026-12-13

### Added

- Live directory-size updates: file-system changes during and after a scan (creates, writes, truncations, atomic replacements, deletes and cross-parent moves) are watched and reflected in directory totals and listings without a full rescan. Ancestor sizes are updated bottom-up, an exactly-zero directory is shown as 0, and unreadable entries stay distinct from confirmed-empty ones.

### Fixed

- A conservative scan-resume guard: an interrupted scan whose journal can no longer prove parent continuity now falls back to a clean rescan instead of attaching recovered directories under the wrong parent, so directory totals can no longer silently under-count after an interrupt.
- Reconciliation runs in a single SQLite transaction: a complete listing deletes vanished edges and subtrees atomically (partial listings never guess-delete), direct-file contributions are persisted, and stale exact totals that could not be healed before are recomputed.
- Directory names with trailing spaces no longer let one directory's entries bleed into a neighbor's totals; system paths are kept verbatim and verified against the returned listing identity.
- A failed database write no longer leaves the UI showing an exact size the disk never received: write failures surface as stale/failed instead of a confirmed value.
- An idle page reload no longer loses the scan epoch or accepts an older size for the same path over a newer one.
- An audit that found no content change no longer discards the existing analysis.
- Wide directories (2,000+ entries) now render every row instead of the first 255.

### Performance

- Scan indexing is faster and lighter at every tested scale (same-machine, before/after): 511 directories 32.94→22.18 ms (empty index), 9,385 directories with an existing index 138.78→112.42 ms, 50,083 directories 911.38→676.10 ms; peak memory at 50,083 directories dropped from 110.94 MiB to 84.16 MiB.
- Scan and browse transfers are bounded: directory listings stream in pages and the engine event channel is capped by a byte budget, so slow consumers no longer let memory grow without limit.

## [0.6.5] - 2026-12-15

### Added

- Home now reports the real scan lifecycle separately from analysis: unscanned, scanning, stopping, stopped, failed, analyzing, analysis failed, suggestions, no suggestions, partial results and stale, with the actual scan scope and labelled file, directory and size counts. A finished scan no longer reuses the previous suggestions, and a new scan keeps only the last completed summary while running.
- Opening or re-focusing a persisted tree after a restart now runs one bounded cold verification pass: it walks up to 128 directories and 4,096 entries under a 500 ms cooperative budget (2 MiB soft threshold), skips special volumes, other devices, application-data subtrees and linked directories, and folds added, deleted or moved entries into ancestor totals bottom-up. A pass that hits its budget publishes only completely read directories and keeps a "last recorded, pending verification" note instead of claiming an exact total.
- Permission recovery is tracked as a scope: denied directories hide empty states, counts and AI explanations; the authorization drawer follows confirmed state and ignores late batches from the same scan epoch; home shows a partial lower bound while directories remain denied and becomes exact as they recover. Smart analysis stays stale and cleanup remains disabled until a manual rescan.

### Changed

- Explorer returns to a directory on its original page and visible-row position (last 32 directories, up to 3,600 rows each, reset on a new scan); deleting the anchor falls back to the valid scroll range. Mixed listings count all items and keep pagination totals, and same-name replacement, live rewrites, truncation, delete, move and preview all refresh correctly.
- Deep-path breadcrumbs measure the actual container width and keep the current segment visible on selection, preview open/close, navigation or window resize; long names ellipsize with the full title in the tooltip, and manual horizontal scrolling is not reset.
- All eight interface languages cover the new scan states, pending-verification notes and permission counts.

### Fixed

- Cancelling a scan no longer stalls when a directory page is mid-flight and is not misreported as a scan failure; stopping and rescanning a large fixture completes with the full file and directory counts. Switching pages or volumes during a scan no longer attributes paths to the wrong scan or starts a duplicate scan.
- Scanning and browsing a tree whose child listings are still arriving no longer flip an incomplete listing to an empty state; existing rows stay browsable while the full index catches up.
- A stale analysis now shows a visible, enabled manual rescan instead of silently keeping old selections; the cleanup command re-checks the scan epoch and staleness in the backend, and no automatic rescan, analysis or cleanup is started.
- Offline changes made while Sift was closed (create, rewrite, delete, move within or across branches) are reflected in ancestor and per-directory totals on the first focused verification, without an implicit full scan.
- File previews verify readability before showing an empty file and surface read failures instead of silently rendering a blank preview.
- The filesystem watcher keeps the scan subscription alive while Explorer focuses a directory outside the scan root and still reconciles changes under the root.

### Performance

- Same-machine independent comparison: restart-to-correct-size converged 20/20 runs (median 561 ms, P95 613 ms) versus 0/20 in the first round; a small tree adds 3 directory reads and 3 entries to the first cached listing (median +0.063 ms), while browser first contentful paint is unchanged (60 ms median / 68 ms P95).

## [0.6.6] - 2026-12-16

### Added

- Manual cleanup now goes through one batch review for every entry point (smart, browse, history, tasks), and the tray entry opens the smart page. The review lists the scan root, paths, safety verdicts, directory subtree impact and estimated cleanup size, and merges duplicate and nested paths. Only recyclable safe items are preselected; confirmation-required items and permanent deletes stay unchecked, trash is the default, and permanent deletion requires explicit opt-in in the review. Changing the selection or method resets the confirmation.
- Cleanup execution validates the reviewed batch against the scan epoch, live revision, root coverage, settings, protected paths and per-item fingerprints (size/mtime plus device/inode/ctime on Unix, creation time elsewhere) and returns the actual method with per-item results. Trash cleanup can stop remaining items while permanent deletion cannot be interrupted. Missing, conflicting or inconsistent receipts lock cleanup until a fresh complete scan and analysis succeed. The latest batch detail stays available for the rest of the session.
- Permission details are shared by home, smart and denied-directory views and show unread and requested counts. Skipping an authorization request or leaving only system-limited directories still keeps the details entry and manual rescan available, and suggestions stay stale after permission recovery until a manual rescan.
- Browsing and scanning are separated: switching the volume in browse only navigates, while explicitly scanning another volume asks to confirm stopping the old scan, waits for it to finish and starts exactly one new scan. A pending rescan asks before clearing selections.
- Keyboard, focus and live-preview improvements: separate row-open and add buttons, arrow-key row and tab navigation, Escape focus restoration for the review and preview, focus isolation for inactive tabs (`inert`), visible-path anchoring for live sorting, refreshed previews on rewrite, and preview dismissal on same-name replacement or move.
- All eight interface languages cover the new review, permission and scan copy.

### Changed

- Partial results, stale analysis, unverified receipts and unfinished scans are read-only and disable cleanup even when findings or a valid analysis exist; analysis stays browsable but cleanup requires a complete, current, permission-clear scan.

### Fixed

- Cleanup receipts that conflict with themselves (for example success with an error, failure without a reason, or a missing/duplicated path) or do not match the requested method are treated as unverified instead of reporting success or processed bytes.
- Permission details remain accessible after skipping the only authorization request or when only system-limited directories remain, so home keeps the partial-result details entry and manual rescan action.
- Deep-path preview, same-name replacement notices, Escape focus return and live preview refresh on rewrite/replace/move.

### CI & Release

- Added deterministic release checks in `scripts/check-release.py` (`version`, `readiness`, `checks`, `release`) with offline unit tests in `scripts/tests/test_check_release.py`.
- Added the `release-check` workflow (`release-readiness` job on PRs to `main`) and `preflight`/`verify` jobs to `release.yml`, which validate tag/version/CHANGELOG/release notes before the platform builds and verify the draft assets and checksums after the build matrix, without changing artifact names or the manual draft-publish flow.
- Documented release/status checks, exit codes and pre/post-release verification in `docs/release/verification.md`, `docs/release/packaging.md`, `docs/release/preparation.md` and `README.md`, and ignored Python bytecode from the script tests.

## [0.7.0] - 2026-12-17

### Added

- The home screen now uses a full-circle scan switch: the volume name is shown statically with the full path available via tooltip and accessible label, and the whole disc and outer arc form one native button supporting mouse, Space and Enter. The idle switch shows a power icon; starting a scan accelerates the outer arc and counter-rotates the inner ticks, draws progress from the top (capped at 99% until completion), and shows percentage, total capacity and elapsed time inside the disc while analysis time is excluded. Stopping locks the button and freezes the numbers until the matching-epoch terminal event, cancellation restores timing, and reduced-motion mode keeps the numbers, progress line and focus.
- Added the disk folder usage view: the dashboard card shows the used ratio, the folder list shows each directory's share of the volume capacity with hover and keyboard-focus linkage, and clicking a row drills down. Suggestion selection and expansion are independent, path navigation returns to the original row, and the footer total uses the deduplicated list.
- Analysis invalidation now shows a dismissible notice that can rescan, auto-dismisses 4.5 s after hover or focus leaves, and does not change selections or cleanup permission; unverified receipts keep an independent notice and lock retry until rescan.
- Cleanup review defaults every batch to trash; permanent deletion requires enabling the setting and opting in per batch, and changing method, removing an item or invalidation resets authorization. Only trash cleanup can stop remaining items. History shows the latest batch's success, failure, unattempted items and processed size for the session, and abnormal receipts are marked unverified as a batch until rescan.
- All eight interface languages (zh, zh-TW, en, hi, id, ja, ko, ru) cover the new disk, review and notice copy with 602 keys each and matching placeholders.

### Changed

- Dashboard and folder shares use the whole-volume capacity as denominator: an invalid denominator hides the share graphic while keeping the summary row, and unverified directories show a placeholder instead of an exact share. Hover and keyboard focus no longer shift layout at 1280×832 or 980×640.
- Permission details remain reachable from home, smart and denied-folder views with unread and requested counts; after permission recovery suggestions stay stale until the same scope is manually rescanned once. Rescanning asks before clearing selections, and switching volumes in browse only navigates.
- Cleanup execution keeps the existing scan-epoch, coverage, permission, exact-coverage, settings, protected-path, analysis and preflight checks; only trash mode exposes stopping remaining items, and permanent deletion cannot be interrupted.

### Fixed

- Unverified folder shares keep a stable row layout and hide the exact progress arc behind a dash; a missing volume denominator hides the chart without dropping the summary row.
- Analysis invalidation, stale selections and abnormal receipts stay read-only until a complete fresh scan and analysis succeed; permission recovery no longer leaves stale suggestions actionable.
- Review/selection separation, Escape focus restoration, live preview refresh/replacement handling and pagination/scroll anchoring remain consistent with the new folder and review layouts.

### Performance

- Scan progress no longer re-sorts, copies or notifies wide directory lists on every batch: pure progress updates keep the list snapshot, the node cache uses `Map` insertion order as LRU order without linear lookups, and the folder/explorer views convert and render only the requested page from the already-sorted snapshot (300 rows initially, then load more while a wide directory is still streaming). The Rust 64 ms batching, scan protocol and stop gating are unchanged.
- The scan ring keeps constant-speed rotation on a Web Animations timeline and only runs frame callbacks during speed ramps; reduced motion, stop freezing and focus behavior are preserved.
- In a synthetic Tauri bridge measurement (Chrome 159, 1280×832, production bundle, 12,008 subdirectories, 40 batches every 64 ms, `442d7e1` → `168a0b7`): directory page pure progress main-thread total 2793 → 45 ms, ≥50 ms long tasks 40 → 0, max frame gap 133 → 17 ms; directory page progress+sizes 5276 → 270 ms, long tasks 75 → 0, max gap 150 → 17 ms; explorer pure progress 766 → 41 ms; home pure progress 123 → 49 ms. During continuous updates: opening the directory page 2204 → 181 ms, scrolling 237 → 69 ms, returning 887 → 80 ms, keyboard stop 31 → 31 ms, and delivery of 40 size batches 5191 → 2564 ms. These numbers exclude native WebView, IPC serialization and disk I/O.

## [Unreleased]

## [0.6.1] - 2026-11-26

### Added

- Routine editing: the composer prefills title, cadence and paths, and saving now updates the routine in place under the same id instead of creating a duplicate row. The id, source prefix (`custom:` / `ai:` / `default:`), enabled state, run mode and `average_bytes` size history are all preserved; kind-based routines without paths can only change title and cadence.
- `save_routine_draft` accepts an optional `id` for the in-place update, with the edit logic extracted into pure `hits_protected` / `apply_routine_edit` helpers.
- The browser mock backend mirrors the same-id update semantics, keeping enabled state, mode, kind and size history and rejecting unknown ids with `err.routineNotFound`.
- Two new `ai_routine` unit tests cover state/size-history retention on edit and kind-based routine edits keeping their family.

### Changed

- Routine and cleanup-rule row "more" menus now render through one shared `TaskMoreMenu` component with identical items, order, icons and disabled states: Run now / Edit / Delete, with Delete kept in the danger style. When `enabled=false`, "Run now" is disabled on both rows.
- Behavior change: the routine row menu no longer shows the "switch auto/confirm mode" entry so both menus expose the exact same item set. The backend `toggle_routine_mode` command, store method and i18n keys are retained; Auto mode is still not consumed by any scheduler.

### Accessibility

- The menu popover now exposes `menu` / `menuitem` roles, `aria-disabled`, `tabindex`, focus on open and Escape dismissal.
- The rule card outer `role="button"` div is now a real `<button>`, fixing the switch and the menu being swallowed as accessibility children of the card.

### Known limitations

- The IPC layering difference is unchanged: `run_routine` rejects disabled routines with `err.routineDisabled`, while `run_cleanup_rule` does not check `enabled`; only the front end gates "Run now" for rules.
- Pre-existing behavior preserved: editing a rule through the composer still persists `enabled: true`, so a disabled rule is re-enabled when it is edited.

## [0.6.0] - 2026-11-24

### Added

- Store now owns the file tree, directory listings, sizes and purpose; all views read the same in-memory tree.
- Compact `tree.snapshot.gz` persistence: 20k directories / 200k entries measured at 0.6 MiB; cold restore 28 ms, warm list+size 42 µs for 200 queries.
- `tree_validate` audit tool checks listing edges and parent/child size consistency.
- Store business revisions (`store://business-changed`) and directory/size revisions for subscribers.
- Manual routine execution now reports running / empty / success / partial failure.

### Changed

- Browsing paints the directory listing first, then loads all missing child sizes in one parallel batch (up to 4 walkers).
- Parent totals are always the sum of their direct children, including files; a scan ingest recomputes the whole tree.
- Directory sizes are marked verified/unverified; scan/derived values no longer suppress a recursive measurement.
- Size walks skip `/System/Volumes/Data` as an independent volume; it is never counted under `/System` or `/System/Volumes` and is hidden from the Volumes child list to avoid duplication.

### Fixed

- `/System` and `/Users` no longer show a parent total that disagrees with the visible rows.
- Opening a folder no longer blocks on legacy `size-tree.json` parsing.
- Enabled cleanup rules run on every daily scheduled pass, independent of the findings auto-execute switch.
- Removed the legacy `size-tree.json` write path and delete the old file after a valid snapshot exists.


## [0.5.3] - 2026-11-17

### Fixed

- Cleanup rules can no longer target a protected folder: saving and running a rule both validate against the protected list.
- Environment panel columns share a fixed row height and a flex column, so apps, package managers and suggestions line up.
- Removed the unused `dir_children_sizes` command and the leftover per-folder scan queue.

### Added

- File preview detects formats from content: images by magic bytes, any mostly-UTF-8 file as text (scripts, LICENSE, extensionless files).

## [0.5.2] - 2026-11-17

### Changed

- Folder sizes now use a cross-platform allocation algorithm instead of the `du` binary: allocated blocks on Unix, `GetCompressedFileSizeW` on Windows, with hardlink dedupe (Unix inode, Windows volume+file index). Verified on macOS: Documents 232.32 GB vs `du` 232.30 GB.
- Opening a folder returns its size and every immediate child's size from one traversal; results feed the shared Rust index.

### Fixed

- The size walk ignored allocation and summed `len()`; it also truncated at 200,000 entries, which under-reported large folders (Users showed 631 GB against a `du` baseline of 824 GB). Both fixed.
- A completed scan now reports 100% even when coverage stalls below 1 from compression or denied folders.
- Explorer listings never wait on the index lock and always leave their loading state; sizes load per folder.

## [0.5.1] - 2026-11-13

### Added

- File preview: clicking a file opens an overlay on the right half of the explorer — text files show their first 64 KB, images render inline up to 8 MB, everything else falls back to file details.
- Clicking outside any popover closes it (shared `clickOutside` action), including the disk picker and the routine More menu; both also close on Escape.
- Routine rows show a visible enable switch and collapse 立即执行 / 切换模式 / 删除 into one More dropdown; disabled routines refuse to run.
- Home falls back to the root folder size (seeded from the volume's used bytes into the shared size cache) when there are no reclaimable items yet; the reclaimable total follows the latest analysis at startup and after scans, scheduled passes and rule cleanups.

### Fixed

- The Explorer filled folder sizes for every unsized folder and no longer blanks a row while its walk is running; totals and listings are shared through persisted caches, and cleanups debit them instead of clearing.
- Startup no longer raises a 分析失败 toast for the normal "no scan yet" state, and toasts no longer flash or shift the page (removed backdrop blur, contained paint).
- The path bar starts at the root item and no longer repeats the volume name; chevron segments interlock without gaps.

## [0.5.0] - 2026-11-12

### Added

- Explorer two-pane work landed on a single full-width list: the top bar carries a Finder-style chevron path (root first), the header names the folder with its item count, recursive size and, after an explanation, what the folder is for.
- One press of AI 解读 rescans the folder and asks the model for a per-child verdict (Deletable / Careful / Keep) shown at the right edge of each row, with a purpose tooltip; old directories now carry how long they have been unused, and folders untouched for 180+ days are treated as candidates for attention.
- Directory totals include every subdirectory; listings and recursive sizes share a persistent global cache (30 min) so one scan serves every view and survives restarts. Cleanup and manual rescans invalidate it.
- Routines have an enable switch; mined suggestions are inserted into the list once, disabled, and deleted suggestions never return.
- Storage health moved into the dashboard tile: health state, free percentage, free/used bytes and a usage bar, refreshed at launch and every minute.
- Custom analysis prompt ("skill") in settings, appended to directory analysis and routine drafts, plus provider presets for Ollama, OpenRouter and SiliconFlow behind a dropdown.
- Protected folders: a list saved in settings; the explorer refuses to add them and routine drafts reject them.
- Default weekly routines are seeded once for Downloads and Desktop screenshots (approve mode, editable, deletable).

### Fixed

- Breadcrumb no longer repeats the volume name shown by the disk picker, and its segments interlock instead of leaving gaps.
- Selected AI profile card uses a softer border and no doubled focus outline.

## [0.4.0] - 2026-11-11

### Added

- Full app uninstall flow in the UI: build a plan, choose artifacts, move them to Sift's quarantine and restore them later.
- Shared-path detection: a path used by another installed app is downgraded from auto-safe to review and labeled in the plan.
- Homebrew Cask `zap` recipes: the planner probes the installed cask on demand, parses its trash/rmdir/delete entries and merges them into the plan.
- Package-manager action runner: a closed command catalog (`brew cleanup`, `pnpm store prune`, `npm cache verify`, `pip cache purge`, ...), no shell, static arguments and a timeout. Every run requires confirmation and updates the hint lifecycle.
- Model maintenance suggestions: the prompt can request a `maintenance` array; answers are parsed, restricted to the closed action vocabulary and stored as `Proposed` hints.
- Linux app inventory from `.desktop` entries (including flatpak exports) and Windows app inventory from the registry uninstall keys.
- Event-driven environment invalidation: a watcher on the application directories marks the five-minute cache dirty when apps are installed or removed.

### Changed

- Maintenance hints now carry model reason/impact text, success/failure counts and a last-validated timestamp.
- Successful package-manager actions move the matching hint to `Validated`; failures move it to `Stale`.
- The uninstall planner merges recipe evidence with conventional paths and keeps the stronger source.

### Known limitations

- Windows registry and Linux `.desktop` inventory are best-effort and not exercised on those platforms by CI; macOS remains the primary target.
- The package-manager runner covers a conservative subset of actions; project-scoped commands and system package managers are not runnable from the UI.
- Homebrew zap lookup guesses the cask slug from the app name and only covers installed casks.
- System-scope and admin-only uninstall artifacts are shown but not executed.
- The environment watcher is non-recursive on the application directories and uses a dirty flag, not a full event pipeline.

## [0.3.0] - 2026-11-10

### Added

- New `sift-apps` environment inventory: macOS application identity, detected package managers and their versions, and project manifests/lockfiles.
- A redacted `ScanContext` is now part of every analysis; the AI prompt receives a bounded environment summary (apps, package managers, projects) without real home paths or file contents.
- Environment snapshots are cached for five minutes so repeated analyses do not re-probe every app and toolchain.
- Maintenance hints derived from package-manager capabilities (`cleanCache`, `pruneStore`, `removeOldVersion`, ...), persisted with a `Proposed → Validated → Rejected/Stale` lifecycle.
- Read-only app uninstall planning: conventional support/cache/preferences/container/log paths classified as auto-safe, review or keep.
- Reversible uninstall execution: selected artifacts move to a Sift quarantine with a manifest, and can be restored; paths outside the plan are rejected.
- New Tauri commands: `environment_summary`, `refresh_environment`, `plan_app_uninstall`, `execute_app_uninstall`, `restore_app_uninstall`.
- Dashboard "Environment" panel showing detected apps, package managers and maintenance hints.
- Tests for context redaction/fingerprints, project detection, maintenance hint selection, uninstall planning and quarantine round-trips.

### Changed

- AI adjudication can now use the environment context; the set of candidates allowed to leave the machine is unchanged.
- The local store gains `environment.json` alongside verdicts, cleanables, decisions, settings, history and routines.

### Known limitations

- Application inventory is macOS-only in this release; Windows and Linux return an empty app list while the context shape stays stable.
- Package-manager capabilities are catalogued and displayed as hints, but no command runner UI ships yet; nothing is executed automatically.
- Model-produced maintenance hints are not parsed yet; hints in this release come from the local capability catalog.
- Uninstall execution has backend commands and a quarantine/undo path, but no dedicated UI flow; system-scope and admin-only artifacts are not executed.
- Environment refresh is time-based (five minutes), not yet event-driven on app install/uninstall.

## [0.2.0] - 2026-11-06

### Added

- Finder-style column browser in Explorer, with a linked two-pane layout and a chevron path bar.
- Per-child AI verdicts inline on every Explorer row, plus an AI explanation for the selected folder.
- Folder-total cache with an explicit rescan, and auto-scanning of the selected folder's total.
- Size sorting and visible analysis progress in list views.
- Custom AI analysis prompt, a provider dropdown and more provider presets.
- Scheduled tasks can run analyse-only or auto-execute, and scheduled findings stay pending until you act.

### Changed

- Explorer keeps the disk selection and breadcrumb trail; the left pane shows the parent of the right directory.
- Settings: AI options are consolidated, and auto-clean moved to the bottom of the group.
- Explorer refreshes whenever its tab becomes active.
- Release builds now use the macOS 15 runner (macOS 14 images were retired on 2026-11-02).

### Fixed

- Tray menu-bar glyph now fills its canvas and is easier to see.
- Root is the first breadcrumb; the duplicated volume label is gone.
- AI progress is shown on the button, and answers follow the UI language.
- Explorer rows stay consistent when the left pane or breadcrumb changes.

### Known limitations

- macOS is the primary tested platform; Windows and Linux builds are available but still being validated.

## [0.1.0] - 2026-10-26

### Added

- Disk and directory scanning with live progress and cancellation.
- Tree browser with size shares and a smart list with a "selected only" filter.
- Trash-only cleanup with per-item results, cancellation and history.
- Local rule nomination plus optional AI adjudication that can only confirm or soften a verdict.
- Multiple AI provider profiles with per-profile keys: Volcengine ARK (platform and Agent Plan), DeepSeek, OpenAI, Anthropic Claude.
- Scheduled tasks: path routines with daily/weekly/monthly cadence, and directory + file-name regex rules with an optional age filter.
- Three ways to create a scheduled task: manual form, rule matching, and an AI-generated draft.
- Menu-bar free-space monitoring, low-space warnings and scheduled cleanup.
- Eight interface languages: zh-CN, zh-TW, en, ja, ko, hi, id, ru.
- Lucide icon set with light and dark themes.

### Changed

- Saved routines and cleanup rules share one "Scheduled tasks" list and one creation dialog.
- AI provider keys are stored in `~/Library/Application Support/Sift/` (mode 0600) instead of the macOS Keychain.
- AI requests run off the main thread with a 120 s timeout and readable transport errors.

### Fixed

- Deleting files updates ancestor directory sizes and volume capacity.
- Cancelling a rescan no longer leaves stale state.
- macOS trash moves no longer trigger per-item sounds.
- Fingerprint checks compare logical sizes, so files are deletable.
- Cadence labels and AI provider endpoint normalization are corrected.

### Known limitations

- macOS only; Windows and Linux are still in progress.
- AI features require your own API key and are billed by the provider.

[Unreleased]: https://github.com/fancy2110/sift/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/fancy2110/sift/releases/tag/v0.2.0
[0.1.0]: https://github.com/fancy2110/sift/releases/tag/v0.1.0
