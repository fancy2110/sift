#!/usr/bin/env python3
"""Deterministic release and status checks for Sift.

Uses only the Python standard library plus git and gh. No local credentials
are hardcoded: gh picks up GH_TOKEN (``${{ github.token }}`` in Actions) or the
local gh login.

Subcommands:
  version    check every version source agrees on one version
  readiness  version check + CHANGELOG entry + release notes docs (PR/release gate)
  checks     inspect PR/commit check runs and commit statuses
  release    verify a tag, its GitHub Release, notes, assets, checksums and run

Exit codes:
  0  OK
  1  FAIL     version mismatch, failing/missing check, incomplete/failed release
  2  PENDING  checks or release workflow still running, draft awaiting publish
  3  ERROR    usage, git, gh, or network/tool error

Output is compact by default (one short line per conclusion plus failure
details). Pass --json for a single compact JSON object.
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from pathlib import Path

EXIT_OK = 0
EXIT_FAIL = 1
EXIT_PENDING = 2
EXIT_ERROR = 3

# Required checks for a PR/commit in this repository. `build` comes from
# .github/workflows/windows.yml; `release-readiness` from release-check.yml.
DEFAULT_REQUIRED_CHECKS = ("build", "release-readiness")
RELEASE_WORKFLOW = "release.yml"
PASS_CONCLUSIONS = {"success", "neutral", "skipped"}
HEX64_RE = re.compile(r"^[0-9a-fA-F]{64}$")
CHECKSUM_LINE_RE = re.compile(r"^([0-9a-fA-F]{64})\s+\*?(.+?)\s*$")
SEMVER_RE = re.compile(r"^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$")


class CheckError(Exception):
    """Operational error (exit code 3)."""


class Parser(argparse.ArgumentParser):
    """Keep argparse usage errors on exit code 3 instead of argparse's 2."""

    def error(self, message):
        self.print_usage(sys.stderr)
        sys.stderr.write(f"ERROR usage: {message}\n")
        raise SystemExit(EXIT_ERROR)


def run_cmd(cmd, cwd=None):
    try:
        return subprocess.run(
            cmd,
            cwd=str(cwd) if cwd else None,
            text=True,
            capture_output=True,
        )
    except OSError as exc:
        raise CheckError(f"cannot run {cmd[0]}: {exc}") from exc


def emit_json(payload):
    print(json.dumps(payload, ensure_ascii=False, separators=(",", ":")))


def find_repo_root(explicit):
    if explicit:
        root = Path(explicit).resolve()
        if not root.is_dir():
            raise CheckError(f"repo root not found: {root}")
        return root
    env_root = os.environ.get("SIFT_CHECK_REPO_ROOT")
    if env_root:
        return Path(env_root).resolve()
    proc = run_cmd(["git", "rev-parse", "--show-toplevel"])
    if proc.returncode == 0 and proc.stdout.strip():
        return Path(proc.stdout.strip()).resolve()
    return Path(__file__).resolve().parent.parent


def read_text_at(repo_root, path, ref=None):
    if ref:
        proc = run_cmd(["git", "show", f"{ref}:{path}"], cwd=repo_root)
        if proc.returncode != 0:
            return None
        return proc.stdout
    target = repo_root / path
    if not target.is_file():
        return None
    try:
        return target.read_text(encoding="utf-8")
    except OSError as exc:
        raise CheckError(f"cannot read {path}: {exc}") from exc


def git_tag_info(repo_root, tag):
    proc = run_cmd(["git", "rev-parse", "--verify", "--quiet", f"refs/tags/{tag}"], cwd=repo_root)
    if proc.returncode != 0:
        return None
    ref = proc.stdout.strip()
    type_proc = run_cmd(["git", "cat-file", "-t", f"refs/tags/{tag}"], cwd=repo_root)
    tag_type = type_proc.stdout.strip() if type_proc.returncode == 0 else "unknown"
    commit_proc = run_cmd(
        ["git", "rev-parse", "--verify", "--quiet", f"refs/tags/{tag}^{{commit}}"],
        cwd=repo_root,
    )
    commit = commit_proc.stdout.strip() if commit_proc.returncode == 0 else None
    return {"tag": tag, "ref": ref, "type": tag_type, "commit": commit or None}


def parse_root_cargo(text):
    section = re.search(r"(?ms)^\[workspace\.package\]\s*\n(.*?)(?=^\[|\Z)", text)
    version = None
    if section:
        match = re.search(r'(?m)^\s*version\s*=\s*"([^"]+)"', section.group(1))
        if match:
            version = match.group(1)
    members_match = re.search(r"(?ms)^\s*members\s*=\s*\[(.*?)\]", text)
    members = re.findall(r'"([^"]+)"', members_match.group(1)) if members_match else []
    return version, members


def parse_member_cargo(text):
    section = re.search(r"(?ms)^\[package\]\s*\n(.*?)(?=^\[|\Z)", text)
    body = section.group(1) if section else ""
    name_match = re.search(r'(?m)^\s*name\s*=\s*"([^"]+)"', body)
    workspace_match = re.search(r"(?m)^\s*version\.workspace\s*=\s*true\b", body)
    version_match = re.search(r'(?m)^\s*version\s*=\s*"([^"]+)"', body)
    return {
        "name": name_match.group(1) if name_match else None,
        "version_workspace": bool(workspace_match),
        "version": version_match.group(1) if version_match else None,
    }


