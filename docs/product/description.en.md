# Sift — Product Description

Sift is a cross-platform (macOS / Windows / Linux) desktop disk-space manager and safe cleanup tool. It scans a whole volume or a selected directory, nominates candidates with local rules (with optional AI assistance), puts every manual cleanup through a per-batch review that defaults to the OS Trash, and keeps directory totals up to date as files change. It is not a one-click "empty everything" tool — every cleanup has a reason, a review step and a record.

See the root [README](../../README.en.md) for full installation, build, safety boundary and release details.

## Who it is for

- Developers and creators who keep running out of space but do not dare delete blindly;
- People who want cache, build-output and old-installer cleanup to become a routine;
- Anyone who wants AI to assist a decision without handing deletion over to a model;
- Users who need a cross-platform tool or want to build and audit it from source.

## What it does

**Scan and browse.** Scan a whole volume or a directory with live file/directory counts, percentage, capacity and elapsed time, and stop at any time. Folder usage computes each directory's share from whole-volume capacity with drill-down; the explorer supports deep paths, pagination and file previews.

**Smart cleanup and review.** Local rules nominate candidates with a safety level and reason; optional AI can only confirm or weaken a verdict and never marks unknown data safe on its own. Every cleanup goes through a review sheet showing paths, risk, recursive directory impact and estimated size, merging duplicate and nested paths. Cleanup defaults to the Trash; permanent deletion requires enabling it in Settings and opting in per batch. Per-item receipts report success, failure and unattempted items, and abnormal receipts become unverified.

**Permissions and read-only states.** Unreadable directories are summarized in shared permission details with grant guidance, skip and manual rescan. Partial results, stale analysis, unverified receipts and unfinished scans stay read-only and disable cleanup.

**Live changes.** A filesystem watcher updates directory totals and listings during and after a scan; an open preview re-reads on rewrite and closes on replacement or move. Offline changes made while the app was closed get a bounded verification pass on re-focus.

**Routines and background watch.** Create daily/weekly/monthly routines manually, by rule, or from an AI draft. Daily scheduled cleanup defaults to analysing and waiting for confirmation, while cleanup rules move matches to the Trash on schedule. The menu-bar watch monitors free space and warns when low; automatic cleanup only touches `Safe`, individually approved, inside-home and fingerprint-unchanged items.

**Environment and uninstall maintenance.** The dashboard shows applications, package managers, projects and maintenance hints. App uninstall builds a plan first and moves selected artifacts into Sift's quarantine, where they can be restored before permanent removal.

## Safety and privacy

- Manual cleanup defaults to the OS Trash; permanent deletion must be explicitly enabled and opted into per batch, and cannot be interrupted;
- Cleanup validates scan epoch, coverage, permissions, protected paths and per-item fingerprints; a concurrency window remains between preflight and system file operations;
- AI is explicitly opt-in, gated by a compile-time feature and runtime consent; only redacted paths and metadata are sent — never real absolute paths, file contents or structural families;
- API keys live in a `0600` file under the local app data directory (on macOS, `~/Library/Application Support/Sift/`) or an environment variable, never in settings files or the repository.

## AI providers (optional)

Multiple profiles can coexist, each with its own key. Built-in presets cover Volcengine ARK (platform key / Agent Plan key), DeepSeek, OpenAI, Claude and OpenAI-compatible endpoints:

| Provider | Endpoint |
| --- | --- |
| Volcengine ARK | `/api/v3` (platform key) or `/api/plan/v3` (Agent Plan key) |
| DeepSeek | `https://api.deepseek.com/chat/completions` |
| OpenAI | `https://api.openai.com/v1/chat/completions` |
| Anthropic Claude | `https://api.anthropic.com/v1/messages` |

Add or edit a profile under Settings → AI with the endpoint, model and that provider's key; without a profile Sift uses local rules only. Model usage is billed by the provider.

## Typical flow

1. Pick a starting volume or directory and scan;
2. Review suggestions in Smart and select items to clean;
3. Open the review sheet and confirm paths, risk and cleanup method (Trash by default);
4. Use Explorer to inspect folder usage, deep paths and file previews;
5. For recurring cleanup, add a routine (manual, rule or AI) under Routines;
6. Configure protected paths, cleanup method, daily scheduled cleanup and low-space warnings in Settings.

## Requirements

- macOS 13 or later (Apple Silicon / Intel); CI currently publishes Apple Silicon builds;
- Windows 10/11 (x64) or a mainstream x86_64 Linux desktop (WebKitGTK 4.1 required);
- Full Disk Access or folder permissions on macOS for the first scan of protected locations;
- Network access and your own API key for AI features.

## Languages

Simplified Chinese, Traditional Chinese, English, Japanese, Korean, Hindi, Indonesian, Russian.

## Version and license

Current version: **v1.0.0**. See [docs/release/v1.0.0/](../release/v1.0.0/github-release.en.md) for release notes and [CHANGELOG.md](../../CHANGELOG.md) for history. This project is released under the [MIT License](../../LICENSE), copyright `Copyright (c) 2026 Fancy2110`.
