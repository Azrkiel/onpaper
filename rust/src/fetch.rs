//! Paper retrieval: resolve the reference, gather candidate sources, verify
//! every candidate against the registry record, store only what passes.

use std::sync::LazyLock;

use regex_lite::Regex;
use rusqlite::Connection;
use serde_json::{json, Value};

use crate::db;
use crate::extract::{html_doc, looks_like_jats, pdf_doc, xml_doc, Doc};
use crate::integrity;
use crate::meta::{self, Record, EP};
use crate::net::{citable_url, doi_link, doi_path, enc, miss, Client, Miss, R};
use crate::render::{self, Engine};
use crate::verify::{verify, Evidence, Expect};

pub static DOI_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)^10\.\d{4,9}/[^\s<>"]+$"#).unwrap());
pub static ARXIV_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(\d{4}\.\d{4,5}|[a-z.-]+/\d{7})(v\d+)?$").unwrap());
static PMC_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)/(?:pmc/)?articles/(PMC\d+)").unwrap());

#[derive(Default, Clone)]
pub struct FetchOpts {
    pub reference: String,
    pub title: Option<String>,
    pub library_proxy: Option<String>,
    pub cookies: bool,
    pub local_pdf: Option<String>,
    pub email: Option<String>,
    pub anna_base: Option<String>,
    pub engine: Engine,
    pub keep_raw: Option<String>,
    pub strict: bool,
}

/// What the user referred to.
#[derive(Default, Debug, Clone)]
pub struct Target {
    pub doi: String,
    pub arxiv: String,
    pub url: String,
    pub pmcid: String,
}

pub fn parse_ref(raw: &str) -> R<Target> {
    let mut r = raw.trim().to_string();
    let mut t = Target::default();
    let lower = r.to_lowercase();
    for p in ["https://doi.org/", "http://doi.org/", "https://dx.doi.org/", "doi:"] {
        if lower.starts_with(p) {
            r = percent_encoding::percent_decode_str(&r[p.len()..]).decode_utf8_lossy().to_string();
            break;
        }
    }
    let mut ar = r.trim_start_matches("arXiv:").trim_start_matches("arxiv:").to_string();
    for p in ["https://arxiv.org/abs/", "https://arxiv.org/pdf/", "https://www.arxiv.org/abs/"] {
        if r.starts_with(p) {
            ar = r[p.len()..].trim_end_matches(".pdf").trim_end_matches('/').to_string();
        }
    }
    if DOI_RE.is_match(&r) {
        t.doi = r.to_lowercase();
        if let Some(id) = meta::arxiv_id_of(&t.doi) {
            t.arxiv = id;
        }
    } else if ARXIV_RE.is_match(&ar) {
        let base = match ar.rfind('v') {
            Some(i) if i + 1 < ar.len() && ar[i + 1..].chars().all(|c| c.is_ascii_digit()) && ar[..i].contains(['.', '/']) => ar[..i].to_string(),
            _ => ar.clone(),
        };
        t.arxiv = base;
        t.doi = format!("10.48550/arxiv.{}", t.arxiv.to_lowercase());
    } else if r.starts_with("https://") {
        t.url = r.clone();
        if let Some(c) = PMC_RE.captures(&r) {
            t.pmcid = c[1].to_uppercase();
        }
    } else {
        return miss("use a DOI, arXiv ID or HTTPS URL; use search for titles");
    }
    Ok(t)
}

struct Cand {
    source: String,
    url: String,
    school: bool,
    vor: bool,
}

pub struct Got {
    pub doc: Doc,
    pub final_url: String,
    pub ev: Evidence,
    pub raw: Vec<u8>,
}

