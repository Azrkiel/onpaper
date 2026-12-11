#!/usr/bin/env python3
"""Small research-paper search, retrieval and local full-text index."""

import argparse
import contextlib
import datetime
import hashlib
import http.cookiejar
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import unicodedata
import urllib.error
import urllib.request
from pathlib import Path
from urllib.parse import quote, unquote, urlencode, urljoin, urlsplit

from lxml import etree, html

EP = "https://www.ebi.ac.uk/europepmc/webservices/rest"
CROSSREF = "https://api.crossref.org/works"
MAX_BYTES = 40 * 1024 * 1024
DOI = re.compile(r"10\.\d{4,9}/[^\s<>\"]+", re.IGNORECASE)
ARXIV = re.compile(r"(?:\d{4}\.\d{4,5}|[a-z.-]+/\d{7})(?:v\d+)?$", re.IGNORECASE)


class Miss(Exception):
    """A source could not supply usable text."""


def clean(s):
    return " ".join(s.split())


def words(s):
    return re.findall(r"[^\W_]+", unicodedata.normalize("NFKC", s).casefold())


def title_matches(title, text):
    phrase = " ".join(words(title))
    return bool(phrase and f" {phrase} " in " " + " ".join(words(text)) + " ")


def check_url(url):
    u = urlsplit(url)
    if u.scheme != "https" or not u.hostname or u.username or u.password:
        raise Miss("expected an HTTPS URL without embedded credentials")
    return u


class Redirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        check_url(newurl)
        return super().redirect_request(req, fp, code, msg, headers, newurl)


class SchoolSession(urllib.request.BaseHandler):
    def __init__(self, jar, hosts):
        self.jar, self.hosts = jar, hosts

    def https_request(self, req):
        if check_url(req.full_url).hostname in self.hosts:
            self.jar.add_cookie_header(req)
        return req

    def https_response(self, req, response):
        if check_url(req.full_url).hostname in self.hosts:
            self.jar.extract_cookies(response, req)
        return response


class Client:
    def __init__(self, args):
        self.public = urllib.request.build_opener(Redirect())
        self.school = self.public
        self.notes = []
        if getattr(args, "cookies", None):
            if not args.cookie_host:
                raise Miss("--cookies requires at least one exact --cookie-host")
            if os.name == "posix" and Path(args.cookies).stat().st_mode & 0o077:
                raise Miss("set the cookie file to owner-only permissions (chmod 600)")
            jar = http.cookiejar.MozillaCookieJar(args.cookies)
            jar.load(ignore_discard=True)
            hosts = {h.lower() for h in args.cookie_host}
            self.school = urllib.request.build_opener(
                Redirect(), SchoolSession(jar, hosts)
            )

    def get(self, url, school=False, limit=MAX_BYTES):
        for attempt in range(2):
            try:
                return self._get(url, school, limit)
            except Miss as exc:
                if attempt or str(exc) not in {
                    "TimeoutError",
                    "HTTP 502",
                    "HTTP 503",
                    "HTTP 504",
                }:
                    raise

    def _get(self, url, school, limit):
        check_url(url)
        req = urllib.request.Request(
            url,
            headers={
                "User-Agent": "Papertrail/1.0 (research paper retrieval)",
                "Accept-Encoding": "identity",
            },
        )
        try:
            with (self.school if school else self.public).open(req, timeout=10) as r:
                data = r.read(limit + 1)
                if len(data) > limit:
                    raise Miss("response exceeds size limit")
                return data, r.geturl(), r.headers.get_content_type()
        except urllib.error.HTTPError as e:
            raise Miss(f"HTTP {e.code}") from None
        except (OSError, EOFError, ValueError) as e:
            raise Miss(type(e).__name__) from None

    def api(self, url):
        try:
            return json.loads(self.get(url, limit=4 * 1024 * 1024)[0])
        except (ValueError, Miss) as exc:
            self.note(url, str(exc))
            return {}

    def note(self, url, reason):
        self.notes.append(f"{urlsplit(url).hostname}: {reason}")


