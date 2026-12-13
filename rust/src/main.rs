//! onpaper: find research papers, retrieve verified full text, follow their
//! citations, and keep everything in a local full-text index.
//!
//!   onpaper search QUERY [--limit N]
//!   onpaper fetch REF [--title T] [--cookies FILE --cookie-host HOST]... [--library-proxy TPL]
//!                     [--local-pdf FILE] [--email ADDR] [--obscura PATH]
//!                     [--render lightpanda|obscura|firecrawl|none] [--strict] [--keep-raw DIR]
//!   onpaper find QUERY [--limit N]
//!   onpaper read ID
//!   onpaper refs REF [--limit N]
//!   onpaper check REF
//!   onpaper page URL [--render lightpanda|obscura|firecrawl|none] [--obscura PATH] [--keep-raw DIR]
//!   onpaper serve [--http ADDR]
//!
//! Global: --db PATH (default ./papers.sqlite, or ONPAPER_DB).

mod catalogs;
mod cites;
mod core_ac;
mod db;
mod extract;
mod fetch;
mod integrity;
#[cfg(feature = "mcp")]
mod mcp;
mod meta;
mod net;
mod page;
mod patents;
mod refs;
mod render;
mod repos;
mod search;
mod standards;
mod text;
mod verify;

use std::io::Write;

use lexopt::prelude::*;
use serde_json::{json, Value};

use net::{miss, Client, Miss, R};

const USAGE: &str = "usage: onpaper [--db PATH] <command> ...
  search QUERY [--limit N]          find papers in Crossref, DataCite and arXiv
  fetch REF [options]               retrieve, verify and index a paper (DOI, arXiv ID or URL)
  find QUERY [--limit N]            search the local index
  read ID                           print an indexed document
  refs REF [--limit N]              resolve and verify a paper's reference list
  refs --text REFERENCE             resolve and verify one printed reference
  check REF                         retraction, correction and preprint status
  page URL [--render ENGINE]        index a non-paper page (registry, dataset, JS page)
  cited-by REF [--limit N] [--since YEAR] [--query WORDS] [--sort recent|cited|relevance]
                                    later papers that cite this one (OpenAlex, Semantic Scholar)
  standard DESIGNATION [--refresh] [--title TITLE] [--render ENGINE]
                                    edition and status from the body's own catalogue: ISO, ASME,
                                    IEC, GB (China), DIN, BSI, NIST (CEN: robots.txt forbids)
  cited-standards ID [--limit N]    find standard numbers in a stored document and check each
  core QUERY [--limit N]            search CORE's open-access copies (full text needs CORE_API_KEY)
  nist QUERY [--limit N]            search NIST technical publications (free full text: fetch DOI)
  patents QUERY [--limit N] [--since YEAR] [--country CN]
                                    search patents (needs a free EPO or PatentsView key)
  patent NUMBER                     read and index one patent's abstract, claims and description
  repos [QUERY] [--paper REF] [--limit N]
                                    GitHub repositories, ranked by tie to the paper (read-only)
  serve [--http ADDR]               run as an MCP server (stdio by default)";

