//! Intake for niche and JavaScript pages that are not papers: trial
//! registries, chemical records, abstracts, theses, datasets, news pages.
//! Site APIs are used where they exist; otherwise the page itself is read,
//! its embedded data (JSON-LD, __NEXT_DATA__) is used, and a renderer runs
//! only when the page is a JavaScript shell and one was requested.

use std::sync::LazyLock;

use regex_lite::Regex;
use rusqlite::Connection;
use scraper::{ElementRef, Html, Node};
use serde_json::{json, Value};

use crate::db;
use crate::extract::{el_text, find_first, has_block_child, looks_like_jats, meta_all, pdf_doc, xml_doc, SKIP};
use crate::fetch::DOI_RE;
use crate::net::{check_url, citable_url, enc, host_of, miss, Client, R};
use crate::render::{self, Engine};
use crate::text::{clean, strip_markup, word_count};

static CHALLENGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)just a moment\.\.\.|cf-chl|checking your browser|verify you are human|are you a robot|captcha|request unsuccessful\. incapsula|access denied|pardon our interruption|enable javascript and cookies to continue").unwrap()
});
static JS_SHELL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)you need to enable javascript|please enable javascript|requires javascript|<div id="(?:root|app|__next)">\s*</div>|<noscript>[^<]*javascript"#).unwrap()
});
static NCT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(NCT\d{8})").unwrap());
static PMID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/(\d{1,9})/?$").unwrap());
static S2: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/paper/(?:[^/]+/)?([0-9a-f]{40})").unwrap());
static PUBCHEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/compound/([^/?#]+)").unwrap());
static OWID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^/grapher/([a-z0-9-]+)").unwrap());

#[derive(Default)]
pub struct Page {
    pub title: String,
    pub body: Vec<(String, String)>,
    pub via: String,
    pub doi: String,
    pub published: String,
    pub record: bool,
    pub raw: Vec<u8>,
}

fn s(v: &Value) -> String {
    match v {
        Value::String(x) => clean(x),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn push(body: &mut Vec<(String, String)>, label: &str, text: impl AsRef<str>) {
    let t = clean(text.as_ref());
    if !t.is_empty() {
        body.push((label.to_string(), t));
    }
}

// ---------- site adapters ----------

fn clinical_trial(c: &Client, nct: &str) -> R<Page> {
    let r = c.get(&format!("https://clinicaltrials.gov/api/v2/studies/{nct}"), false)?;
    let v: Value = serde_json::from_slice(&r.data).map_err(|e| crate::net::Miss(format!("ClinicalTrials.gov: {e}")))?;
    let p = &v["protocolSection"];
    let id = &p["identificationModule"];
    let mut body = Vec::new();
    push(&mut body, "Official title", s(&id["officialTitle"]));
    let st = &p["statusModule"];
    push(
        &mut body,
        "Status",
        format!(
            "Overall status: {}. Start: {}. Primary completion: {}. Completion: {}. Last update posted: {}.",
            s(&st["overallStatus"]),
            s(&st["startDateStruct"]["date"]),
            s(&st["primaryCompletionDateStruct"]["date"]),
            s(&st["completionDateStruct"]["date"]),
            s(&st["lastUpdatePostDateStruct"]["date"])
        ),
    );
    push(&mut body, "Sponsor", s(&p["sponsorCollaboratorsModule"]["leadSponsor"]["name"]));
    push(&mut body, "Brief summary", s(&p["descriptionModule"]["briefSummary"]));
    push(&mut body, "Detailed description", s(&p["descriptionModule"]["detailedDescription"]));
    let conds: Vec<String> = p["conditionsModule"]["conditions"].as_array().into_iter().flatten().map(s).collect();
    push(&mut body, "Conditions", conds.join("; "));
    let d = &p["designModule"];
    push(
        &mut body,
        "Design",
        format!(
            "Study type: {}. Phases: {}. Allocation: {}. Masking: {}. Enrollment: {} ({}).",
            s(&d["studyType"]),
            d["phases"].as_array().into_iter().flatten().map(s).collect::<Vec<_>>().join(", "),
            s(&d["designInfo"]["allocation"]),
            s(&d["designInfo"]["maskingInfo"]["masking"]),
            s(&d["enrollmentInfo"]["count"]),
            s(&d["enrollmentInfo"]["type"])
        ),
    );
    for arm in p["armsInterventionsModule"]["armGroups"].as_array().into_iter().flatten() {
        push(&mut body, "Arms", format!("{} ({}): {}", s(&arm["label"]), s(&arm["type"]), s(&arm["description"])));
    }
    for (key, label) in [("primaryOutcomes", "Primary outcomes"), ("secondaryOutcomes", "Secondary outcomes")] {
        for o in p["outcomesModule"][key].as_array().into_iter().flatten() {
            push(&mut body, label, format!("{} ({}). {}", s(&o["measure"]), s(&o["timeFrame"]), s(&o["description"])));
        }
    }
    push(&mut body, "Eligibility", s(&p["eligibilityModule"]["eligibilityCriteria"]));
    if v["hasResults"].as_bool() == Some(true) {
        push(&mut body, "Results", "Results are posted on ClinicalTrials.gov for this study.");
    }
    Ok(Page {
        title: format!("{} ({nct})", s(&id["briefTitle"])),
        body,
        via: "ClinicalTrials.gov API v2".into(),
        published: s(&st["lastUpdatePostDateStruct"]["date"]),
        record: true,
        raw: r.data,
        ..Default::default()
    })
}

fn pubchem(c: &Client, ident: &str) -> R<Page> {
    let base = "https://pubchem.ncbi.nlm.nih.gov/rest/pug/compound";
    let ident = percent_encoding::percent_decode_str(ident).decode_utf8_lossy().to_string();
    let ns = if ident.chars().all(|ch| ch.is_ascii_digit()) { "cid" } else { "name" };
    // PubChem renamed CanonicalSMILES/IsomericSMILES to ConnectivitySMILES/SMILES in 2025.
    let props = "Title,IUPACName,MolecularFormula,MolecularWeight,SMILES,ConnectivitySMILES,InChI,InChIKey,XLogP,ExactMass,TPSA";
    let r = c.get(&format!("{base}/{ns}/{}/property/{props}/JSON", enc(&ident)), false)?;
    let v: Value = serde_json::from_slice(&r.data).map_err(|e| crate::net::Miss(format!("PubChem: {e}")))?;
    let p = &v["PropertyTable"]["Properties"][0];
    let cid = s(&p["CID"]);
    if cid.is_empty() {
        return miss("PubChem: compound not found");
    }
    let mut body = Vec::new();
    let mut facts = Vec::new();
    for (k, label) in [
        ("IUPACName", "IUPAC name"),
        ("MolecularFormula", "Molecular formula"),
        ("MolecularWeight", "Molecular weight (g/mol)"),
        ("ExactMass", "Exact mass"),
        ("SMILES", "SMILES"),
        ("ConnectivitySMILES", "Connectivity SMILES"),
        ("IsomericSMILES", "SMILES"),
        ("CanonicalSMILES", "Connectivity SMILES"),
        ("InChI", "InChI"),
        ("InChIKey", "InChIKey"),
        ("XLogP", "XLogP"),
        ("TPSA", "Topological polar surface area"),
    ] {
        let x = s(&p[k]);
        if !x.is_empty() {
            facts.push(format!("{label}: {x}"));
        }
    }
    push(&mut body, "Computed properties", format!("PubChem CID {cid}. {}.", facts.join(". ")));
    let d = c.api(&format!("{base}/cid/{cid}/description/JSON"));
    for info in d["InformationList"]["Information"].as_array().into_iter().flatten() {
        let text = s(&info["Description"]);
        if !text.is_empty() {
            push(&mut body, "Description", format!("{text} (Source: {})", s(&info["DescriptionSourceName"])));
        }
    }
    let title = s(&p["Title"]);
    Ok(Page {
        title: if title.is_empty() { format!("PubChem CID {cid}") } else { format!("{title} (PubChem CID {cid})") },
        body,
        via: "PubChem PUG REST".into(),
        record: true,
        raw: r.data,
        ..Default::default()
    })
}

fn pubmed(c: &Client, pmid: &str) -> R<Page> {
    let r = c.get(&format!("https://eutils.ncbi.nlm.nih.gov/entrez/eutils/efetch.fcgi?db=pubmed&id={pmid}&retmode=xml"), false)?;
    let text = String::from_utf8_lossy(&r.data).to_string();
    let opts = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    let x = roxmltree::Document::parse_with_options(&text, opts).map_err(|e| crate::net::Miss(format!("PubMed XML: {e}")))?;
    let find = |name: &str| x.descendants().find(|n| n.has_tag_name(name));
    let all_text = |n: roxmltree::Node| clean(&n.descendants().filter(|d| d.is_text()).map(|d| d.text().unwrap_or("")).collect::<String>());
    let title = find("ArticleTitle").map(all_text).unwrap_or_default();
    if title.is_empty() {
        return miss("PubMed: record not found");
    }
    let mut body = Vec::new();
    let authors: Vec<String> = x
        .descendants()
        .filter(|n| n.has_tag_name("Author"))
        .filter_map(|a| {
            let last = a.children().find(|n| n.has_tag_name("LastName")).and_then(|n| n.text())?;
            let ini = a.children().find(|n| n.has_tag_name("Initials")).and_then(|n| n.text()).unwrap_or("");
            Some(format!("{last} {ini}"))
        })
        .collect();
    let journal = find("Title").map(all_text).unwrap_or_default();
    let year = find("PubDate").map(all_text).unwrap_or_default();
    push(&mut body, "Record", format!("{}. {journal}, {year}. PMID {pmid}.", authors.join(", ")));
    for ab in x.descendants().filter(|n| n.has_tag_name("AbstractText")) {
        let label = ab.attribute("Label").map(|l| format!("Abstract: {}", l.to_lowercase())).unwrap_or_else(|| "Abstract".into());
        push(&mut body, &label, all_text(ab));
    }
    let doi = x
        .descendants()
        .find(|n| (n.has_tag_name("ELocationID") || n.has_tag_name("ArticleId")) && n.attribute("EIdType").or(n.attribute("IdType")) == Some("doi"))
        .and_then(|n| n.text())
        .unwrap_or("")
        .to_lowercase();
    Ok(Page { title, body, via: "PubMed E-utilities".into(), doi, published: year, record: true, raw: r.data })
}

fn semantic_scholar(c: &Client, id: &str) -> R<Page> {
    let r = c.get(
        &format!("https://api.semanticscholar.org/graph/v1/paper/{id}?fields=title,abstract,authors,year,venue,externalIds,tldr"),
        false,
    )?;
    let v: Value = serde_json::from_slice(&r.data).map_err(|e| crate::net::Miss(format!("Semantic Scholar: {e}")))?;
    let title = s(&v["title"]);
    if title.is_empty() {
        return miss("Semantic Scholar: paper not found");
    }
    let mut body = Vec::new();
    let authors: Vec<String> = v["authors"].as_array().into_iter().flatten().map(|a| s(&a["name"])).collect();
    push(&mut body, "Record", format!("{}. {}, {}.", authors.join(", "), s(&v["venue"]), s(&v["year"])));
    push(&mut body, "Abstract", s(&v["abstract"]));
    push(&mut body, "TLDR (machine-generated by Semantic Scholar)", s(&v["tldr"]["text"]));
    Ok(Page {
        title,
        body,
        via: "Semantic Scholar Graph API".into(),
        doi: s(&v["externalIds"]["DOI"]).to_lowercase(),
        published: s(&v["year"]),
        record: true,
        raw: r.data,
    })
}

fn owid(c: &Client, slug: &str) -> R<Page> {
    let meta = c.api(&format!("https://ourworldindata.org/grapher/{slug}.metadata.json"));
    let r = c.get(&format!("https://ourworldindata.org/grapher/{slug}.csv?v=1&csvType=full&useColumnShortNames=false"), false)?;
    let csv = String::from_utf8_lossy(&r.data).to_string();
    let mut lines = csv.lines();
    let header: Vec<String> = lines.next().map(split_csv).unwrap_or_default();
    if header.len() < 4 || header[0] != "Entity" {
        return miss("Our World in Data: unexpected CSV layout");
    }
    let mut latest: std::collections::BTreeMap<String, (i64, Vec<String>)> = Default::default();
    let mut rows = 0;
    for line in lines {
        let f = split_csv(line);
        let Some(year) = f.get(2).and_then(|y| y.parse::<i64>().ok()) else { continue };
        rows += 1;
        let e = latest.entry(f[0].clone()).or_insert((i64::MIN, vec![]));
        if year >= e.0 {
            *e = (year, f[3..].to_vec());
        }
    }
    let mut body = Vec::new();
    let chart = &meta["chart"];
    push(&mut body, "Chart", format!("{}. {}", s(&chart["title"]), s(&chart["subtitle"])));
    for (name, col) in meta["columns"].as_object().into_iter().flatten() {
        push(
            &mut body,
            "Indicator",
            format!(
                "{name}: {} Unit: {}. Source: {}. Last updated: {}.",
                s(&col["descriptionShort"]),
                s(&col["unit"]),
                s(&col["citationShort"]),
                s(&col["lastUpdated"])
            ),
        );
    }
    let cols = &header[3..];
    let entries: Vec<String> = latest
        .iter()
        .map(|(ent, (y, vals))| {
            let v: Vec<String> = cols.iter().zip(vals).filter(|(_, v)| !v.is_empty()).map(|(c, v)| format!("{c} = {v}")).collect();
            format!("{ent} ({y}): {}", v.join("; "))
        })
        .collect();
    for chunk in entries.chunks(40) {
        push(&mut body, "Latest value per entity", chunk.join(". "));
    }
    push(&mut body, "Dataset size", format!("{rows} rows across {} entities; full CSV kept as the raw copy.", latest.len()));
    let title = s(&chart["title"]);
    Ok(Page {
        title: if title.is_empty() { slug.to_string() } else { title },
        body,
        via: "Our World in Data grapher CSV and metadata".into(),
        record: true,
        raw: r.data,
        ..Default::default()
    })
}

fn split_csv(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut q = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if q && chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            '"' => q = !q,
            ',' if !q => out.push(std::mem::take(&mut cur)),
            _ => cur.push(ch),
        }
    }
    out.push(cur);
    out
}

fn adapter(c: &Client, url: &url::Url) -> Option<R<Page>> {
    let host = url.host_str().unwrap_or("").trim_start_matches("www.");
    let path = url.path();
    match host {
        "clinicaltrials.gov" => NCT.captures(url.as_str()).map(|m| clinical_trial(c, &m[1])),
        "pubchem.ncbi.nlm.nih.gov" => PUBCHEM.captures(path).map(|m| pubchem(c, &m[1])),
        "pubmed.ncbi.nlm.nih.gov" => PMID.captures(path).map(|m| pubmed(c, &m[1])),
        "semanticscholar.org" => S2.captures(path).map(|m| semantic_scholar(c, &m[1])),
        "ourworldindata.org" => OWID.captures(path).map(|m| owid(c, &m[1])),
        _ => None,
    }
}

// ---------- generic page reading ----------

/// Long text strings inside embedded JSON (JSON-LD, __NEXT_DATA__).
fn json_texts(v: &Value, key: &str, out: &mut Vec<(String, String)>, depth: u8) {
    if depth > 12 || out.len() > 400 {
        return;
    }
    match v {
        Value::String(t) => {
            let t = strip_markup(t);
            if word_count(&t) >= 20 && !t.contains("function(") && !out.iter().any(|(_, x)| *x == t) {
                out.push((key.to_string(), t));
            }
        }
        Value::Array(a) => a.iter().for_each(|x| json_texts(x, key, out, depth + 1)),
        Value::Object(o) => {
            for (k, x) in o {
                let label = if matches!(k.as_str(), "articleBody" | "description" | "abstract" | "text" | "body") { k.as_str() } else { key };
                json_texts(x, label, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn embedded(doc: &Html) -> (Vec<(String, String)>, String, String) {
    let mut out = Vec::new();
    let mut published = String::new();
    let mut doi = String::new();
    for n in doc.root_element().descendants() {
        let Node::Element(el) = n.value() else { continue };
        if el.name() != "script" {
            continue;
        }
        let is_ld = el.attr("type") == Some("application/ld+json");
        let is_next = el.attr("id") == Some("__NEXT_DATA__");
        if !(is_ld || is_next) {
            continue;
        }
        let Some(er) = ElementRef::wrap(n) else { continue };
        let raw: String = er.text().collect();
        let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue };
        if is_ld {
            for k in ["datePublished", "dateModified", "dateCreated"] {
                if published.is_empty() {
                    published = s(&v[k]);
                }
            }
            let id = s(&v["identifier"]);
            if DOI_RE.is_match(id.trim_start_matches("https://doi.org/")) {
                doi = id.trim_start_matches("https://doi.org/").to_lowercase();
            }
        }
        json_texts(&v, if is_ld { "Structured data" } else { "Page data" }, &mut out, 0);
    }
    (out, published, doi)
}

struct Walk {
    label: String,
    out: Vec<(String, String)>,
}

fn walk(e: ElementRef, w: &mut Walk) {
    for child in e.children() {
        let Some(ce) = ElementRef::wrap(child) else { continue };
        let tag = ce.value().name();
        if SKIP.contains(&tag) || tag == "header" {
            continue;
        }
        let cls = ce.value().attr("class").unwrap_or("").to_lowercase();
        if ["cookie", "banner", "newsletter", "share", "breadcrumb", "related", "advert", "sidebar", "menu"].iter().any(|x| cls.contains(x)) {
            continue;
        }
        // Label/value rows ("Molecular Weight" | "180.16 g/mol") built from divs or
        // table cells carry facts in too few words for the passage rules below.
        if let Some(fact) = label_value(ce) {
            let label = if w.label.is_empty() { "Facts".to_string() } else { w.label.clone() };
            w.out.push((label, fact));
            continue;
        }
        match tag {
            "h1" | "h2" | "h3" | "h4" => w.label = el_text(ce),
            "p" | "li" | "dd" | "blockquote" | "pre" | "td" => {
                let t = el_text(ce);
                if word_count(&t) >= 4 {
                    let label = if w.label.is_empty() { "Text".to_string() } else { w.label.clone() };
                    w.out.push((label, t));
                }
            }
            "div" | "span" if !has_block_child(ce) => {
                let t = el_text(ce);
                if word_count(&t) >= 12 {
                    let label = if w.label.is_empty() { "Text".to_string() } else { w.label.clone() };
                    w.out.push((label, t));
                }
            }
            _ => walk(ce, w),
        }
    }
}

fn label_value(e: ElementRef) -> Option<String> {
    let tag = e.value().name();
    if !matches!(tag, "div" | "tr" | "dl") {
        return None;
    }
    let kids: Vec<ElementRef> = e.children().filter_map(ElementRef::wrap).collect();
    if kids.len() != 2 {
        return None;
    }
    let (k, v) = (el_text(kids[0]), el_text(kids[1]));
    let (kw, vw) = (word_count(&k), word_count(&v));
    let label_like = (1..=6).contains(&kw) && !k.ends_with('.') && !has_block_child(kids[0]);
    let first = kids[0].value().name();
    let heading = matches!(first, "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
    (label_like && !heading && (1..=40).contains(&vw) && first != "a").then(|| format!("{}: {v}", k.trim_end_matches(':')))
}

/// Merge short neighbouring passages under one label so the index has
/// sensible passage sizes.
fn merge(body: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (k, t) in body {
        match out.last_mut() {
            Some((lk, lt)) if *lk == k && word_count(lt) < 120 => {
                lt.push(' ');
                lt.push_str(&t);
            }
            _ => out.push((k, t)),
        }
    }
    out
}

pub fn read_html(data: &[u8]) -> (Page, bool) {
    let text = String::from_utf8_lossy(data);
    let doc = Html::parse_document(&text);
    let mut p = Page { via: "page HTML".into(), ..Default::default() };
    p.title = meta_all(&doc, "citation_title").into_iter().next().unwrap_or_default();
    if p.title.is_empty() {
        p.title = doc
            .root_element()
            .descendants()
            .find_map(|n| match n.value() {
                Node::Element(el) if el.name() == "meta" && el.attr("property") == Some("og:title") => el.attr("content").map(clean),
                _ => None,
            })
            .unwrap_or_default();
    }
    if p.title.is_empty() {
        p.title = find_first(&doc, |el| el.name() == "title").map(el_text).unwrap_or_default();
    }
    p.doi = meta_all(&doc, "citation_doi").into_iter().next().unwrap_or_default().to_lowercase();
    p.published = meta_all(&doc, "citation_publication_date")
        .into_iter()
        .chain(meta_all(&doc, "citation_date"))
        .chain(meta_all(&doc, "dc.date"))
        .next()
        .unwrap_or_default();
    let root = find_first(&doc, |el| el.name() == "article")
        .or_else(|| find_first(&doc, |el| el.name() == "main" || el.attr("role") == Some("main")))
        .or_else(|| find_first(&doc, |el| el.name() == "body"))
        .unwrap_or_else(|| doc.root_element());
    let mut w = Walk { label: String::new(), out: vec![] };
    walk(root, &mut w);
    let mut body = merge(w.out);
    let (emb, published, doi) = embedded(&doc);
    if p.published.is_empty() {
        p.published = published;
    }
    if p.doi.is_empty() {
        p.doi = doi;
    }
    let page_words: usize = body.iter().map(|(_, t)| word_count(t)).sum();
    let emb_words: usize = emb.iter().map(|(_, t)| word_count(t)).sum();
    if emb_words > page_words {
        body = emb;
        p.via = "data embedded in the page".into();
    } else {
        for (k, t) in emb {
            if !body.iter().any(|(_, b)| b.contains(&t[..t.len().min(80)])) && k != "Page data" {
                body.push((k, t));
            }
        }
    }
    let words: usize = body.iter().map(|(_, t)| word_count(t)).sum();
    let head = &text[..text.len().min(200_000)];
    let shell = words < 150 && (JS_SHELL.is_match(head) || head.matches("<script").count() >= 8);
    let abstract_or_meta = meta_all(&doc, "description").into_iter().chain(meta_all(&doc, "citation_abstract")).next();
    if body.is_empty() {
        if let Some(d) = abstract_or_meta {
            push(&mut body, "Description (from page metadata)", d);
        }
    }
    p.body = body;
    (p, shell)
}

fn check_page(p: &Page, raw: &[u8]) -> R<()> {
    let words: usize = p.body.iter().map(|(_, t)| word_count(t)).sum();
    let head = String::from_utf8_lossy(&raw[..raw.len().min(20_000)]).to_string();
    if words < 200 && (CHALLENGE.is_match(&p.title) || CHALLENGE.is_match(&head)) {
        return miss("the site served a bot check or access-denied page, not the content");
    }
    let min = if p.record { 25 } else { 60 };
    if words < min {
        return miss(format!("only {words} words of content found"));
    }
    Ok(())
}

pub struct PageOpts {
    pub url: String,
    pub engine: Engine,
    pub keep_raw: Option<String>,
}

pub fn page(c: &Client, dbc: &mut Connection, o: &PageOpts) -> R<Value> {
    let u = check_url(&o.url)?;
    let mut rendered_by = "none";
    let p = match adapter(c, &u) {
        Some(Ok(p)) => p,
        Some(Err(e)) => {
            c.note(&o.url, &format!("site API: {}", e.0));
            read_generic(c, &o.url, &o.engine, &mut rendered_by)?
        }
        None => read_generic(c, &o.url, &o.engine, &mut rendered_by)?,
    };
    check_page(&p, &p.raw)?;
    let link = citable_url(&o.url);
    let title = if p.title.is_empty() { link.clone() } else { clean(&p.title) };
    let words: usize = p.body.iter().map(|(_, t)| word_count(t)).sum();
    let mut meta = json!({
        "url": link,
        "site": host_of(&o.url),
        "published": if p.published.is_empty() { Value::Null } else { json!(p.published) },
        "peer_reviewed": false,
        "cite": format!("{title}. {}. {link} (retrieved {})", host_of(&o.url), &crate::text::now_iso()[..10]),
    });
    if !p.doi.is_empty() && DOI_RE.is_match(&p.doi) {
        meta["doi"] = json!(p.doi);
    }
    let verification = json!({"source": p.via, "rendered_by": rendered_by, "words": words, "checks": ["not a bot check or access-denied page", "enough content"]});
    let id = db::store(
        dbc,
        &db::Entry {
            ident: &link,
            title: &title,
            source: &link,
            kind: "page",
            body: &p.body,
            meta: meta.clone(),
            verification: verification.clone(),
            integrity: json!({"status": "not applicable (web page)"}),
            raw: Some(&p.raw),
        },
        o.keep_raw.as_deref(),
    )?;
    let mut out = json!({
        "id": id,
        "title": title,
        "kind": "web page (not peer reviewed)",
        "citation": link,
        "source": p.via,
        "rendered_by": rendered_by,
        "words": words,
        "passages": p.body.len(),
    });
    if let Some(d) = meta.get("doi") {
        out["doi"] = d.clone();
        out["note"] = json!(format!("this page describes a scholarly work; fetch {} stores the verified paper", d.as_str().unwrap_or("")));
    }
    Ok(out)
}

fn read_generic(c: &Client, url: &str, engine: &Engine, rendered_by: &mut &'static str) -> R<Page> {
    let r = c.get(url, false);
    let (mut p, shell, final_url) = match r {
        Ok(r) if r.data.starts_with(b"%PDF-") => {
            let d = pdf_doc(&r.data)?;
            return Ok(Page { title: d.title, body: d.body, via: "PDF".into(), raw: r.data, ..Default::default() });
        }
        Ok(r) if looks_like_jats(&r.data, &r.content_type) => {
            let d = xml_doc(&r.data)?;
            return Ok(Page { title: d.title, body: d.body, via: "JATS XML".into(), doi: d.doi, raw: r.data, ..Default::default() });
        }
        Ok(r) => {
            let (mut p, shell) = read_html(&r.data);
            p.raw = r.data;
            (p, shell || r.status == 403 || r.status == 202, r.final_url)
        }
        Err(e) => {
            if matches!(engine, Engine::None) {
                return Err(e);
            }
            c.note(url, &e.0);
            (Page::default(), true, url.to_string())
        }
    };
    // A thin page with a declared PDF (theses, repository records): read the PDF.
    let words: usize = p.body.iter().map(|(_, t)| word_count(t)).sum();
    if words < 300 && !p.raw.is_empty() {
        let doc = Html::parse_document(&String::from_utf8_lossy(&p.raw));
        if let Some(pdf) = meta_all(&doc, "citation_pdf_url").into_iter().next() {
            if let Some(abs) = url::Url::parse(&final_url).ok().and_then(|b| b.join(&pdf).ok()) {
                match c.get(abs.as_str(), false) {
                    Ok(r) if r.data.starts_with(b"%PDF-") => match pdf_doc(&r.data) {
                        Ok(d) if d.words() > words => {
                            p.body = d.body;
                            p.via = "PDF declared by the page".into();
                            p.raw = r.data;
                            return Ok(p);
                        }
                        Ok(_) => {}
                        Err(e) => c.note(abs.as_str(), &e.0),
                    },
                    Ok(_) => c.note(abs.as_str(), "declared PDF link did not return a PDF"),
                    Err(e) => c.note(abs.as_str(), &e.0),
                }
            }
        }
    }
    let blocked = check_page(&p, &p.raw).is_err();
    if shell || blocked {
        if matches!(engine, Engine::None) {
            if shell {
                return miss("this page builds its content with JavaScript; rerun with --render lightpanda or --render obscura (local), or --render firecrawl (hosted)");
            }
            return check_page(&p, &p.raw).map(|_| p);
        }
        let html = render::render(c, url, engine)?;
        let (mut rp, _) = read_html(&html);
        rp.raw = html;
        rp.via = format!("{} after rendering", rp.via);
        *rendered_by = engine.name();
        return Ok(rp);
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_quotes() {
        assert_eq!(split_csv(r#"a,"b, c","d ""e""",1"#), ["a", "b, c", "d \"e\"", "1"]);
    }

    #[test]
    fn shell_detected_and_embedded_used() {
        let shell = r#"<html><head><title>App</title></head><body><div id="root"></div><script src="a.js"></script></body></html>"#;
        let (p, is_shell) = read_html(shell.as_bytes());
        assert!(is_shell);
        assert!(p.body.is_empty());
        let long = "Sea level rise is accelerating along the coast according to tide gauge records collected over many decades by the agency. ".repeat(3);
        let next = format!(r#"<html><body><div id="__next"></div><script id="__NEXT_DATA__" type="application/json">{{"props":{{"pageProps":{{"story":{{"body":"{long}"}}}}}}}}</script></body></html>"#);
        let (p, _) = read_html(next.as_bytes());
        assert_eq!(p.via, "data embedded in the page");
        assert!(p.body[0].1.contains("tide gauge"));
    }

    #[test]
    fn label_value_rows_kept() {
        let html = format!(
            "<html><body><main><p>{}</p><div><div>Molecular Weight</div><div><div>180.16 g/mol</div></div></div><table><tr><th>XLogP</th><td>1.2</td></tr></table><div><h2>Uses</h2><p>Pain relief.</p></div></main></body></html>",
            "Aspirin is a widely used medicine with a long history. ".repeat(12)
        );
        let (p, _) = read_html(html.as_bytes());
        let all: Vec<&str> = p.body.iter().map(|(_, t)| t.as_str()).collect();
        assert!(all.iter().any(|t| t.contains("Molecular Weight: 180.16 g/mol")), "{all:?}");
        assert!(all.iter().any(|t| t.contains("XLogP: 1.2")), "{all:?}");
    }

    #[test]
    fn challenge_rejected() {
        let p = Page { title: "Just a moment...".into(), body: vec![("Text".into(), "Checking your browser before accessing".into())], ..Default::default() };
        assert!(check_page(&p, b"<title>Just a moment...</title>").is_err());
    }
}