def search(c, query, limit):
    count = min(100, max(10, 2 * limit))
    data = c.api(
        CROSSREF + "?" + urlencode({"query.bibliographic": query, "rows": count})
    )
    results = []
    for item in data.get("message", {}).get("items", []):
        title = (item.get("title") or [""])[0]
        dates = item.get("issued", {}).get("date-parts") or [[]]
        if title and item.get("DOI"):
            results.append(
                {
                    "title": clean(title),
                    "doi": item["DOI"],
                    "year": next(iter(dates[0]), None),
                    "authors": [a.get("family", "") for a in item.get("author", [])],
                    "registry": "Crossref",
                }
            )
    # Use the best overlapping registry title to split a title-plus-author query.
    # DataCite indexes preprints that often have no Crossref record.
    qwords = words(query)
    expression = " ".join(qwords)
    for item in results[:4]:
        tw = words(item["title"])
        if len(tw) >= 3 and title_matches(item["title"], query):
            extra = [w for w in qwords if w not in tw]
            expression = 'titles.title:"' + " ".join(tw) + '"'
            if extra:
                expression += " AND " + " AND ".join(
                    (
                        "publicationYear:" + w
                        if w.isdigit() and len(w) == 4
                        else 'creators.name:"' + w + '"'
                    )
                    for w in extra
                )
            break
    data = c.api(
        "https://api.datacite.org/dois?"
        + urlencode({"query": expression, "page[size]": count})
    )
    for rec in data.get("data", []):
        item = rec.get("attributes", {})
        if item.get("titles") and item.get("doi"):
            results.append(
                {
                    "title": item["titles"][0]["title"],
                    "doi": item["doi"],
                    "year": item.get("publicationYear"),
                    "authors": [
                        a.get("familyName") or a.get("name", "")
                        for a in item.get("creators", [])
                    ],
                    "registry": "DataCite",
                }
            )
    if not results:
        data = c.api(
            EP
            + "/search?"
            + urlencode({"query": query, "pageSize": limit, "format": "json"})
        )
        for item in data.get("resultList", {}).get("result", []):
            if item.get("doi") and item.get("title"):
                results.append(
                    {
                        "title": item["title"],
                        "doi": item["doi"],
                        "year": item.get("pubYear"),
                        "authors": [item.get("authorString", "")],
                        "registry": "Europe PMC",
                    }
                )

    def rank(item):
        tw = set(words(item["title"]))
        aw = set(words(" ".join(item["authors"])))
        overlap = set(qwords) & (tw | aw | {str(item["year"])})
        year = str(item["year"])
        earliest = (
            -int(year)
            if len(tw) >= 3 and title_matches(item["title"], query) and year.isdigit()
            else -9999
        )
        return (
            len(overlap),
            len(set(qwords) & tw) / max(1, len(tw)),
            bool(aw),
            earliest,
        )

    seen = set()
    ranked = []
    for item in sorted(results, key=rank, reverse=True):
        if item["doi"].casefold() not in seen:
            seen.add(item["doi"].casefold())
            ranked.append(item)
    return ranked[:limit]


def xml_doc(data):
    root = etree.fromstring(
        data, etree.XMLParser(resolve_entities=False, no_network=True)
    )
    bodies = root.xpath("./body")
    if not bodies:
        raise Miss("no JATS article body")
    title = clean(
        " ".join(root.xpath("./front/article-meta/title-group/article-title//text()"))
    )
    doi = clean(
        " ".join(
            root.xpath('./front/article-meta/article-id[@pub-id-type="doi"]/text()')
        )
    )
    out = []
    for p in bodies[0].xpath(".//p"):
        sections = p.xpath("ancestor::sec[1]/title")
        label = clean("".join(sections[0].itertext())) if sections else "Body"
        txt = clean("".join(p.itertext()))
        if txt:
            out.append((label, txt))
    return title, doi, out


def pdf_doc(data):
    if not shutil.which("pdftotext"):
        raise Miss("PDF extraction needs Poppler pdftotext")
    with tempfile.TemporaryDirectory() as tmp:
        src, dst = Path(tmp) / "paper.pdf", Path(tmp) / "text"
        src.write_bytes(data)
        try:
            r = subprocess.run(
                ["pdftotext", "-enc", "UTF-8", str(src), str(dst)],
                check=False,
                timeout=35,
                capture_output=True,
            )
        except subprocess.TimeoutExpired:
            raise Miss("PDF extraction timed out") from None
        if r.returncode or not dst.exists() or dst.stat().st_size > MAX_BYTES:
            raise Miss("unreadable or oversized PDF text")
        pages = [
            (f"Page {n}", s.strip())
            for n, s in enumerate(dst.read_text().split("\f"), 1)
            if s.strip()
        ]
    if not pages:
        raise Miss("PDF has no extractable text")
    return "", "", pages


