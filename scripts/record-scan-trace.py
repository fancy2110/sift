"""Run the Sift Tauri commands without a native window or the user's Store.

Run from the repository root after pnpm build and cargo test --workspace --locked.
The locked Tauri alpha's optional mock_context omits an AppConfig field. Work
only in a disposable copy, including for that test-only default and lockfile.
"""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile


def output(*cmd):
    return subprocess.check_output(cmd, text=True)


target = Path("target").resolve()
target.mkdir(exist_ok=True)
host = output("rustc", "-vV").split("host: ")[1].splitlines()[0]
packages = json.loads(output("cargo", "metadata", "--locked", "--offline",
                             "--format-version", "1", "--filter-platform", host))["packages"]
tauri = next(Path(p["manifest_path"]).parent for p in packages if p["name"] == "tauri")
with tempfile.TemporaryDirectory(dir=target) as tmp:
    stage = Path(tmp)
    for name in ("Cargo.lock", "Cargo.toml"):
        shutil.copy(name, stage)
    for name in ("crates", "src-tauri", "src/lib/locales", "dist"):
        shutil.copytree(name, stage / name, ignore=shutil.ignore_patterns("target", "gen"))
    shutil.copytree(tauri, stage / "tauri")
    mock = stage / "tauri/src/test/mod.rs"
    if "app_directories_override:" not in mock.read_text():
        mock.write_text(mock.read_text().replace("app: AppConfig {",
                        "app: AppConfig { app_directories_override: Default::default(),"))
    with (stage / "Cargo.toml").open("a") as manifest:
        manifest.write('\n[patch.crates-io]\ntauri = { path = "tauri" }\n')
    app = stage / "src-tauri"
    with (app / "Cargo.toml").open("a") as manifest:
        manifest.write('\n[dev-dependencies]\ntauri = { version = "=3.0.0-alpha.2", features = ["test"] }\n')
    shutil.copy("scripts/scan-trace.rs", app / "src/trace.rs")
    # Measure the pump's own serialization and Rust listener dispatch in the
    # staged build. MockRuntime doesn't include native WKWebView evaluation.
    pump = app / "src/scanner.rs"
    before = 'let result = app.emit(\n            "scan://batch",'
    after = 'if let Err(err) = result {\n            eprintln!("scan batch emit failed:'
    source = pump.read_text()
    assert source.count(before) == source.count(after) == 1
    pump.write_text(source.replace(before, 'let probe = Instant::now();\n        ' + before)
                    .replace(after, 'eprintln!("batch_emit_us={}", probe.elapsed().as_micros());\n        ' + after))
    with pump.open("a") as scanner:
        scanner.write('\n#[cfg(test)]\n#[path = "trace.rs"]\nmod trace;\n')
    subprocess.run(["cargo", "test", "--offline", "--profile", "bench-fast", "-p", "sift",
                    "--lib", "record_scan_trace", "--", "--ignored", "--nocapture"],
                   cwd=stage, env={**os.environ, "CARGO_TARGET_DIR": str(target)}, check=True)
    shutil.copy(stage / "target/scan-trace.json", target)
