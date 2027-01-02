"""Run matched bench examples in a new scratch workspace. Arguments A B."""
import json, math, os, re, sqlite3, subprocess, sys, tempfile
from pathlib import Path

binaries = [Path(p).resolve() for p in sys.argv[1:]]
assert len(binaries) == 2
scratch = Path(tempfile.mkdtemp(prefix="scan-ab-")).resolve()
print(scratch, flush=True)
os.chdir(scratch)
root = scratch / "fixture"
parents=int(os.getenv("PARENTS","0"))
pressure = os.getenv("PRESSURE")=="1"
wide = os.getenv("WIDE") == "1"
if wide:
    for i in range(4501):
        d = root / str(i)
        d.mkdir(parents=True)
        (d / "f").write_bytes(b"x" * 128)
else:
    for i in range(24 if pressure else parents or 10):
        for j in range(50):
            d = root / str(i) / str(j)
            d.mkdir(parents=True)
            for k in range(1 if parents else 100):
                (d / str(k)).write_bytes(b"x" * 128)

expected_rows = 0
expected = {}
for path, children, files in os.walk(root, topdown=False):
    direct = sum((Path(path) / f).stat().st_blocks * 512 for f in files)
    expected[path] = (direct, direct + sum(expected[str(Path(path) / c)][1] for c in children))
    expected_rows += len(children) + len(files)

def run(n, slow):
    if slow in ("existing","changed"):
        for suffix in ("-wal","-shm"): Path("bench.db"+suffix).unlink(missing_ok=True)
        import shutil
        shutil.copyfile(f"seed{n}", "bench.db")
    for db in (("journal.db",) if slow in ("existing","changed") else ("bench.db", "journal.db")):
        for suffix in ("", "-wal", "-shm"):
            Path(db + suffix).unlink(missing_ok=True)
    env = dict(os.environ)
    if slow in ("existing","changed"):
        env["EXISTING"]="1"
    elif slow:
        env["SLOW"] = "1"
    if slow=="cancel":
        env["CANCEL"]="1"
    result = subprocess.run(["/usr/bin/time", "-l", binaries[n], "store"],
                            env=env, capture_output=True, text=True, check=True)
    out = result.stdout
    data = {"rss": int(re.search(r"(\d+)\s+maximum resident", result.stderr)[1])}
    data["queue_peak_B"]=int(re.search(r"peak=(\d+)",out)[1]) if n else None
    if slow=="cancel":
        data["backlog"]=int(re.search(r"backlog=(\d+)",out)[1])
        data["complete"]=int("complete=true" in out)
        data["cancel_us"]=float(re.search(r"cancel_us=([0-9.]+)",out)[1])
        return data
    for key in ("first", "returned", "done", "total", "engine_ms", "repeats", "listing_bytes"):
        _, v, unit = re.search(r"("+key+r")=([0-9.]+)(ms|µs|ns|s)?", out).groups()
        data[key] = float(v) * {"s": 1000, "µs": 0.001, "ns": 0.000001}.get(unit, 1)
    data["heal"] = data["total"] - data["done"]
    data["backlog_complete"] = int("finished_before_drain=true" in out)
    assert f"lists={len(expected)} rows={9002 if wide else (101*parents if parents else 50510)}" in out, out
    assert f"idx=Some({expected[str(root)][1]})" in out, out
    db = sqlite3.connect("bench.db")
    version = db.execute("pragma user_version").fetchone()[0]
    expected_version = int(os.getenv("SCHEMA_B", "6") if n else os.getenv("SCHEMA_A", "1"))
    assert version == expected_version, "build A and B with separate targets"
    edges = ("select n.path, coalesce(p.path, n.parent_path) from nodes n "
             "left join nodes p on p.id=n.parent_id" if version == 6
             else "select path,parent from nodes")
    paths = dict(db.execute(edges))
    assert paths == {p: str(Path(p).parent) for p in expected}
    sizes = dict(db.execute("select path,size from sizes"))
    for p, (_, total) in expected.items():
        assert sizes.get(p) == total, (p, sizes.get(p), total)
    if n:
        direct = dict(db.execute("select path,direct_files from sizes"))
        assert all(direct[p] == v[0] for p, v in expected.items())
    db.close()
    if env.get("BROWSE"):
        for phase in ("root","front","repeat","all"):
            for metric in ("ms","hits","rows"):
                key=f"{phase}_{metric}"
                data[key]=float(re.search(key+r"=([0-9.]+)",out)[1])
        assert data["all_rows"]==expected_rows
        data["index_plus_all"]=data["total"]+data["all_ms"]
    if 'trace=' in out:
        data['trace']=json.loads(re.search(r'trace=(.*)',out)[1])
    if n and 'sql=' in out:
        data['sql']=json.loads(re.search(r'sql=(.*)',out)[1])
    if not slow and not Path(f"seed{n}").exists():
        with sqlite3.connect("bench.db") as conn, sqlite3.connect(f"seed{n}") as seed:
            conn.backup(seed)
        conn.close()
        seed.close()
    return data

if os.getenv("EXISTING_ONLY"):
    run(0,False)
    run(1,False)
for slow in (["existing"] if os.getenv("EXISTING_ONLY") else [False] if os.getenv("EMPTY_ONLY")=="1" else [False,"existing","changed"] if parents else ["cancel"] if pressure else [True, "cancel"] if wide else [False, True, "cancel", "existing"]):
    if slow=="changed":
        # Grow one file per parent. Keep the original seed for every run.
        for i in range(parents):
            (root / str(i) / "0" / "0").write_bytes(b"y"*8192)
        expected.clear()
        for path,children,files in os.walk(root,topdown=False):
            direct=sum((Path(path)/f).stat().st_blocks*512 for f in files)
            expected[path]=(direct,direct+sum(expected[str(Path(path)/c)][1] for c in children))
    for suffix in ("-wal","-shm"):
        Path("bench.db"+suffix).unlink(missing_ok=True)
    runs = [[], []]
    for i in range(int(os.getenv("ROUNDS","20"))):
        for n in ((0,1) if i%2==0 else (1,0)):
            runs[n].append(run(n, slow))
    for n, rows in enumerate(runs):
        print("slow", slow, "B" if n else "A", flush=True)
        for key in rows[0]:
            if key in ("sql","trace") or rows[0][key] is None: continue
            a = sorted(row[key] for row in rows)
            print(key, *(round(a[math.ceil(p*len(a))-1], 5) for p in [.5, .95]))
    (scratch / f"slow-{slow}.json").write_text(json.dumps(runs))