def html_doc(data, url):
    tree = html.fromstring(data, base_url=url)
    pdf = tree.xpath('//meta[@name="citation_pdf_url"]/@content')
    pdf += tree.xpath('//a[contains(@href,".pdf") or @type="application/pdf"]/@href')
    links = list(dict.fromkeys(urljoin(url, p) for p in pdf if p))[:4]
    title = clean(
        " ".join(
            tree.xpath('//meta[@name="citation_title"]/@content')
            or tree.xpath("(//h1)[1]//text()")
        )
    )
    doi = clean(" ".join(tree.xpath('//meta[@name="citation_doi"]/@content')))
    for el in tree.xpath(
        "//script|//style|//nav|//footer|//aside|//form|//header//button"
    ):
        el.drop_tree()
    roots = tree.xpath(
        '//article|//*[@id="article-body" or contains(concat(" ",normalize-space(@class)," "), " article-body ")]'
    )
    root = roots[0] if roots else tree
    label, out = "", []
    for el in root.iter("h1", "h2", "h3", "h4", "p"):
        txt = clean(el.text_content())
        if el.tag != "p":
            label = txt
        elif txt and label:
            out.append((label, txt))
    # A title and a long abstract also occur on paywalls. Require evidence of body sections.
    labels = {
        k
        for k, t in out
        if len(t) > 45
        and re.search(
            r"\b(introduction|background|methods?|materials|results?|discussion|conclusions?|experiments?|evaluation|implementation)\b",
            k,
            re.IGNORECASE,
        )
        and len(k) < 130
    }
    if len(labels) < 2:
        out = []
    return (title, doi, out), links


def checked(doc, title, doi):
    found_title, found_doi, body = doc
    if sum(len(t.split()) for _, t in body) < 180:
        raise Miss("insufficient body text (possible abstract, login, or scan)")
    if doi and found_doi and doi.casefold() != found_doi.casefold():
        raise Miss("document DOI mismatch")
    opening = " ".join(t for _, t in body)[:4500]
    if (
        doi
        and not title
        and not found_doi
        and doi.casefold() not in opening[:2200].casefold()
    ):
        raise Miss("could not confirm DOI in document")
    if (
        title
        and not (doi and found_doi and doi.casefold() == found_doi.casefold())
        and not (
            title_matches(title, found_title)
            or title_matches(title, opening)
            or (doi and doi.casefold() in opening[:2000].casefold())
        )
    ):
        raise Miss("document identity could not be confirmed")
    return body


def obtain(c, url, title, doi, school=False, renderer=None, depth=0):
    data, final, typ = c.get(url, school)
    if data[:5] == b"%PDF-":
        doc = pdf_doc(data)
    elif (
        typ in ("text/xml", "application/xml", "application/jats+xml")
        or data.lstrip().startswith(b"<?xml")
        and b"<article" in data[:3000]
    ):
        doc = xml_doc(data)
    else:
        doc, links = html_doc(data, final)
        title = title or doc[0]
        doi = doi or doc[1]
        try:
            return checked(doc, title, doi), final
        except Miss:
            pass
        if depth == 0:
            for link in links:
                try:
                    return obtain(c, link, title, doi, school, depth=1)
                except (Miss, etree.Error, ValueError) as e:
                    c.note(link, str(e))
        if renderer and not school and not depth:
            try:
                with tempfile.TemporaryDirectory() as tmp:
                    output = Path(tmp) / "page.html"
                    proc = subprocess.run(
                        [
                            renderer,
                            "fetch",
                            final,
                            "--timeout",
                            "15",
                            "--dump",
                            "html",
                            "--output",
                            str(output),
                        ],
                        check=False,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                        timeout=20,
                    )
                    if (
                        proc.returncode == 0
                        and output.is_file()
                        and output.stat().st_size <= MAX_BYTES
                    ):
                        doc, rendered_links = html_doc(output.read_bytes(), final)
                        for link in rendered_links:
                            if link not in links:
                                try:
                                    return obtain(c, link, title, doi, depth=1)
                                except (Miss, etree.Error, ValueError) as e:
                                    c.note(link, str(e))
            except (OSError, subprocess.TimeoutExpired) as exc:
                c.note(final, type(exc).__name__)
    return checked(doc, title, doi), final


