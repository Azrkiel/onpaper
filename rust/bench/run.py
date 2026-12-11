"""Run the benchmark cases against the Rust or Python build with HTTP replayed from a fixture dir.
usage: run.py rust|rust-render|python REPLAY_DIR OUT.json BINARY
Environment: PAPERS_PY_DIR (checkout holding papers.py, default ../..), BENCH_DB_DIR (default: this dir)."""
import json, os, subprocess, sys, time
from cases import PAPERS, PAGES, REFS, CHECKS
impl, rdir, out = sys.argv[1], os.path.abspath(sys.argv[2]), sys.argv[3]
render = "none"
if impl == "rust-render":  # same build, with the hosted renderer replayed from captures
    impl, render = "rust", "firecrawl"
HERE = os.path.dirname(os.path.abspath(__file__))
binary = sys.argv[4] if len(sys.argv) > 4 else os.path.join(HERE, "..", "target", "release", "onpaper")
db = f"{os.environ.get('BENCH_DB_DIR', HERE)}/{impl}{'-render' if render != 'none' else ''}.sqlite"
for p in (db, db + "-wal", db + "-shm"):
    if os.path.exists(p): os.remove(p)
env = dict(os.environ, ONPAPER_REPLAY=rdir)
if render == "firecrawl": env["FIRECRAWL_API_KEY"] = "replay-only"
def base():
    if impl == "rust": return [binary, "--db", db]
    return [sys.executable, os.path.join(HERE, "py_replay.py"), os.environ.get("PAPERS_PY_DIR", os.path.join(HERE, "..", "..")), "--db", db]
def tree_rss(pid):
    kids, total = {pid}, 0
    for d in os.listdir("/proc"):
        if not d.isdigit(): continue
        try:
            st = open(f"/proc/{d}/stat").read().rsplit(")", 1)[1].split()
            if int(st[1]) in kids or int(d) == pid: kids.add(int(d))
        except OSError: pass
    for k in kids:
        try:
            for line in open(f"/proc/{k}/status"):
                if line.startswith("VmRSS:"): total += int(line.split()[1])
        except OSError: pass
    return total
def run(args):
    t = time.perf_counter()
    p = subprocess.Popen(base() + args, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    peak = 0; own = 0
    import threading
    res = {}
    th = threading.Thread(target=lambda: res.update(zip(("out", "err"), p.communicate())))
    th.start()
    while th.is_alive():
        peak = max(peak, tree_rss(p.pid))
        try:
            for line in open(f"/proc/{p.pid}/status"):
                if line.startswith("VmHWM:"): own = max(own, int(line.split()[1]))
        except OSError: pass
        time.sleep(0.005)
    th.join()
    return {"args": args, "code": p.returncode, "secs": round(time.perf_counter() - t, 3),
            "peak_tree_kib": peak, "peak_self_kib": own, "out": res.get("out", ""), "err": res.get("err", "")}
R = {"papers": {}, "pages": {}, "refs": {}, "checks": {}, "read": {}}
for cid, ref, *_ in PAPERS:
    R["papers"][cid] = run(["fetch", ref] + (["--render", render] if impl == "rust" else []))
for cid, url, _ in PAGES:
    R["pages"][cid] = run((["page", url, "--render", render] if impl == "rust" else ["fetch", url]))
for cid, text, _ in REFS:
    R["refs"][cid] = run((["refs", "--text", text] if impl == "rust" else ["search", text, "--limit", "5"]))
if impl == "rust":
    for cid, ref, _ in CHECKS:
        R["checks"][cid] = run(["check", ref])
R["baseline"] = run(["find", "x"])
json.dump(R, open(out, "w"), indent=1)
print("done", out)
