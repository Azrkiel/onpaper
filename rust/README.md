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
onpaper [--db PATH] serve [--http 127.0.0.1:8765]
```

Environment: `ONPAPER_DB` (default database path), `FIRECRAWL_API_KEY` (only for
`--render firecrawl`), `PAPER_LIBRARY_PROXY`, `ONPAPER_RAW_DIR`. `--render obscura`
needs an Obscura binary on PATH or given with `--obscura`.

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

Tools: `search`, `fetch`, `find`, `read`, `refs`, `check`, `page`.

## Reading search results

Each hit carries `title_match`, the share of its title found in order in the query.
A printed reference contains its title whole, so 0.9 or more is a confident match.
When no hit reaches 0.9, `search` adds a note that the results are guesses; check
them before citing.

## Tests

```sh
cargo test --no-default-features
```
