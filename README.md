# Papertrail

A local CLI for finding research papers, retrieving their text, and searching a personal SQLite index. Results include a source URL, retrieval time, and a PDF page or article section. It works without a hosted scraping service. Obscura is optional for public pages that need JavaScript.

## Quick start

Use Python 3.11 or newer with SQLite FTS5, and install the Poppler command-line tools for PDF support. On Debian or Ubuntu the package is `poppler-utils`. On macOS it is `poppler` in Homebrew. Check with `pdftotext -v`.

From the extracted folder:

```sh
python3 -m venv .venv
. .venv/bin/activate
python -m pip install -r requirements.txt
python papers.py search "Attention Is All You Need Vaswani" --limit 3
python papers.py fetch 10.48550/arxiv.1706.03762
python papers.py find "multi-head attention"
python papers.py read 1
```

The default database is `papers.sqlite` in the current directory. Use `python papers.py --db /path/to/library.sqlite find "your terms"` to select another database. Run `read` with the ID returned by `fetch`. Re-fetching identical content updates its retrieval date. Changed content receives a new ID, and searches include earlier versions. Papers are kept locally, including any licensed full text you choose to index.

## Using your school access

Sign in to the library in your usual browser, including MFA. The simplest option for any provider is to download the PDF in that session and index it locally:

```sh
python papers.py fetch 'YOUR_DOI' --local-pdf '/path/to/downloaded-paper.pdf'
```

For automatic retrieval through EZproxy, set the URL template provided by your library. Replace the example hostname and use the parameter format your library actually uses. Export only the relevant library session cookies to a local Netscape-format file using a tool you trust. Keep the file on your own computer. Use one exact hostname per `--cookie-host` option.

```sh
chmod 600 /private/path/library-cookies.txt
export PAPER_LIBRARY_PROXY='https://ezproxy.example.edu/login?url={url}'
python papers.py fetch 'YOUR_DOI' \
  --cookies /private/path/library-cookies.txt \
  --cookie-host ezproxy.example.edu \
  --cookie-host journals-publisher-com.ezproxy.example.edu
```

The cookie jar applies normal cookie domain, path, secure, and expiry rules in addition to the exact hostname list. Redirects are checked again. School cookies are used only on the school or direct publisher retrieval path. Public repository, archive, and optional Obscura requests use separate clients. For direct publisher sessions, omit the proxy template and specify the publisher hostname. Browser-bound SSO, CAPTCHA, and interactive MFA can require the local PDF route.

## Where it looks

- Search combines Crossref and DataCite bibliographic records, with Europe PMC if both return no results. Results show authors, year, registry, and DOI. The ranking uses title and author overlap. Check the record when similarly titled papers or multiple editions exist.
- Fetch accepts a DOI, arXiv ID, or HTTPS URL. Supply `--title "Expected paper title"` for a direct URL when identity matters. A generic URL alone cannot establish which paper the caller meant.
- Retrieval tries a configured library proxy, then the direct source. For DOIs it also tries Europe PMC full text, Unpaywall if `UNPAYWALL_EMAIL` is set, and public PDF locations reported by OpenAlex. An API outage or empty result on one route can fall through to another.
- Set `ANNA_BASE` to the HTTPS origin of the Anna’s Archive mirror you use to enable the final fallback. It searches by DOI or title, checks matching catalog records, and tries linked downloads. A matching record with an interactive download can be opened manually and imported via `--local-pdf`. Mirror availability and download flows vary. School credentials are never required for this connector.
- If the Obscura executable is on PATH, Papertrail can render a public HTML page after direct parsing and linked PDFs fail. You can also pass `--obscura /path/to/obscura`. It starts on demand and exits after that page.
- PDFs retain physical page numbers, JATS XML retains section names, and HTML needs substantial text under recognizable body headings. PDF identity checks use the expected title or DOI when available. Image-only scans need OCR elsewhere. Equation layout, figures, and complex tables can be lost. Full-text detection is heuristic, especially for unusually short papers and structured abstracts.

## What was verified

The included benchmark retrieved four live papers and found a predetermined phrase in each. The phrases were “scaled dot-product attention,” “positive predictive value,” “next sentence prediction,” and “residual learning framework.” This checks end-to-end text retrieval on a small public sample. It does not measure corpus-wide recall, citation correctness, or table fidelity. Two direct single-paper fetches reported about 26 MiB peak process RSS on the Linux test host. This is the kernel-reported peak for an individual process in the command, not simultaneous memory summed across a process tree. Large PDFs and Obscura-rendered pages can use more.

```sh
python -m unittest -v test_papers
python benchmark.py
```

To compare the same URLs against Firecrawl Cloud, set `FIRECRAWL_API_KEY` locally and run `python benchmark.py --firecrawl`. That sends the four public test URLs to Firecrawl and can consume credits. The side-by-side comparison was not run in development. Unit tests cover cookie scoping across redirects, an abstract-only HTML page, wrong-document rejection, HTML extraction, an archive fixture, and index versioning. Live school SSO and Anna’s Archive downloads remain unverified.

## Sources

[Crossref API](https://www.crossref.org/documentation/retrieve-metadata/rest-api/) · [DataCite API](https://support.datacite.org/docs/api) · [Europe PMC](https://europepmc.org/RestfulWebService) · [OpenAlex](https://developers.openalex.org/) · [Unpaywall](https://unpaywall.org/products/api) · [CORE](https://core.ac.uk/services/api) · [Obscura](https://github.com/h4ckf0r0day/obscura) · [Lightpanda](https://github.com/lightpanda-io/browser)
