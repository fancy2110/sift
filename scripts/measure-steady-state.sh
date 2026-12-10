#!/usr/bin/env bash
# Item 138 (B3): steady-state memory verification for the scan pipeline.
#
# Drives the REAL engine + SQLite journal + FolderIndex spill against a real
# root (default ~/Library), samples the process RSS every second, and prints a
# per-phase verification table: scan peak, post-spill, and browse steady state.
# Also reports the journal disk footprint to verify completion reclamation.
#
# Usage:
#   scripts/measure-steady-state.sh [root] [scratch] [browse-seconds]
#   BROWSE_SECONDS=600 scripts/measure-steady-state.sh ~/Library /tmp/sift-ss
set -euo pipefail

ROOT="${1:-$HOME/Library}"
SCRATCH="${2:-/tmp/sift-steady-state}"
BROWSE="${3:-${BROWSE_SECONDS:-300}}"
MODE_FLAGS="${4:-}"   # e.g. "--spilled-scan" or "--serve"
WORKTREE="$(cd "$(dirname "$0")/.." && pwd)"
TARGET_DIR="${CARGO_TARGET_DIR:-$WORKTREE/target}"
BIN="$TARGET_DIR/release/examples/steady_state_bench"
LOG="$SCRATCH/run.log"
SAMPLES="$SCRATCH/samples.txt"
PHASES="$SCRATCH/phases.txt"

echo "root     : $ROOT"
echo "scratch  : $SCRATCH"
echo "browse   : ${BROWSE}s per phase"
[ -n "$MODE_FLAGS" ] && echo "mode     : $MODE_FLAGS"

if [ ! -x "$BIN" ]; then
  echo "building harness…"
  cargo build --release -p sift-store --example steady_state_bench
fi

case "$MODE_FLAGS" in
  *--spilled-scan*|*--serve*)
    # Reuse the existing spilled index at SCRATCH.
    mkdir -p "$SCRATCH"
    ;;
  *)
    rm -rf "$SCRATCH"
    mkdir -p "$SCRATCH"
    ;;
esac

# ---- run + sample ----------------------------------------------------------
"$BIN" $MODE_FLAGS "$ROOT" "$SCRATCH" --browse-seconds "$BROWSE" >"$LOG" 2>&1 &
PID=$!
: > "$SAMPLES"
while kill -0 "$PID" 2>/dev/null; do
  rss=$(ps -o rss= -p "$PID" 2>/dev/null | tr -d ' ')
  [ -n "$rss" ] && echo "$(python3 -c 'import time; print(int(time.time()*1000))') $rss" >>"$SAMPLES"
  sleep 1
done
set +e
wait "$PID"
RC=$?
set -e
if [ "$RC" -ne 0 ]; then
  echo "harness failed (rc=$RC):" >&2
  tail -20 "$LOG" >&2
  exit 1
fi

grep -oE '^PHASE [a-z-]+ [0-9]+' "$LOG" | awk '{print $2, $3}' >"$PHASES"

python3 - "$ROOT" "$SCRATCH" "$LOG" "$SAMPLES" "$PHASES" <<'PY'
import os, statistics, sys
root, scratch, log, samples, phases = sys.argv[1:6]

phase_list = []
with open(phases) as f:
    for line in f:
        parts = line.split()
        if len(parts) == 2:
            phase_list.append((parts[0], int(parts[1])))

samples_list = []
with open(samples) as f:
    for line in f:
        parts = line.split()
        if len(parts) == 2:
            samples_list.append((int(parts[0]), int(parts[1])))

end = int(os.path.getmtime(log) * 1000) if phase_list else None

print()
print("=== item 138 B3: steady-state RSS by phase ===")
print(f"{'phase':<18} {'median MiB':>10} {'samples':>8} {'window':>8}")
for i, (name, start) in enumerate(phase_list):
    nxt = phase_list[i + 1][1] if i + 1 < len(phase_list) else end
    vals = [rss for (epoch, rss) in samples_list if start <= epoch < nxt]
    window_s = (nxt - start) / 1000
    if not vals:
        print(f"{name:<18} {'no samples (too short)':>10} {0:>8} {window_s:>6.0f}s")
        continue
    med = statistics.median(vals) / 1024
    print(f"{name:<18} {med:>8.1f} MiB {len(vals):>8} {window_s:>6.0f}s")

print()
print("=== disk footprint ===")
for f in ("scan-journal.sqlite", "scan-journal.sqlite-wal",
          "scan-journal.sqlite-shm", "folder-index.sqlite",
          "tree.snapshot.gz"):
    p = os.path.join(scratch, f)
    if os.path.exists(p):
        size = os.path.getsize(p)
        print(f"{f:<28} {size/1024/1024:>8.1f} MiB")
total = sum(os.path.getsize(os.path.join(scratch, f)) for f in os.listdir(scratch)
            if os.path.isfile(os.path.join(scratch, f)))
print(f"{'scratch total':<28} {total/1024/1024:>8.1f} MiB")

print()
print("log tail:")
with open(log) as f:
    for line in f:
        if line.startswith(("scan outcome", "scan visits", "browse visits")):
            print("  " + line.rstrip())
PY
