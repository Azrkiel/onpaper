"""Small, public known-answer benchmark. Run --firecrawl explicitly for paid API calls."""

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import unicodedata
import urllib.request
from pathlib import Path

from papers import Redirect

CASES = [
    (
        "Attention Is All You Need",
        "https://arxiv.org/pdf/1706.03762",
        "scaled dot-product attention",
    ),
    (
        "Why Most Published Research Findings Are False",
        "https://doi.org/10.1371/journal.pmed.0020124",
        "positive predictive value",
    ),
    (
        "BERT: Pre-training of Deep Bidirectional Transformers for Language Understanding",
        "https://arxiv.org/pdf/1810.04805",
        "next sentence prediction",
    ),
    (
        "Deep Residual Learning for Image Recognition",
        "https://arxiv.org/pdf/1512.03385",
        "residual learning framework",
    ),
]


def norm(s):
    return " ".join(re.findall(r"[^\W_]+", unicodedata.normalize("NFKC", s).casefold()))


def local(tmp, url, title):
    cmd = [
        sys.executable,
        str(Path(__file__).with_name("papers.py")),
        "--db",
        str(Path(tmp) / "test.sqlite"),
    ]
    r = subprocess.run(
        cmd + ["fetch", url, "--title", title],
        check=False,
        capture_output=True,
        text=True,
        timeout=145,
    )
    if r.returncode:
        raise RuntimeError(r.stderr.strip().splitlines()[-1])
    ident = json.loads(r.stdout)["id"]
    result = subprocess.run(
        cmd + ["read", str(ident)], capture_output=True, text=True, check=True
    )
    return result.stdout.split("\n## ", 1)[-1]


def cloud(url, key):
    req = urllib.request.Request(
        "https://api.firecrawl.dev/v2/scrape",
        data=json.dumps({"url": url, "formats": ["markdown"]}).encode(),
        headers={"Content-Type": "application/json"},
    )
    req.add_unredirected_header("Authorization", "Bearer " + key)
    with urllib.request.build_opener(Redirect()).open(req, timeout=100) as r:
        data = json.load(r)
    return data["data"]["markdown"]


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument(
        "--firecrawl",
        action="store_true",
        help="also send four public URLs to Firecrawl Cloud; uses API credits",
    )
    a = p.parse_args()
    key = os.getenv("FIRECRAWL_API_KEY")
    if a.firecrawl and not key:
        p.error("--firecrawl requires FIRECRAWL_API_KEY")
    with tempfile.TemporaryDirectory() as tmp:
        for title, url, phrase in CASES:
            for name in ["local", "firecrawl"] if a.firecrawl else ["local"]:
                start = time.monotonic()
                try:
                    text = (
                        local(tmp, url, title) if name == "local" else cloud(url, key)
                    )
                    ok = norm(phrase) in norm(text)
                    result = {"phrase_found": ok, "words": len(text.split())}
                except (
                    OSError,
                    ValueError,
                    KeyError,
                    RuntimeError,
                    subprocess.SubprocessError,
                ) as e:
                    result = {"phrase_found": False, "error": str(e)}
                print(
                    json.dumps(
                        {
                            "engine": name,
                            "url": url,
                            "expected": phrase,
                            "seconds": round(time.monotonic() - start, 2),
                            **result,
                        }
                    ),
                    flush=True,
                )


if __name__ == "__main__":
    main()