/// Fetch one candidate and verify it; follow declared PDF links once.
pub fn obtain(c: &Client, url: &str, ex: &Expect, school: bool, engine: &Engine, depth: u8) -> R<Got> {
    let r = c.get(url, school)?;
    let final_url = r.final_url.clone();
    if r.data.starts_with(b"%PDF-") {
        let doc = pdf_doc(&r.data)?;
        let ev = verify(&doc, ex, &final_url)?;
        return Ok(Got { doc, final_url, ev, raw: r.data });
    }
    if looks_like_jats(&r.data, &r.content_type) {
        let doc = xml_doc(&r.data)?;
        let ev = verify(&doc, ex, &final_url)?;
        return Ok(Got { doc, final_url, ev, raw: r.data });
    }
    let (doc, links) = html_doc(&r.data, &final_url);
    let mut ex2 = ex.clone();
    if ex2.title.is_empty() {
        ex2.title = doc.title.clone();
    }
    if ex2.authors.is_empty() {
        ex2.authors = doc.authors.clone();
    }
    if ex2.doi.is_empty() {
        ex2.doi = doc.doi.clone();
    }
    let page_err = match verify(&doc, &ex2, &final_url) {
        Ok(ev) => return Ok(Got { doc, final_url, ev, raw: r.data }),
        Err(e) => e,
    };
    if depth == 0 {
        for link in &links {
            match obtain(c, link, &ex2, school, &Engine::None, 1) {
                Ok(g) => return Ok(g),
                Err(e) => c.note(link, &e.0),
            }
        }
        if !school && !matches!(engine, Engine::None) {
            // Render the address asked for: the plain fetch may have been
            // redirected to a bot check, which a browser gets through.
            match render::render(c, url, engine) {
                Ok(html) => {
                    let (rdoc, rlinks) = html_doc(&html, url);
                    // What we expect comes from the record, else from the rendered page.
                    let mut ex2 = ex.clone();
                    if ex2.title.is_empty() {
                        ex2.title = rdoc.title.clone();
                    }
                    if ex2.authors.is_empty() {
                        ex2.authors = rdoc.authors.clone();
                    }
                    if ex2.doi.is_empty() {
                        ex2.doi = rdoc.doi.clone();
                    }
                    if let Ok(mut ev) = verify(&rdoc, &ex2, url) {
                        ev.structure = "rendered";
                        return Ok(Got { doc: rdoc, final_url: url.to_string(), ev, raw: html });
                    }
                    for link in rlinks.iter().filter(|l| !links.contains(l)) {
                        match obtain(c, link, &ex2, false, &Engine::None, 1) {
                            Ok(g) => return Ok(g),
                            Err(e) => c.note(link, &e.0),
                        }
                    }
                }
                Err(e) => c.note(&final_url, &format!("render: {e}")),
            }
        }
    }
    Err(page_err)
}

/// Find the registry record for a PDF that came without a DOI. The opening
/// words go to Crossref; a hit counts only when its whole title is printed in
/// the first pages and its first author's surname appears there too.
fn identify_pdf(c: &Client, d: &Doc) -> Option<String> {
    let head: String = d.first.chars().take(1500).collect();
    let mut q: Vec<&str> = Vec::new();
    for w in head.split_whitespace() {
        if q.len() >= 40 {
            break;
        }
        if w.chars().any(|ch| ch.is_alphabetic()) && !w.contains('@') && !w.contains("http") {
            q.push(w);
        }
    }
    if q.len() < 8 {
        return None;
    }
    let url = format!("{}?query.bibliographic={}&rows=5", meta::CROSSREF, enc(&q.join(" ")));
    let hay = crate::text::joined(&head);
    crate::search::crossref_hits(&c.api(&url)).into_iter().find_map(|h| {
        let short = crate::text::words(&h.title).len() <= 4;
        let ts = crate::text::title_score(&h.title, &head);
        let author = h.authors.first().is_some_and(|a| !a.is_empty() && crate::text::name_in(a, &hay));
        (ts >= if short { 1.0 } else { 0.9 } && author && DOI_RE.is_match(&h.doi)).then(|| h.doi)
    })
}

pub fn europe_pmc(c: &Client, doi: &str, pmcid: &str) -> Option<String> {
    let id = if !pmcid.is_empty() {
        pmcid.to_string()
    } else if !doi.is_empty() {
        let v = c.api(&format!("{EP}/search?query={}&format=json&resultType=lite", enc(&format!("DOI:\"{doi}\""))));
        v["resultList"]["result"]
            .as_array()?
            .iter()
            .find(|r| r["doi"].as_str().is_some_and(|d| d.eq_ignore_ascii_case(doi)) && r["pmcid"].is_string())
            .and_then(|r| r["pmcid"].as_str())?
            .to_string()
    } else {
        return None;
    };
    Some(format!("{EP}/{id}/fullTextXML"))
}

