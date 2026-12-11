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
use crate::{db, fetch, page, refs, render, search};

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
    /// JavaScript renderer for pages that need one: "obscura" (local) or "firecrawl" (hosted, needs FIRECRAWL_API_KEY).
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
    /// "obscura" (local) or "firecrawl" (hosted, needs FIRECRAWL_API_KEY) for JavaScript-only pages.
    pub render: Option<String>,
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
        blocking(move || {
            let c = client()?;
            match (r.text, r.reference) {
                (Some(t), _) => out(Ok(refs::resolve_text(&c, &t)), &c),
                (None, Some(reference)) => out(refs::refs(&c, &reference, r.limit.unwrap_or(300).clamp(1, 300)), &c),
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
}

#[tool_handler]
impl ServerHandler for Onpaper {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("onpaper", env!("CARGO_PKG_VERSION")))
            .with_instructions(
            "onpaper finds research papers and stores verified full text locally. Typical flow: search -> fetch (returns an id) -> read or find. \
             Use refs to follow a paper's citations and check to see retractions and preprint status. Use page for non-paper sources; \
             those are marked as not peer reviewed. Cite with the 'cite' or 'citation' field returned by fetch.",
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
