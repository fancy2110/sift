## Highlights

Sift 1.0.0 is the first stable open-source release: the project adopts the MIT License, rewrites the Chinese and English READMEs and product documentation, adds real product screenshots, and aligns every version source to 1.0.0. 0.7.0 already shipped the full-circle scan switch, folder usage, cleanup review interaction rework and scan main-thread optimizations; 1.0.0 does not change product behavior or cleanup safety boundaries.

- Open source: added a root `LICENSE` (standard MIT License, `Copyright (c) 2026 Fancy2110`) and switched the Cargo workspace and `package.json` license metadata to `MIT`.
- Documentation rewrite: `README.md` and `README.en.md` are now a proper open-source project home covering feature highlights, real interface screenshots, GitHub Releases downloads and signing status, usage, AI and privacy boundaries, safety notes and known limitations, source build, tests and release checks, contributing and the MIT license.
- Real product screenshots: added ten screenshots under `docs/screenshots/` from the current production frontend (home scan switch idle/scanning/ready, folder usage, smart suggestions, cleanup review and receipt, explorer preview, permission read-only state and dark theme), all rendered with synthetic example data and a mock Tauri bridge and containing no real user paths or private information.
- Release preparation: versions, CHANGELOG and Chinese/English release notes all align on 1.0.0; the release PR merges after `release-readiness` and `build` pass, and pushing `v1.0.0` triggers the three-platform release workflow to build and verify assets and checksums.

## What changed

### Open source and license

- Added the root `LICENSE` with the standard MIT License text and `Copyright (c) 2026 Fancy2110`.
- Updated `Cargo.toml` `[workspace.package]` to version `1.0.0` and `license = "MIT"` (previously `Apache-2.0`); all workspace members inherit it through `license.workspace = true`.
- Added `"license": "MIT"` and bumped the version to `1.0.0` in `package.json`; synced `src-tauri/tauri.conf.json` and all eight workspace packages in `Cargo.lock` to `1.0.0`.

### Documentation and screenshots

- Rewrote `README.md` (Simplified Chinese) and `README.en.md` (English) against the actual implementation: disk scanning and live stats, folder usage and deep browsing, smart suggestions and per-batch review, trash-first and permanent-delete boundaries, permission handling and read-only states, live changes, routines and background watch, light/dark themes, eight languages, and environment/uninstall maintenance.
- The download and install sections document the GitHub Releases assets and SHA256 verification: GitHub Actions has the Apple Developer certificate and notarization credentials configured, so macOS builds are signed and notarized; Windows and Linux installers are currently unsigned, with SmartScreen and executable-bit notes stated plainly; the app has no in-app auto-updater yet.
- Usage and safety notes make clear that users must review before cleaning; permanent deletion is irreversible and cannot be interrupted; trash cleanup can stop after the current item; partial results, stale analysis, unverified receipts and unfinished scans stay read-only; permission recovery requires a manual rescan; a concurrency window remains between preflight and system file operations; and automatic cleanup only touches `Safe`, individually approved, inside-home and fingerprint-unchanged items.
- AI is described honestly as optional: local rules work fully offline; remote adjudication is gated by the compile-time `remote-ai` feature plus explicit runtime consent; only redacted paths and metadata are sent, never real absolute paths or file contents; API keys live in a `0600` file under the local app data directory or in environment variables, never in settings or the repository.
- Updated `docs/product/description.zh.md` and `docs/product/description.en.md` for 1.0.0, the cross-platform scope, the current cleanup safety model and the MIT license.
- Added the 1.0.0 release note files `docs/release/v1.0.0/github-release.zh.md` and `.en.md`.

### Version and release

- Unified `Cargo.toml`, `Cargo.lock`, `package.json`, `src-tauri/tauri.conf.json` and all eight workspace package versions on `1.0.0`.
- Added the `[1.0.0] - 2026-12-23` section to `CHANGELOG.md`, recording the stable open-source release and the post-0.7.0 license, README, screenshot and release-documentation changes, while noting that the 0.7.0 UI rework and performance optimizations shipped in the previous release.
- No product logic, scan/cleanup guardrails, dependencies, release workflows or existing tags and releases were modified.

## Verification

- `pnpm check`: Svelte 0 errors and 0 warnings; all eight locale dictionaries have 602 keys with matching placeholders.
- `pnpm build`: Vite production build succeeded (the existing >500 kB main chunk warning remains).
- `node scripts/scan-regression.cjs`: passed, covering scan, review, read-only and abnormal-receipt regressions.
- `cargo test --workspace --locked`: 486 passed, 0 failed, 12 ignored by design (tests requiring real Trash, FSEvents or specific system environments).
- `python3 scripts/check-release.py version --target 1.0.0` and `readiness` passed; `python3 -m unittest discover -s scripts/tests -p 'test_*.py'` passed 28 tests.
- Local macOS `pnpm tauri build --bundles dmg` (arm64) produced `Sift_1.0.0_aarch64.dmg` (6,045,761 bytes, a local build separate from the CI signed/notarized artifact).
- The macOS arm64 release job cross-compiles on the `macos-15-intel` runner (`--target aarch64-apple-darwin`) and scans the target-specific bundle directory for checksums, avoiding queue cancellations when GitHub cannot acquire an Apple Silicon hosted runner; the published assets remain `Sift_1.0.0_aarch64.dmg` and `Sift_aarch64.app.tar.gz`.
- The release PR is merged after its `release-readiness` and `build` checks pass; after pushing `v1.0.0`, `.github/workflows/release.yml` runs `preflight` → three-platform `build` → `verify` to build and verify draft assets and checksums, and after publishing `python3 scripts/check-release.py release --tag v1.0.0` is used for final verification.

## Installation

- **macOS**: open `Sift_1.0.0_aarch64.dmg` and drag Sift into Applications. CI has the Apple Developer certificate and notarization credentials configured and signs and notarizes the app; the dmg itself is not separately notarized, which is expected.
- **Windows**: `Sift_1.0.0_x64-setup.exe` is unsigned for now; SmartScreen may warn about an unknown publisher — verify the SHA256, then choose "More info → Run anyway".
- **Linux**: make the AppImage executable before running, or install the deb with your package manager.
- Every platform's release assets ship with `SHA256SUMS-macos.txt`, `SHA256SUMS-windows.txt` and `SHA256SUMS-linux.txt`; verify after download.

## Known limitations

- 1.0.0 contains no product behavior changes; 0.7.0 features and boundaries are unchanged. Scan elapsed time starts when the current frontend receives the start event, and time before startup cannot be reconstructed when restoring an existing task across processes.
- Partial results, stale analysis, unverified receipts and unfinished scans stay read-only and disable cleanup; permission recovery requires manually rescanning the same scope once. Permanent deletion cannot be interrupted and stopping trash cleanup does not undo the current item; a race window remains between preflight and system file operations.
- Automatic and daily scheduled cleanup require the app to stay running; system-protected or unreadable directories provide only partial statistics.
- Automated verification uses production frontend components, a mock Tauri bridge and synthetic data; native Tauri windows, real system permissions, real Trash and permanent deletion, screen readers, and cross-platform desktop interaction and motion feel have not been fully verified on real devices on every platform.
- Windows and Linux installers remain unsigned and Linux artifacts are verified by SHA256 checksums; there is no in-app auto-updater.
- AI is optional and requires the user to configure a compatible endpoint and API key, which may incur provider charges; without configuration Sift uses local rules only.

## Full Changelog

https://github.com/fancy2110/sift/compare/v0.7.0...v1.0.0
