import http.cookiejar
import tempfile
import unittest
import urllib.request
from pathlib import Path

from papers import (
    Miss,
    Redirect,
    SchoolSession,
    archive_candidates,
    checked,
    database,
    html_doc,
    obtain,
    store,
    xml_doc,
)

TITLE = "Water quality in alpine lakes"
DOI = "10.1234/test"
TEXT = "Freshwater samples were collected and compared across sites. " * 30
JATS = f'<article><front><article-meta><article-id pub-id-type="doi">{DOI}</article-id><title-group><article-title>{TITLE}</article-title></title-group></article-meta></front><body><sec><title>Methods</title><p>{TEXT}</p></sec></body></article>'.encode()


class Pages:
    def __init__(self, pages):
        self.pages = pages
        self.notes = []

    def get(self, url, school=False):
        data, typ = self.pages[url]
        return data, url, typ

    def note(self, url, msg):
        self.notes.append(msg)


class PaperTests(unittest.TestCase):
    def test_abstract_is_not_full_text(self):
        markup = f"<article><h1>{TITLE}</h1><h2>Abstract</h2><p>{TEXT}</p><form><p>Sign in</p></form></article>"
        doc, _ = html_doc(markup, "https://example.org/paper")
        with self.assertRaises(Miss):
            checked(doc, TITLE, "")

    def test_html_sections(self):
        markup = f"<article><h1>{TITLE}</h1><h2>Methods</h2><p>{TEXT}</p><h2>Results</h2><p>{TEXT}</p></article>"
        doc, _ = html_doc(markup, "https://example.org/paper")
        self.assertEqual(
            [k for k, t in checked(doc, TITLE, "")], ["Methods", "Results"]
        )

    def test_wrong_paper(self):
        with self.assertRaisesRegex(Miss, "DOI mismatch"):
            checked(xml_doc(JATS), TITLE, "10.1234/other")
        with self.assertRaisesRegex(Miss, "identity"):
            checked(("", "", [("Page 1", TEXT)]), TITLE, "")

    def test_cookie_redirect_scope(self):
        jar = http.cookiejar.CookieJar()
        jar.set_cookie(
            http.cookiejar.Cookie(
                0,
                "session",
                "test",
                None,
                False,
                ".example.edu",
                True,
                True,
                "/",
                True,
                True,
                None,
                True,
                None,
                None,
                {},
            )
        )
        handler = SchoolSession(jar, {"lib.example.edu"})
        req = urllib.request.Request("https://lib.example.edu/paper")
        handler.https_request(req)
        self.assertEqual(req.get_header("Cookie"), "session=test")
        redirected = Redirect().redirect_request(
            req, None, 302, "Found", {}, "https://other.example.edu/item"
        )
        handler.https_request(redirected)
        self.assertIsNone(redirected.get_header("Cookie"))
        with self.assertRaises(Miss):
            Redirect().redirect_request(
                req, None, 302, "Found", {}, "http://lib.example.edu/item"
            )

    def test_archive_fixture(self):
        base = "https://archive.example"
        record = base + "/md5/" + "a" * 32
        pdf = "https://repo.example/full.pdf"
        pages = Pages(
            {
                base + "/search?q=10.1234%2Ftest": (
                    f'<a href="{record}">paper</a>'.encode(),
                    "text/html",
                ),
                record: (
                    f'<p>{TITLE}</p><a href="{pdf}">Download</a>'.encode(),
                    "text/html",
                ),
                pdf: (JATS, "application/xml"),
            }
        )
        name, url, school = next(archive_candidates(pages, base, DOI, TITLE))
        self.assertEqual(name, "Anna's Archive")
        self.assertFalse(school)
        result, final = obtain(pages, url, TITLE, DOI)
        self.assertEqual(final, pdf)
        self.assertEqual(result[0][0], "Methods")

    def test_index_versions_and_idempotence(self):
        with tempfile.TemporaryDirectory() as tmp:
            db = database(Path(tmp) / "db")
            try:
                data = [("Page 1", TEXT)]
                first = store(db, DOI, TITLE, "https://doi.org/" + DOI, data)
                self.assertEqual(
                    first, store(db, DOI, TITLE, "https://doi.org/" + DOI, data)
                )
                second = store(
                    db,
                    DOI,
                    TITLE,
                    "https://doi.org/" + DOI,
                    data + [("Page 2", "Further observations")],
                )
                self.assertNotEqual(first, second)
                self.assertEqual(
                    db.execute(
                        "SELECT count(*) FROM passages WHERE passages MATCH 'observations'"
                    ).fetchone()[0],
                    1,
                )
            finally:
                db.close()


if __name__ == "__main__":
    unittest.main()