def parse_cargo_lock(text):
    entries = []
    blocks = re.split(r"(?m)^\[\[package\]\]\s*$", text)[1:]
    for block in blocks:
        name_match = re.search(r'(?m)^name\s*=\s*"([^"]+)"', block)
        version_match = re.search(r'(?m)^version\s*=\s*"([^"]+)"', block)
        if name_match and version_match:
            entries.append((name_match.group(1), version_match.group(1)))
    return entries


def check_versions(repo_root, ref=None, target=None):
    sources = []
    missing = []

    cargo_text = read_text_at(repo_root, "Cargo.toml", ref)
    root_version = None
    members = []
    if cargo_text is None:
        missing.append("Cargo.toml")
    else:
        root_version, members = parse_root_cargo(cargo_text)
        if root_version:
            sources.append({"file": "Cargo.toml", "value": root_version})
        else:
            missing.append("Cargo.toml[workspace.package].version")

    package_text = read_text_at(repo_root, "package.json", ref)
    if package_text is None:
        missing.append("package.json")
    else:
        try:
            package_version = json.loads(package_text).get("version")
        except (json.JSONDecodeError, AttributeError):
            package_version = None
        if isinstance(package_version, str) and package_version:
            sources.append({"file": "package.json", "value": package_version})
        else:
            missing.append("package.json[version]")

    tauri_path = "src-tauri/tauri.conf.json"
    tauri_text = read_text_at(repo_root, tauri_path, ref)
    if tauri_text is None:
        missing.append(tauri_path)
    else:
        try:
            tauri_version = json.loads(tauri_text).get("version")
        except (json.JSONDecodeError, AttributeError):
            tauri_version = None
        if isinstance(tauri_version, str) and tauri_version:
            sources.append({"file": tauri_path, "value": tauri_version})
        else:
            missing.append(f"{tauri_path}[version]")

    member_names = []
    for member in members:
        member_path = f"{member.rstrip('/')}/Cargo.toml"
        member_text = read_text_at(repo_root, member_path, ref)
        if member_text is None:
            missing.append(member_path)
            continue
        info = parse_member_cargo(member_text)
        if info["name"]:
            member_names.append(info["name"])
        if info["version_workspace"]:
            continue
        if info["version"]:
            # A literal version on a workspace member is an independent source.
            sources.append({"file": member_path, "value": info["version"]})
        else:
            missing.append(f"{member_path}[package].version")

    lock_text = read_text_at(repo_root, "Cargo.lock", ref)
    if lock_text is None:
        missing.append("Cargo.lock")
    elif not member_names:
        missing.append("Cargo.toml[workspace].members")
    else:
        member_set = set(member_names)
        locked = [(name, version) for name, version in parse_cargo_lock(lock_text) if name in member_set]
        locked_names = {name for name, _ in locked}
        for name in member_names:
            if name not in locked_names:
                missing.append(f"Cargo.lock[{name}]")
        values = sorted({version for _, version in locked})
        if len(values) == 1:
            sources.append({"file": "Cargo.lock", "value": values[0], "packages": len(locked)})
        elif len(values) > 1:
            for name, version in locked:
                sources.append({"file": f"Cargo.lock[{name}]", "value": version})

    resolved_target = target or root_version
    mismatches = []
    if resolved_target:
        for source in sources:
            if source["value"] != resolved_target:
                mismatches.append(
                    {"file": source["file"], "value": source["value"], "expected": resolved_target}
                )
    ok = bool(resolved_target) and not mismatches and not missing
    return {
        "ok": ok,
        "target": resolved_target,
        "ref": ref or "worktree",
        "sources": sources,
        "mismatches": mismatches,
        "missing": missing,
    }


def version_failure_messages(res):
    messages = []
    for path in res.get("missing", []):
        messages.append(f"version source missing: {path}")
    for mismatch in res.get("mismatches", []):
        messages.append(
            f"version mismatch {mismatch['file']}={mismatch['value']} expected={mismatch['expected']}"
        )
    return messages


def resolve_tag_args(args, repo_root):
    """Return (target, ref, tag_error). tag_error is a failure message or None."""
    tag = getattr(args, "tag", None)
    target = getattr(args, "target", None)
    ref = getattr(args, "ref", None)
    if tag:
        info = git_tag_info(repo_root, tag)
        if info is None:
            return None, None, f"tag {tag} not found"
        tag_version = tag[1:] if tag.startswith("v") else tag
        if target and target.lstrip("v") != tag_version:
            raise CheckError(f"--target {target} conflicts with --tag {tag}")
        target = target or tag_version
        ref = ref or tag
    if target and target.startswith("v"):
        target = target[1:]
    return target, ref, None


def cmd_version(args, repo_root):
    target, ref, tag_error = resolve_tag_args(args, repo_root)
    if tag_error:
        payload = {"command": "version", "ok": False, "tag": args.tag, "error": tag_error}
        if args.json:
            emit_json(payload)
        else:
            print(f"FAIL {tag_error}")
        return EXIT_FAIL
    res = check_versions(repo_root, ref=ref, target=target)
    if args.json:
        emit_json({"command": "version", **res})
    else:
        if res["ok"]:
            print(f"OK version={res['target']} ref={res['ref']} sources={len(res['sources'])}")
        else:
            print(
                f"FAIL version={res['target'] or 'unknown'} ref={res['ref']} "
                f"mismatches={len(res['mismatches'])} missing={len(res['missing'])}"
            )
            for message in version_failure_messages(res):
                print(f"FAIL {message}")
    return EXIT_OK if res["ok"] else EXIT_FAIL