#[derive(Default)]
pub struct Args {
    pub cmd: String,
    pub positional: Option<String>,
    pub db: String,
    pub limit: usize,
    pub title: Option<String>,
    pub cookies: Option<String>,
    pub cookie_hosts: Vec<String>,
    pub library_proxy: Option<String>,
    pub local_pdf: Option<String>,
    pub email: Option<String>,
    pub anna_base: Option<String>,
    pub obscura: Option<String>,
    pub render: Option<String>,
    pub keep_raw: Option<String>,
    pub strict: bool,
    pub http: Option<String>,
    pub text: Option<String>,
    pub since: Option<i64>,
    pub query: Option<String>,
    pub sort: Option<String>,
    pub country: Option<String>,
    pub refresh: bool,
    pub paper: Option<String>,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn parse() -> Result<Args, lexopt::Error> {
    let mut a = Args {
        db: env("ONPAPER_DB").unwrap_or_else(|| "papers.sqlite".into()),
        limit: 0,
        library_proxy: env("PAPER_LIBRARY_PROXY"),
        email: env("UNPAYWALL_EMAIL"),
        #[cfg(feature = "annas-archive")]
        anna_base: env("ANNA_BASE"),
        keep_raw: env("ONPAPER_RAW_DIR"),
        ..Default::default()
    };
    let mut p = lexopt::Parser::from_env();
    while let Some(arg) = p.next()? {
        match arg {
            Long("db") => a.db = p.value()?.string()?,
            Long("limit") => a.limit = p.value()?.parse()?,
            Long("title") => a.title = Some(p.value()?.string()?),
            Long("cookies") => a.cookies = Some(p.value()?.string()?),
            Long("cookie-host") => a.cookie_hosts.push(p.value()?.string()?.to_lowercase()),
            Long("library-proxy") => a.library_proxy = Some(p.value()?.string()?),
            Long("local-pdf") => a.local_pdf = Some(p.value()?.string()?),
            Long("email") => a.email = Some(p.value()?.string()?),
            #[cfg(feature = "annas-archive")]
            Long("anna-base") => a.anna_base = Some(p.value()?.string()?),
            Long("obscura") => a.obscura = Some(p.value()?.string()?),
            Long("render") => a.render = Some(p.value()?.string()?),
            Long("keep-raw") => a.keep_raw = Some(p.value()?.string()?),
            Long("strict") => a.strict = true,
            Long("http") => a.http = Some(p.value()?.string()?),
            Long("text") => a.text = Some(p.value()?.string()?),
            Long("since") => a.since = Some(p.value()?.parse()?),
            Long("query") => a.query = Some(p.value()?.string()?),
            Long("sort") => a.sort = Some(p.value()?.string()?),
            Long("country") => a.country = Some(p.value()?.string()?),
            Long("refresh") => a.refresh = true,
            Long("paper") => a.paper = Some(p.value()?.string()?),
            Short('h') | Long("help") => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            Short('V') | Long("version") => {
                println!("onpaper {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            Value(v) if a.cmd.is_empty() => a.cmd = v.string()?,
            Value(v) if a.positional.is_none() => a.positional = Some(v.string()?),
            _ => return Err(arg.unexpected()),
        }
    }
    Ok(a)
}

fn print_json(v: &Value, pretty: bool) {
    let s = if pretty { serde_json::to_string_pretty(v) } else { serde_json::to_string(v) }.unwrap_or_default();
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{s}");
}

fn flush_notes(c: &Client) {
    let notes = c.take_notes();
    if !notes.is_empty() {
        eprintln!("{}", notes.join("\n"));
    }
}

pub fn fetch_opts(a: &Args, reference: String) -> R<fetch::FetchOpts> {
    Ok(fetch::FetchOpts {
        reference,
        title: a.title.clone(),
        library_proxy: a.library_proxy.clone(),
        cookies: a.cookies.is_some(),
        local_pdf: a.local_pdf.clone(),
        email: a.email.clone(),
        anna_base: a.anna_base.clone(),
        engine: render::Engine::from_flags(a.render.as_deref(), a.obscura.as_deref())?,
        keep_raw: a.keep_raw.clone(),
        strict: a.strict,
    })
}

/// Lookup options for `standard` and `cited-standards`. A renderer is used
/// only when asked for, or when an obscura executable is installed.
fn standard_opts(a: &Args) -> R<catalogs::Opts> {
    Ok(catalogs::Opts {
        refresh: a.refresh,
        engine: render::Engine::from_flags(a.render.as_deref(), a.obscura.as_deref())?,
        title: a.title.clone(),
    })
}

/// A stored document by its id, or the latest one stored under a DOI or URL.
pub fn stored(dbc: &rusqlite::Connection, r: &str) -> R<db::Stored> {
    match r.trim().parse::<i64>() {
        Ok(id) => db::read(dbc, id),
        Err(_) => {
            let ident = r.trim().trim_start_matches("https://doi.org/").to_lowercase();
            db::latest(dbc, &ident)?.ok_or_else(|| Miss(format!("{r} is not in the local index; fetch it first")))
        }
    }
}

fn run(a: Args) -> R<i32> {
    let need = |what: &str| -> R<String> {
        a.positional.clone().ok_or_else(|| Miss(format!("{} needs {what}\n{USAGE}", a.cmd)))
    };
    let limit = |default: usize| -> R<usize> {
        let l = if a.limit == 0 { default } else { a.limit };
        if !(1..=300).contains(&l) { miss("limit must be 1 to 300") } else { Ok(l) }
    };
    #[cfg(unix)]
    unsafe {
        unsafe extern "C" {
            fn umask(mask: u32) -> u32;
        }
        umask(0o077);
    }
    if a.cookies.is_some() && a.cmd != "fetch" {
        return miss("--cookies is only used by fetch");
    }
    match a.cmd.as_str() {
        "search" => {
            let c = Client::new(None, &[])?;
            let hits = search::search(&c, &need("a query")?, limit(5)?.min(100));
            print_json(&serde_json::to_value(&hits).unwrap_or(Value::Null), true);
            flush_notes(&c);
            Ok(i32::from(hits.is_empty()))
        }
        "fetch" => {
            let c = Client::new(a.cookies.as_deref(), &a.cookie_hosts)?;
            let o = fetch_opts(&a, need("a DOI, arXiv ID or URL")?)?;
            let mut dbc = db::open(&a.db)?;
            let r = fetch::fetch(&c, &mut dbc, &o);
            flush_notes(&c);
            print_json(&r?, false);
            Ok(0)
        }
        "find" => {
            let dbc = db::open(&a.db)?;
            print_json(&db::find(&dbc, &need("search terms")?, limit(5)?)?, true);
            Ok(0)
        }
        "read" => {
            let id: i64 = need("a document id")?.parse().map_err(|_| Miss("document id must be a number".into()))?;
            let dbc = db::open(&a.db)?;
            print!("{}", render_doc(&db::read(&dbc, id)?));
            Ok(0)
        }
        "refs" => {
            let c = Client::new(None, &[])?;
            let r = match &a.text {
                Some(t) => Ok(refs::resolve_text(&c, t)),
                None => {
                    let dbc = db::open(&a.db).ok();
                    refs::refs(&c, dbc.as_ref(), &need("a DOI, arXiv ID or URL")?, limit(300)?)
                }
            };
            flush_notes(&c);
            print_json(&r?, true);
            Ok(0)
        }
        "check" => {
            let c = Client::new(None, &[])?;
            let r = check(&c, &need("a DOI or arXiv ID")?);
            flush_notes(&c);
            print_json(&r?, true);
            Ok(0)
        }
        "page" => {
            let c = Client::new(None, &[])?;
            let o = page::PageOpts {
                url: need("an HTTPS URL")?,
                engine: render::Engine::from_flags(a.render.as_deref().or(Some("none")), a.obscura.as_deref())?,
                keep_raw: a.keep_raw.clone(),
            };
            let mut dbc = db::open(&a.db)?;
            let r = page::page(&c, &mut dbc, &o);
            flush_notes(&c);
            print_json(&r?, false);
            Ok(0)
        }
        "cited-by" => {
            let c = Client::new(None, &[])?;
            let sort = a.sort.clone().unwrap_or_else(|| "recent".into());
            if !["recent", "cited", "relevance"].contains(&sort.as_str()) {
                return miss("--sort must be recent, cited or relevance");
            }
            let o = cites::Opts { limit: limit(25)?.min(200), since: a.since, query: a.query.clone(), sort };
            let r = cites::cited_by(&c, &need("a DOI or arXiv ID")?, &o);
            flush_notes(&c);
            print_json(&r?, true);
            Ok(0)
        }
        "standard" => {
            let c = Client::new(None, &[])?;
            let o = standard_opts(&a)?;
            let r = catalogs::standard(&c, &a.db, &need("a standard designation such as \"ISO 10303-21\" or \"ASME Y14.5\"")?, &o);
            flush_notes(&c);
            print_json(&r?, true);
            Ok(0)
        }
        "cited-standards" => {
            let c = Client::new(None, &[])?;
            let o = standard_opts(&a)?;
            let dbc = db::open(&a.db)?;
            let doc = stored(&dbc, &need("a document id, DOI or URL from the local index")?)?;
            let r = catalogs::cited_standards(&c, &a.db, &doc, limit(30)?, &o);
            flush_notes(&c);
            print_json(&r, true);
            Ok(0)
        }
        "core" => {
            let c = Client::new(None, &[])?;
            let r = core_ac::search(&c, &need("search words")?, limit(10)?);
            flush_notes(&c);
            print_json(&r?, true);
            Ok(0)
        }
        "nist" => {
            let c = Client::new(None, &[])?;
            let r = catalogs::nist_search(&c, &need("search words")?, limit(10)?);
            flush_notes(&c);
            print_json(&r?, true);
            Ok(0)
        }
        "patents" => {
            let c = Client::new(None, &[])?;
            let r = patents::search(&c, &need("search words")?, a.since, a.country.as_deref(), limit(10)?.min(100));
            flush_notes(&c);
            print_json(&r?, true);
            Ok(0)
        }
        "patent" => {
            let c = Client::new(None, &[])?;
            let mut dbc = db::open(&a.db)?;
            let r = patents::patent(&c, &mut dbc, &need("a patent number such as US10984580B2")?, a.keep_raw.as_deref());
            flush_notes(&c);
            print_json(&r?, true);
            Ok(0)
        }
        "repos" => {
            let c = Client::new(None, &[])?;
            let dbc = db::open(&a.db).ok();
            let q = a.positional.clone().unwrap_or_default();
            if q.trim().is_empty() && a.paper.is_none() {
                return miss("repos needs search words or --paper REF");
            }
            let r = repos::repos(&c, dbc.as_ref(), &q, a.paper.as_deref(), limit(5)?.min(20));
            flush_notes(&c);
            print_json(&r?, true);
            Ok(0)
        }
        "serve" => serve(&a),
        "" => miss(USAGE),
        other => miss(format!("unknown command {other}\n{USAGE}")),
    }
}

#[cfg(feature = "mcp")]
fn serve(a: &Args) -> R<i32> {
    mcp::serve(a.db.clone(), a.http.clone(), a.email.clone()).map(|_| 0)
}

#[cfg(not(feature = "mcp"))]
fn serve(_: &Args) -> R<i32> {
    miss("this build has no MCP server (rebuild with --features mcp)")
}

pub fn check(c: &Client, reference: &str) -> R<Value> {
    let t = fetch::parse_ref(reference)?;
    if t.doi.is_empty() {
        return miss("check needs a DOI or arXiv ID");
    }
    let rec = meta::lookup(c, &t.doi, &t.arxiv);
    let Some(r) = rec.as_ref() else { return miss(format!("{} is not registered with Crossref, DataCite or arXiv", t.doi)) };
    let mut v = integrity::check(c, Some(r), &t.doi);
    v["work"] = json!(meta::citation(r, &meta::link_for(r)));
    v["type"] = json!(r.kind);
    Ok(v)
}

pub fn render_doc(s: &db::Stored) -> String {
    let mut out = format!("# {}\n\n{}\n\n{}\n", s.title, s.source, s.fetched);
    if let Some(cite) = s.meta.get("cite").and_then(|c| c.as_str()) {
        out.push_str(&format!("\nCite: {cite}\n"));
    }
    if s.kind == "page" {
        out.push_str("\nKind: web page (not peer reviewed)\n");
    } else if s.kind == "patent" {
        out.push_str("\nKind: patent (what the applicant claims; not peer reviewed)\n");
        for key in ["status", "translation"] {
            if let Some(v) = s.meta.get(key).and_then(|x| x.as_str()) {
                out.push_str(&format!("\n{}{}: {v}\n", key[..1].to_uppercase(), &key[1..]));
            }
        }
    }
    if let Some(status) = s.integrity.get("status").and_then(|x| x.as_str()) {
        if status != "no notices found" && !status.starts_with("not ") {
            out.push_str(&format!("\nIntegrity: {status}\n"));
        }
    }
    if let Some(ff) = &s.first_fetched {
        if *ff != s.fetched {
            out.push_str(&format!("\nFirst retrieved: {ff}\n"));
        }
    }
    for (loc, txt) in &s.passages {
        out.push_str(&format!("\n## {loc}\n\n{txt}\n"));
    }
    out
}

fn main() {
    let a = match parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("onpaper: {e}\n{USAGE}");
            std::process::exit(2);
        }
    };
    let contact = a.email.clone().or_else(|| env("ONPAPER_EMAIL"));
    net::set_contact(contact.as_deref());
    match run(a) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("onpaper: {e}");
            std::process::exit(1);
        }
    }
}
