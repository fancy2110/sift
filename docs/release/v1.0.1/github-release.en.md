## Highlights

Sift 1.0.1 focuses on scan correctness, isolated read-only quick views, AI authentication extensions and background watcher stability, while also fixing window dragging, startup sizing and scan performance. Existing cleanup safety boundaries are unchanged.

- Scan correctness and quick views: deep full scans now enforce stricter progress/size accounting, ancestor proofs and root validation; quick views add isolated read-only scans for selected folders that can be stopped, re-picked or promoted to a full scan without modifying the main index, analysis, history, permissions, watcher or auto-cleanup data.
- AI authentication: AI profiles now support custom request-header authentication and the Responses API while keeping API Key, Chat Completions and Claude Messages; sensitive values live only in the private local credential file (`0600` on Unix), settings echo only names and masks, and remote AI stays off by default.
- Smart suggestions and browsing: Smart now focuses on scan suggestions with consolidated read-only stale, unverified and rescan states; folder usage is consolidated in Browse; the home screen adds quick-view and folder-picker entries; the environment panel moves below routines and the dashboard route is removed.
- Cleanup scope and live-change safety: live listing changes are tracked so affected items and review scope stay conservatively read-only; the cleanup scope is gated by both rejected-directory summaries and live-change safety.
- Background watcher and memory: watcher overflow now drains bounded and defers a single full audit, watchdog traversal is bounded, rejected summaries are cached by generation and root, and events check WebView liveness before emitting — fixing the audit churn and hot paths behind sustained high CPU.
- Window and performance: title-bar dragging is restored and the startup window fits the work area; the scan switch idles slowly; scan subscriptions leave the UI thread, streamed directory rendering is bounded and hidden panels stop updating.

## What changed

### Scan and quick views

- Deep full-scan progress is recoverable; scoped rescans invalidate ancestor proofs, and roots that are deleted, replaced or unreadable revoke their proofs. A scan that completes without a root record is rejected for the requested root, and parent proofs cannot be restored through old signatures or listings.
- Added isolated read-only quick views and a folder picker: multiple roots scan independently in order with restricted directory descriptors, a separate scan generation and read-only gates; unknown sizes are not shown as zero and results never enter review or cleanup. Quick views can be stopped, re-picked or promoted to a full volume scan.
- Full scans, quick views and browsing keep scan generations, permissions, analysis, history and watcher data isolated; quick views never touch the main state.

### AI and authentication

- Settings support both API Key and custom request-header authentication, with Chat Completions, Responses and Claude Messages endpoints; legacy configurations keep working.
- Custom mode never reads the API Key and sends the configured headers; sensitive values live only in the private local credential file (`0600` on Unix) and settings echo only names and masks.
- Remote AI remains gated by the compile-time `remote-ai` feature plus explicit runtime consent; offline defaults, local rule fallback and cleanup guardrails are unchanged.

### Smart suggestions, browsing and cleanup scope

- Smart suggestions show only scan suggestions while manual items remain reviewable; stale reasons, read-only notes, rescan and on-demand permission details stay in the original card, with a compact layout when old suggestions exist; disabled cleanup and the rescan-clears-selection confirmation keep their semantics.
- Folder usage is consolidated into Browse, the home screen offers quick-view and folder-picker entries, and the environment panel sits below routines.
- Live listing changes in browsing and lists are tracked: affected directories, overlap checks and review blocking keep stale analysis or selections out of cleanup, while concrete targets remain gated by fingerprints, batch revisions and identity; the cleanup scope also conservatively rejects any directory with rejected entries.
- Rejected summaries and truncation state (count, truncation flag, digest) stay conservative: truncation keeps the permission card, a stale digest blocks cleanup, and old mocks fall back safely.

### Background watcher and stability

- When the watcher event drain hits `PENDING_CAP` it no longer restarts a full audit every loop; it keeps draining and defers a single audit. Pending selection now uses a bounded max-heap of at most 64 shallowest paths.
- The watchdog traverses with a bounded, recoverable DFS cursor instead of periodically restarting or pinning a full audit; event emission checks WebView liveness before sending and replaces every app event emission.
- Rejected summaries gain a generation and per-root cache that invalidate only when the set actually changes; the scan writer replaces the set and increments the generation in the same critical section.
- `lost_owner` is indexed by parent directory and only checks owners under pending parents; batched scan writes use a single locked `record_many`, fixing audit churn and hot paths under sustained write storms.

### Window, scan performance and UI