def cmd_readiness(args, repo_root):
    target, ref, tag_error = resolve_tag_args(args, repo_root)
    if tag_error:
        payload = {"command": "readiness", "ok": False, "tag": args.tag, "error": tag_error}
        if args.json:
            emit_json(payload)
        else:
            print(f"FAIL readiness: {tag_error}")
        return EXIT_FAIL
    res = check_versions(repo_root, ref=ref, target=target)
    version = res["target"]
    changelog_ok = False
    notes = {"en": False, "zh": False}
    if version:
        changelog = read_text_at(repo_root, "CHANGELOG.md", ref)
        if changelog:
            heading = re.compile(r"(?m)^##\s+\[" + re.escape(version) + r"\](?:\s|$)")
            changelog_ok = bool(heading.search(changelog))
        for lang in ("en", "zh"):
            path = f"docs/release/v{version}/github-release.{lang}.md"
            text = read_text_at(repo_root, path, ref)
            notes[lang] = bool(text and text.strip())
    notes_ok = bool(version) and all(notes.values())
    ok = res["ok"] and changelog_ok and notes_ok
    if args.json:
        emit_json(
            {
                "command": "readiness",
                "ok": ok,
                "version": version,
                "ref": res["ref"],
                "version_check": res,
                "checks": {
                    "version": res["ok"],
                    "changelog": changelog_ok,
                    "release_notes": notes_ok,
                },
                "notes": notes,
            }
        )
    else:
        if ok:
            print(
                f"OK readiness version={version} ref={res['ref']} "
                f"changelog=present notes=zh,en"
            )
        else:
            failed = []
            if not res["ok"]:
                failed.append("version")
            if not changelog_ok:
                failed.append("changelog")
            if not notes_ok:
                failed.append("notes")
            print(
                f"FAIL readiness version={version or 'unknown'} ref={res['ref']} "
                f"failed={','.join(failed)}"
            )
            for message in version_failure_messages(res):
                print(f"FAIL {message}")
            if version and not changelog_ok:
                print(f"FAIL CHANGELOG.md missing section [{version}]")
            if version:
                missing_notes = [
                    f"docs/release/v{version}/github-release.{lang}.md"
                    for lang in ("en", "zh")
                    if not notes[lang]
                ]
                if missing_notes:
                    print("FAIL release notes missing or empty: " + ", ".join(missing_notes))
    return EXIT_OK if ok else EXIT_FAIL


def resolve_repo(repo_root, repo_arg):
    if repo_arg:
        return repo_arg
    proc = run_cmd(["git", "remote", "get-url", "origin"], cwd=repo_root)
    if proc.returncode == 0:
        url = proc.stdout.strip()
        match = re.search(r"[:/]([^/:]+/[^/]+?)(?:\.git)?$", url)
        if match:
            return match.group(1)
    raise CheckError("cannot determine GitHub repo; pass --repo owner/repo")


