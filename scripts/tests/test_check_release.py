"""Offline tests for scripts/check-release.py.

All GitHub data comes from local mock JSON fixtures; no network or gh call is
made. Run with:

    python3 -m unittest discover -s scripts/tests -p 'test_*.py'
"""
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = REPO_ROOT / "scripts" / "check-release.py"
VERSION = "0.6.5"
TAG = f"v{VERSION}"
HEAD_SHA = "a" * 40


def write_file(path, content):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")


def sha256_hex(text):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def run_script(args, repo_root=None, env=None):
    command = [sys.executable, str(SCRIPT), *args]
    if repo_root is not None:
        command += ["--repo-root", str(repo_root)]
    run_env = dict(os.environ)
    run_env.pop("GITHUB_RUN_ID", None)
    run_env.pop("SIFT_CHECK_REPO_ROOT", None)
    if env:
        run_env.update(env)
    proc = subprocess.run(command, text=True, capture_output=True, env=run_env)
    return proc.returncode, proc.stdout, proc.stderr


def make_repo(parent):
    root = Path(parent) / "repo"
    root.mkdir()
    write_file(
        root / "Cargo.toml",
        """[workspace]
resolver = "2"
members = [
    "src-tauri",
    "crates/sift-core",
]

[workspace.package]
version = "0.6.5"
edition = "2021"
""",
    )
    write_file(
        root / "src-tauri/Cargo.toml",
        """[package]
name = "sift"
version.workspace = true
""",
    )
    write_file(
        root / "crates/sift-core/Cargo.toml",
        """[package]
name = "sift-core"
version.workspace = true
""",
    )
    write_file(
        root / "Cargo.lock",
        """version = 4

[[package]]
name = "sift"
version = "0.6.5"

[[package]]
name = "sift-core"
version = "0.6.5"
""",
    )
    write_file(root / "package.json", '{"name": "sift", "version": "0.6.5"}\n')
    write_file(root / "src-tauri/tauri.conf.json", '{"productName": "Sift", "version": "0.6.5"}\n')
    write_file(
        root / "CHANGELOG.md",
        "# Changelog\n\n## [0.6.5] - 2026-12-15\n\n### Added\n\n- Test entry.\n",
    )
    write_file(root / "docs/release/v0.6.5/github-release.en.md", "## Highlights\n\nEnglish notes.\n")
    write_file(root / "docs/release/v0.6.5/github-release.zh.md", "## 亮点\n\n中文说明。\n")

    git = ["git", "-C", str(root), "-c", "user.name=Sift Test", "-c", "user.email=test@example.com"]
    subprocess.run([*git, "init", "-q"], check=True)
    subprocess.run([*git, "add", "."], check=True)
    subprocess.run([*git, "-c", "commit.gpgsign=false", "commit", "-q", "-m", "release fixture"], check=True)
    subprocess.run(
        [*git, "-c", "tag.gpgsign=false", "tag", "-a", TAG, "-m", f"Release {VERSION}"],
        check=True,
    )
    return root


def write_json(path, payload):
    write_file(path, json.dumps(payload, ensure_ascii=False, indent=2) + "\n")


def default_asset_digests(version=VERSION):
    names = [
        f"Sift_{version}_aarch64.dmg",
        "Sift_aarch64.app.tar.gz",
        f"Sift_{version}_x64-setup.exe",
        f"Sift_{version}_amd64.deb",
        f"Sift_{version}_amd64.AppImage",
    ]
    return {name: sha256_hex(name) for name in names}


def default_checksum_contents(version=VERSION):
    digests = default_asset_digests(version)
    return {
        "SHA256SUMS-macos.txt": (
            f"{digests['Sift_aarch64.app.tar.gz']}  Sift_aarch64.app.tar.gz\n"
            f"{digests[f'Sift_{version}_aarch64.dmg']}  Sift_{version}_aarch64.dmg\n"
        ),
        "SHA256SUMS-windows.txt": (
            f"{digests[f'Sift_{version}_x64-setup.exe']}  Sift_{version}_x64-setup.exe\n"
        ),
        "SHA256SUMS-linux.txt": (
            f"{digests[f'Sift_{version}_amd64.deb']}  Sift_{version}_amd64.deb\n"
            f"{digests[f'Sift_{version}_amd64.AppImage']}  Sift_{version}_amd64.AppImage\n"
        ),
    }


