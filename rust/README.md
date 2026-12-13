# onpaper (Rust)

A Rust rebuild of `papers.py`: the same commands, plus wrong-document checks,
verified citation trails, retraction and preprint checks, a page intake for
registries and JavaScript pages, and an MCP server.

## Build

```sh
cargo build --release                         # CLI + MCP over stdio (about 5.6 MB)
cargo build --release --no-default-features   # CLI only (about 4.5 MB)
cargo build --release --features mcp-http     # adds MCP over streamable HTTP (about 6.2 MB)
```

The Anna's Archive fallback is not in any build unless you ask for it with
`--features annas-archive`, which adds `fetch --anna-base URL` and the `ANNA_BASE`
variable. Copies found there have no verifiable provenance.

Runtime dependency: Poppler's `pdftotext` and `pdfinfo` (`apt install poppler-utils`,
`brew install poppler`). Everything else is pure Rust (rustls, scraper, roxmltree,
bundled SQLite). Without Poppler, PDFs are refused and HTML/JATS still work.

## Commands

```
onpaper [--db PATH] search QUERY [--limit N]
onpaper [--db PATH] fetch REF [--title T] [--strict] [--render lightpanda|obscura|firecrawl|none]
                    [--cookies FILE --cookie-host HOST] [--library-proxy TPL]
                    [--local-pdf FILE] [--email ADDR] [--obscura PATH] [--keep-raw DIR]
onpaper [--db PATH] find QUERY [--limit N]
onpaper [--db PATH] read ID
onpaper [--db PATH] refs REF [--limit N]
onpaper [--db PATH] refs --text "printed reference"
onpaper [--db PATH] check REF
onpaper [--db PATH] page URL [--render lightpanda|obscura|firecrawl|none] [--obscura PATH]
onpaper [--db PATH] cited-by REF [--limit N] [--since YEAR] [--query WORDS] [--sort recent|cited|relevance]
onpaper [--db PATH] standard "ASME Y14.5" [--refresh] [--title TITLE] [--render lightpanda|obscura|firecrawl]
onpaper [--db PATH] cited-standards ID|DOI [--limit N]
onpaper [--db PATH] nist QUERY [--limit N]
onpaper [--db PATH] core QUERY [--limit N]
onpaper [--db PATH] patents QUERY [--limit N] [--since YEAR] [--country CN]
onpaper [--db PATH] patent US12265764B2
onpaper [--db PATH] repos [QUERY] [--paper REF] [--limit N]
onpaper [--db PATH] serve [--http 127.0.0.1:8765]
```