class GitHubClient:
    """Thin gh wrapper; --mock-dir swaps network calls for local JSON fixtures."""

    def __init__(self, repo, mock_dir=None):
        self.repo = repo
        self.mock_dir = Path(mock_dir).resolve() if mock_dir else None

    def _mock_json(self, names, default=None):
        if isinstance(names, str):
            names = [names]
        for name in names:
            path = self.mock_dir / name
            if path.is_file():
                try:
                    return json.loads(path.read_text(encoding="utf-8"))
                except (OSError, json.JSONDecodeError) as exc:
                    raise CheckError(f"bad mock fixture {name}: {exc}") from exc
        return default

    def _gh_json(self, args):
        proc = run_cmd(["gh", *args])
        if proc.returncode != 0:
            lines = (proc.stderr or proc.stdout or "").strip().splitlines()
            reason = lines[0] if lines else f"exit {proc.returncode}"
            raise CheckError(f"gh {' '.join(args[:2])} failed: {reason}")
        try:
            return json.loads(proc.stdout)
        except json.JSONDecodeError as exc:
            raise CheckError(f"gh returned invalid JSON: {exc}") from exc

    def pr_view(self, number):
        if self.mock_dir:
            data = self._mock_json("pr.json")
            if data is None:
                raise CheckError("mock fixture pr.json missing")
            return data
        return self._gh_json(
            [
                "pr",
                "view",
                str(number),
                "--repo",
                self.repo,
                "--json",
                "number,state,headRefOid,headRefName,baseRefName",
            ]
        )

    def check_runs(self, sha):
        if self.mock_dir:
            data = self._mock_json("check-runs.json", {"check_runs": []})
            return data if isinstance(data, list) else data.get("check_runs", [])
        data = self._gh_json(
            ["api", f"repos/{self.repo}/commits/{sha}/check-runs?per_page=100"]
        )
        return data.get("check_runs", []) if isinstance(data, dict) else []

    def commit_statuses(self, sha):
        if self.mock_dir:
            data = self._mock_json("status.json", {"statuses": []})
            return data if isinstance(data, list) else data.get("statuses", [])
        data = self._gh_json(
            ["api", f"repos/{self.repo}/commits/{sha}/status?per_page=100"]
        )
        return data.get("statuses", []) if isinstance(data, dict) else []

    def release_view(self, tag):
        if self.mock_dir:
            return self._mock_json([f"release-{tag}.json", "release.json"], None)
        proc = run_cmd(
            [
                "gh",
                "release",
                "view",
                tag,
                "--repo",
                self.repo,
                "--json",
                "name,tagName,isDraft,isPrerelease,publishedAt,url,body,assets",
            ]
        )
        if proc.returncode != 0:
            reason = (proc.stderr or proc.stdout or "").strip()
            lowered = reason.lower()
            if "release not found" in lowered or "not found" in lowered or "404" in lowered:
                return None
            first = reason.splitlines()[0] if reason else f"exit {proc.returncode}"
            raise CheckError(f"gh release view {tag} failed: {first}")
        try:
            return json.loads(proc.stdout)
        except json.JSONDecodeError as exc:
            raise CheckError(f"gh release view returned invalid JSON: {exc}") from exc

    def workflow_runs(self):
        if self.mock_dir:
            data = self._mock_json("runs.json", {"workflow_runs": []})
            return data if isinstance(data, list) else data.get("workflow_runs", [])
        data = self._gh_json(
            [
                "api",
                f"repos/{self.repo}/actions/workflows/{RELEASE_WORKFLOW}/runs?per_page=100",
            ]
        )
        return data.get("workflow_runs", []) if isinstance(data, dict) else []

    def asset_content(self, asset):
        name = asset.get("name") or ""
        if self.mock_dir:
            path = self.mock_dir / "assets" / name
            if not path.is_file():
                raise CheckError(f"mock asset content missing: {name}")
            return path.read_text(encoding="utf-8")
        api_url = str(asset.get("apiUrl") or "")
        asset_id = api_url.rstrip("/").split("/")[-1] if api_url else ""
        if not asset_id.isdigit():
            raise CheckError(f"cannot resolve GitHub asset id for {name}")
        proc = run_cmd(
            [
                "gh",
                "api",
                "-H",
                "Accept: application/octet-stream",
                f"repos/{self.repo}/releases/assets/{asset_id}",
            ]
        )
        if proc.returncode != 0:
            lines = (proc.stderr or proc.stdout or "").strip().splitlines()
            reason = lines[0] if lines else f"exit {proc.returncode}"
            raise CheckError(f"cannot read release asset {name}: {reason}")
        return proc.stdout


def normalize_checks(check_runs, statuses):
    entries = []
    for run in check_runs:
        status = str(run.get("status") or "unknown").lower()
        conclusion = str(run.get("conclusion") or "").lower() or None
        entries.append(
            {
                "name": run.get("name") or "(unnamed)",
                "status": status,
                "conclusion": conclusion,
                "link": run.get("details_url") or run.get("html_url") or "",
                "source": "check_run",
            }
        )
    seen = {entry["name"] for entry in entries}
    for status in statuses:
        name = status.get("context") or "(unnamed)"
        if name in seen:
            continue
        state = str(status.get("state") or "unknown").lower()
        if state in ("pending", "expected"):
            run_status, conclusion = state, None
        elif state == "success":
            run_status, conclusion = "completed", "success"
        elif state in ("failure", "error"):
            run_status, conclusion = "completed", state
        else:
            run_status, conclusion = "completed", state or "failure"
        entries.append(
            {
                "name": name,
                "status": run_status,
                "conclusion": conclusion,
                "link": status.get("target_url") or "",
                "source": "status",
            }
        )
    entries.sort(key=lambda entry: entry["name"])
    return entries


def evaluate_entry(entry):
    if entry["status"] != "completed" or not entry["conclusion"]:
        return "pending"
    if entry["conclusion"] in PASS_CONCLUSIONS:
        return "pass"
    return "failed"


def group_check_states(entries):
    grouped = {}
    for entry in entries:
        grouped.setdefault(entry["name"], []).append(evaluate_entry(entry))
    states = {}
    for name, values in grouped.items():
        if any(value == "failed" for value in values):
            states[name] = "failed"
        elif any(value == "pending" for value in values):
            states[name] = "pending"
        else:
            states[name] = "pass"
    return states


