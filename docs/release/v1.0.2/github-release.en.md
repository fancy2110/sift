## Highlights

Sift 1.0.2 is a patch release focused on sustained background-watcher CPU and memory peaks and on pacing very wide background directory listings and sustained audits. Cleanup safety boundaries, dependencies and build configuration are unchanged.

- Indexed pending directories: the pending queue now keeps path and depth/arrival-order indexes so each loop selects up to 64 shallowest directories in bounded time with same-depth FIFO order, instead of traversing the whole backlog twice per loop; focus extraction, retries and clears update the index together.
- Link-owner checks outside the lock: `lost_owner` snapshots owners one parent directory at a time and runs filesystem metadata probes outside the lock, then revalidates the path before removing or reassigning owners; an audit is requested before starting one only for the live batch, and cold verification leaves unrelated jobs queued.
- Sustained-burst pacing: when a backlog persists, the watcher charges elapsed work against a conservative background duty cycle instead of sleeping a fixed 2 ms after 16 ms of work, giving other threads room to run.
- Streaming wide background listings: non-focused Unix background directory reads stream in pages (up to 2048 entries per page, reusing the scanner's chunked metadata reader with a portable fallback), keeping only directory edges and direct file bytes instead of building and serializing a full file listing; only a complete, identity-consistent EOF observation publishes a summary, and superseded live listings are replaced atomically in the same transaction.
- Long reads drain notifications at page boundaries (up to 4096 events, about every 160 ms or longer) so mutations on already-read pages queue another observation; focused reads, cold verification, overflow audit requests and explicit audit traversal keep their existing behavior.

## What changed

### Background watcher and pending queue

- Pending directories use a shared-path deduplication index ordered by depth and arrival sequence; depth is computed only on insertion, same-depth entries stay FIFO, and removal, retry, clear and focus extraction update the index together.
- Per-loop batch selection no longer grows linearly with the backlog; cold verification takes only the focus path, and audit roots and focus paths are added to the work set separately before deduplication.
- Whether to start an audit is decided from the current batch only; if size workers detect a lost owner and reassign it first, one audit request is still retained so deferred checks do not miss the moved owner.

### Hard-link owners and lock contention

- `lost_owner` snapshots owners per parent directory, performs filesystem calls outside the lock, and verifies the path after reacquiring the lock before removing or reassigning it; each file ID belongs to exactly one parent, so no sorting or deduplication is needed.
- Batched scan writes still use a single locked `record_many`, avoiding contention with size workers on the same lock.
- Idle 160 ms debounce, at most 4096 transport events per subscription per loop, parent-path coalescing and deferred audit on overflow are preserved.

### Wide background listings and database writes

- Non-focused Unix background directory reads use chunked metadata reading, probing up to 2048 entries first; over the limit the prefix is dropped and the read restarts in chunks, using `getattrlistbulk` on macOS with a portable chunked fallback on failure.
- Each page computes the signature and allocated bytes after hard-link deduplication while keeping directory edges; only a complete EOF observation with a consistent directory identity is committed, and cancellation publishes no partial data.
- In one transaction, child directory edges, direct file bytes and ancestor totals are replaced and the old listing cleared, avoiding building a file-listing JSON payload; identical signatures and direct bytes still reuse existing records, and later browsing that directory uses the normal on-demand read.
- During long reads, the main subscription is drained at page boundaries about every 160 ms or longer (up to 4096 events per drain); repeated changes in the same directory coalesce but keep one recheck so mutations on already-read pages are not missed.

### Performance and verification

- Synthetic microbenchmarks: batch selection plus owner checks for 4096 pending directories drop from about 6.3 ms to 0.14 ms median, and for 100,000 pending from about 160 ms to 0.14 ms median.
- Streaming a 100,000-file directory in the background test binary uses about 5% of one core and about 1 MB additional RSS, replacing roughly one core, about 22 MB and 100,000 file DTO rows.
- Isolated acceptance notes report dev idle at about 1.2–1.4% CPU with RSS stable around 140 MB.
- Isolated full test suite: 538 passed, 0 failed, 15 ignored by design; new regressions cover concurrent reassignment, pending batching/FIFO/focus/retries, wide observations matching the full listing without caching prefixes, and idle watcher behavior.

### Version and release

- Unified `Cargo.toml`, `Cargo.lock`, `package.json`, `src-tauri/tauri.conf.json` and all eight workspace package versions on `1.0.2`.
- Added the `[1.0.2] - 2026-12-30` section to `CHANGELOG.md`; updated current-version references, download asset names and release-note links in the READMEs and product documentation to 1.0.2.
- No dependency versions, non-version `Cargo.lock` content, build configuration or release workflows were modified.

## Verification

- `pnpm check`: Svelte type check and eight-locale dictionary key consistency passed.
- `cargo test --workspace --locked`: 538 passed, 0 failed, 15 ignored by design (tests requiring real Trash, FSEvents or specific system environments); this release changes only the version and documentation, not code.
- `cargo metadata --locked`: passed, confirming `Cargo.lock` matches the workspace versions.
- `python3 scripts/check-release.py version --target 1.0.2` and `readiness` passed; `python3 -m unittest discover -s scripts/tests -p 'test_*.py'` passed.
- `git diff --check` passed.
- The two fix commits were pushed to `main` first and verified by `windows.yml` `build`; the version commit is pushed to `main` and verified by `windows.yml` too; pushing `v1.0.2` triggers `.github/workflows/release.yml` `preflight` → three-platform `build` → `verify` to build and verify draft assets and checksums, and `python3 scripts/check-release.py release --tag v1.0.2` re-verifies after publishing.

## Installation

- **macOS**: open `Sift_1.0.2_aarch64.dmg` and drag Sift into Applications. CI has the Apple Developer certificate and notarization credentials configured and signs and notarizes the app; the dmg itself is not separately notarized, which is expected.
- **Windows**: `Sift_1.0.2_x64-setup.exe` is unsigned for now; SmartScreen may warn about an unknown publisher — verify the SHA256, then choose "More info → Run anyway".
- **Linux**: install `Sift_1.0.2_amd64.deb` with your package manager, or make `Sift_1.0.2_amd64.AppImage` executable before running.
- Every platform's release assets ship with `SHA256SUMS-macos.txt`, `SHA256SUMS-windows.txt` and `SHA256SUMS-linux.txt`; verify after download.

## Known limitations

- Pacing sustained backlogs by sleeping lowers throughput; a single background work unit cannot be preempted and sleep does not guarantee a fixed CPU ceiling. If one parent directory holds many hard links, the owner snapshot still scales with that directory's owner count.
- During a long read, other directories can queue but commits still wait for the current read to finish, and sustained writes still require rechecks; directory edges, hard-link ledgers and the audit queue still grow with their respective cardinalities.
- Explicit browsing of very wide directories, the memory backend and non-Unix platforms still use the full listing path.
- Background watching and wide listings were not re-verified in a real Tauri native window, against real user volumes or during long full-volume runs; a running app needs a restart to pick up the changes.
- Windows and Linux installers remain unsigned and Linux artifacts are verified by SHA256 checksums; there is no in-app auto-updater.

## Full Changelog

https://github.com/fancy2110/sift/compare/v1.0.1...v1.0.2
