## Highlights

0.6.6 finishes the manual-cleanup interaction rework: smart, browse, history and tasks entry points all go through one batch review with explicit receipts and read-only boundaries. It also separates browsing from scan control, shares permission details, improves keyboard and live preview behavior, and lands deterministic release checks as CI gates.

- Manual cleanup is reviewed before execution: the review shows the scan root, paths, safety verdicts, directory subtree impact and estimated cleanup size, and merges duplicate and nested paths. Trash is the default; permanent deletion requires explicit opt-in in the review, and changing the selection or method resets confirmation.
- Execution checks the scan epoch, live revision, root coverage, settings, protected paths and file identity, and returns per-item receipts with the actual method. Trash cleanup can stop remaining items while permanent deletion cannot be interrupted; missing or inconsistent receipts become unverified and lock cleanup until a rescan.
- Partial results, stale analysis, unverified receipts and unfinished scans are read-only and disable cleanup. Permission details are shared by home, smart and denied-directory views, show unread and requested counts, and remain reachable with a manual rescan after skipping authorization.
- Switching the volume in browse only navigates; explicitly scanning another volume asks to confirm stopping the old scan and waits for it to finish before starting once. A pending rescan asks before clearing selections.
- Added `scripts/check-release.py`, the `release-readiness` PR gate and `preflight`/`verify` release workflow jobs without changing artifact names or the manual draft-publish flow.

## What changed

### Manual cleanup batch review and execution checks

- Smart, browse, history and tasks share one review entry point, and the tray entry now opens the smart page. The review lists the scan root, actual paths, safety verdicts, directory subtree impact and estimated cleanup size, merging overlapping paths by parent directory. Only recyclable safe items are preselected; confirmation-required items and permanent deletes stay unchecked and batch selection never adds them. Selecting direct delete globally preselects nothing, the review still defaults to trash, and permanent deletion needs an explicit checkbox.
- `clean_paths` now receives the reviewed batch and returns the actual method with per-path results. Execution validates the scan epoch, live revision, root, completion state, permissions, exact coverage, settings, protected paths, analysis state and item fingerprints (size/mtime plus device/inode/ctime on Unix, creation time elsewhere). If any object changes during preflight or the method differs, the whole batch is rejected, and a remembered item never replaces the reviewed object.
- Trash cleanup can stop remaining items; results report success, failure, unattempted items and processed size without promising free disk space. Permanent deletion explicitly warns that it cannot be interrupted. Missing, duplicated, conflicting or method-mismatched receipts become unverified and block cleanup until a fresh rescan; the latest batch detail stays available for the current session and can be reopened.

### Scan, permission and browse separation

- When analysis finishes with suggestions, suggestions come first, while browsing remains available during analysis. The scan scope, last summary, space usage and analysis state are tracked separately, and rescanning asks before clearing old selections.
- Switching volumes in browse only changes the browsed location; explicitly starting a scan on another volume first asks to stop the old scan and waits for it to end, and starts no new scan if cancellation fails or times out. Partial results, stale analysis, unverified receipts and unfinished scans block cleanup; suggestions stay stale after permission recovery until the same scope is manually rescanned once.
- Home, smart and denied-directory views share permission details showing unread ranges and requested counts. Cancelling or mis-selecting an authorization request keeps the request recorded, and skipping the only request or leaving only system-limited directories keeps the details entry and manual rescan.

### Browsing, keyboard and live previews

- Row-open and add buttons are separate; arrow keys switch rows and tabs; Escape restores focus from review or preview; inactive tabs isolate focus with `inert`. Wide screens use columns and narrow screens use an overlay, keeping pagination and manual deep-path scrolling.
- Live sorting anchors on visible paths, rewrites reload the preview, and same-name replacement or moves dismiss the preview; continuing to browse dismisses the rescan notice.
- All eight interface languages (zh, zh-TW, en, hi, id, ja, ko, ru) cover the review, permission, scan and receipt copy with 587 keys each.

### Fixes

- Self-contradictory or abnormal receipts — success with an error, failure without a reason, missing or duplicate paths, or a method that differs from the request — no longer report success or processed size; they become unverified and keep cleanup disabled until a fresh complete scan and analysis succeed.
- Skipping the only authorization request or having only system-limited directories keeps the permission details entry on the home partial-result notice; details still show unread counts, the read-only explanation and manual rescan after skipping.
- Deep-path preview, same-name replacement notices, Escape focus return and live preview refresh on rewrite/replace/move stay consistent.