def cmd_checks(args, repo_root):
    repo = resolve_repo(repo_root, args.repo)
    client = GitHubClient(repo, args.mock_dir)
    pr_meta = None
    commit = args.commit
    if args.pr is not None:
        pr_meta = client.pr_view(args.pr)
        commit = pr_meta.get("headRefOid") or ""
        if not commit:
            raise CheckError(f"PR #{args.pr} did not resolve to a head commit")
    if not commit:
        raise CheckError("no commit SHA resolved")

    entries = normalize_checks(client.check_runs(commit), client.commit_statuses(commit))
    exclude = {name.strip() for name in (args.exclude or "").split(",") if name.strip()}
    if exclude:
        entries = [entry for entry in entries if entry["name"] not in exclude]

    if args.required is None:
        required = list(DEFAULT_REQUIRED_CHECKS)
    else:
        required = [name.strip() for name in args.required.split(",") if name.strip()]
    required = [name for name in required if name not in exclude]

    states = group_check_states(entries)
    missing = [name for name in required if name not in states]
    failed = sorted(name for name, state in states.items() if state == "failed")
    pending = sorted(
        name
        for name, state in states.items()
        if state == "pending"
    )
    if failed or missing:
        overall, code = "failed", EXIT_FAIL
    elif pending:
        overall, code = "pending", EXIT_PENDING
    else:
        overall, code = "ok", EXIT_OK

    check_rows = []
    for entry in entries:
        state = states.get(entry["name"], "pass")
        check_rows.append(
            {
                "name": entry["name"],
                "status": entry["status"],
                "conclusion": entry["conclusion"],
                "link": entry["link"],
                "required": entry["name"] in required,
                "state": state,
            }
        )
    result = {
        "command": "checks",
        "ok": overall == "ok",
        "status": overall,
        "repo": repo,
        "pr": args.pr,
        "commit": commit,
        "pr_state": pr_meta.get("state") if pr_meta else None,
        "base": pr_meta.get("baseRefName") if pr_meta else None,
        "required": required,
        "checks": check_rows,
        "missing": missing,
        "failed": failed,
        "pending": pending,
    }
    if args.json:
        emit_json(result)
    else:
        if pr_meta:
            print(
                f"PR #{args.pr} state={pr_meta.get('state', '?')} "
                f"head={commit[:12]} base={pr_meta.get('baseRefName', '?')}"
            )
        else:
            print(f"COMMIT {commit[:12]}")
        for entry in entries:
            state = states.get(entry["name"], "pass")
            tag = {"pass": "OK", "pending": "PENDING", "failed": "FAIL"}[state]
            print(
                f"{tag} {entry['name']} status={entry['status']} "
                f"conclusion={entry['conclusion'] or '-'} link={entry['link'] or '-'}"
            )
        for name in missing:
            print(f"FAIL {name} status=missing conclusion=- link=-")
        label = f"PR #{args.pr}" if pr_meta else f"commit {commit[:12]}"
        word = {"ok": "OK", "pending": "PENDING", "failed": "FAIL"}[overall]
        print(
            f"{word} checks {label} "
            f"failed={len(failed)} pending={len(pending)} missing={len(missing)}"
        )
    return code


def expected_release_assets(version):
    # Keep in sync with .github/workflows/release.yml (matrix + checksum step).
    return {
        "macos": [f"Sift_{version}_aarch64.dmg", "Sift_aarch64.app.tar.gz"],
        "windows": [f"Sift_{version}_x64-setup.exe"],
        "linux": [f"Sift_{version}_amd64.deb", f"Sift_{version}_amd64.AppImage"],
    }


def expected_checksum_assets():
    return {
        "macos": "SHA256SUMS-macos.txt",
        "windows": "SHA256SUMS-windows.txt",
        "linux": "SHA256SUMS-linux.txt",
    }


def parse_checksum_text(text):
    entries = {}
    errors = []
    for lineno, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line:
            continue
        match = CHECKSUM_LINE_RE.match(line)
        if not match:
            errors.append(f"line {lineno} invalid: {line[:80]}")
            continue
        digest, name = match.group(1).lower(), match.group(2).strip()
        if not HEX64_RE.match(digest):
            errors.append(f"line {lineno} invalid hash")
            continue
        if name in entries:
            errors.append(f"duplicate entry: {name}")
            continue
        entries[name] = digest
    return entries, errors


def run_sort_key(run):
    try:
        run_id = int(run.get("id") or 0)
    except (TypeError, ValueError):
        run_id = 0
    return (str(run.get("created_at") or ""), run_id)