def archive_candidates(c, base, doi, title):
    base = base.rstrip("/")
    origin = check_url(base).netloc
    records = []
    for query in dict.fromkeys(filter(None, (doi, title))):
        url = base + "/search?" + urlencode({"q": query})
        data, final, _ = c.get(url)
        tree = html.fromstring(data)
        for href in tree.xpath("//a[@href]/@href"):
            href = urljoin(final, href)
            parsed = urlsplit(href)
            if (
                parsed.netloc == origin
                and re.fullmatch(r"/md5/[0-9a-fA-F]{32}/?", parsed.path)
                and href not in records
            ):
                records.append(href)
        if records:
            break
    for record in records[:3]:
        try:
            data, final, _ = c.get(record)
            tree = html.fromstring(data)
            record_text = clean(" ".join(tree.itertext()))
            if not (
                title
                and title_matches(title, record_text)
                or doi
                and doi.casefold() in record_text.casefold()
            ):
                continue
            for a in tree.xpath("//a[@href]"):
                target = urljoin(final, a.get("href"))
                label = clean(a.text_content()).lower()
                if urlsplit(target).scheme != "https":
                    continue
                if (
                    ".pdf" in urlsplit(target).path.lower()
                    or "download" in label
                    or "partner server" in label
                ):
                    yield "Anna's Archive", target, False
            c.note(
                record,
                "matched archive record; if automatic retrieval fails, open " + record,
            )
        except (Miss, etree.Error, ValueError) as e:
            c.note(record, str(e))


def candidates(c, a, doi, title, direct):
    if a.library_proxy:
        if "{url}" not in a.library_proxy:
            raise Miss("library proxy template must contain {url}")
        yield "Library", a.library_proxy.replace("{url}", quote(direct, safe="")), True
    yield "Direct", direct, bool(a.cookies)
    if doi:
        data = c.api(
            EP + "/search?" + urlencode({"query": f'DOI:"{doi}"', "format": "json"})
        )
        for rec in data.get("resultList", {}).get("result", []):
            if rec.get("doi", "").casefold() == doi.casefold() and rec.get("pmcid"):
                yield "Europe PMC", f"{EP}/{rec['pmcid']}/fullTextXML", False
        if a.email:
            data = c.api(
                "https://api.unpaywall.org/v2/"
                + quote(doi, safe="/")
                + "?"
                + urlencode({"email": a.email})
            )
            for loc in (data.get("oa_locations") or [])[:8]:
                for key in ("url_for_pdf", "url_for_landing_page"):
                    if loc.get(key):
                        yield "Unpaywall", loc[key], False
        data = c.api(
            "https://api.openalex.org/works/https://doi.org/" + quote(doi, safe="/")
        )
        for loc in (data.get("locations") or [])[:12]:
            if loc.get("is_oa") and loc.get("pdf_url"):
                yield "OpenAlex", loc["pdf_url"], False
    if a.anna_base and (title or doi):
        yield from archive_candidates(c, a.anna_base, doi, title)


def database(path):
    path = Path(path).expanduser()
    path.parent.mkdir(parents=True, exist_ok=True)
    db = sqlite3.connect(path, timeout=15)
    db.executescript("""
    CREATE TABLE IF NOT EXISTS docs(id INTEGER PRIMARY KEY, ident TEXT, title TEXT, source TEXT, fetched TEXT, digest TEXT, UNIQUE(ident,digest));
    CREATE VIRTUAL TABLE IF NOT EXISTS passages USING fts5(doc UNINDEXED, location UNINDEXED, text);
    """)
    return db


