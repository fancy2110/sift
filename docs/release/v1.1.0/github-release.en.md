## Highlights

Sift 1.1.0 makes Browse a more complete entry point for manual cleanup, improves recovery from pending directory listings, and reduces the size of the SQLite folder index.

- **Manual cleanup from Browse**: add browsed items to a review and clean them before a full scan has completed. Per-batch review, protected-path checks, target validation and live-change checks still apply.
- **More reliable Browse**: pending directory listings retry with capped backoff until ready. Row actions stay disabled while the result is pending and become available when it is ready. The redundant parent button is removed; breadcrumbs and column navigation remain.
- **Clearer notifications**: toasts stay clear of the bottom action area, including when the window layout changes.
- **Smaller SQLite folder index**: schema v6 rebuilds the disposable folder index atomically and reclaims unused space. In a synthetic equal-record comparison, the compacted v6 database used about 61% less space than v5.

## What changed

### Browse and manual cleanup

- Browsed files and folders can be added to the manual cleanup queue and reviewed before a full scan has completed.
- Manual review remains usable across idle or stale scan epochs. A changed target, protected path, rejected directory, or other failed safety check still blocks the affected cleanup batch.
- Browse retries pending listings using 300/600/1200/2400/4800 ms capped backoff. The loading state remains active and row actions remain disabled until the listing is ready; changing directories cancels the old retry and starts a fresh one.
- Removed the extra parent button from Browse. Breadcrumbs and column navigation continue to provide the path back to parent directories.

### Notifications

- Toasts now position above the bottom action area and track the available viewport space, avoiding overlap with cleanup controls.

### SQLite storage and migration

- The folder index now uses schema v6, which stores directory identity and size data in a more compact layout and rebuilds disposable indexes atomically.
- On first open, the migration resets the disposable scan index and stale scan-journal state. Existing scan results are cleared and need to be rebuilt with a new scan. Saved preferences, decisions, routines and cleanup history are stored separately and remain available.
- In an isolated synthetic comparison with the same logical records, the compacted v6 folder index was 563 MiB versus 1,439 MiB for v5, a reduction of about 61%. Actual size depends on the scanned scope and filesystem.

### Version and release metadata

- Unified the Cargo workspace, `Cargo.lock`, `package.json` and `src-tauri/tauri.conf.json` versions at `1.1.0` and updated current-version references, download asset names and release-note links in the READMEs and product descriptions.
- Release assets follow the existing three-platform workflow: macOS Apple Silicon DMG and updater archive, Windows x64 NSIS installer, Linux x86_64 deb and AppImage, plus per-platform SHA256 checksum files.

## Verification

- `pnpm check` and `pnpm build` passed.
- `cargo check --workspace --locked` and `cargo test --workspace --locked` passed; the workspace test suite had no failures.
- Cargo metadata, `python3 scripts/check-release.py version --target 1.1.0`, `python3 scripts/check-release.py readiness --target 1.1.0`, the `scripts/check-release.py` Python unit tests and `git diff --check` passed.

## Installation

- **macOS**: open `Sift_1.1.0_aarch64.dmg` and drag Sift into Applications. The app is signed and notarized when the configured Apple credentials are available; the DMG itself is not separately notarized.
- **Windows**: `Sift_1.1.0_x64-setup.exe` is currently unsigned. Verify its SHA256; SmartScreen may show an unknown-publisher warning.
- **Linux**: install `Sift_1.1.0_amd64.deb` with your package manager, or make `Sift_1.1.0_amd64.AppImage` executable before running it.
- Verify downloads with `SHA256SUMS-macos.txt`, `SHA256SUMS-windows.txt` or `SHA256SUMS-linux.txt`.

## Full Changelog

https://github.com/fancy2110/sift/compare/v1.0.2...v1.1.0