def make_mock(parent, release=None, runs=None, include_checksums=True):
    mock = Path(parent) / "mock"
    (mock / "assets").mkdir(parents=True)
    if release is not None:
        write_json(mock / "release.json", release)
    if runs is not None:
        write_json(mock / "runs.json", {"workflow_runs": runs})
    if include_checksums:
        contents = default_checksum_contents()
        for name, content in contents.items():
            write_file(mock / "assets" / name, content)
    return mock


def make_release(
    version=VERSION,
    *,
    draft=False,
    body="",
    omit_assets=(),
    checksum_overrides=None,
    asset_digest_overrides=None,
):
    digests = default_asset_digests(version)
    if asset_digest_overrides:
        digests.update(asset_digest_overrides)
    artifacts = [
        f"Sift_{version}_aarch64.dmg",
        "Sift_aarch64.app.tar.gz",
        f"Sift_{version}_x64-setup.exe",
        f"Sift_{version}_amd64.deb",
        f"Sift_{version}_amd64.AppImage",
    ]
    checksum_names = ["SHA256SUMS-macos.txt", "SHA256SUMS-windows.txt", "SHA256SUMS-linux.txt"]
    checksum_contents = default_checksum_contents(version)
    if checksum_overrides:
        checksum_contents.update(checksum_overrides)
    assets = []
    index = 100
    for name in artifacts + checksum_names:
        if name in omit_assets:
            continue
        index += 1
        digest = digests.get(name)
        if name in checksum_contents:
            digest = sha256_hex(checksum_contents[name])
        assets.append(
            {
                "name": name,
                "size": 1234,
                "state": "uploaded",
                "digest": f"sha256:{digest}",
                "apiUrl": f"https://api.github.com/repos/test/sift/releases/assets/{index}",
                "url": f"https://github.com/test/sift/releases/download/{TAG}/{name}",
            }
        )
    return {
        "name": f"Sift v{version}",
        "tagName": f"v{version}",
        "isDraft": draft,
        "isPrerelease": False,
        "publishedAt": None if draft else "2026-12-15T00:00:00Z",
        "url": f"https://github.com/test/sift/releases/tag/v{version}",
        "body": body,
        "assets": assets,
    }


def make_run(*, run_id=9001, status="completed", conclusion="success", branch=TAG):
    return {
        "id": run_id,
        "head_branch": branch,
        "head_sha": "b" * 40,
        "status": status,
        "conclusion": conclusion,
        "html_url": f"https://github.com/test/sift/actions/runs/{run_id}",
        "created_at": "2026-12-15T00:00:00Z",
        "event": "push",
    }


def make_checks_mock(parent, pr=None, check_runs=None, statuses=None):
    mock = Path(parent) / "mock"
    mock.mkdir()
    if pr is not None:
        write_json(mock / "pr.json", pr)
    if check_runs is not None:
        write_json(mock / "check-runs.json", {"check_runs": check_runs})
    if statuses is not None:
        write_json(mock / "status.json", {"statuses": statuses})
    return mock


def ok_check_run(name="build"):
    return {
        "name": name,
        "status": "completed",
        "conclusion": "success",
        "details_url": f"https://example.test/{name}/",
    }


class CheckReleaseTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="sift-check-release-")
        self.addCleanup(self.tmp.cleanup)
        self.root = make_repo(self.tmp.name)

    def test_version_ok(self):
        code, out, err = run_script(["version"], self.root)
        self.assertEqual(code, 0, err)
        self.assertIn("OK version=0.6.5", out)
        self.assertIn("sources=4", out)

    def test_version_mismatch_lists_file_and_value(self):
        write_file(self.root / "package.json", '{"name": "sift", "version": "0.6.4"}\n')
        code, out, err = run_script(["version"], self.root)
        self.assertEqual(code, 1, err)
        self.assertIn("FAIL version=0.6.5", out)
        self.assertIn("package.json=0.6.4 expected=0.6.5", out)

        code, out, err = run_script(["version", "--json"], self.root)
        self.assertEqual(code, 1, err)
        payload = json.loads(out)
        self.assertFalse(payload["ok"])
        files = {item["file"] for item in payload["mismatches"]}
        self.assertIn("package.json", files)

    def test_version_tag_ref_reads_tag_tree(self):
        write_file(self.root / "package.json", '{"name": "sift", "version": "9.9.9"}\n')
        code, out, err = run_script(["version", "--tag", TAG], self.root)
        self.assertEqual(code, 0, err)
        self.assertIn("ref=v0.6.5", out)

        code, out, err = run_script(["version"], self.root)
        self.assertEqual(code, 1, err)
        self.assertIn("package.json=9.9.9", out)

    def test_version_missing_tag_fails(self):
        code, out, err = run_script(["version", "--tag", "v9.9.9"], self.root)
        self.assertEqual(code, 1, err)
        self.assertIn("tag v9.9.9 not found", out)

    def test_version_cargo_lock_mismatch(self):
        lock = (self.root / "Cargo.lock").read_text(encoding="utf-8")
        lock = lock.replace('name = "sift-core"\nversion = "0.6.5"', 'name = "sift-core"\nversion = "0.6.4"')
        write_file(self.root / "Cargo.lock", lock)
        code, out, err = run_script(["version"], self.root)
        self.assertEqual(code, 1, err)
        self.assertIn("Cargo.lock[sift-core]=0.6.4", out)

    def test_readiness_ok(self):
        code, out, err = run_script(["readiness"], self.root)
        self.assertEqual(code, 0, err)
        self.assertIn("OK readiness version=0.6.5", out)
        self.assertIn("changelog=present notes=zh,en", out)

    def test_readiness_missing_changelog_section(self):
        write_file(self.root / "CHANGELOG.md", "# Changelog\n\n## [Unreleased]\n")
        code, out, err = run_script(["readiness"], self.root)
        self.assertEqual(code, 1, err)
        self.assertIn("CHANGELOG.md missing section [0.6.5]", out)

    def test_readiness_missing_release_notes(self):
        (self.root / "docs/release/v0.6.5/github-release.zh.md").unlink()
        code, out, err = run_script(["readiness"], self.root)
        self.assertEqual(code, 1, err)
        self.assertIn("docs/release/v0.6.5/github-release.zh.md", out)

    def test_checks_ok(self):
        mock = make_checks_mock(
            self.tmp.name,
            pr={"number": 191, "state": "OPEN", "headRefOid": HEAD_SHA, "headRefName": "x", "baseRefName": "main"},
            check_runs=[ok_check_run("build"), ok_check_run("release-readiness")],
            statuses=[],
        )
        code, out, err = run_script(
            ["checks", "--pr", "191", "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 0, err)
        self.assertIn("OK build status=completed conclusion=success", out)
        self.assertIn("OK release-readiness status=completed conclusion=success", out)
        self.assertIn("link=https://example.test/build/", out)
        self.assertIn("OK checks PR #191 failed=0 pending=0 missing=0", out)

    def test_checks_pending_exit_2(self):
        mock = make_checks_mock(
            self.tmp.name,
            pr={"number": 191, "state": "OPEN", "headRefOid": HEAD_SHA, "headRefName": "x", "baseRefName": "main"},
            check_runs=[
                ok_check_run("build"),
                {
                    "name": "release-readiness",
                    "status": "in_progress",
                    "conclusion": None,
                    "details_url": "https://example.test/release-readiness/",
                },
            ],
            statuses=[],
        )
        code, out, err = run_script(
            ["checks", "--pr", "191", "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 2, err)
        self.assertIn("PENDING release-readiness status=in_progress conclusion=-", out)
        self.assertIn("PENDING checks PR #191", out)

    def test_checks_status_context_pending_exit_2(self):
        mock = make_checks_mock(
            self.tmp.name,
            pr={"number": 191, "state": "OPEN", "headRefOid": HEAD_SHA, "headRefName": "x", "baseRefName": "main"},
            check_runs=[],
            statuses=[
                {"context": "build", "state": "pending", "target_url": "https://example.test/status"},
                {"context": "release-readiness", "state": "success", "target_url": "https://example.test/ok"},
            ],
        )
        code, out, err = run_script(
            ["checks", "--pr", "191", "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 2, err)
        self.assertIn("PENDING build status=pending conclusion=-", out)

    def test_checks_failed_exit_1(self):
        mock = make_checks_mock(
            self.tmp.name,
            pr={"number": 191, "state": "OPEN", "headRefOid": HEAD_SHA, "headRefName": "x", "baseRefName": "main"},
            check_runs=[
                {
                    "name": "build",
                    "status": "completed",
                    "conclusion": "failure",
                    "details_url": "https://example.test/build/",
                },
                ok_check_run("release-readiness"),
            ],
            statuses=[],
        )
        code, out, err = run_script(
            ["checks", "--pr", "191", "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 1, err)
        self.assertIn("FAIL build status=completed conclusion=failure", out)
        self.assertIn("FAIL checks PR #191 failed=1 pending=0 missing=0", out)

    def test_checks_missing_required_exit_1(self):
        mock = make_checks_mock(
            self.tmp.name,
            pr={"number": 191, "state": "MERGED", "headRefOid": HEAD_SHA, "headRefName": "x", "baseRefName": "main"},
            check_runs=[ok_check_run("build")],
            statuses=[],
        )
        code, out, err = run_script(
            ["checks", "--pr", "191", "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 1, err)
        self.assertIn("FAIL release-readiness status=missing conclusion=- link=-", out)

        code, out, err = run_script(
            [
                "checks",
                "--pr",
                "191",
                "--required",
                "build",
                "--repo",
                "test/sift",
                "--mock-dir",
                str(mock),
            ],
            self.root,
        )
        self.assertEqual(code, 0, err)
        self.assertIn("OK checks PR #191 failed=0 pending=0 missing=0", out)

    def test_checks_commit_mode(self):
        mock = make_checks_mock(
            self.tmp.name,
            check_runs=[ok_check_run("build"), ok_check_run("release-readiness")],
            statuses=[],
        )
        code, out, err = run_script(
            ["checks", "--commit", HEAD_SHA, "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 0, err)
        self.assertIn(f"COMMIT {HEAD_SHA[:12]}", out)
        self.assertIn("OK checks commit", out)

    def test_usage_error_exit_3(self):
        code, out, err = run_script(["checks"], self.root)
        self.assertEqual(code, 3, err)
        self.assertIn("ERROR usage", err)

    def test_release_tag_missing_exit_1(self):
        mock = make_mock(self.tmp.name, runs=[make_run(branch="v9.9.9")], include_checksums=False)
        code, out, err = run_script(
            ["release", "--tag", "v9.9.9", "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 1, err)
        self.assertIn("FAIL tag=v9.9.9 missing", out)

    def test_release_missing_exit_1(self):
        mock = make_mock(self.tmp.name, release=None, runs=[make_run()])
        code, out, err = run_script(
            ["release", "--tag", TAG, "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 1, err)
        self.assertIn(f"FAIL release={TAG} not found", out)
        self.assertIn("FAIL release v0.6.5: failed", out)

    def test_release_workflow_in_progress_and_no_release_exit_2(self):
        mock = make_mock(
            self.tmp.name,
            release=None,
            runs=[make_run(status="in_progress", conclusion=None)],
        )
        code, out, err = run_script(
            ["release", "--tag", TAG, "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 2, err)
        self.assertIn("PENDING release=v0.6.5 not found", out)
        self.assertIn("PENDING workflow=release.yml", out)

    def test_release_ok_exit_0(self):
        mock = make_mock(self.tmp.name, release=make_release(), runs=[make_run()])
        code, out, err = run_script(
            ["release", "--tag", TAG, "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 0, err)
        self.assertIn("OK release v0.6.5: ok", out)
        self.assertIn("OK assets=8/8", out)
        self.assertIn("entries=5 verified=5 unverified=0", out)
        self.assertIn("OK workflow=release.yml run=9001", out)

        code, out, err = run_script(
            ["release", "--tag", TAG, "--repo", "test/sift", "--mock-dir", str(mock), "--json"],
            self.root,
        )
        self.assertEqual(code, 0, err)
        payload = json.loads(out)
        self.assertTrue(payload["ok"])
        self.assertEqual(payload["checksums"]["verified"], 5)
        self.assertEqual(len(payload["assets"]["missing"]), 0)

    def test_release_asset_missing_exit_1(self):
        missing = f"Sift_{VERSION}_x64-setup.exe"
        mock = make_mock(
            self.tmp.name,
            release=make_release(omit_assets=[missing]),
            runs=[make_run()],
        )
        code, out, err = run_script(
            ["release", "--tag", TAG, "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 1, err)
        self.assertIn("FAIL assets=", out)
        self.assertIn(missing, out)
        self.assertIn(f"checksum SHA256SUMS-windows.txt references missing asset {missing}", out)

    def test_release_checksum_not_provided_exit_1(self):
        checksum = "SHA256SUMS-macos.txt"
        mock = make_mock(
            self.tmp.name,
            release=make_release(omit_assets=[checksum]),
            runs=[make_run()],
        )
        code, out, err = run_script(
            ["release", "--tag", TAG, "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 1, err)
        self.assertIn(f"not_provided={checksum}", out)
        self.assertIn(f"checksum files not provided: {checksum}", out)

    def test_release_checksum_mismatch_exit_1(self):
        target = f"Sift_{VERSION}_amd64.AppImage"
        bad_digest = "0" * 64
        mock = make_mock(
            self.tmp.name,
            release=make_release(asset_digest_overrides={target: bad_digest}),
            runs=[make_run()],
        )
        code, out, err = run_script(
            ["release", "--tag", TAG, "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 1, err)
        self.assertIn(f"checksum mismatch {target} in SHA256SUMS-linux.txt", out)
        self.assertIn(bad_digest, out)

    def test_release_workflow_failure_exit_1(self):
        mock = make_mock(
            self.tmp.name,
            release=make_release(),
            runs=[make_run(conclusion="failure")],
        )
        code, out, err = run_script(
            ["release", "--tag", TAG, "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 1, err)
        self.assertIn("FAIL workflow=release.yml run=9001", out)
        self.assertIn("conclusion=failure", out)

    def test_release_workflow_in_progress_exit_2(self):
        mock = make_mock(
            self.tmp.name,
            release=make_release(),
            runs=[make_run(status="in_progress", conclusion=None)],
        )
        code, out, err = run_script(
            ["release", "--tag", TAG, "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 2, err)
        self.assertIn("PENDING workflow=release.yml", out)
        self.assertIn("PENDING release v0.6.5: pending", out)

    def test_release_draft_and_allow_draft(self):
        mock = make_mock(
            self.tmp.name,
            release=make_release(draft=True),
            runs=[make_run()],
        )
        code, out, err = run_script(
            ["release", "--tag", TAG, "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 2, err)
        self.assertIn("PENDING release=v0.6.5 draft=true awaiting Publish", out)

        code, out, err = run_script(
            [
                "release",
                "--tag",
                TAG,
                "--allow-draft",
                "--repo",
                "test/sift",
                "--mock-dir",
                str(mock),
            ],
            self.root,
        )
        self.assertEqual(code, 0, err)
        self.assertIn("draft=true (draft allowed)", out)

    def test_release_notes_from_github_body(self):
        git = ["git", "-C", str(self.root), "-c", "user.name=Sift Test", "-c", "user.email=test@example.com"]
        subprocess.run([*git, "rm", "-r", "-q", "docs/release/v0.6.5"], check=True)
        subprocess.run([*git, "-c", "commit.gpgsign=false", "commit", "-q", "-m", "no docs"], check=True)
        subprocess.run(
            [*git, "-c", "tag.gpgsign=false", "tag", "-f", "-a", TAG, "-m", "retag without docs"],
            check=True,
            capture_output=True,
        )
        mock = make_mock(
            self.tmp.name,
            release=make_release(body="release notes in body"),
            runs=[make_run()],
        )
        code, out, err = run_script(
            ["release", "--tag", TAG, "--repo", "test/sift", "--mock-dir", str(mock)],
            self.root,
        )
        self.assertEqual(code, 0, err)
        self.assertIn("OK notes=github-body", out)

    def test_release_tag_commit_mismatch_exit_1(self):
        mock = make_mock(self.tmp.name, release=make_release(), runs=[make_run()])
        code, out, err = run_script(
            [
                "release",
                "--tag",
                TAG,
                "--commit",
                "deadbeef" * 5,
                "--repo",
                "test/sift",
                "--mock-dir",
                str(mock),
            ],
            self.root,
        )
        self.assertEqual(code, 1, err)
        self.assertIn("tag v0.6.5 points to", out)

    def test_json_output_is_single_compact_line(self):
        mock = make_checks_mock(
            self.tmp.name,
            pr={"number": 191, "state": "OPEN", "headRefOid": HEAD_SHA, "headRefName": "x", "baseRefName": "main"},
            check_runs=[ok_check_run("build"), ok_check_run("release-readiness")],
            statuses=[],
        )
        code, out, err = run_script(
            ["checks", "--pr", "191", "--repo", "test/sift", "--mock-dir", str(mock), "--json"],
            self.root,
        )
        self.assertEqual(code, 0, err)
        self.assertEqual(len(out.strip().splitlines()), 1)
        self.assertIn('"command":"checks"', out)
        json.loads(out)


if __name__ == "__main__":
    unittest.main()