fn late_candidates(c: &Client, o: &FetchOpts, doi: &str) -> Vec<Cand> {
    let mut out = Vec::new();
    if doi.is_empty() {
        return out;
    }
    if let Some(email) = &o.email {
        let v = c.api(&format!("https://api.unpaywall.org/v2/{}?email={}", doi_path(doi), enc(email)));
        for loc in v["oa_locations"].as_array().into_iter().flatten().take(8) {
            let vor = loc["version"].as_str() == Some("publishedVersion");
            for key in ["url_for_pdf", "url_for_landing_page"] {
                if let Some(u) = loc[key].as_str() {
                    out.push(Cand { source: "Unpaywall".into(), url: u.into(), school: false, vor });
                }
            }
        }
    }
    // CORE: its own copy through the API (with CORE_API_KEY), and the repository copies it lists.
    for (u, from_api) in crate::core_ac::candidates(c, doi) {
        let source = if from_api { "CORE" } else { "CORE (repository copy)" };
        out.push(Cand { source: source.into(), url: u, school: false, vor: false });
    }
    let v = c.api(&format!("{}/https://doi.org/{}", meta::OPENALEX, doi_path(doi)));
    for loc in v["locations"].as_array().into_iter().flatten().take(12) {
        if loc["is_oa"].as_bool() == Some(true) {
            if let Some(u) = loc["pdf_url"].as_str() {
                let vor = loc["version"].as_str() == Some("publishedVersion");
                out.push(Cand { source: "OpenAlex".into(), url: u.into(), school: false, vor });
            }
        }
    }
    out
}

#[cfg(feature = "annas-archive")]
fn archive_candidates(c: &Client, base: &str, doi: &str, title: &str) -> Vec<Cand> {
    let base = base.trim_end_matches('/');
    let Ok(origin) = crate::net::check_url(base) else { return vec![] };
    let origin = origin.host_str().unwrap_or("").to_string();
    let md5 = Regex::new(r"^/md5/[0-9a-fA-F]{32}/?$").unwrap();
    let mut records: Vec<String> = Vec::new();
    for q in [doi, title].into_iter().filter(|q| !q.is_empty()) {
        let Ok(r) = c.get(&format!("{base}/search?q={}", enc(q)), false) else { continue };
        let html = scraper::Html::parse_document(&String::from_utf8_lossy(&r.data));
        let sel = scraper::Selector::parse("a[href]").unwrap();
        let fin = url::Url::parse(&r.final_url).ok();
        for a in html.select(&sel) {
            let Some(u) = fin.as_ref().and_then(|f| f.join(a.value().attr("href")?).ok()) else { continue };
            if u.host_str() == Some(&origin) && md5.is_match(u.path()) && !records.contains(&u.to_string()) {
                records.push(u.to_string());
            }
        }
        if !records.is_empty() {
            break;
        }
    }
    let mut out = Vec::new();
    for rec in records.iter().take(3) {
        let Ok(r) = c.get(rec, false) else { continue };
        let html = scraper::Html::parse_document(&String::from_utf8_lossy(&r.data));
        let text = crate::text::clean(&html.root_element().text().collect::<Vec<_>>().join(" "));
        if !((!title.is_empty() && crate::text::title_matches(title, &text)) || (!doi.is_empty() && text.to_lowercase().contains(doi))) {
            continue;
        }
        let sel = scraper::Selector::parse("a[href]").unwrap();
        let fin = url::Url::parse(&r.final_url).ok();
        for a in html.select(&sel) {
            let Some(u) = fin.as_ref().and_then(|f| f.join(a.value().attr("href")?).ok()) else { continue };
            let label = crate::text::clean(&a.text().collect::<String>()).to_lowercase();
            if u.scheme() == "https" && (u.path().to_lowercase().contains(".pdf") || label.contains("download") || label.contains("partner server")) {
                out.push(Cand { source: "Anna's Archive (unverified provenance)".into(), url: u.to_string(), school: false, vor: false });
            }
        }
        c.note(rec, &format!("matched archive record; if automatic retrieval fails, open {rec}"));
    }
    out
}