def cmd_release(args, repo_root):
    tag = args.tag
    failures = []
    pending = []
    checksum_details = []
    tag_details = []

    tag_info = git_tag_info(repo_root, tag)
    if tag_info is None:
        result = {
            "command": "release",
            "ok": False,
            "status": "failed",
            "tag": tag,
            "failures": [f"tag {tag} not found"],
            "pending": [],
        }
        if args.json:
            emit_json(result)
        else:
            print(f"FAIL tag={tag} missing")
            print(f"FAIL release {tag}: failed")
        return EXIT_FAIL

    tag_commit = tag_info["commit"]
    if not tag_commit:
        result = {
            "command": "release",
            "ok": False,
            "status": "failed",
            "tag": tag,
            "failures": [f"tag {tag} does not resolve to a commit"],
            "pending": [],
        }
        if args.json:
            emit_json(result)
        else:
            print(f"FAIL tag={tag} does not resolve to a commit")
        return EXIT_FAIL

    tag_version = tag[1:] if tag.startswith("v") else tag
    tag_format_ok = tag == f"v{tag_version}" and bool(SEMVER_RE.match(tag_version))
    if not tag_format_ok:
        message = f"tag {tag} format invalid (expected vX.Y.Z)"
        tag_details.append(message)
        failures.append(message)

    if args.commit:
        expected_proc = run_cmd(
            ["git", "rev-parse", "--verify", "--quiet", f"{args.commit}^{{commit}}"],
            cwd=repo_root,
        )
        expected_commit = (
            expected_proc.stdout.strip()
            if expected_proc.returncode == 0 and expected_proc.stdout.strip()
            else args.commit
        )
        if not (tag_commit.startswith(expected_commit) or expected_commit.startswith(tag_commit)):
            message = f"tag {tag} points to {tag_commit[:12]} expected {expected_commit[:12]}"
            tag_details.append(message)
            failures.append(message)

    version_res = check_versions(repo_root, ref=tag, target=tag_version)
    version = version_res["target"] or tag_version
    for message in version_failure_messages(version_res):
        failures.append(message)

    repo = resolve_repo(repo_root, args.repo)
    client = GitHubClient(repo, args.mock_dir)

    docs_notes = {"en": False, "zh": False}
    for lang in ("en", "zh"):
        path = f"docs/release/v{version}/github-release.{lang}.md"
        text = read_text_at(repo_root, path, ref=tag)
        docs_notes[lang] = bool(text and text.strip())
    docs_notes_ok = all(docs_notes.values())

    release_data = client.release_view(tag)
    body_nonempty = bool(
        release_data is not None and str(release_data.get("body") or "").strip()
    )
    notes_ok = docs_notes_ok or body_nonempty
    if not notes_ok:
        failures.append(
            f"release notes missing for {tag}: no docs/release/v{version}/github-release.{{en,zh}}.md "
            "and empty GitHub release body"
        )

    runs = client.workflow_runs()
    matches = [
        run
        for run in runs
        if run.get("head_branch") == tag or run.get("head_sha") == tag_commit
    ]
    matches.sort(key=run_sort_key, reverse=True)
    run = matches[0] if matches else None
    workflow = {
        "found": False,
        "state": "missing",
        "run_id": None,
        "status": None,
        "conclusion": None,
        "link": "",
    }
    if args.skip_workflow_run:
        workflow["state"] = "skipped"
    elif run is None:
        failures.append(f"release workflow run for {tag} not found")
    else:
        workflow.update(
            found=True,
            run_id=run.get("id"),
            status=run.get("status"),
            conclusion=run.get("conclusion") or None,
            link=run.get("html_url") or "",
        )
        env_run_id = os.environ.get("GITHUB_RUN_ID")
        if env_run_id and str(env_run_id) == str(run.get("id")):
            workflow["state"] = "self"
        elif str(run.get("status") or "").lower() == "completed":
            if str(run.get("conclusion") or "").lower() == "success":
                workflow["state"] = "ok"
            else:
                workflow["state"] = "failed"
                failures.append(
                    f"release workflow run {run.get('id')} "
                    f"conclusion={run.get('conclusion') or 'unknown'} "
                    f"{run.get('html_url') or ''}".strip()
                )
        else:
            workflow["state"] = "pending"
            pending.append(
                f"release workflow run {run.get('id')} status={run.get('status')} in progress"
            )
    workflow_pending = workflow["state"] == "pending"

    release_info = {"found": release_data is not None}
    assets_report = {
        "evaluated": False,
        "expected": [],
        "present": [],
        "missing": [],
        "bad_state": [],
        "extra": [],
    }
    checksum_report = {
        "evaluated": False,
        "files": {},
        "not_provided": [],
        "entries": 0,
        "verified": 0,
        "unverified": 0,
        "mismatches": [],
        "missing_assets": [],
        "missing_coverage": [],
        "invalid": [],
    }
    assets_fail = False
    assets_pending = False
    checksums_fail = False
    checksums_pending = False
    release_fail = False
    release_pending = False

    if release_data is None:
        if workflow_pending:
            release_pending = True
            pending.append(f"release {tag} not found yet (workflow in progress)")
        else:
            release_fail = True
            failures.append(f"release {tag} not found")
    else:
        is_draft = bool(release_data.get("isDraft"))
        release_info.update(
            {
                "draft": is_draft,
                "prerelease": bool(release_data.get("isPrerelease")),
                "published_at": release_data.get("publishedAt"),
                "url": release_data.get("url") or "",
                "name": release_data.get("name") or "",
                "asset_count": len(release_data.get("assets") or []),
            }
        )
        if is_draft and not args.allow_draft:
            release_pending = True
            pending.append(f"release {tag} is draft (awaiting Publish)")

        assets_by_name = {}
        for asset in release_data.get("assets") or []:
            name = asset.get("name")
            if name:
                assets_by_name[name] = asset
        expected_map = expected_release_assets(version)
        checksum_map = expected_checksum_assets()
        expected_artifacts = [name for names in expected_map.values() for name in names]
        expected_all = expected_artifacts + list(checksum_map.values())
        present = [name for name in expected_all if name in assets_by_name]
        missing_assets = [name for name in expected_all if name not in assets_by_name]
        bad_state = [
            name
            for name in present
            if assets_by_name[name].get("state")
            and assets_by_name[name].get("state") != "uploaded"
        ]
        extra = [name for name in assets_by_name if name not in expected_all]
        assets_report.update(
            evaluated=True,
            expected=expected_all,
            present=present,
            missing=missing_assets,
            bad_state=bad_state,
            extra=extra,
        )
        missing_artifacts = [name for name in expected_artifacts if name in missing_assets]
        missing_checksum_files = [
            name for name in checksum_map.values() if name in missing_assets
        ]
        if missing_artifacts:
            message = "release assets missing: " + ", ".join(missing_artifacts)
            if workflow_pending:
                assets_pending = True
                pending.append(message)
            else:
                assets_fail = True
                failures.append(message)
        if missing_checksum_files:
            checksum_report["not_provided"] = missing_checksum_files
            message = "checksum files not provided: " + ", ".join(missing_checksum_files)
            if workflow_pending:
                checksums_pending = True
                pending.append(message)
            else:
                checksums_fail = True
                assets_fail = True
                failures.append(message)
                checksum_details.append(message)
        if bad_state:
            assets_fail = True
            failures.append("release assets not uploaded: " + ", ".join(bad_state))

        checksum_report["evaluated"] = True
        for platform, checksum_name in checksum_map.items():
            if checksum_name not in assets_by_name:
                checksum_report["files"][checksum_name] = {"provided": False}
                continue
            content = client.asset_content(assets_by_name[checksum_name])
            entries, parse_errors = parse_checksum_text(content)
            file_report = {
                "provided": True,
                "entries": len(entries),
                "parse_errors": parse_errors,
                "not_covered": [],
                "mismatches": [],
            }
            checksum_report["entries"] += len(entries)
            for error in parse_errors:
                checksum_report["invalid"].append(f"{checksum_name}: {error}")
                checksums_fail = True
                message = f"checksum {checksum_name}: {error}"
                failures.append(message)
                checksum_details.append(message)
            if not entries and not parse_errors:
                checksums_fail = True
                message = f"checksum {checksum_name}: no entries"
                failures.append(message)
                checksum_details.append(message)
            for filename, digest in entries.items():
                if filename not in assets_by_name:
                    checksum_report["missing_assets"].append(f"{checksum_name}:{filename}")
                    checksums_fail = True
                    message = f"checksum {checksum_name} references missing asset {filename}"
                    failures.append(message)
                    checksum_details.append(message)
                    continue
                asset_digest = str(assets_by_name[filename].get("digest") or "")
                if asset_digest.startswith("sha256:"):
                    server_hash = asset_digest.split(":", 1)[1].lower()
                    if server_hash != digest:
                        mismatch = {
                            "checksum": checksum_name,
                            "asset": filename,
                            "file": digest,
                            "server": server_hash,
                        }
                        checksum_report["mismatches"].append(mismatch)
                        file_report["mismatches"].append(mismatch)
                        checksums_fail = True
                        message = (
                            f"checksum mismatch {filename} in {checksum_name}: "
                            f"file={digest} asset={server_hash}"
                        )
                        failures.append(message)
                        checksum_details.append(message)
                    else:
                        checksum_report["verified"] += 1
                else:
                    checksum_report["unverified"] += 1
            for artifact in expected_map[platform]:
                if artifact not in entries:
                    checksum_report["missing_coverage"].append(
                        {"checksum": checksum_name, "asset": artifact}
                    )
                    file_report["not_covered"].append(artifact)
                    checksums_fail = True
                    message = f"checksum {checksum_name} does not cover {artifact}"
                    failures.append(message)
                    checksum_details.append(message)
            checksum_report["files"][checksum_name] = file_report

    if failures:
        overall, code = "failed", EXIT_FAIL
    elif pending:
        overall, code = "pending", EXIT_PENDING
    else:
        overall, code = "ok", EXIT_OK

    result = {
        "command": "release",
        "ok": overall == "ok",
        "status": overall,
        "tag": tag,
        "version": version,
        "tag_check": {
            "found": True,
            "commit": tag_commit,
            "type": tag_info["type"],
            "format_ok": tag_format_ok,
        },
        "version_check": version_res,
        "release": release_info,
        "notes": {
            "ok": notes_ok,
            "docs": docs_notes,
            "github_body": body_nonempty,
        },
        "assets": assets_report,
        "checksums": checksum_report,
        "workflow_run": workflow,
        "failures": failures,
        "pending": pending,
    }
    if args.json:
        emit_json(result)
    else:
        tag_word = "OK" if tag_format_ok and version_res["ok"] else "FAIL"
        if tag_details:
            tag_word = "FAIL"
        print(
            f"{tag_word} tag={tag} commit={tag_commit[:12]} type={tag_info['type']} "
            f"version={version}"
        )
        for message in version_failure_messages(version_res):
            print(f"FAIL {message}")
        for message in tag_details:
            print(f"FAIL {message}")

        if release_data is None:
            release_word = "PENDING" if release_pending else "FAIL"
            print(f"{release_word} release={tag} not found")
        else:
            draft_note = ""
            release_word = "OK"
            if release_info.get("draft") and not args.allow_draft:
                release_word = "PENDING"
                draft_note = " awaiting Publish"
            elif release_info.get("draft"):
                draft_note = " (draft allowed)"
            print(
                f"{release_word} release={tag} draft={str(bool(release_info.get('draft'))).lower()}"
                f"{draft_note} url={release_info.get('url') or '-'}"
            )

        if notes_ok:
            detail = "docs(zh,en)" if docs_notes_ok else "github-body"
            if docs_notes_ok and not body_nonempty:
                detail += " github-body=empty"
            print(f"OK notes={detail}")
        else:
            docs_state = ",".join(
                f"{lang}:{'yes' if docs_notes[lang] else 'no'}"
                for lang in ("en", "zh")
            )
            print(
                f"FAIL notes=missing docs={docs_state} "
                f"github-body={'yes' if body_nonempty else 'no'}"
            )

        if not assets_report["evaluated"]:
            print("SKIP assets=not evaluated (no release)")
            print("SKIP checksums=not evaluated (no release)")
        else:
            if assets_fail:
                assets_word = "FAIL"
            elif assets_pending:
                assets_word = "PENDING"
            else:
                assets_word = "OK"
            missing_note = ""
            if assets_report["missing"]:
                missing_note = " missing=" + ",".join(assets_report["missing"])
            bad_note = ""
            if assets_report["bad_state"]:
                bad_note = " bad_state=" + ",".join(assets_report["bad_state"])
            print(
                f"{assets_word} assets={len(assets_report['present'])}/"
                f"{len(assets_report['expected'])}{missing_note}{bad_note}"
            )
            if checksums_fail:
                checksums_word = "FAIL"
            elif checksums_pending:
                checksums_word = "PENDING"
            else:
                checksums_word = "OK"
            not_provided_note = ""
            if checksum_report["not_provided"]:
                not_provided_note = " not_provided=" + ",".join(
                    checksum_report["not_provided"]
                )
            print(
                f"{checksums_word} checksums files={sum(1 for item in checksum_report['files'].values() if item.get('provided'))}"
                f"/{len(expected_checksum_assets())} entries={checksum_report['entries']} "
                f"verified={checksum_report['verified']} unverified={checksum_report['unverified']}"
                f"{not_provided_note}"
            )
            for message in checksum_details:
                print(f"FAIL {message}")

        workflow_word = {
            "ok": "OK",
            "self": "OK",
            "skipped": "SKIP",
            "pending": "PENDING",
            "failed": "FAIL",
            "missing": "FAIL",
        }[workflow["state"]]
        if workflow["state"] == "skipped":
            print("SKIP workflow=release.yml (skipped by flag)")
        elif workflow["state"] == "self":
            print(
                f"OK workflow=release.yml run={workflow['run_id']} "
                f"status={workflow['status']} conclusion=current-run link={workflow['link'] or '-'}"
            )
        elif not workflow["found"]:
            print(f"FAIL workflow=release.yml run=missing tag={tag}")
        else:
            print(
                f"{workflow_word} workflow=release.yml run={workflow['run_id']} "
                f"status={workflow['status']} conclusion={workflow['conclusion'] or '-'} "
                f"link={workflow['link'] or '-'}"
            )
        word = {"ok": "OK", "pending": "PENDING", "failed": "FAIL"}[overall]
        print(f"{word} release {tag}: {overall}")
    return code


