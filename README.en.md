# Sift

English · [简体中文](README.md)

Sift is a cross-platform (macOS / Windows / Linux) desktop disk-space manager and safe cleanup tool. It scans a whole volume or a chosen directory, nominates candidates with local rules (with optional AI assistance), puts every manual cleanup through a per-batch review that defaults to the OS Trash, and keeps directory totals up to date as files change.

Sift is built with **Tauri v2 + Svelte 5**, with scanning, analysis, local persistence and background monitoring implemented in shared Rust crates. Current version: **1.0.0**, released under the **MIT License**.

## Contents

- [Features](#features)
- [Screenshots](#screenshots)
- [Download and install](#download-and-install)
- [Usage](#usage)
- [Safety notes and known limitations](#safety-notes-and-known-limitations)
- [Build from source](#build-from-source)
- [Tests and release checks](#tests-and-release-checks)
- [Repository layout](#repository-layout)
- [Contributing and issues](#contributing-and-issues)
- [License](#license)

## Features

- **Disk scanning with live stats**: scan a whole volume or a directory with live file/directory counts, percentage, capacity and elapsed time; stop at any time and wait for the matching scanner reply. macOS uses `getattrlistbulk(2)` for bulk directory reads, while Windows and Linux use a portable bulk-read fallback. The scan index is spilled to SQLite and transferred in pages, and the front end loads directory subtrees on demand instead of keeping a full scan tree in memory.
- **Folder usage and deep browsing**: the dashboard shows the used ratio; the folder usage view computes each directory's share from whole-volume capacity, links hover and keyboard focus, and drills down on click. The explorer supports deep-path breadcrumbs, column navigation, pagination and file preview (large files show the beginning; unsupported types show file details).
- **Smart suggestions and per-batch review**: local rules nominate rebuildable caches, app caches, logs, Trash, installers/archives, stale large files and duplicate candidates, with a safety level, reason and suggested handling method. Every manual cleanup goes through a review sheet that lists the scan root, actual paths, risk, recursive directory impact and estimated cleanup size, merging duplicate and nested paths.
- **Trash-first and permanent-delete boundaries**: manual cleanup defaults to the OS Trash. Permanent deletion requires enabling it in Settings and opting in separately in each batch review, and cannot be interrupted while running. Trash cleanup can stop after the current item; per-item receipts report success, failure and unattempted items, and missing or conflicting receipts are marked unverified and block further cleanup until a rescan.
- **Permission handling and read-only states**: unreadable directories are recorded with a reason and summarized in shared permission details (home, Smart and folder views), with grant guidance, skip and manual rescan. Partial results, stale analysis, unverified receipts and unfinished scans stay read-only and disable cleanup; after permission recovery, the same scope must be manually rescanned once.
- **Live changes**: a filesystem watcher runs during and after a scan; directory creates, writes, truncations, atomic replacements, deletes and moves update directory totals and listings. An open file preview re-reads on rewrite and closes on same-name replacement or move. Offline changes made while the app was closed get one bounded verification pass on re-focus, and directories that cannot be confirmed are marked "last recorded, pending verification".
- **Routines and background watch**: create daily/weekly/monthly routines by hand, by rule (directory + file-name regex + optional age), or from an AI-generated draft. Daily scheduled cleanup defaults to analysing and waiting for confirmation, while enabled cleanup rules move matches to the Trash on the daily schedule. The menu-bar background watch monitors free space and warns below a threshold; automatic cleanup only touches items that are `Safe`, individually approved, inside the home directory and fingerprint-unchanged, and an oversized batch becomes a confirmation request rather than being silently truncated.
- **Light/dark themes, languages and accessibility**: content and the native title bar follow the OS appearance. The interface ships in Simplified Chinese, Traditional Chinese, English, Japanese, Korean, Hindi, Indonesian and Russian, with keyboard navigation, focus restoration and reduced-motion support.
- **Environment and uninstall maintenance**: the dashboard's Environment panel lists applications, package managers, projects and maintenance hints. App uninstall builds a plan first and moves selected artifacts into Sift's quarantine, where they can be restored before permanent removal (system-level or admin-only items are not executed).

## Screenshots

These screenshots come from the current production front end rendered with **synthetic example data** and a mock Tauri bridge; they contain no real user paths or private information.

<p align="center">
  <img src="docs/screenshots/home-idle.png" width="49%" alt="Sift home idle: full-circle scan switch, disk usage and four entry cards" />
  <img src="docs/screenshots/home-scanning.png" width="49%" alt="Sift scanning: ring progress, file count and timer" />
</p>
<p align="center">
  <img src="docs/screenshots/home-ready.png" width="49%" alt="Sift scan complete with a suggestions entry point" />
  <img src="docs/screenshots/folder-usage.png" width="49%" alt="Sift folder usage page with directory shares of the whole volume" />
</p>
<p align="center">
  <img src="docs/screenshots/smart-suggestions.png" width="49%" alt="Sift smart suggestions from local rules with safety levels" />
  <img src="docs/screenshots/cleanup-review.png" width="49%" alt="Sift cleanup review sheet defaulting to Trash with paths, risk and estimated size" />
</p>
<p align="center">
  <img src="docs/screenshots/cleanup-receipt.png" width="49%" alt="Sift latest cleanup receipt with succeeded, failed and unattempted items" />
  <img src="docs/screenshots/explorer-preview.png" width="49%" alt="Sift explorer and file preview re-reading changed content while staying read-only" />
</p>
<p align="center">
  <img src="docs/screenshots/permission-readonly.png" width="49%" alt="Sift permission details with unread directories, pending verification and rescan" />
  <img src="docs/screenshots/dark-scan-en.png" width="49%" alt="Sift dark theme in English while scanning" />
</p>

## Download and install

Official installers are published on [GitHub Releases](https://github.com/fancy2110/sift/releases). The current stable release is [v1.0.0](https://github.com/fancy2110/sift/releases/tag/v1.0.0), with these assets:

| Platform | Asset | Notes |
| --- | --- | --- |
| macOS (Apple Silicon) | `Sift_1.0.0_aarch64.dmg` | Open the dmg and drag Sift into Applications. GitHub Actions has the Apple Developer certificate and notarization credentials configured, so release builds sign and notarize the app; the dmg itself is not separately notarized, which is expected. |
| Windows (x64) | `Sift_1.0.0_x64-setup.exe` | Currently unsigned; SmartScreen may warn about an unknown publisher. Verify the SHA256, then choose "More info → Run anyway". |
| Linux (x86_64) | `Sift_1.0.0_amd64.deb`, `Sift_1.0.0_amd64.AppImage` | Currently unsigned. Make the AppImage executable (`chmod +x`) before running, or install the deb with your package manager. |

Each release also provides `SHA256SUMS-macos.txt`, `SHA256SUMS-windows.txt` and `SHA256SUMS-linux.txt`. Verify after download:

```bash
# macOS
shasum -a 256 -c SHA256SUMS-macos.txt

# Linux
sha256sum -c SHA256SUMS-linux.txt
```

On Windows, compare `Get-FileHash <file> -Algorithm SHA256` in PowerShell with `SHA256SUMS-windows.txt`, or cross-check against the SHA256 digest shown on the release asset page.

> In-app auto-update is not integrated yet; download new versions from the Releases page and reinstall.

Requirements:

- macOS 13 or later (Apple Silicon / Intel; CI currently publishes Apple Silicon builds, while Intel can build from source);
- Windows 10/11 (x64); the installer handles WebView2 bootstrapping;
- mainstream x86_64 Linux desktops with WebKitGTK 4.1 runtime libraries (the deb declares its dependencies);
- the first scan of protected locations on macOS needs Full Disk Access or permission for Desktop, Documents, Downloads and removable volumes.

## Usage

1. **Start a scan**: choose the target volume or starting directory, then click the full-circle switch on Home. Click it again to stop a running scan. When it completes, Home shows the suggestions entry and folder usage; use Explorer to browse and drill into folders.
2. **Review suggestions**: open Smart to see candidates, safety levels and reasons from local rules and, optionally, AI. Select items and open the review sheet from the footer.
3. **Review and clean each batch**: confirm paths, risk, recursive directory impact and estimated cleanup size. Cleanup defaults to the OS Trash. If you really need permanent deletion, first enable direct deletion in Settings → cleanup method, then opt in separately in each batch review. Results show per-item success, failure and unattempted items, and history is available on the History tab.
4. **Browse and preview**: use Explorer for directory sizes, deep paths and file previews; when files change, the UI indicates that a rescan is needed or that the view is read-only.
5. **Handle permissions**: open permission details for unreadable directories and grant or skip as guided. After permission recovery, manually rescan the same scope once to refresh suggestions.
6. **Routines and automatic cleanup**: add routines manually, by rule, or from an AI draft; enable daily scheduled cleanup and low-space auto cleanup in Settings → Automation. Scheduled and background cleanup require the app to stay running.
7. **AI (optional)**: configure a compatible endpoint, model and authentication method in Settings, then opt in. Without configuration Sift uses local rules only and makes no AI network requests. Built-in presets cover Volcengine ARK (platform key / Agent Plan key), DeepSeek, OpenAI, Claude and custom OpenAI-compatible endpoints; model usage is billed by your provider.

### AI and privacy boundaries

- **AI is explicitly opt-in**: remote adjudication is gated by the compile-time `remote-ai` feature and also requires enabling and explicit consent in Settings; default local rule verdicts need no network.
- **The model can only confirm or weaken verdicts**: it can downgrade a candidate to `Review` / `Keep`, or confirm `Safe` under controlled conditions. Missing, malformed or low-confidence answers are never treated as permission to delete, and the model can never authorize deletion on its own.
- **What is sent**: remote adjudication sends only redacted paths (such as `~/Downloads/x.dmg`), type, size, age in days, candidate family and matching rule signals. Real absolute paths, file contents and structural families (caches, build outputs, Trash, etc.) are never uploaded.
- **Credentials** — In API key mode, an environment variable (default `SIFT_AI_API_KEY`) takes priority over the saved key. Local keys and custom header values live in private files per profile in the app data directory (`~/Library/Application Support/Sift/` on macOS). These files are unencrypted, with Unix mode `0600` or Windows user directory permissions. Protect your account and backups. Values stay out of ordinary settings, databases, browser local storage and app logs. Keep credentials out of profile names, URLs, model IDs and prompts.

### Connect a Responses gateway with custom headers

1. In Settings → AI cleanup, add a **Custom** provider. Enter a name such as `Doubao-Ark` and your gateway's model ID. Choose **Responses** for `wire_api = "responses"`. Enter `https://<host>/responses` or a base URL. Sift appends `/responses` once. Include any required version prefix, such as `https://<host>/v1`.
2. Choose **Custom headers** for `requires_openai_auth = false`. Add one row per `http_headers` entry and replace the placeholders below.

   | Header | Value |
   | --- | --- |
   | `Byted-Authorization` | `Bearer <secret-token>` |
   | `X-User-Api-Key` | `<secret-ark-key>` |
   | `X-User-Platform` | `ark` |

3. Saving leaves the AI switch unchanged. After reviewing the destination and privacy notice, enable AI. **Test active connection** sends a short prompt to the selected model and may incur charges. Existing API key profiles retain their original Chat Completions or Claude Messages protocol.

Custom mode ignores API keys and environment variables. Only an explicit `Authorization` row sends that header. Use unique, case-insensitive HTTP names and nonempty single-line values. Reserved names such as `Host`, `Content-Length`, `Connection` and `Transfer-Encoding` are blocked. Use a final HTTPS URL or a local loopback address. Redirects are disabled. Editing shows names and masks only. Leave masked values blank to keep them. Re-enter values when changing the URL or header name. Saving a different authentication method removes the previous local credentials for that profile.

Responses requests use non-streaming output with `store: false`. Verdicts, directory explanations and routine drafts require [JSON mode](https://developers.openai.com/api/docs/guides/structured-outputs?api-mode=responses). Refusals, incomplete or invalid replies and unsupported protocols cause errors or the existing local fallback. The redaction described above applies to adjudication. The assistant sends your prompt, directory explanations include the directory path and sampled child names, and routine drafts include your instructions and home directory path. Use a trusted provider and check its retention policy.

## Safety notes and known limitations

**Always review before cleaning.** Sift's guardrails reduce the risk of accidental deletion but do not replace your own judgement:

- **The Trash is not a backup**: cleanup defaults to the OS Trash and items can be restored from there, but emptying the Trash — or using permanent deletion after opting in — is irreversible. Permanent deletion cannot be interrupted once started.
- **Preflight and concurrency window**: cleanup validates scan epoch, coverage, permissions, settings, protected paths, analysis state and per-item fingerprints (size/type/modification time, plus device/inode/ctime on Unix). If any item changed at preflight, the batch is rejected; however, a concurrency window remains between preflight and system file operations, and a directory identity cannot prove every descendant is unchanged. Operations are per-item, not transactional, and the per-item receipt is authoritative.
- **Read-only states block cleanup**: partial results (denied directories), stale analysis, unverified receipts, unfinished scans or insufficient directory coverage conservatively disable cleanup; restore access and manually rescan the readable scope.
- **System limits**: on macOS, system-protected directories may never be grantable; they are marked as system-protected in permission details and do not block the scan, while denied directories only provide partial statistics. Unreadable directories on other platforms are also treated as denied.
- **Live updates and verification**: filesystem watching can be coalesced or delayed by the OS, and changes while the app was closed receive only a bounded verification pass. Unconfirmed state is shown as pending verification and stays read-only.
- **Automatic cleanup limits**: only `Safe`, individually approved, inside-home (`home_only` is on by default) and fingerprint-unchanged items are eligible. Batches above the single-run limit are not silently truncated but become confirmation requests; scheduled and background cleanup require the app to be running.
- **AI limits**: AI is an optional assistant that needs your own endpoint and credentials and may incur provider charges. Stay on local rules if the network or endpoint is not trusted or verified.
- **Platform verification scope**: macOS is the primary development and verification platform. Windows and Linux take part in CI builds and unit tests, but some desktop interaction, permission differences and real-device validation remain limited, and their installers are currently unsigned.
- **No auto-update**: no in-app updater is included; download new releases manually.

## Build from source

Prerequisites:

- Rust stable (`Cargo.toml` requires `rust-version = "1.85"`);
- Node.js 20+ (CI uses Node 22) and **pnpm** (use pnpm; avoid npm, which can fail under paths with spaces);
- Tauri system dependencies:
  - macOS: Xcode Command Line Tools;
  - Windows: Visual Studio 2022 Build Tools (Desktop development with C++), MSVC Rust target and WebView2 Runtime (the NSIS installer bootstraps it);
  - Linux (Debian/Ubuntu):

```bash
sudo apt-get update
sudo apt-get install -y \
  libwebkit2gtk-4.1-dev build-essential curl wget file \
  libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev \
  patchelf rpm
```

Common commands:

```bash
pnpm install
pnpm dev                  # front end only; browser mock mode with synthetic data
pnpm tauri dev            # desktop development mode
pnpm tauri build          # build installers for the current platform
```

Build output is written under `target/release/bundle/` (or `src-tauri/target/release/bundle/` in older layouts or some configurations). `src-tauri` enables the optional `remote-ai` feature by default; for a fully offline local build:

```bash
pnpm tauri build -- --no-default-features
```

## Tests and release checks

Common local checks, run from the repository root:

```bash
pnpm check                                                    # Svelte type check + locale key consistency
pnpm build                                                    # production front-end build
node scripts/scan-regression.cjs                              # scan/review core TS regression
cargo test --workspace --locked                               # Rust workspace unit and integration tests
cargo clippy --workspace --all-targets                        # Clippy (existing warnings remain; no new ones expected)
python3 scripts/check-release.py version --target 1.0.0       # version source consistency
python3 scripts/check-release.py readiness                    # version + CHANGELOG + zh/en release notes
python3 -m unittest discover -s scripts/tests -p 'test_*.py'  # offline tests for release checks
```

Tests that need real system capabilities (real Trash, FSEvents, etc.) are marked `#[ignore]` with a reason in the test code and can be run explicitly, for example:

```bash
cargo test -p sift-platform -- --ignored
```

Browser UI regression scripts (`scripts/scan-switch.cjs`, `scan-feedback.cjs`, `scan-restore.cjs`, `cleanup-review.cjs`, `scan-perf.cjs`, etc.) require a prior `pnpm build`, a separate `playwright-core` install and local Chrome, exposed via `NODE_PATH`. They load the local `dist`, block all network requests and inject a mock Tauri bridge, so they never touch real files.

Release workflow and deterministic gates:

- `.github/workflows/release-check.yml` runs `release-readiness` on PRs to `main` (version consistency, CHANGELOG section, zh/en release notes and self-tests);
- `.github/workflows/windows.yml` runs the `build` job with front-end build and Rust checks/tests;
- `.github/workflows/release.yml` runs `preflight` → three-platform `build` → `verify` when a `v*` tag is pushed, generating installer and `SHA256SUMS-*.txt` draft assets and verifying them automatically;
- Before and after release you can run:

```bash
python3 scripts/check-release.py checks --pr <N>              # required PR checks
python3 scripts/check-release.py release --tag v1.0.0         # tag / Release / assets / checksums / workflow run
```

See [release and status checks](docs/release/verification.md) and [release packaging guide](docs/release/packaging.md) for details.

## Repository layout

```
crates/
├── sift-core/       domain model: directory tree, name interner, size accounting, delete policy
├── sift-platform/   system capabilities: volumes, bulk directory reads, Trash, filesystem watching
├── sift-scan/       scan engine: priority scheduling, memory budgets, event stream
├── sift-analyze/    analysis: candidate rules, adjudicator contracts, privacy routing, habit mining
├── sift-apps/       environment inventory: applications, package managers, projects, maintenance hints
├── sift-store/      local persistence: index/journal, verdict cache, cleanable list, decisions, settings
└── sift-monitor/    background monitor: threshold policy, safe automatic cleanup
src/                 Svelte 5 front end (views, components, IPC wrappers, eight locale dictionaries)
src-tauri/           Tauri adapter (commands, event translation, tray and scheduler)
docs/
├── product/         product descriptions (zh/en)
├── architecture/    layering, data flow and key design decisions
├── release/         packaging, verification and per-version release notes
├── perf/            startup and steady-state memory measurements
└── screenshots/     product screenshots used in README (synthetic data)
scripts/             release checks, scan regressions and performance/verification scripts
```

More documentation:

- [Product description (English)](docs/product/description.en.md) · [软件说明（中文）](docs/product/description.zh.md)
- [Architecture overview](docs/architecture/overview.md) · [Fast disk scan research](docs/research/fast-disk-scan.md)
- [Release and status checks](docs/release/verification.md) · [Packaging guide](docs/release/packaging.md)
- [Changelog](CHANGELOG.md) · [v1.0.0 release notes](docs/release/v1.0.0/github-release.en.md)

## Contributing and issues

Issues and pull requests are welcome. Before opening one:

- search for an existing report; bug reports should include OS and version, reproduction steps, expected vs actual behaviour and relevant logs or screenshots (remove real paths, file names, API keys and other private data first);
- keep changes focused and explain the problem and how you verified the fix; changes to scanning, cleanup, permissions or persistence should add or update tests;
- run the checks above locally and make sure the PR's `release-readiness` and `build` checks pass;
- do not commit local paths, personal information in screenshots, API keys or build artifacts.

For security or privacy issues, avoid posting sensitive file contents or keys in a public issue; first describe the impact and reproduction conditions.

## License

This project is open source under the [MIT License](LICENSE), copyright `Copyright (c) 2026 Fancy2110`. You may use, modify, distribute and sublicense it under the terms of the MIT License. Third-party dependencies remain under their respective licenses.