### CI and release gates

- Added `scripts/check-release.py` with `version`, `readiness`, `checks` and `release` subcommands, using only the Python standard library plus `git`/`gh`, with compact default lines, one-line `--json` and exit codes for pass, fail, pending and tool errors, plus offline self-tests in `scripts/tests/test_check_release.py`.
- Added `.github/workflows/release-check.yml`, running `release-readiness` (version consistency, CHANGELOG, bilingual release notes and script self-tests) on PRs to `main`; builds and tests continue to reuse the `build` job from `windows.yml`.
- `.github/workflows/release.yml` gained `preflight` and `verify`: before the expensive builds it checks the tag/version/CHANGELOG/release notes, and after the three-platform build and checksum upload it verifies draft assets and checksums with `release --tag <tag> --allow-draft --skip-workflow-run`. Artifact names, checksum filenames and the manual review-then-publish draft flow are unchanged.
- Added `docs/release/verification.md` and updated `docs/release/packaging.md`, `docs/release/preparation.md` and `README.md` with local/CI usage, exit codes and pre/post-release verification steps.

## Verification

- Independent acceptance for PR #193 at `cb747d9`: 45 checks, 37 passed, 0 failed, 3 limited and 5 unsupported in the current environment. The first round's conflicting-receipt false success and missing home entry after skipping permission were fixed and re-accepted. The independent browser probe covers 28 review scenarios, 11 scan scenarios and the home entry in 8 languages.
- `pnpm check` reported 0 errors and 0 warnings with 587 keys and matching placeholders in each of 8 languages; `pnpm build` succeeded (pre-existing HomeView duplicate import and >500 kB main chunk warnings remain).
- `node scripts/scan-regression.cjs`, `scripts/cleanup-review.cjs` (13 cleanup scenarios), `scripts/scan-feedback.cjs` and `scripts/scan-restore.cjs` passed.
- Rust: `cargo test -p sift --lib` passed 81 with 8 ignored; `cargo test -p sift-platform --lib trash::` passed 5 with 2 ignored; `cargo test --locked --workspace` passed; `cargo clippy --locked --workspace --all-targets` passed with pre-existing warnings (strict `-D warnings` still fails on the pre-existing `manual_find` at `crates/sift-apps/src/maintenance.rs`).
- `python3 scripts/check-release.py readiness` and `version` passed; `python3 -m unittest discover -s scripts/tests -p 'test_*.py'` passed; the release PR's `release-readiness` and `build` checks passed.
- After pushing `v0.6.6`, `.github/workflows/release.yml` `preflight` → three-platform `build` → `verify` all passed; after publishing, `python3 scripts/check-release.py release --tag v0.6.6` returned 0, verifying tag/version/release notes/8 assets/checksums/release workflow.

## Installation

- **macOS**: open the dmg and drag Sift into Applications. CI signs and notarizes the app when the Apple Developer certificate is configured; the dmg itself is not separately notarized, which is expected.
- **Windows**: the installer is unsigned for now; SmartScreen may warn — choose "More info → Run anyway".
- **Linux**: make the AppImage executable, or install the deb with your package manager.

## Known limitations

- Only the manual cleanup list and tray entry changed; rules, routines, automatic cleanup and uninstall keep their existing execution and authorization logic, and there is no cross-restart detail, treemap or automatic background rescan.
- With no independent coverage proof for read subtrees, cleanup is conservatively blocked on the whole scan; system limits can keep an entire volume read-only. Permanent deletion cannot be interrupted and stopping trash cleanup does not undo the current item; a race window remains between preflight and system file operations, and directory identity cannot prove every descendant is unchanged.
- File fingerprints add Unix device/inode/ctime or non-Unix creation time to size, type and modification time, reject execution when identity is unavailable, and read metadata per candidate; no large-scale performance benchmark was run.
- Automatic cleanup and uninstall remain out of scope for this change. Native Tauri windows, tray clicks and the `clean_paths` command wrapper were not end-to-end tested; real system authorization, real trash, real permanent deletion of user files, cross-platform desktop interaction and screen readers were not tested; translations were not reviewed by native speakers.
- Windows and Linux installers remain unsigned; Linux artifacts are verified by SHA256 checksums.

## Full Changelog

https://github.com/fancy2110/sift/compare/v0.6.5...v0.6.6