def store(db, ident, title, source, body):
    now = datetime.datetime.now(datetime.UTC).isoformat(timespec="seconds")
    digest = hashlib.sha256(json.dumps(body, ensure_ascii=False).encode()).hexdigest()
    with db:
        db.execute("BEGIN IMMEDIATE")
        row = db.execute(
            "SELECT id FROM docs WHERE ident=? AND digest=?", (ident, digest)
        ).fetchone()
        if row:
            db.execute(
                "UPDATE docs SET fetched=?,source=? WHERE id=?", (now, source, row[0])
            )
            return row[0]
        cur = db.execute(
            "INSERT INTO docs(ident,title,source,fetched,digest) VALUES(?,?,?,?,?)",
            (ident, title, source, now, digest),
        )
        db.executemany(
            "INSERT INTO passages(doc,location,text) VALUES(?,?,?)",
            ((cur.lastrowid, k, t) for k, t in body),
        )
        return cur.lastrowid


def fetch(c, a):
    ref = a.ref.strip()
    doi, title = "", a.title or ""
    if ref.lower().startswith(("https://doi.org/", "http://doi.org/")):
        ref = unquote(urlsplit(ref).path.lstrip("/"))
    ar = ref.removeprefix("arXiv:")
    if ref.startswith(("https://arxiv.org/abs/", "https://arxiv.org/pdf/")):
        ar = urlsplit(ref).path.split("/", 2)[-1].removesuffix(".pdf")
    if DOI.fullmatch(ref):
        doi = ref.lower()
        direct = "https://doi.org/" + quote(doi, safe="/():")
        if doi.startswith("10.48550/arxiv.") and ARXIV.fullmatch(
            doi.split("arxiv.", 1)[1]
        ):
            direct = "https://arxiv.org/pdf/" + doi.split("arxiv.", 1)[1]
            meta = c.api("https://api.datacite.org/dois/" + quote(doi, safe="/"))
            titles = meta.get("data", {}).get("attributes", {}).get("titles", [])
            title = title or (titles[0]["title"] if titles else "")
        else:
            meta = c.api(CROSSREF + "/" + quote(doi, safe="/"))
            title = title or (meta.get("message", {}).get("title") or [""])[0]
    elif ARXIV.fullmatch(ar):
        direct = "https://arxiv.org/pdf/" + ar
        if not title:
            try:
                atom = c.get(
                    "https://export.arxiv.org/api/query?" + urlencode({"id_list": ar}),
                    limit=1024 * 1024,
                )[0]
                title = clean(
                    " ".join(
                        etree.fromstring(
                            atom,
                            etree.XMLParser(resolve_entities=False, no_network=True),
                        ).xpath(
                            '/*[local-name()="feed"]/*[local-name()="entry"]/*[local-name()="title"]/text()'
                        )
                    )
                )
            except (Miss, etree.Error) as e:
                c.note(direct, "title lookup: " + str(e))
    elif ref.startswith("https://"):
        direct = ref
    else:
        raise Miss("use a DOI, arXiv ID or HTTPS URL; use search for titles")
    ident = doi or (
        direct
        if not urlsplit(direct).query
        else urlsplit(direct)._replace(query="", fragment="").geturl()
        + "#"
        + hashlib.sha256(direct.encode()).hexdigest()[:16]
    )
    if a.local_pdf:
        path = Path(a.local_pdf)
        if path.stat().st_size > MAX_BYTES:
            raise Miss("local PDF exceeds size limit")
        if not title and not doi:
            raise Miss("--local-pdf requires a DOI or --title for identity matching")
        data = path.read_bytes()
        if not data.startswith(b"%PDF-"):
            raise Miss("local file has no PDF signature")
        body = checked(pdf_doc(data), title, doi)
        cite = (
            "https://doi.org/" + doi
            if doi
            else urlsplit(direct)._replace(query="", fragment="").geturl()
        )
        docid = store(a.db, ident, title or ident, cite, body)
        print(
            json.dumps(
                {
                    "id": docid,
                    "title": title or ident,
                    "citation": cite,
                    "source": "Local PDF",
                    "passages": len(body),
                }
            )
        )
        return
    seen = set()
    for source, url, school in candidates(c, a, doi, title, direct):
        if (url, school) in seen:
            continue
        seen.add((url, school))
        try:
            body, final = obtain(c, url, title, doi, school, a.obscura)
            # A signed URL or proxy ticket should never become a permanent citation.
            canonical = (
                "https://doi.org/" + doi
                if doi
                else direct
                if school or urlsplit(final).query
                else final
            )
            canonical = urlsplit(canonical)._replace(query="", fragment="").geturl()
            docid = store(a.db, ident, title or ident, canonical, body)
            print(
                json.dumps(
                    {
                        "id": docid,
                        "title": title or ident,
                        "source": source,
                        "citation": canonical,
                        "words": sum(len(t.split()) for _, t in body),
                        "passages": len(body),
                    },
                    ensure_ascii=False,
                )
            )
            return
        except (Miss, etree.Error, ValueError) as e:
            c.note(url, str(e))
    raise Miss("no verified body text retrieved")


