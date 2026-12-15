## Highlights

0.6.5 closes the second round of scan-experience findings: home scan state and progress, offline size recovery after restart, permission-recovery accounting, deep-path display, and pagination/live-update consistency.

- Home reports the real scan lifecycle — unscanned, scanning, stopping, stopped, failed, analyzing, analysis failed, suggestions, no suggestions, partial results and stale — with the actual scope and separate file, directory and space counts. It no longer shows the "already optimal" message before anything has been scanned.
- Opening or re-focusing a persisted tree after a restart runs one bounded cold verification pass. Offline creates, rewrites, deletes and moves are reconciled bottom-up into ancestor totals; when the budget is reached, the UI keeps a "last recorded, pending verification" note instead of claiming an exact total.
- Denied directories no longer appear as empty directories. The authorization drawer follows confirmed state and ignores late batches from the same scan epoch; home moves from a partial lower bound to the exact total as permissions recover, while analysis stays stale and cleanup remains disabled.
- Deep-path breadcrumbs measure the real container width and keep the current segment visible after selection, preview toggles, navigation or resize; long names ellipsize with the full title preserved.
- Pagination position on return, empty-file preview, scan cancellation, page/volume switches during a scan, same-name replacement and out-of-order live events are fixed.

## What changed

### Home and scan state

- A real scan lifecycle: unscanned, scanning, stopping, stopped and failed, plus analyzing, not analyzed, analysis failed, suggestions, no suggestions, partial results and stale. A running scan shows only the last completed summary and never reuses old suggestions.
- Scan events and the subscription snapshot carry final stats, denied paths and awaiting counts. The front end restores quick scans by epoch, filters stale events and late analyses, and checks the epoch on cancellation.
- Cancelling a scan with a partially read directory page is no longer misreported as a failure, and a prefix is never published as a complete listing. Stopping and rescanning a 120,080-file fixture finishes with the full file and directory counts.
- Switching pages, scopes or volumes during a scan no longer attributes paths to the wrong scan or starts a duplicate scan. Incomplete listings no longer flip to an empty state, and existing rows stay browsable while the complete index catches up.

### Offline restart and live updates

- When a restart has no continuous event cursor, opening or re-focusing a persisted tree triggers one bounded verification pass: at most 128 directories, 4,096 entries, a 500 ms cooperative budget and a 2 MiB soft threshold. It skips special volumes, other devices, application-data subtrees and linked directories, and never starts an implicit full scan, analysis or cleanup.
- File events and permission refreshes carry the current readable size, exactness and rejected paths. Same-epoch, same-root changes are applied in one transaction and update ancestor totals bottom-up; offline creates, rewrites, deletes and cross-branch moves converge on the first focused verification.
- Live creates, rewrites, truncations and moves update directory totals continuously; first-, second- and third-level directories and the root stay consistent.
- The scan subscription stays alive when Explorer focuses a directory outside the scan root: changes under the root are still reconciled and the outside focus still gets a listing refresh.

### Permission recovery

- Denied directories hide empty states, counts and AI explanations instead of pretending to be empty. The permission drawer follows confirmed state, and a late batch from the same epoch cannot re-insert an already recovered item.
- Home distinguishes a partial readable amount from an exact total: while directories remain denied it shows a lower bound; recovery moves 4 KiB partial → ≥12 KiB → 24 KiB exact and the awaiting count 2 → 1 → 0. Analysis stays stale and cleanup stays disabled until a manual rescan.

### Deep paths and browsing

- Breadcrumbs place the current segment using the actual container width after selection, preview toggle, navigation or resize; long names ellipsize with the full title in the tooltip, and deliberate horizontal scrolling is not reset.
- Returning to a directory restores the original page and visible-row position from the latest snapshot: the last 32 directories, up to 3,600 rows each, reset on a new scan; deleting the anchor falls back to the valid scroll range.
- Mixed listings count all items and keep pagination totals; a 601-entry directory keeps correct ordering across paging, same-name replacement, live rewrite, truncation, delete, move and preview.
- Empty files are verified readable before showing empty / 0 B; read failures surface as errors instead of a silently blank preview.
- All eight interface languages cover the new scan states, pending-verification notes and permission counts.

### Stale analysis and cleanup entry points

- The smart page shows a stale notice after files change and offers a visible, enabled manual rescan; the button, front-end caller and Rust cleanup command all check the scan epoch and staleness.
- Stale state hides old selections and does not auto-rescan, auto-analyse or auto-clean. Rescanning the original scope once restores results at the latest sizes.

## Verification

- Independent native WebKit acceptance: 222 unique checkpoints with zero failures (170 base passed, 40 extended passed; 8 limited and 4 unsupported listed separately), plus 4 directory/entry budget checks passed.
- Development regression: 38 native tests passed (6 ignored by default), 47 Store tests passed, the 120,080-file stop/rescan fixture passed, and the deep watcher 24-frame latency run passed.
- `pnpm check` reported 0 errors with 555 keys in each of 8 locales; `pnpm build` and `cargo build --locked -p sift --features tauri/custom-protocol` passed; `cargo test --locked --workspace` passed.
- This release also makes the macOS watcher focus test independent of asynchronous FSEvents arming and the Windows store interruption test use native path separators, and replaces non-octal test permission literals so `cargo clippy --workspace --all-targets` passes on current stable.

## Installation

- **macOS**: open the dmg and drag Sift into Applications. CI signs and notarizes the app with the Apple Developer certificate; the dmg itself is not separately notarized, which is expected.
- **Windows**: the installer is unsigned for now; SmartScreen may warn — choose "More info → Run anyway".
- **Linux**: make the AppImage executable, or install the deb with your package manager.

## Known limitations

- Cold-start verification is bounded: large changes beyond the directory, entry or time budget keep a "last recorded, pending verification" note and need focus on the relevant subtree or a manual rescan to converge fully; whole-tree automatic convergence is not promised.
- Local acceptance covers synthetic volumes and isolated application data; real cleanup, system permission dialogs, full-volume scans, physical first-frame timing and WebKit animation readings while the window is occluded are outside this round's passed scope.
- Windows and Linux installers remain unsigned; Linux artifacts are verified by SHA256 checksums.

## Full Changelog

https://github.com/fancy2110/sift/compare/v0.6.4...v0.6.5