- Restored main-window title-bar dragging plus static drag regions on the home, sub-page and dashboard titles; default 1080×680 centered, clamped to the work area at startup, minimum 980×640, keeping native decorations, resizing and maximizing.
- The scan switch outer arc idles slowly and ramps smoothly on start/stop/completion/failure; reduced motion pauses both rings while keeping numbers, progress line and focus.
- Scan subscription lock waits and related synchronous commands moved off the Tauri sync dispatch path; the frontend reads on demand, coalesces list notifications, mounts progressively, skips hidden-panel updates and streams wide directories in pages.
- Added regression tests for deferred single audit after `PENDING_CAP`, bounded shallowest pending selection, non-UTF-8 path depth, `safe_dir` traversal and symlink-child rejection, `lost_owner` parent scoping and owner replacement, rejected-summary cache invalidation, and summary refresh after scan-writer completion.

### Version and release

- Unified `Cargo.toml`, `Cargo.lock`, `package.json`, `src-tauri/tauri.conf.json` and all eight workspace package versions on `1.0.1`.
- Added the `[1.0.1] - 2026-12-27` section to `CHANGELOG.md`; updated current-version references, download asset names and release-note links in the READMEs and product documentation to 1.0.1.
- No dependency versions, non-version `Cargo.lock` content, build configuration or release workflows were modified.

## Verification

- `pnpm check`: svelte-check 3930 files, 0 errors and 0 warnings; all eight locale dictionaries have 640 keys with matching placeholders.
- `pnpm build`: Vite production build succeeded (the existing >500 kB main chunk warning remains at 582.79 kB).
- `cargo metadata --locked`: passed, confirming `Cargo.lock` matches the workspace versions.
- `cargo test --workspace --locked`: 534 passed, 0 failed, 12 ignored by design (tests requiring real Trash, FSEvents or specific system environments).
- `python3 scripts/check-release.py version --target 1.0.1` and `readiness` passed; `python3 -m unittest discover -s scripts/tests -p 'test_*.py'` passed 28 tests.
- `git diff --check` passed.
- After the release commit is pushed to `main`, `windows.yml` `build` verifies it; pushing `v1.0.1` triggers `.github/workflows/release.yml` `preflight` → three-platform `build` → `verify` to build and verify draft assets and checksums, and `python3 scripts/check-release.py release --tag v1.0.1` re-verifies after publishing.

## Installation

- **macOS**: open `Sift_1.0.1_aarch64.dmg` and drag Sift into Applications. CI has the Apple Developer certificate and notarization credentials configured and signs and notarizes the app; the dmg itself is not separately notarized, which is expected.
- **Windows**: `Sift_1.0.1_x64-setup.exe` is unsigned for now; SmartScreen may warn about an unknown publisher — verify the SHA256, then choose "More info → Run anyway".
- **Linux**: install `Sift_1.0.1_amd64.deb` with your package manager, or make `Sift_1.0.1_amd64.AppImage` executable before running.
- Every platform's release assets ship with `SHA256SUMS-macos.txt`, `SHA256SUMS-windows.txt` and `SHA256SUMS-linux.txt`; verify after download.

## Known limitations

- The watcher root configuration can still create a recursive FSEvents watch on `/`; this release removes the audit churn from event overflow and three main hot paths, but sustained high event volume still has drain cost, directories with very many hard links still pay stat cost, and pending selection still iterates the pending set each loop.
- Background watching and quick views were not re-verified in a real Tauri window, against real user volumes or during long full-volume runs; a running app needs a restart to pick up the changes.
- Partial results, stale analysis, unverified receipts and unfinished scans stay read-only and disable cleanup; permission recovery requires manually rescanning the same scope once. Permanent deletion cannot be interrupted and stopping trash cleanup does not undo the current item; a race window remains between preflight and system file operations.
- Automatic and daily scheduled cleanup require the app to stay running; system-protected or unreadable directories provide only partial statistics.
- Automated verification uses production frontend components, a mock Tauri bridge and synthetic data; native Tauri windows, real system permissions, real Trash and permanent deletion, screen readers, and cross-platform desktop interaction and motion feel have not been fully verified on real devices on every platform.
- Windows and Linux installers remain unsigned and Linux artifacts are verified by SHA256 checksums; there is no in-app auto-updater.
- AI is optional and requires the user to configure a compatible endpoint and credentials, which may incur provider charges; without configuration Sift uses local rules only. Custom request headers and real gateways were only verified with local mocks, not real services or credentials.

## Full Changelog

https://github.com/fancy2110/sift/compare/v1.0.0...v1.0.1
