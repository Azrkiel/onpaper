"""Add Firecrawl job results (rawBase64) to the replay index. usage: importfc.py RESULT.json [...] (replay dir from ONPAPER_REPLAY)"""
import base64, hashlib, json, os, sys
D = os.environ["ONPAPER_REPLAY"]
idx = json.load(open(f"{D}/index.json"))
n = bad = 0
for path in sys.argv[1:]:
    d = json.load(open(path))
    if "rows" in d:  # job export format
        by = {r["op_id"]: r for r in d["rows"]}
        pairs = []
        for o in d["ops"]:
            r = by.get(o["id"])
            x = None
            if r and r.get("content"):
                try: x = json.loads(r["content"])
                except ValueError: x = None
            if x is not None:
                x.setdefault("metadata", {})
                x["metadata"]["sourceURL"] = o["input"]["url"]
            pairs.append((o, x))
    else:
        rows = d.get("data") or []
        pairs = list(zip(d.get("ops") or [{}] * len(rows), rows))
    for o, x in pairs:
        if not x or "metadata" not in x:
            bad += 1; continue
        m = x["metadata"]; src = m.get("sourceURL") or m.get("url")
        if (o.get("tag") or "").startswith("rend"):  # rendered pages, for --render firecrawl replay
            src = "render:" + src
        raw = base64.b64decode(x.get("rawBase64") or "") if x.get("rawBase64") else (x.get("rawHtml") or "").encode()
        st = int(m.get("statusCode") or 200)
        name = hashlib.sha1(src.encode()).hexdigest()[:16]
        open(f"{D}/{name}", "wb").write(raw)
        ct = (m.get("contentType") or "").split(";")[0].strip()
        idx[src] = {"file": name, "type": ct, "final": m.get("url") or src, "status": st}
        n += 1
json.dump(idx, open(f"{D}/index.json", "w"), indent=0)
print("imported", n, "skipped", bad, "index", len(idx))