pub fn fetch(c: &Client, db_conn: &mut Connection, o: &FetchOpts) -> R<Value> {
    let mut t = parse_ref(&o.reference)?;
    let mut probe: Option<crate::net::Resp> = None;
    // A bare URL may carry its own DOI; discovering it lets us use the record.
    if t.doi.is_empty() && !t.url.is_empty() {
        if let Ok(r) = c.get(&t.url, o.cookies) {
            if r.data.starts_with(b"%PDF-") {
                // A bare PDF carries no reliable DOI; identify it by its opening text.
                if o.title.is_none() {
                    if let Ok(d) = pdf_doc(&r.data) {
                        if let Some(doi) = identify_pdf(c, &d) {
                            c.note(&t.url, &format!("identified as {doi} from its first page"));
                            t.doi = doi;
                        }
                    }
                }
            } else if !looks_like_jats(&r.data, &r.content_type) {
                let (d, _) = html_doc(&r.data, &r.final_url);
                if !d.doi.is_empty() && DOI_RE.is_match(&d.doi) {
                    t.doi = d.doi.clone();
                }
            }
            probe = Some(r);
        }
    }
    let _ = probe;
    let rec: Option<Record> = if !t.doi.is_empty() || !t.arxiv.is_empty() { meta::lookup(c, &t.doi, &t.arxiv) } else { None };
    let rec_ref = rec.as_ref();
    let title = o.title.clone().filter(|x| !x.trim().is_empty()).or_else(|| rec_ref.map(|r| r.title.clone())).unwrap_or_default();
    if let (Some(user), Some(r)) = (&o.title, rec_ref) {
        if crate::text::title_similarity(user, &r.title) < 0.6 {
            c.note(&o.reference, &format!("--title differs from the registry title \"{}\"", r.title));
        }
    }
    let ex = Expect {
        title: title.clone(),
        doi: if t.arxiv.is_empty() { t.doi.clone() } else { String::new() },
        authors: rec_ref.map(|r| r.authors.clone()).unwrap_or_default(),
        pages: rec_ref.and_then(|r| r.pages),
        version_of_record: true,
    };
    let ident = if !t.doi.is_empty() { t.doi.clone() } else { citable_url(&t.url) };
    let cite_link = if !t.doi.is_empty() { doi_link(&t.doi) } else { citable_url(&t.url) };
    let integ = if t.doi.is_empty() { json!({"status": "not checked (no DOI)"}) } else { integrity::check(c, rec_ref, &t.doi) };
    if o.strict && integ["status"].as_str().is_some_and(|s| s.starts_with("retracted") || s.starts_with("withdrawn")) {
        return miss(format!("{} is {}; not stored (--strict)", t.doi, integ["status"].as_str().unwrap_or("")));
    }

    if let Some(path) = &o.local_pdf {
        if ex.title.is_empty() && t.doi.is_empty() {
            return miss("--local-pdf requires a DOI or --title for identity matching");
        }
        let data = std::fs::read(path).map_err(|e| Miss(format!("{path}: {e}")))?;
        if data.len() as u64 > crate::net::MAX_BYTES {
            return miss("local PDF exceeds size limit");
        }
        if !data.starts_with(b"%PDF-") {
            return miss("local file has no PDF signature");
        }
        let doc = pdf_doc(&data)?;
        let ev = verify(&doc, &ex, path)?;
        return finish(db_conn, o, &ident, &title, "Local PDF", &cite_link, &doc, &ev, rec_ref, &integ, &data, None);
    }

    let direct = if !t.arxiv.is_empty() {
        format!("https://arxiv.org/pdf/{}", t.arxiv)
    } else if !t.url.is_empty() {
        t.url.clone()
    } else {
        doi_link(&t.doi)
    };
    let mut cands: Vec<Cand> = Vec::new();
    if let Some(tpl) = &o.library_proxy {
        if !tpl.contains("{url}") {
            return miss("library proxy template must contain {url}");
        }
        cands.push(Cand { source: "Library".into(), url: tpl.replace("{url}", &enc(&direct)), school: true, vor: true });
    }
    // Europe PMC's JATS is the cleanest, best-labelled copy when it exists.
    if t.arxiv.is_empty() {
        if let Some(u) = europe_pmc(c, &t.doi, &t.pmcid) {
            cands.push(Cand { source: "Europe PMC".into(), url: u, school: false, vor: true });
        }
    }
    cands.push(Cand { source: "Direct".into(), url: direct.clone(), school: o.cookies, vor: t.arxiv.is_empty() });

    let mut seen = std::collections::HashSet::new();
    let mut late_done = false;
    let mut i = 0;
    loop {
        if i == cands.len() {
            if late_done {
                break;
            }
            late_done = true;
            cands.extend(late_candidates(c, o, if t.arxiv.is_empty() { &t.doi } else { "" }));
            #[cfg(feature = "annas-archive")]
            if let Some(base) = &o.anna_base {
                cands.extend(archive_candidates(c, base, &t.doi, &title));
            }
            if i == cands.len() {
                break;
            }
        }
        let cand = &cands[i];
        i += 1;
        if !seen.insert((cand.url.clone(), cand.school)) {
            continue;
        }
        let ex_c = Expect { version_of_record: cand.vor, ..ex.clone() };
        match obtain(c, &cand.url, &ex_c, cand.school, &o.engine, 0) {
            Ok(g) => {
                let canonical = if !t.doi.is_empty() {
                    doi_link(&t.doi)
                } else if cand.school {
                    citable_url(&direct)
                } else {
                    citable_url(&g.final_url)
                };
                let source = cand.source.clone();
                let title_out = if title.is_empty() { g.doc.title.clone() } else { title.clone() };
                // A DOI asked for, but the text came from a copy not marked as
                // the published version: say so, since wording, figures and
                // page numbers can differ from what the citation names.
                let text_version = (t.arxiv.is_empty() && !t.doi.is_empty() && !cand.vor).then(|| {
                    let kind = if g.final_url.contains("arxiv.org/") { "the arXiv preprint" } else { "an open copy not marked as the published version" };
                    format!(
                        "text is {kind} ({}), not the version of record of {}; check quotes, figures and page numbers against the published version",
                        g.final_url,
                        doi_link(&t.doi)
                    )
                });
                return finish(db_conn, o, &ident, &title_out, &source, &canonical, &g.doc, &g.ev, rec_ref, &integ, &g.raw, text_version.as_deref());
            }
            Err(e) => c.note(&cand.url, &e.0),
        }
    }
    miss("no verified body text retrieved")
}

