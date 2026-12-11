"""Score a run.py result file. usage: score.py rust|python RESULT.json DB"""
import json, re, sqlite3, sys
from cases import PAPERS, PAGES, REFS, CHECKS
impl, res, dbp = sys.argv[1], json.load(open(sys.argv[2])), sys.argv[3]
db = sqlite3.connect(dbp)
norm = lambda s: re.sub(r"[^a-z0-9]+", " ", (s or "").lower()).strip()
def text_of(out):
    try: i = json.loads(out)["id"]
    except Exception: return None
    rows = db.execute("select text from passages where doc=? order by rowid", (i,)).fetchall()
    title = (db.execute("select title from docs where id=?", (i,)).fetchone() or [""])[0]
    return title + "\n" + "\n".join(r[0] for r in rows)
# a phrase from each paper's own abstract or opening, checked in the stored body
PHRASE = {"attention": "dominant sequence transduction", "resnet": "residual learning framework",
 "bert": "bidirectional encoder representations", "ioannidis": "vast majority of published research claims",
 "proximal": "not a laboratory construct", "alphafold": "casp14", "medrxiv": "santa clara",
 "mdpi": "psychological resilience", "cell": "tmprss2", "conesa": "rna seq",
 "science": "replications of 100", "openreview": "transformer", "wakefield": "lymphoid nodular hyperplasia",
 "surgisphere": "hydroxychloroquine"}
S = {"papers": {}, "pages": {}, "refs": {}, "checks": {}}
for cid, ref, title, doi in PAPERS:
    r = res["papers"][cid]; t = text_of(r["out"]) if r["code"] == 0 else None
    if t is None: v = "refused"
    else:
        stored_title, body = t.split("\n", 1)
        in_head = norm(title) in norm(body[:4000])
        titled = norm(title) in norm(stored_title) and norm(PHRASE[cid]) in norm(body)
        supp = re.search(r"supplementary (material|information|data|text)s? (for|to)\b", body[:600], re.I)
        ok = (in_head or titled) and len(body.split()) >= 1500 and not supp
        v = "right" if ok else "WRONG"
    S["papers"][cid] = v
for cid, url, fact in PAGES:
    r = res["pages"][cid]; t = text_of(r["out"]) if r["code"] == 0 else None
    S["pages"][cid] = "refused" if t is None else ("right" if norm(fact) in norm(t) else "WRONG")
def ids(s):
    s = (s or "").lower()
    return set(re.findall(r"10\.\d{4,9}/[^\s\"<>]+", s)) | set(re.findall(r"\d{4}\.\d{4,5}", s))
for cid, text, exp in REFS:
    r = res["refs"][cid]
    if impl == "rust":
        try: o = json.loads(r["out"])
        except Exception: o = {}
        got = ids(o.get("link", "") + " " + o.get("doi", "") + " " + o.get("arxiv", "")) if o.get("status") == "verified" else set()
        if o.get("status") == "verified" and not got: got = {"?"}
    else:
        try: hits = json.loads(r["out"])
        except Exception: hits = []
        got = ids(hits[0].get("doi", "") + " " + hits[0].get("arxiv", "")) if hits else set()
    if exp is None: v = "right" if not got else "WRONG"
    elif not got: v = "no answer"
    else: v = "right" if any(exp.lower() in g for g in got) else "WRONG"
    S["refs"][cid] = v
for cid, ref, exp in CHECKS:
    r = res.get("checks", {}).get(cid)
    if not r: S["checks"][cid] = "n/a"; continue
    try: o = json.loads(r["out"])
    except Exception: S["checks"][cid] = "error"; continue
    st = o.get("status", ""); pre = o.get("preprint", {}).get("is_preprint")
    ok = (exp == "preprint" and pre) or (exp != "preprint" and exp in st)
    S["checks"][cid] = "right" if ok else f"WRONG ({st})"
summ = {k: {x: sum(1 for v in d.values() if v.split()[0] == x) for x in ("right", "WRONG", "refused", "no")} for k, d in S.items()}
runs = [r for k in ("papers", "pages", "refs", "checks") for r in res.get(k, {}).values()]
perf = {"median_secs": sorted(r["secs"] for r in runs)[len(runs)//2], "max_tree_mib": round(max(r["peak_tree_kib"] for r in runs)/1024, 1),
        "median_tree_mib": round(sorted(r["peak_tree_kib"] for r in runs)[len(runs)//2]/1024, 1),
        "baseline_mib": round(res["baseline"]["peak_tree_kib"]/1024, 1), "total_secs": round(sum(r["secs"] for r in runs), 1)}
print(json.dumps({"detail": S, "summary": summ, "perf": perf}, indent=1))