Environment: `ONPAPER_DB` (default database path), `FIRECRAWL_API_KEY` (only for
`--render firecrawl`), `PAPER_LIBRARY_PROXY`, `ONPAPER_RAW_DIR`, `GITHUB_TOKEN` (optional,
raises GitHub's rate limit for `repos`), `EPO_OPS_KEY` and `EPO_OPS_SECRET` or
`PATENTSVIEW_API_KEY` (free keys, needed only for `patents`), `ONPAPER_EMAIL` (or
`--email`/`UNPAYWALL_EMAIL`: sent to Crossref as `mailto`, which puts requests in its
polite pool with higher rate limits; `--email`/`UNPAYWALL_EMAIL` also turns on Unpaywall
lookups in `fetch`), `CORE_API_KEY` (optional, free from
[core.ac.uk/services/api](https://core.ac.uk/services/api): full text from CORE and a
higher rate limit; sent only to api.core.ac.uk), `ONPAPER_LIGHTPANDA` (path to a
Lightpanda binary, if not on PATH).

Renderers, for pages that build their content with JavaScript (none is needed for most
pages; one installed on PATH is used automatically, Obscura first):
- `--render lightpanda`: a [Lightpanda](https://github.com/lightpanda-io/browser) binary
  on PATH or in `ONPAPER_LIGHTPANDA`. onpaper switches its telemetry off
  (`LIGHTPANDA_DISABLE_TELEMETRY`), adds onpaper's User-Agent to Lightpanda's own, and
  passes `HTTPS_PROXY` and `SSL_CERT_FILE` on, since Lightpanda does not read them itself.
- `--render obscura`: an Obscura binary on PATH or given with `--obscura`; sent with
  onpaper's User-Agent.
- `--render firecrawl`: Firecrawl's hosted fetcher (sends the URL to Firecrawl; needs
  `FIRECRAWL_API_KEY`).

None of them is used to get past a bot check or captcha.

## Source types

Every result says what kind of source it is in `source_type`: `paper`, `preprint`,
`dataset`, `patent`, `standard`, `report`, `repository` or `page`. Only papers are peer
reviewed.

- `cited-by` lists later work that cites a paper, merged from OpenAlex and Semantic
  Scholar, with `listed_by` showing which index found each one. Nothing is stored.
  Indexes keep a preprint and its published version apart, so every version is counted
  (`versions_counted`) and `cited_by_count` counts each citing work once. `--query`
  takes words that must all appear, and `OR` between alternatives
  (`--query "tolerance OR GD&T"`). OpenAlex searches abstracts and full text too, where
  tolerancing or standards work usually names its subject; `matched_in` says whether the
  words were in the title or only there (check those for relevance).
- `standard` reads the edition and status of a standard from its body's own catalogue.
  Paid standards are **status only**: `access` says who sells the text, and onpaper never
  retrieves it.

  | Body | Source | Notes |
  |---|---|---|
  | ISO, ISO/IEC | ISO Open Data (ODC-By 1.0), cached 7 days next to the database | `STEP AP242` is read as ISO 10303-242 |
  | ASME | ASME's product API (the address its catalogue listing loads), then the data embedded in the catalogue page for earlier editions; ASME's sitemap (cached 7 days) if the API fails | editions, reaffirmation (`2018 (R2024)`), pages; `--render` only if neither the API nor the page gives the data |
  | IEC | the IEC webstore's search API | every edition with its status (published or revised) |
  | GB (China) | std.samr.gov.cn and the public reading service openstd.samr.gov.cn | current or withdrawn, mandatory or recommended, what it replaced, last review, adopted ISO/IEC standard, English title. `access` says whether the text is free to read in a browser; the service shows page images and gates downloads with a captcha, so onpaper links to it and does not retrieve the text. GB adoptions of ISO/IEC standards have no free text |
  | DIN | DIN Media product pages, found through DIN Media's sitemaps (cached 7 days) | dated reference, status, pages |
  | BSI | BSI Knowledge product pages, which are addressed by title | the title comes from ISO's or IEC's catalogue for BS EN ISO and BS EN IEC; give `--title` for others. A changed title can hide a newer edition |
  | CEN (EN) | not queried: CEN's site disallows automated access in robots.txt | the status of the German adoption (DIN EN) is shown instead; `cited-standards` reads EN ISO as the ISO standard |
  | NIST | Crossref's records of NIST's technical series (DOI prefix 10.6028) | revisions (`r4`, `r5`); free full text with `fetch DOI`. FIPS are `standard`; Special Publications, IRs, AMS and GCR reports are `report` |

  ASTM, SAE, IEEE and other bodies are not covered; store their pages with `page`.
- `cited-standards` finds standard designations in a stored document's text (ISO, IEC,
  ASME, GB, DIN, BS, EN, NIST, FIPS, STEP application protocols), counts mentions, and looks
  each one up as `standard` does. A mention is not a claim of conformance.
- `core` searches [CORE](https://core.ac.uk), which gathers open-access copies from
  repositories and journals: title, authors, DOI, the repositories holding it, and how to
  read it. Without `CORE_API_KEY` CORE gives metadata only (its text field reads "Not
  available for public API users", and core.ac.uk's download pages sit behind a browser
  check), so onpaper offers the repository copies CORE lists; with a key, `fetch` also
  reads CORE's own copy. `fetch` asks CORE for every DOI, after Unpaywall (when an email
  is set) and before OpenAlex. A CORE copy may be a preprint or accepted manuscript.
- `nist` searches NIST's technical publications through Crossref; every hit is free to read
  with `fetch`.
- `patents` searches EPO Open Patent Services and USPTO PatentsView. `--country CN` keeps
  one office's publications (EPO indexes CNIPA's, with English titles and abstracts;
  PatentsView is US only). `patent` reads one patent's abstract, claims and description
  from its public Google Patents page (no key) and stores it as kind `patent`, with
  `cited_by_patents` (patents citing this publication) apart from `cited_by_family_only`
  (citing another member of its family). For a CN, JP, KR, DE or other non-English
  publication, `translation` says the text is an English translation and links the
  original; a CN kind code is spelled out in `status` (A: application before
  examination, B: granted, U: utility model). A patent states what its applicant claims,
  not a tested result.
- `repos` finds GitHub repositories and ranks them by how closely they are tied to a paper
  given with `--paper`: tier 1 the paper's own code (the paper presents it as its code, or
  an author owns it and it is linked from, cites or carries the name of the paper), tier 2
  its README cites the paper, tier 3 the paper only mentions it (often another group's
  tool), tier 4 search only. Within a tier: owner is an author, then license, tests, CI,
  releases, not archived; stars only break ties. Figures stated in the README are checked
  against the stored paper and the ones not found are listed. Every repository is labelled
  "unreviewed code or data; not a source of facts". `repos` reads only metadata and README
  text through the GitHub API; it never clones, installs or runs anything.

## MCP

Claude Code:

```sh
claude mcp add onpaper -- /path/to/onpaper --db ~/papers.sqlite serve
```

Claude Desktop (`claude_desktop_config.json`):

```json
{
  "mcpServers": {
    "onpaper": {
      "command": "/path/to/onpaper",
      "args": ["--db", "/Users/you/papers.sqlite", "serve"]
    }
  }
}
```

HTTP (built with `--features mcp-http`): `onpaper serve --http 127.0.0.1:8765`,
endpoint `http://127.0.0.1:8765/mcp`.

Tools: `search`, `fetch`, `find`, `read`, `refs`, `check`, `page`, `cited_by`, `standard`,
`cited_standards`, `nist`, `core`, `patents`, `patent`, `repos`.

## Reading search results

Each hit carries `title_match`, the share of its title found in order in the query.
A printed reference contains its title whole, so 0.9 or more is a confident match.
When no hit reaches 0.9, `search` adds a note that the results are guesses; check
them before citing.

## Tests

```sh
cargo test --no-default-features
```
