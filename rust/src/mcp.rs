//! MCP server (official Rust SDK, rmcp). stdio by default; streamable HTTP on
//! a local address with `serve --http 127.0.0.1:8765` in builds with `mcp-http`.

use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router, ServerHandler, ServiceExt,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::net::{Client, Miss, R};
use crate::{catalogs, cites, db, fetch, page, patents, refs, render, repos, search};

#[derive(Clone)]
pub struct Onpaper {
    db: String,
    email: Option<String>,
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct SearchReq {
    /// Title, keywords, authors or a year, as you would type them into a library search.
    pub query: String,
    /// Number of results, 1 to 50 (default 5).
    pub limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct FetchReq {
    /// DOI (10.xxxx/...), arXiv ID, or an HTTPS article URL.
    pub reference: String,
    /// Expected title, if the reference has no registry record.
    pub title: Option<String>,
    /// JavaScript renderer for pages that need one: "lightpanda" or "obscura" (local), or "firecrawl" (hosted, needs FIRECRAWL_API_KEY).
    pub render: Option<String>,
    /// Refuse to store retracted or withdrawn papers.
    pub strict: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct FindReq {
    /// Words to look for in stored documents.
    pub query: String,
    /// Number of passages, 1 to 50 (default 5).
    pub limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct ReadReq {
    /// Document id returned by fetch, page or find.
    pub id: i64,
    /// Character offset to start from, for long documents (default 0).
    pub offset: Option<usize>,
    /// Maximum characters to return (default 40000).
    pub max_chars: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct RefReq {
    /// DOI, arXiv ID, or article URL whose reference list to resolve.
    pub reference: Option<String>,
    /// Instead of a work: one reference exactly as printed, to resolve and check.
    pub text: Option<String>,
    /// Check at most this many references (default 300).
    pub limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct CheckReq {
    /// DOI or arXiv ID.
    pub reference: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct PageReq {
    /// HTTPS URL of a non-paper page: trial registry, chemical record, PubMed abstract, dataset, thesis, news or app page.
    pub url: String,
    /// "lightpanda" or "obscura" (local), or "firecrawl" (hosted, needs FIRECRAWL_API_KEY) for JavaScript-only pages.
    pub render: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct CitedByReq {
    /// DOI or arXiv ID of the paper whose citing papers you want.
    pub reference: String,
    /// Number of citing papers, 1 to 200 (default 25).
    pub limit: Option<usize>,
    /// Only papers published in this year or later.
    pub since: Option<i64>,
    /// Only citing papers whose titles contain these words.
    pub query: Option<String>,
    /// "recent" (default), "cited" (most cited first) or "relevance" (with query).
    pub sort: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct StandardReq {
    /// Standard designation, such as "ISO 2768-1:1989", "ASME Y14.5", "IEC 60204-1",
    /// "GB/T 1182-2018", "DIN EN ISO 1101", "BS EN ISO 1101" or "NIST SP 800-53".
    pub designation: String,
    /// Download cached catalogue lists (ISO Open Data, ASME and DIN sitemaps) again.
    pub refresh: Option<bool>,
    /// The standard's title, needed for BSI standards that are not ISO or IEC adoptions.
    pub title: Option<String>,
    /// "lightpanda" or "obscura" (local), or "firecrawl" (hosted, needs FIRECRAWL_API_KEY), used only if an ASME page needs JavaScript.
    pub render: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct CitedStandardsReq {
    /// Document id from fetch, page or find, or the DOI or URL it was stored under.
    pub document: String,
    /// Check at most this many standards (default 30).
    pub limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct CoreReq {
    /// Search words, or CORE's query syntax such as doi:"10.1000/xyz" or title:"…".
    pub query: String,
    /// Number of works, 1 to 100 (default 10).
    pub limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct NistReq {
    /// Words to look for in NIST technical publications.
    pub query: String,
    /// Number of publications, 1 to 100 (default 10).
    pub limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct PatentsReq {
    /// Words to look for in patent titles and abstracts.
    pub query: String,
    /// Number of patents, 1 to 100 (default 10).
    pub limit: Option<usize>,
    /// Only patents published in this year or later.
    pub since: Option<i64>,
    /// Two-letter office code to keep, such as CN (needs the EPO key) or US.
    pub country: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct PatentReq {
    /// Publication number with its country code, such as US10984580B2 or EP3654212A1.
    pub number: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct ReposReq {
    /// Search words. Optional when paper is given (the paper's title is used).
    pub query: Option<String>,
    /// DOI or arXiv ID of a paper to rank repositories against.
    pub paper: Option<String>,
    /// Number of repositories, 1 to 20 (default 5).
    pub limit: Option<usize>,
}

fn out(r: R<Value>, c: &Client) -> Result<String, String> {
    let notes = c.take_notes();
    match r {
        Ok(mut v) => {
            if !notes.is_empty() {
                v = json!({"result": v, "notes": notes});
            }
            Ok(serde_json::to_string_pretty(&v).unwrap_or_default())
        }
        Err(e) => {
            let mut msg = e.0;
            if !notes.is_empty() {
                msg.push_str("\nWhat was tried:\n");
                msg.push_str(&notes.join("\n"));
            }
            Err(msg)
        }
    }
}

async fn blocking<F: FnOnce() -> Result<String, String> + Send + 'static>(f: F) -> Result<String, String> {
    tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| Err(format!("internal error: {e}")))
}

fn client() -> Result<Client, String> {
    Client::new(None, &[]).map_err(|e: Miss| e.0)
}

#[tool_router]
impl Onpaper {
    pub fn new(db: String, email: Option<String>) -> Self {
        Self { db, email, tool_router: Self::tool_router() }
    }

    #[tool(description = "Search Crossref, DataCite and arXiv for papers. Returns titles, DOIs, years and authors; nothing is stored.")]
    async fn search(&self, Parameters(r): Parameters<SearchReq>) -> Result<String, String> {
        blocking(move || {
            let c = client()?;
            let hits = search::search(&c, &r.query, r.limit.unwrap_or(5).clamp(1, 50));
            out(serde_json::to_value(hits).map_err(|e| Miss(e.to_string())), &c)
        })
        .await
    }

    #[tool(description = "Retrieve a paper's full text, check it is the right document (title, authors, DOI, page count; supplements and landing pages are rejected), check retractions, and store it in the local index. Returns the document id, citation and verification evidence.")]
    async fn fetch(&self, Parameters(r): Parameters<FetchReq>) -> Result<String, String> {
        let (path, email) = (self.db.clone(), self.email.clone());
        blocking(move || {
            let c = client()?;
            let o = fetch::FetchOpts {
                reference: r.reference,
                title: r.title,
                library_proxy: std::env::var("PAPER_LIBRARY_PROXY").ok().filter(|v| !v.is_empty()),
                email,
                engine: render::Engine::from_flags(r.render.as_deref().or(Some("none")), None).map_err(|e| e.0)?,
                keep_raw: std::env::var("ONPAPER_RAW_DIR").ok().filter(|v| !v.is_empty()),
                strict: r.strict.unwrap_or(false),
                ..Default::default()
            };
            let mut dbc = db::open(&path).map_err(|e| e.0)?;
            out(fetch::fetch(&c, &mut dbc, &o), &c)
        })
        .await
    }

    #[tool(description = "Full-text search over stored papers and pages. Returns matching passages with document ids and citations.")]
    async fn find(&self, Parameters(r): Parameters<FindReq>) -> Result<String, String> {
        let path = self.db.clone();
        blocking(move || {
            let dbc = db::open(&path).map_err(|e| e.0)?;
            db::find(&dbc, &r.query, r.limit.unwrap_or(5).clamp(1, 50))
                .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default())
                .map_err(|e| e.0)
        })
        .await
    }

    #[tool(description = "Read a stored document as Markdown, with its citation, integrity status and section labels. Use offset and max_chars to page through long papers.")]
    async fn read(&self, Parameters(r): Parameters<ReadReq>) -> Result<String, String> {
        let path = self.db.clone();
        blocking(move || {
            let dbc = db::open(&path).map_err(|e| e.0)?;
            let text = crate::render_doc(&db::read(&dbc, r.id).map_err(|e| e.0)?);
            let chars: Vec<char> = text.chars().collect();
            let start = r.offset.unwrap_or(0).min(chars.len());
            let end = (start + r.max_chars.unwrap_or(40_000).max(1000)).min(chars.len());
            let mut s: String = chars[start..end].iter().collect();
            if end < chars.len() {
                s.push_str(&format!("\n\n[{} more characters; call read with offset {end}]", chars.len() - end));
            }
            Ok(s)
        })
        .await
    }

    #[tool(description = "Resolve a paper's reference list to links and check each link against the cited work's registry record. Each reference is verified, probable, unconfirmed, url only or unresolved, with a confidence score; nothing is guessed.")]
    async fn refs(&self, Parameters(r): Parameters<RefReq>) -> Result<String, String> {
        let path = self.db.clone();
        blocking(move || {
            let c = client()?;
            match (r.text, r.reference) {
                (Some(t), _) => out(Ok(refs::resolve_text(&c, &t)), &c),
                (None, Some(reference)) => {
                    let dbc = db::open(&path).ok();
                    out(refs::refs(&c, dbc.as_ref(), &reference, r.limit.unwrap_or(300).clamp(1, 300)), &c)
                }
                (None, None) => Err("give reference (a work) or text (one printed reference)".into()),
            }
        })
        .await
    }

    #[tool(description = "Check a paper for retractions, withdrawals, expressions of concern and corrections (Crossref, Retraction Watch, OpenAlex), and link preprints to their published versions.")]
    async fn check(&self, Parameters(r): Parameters<CheckReq>) -> Result<String, String> {
        blocking(move || {
            let c = client()?;
            out(crate::check(&c, &r.reference), &c)
        })
        .await
    }

    #[tool(description = "Store a page that is not a paper (ClinicalTrials.gov, PubChem, PubMed, Semantic Scholar, Our World in Data, theses, news or JavaScript pages). Uses site APIs where they exist; marked as not peer reviewed.")]
    async fn page(&self, Parameters(r): Parameters<PageReq>) -> Result<String, String> {
        let path = self.db.clone();
        blocking(move || {
            let c = client()?;
            let o = page::PageOpts {
                url: r.url,
                engine: render::Engine::from_flags(r.render.as_deref().or(Some("none")), None).map_err(|e| e.0)?,
                keep_raw: std::env::var("ONPAPER_RAW_DIR").ok().filter(|v| !v.is_empty()),
            };
            let mut dbc = db::open(&path).map_err(|e| e.0)?;
            out(page::page(&c, &mut dbc, &o), &c)
        })
        .await
    }

    #[tool(description = "Later papers that cite a paper (forward citations), merged from OpenAlex and Semantic Scholar. Filter by year or title words, sort by date or citation count. Nothing is stored; fetch the ones you need.")]
    async fn cited_by(&self, Parameters(r): Parameters<CitedByReq>) -> Result<String, String> {
        blocking(move || {
            let c = client()?;
            let sort = r.sort.unwrap_or_else(|| "recent".into());
            let o = cites::Opts { limit: r.limit.unwrap_or(25).clamp(1, 200), since: r.since, query: r.query, sort };
            out(cites::cited_by(&c, &r.reference, &o), &c)
        })
        .await
    }

    #[tool(description = "Edition and status of a standard from its body's own catalogue: ISO (open data), ASME, IEC, China's GB national standards, DIN, BSI and NIST. Paid standards are status-only: their text is sold and not retrieved. GB standards that are free to read and NIST publications say so. CEN is not queried (its site forbids automated access).")]
    async fn standard(&self, Parameters(r): Parameters<StandardReq>) -> Result<String, String> {
        let path = self.db.clone();
        blocking(move || {
            let c = client()?;
            let o = catalogs::Opts {
                refresh: r.refresh.unwrap_or(false),
                engine: render::Engine::from_flags(r.render.as_deref().or(Some("none")), None).map_err(|e| e.0)?,
                title: r.title,
            };
            out(catalogs::standard(&c, &path, &r.designation, &o), &c)
        })
        .await
    }

    #[tool(description = "Find the standard numbers cited in a stored document's text (ISO, ASME, IEC, GB, DIN, BS, EN, NIST, STEP APs) and check whether each is current. A mention is not a claim of conformance.")]
    async fn cited_standards(&self, Parameters(r): Parameters<CitedStandardsReq>) -> Result<String, String> {
        let path = self.db.clone();
        blocking(move || {
            let c = client()?;
            let dbc = db::open(&path).map_err(|e| e.0)?;
            let doc = crate::stored(&dbc, &r.document).map_err(|e| e.0)?;
            let o = catalogs::Opts::default();
            out(Ok(catalogs::cited_standards(&c, &path, &doc, r.limit.unwrap_or(30).clamp(1, 100), &o)), &c)
        })
        .await
    }

    #[tool(description = "Search CORE's open-access copies of papers (from repositories and journals): title, authors, DOI, providers and where to read each. Full text needs a free CORE_API_KEY; without one, the repository copies CORE lists are given. Read one with fetch.")]
    async fn core(&self, Parameters(r): Parameters<CoreReq>) -> Result<String, String> {
        blocking(move || {
            let c = client()?;
            out(crate::core_ac::search(&c, &r.query, r.limit.unwrap_or(10).clamp(1, 100)), &c)
        })
        .await
    }

    #[tool(description = "Search NIST technical publications (Special Publications, reports, AMS, FIPS) through Crossref's records of NIST's series. NIST publications are free: read one in full with fetch and its DOI.")]
    async fn nist(&self, Parameters(r): Parameters<NistReq>) -> Result<String, String> {
        blocking(move || {
            let c = client()?;
            out(catalogs::nist_search(&c, &r.query, r.limit.unwrap_or(10).clamp(1, 100)), &c)
        })
        .await
    }

    #[tool(description = "Search patents through EPO Open Patent Services and USPTO PatentsView (needs a free key: EPO_OPS_KEY and EPO_OPS_SECRET, or PATENTSVIEW_API_KEY). Patents state what an applicant claims; they are not peer-reviewed results.")]
    async fn patents(&self, Parameters(r): Parameters<PatentsReq>) -> Result<String, String> {
        blocking(move || {
            let c = client()?;
            out(patents::search(&c, &r.query, r.since, r.country.as_deref(), r.limit.unwrap_or(10).clamp(1, 100)), &c)
        })
        .await
    }

    #[tool(description = "Read one patent (abstract, claims, description, dates, assignees and the patents that cite it) from its public Google Patents page and store it. No key needed.")]
    async fn patent(&self, Parameters(r): Parameters<PatentReq>) -> Result<String, String> {
        let path = self.db.clone();
        blocking(move || {
            let c = client()?;
            let mut dbc = db::open(&path).map_err(|e| e.0)?;
            out(patents::patent(&c, &mut dbc, &r.number, std::env::var("ONPAPER_RAW_DIR").ok().filter(|v| !v.is_empty()).as_deref()), &c)
        })
        .await
    }

    #[tool(description = "Find GitHub repositories for a topic or a paper, ranked by tie to the paper (linked from its text, README cites it, or search only), then by whether the owner is an author, license, tests, CI and releases; stars only break ties. README figures are checked against the stored paper. Repositories are unreviewed: use them for code or data, never as a source of facts. Reads metadata and README text only; nothing is cloned or run.")]
    async fn repos(&self, Parameters(r): Parameters<ReposReq>) -> Result<String, String> {
        let path = self.db.clone();
        blocking(move || {
            let c = client()?;
            let dbc = db::open(&path).ok();
            out(repos::repos(&c, dbc.as_ref(), r.query.as_deref().unwrap_or(""), r.paper.as_deref(), r.limit.unwrap_or(5).clamp(1, 20)), &c)
        })
        .await
    }
}

#[tool_handler]
impl ServerHandler for Onpaper {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("onpaper", env!("CARGO_PKG_VERSION")))
            .with_instructions(
            "onpaper finds research papers and stores verified full text locally. Typical flow: search -> fetch (returns an id) -> read or find. \
             Use refs to follow a paper's citations backward, cited_by to find later papers that cite it, and check to see retractions and preprint status. \
             Use standard for an ISO standard's status, patents and patent for patents, and repos for code. Use page for other non-paper sources. \
             Every result carries a source_type (paper, preprint, patent, standard, repository, page); only papers are peer reviewed, and repositories are never a source of facts. Cite with the 'cite' or 'citation' field returned by fetch.",
        )
    }
}

pub fn serve(db: String, http: Option<String>, email: Option<String>) -> R<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| Miss(e.to_string()))?;
    rt.block_on(async move {
        match http {
            None => {
                let svc = Onpaper::new(db, email).serve(rmcp::transport::stdio()).await.map_err(|e| Miss(e.to_string()))?;
                svc.waiting().await.map_err(|e| Miss(e.to_string()))?;
                Ok(())
            }
            Some(addr) => serve_http(db, email, addr).await,
        }
    })
}

#[cfg(feature = "mcp-http")]
async fn serve_http(db: String, email: Option<String>, addr: String) -> R<()> {
    use rmcp::transport::streamable_http_server::{session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService};
    let service = StreamableHttpService::new(
        move || Ok(Onpaper::new(db.clone(), email.clone())),
        std::sync::Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let router = axum::Router::new().route_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind(&addr).await.map_err(|e| Miss(format!("{addr}: {e}")))?;
    eprintln!("onpaper MCP server on http://{}/mcp", listener.local_addr().map(|a| a.to_string()).unwrap_or(addr));
    axum::serve(listener, router).await.map_err(|e| Miss(e.to_string()))
}

#[cfg(not(feature = "mcp-http"))]
async fn serve_http(_: String, _: Option<String>, _: String) -> R<()> {
    crate::net::miss("this build has no HTTP transport (rebuild with --features mcp-http)")
}