def build_parser():
    parser = Parser(prog="check-release.py", description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True, parser_class=Parser)

    common_version = Parser(add_help=False)
    common_version.add_argument("--target", help="expected version, e.g. 0.6.5")
    common_version.add_argument("--tag", help="derive target/ref from an existing tag, e.g. v0.6.5")
    common_version.add_argument("--ref", help="read version files from a git ref instead of the worktree")
    common_version.add_argument("--json", action="store_true", help="emit one compact JSON object")
    common_version.add_argument("--repo-root", dest="repo_root")

    common_gh = Parser(add_help=False)
    common_gh.add_argument("--repo", help="owner/repo (default: origin remote)")
    common_gh.add_argument("--mock-dir", dest="mock_dir", help="offline fixture directory (testing)")
    common_gh.add_argument("--json", action="store_true", help="emit one compact JSON object")
    common_gh.add_argument("--repo-root", dest="repo_root")

    version_parser = sub.add_parser("version", parents=[common_version], help="check version consistency")
    version_parser.set_defaults(func=cmd_version)

    readiness_parser = sub.add_parser(
        "readiness", parents=[common_version], help="check version + CHANGELOG + release notes"
    )
    readiness_parser.set_defaults(func=cmd_readiness)

    checks_parser = sub.add_parser(
        "checks", parents=[common_gh], help="inspect PR or commit checks"
    )
    target_group = checks_parser.add_mutually_exclusive_group(required=True)
    target_group.add_argument("--pr", type=int, help="pull request number")
    target_group.add_argument("--commit", help="commit SHA or ref")
    checks_parser.add_argument(
        "--required",
        help="comma-separated required check names (default: build,release-readiness)",
    )
    checks_parser.add_argument("--exclude", help="comma-separated check names to ignore")
    checks_parser.set_defaults(func=cmd_checks)

    release_parser = sub.add_parser(
        "release", parents=[common_gh], help="verify tag, GitHub Release, notes, assets, checksums, run"
    )
    release_parser.add_argument("--tag", required=True, help="release tag, e.g. v0.6.5")
    release_parser.add_argument(
        "--commit", help="assert the tag points to this commit/ref"
    )
    release_parser.add_argument(
        "--allow-draft", action="store_true", help="accept a draft release (pre-publish verification)"
    )
    release_parser.add_argument(
        "--skip-workflow-run",
        action="store_true",
        help="do not check the release workflow run (used inside the release workflow)",
    )
    release_parser.set_defaults(func=cmd_release)
    return parser


def main(argv=None):
    parser = build_parser()
    args = parser.parse_args(argv)
    repo_root = find_repo_root(getattr(args, "repo_root", None))
    try:
        return args.func(args, repo_root)
    except CheckError as exc:
        if getattr(args, "json", False):
            emit_json({"command": args.command, "ok": False, "status": "error", "error": str(exc)})
        else:
            print(f"ERROR {exc}")
        return EXIT_ERROR


if __name__ == "__main__":
    sys.exit(main())