#[allow(clippy::too_many_arguments)]
fn finish(
    db_conn: &mut Connection,
    o: &FetchOpts,
    ident: &str,
    title: &str,
    source: &str,
    citation_link: &str,
    doc: &Doc,
    ev: &Evidence,
    rec: Option<&Record>,
    integ: &Value,
    raw: &[u8],
    text_version: Option<&str>,
) -> R<Value> {
    let title = if title.is_empty() { ident } else { title };
    let cite = rec.map(|r| meta::citation(r, citation_link)).unwrap_or_else(|| format!("{title}. {citation_link}"));
    let mut meta_v = rec.map(|r| serde_json::to_value(r).unwrap_or(Value::Null)).unwrap_or(Value::Null);
    if meta_v.is_object() {
        meta_v["cite"] = json!(cite);
    } else {
        meta_v = json!({"cite": cite});
    }
    let mut verification = json!({"source": source, "evidence": ev});
    if let Some(tv) = text_version {
        verification["text_version"] = json!(tv);
    }
    let id = db::store(
        db_conn,
        &db::Entry {
            ident,
            title,
            source: citation_link,
            kind: "paper",
            body: &doc.body,
            meta: meta_v,
            verification: verification.clone(),
            integrity: integ.clone(),
            raw: Some(raw),
        },
        o.keep_raw.as_deref(),
    )?;
    let mut out = json!({
        "id": id,
        "title": title,
        "source": source,
        "citation": citation_link,
        "cite": cite,
        "words": doc.words(),
        "passages": doc.body.len(),
        "verification": ev,
        "integrity": integ,
    });
    if let Some(tv) = text_version {
        out["text_version"] = json!(tv);
    }
    // The same text stored under another identifier (a preprint and its
    // published DOI, say) is kept, but pointed out.
    let same: Option<i64> = db_conn
        .query_row(
            "SELECT id FROM docs WHERE digest = ?1 AND id != ?2 AND ident != ?3 ORDER BY id LIMIT 1",
            rusqlite::params![db::digest(&doc.body), id, ident],
            |r| r.get(0),
        )
        .ok();
    if let Some(other) = same {
        out["same_text_as"] = json!(other);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_parse() {
        let t = parse_ref("https://doi.org/10.1038/S41586-021-03819-2").unwrap();
        assert_eq!(t.doi, "10.1038/s41586-021-03819-2");
        let t = parse_ref("arXiv:1706.03762v7").unwrap();
        assert_eq!(t.arxiv, "1706.03762");
        assert_eq!(t.doi, "10.48550/arxiv.1706.03762");
        let t = parse_ref("https://arxiv.org/abs/1512.03385").unwrap();
        assert_eq!(t.arxiv, "1512.03385");
        let t = parse_ref("https://pmc.ncbi.nlm.nih.gov/articles/PMC7095063/").unwrap();
        assert_eq!(t.pmcid, "PMC7095063");
        assert!(parse_ref("attention is all you need").is_err());
    }
}
