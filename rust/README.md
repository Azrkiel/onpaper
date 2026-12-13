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
onpaper [--db PATH] fetch REF [--title T] [--strict] [--render obscura|firecrawl|none]
                    [--cookies FILE --cookie-host HOST] [--library-proxy TPL]
                    [--local-pdf FILE] [--email ADDR] [--obscura PATH] [--keep-raw DIR]
onpaper [--db PATH] find QUERY [--limit N]
onpaper [--db PATH] read ID
onpaper [--db PATH] refs REF [--limit N]
onpaper [--db PATH] refs --text "printed reference"
onpaper [--db PATH] check REF
onpaper [--db PATH] page URL [--render obscura|firecrawl|none] [--obscura PATH]
onpaper [--db PATH] cited-by REF [--limit N] [--since YEAR] [--query WORDS] [--sort recent|cited|relevance]
onpaper [--db PATH] standard "ISO 10303-21" [--refresh]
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
polite pool with higher rate limits). `--render obscura`
needs an Obscura binary on PATH or given with `--obscura`.

## Source types

Every result says what kind of source it is in `source_type`: `paper`, `preprint`,
`dataset`, `patent`, `standard`, `repository` or `page`. Only papers are peer reviewed.

- `cited-by` lists later work that cites a paper, merged from OpenAlex and Semantic
  Scholar, with `listed_by` showing which index found each one. Nothing is stored.
  Indexes keep a preprint and its published version apart, so every version is counted
  (`versions_counted`) and `cited_by_count` counts each citing work once. `--query`
  takes words that must all appear, and `OR` between alternatives
  (`--query "tolerance OR GD&T"`). OpenAlex searches abstracts and full text too, where
  tolerancing or standards work usually names its subject; `matched_in` says whether the
  words were in the title or only there (check those for relevance).
- `standard` reads ISO's open catalogue (ISO Open Data, ODC-By 1.0, cached for 7 days next
  to the database): title, edition, date, whether it is published, confirmed or withdrawn,
  and what replaced a withdrawn edition. The standard's text is sold by ISO and is not
  retrieved. Other bodies (ASME, ASTM, SAE, IEC, NIST) have no open catalogue; store their
  pages with `page`.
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
`patents`, `patent`, `repos`.

## Reading search results

Each hit carries `title_match`, the share of its title found in order in the query.
A printed reference contains its title whole, so 0.9 or more is a confident match.
When no hit reaches 0.9, `search` adds a note that the results are guesses; check
them before citing.

## Tests

```sh
cargo test --no-default-features
```
