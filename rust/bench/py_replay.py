# Run papers.py with HTTP replayed from ONPAPER_REPLAY/index.json (same format as the Rust replay feature).
import json, os, sys
sys.path.insert(0, sys.argv.pop(1))
import papers
D = os.environ["ONPAPER_REPLAY"]
IDX = json.load(open(os.path.join(D, "index.json")))
def _get(self, url, school, limit):
    papers.check_url(url)
    e = IDX.get(url)
    if e is None:
        with open(os.path.join(D, "missing.txt"), "a") as f:
            f.write(url + "\n")
        raise papers.Miss("HTTP 599 (not captured)")
    if e.get("status", 200) >= 400:
        raise papers.Miss(f"HTTP {e['status']}")
    data = open(os.path.join(D, e["file"]), "rb").read()
    if len(data) > limit:
        raise papers.Miss("response exceeds size limit")
    return data, e.get("final", url), e.get("type", "")
papers.Client._get = _get
sys.argv[0] = "papers"
papers.run()
