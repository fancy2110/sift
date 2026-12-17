## Highlights

0.7.0 lands the full-circle scan switch, disk folder usage and cleanup review interaction rework, and reduces main-thread work from wide-folder rendering and the home ring during scans.

- The home screen is now a full-circle scan switch: the volume name is static with the full path available on hover or through the accessible label, and the whole disc and outer arc form one native button supporting mouse, Space and Enter. Starting a scan accelerates the outer arc and counter-rotates the inner ticks, draws progress from the top (capped at 99% until completion), and shows percentage, total capacity and elapsed time inside the disc while analysis time is excluded. Stopping locks the button, freezes the numbers and waits for the matching-epoch scanner reply; reduced motion keeps the numbers, progress line and focus.
- Added disk folder usage and cleanup history: the dashboard card shows the used ratio, folder rows show their share of the whole volume and link with hover and keyboard focus, and clicking a row drills down. Suggestion selection and expansion are independent, path navigation returns to the original row, and the footer total uses the deduplicated list. Unverified directories hide exact shares, and a missing volume denominator hides the chart while keeping the summary row.
- Review results and invalidation stay consistent: every batch defaults to trash, permanent deletion needs the setting enabled plus per-batch opt-in, and changing method, removing an item or invalidation resets authorization; only trash cleanup can stop remaining items. The analysis-invalidation notice can be dismissed or rescanned and auto-dismisses 4.5 s after hover or focus leaves; abnormal receipts are marked unverified as a batch and block retry until rescan.
- Scan main-thread optimization: pure progress updates no longer sort or copy wide directory lists or write SVG attributes every frame; wide folders render 300 rows first while streaming and can load more; the ring uses Web Animations for constant-speed rotation and only runs frame callbacks during speed ramps. Rust 64 ms batching, the scan protocol and stop gating are unchanged.

## What changed

### Full-circle scan switch and home

- The home screen shows the volume name statically and exposes the full path in `title` and the accessible label; one native button covers the whole disc and outer arc and supports mouse, Space and Enter.
- The idle state shows a power icon; after starting, the outer arc accelerates to 185°/s and the inner ticks counter-rotate at 22%, progress starts at the top and stays at or below 99% until the completion event, and the disc shows percentage, total capacity and elapsed time, with analysis time excluded.
- Stopping immediately locks the button and freezes the counters while waiting for the matching-epoch scanner reply; only a same-epoch terminal event or subscription snapshot restores the power state, and a rejected cancellation restores timing; switching pages keeps elapsed time.
- Reduced motion keeps the numbers, progress line and focus. When restoring an existing task across processes, the current subscription has no complete history of elapsed time, so time before startup cannot be reconstructed.

### Folder usage, browsing and review

- The dashboard card shows the used ratio; the folder usage view computes each directory's share from the whole-volume capacity, links hover or keyboard focus to the volume share, and drills down on row click.
- An invalid denominator hides the graphic while keeping the summary row; unverified directories keep the small ring track, hide the progress arc and show a dash, with no layout shift on hover or focus at 1280×832 and 980×640.
- Suggestion selection and expansion are independent, path navigation returns to the original row, and the footer total uses the deduplicated list.
- When analysis is invalidated, a dismissible notice offers a rescan; unverified receipts use an independent notice and never change selections or cleanup permission. Suggestions stay stale after permission recovery until the same scope is manually rescanned once.
- Review keeps scan-epoch, coverage, permission and preflight checks; every batch defaults to trash, permanent deletion still requires a separate per-batch checkbox when allowed, and changing method, removing an item or invalidation resets authorization; only trash cleanup can stop remaining items. History shows the latest batch's success, failure, unattempted items and processed size for the session.
- All eight interface languages (zh, zh-TW, en, hi, id, ja, ko, ru) cover the new disk, review and notice copy with 602 keys each and matching placeholders.

### Scan main-thread performance

- Pure progress updates keep the list snapshot; the node cache uses `Map` insertion order as LRU order to avoid linear lookups. Folder and explorer views convert the already-sorted snapshot on demand, and streaming folders render 300 rows first and can load more.
- The home ring keeps constant-speed rotation on a Web Animations clock and only runs frame callbacks during acceleration and deceleration; reduced motion, stop freezing and focus behavior are preserved.
- Performance reproduction ran in Chrome 159 at 1280×832 with the production bundle and a synthetic Tauri bridge: 12,008 subdirectories were discovered in batches while the index was still pending, with 40 batches sent every 64 ms, comparing `442d7e1` against `168a0b7`. The numbers below are synthetic-bridge measurements and exclude native WebView, IPC serialization and disk I/O:

| Scenario | Main-thread total (ms) | ≥50 ms long tasks | Max frame gap (ms) |
| --- | ---: | ---: | ---: |
| Folder page, progress only | 2793 → 45 | 40 → 0 | 133 → 17 |
| Folder page, progress and sizes | 5276 → 270 | 75 → 0 | 150 → 17 |
| Explorer, progress only | 766 → 41 | 0 → 0 | 33 → 17 |
| Home, progress only | 123 → 49 | 0 → 0 | 17 → 17 |

- During continuous updates: opening the folder page 2204 → 181 ms, scrolling 237 → 69 ms, going back 887 → 80 ms, keyboard stop 31 → 31 ms, and delivery of 40 size batches 5191 → 2564 ms. These measurements exclude native WebView, IPC serialization and disk I/O.

## Verification

- Independent acceptance for PR #195 at `442d7e1`: 55 passed, 0 failed, 4 limited and 6 unsupported. The first-round unverified-folder layout issue (D-1) was fixed and independently re-accepted.
- Independent acceptance for PR #196: 30 passed, 0 failed; `release-readiness` and `build` checks passed with no unresolved review threads, and the merge was synced to the release branch.
- `pnpm check` reported 0 errors and 0 warnings with 602 keys and matching placeholders in each of 8 languages; `pnpm build` succeeded (the existing Vite >500 kB main chunk warning remains).
- `node scripts/scan-regression.cjs`, `scripts/scan-switch.cjs`, `scripts/scan-feedback.cjs`, `scripts/scan-restore.cjs` and `scripts/cleanup-review.cjs` passed.
- `node scripts/scan-perf.cjs` measured main-thread, long-task, frame-gap, interaction, pagination and completion-count metrics within the script thresholds under the synthetic Tauri bridge; on this machine the headless Chrome first-page run exited at the home `seed` latency assertion (`seed` execution 14 ms, first-page two-rAF wait about 1450 ms, second page 14 ms, no long tasks), attributed to cold-start timing, with the script left unchanged.
- Rust: `cargo test --workspace --locked` passed 486 with 0 failures and 12 ignored by default; `cargo clippy --locked --workspace --all-targets` passed with pre-existing warnings (strict `-D warnings` still hits existing warnings such as `manual_find`).
- `python3 scripts/check-release.py version --target 0.7.0` and `readiness` passed; `python3 -m unittest discover -s scripts/tests -p 'test_*.py'` passed 28 tests.
- Local macOS `pnpm tauri build --bundles dmg` (arm64) produced `Sift_0.7.0_aarch64.dmg` (6,026,081 bytes, local ad-hoc signature, separate from the CI signed/notarized artifact).
- The release PR is merged after its `release-readiness` and `build` checks pass; after pushing `v0.7.0`, `.github/workflows/release.yml` runs `preflight` → three-platform `build` → `verify` to build and verify draft assets and checksums, and after publishing `python3 scripts/check-release.py release --tag v0.7.0` is used for final verification.

## Installation

- **macOS**: open the dmg and drag Sift into Applications. CI signs and notarizes the app when the Apple Developer certificate is configured; the dmg itself is not separately notarized, which is expected.
- **Windows**: the installer is unsigned for now; SmartScreen may warn — choose "More info → Run anyway".
- **Linux**: make the AppImage executable, or install the deb with your package manager.

## Known limitations

- Switch elapsed time starts when the current frontend receives the start event; when restoring an existing task across processes, the current subscription has no complete elapsed-time history, so time before startup cannot be reconstructed.
- Performance figures come from a synthetic Tauri bridge and headless Chrome and exclude native WebView, IPC serialization and disk I/O; they do not represent native performance. The first-page headless Chrome cold-start timing on this machine is described in Verification.
- Automated acceptance uses production components and a synthetic Tauri bridge; native Tauri windows and tray, real system authorization, real trash and permanent deletion with concurrent changes, screen readers, Windows/Linux platform differences and cross-platform motion feel were not tested on real devices.
- Partial results, stale analysis, unverified receipts and unfinished scans stay read-only; permission recovery requires a manual rescan. Permanent deletion cannot be interrupted and stopping trash cleanup does not undo the current item; a race window remains between preflight and system file operations.
- Windows and Linux installers remain unsigned; Linux artifacts are verified by SHA256 checksums.

## Full Changelog

https://github.com/fancy2110/sift/compare/v0.6.6...v0.7.0