def run():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument(
        "--db",
        default="papers.sqlite",
        help="local knowledge base (default ./papers.sqlite)",
    )
    sub = p.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("search")
    s.add_argument("query")
    s.add_argument("--limit", type=int, default=5)
    f = sub.add_parser("fetch")
    f.add_argument("ref")
    f.add_argument("--title", help="expected paper title")
    f.add_argument("--cookies", help="local Netscape-format school session file")
    f.add_argument(
        "--cookie-host",
        action="append",
        default=[],
        help="exact HTTPS host permitted to receive matching cookies",
    )
    f.add_argument(
        "--library-proxy",
        default=os.getenv("PAPER_LIBRARY_PROXY"),
        help="EZproxy URL template containing {url}",
    )
    f.add_argument(
        "--local-pdf", help="index a paper already downloaded through library SSO"
    )
    f.add_argument(
        "--email",
        default=os.getenv("UNPAYWALL_EMAIL"),
        help="contact email for Unpaywall lookup",
    )
    f.add_argument(
        "--anna-base",
        default=os.getenv("ANNA_BASE"),
        help="Anna's Archive HTTPS site origin",
    )
    f.add_argument(
        "--obscura", default=shutil.which("obscura"), help="optional Obscura executable"
    )
    k = sub.add_parser("find")
    k.add_argument("query")
    k.add_argument("--limit", type=int, default=5)
    show = sub.add_parser("read")
    show.add_argument("id", type=int)
    a = p.parse_args()
    if hasattr(a, "limit") and not 1 <= a.limit <= 100:
        p.error("limit must be 1 to 100")
    os.umask(0o077)
    c = Client(a)
    if a.cmd == "search":
        recs = search(c, a.query, a.limit)
        print(json.dumps(recs, indent=2, ensure_ascii=False))
        if c.notes:
            print("\n".join(c.notes), file=sys.stderr)
        return int(not recs)
    with contextlib.closing(database(a.db)) as db:
        a.db = db
        if a.cmd == "fetch":
            try:
                fetch(c, a)
            finally:
                if c.notes:
                    print("\n".join(c.notes), file=sys.stderr)
        elif a.cmd == "find":
            terms = words(a.query)
            if not terms:
                raise Miss("enter one or more search terms")
            q = " AND ".join('"' + w + '"' for w in terms)
            rows = db.execute(
                """SELECT docs.id,title,source,fetched,location,snippet(passages,2,'[',']',' … ',36)
            FROM passages JOIN docs ON docs.id=passages.doc WHERE passages MATCH ?
            ORDER BY bm25(passages),fetched DESC LIMIT ?""",
                (q, a.limit),
            )
            print(
                json.dumps(
                    [
                        dict(
                            zip(
                                (
                                    "id",
                                    "title",
                                    "citation",
                                    "fetched",
                                    "location",
                                    "passage",
                                ),
                                r,
                            )
                        )
                        for r in rows
                    ],
                    indent=2,
                    ensure_ascii=False,
                )
            )
        else:
            row = db.execute(
                "SELECT title,source,fetched FROM docs WHERE id=?", (a.id,)
            ).fetchone()
            if not row:
                raise Miss("unknown document id")
            print("# " + row[0], row[1], row[2], sep="\n\n")
            for loc, txt in db.execute(
                "SELECT location,text FROM passages WHERE doc=? ORDER BY rowid", (a.id,)
            ):
                print("\n## " + loc + "\n\n" + txt)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(run())
    except (
        Miss,
        OSError,
        ValueError,
        sqlite3.Error,
        http.cookiejar.LoadError,
        etree.Error,
    ) as exc:
        sys.exit("papers: " + str(exc))
