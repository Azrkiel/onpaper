//! Standards bodies other than ISO: where each publishes its catalogue, read
//! the edition and status from the body's own pages or API. Paid standards
//! are status-only: their text is sold, and onpaper never retrieves it.
//!
//! - ASME: the product API its catalogue listing calls in the background
//!   (current edition), then the data embedded in the catalogue page (earlier
//!   editions). If the API fails, the page is found through ASME's sitemap,
//!   and a JavaScript renderer is used only when a page lacks its data.
//! - IEC: the webstore's own search API.
//! - GB (China): std.samr.gov.cn (national standards information) and
//!   openstd.samr.gov.cn (the public reading service).
//! - DIN: DIN Media product pages, found through its sitemap.
//! - BSI: BSI Knowledge product pages, found by title.
//! - CEN: its site disallows automated access (robots.txt), so nothing is
//!   fetched; EN adoptions can be checked through DIN or BSI.
//! - NIST: Crossref holds NIST's technical series (DOI prefix 10.6028); the
//!   text is free and `fetch` reads it.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use regex_lite::Regex;
use serde_json::{Value, json};

use crate::meta::CROSSREF;
use crate::net::{Client, Miss, R, enc, miss};
use crate::render::{self, Engine};
use crate::text::clean;

const MAX_AGE: Duration = Duration::from_secs(7 * 86_400);
const ASME_SITEMAP: &str = "https://www.asme.org/sitemap.xml";
const ASME_PAGE: &str = "https://www.asme.org/codes-standards/find-codes-standards/";
const ASME_API: &str =
    "https://www.asme.org/api/products?type=Codes-Standards&page=1&perPage=10&sortBy=relevance&sortByDir=desc&fullDesignator=";
const IEC_API: &str = "https://webstore-search-api.iec.ch/api/search";
const SAMR_QUERY: &str = "https://std.samr.gov.cn/gb/search/gbQueryPage";
const SAMR_DETAIL: &str = "https://std.samr.gov.cn/gb/search/gbDetailed?id=";
const OPENSTD: &str = "https://openstd.samr.gov.cn/bzgk/std/newGbInfo?hcno=";
const DIN_SITEMAPS: &str = "https://www.dinmedia.de/service-sitemap-dinmedia-en-sitemap_index.xml";
const BSI_PRODUCT: &str = "https://knowledge.bsigroup.com/products/";
const CEN_SEARCH: &str = "https://standards.cencenelec.eu/dyn/www/f?p=CEN:105::RESET::::";

/// Which body a designation belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Body {
    Iso,
    Asme,
    Iec,
    Gb,
    Din,
    Bsi,
    Cen,
    Nist,
    /// ASTM, SAE, IEEE and others with no catalogue onpaper reads.
    Other,
}

impl Body {
    pub fn name(self) -> &'static str {
        match self {
            Body::Iso => "ISO",
            Body::Asme => "ASME",
            Body::Iec => "IEC",
            Body::Gb => "SAC (China)",
            Body::Din => "DIN",
            Body::Bsi => "BSI",
            Body::Cen => "CEN",
            Body::Nist => "NIST",
            Body::Other => "other",
        }
    }
}

/// Normalise a designation and name its body. "STEP AP242" and "AP 242"
/// become ISO 10303-242; a bare "Y14.5" is ASME's.
pub fn classify(s: &str) -> (Body, String) {
    let up = clean(&s.trim().to_uppercase().replace(['\u{2013}', '\u{2014}'], "-"));
    static AP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:STEP\s+)?AP\s?(\d{3})\b").unwrap());
    if let Some(m) = AP.captures(&up) {
        return (Body::Iso, format!("ISO 10303-{}", &m[1]));
    }
    let up = if up.starts_with("Y14.") || up.starts_with("B89.") || up.starts_with("B5.") || up.starts_with("B46.") {
        format!("ASME {up}")
    } else {
        up
    };
    let body = if up.starts_with("ISO") {
        Body::Iso
    } else if up.starts_with("ASME") || up.starts_with("ANSI/ASME") {
        Body::Asme
    } else if up.starts_with("IEC") {
        Body::Iec
    } else if up.starts_with("GB") {
        Body::Gb
    } else if up.starts_with("DIN") {
        Body::Din
    } else if up.starts_with("BS ") || up.starts_with("BS-") || up.starts_with("PD ") {
        Body::Bsi
    } else if up.starts_with("EN ") || up.starts_with("CEN") {
        Body::Cen
    } else if up.starts_with("NIST") || up.starts_with("FIPS") || up.starts_with("NISTIR") {
        Body::Nist
    } else {
        Body::Other
    };
    (body, up)
}

/// Standard designations cited in a text, with how often each occurs.
pub fn designations_in(text: &str) -> Vec<(String, usize)> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:\b(?:ISO(?:/IEC|/TS|/TR|/PAS)?|IEC(?:/TS|/TR)?)\s?\d{2,5}(?:-\d{1,3}){0,2}(?::\d{4})?",
            r"|\bASME\s+[YB]\d{1,3}(?:\.\d{1,3}){1,2}M?(?:-\d{4})?",
            r"|\bY14\.\d{1,3}(?:\.\d)?M?(?:-\d{4})?",
            r"|\bGB(?:/T|/Z)?\s?\d{3,5}(?:\.\d{1,2})?(?:-\d{4})?",
            r"|\bDIN(?:\s+EN)?(?:\s+ISO)?\s\d{3,5}(?:-\d{1,3})?",
            r"|\bBS(?:\s+EN)?(?:\s+ISO)?\s\d{3,5}(?:-\d{1,3})?(?::\d{4})?",
            r"|\bEN(?:\s+ISO)?\s\d{3,5}(?:-\d{1,3})?(?::\d{4})?",
            r"|\bNIST\s(?:SP|IR|AMS|TN|GCR)\s?\d{2,4}(?:[-.]\d{1,4}){0,2}(?:r\d)?",
            r"|\bFIPS\s(?:PUB\s)?\d{2,3}(?:-\d)?",
            r"|\b(?:STEP\s)?AP\s?2(?:03|14|42)\b)",
        ))
        .unwrap()
    });
    let mut out: Vec<(String, usize)> = Vec::new();
    for m in RE.find_iter(text) {
        let (body, d) = classify(m.as_str());
        // "EN ISO 1101" names the ISO standard, so ISO's catalogue is the one to ask.
        let d = if body == Body::Cen && d.starts_with("EN ISO ") { d[3..].to_string() } else { d };
        let d = clean(&d);
        match out.iter_mut().find(|(x, _)| *x == d) {
            Some((_, n)) => *n += 1,
            None => out.push((d, 1)),
        }
    }
    // A bare base ("ISO 1101") already counted with a year ("ISO 1101:2017") is the same standard.
    out
}

/// Options for a standard lookup.
#[derive(Default, Clone)]
pub struct Opts {
    pub refresh: bool,
    /// Renderer for catalogue pages that need JavaScript (ASME only, and only as a fallback).
    pub engine: Engine,
    /// The standard's title, for BSI, whose page addresses carry titles.
    pub title: Option<String>,
}

/// Edition and status of a standard from its body's own catalogue.
pub fn standard(c: &Client, db: &str, designation: &str, o: &Opts) -> R<Value> {
    let (body, d) = classify(designation);
    match body {
        Body::Iso => crate::standards::iso(c, db, &d, o.refresh),
        Body::Asme => asme(c, db, &d, &o.engine, o.refresh),
        Body::Iec => iec(c, &d),
        Body::Gb => gb(c, &d),
        Body::Din => din(c, db, &d, o.refresh),
        Body::Bsi => bsi(c, db, &d, o.title.as_deref(), o.refresh),
        Body::Cen => Ok(cen_via_din(c, db, &d, o.refresh)),
        Body::Nist => nist(c, &d),
        Body::Other => miss(format!(
            "{d}: onpaper reads the catalogues of ISO, ASME, IEC, China's GB, DIN, BSI and NIST; for others (ASTM, SAE, IEEE and so on) use `page URL` on the publisher's page"
        )),
    }
}

/// "ISO 1101:2017" -> "ISO 1101"; "ASME Y14.5-2018" -> "ASME Y14.5".
fn base_of(d: &str) -> String {
    let b = d.split(':').next().unwrap_or(d);
    with_year(b, '-').0
}

/// Look up every standard cited in a stored document's text.
pub fn cited_standards(c: &Client, db: &str, doc: &crate::db::Stored, limit: usize, o: &Opts) -> Value {
    let text: String = doc.passages.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join("\n");
    let mut found = designations_in(&text);
    // A bare "ISO 1101" next to "ISO 1101:2017" is the same standard: count it with the dated one.
    let dated: Vec<String> = found.iter().filter(|(d, _)| base_of(d) != *d).map(|(d, _)| d.clone()).collect();
    let mut merged: Vec<(String, usize)> = Vec::new();
    for (d, n) in found.drain(..) {
        let target = if base_of(&d) == d { dated.iter().find(|x| base_of(x) == d).cloned().unwrap_or(d) } else { d };
        match merged.iter_mut().find(|(x, _)| *x == target) {
            Some((_, m)) => *m += n,
            None => merged.push((target, n)),
        }
    }
    merged.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let total = merged.len();
    let mut items = Vec::new();
    for (d, n) in merged.into_iter().take(limit) {
        let mut item = json!({"designation": d, "mentions": n, "body": classify(&d).0.name()});
        match standard(c, db, &d, &Opts { title: None, ..o.clone() }) {
            Ok(v) => {
                // ISO's record nests status and reference under "asked" and "current".
                let pick = |k: &str| if v[k].is_object() { v[k]["reference"].clone() } else { v[k].clone() };
                item["status"] = if v["asked"].is_object() { v["asked"]["status"].clone() } else { v["status"].clone() };
                item["current"] = pick("current");
                item["title"] = if v["title"].is_null() { v["current"]["title"].clone() } else { v["title"].clone() };
                for k in ["note", "access", "link", "source_type"] {
                    if !v[k].is_null() {
                        item[k] = v[k].clone();
                    }
                }
                if item["link"].is_null() {
                    item["link"] = v["current"]["link"].clone();
                }
                if item["source_type"].is_null() {
                    item["source_type"] = json!("standard");
                }
            }
            Err(e) => item["error"] = json!(e.0),
        }
        items.push(item);
    }
    json!({
        "document": doc.title,
        "ident": doc.ident,
        "standards_found": total,
        "checked": items.len(),
        "standards": items,
        "note": "Designations are matched by pattern in the stored text; a mention is not necessarily a claim of conformance. Paid standards are status-only.",
    })
}

// ---------------------------------------------------------------------------
// Shared helpers

/// Text of an HTML page with tags replaced by '|', scripts and styles removed.
pub fn page_text(html: &str) -> String {
    static DROP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<script.*?</script>|<style.*?</style>").unwrap());
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
    static BARS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:\|\s*)+").unwrap());
    let t = DROP.replace_all(html, " ");
    let t = TAG.replace_all(&t, "|");
    // Entities decoded; non-breaking spaces (DIN, BSI) become plain spaces.
    let t = crate::text::strip_markup(&t.replace('|', "\u{1}")).replace('\u{1}', "|").replace('\u{a0}', " ");
    BARS.replace_all(&clean(&t), "|").to_string()
}

/// The text after `label` in a '|'-separated page text, up to the next bar.
fn field_after(text: &str, label: &str) -> Option<String> {
    let i = text.find(label)? + label.len();
    let rest = text[i..].trim_start_matches(['|', ' ', ':', '：']);
    let v = rest.split('|').next()?.trim();
    (!v.is_empty()).then(|| v.to_string())
}

fn cache_dir(db: &str) -> PathBuf {
    Path::new(db)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf()
}

fn fresh(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < MAX_AGE)
}

/// A list of URLs kept next to the database for a week.
fn cached_list(db: &str, name: &str, refresh: bool, build: impl FnOnce() -> R<Vec<String>>) -> R<Vec<String>> {
    let path = cache_dir(db).join(name);
    if !refresh
        && fresh(&path)
        && let Ok(s) = std::fs::read_to_string(&path)
    {
        return Ok(s.lines().map(String::from).collect());
    }
    match build() {
        Ok(list) => {
            let _ = std::fs::write(&path, list.join("\n"));
            Ok(list)
        }
        Err(e) => match std::fs::read_to_string(&path) {
            Ok(s) => Ok(s.lines().map(String::from).collect()),
            Err(_) => Err(e),
        },
    }
}

fn locs(xml: &str) -> Vec<String> {
    static LOC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<loc>\s*([^<\s]+)\s*</loc>").unwrap());
    LOC.captures_iter(xml).map(|c| c[1].replace(":443/", "/")).collect()
}

fn gunzip(data: &[u8]) -> Vec<u8> {
    if data.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        if std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(data), &mut out).is_ok() {
            return out;
        }
    }
    data.to_vec()
}

fn status_only(seller: &str) -> Value {
    json!(format!("status only: the text is sold by {seller}; onpaper does not retrieve it"))
}

fn with_year(base: &str, sep: char) -> (String, Option<String>) {
    // "ASME Y14.5-2018" -> ("ASME Y14.5", "2018"); "GB/T 1182-2018" likewise.
    match base.rsplit_once(sep) {
        Some((b, y)) if y.len() == 4 && y.chars().all(|c| c.is_ascii_digit()) => (b.trim().to_string(), Some(y.to_string())),
        _ => (base.trim().to_string(), None),
    }
}

// ---------------------------------------------------------------------------
// ASME

#[derive(Debug, Default, PartialEq)]
pub struct AsmeData {
    pub designator: String,
    pub title: String,
    pub editions: Vec<String>,
    pub display: Vec<(String, String)>,
    pub pages: Vec<(String, String)>,
    pub stabilized: Option<i64>,
}

/// The product data ASME embeds in a catalogue page.
pub fn asme_data(html: &str) -> Option<AsmeData> {
    static ED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""Editions":\[([^\]]*)\]"#).unwrap());
    static DISP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""DisplayYears":\{([^}]*)\}"#).unwrap());
    static DES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""FullDesignator":\["([^"]+)""#).unwrap());
    static TITLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""Title":"([^"]+)""#).unwrap());
    static PAGES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""Pages":"(\d+)"(?:,"ISBN":"[^"]*")?,"DisplayYear":(\d{4})"#).unwrap());
    static STAB: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""StabilizationYear":(\d{4})"#).unwrap());
    static PAIR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""(\d{4})":"([^"]*)""#).unwrap());
    static STR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""([^"]+)""#).unwrap());
    let eds = ED.captures(html)?;
    let mut editions: Vec<String> = STR.captures_iter(&eds[1]).map(|c| c[1].to_string()).collect();
    editions.sort();
    editions.reverse();
    let display = DISP
        .captures(html)
        .map(|c| PAIR.captures_iter(&c[1]).map(|p| (p[1].to_string(), p[2].to_string())).collect())
        .unwrap_or_default();
    let mut pages: Vec<(String, String)> = Vec::new();
    for c in PAGES.captures_iter(html) {
        if !pages.iter().any(|(y, _)| *y == c[2]) {
            pages.push((c[2].to_string(), c[1].to_string()));
        }
    }
    Some(AsmeData {
        designator: DES.captures(html).map(|c| c[1].to_string()).unwrap_or_default(),
        title: TITLE.captures(html).map(|c| c[1].to_string()).unwrap_or_default(),
        editions,
        display,
        pages,
        stabilized: STAB.captures(html).and_then(|c| c[1].parse().ok()).filter(|y: &i64| *y > 0),
    })
}

/// The current edition from ASME's product API (the address its catalogue
/// listing loads in the background), as catalogue data plus the page address.
pub fn asme_api_data(v: &Value, base: &str) -> Option<(AsmeData, String)> {
    let rows = v["results"].as_array()?;
    let mut hits: Vec<&Value> = rows
        .iter()
        .filter(|r| r["FullDesignator"].as_str().is_some_and(|d| d.trim().eq_ignore_ascii_case(base)))
        .collect();
    hits.sort_by_key(|r| !r["IsPrimaryProduct"].as_bool().unwrap_or(false));
    let r = hits.first()?;
    let num = |k: &str| r[k].as_i64().or_else(|| r[k].as_str().and_then(|x| x.parse().ok())).filter(|y| *y > 0);
    let year = num("DesignatorYear").or_else(|| num("DisplayYear"))?.to_string();
    let label = match num("ReaffirmationYear") {
        Some(ry) => format!("{year} (R{ry})"),
        None => year.clone(),
    };
    let path = r["WebsiteProductGrouping"]["URL"].as_str().or(r["ProductURL"].as_str())?;
    let path = path.split('?').next().unwrap_or(path);
    let url = if path.starts_with("http") { path.to_string() } else { format!("https://www.asme.org{path}") };
    let pages = r["Pages"].as_str().map(String::from).or_else(|| r["Pages"].as_i64().map(|p| p.to_string()));
    Some((
        AsmeData {
            designator: r["FullDesignator"].as_str().unwrap_or(base).trim().to_string(),
            title: r["Title"].as_str().unwrap_or("").to_string(),
            editions: vec![year.clone()],
            display: vec![(year.clone(), label)],
            pages: pages.map(|p| vec![(year, p)]).unwrap_or_default(),
            stabilized: None,
        },
        url,
    ))
}

pub fn asme(c: &Client, db: &str, designation: &str, engine: &Engine, refresh: bool) -> R<Value> {
    let d = designation.trim_start_matches("ANSI/").trim_start_matches("ASME").trim();
    let (base, year) = with_year(d, '-');
    let base = base.to_uppercase();
    if base.len() < 3 {
        return miss("give an ASME designation such as ASME Y14.5 or ASME Y14.41-2019");
    }
    // 1. ASME's product API: the current edition, without a page or a browser.
    let api = c.api(&format!("{ASME_API}{}", enc(&base)));
    let from_api = asme_api_data(&api, &base);
    if let Some((current, url)) = &from_api {
        // 2. Earlier editions are only in the catalogue page's embedded data.
        let page = c.get(url, false).ok().and_then(|r| asme_data(&String::from_utf8_lossy(&r.data)));
        let mut v = match page.filter(|a| a.designator.eq_ignore_ascii_case(&base)) {
            Some(full) => asme_value(&full, &base, year.as_deref(), url),
            None => {
                let mut v = asme_value(current, &base, year.as_deref(), url);
                v["note"] = json!("ASME's product API gives the current edition only; its catalogue page, which lists earlier editions, could not be read");
                v
            }
        };
        v["source"] = json!("ASME product API and catalogue page (asme.org)");
        return Ok(v);
    }
    if !api["results"].is_array() {
        c.note(ASME_API, "ASME's product API did not answer; using its sitemap and pages");
    }
    // 3. Fallback: find the page through ASME's sitemap; render it only if it lacks its data.
    let urls = cached_list(db, "asme_standards.txt", refresh, || {
        let r = c.get(ASME_SITEMAP, false)?;
        let all = locs(&String::from_utf8_lossy(&r.data));
        Ok(all.into_iter().filter(|u| u.starts_with(ASME_PAGE)).collect())
    })?;
    let prefix = format!("{ASME_PAGE}{}-", base.to_lowercase().replace('.', "-"));
    let mut cands: Vec<&String> = urls.iter().filter(|u| u.starts_with(&prefix)).collect();
    // A metric "M" designation can be listed without it, and the other way round.
    if cands.is_empty() {
        let alt = if let Some(b) = base.strip_suffix('M') { b.to_lowercase() } else { format!("{}m", base.to_lowercase()) };
        let alt = format!("{ASME_PAGE}{}-", alt.replace('.', "-"));
        cands = urls.iter().filter(|u| u.starts_with(&alt)).collect();
    }
    // Shorter slugs first: "y14-5-dimensioning..." before "y14-5-1-...".
    cands.sort_by_key(|u| (u.len(), (*u).clone()));
    if cands.is_empty() {
        return miss(format!(
            "ASME {base} is not in ASME's catalogue (sitemap); it may be withdrawn, or published under another designation"
        ));
    }
    let mut needs_js = false;
    for url in cands.into_iter().take(4) {
        let html = match c.get(url, false) {
            Ok(r) => String::from_utf8_lossy(&r.data).into_owned(),
            Err(e) => {
                c.note(url, &e.0);
                continue;
            }
        };
        let data = match asme_data(&html) {
            Some(d) => Some(d),
            None if !matches!(engine, Engine::None) => render::render(c, url, engine)
                .ok()
                .and_then(|b| asme_data(&String::from_utf8_lossy(&b))),
            None => {
                needs_js = true;
                None
            }
        };
        let Some(a) = data else { continue };
        if !a.designator.eq_ignore_ascii_case(&base) {
            continue;
        }
        return Ok(asme_value(&a, &base, year.as_deref(), url));
    }
    if needs_js {
        return miss(format!(
            "ASME's page for {base} arrived without its catalogue data; rerun with --render lightpanda (or obscura, or firecrawl) to render it"
        ));
    }
    miss(format!("no ASME catalogue page names {base}"))
}

pub fn asme_value(a: &AsmeData, base: &str, year: Option<&str>, url: &str) -> Value {
    let current = a.editions.first().cloned().unwrap_or_default();
    let label = |y: &str| a.display.iter().find(|(k, _)| k == y).map(|(_, v)| v.clone()).unwrap_or_else(|| y.to_string());
    let pages = |y: &str| a.pages.iter().find(|(k, _)| k == y).map(|(_, v)| v.clone());
    let editions: Vec<Value> = a
        .editions
        .iter()
        .map(|y| {
            json!({
                "reference": format!("ASME {base}-{}", label(y)),
                "year": y,
                "pages": pages(y),
                "status": if *y == current { "current edition" } else { "superseded" },
            })
        })
        .collect();
    let asked_year = year.map(String::from).unwrap_or_else(|| current.clone());
    // "2018 (R2024)": the current edition's own label carries its reaffirmation.
    static R: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\(R(\d{4})\)").unwrap());
    let reaffirmed = R.captures(&label(&current)).map(|c| c[1].to_string());
    let mut status = if asked_year == current {
        match (a.stabilized, reaffirmed) {
            (Some(s), _) => format!("current edition, on stabilized maintenance since {s}"),
            (None, Some(r)) => format!("current edition (reaffirmed {r})"),
            _ => "current edition".to_string(),
        }
    } else if a.editions.contains(&asked_year) {
        format!("superseded by ASME {base}-{}", label(&current))
    } else {
        format!("no {asked_year} edition in ASME's catalogue; the current edition is ASME {base}-{}", label(&current))
    };
    if current.is_empty() {
        status = "no editions listed".into();
    }
    json!({
        "designation": format!("ASME {base}"),
        "body": "ASME",
        "title": a.title,
        "asked": format!("ASME {base}-{asked_year}"),
        "status": status,
        "current": format!("ASME {base}-{}", label(&current)),
        "editions": editions,
        "link": url,
        "access": status_only("ASME"),
        "source": "ASME catalogue page (asme.org)",
        "source_type": "standard",
    })
}

// ---------------------------------------------------------------------------
// IEC

pub fn iec(c: &Client, designation: &str) -> R<Value> {
    // IEC writes "IEC TS 62443-1-1", not "IEC/TS".
    let (base, year) = crate::standards::split_designation(&designation.replace("IEC/", "IEC "));
    let number = base.trim_start_matches("IEC").trim().trim_start_matches("TS").trim_start_matches("TR").trim();
    if number.is_empty() {
        return miss("give an IEC designation such as IEC 60204-1");
    }
    let body = json!({"mode": "FULL", "query": number, "from": 0, "size": 50, "validOnly": false,
        "sortBy": [{"reference": "asc"}], "language": "en"});
    let v = c.post_json(IEC_API, "", &body)?;
    let v = if v["secondary"].is_object() { &v["secondary"] } else { &v };
    let hits = v["hits"]["hits"].as_array().cloned().unwrap_or_default();
    iec_value(&hits, &base, year.as_deref())
}

pub fn iec_value(hits: &[Value], base: &str, year: Option<&str>) -> R<Value> {
    let mut eds: Vec<Value> = Vec::new();
    for h in hits {
        let s = &h["_source"];
        let r = s["reference"].as_str().unwrap_or("");
        // "IEC 60204-1:2016+AMD1:2021 CSV": the base must end right before ':'.
        let Some(rest) = r.strip_prefix(base) else { continue };
        if !rest.starts_with(':') {
            continue;
        }
        eds.push(json!({
            "reference": r,
            "edition": s["edition"],
            "status": s["status"].as_str().unwrap_or("").to_lowercase(),
            "title": s["title"],
            "link": format!("https://webstore.iec.ch/en/publication/{}", s["id"].as_i64().unwrap_or(0)),
        }));
    }
    if eds.is_empty() {
        return miss(format!("{base} is not in IEC's webstore catalogue"));
    }
    let ed_num = |e: &Value| e["edition"].as_str().and_then(|x| x.parse::<f64>().ok()).or(e["edition"].as_f64()).unwrap_or(0.0);
    eds.sort_by(|a, b| ed_num(b).partial_cmp(&ed_num(a)).unwrap_or(std::cmp::Ordering::Equal));
    let current = eds.iter().find(|e| e["status"] == "published").cloned();
    let asked = year
        .and_then(|y| eds.iter().find(|e| e["reference"].as_str().is_some_and(|r| r.contains(&format!(":{y}")))).cloned())
        .or_else(|| current.clone())
        .unwrap_or_else(|| eds[0].clone());
    let status = match (&current, asked["status"].as_str()) {
        (Some(cur), Some("published")) if cur["reference"] == asked["reference"] => "current".to_string(),
        (Some(cur), _) => format!("{} (current: {})", asked["status"].as_str().unwrap_or(""), cur["reference"].as_str().unwrap_or("")),
        (None, s) => format!("{} (IEC lists no published edition)", s.unwrap_or("")),
    };
    Ok(json!({
        "designation": base,
        "body": "IEC",
        "title": asked["title"],
        "asked": asked["reference"],
        "status": status,
        "current": current.as_ref().map(|c| c["reference"].clone()),
        "editions": eds,
        "link": asked["link"],
        "access": status_only("IEC"),
        "source": "IEC webstore catalogue (webstore.iec.ch)",
        "source_type": "standard",
    }))
}

// ---------------------------------------------------------------------------
// GB (China)

fn gb_state(s: &str) -> &'static str {
    match s.trim() {
        "现行" => "current",
        "废止" => "withdrawn",
        "即将实施" => "published, not yet in force",
        "被代替" => "replaced",
        _ => "unknown",
    }
}

fn gb_code(s: &str) -> String {
    clean(&s.replace("<sacinfo>", "").replace("</sacinfo>", ""))
}

pub fn gb(c: &Client, designation: &str) -> R<Value> {
    let d = designation.replace(' ', "");
    // "GB/T1182-2018" -> prefix "GB/T", number "1182", year "2018".
    let prefix: String = d.chars().take_while(|ch| ch.is_ascii_alphabetic() || *ch == '/').collect();
    let rest = &d[prefix.len()..];
    let (number, year) = with_year(rest, '-');
    if number.is_empty() {
        return miss("give a GB designation such as GB/T 1182 or GB/T 1182-2018");
    }
    let base = format!("{prefix} {number}");
    let v = c.api(&format!("{SAMR_QUERY}?searchText={}&pageSize=50&pageNumber=1", enc(&number)));
    if !v["rows"].is_array() {
        return miss("std.samr.gov.cn did not answer");
    }
    let mut rows: Vec<Value> = v["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| with_year(&gb_code(r["C_STD_CODE"].as_str().unwrap_or("")), '-').0 == base)
        .cloned()
        .collect();
    if rows.is_empty() {
        return miss(format!("{base} is not in the national standards catalogue (std.samr.gov.cn)"));
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r["ISSUE_DATE"].as_str().unwrap_or("").to_string()));
    let editions: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "reference": gb_code(r["C_STD_CODE"].as_str().unwrap_or("")),
                "title_zh": clean(r["C_C_NAME"].as_str().unwrap_or("")),
                "status": gb_state(r["STATE"].as_str().unwrap_or("")),
                "nature": if r["STD_NATURE"].as_str().unwrap_or("").contains("强制") { "mandatory" } else { "recommended" },
                "issued": r["ISSUE_DATE"],
                "in_force": r["ACT_DATE"],
                "link": format!("{SAMR_DETAIL}{}", r["id"].as_str().unwrap_or("")),
            })
        })
        .collect();
    let asked = year
        .as_ref()
        .and_then(|y| editions.iter().find(|e| e["reference"].as_str().is_some_and(|r| r.ends_with(&format!("-{y}")))))
        .or_else(|| editions.iter().find(|e| e["status"] == "current"))
        .unwrap_or(&editions[0])
        .clone();
    let current = editions.iter().find(|e| e["status"] == "current").cloned();
    let mut out = json!({
        "designation": base,
        "body": "SAC (China)",
        "asked": asked["reference"],
        "title_zh": asked["title_zh"],
        "status": asked["status"],
        "nature": asked["nature"],
        "current": current.as_ref().map(|c| c["reference"].clone()),
        "editions": editions,
        "link": asked["link"],
        "source": "National standards information (std.samr.gov.cn) and the public reading service (openstd.samr.gov.cn)",
        "source_type": "standard",
    });
    // Details: what it replaced, its last review, any ISO/IEC standard it adopts.
    if let Ok(r) = c.get(asked["link"].as_str().unwrap_or(""), false) {
        let html = String::from_utf8_lossy(&r.data).into_owned();
        let t = page_text(&html);
        for (label, key) in [("全部代替标准", "replaces"), ("上次复审结论", "last_review"), ("上次复审日期", "last_review_date"), ("采标情况", "adopts")] {
            if let Some(v) = field_after(&t, label) {
                out[key] = json!(v);
            }
        }
        if out["last_review"] == "继续有效" {
            out["last_review"] = json!("继续有效 (confirmed, remains valid)");
        }
        static HC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"hcno=([0-9A-F]{32})").unwrap());
        if let Some(h) = HC.captures(&html) {
            gb_reading(c, &h[1], &mut out);
        }
    }
    if out["access"].is_null() {
        out["access"] = json!("status only: no reading-service record found");
    }
    Ok(out)
}

/// What the public reading service offers for one standard.
fn gb_reading(c: &Client, hcno: &str, out: &mut Value) {
    let url = format!("{OPENSTD}{hcno}");
    let Ok(r) = c.get(&url, false) else { return };
    let t = page_text(&String::from_utf8_lossy(&r.data));
    if let Some(en) = field_after(&t, "英文标准名称") {
        out["title"] = json!(en);
    }
    out["reading_service"] = json!(url);
    out["access"] = json!(if t.contains("不提供文本阅读服务") {
        "status only: the standard adopts an ISO, IEC or other foreign standard, and the public reading service gives no text for copyright reasons".to_string()
    } else if t.contains("在线预览") {
        format!(
            "free to read in a browser at {url} (the reading service shows page images and gates downloads with a captcha, so onpaper does not retrieve the text)"
        )
    } else {
        "status only: the reading service offers no text for this standard".to_string()
    });
}

// ---------------------------------------------------------------------------
// DIN

pub fn din_slug(designation: &str) -> String {
    let mut s = String::new();
    for ch in designation.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' {
            s.push(ch);
        } else if !s.ends_with('-') {
            s.push('-');
        }
    }
    s.trim_matches('-').replace('.', "-")
}

/// Edition, status, title and pages from a DIN Media product page.
pub fn din_page(html: &str) -> Option<Value> {
    static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""name":\s*"(DIN[^"]+)""#).unwrap());
    static PNAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\{"name":"([^"]+)","offers""#).unwrap());
    // The breadcrumb carries the dated reference ("DIN EN ISO 1101:2017-09"), the product only the base.
    let reference = NAME.captures_iter(html).map(|c| c[1].replace('\u{a0}', " ")).max_by_key(|n| n.len())?;
    let t = page_text(html);
    let status = ["[CURRENT]", "[WITHDRAWN]", "[DRAFT]", "[REPLACED]"]
        .iter()
        .find(|s| t.contains(*s))
        .map(|s| s.trim_matches(['[', ']']).to_lowercase());
    Some(json!({
        "reference": reference,
        "title": PNAME.captures(html).map(|c| c[1].replace('\u{a0}', " ")),
        "status": status,
        "publication_date": field_after(&t, "Publication date"),
        "pages": field_after(&t, "|Pages"),
    }))
}

pub fn din(c: &Client, db: &str, designation: &str, refresh: bool) -> R<Value> {
    // "DIN EN ISO 1101:2017-09" -> "DIN EN ISO 1101".
    let (base, _) = with_year(designation.split(':').next().unwrap_or(designation), '-');
    let slug = din_slug(&base);
    let urls = cached_list(db, "din_standards.txt", refresh, || {
        let idx = c.get(DIN_SITEMAPS, false)?;
        let mut all = Vec::new();
        for sm in locs(&String::from_utf8_lossy(&idx.data)) {
            match c.get_limited(&sm, false, 64 << 20) {
                // Keep "slug/id" only: the full list has hundreds of thousands of pages.
                Ok(r) => all.extend(
                    locs(&String::from_utf8_lossy(&gunzip(&r.data)))
                        .into_iter()
                        .filter_map(|u| u.split_once("/en/standard/").map(|(_, p)| p.to_string())),
                ),
                Err(e) => c.note(&sm, &e.0),
            }
        }
        if all.is_empty() { miss("DIN Media's sitemaps gave no standards") } else { Ok(all) }
    })?;
    let want = format!("{slug}/");
    let pages: Vec<String> = urls
        .iter()
        .filter(|u| u.starts_with(&want))
        .take(4)
        .map(|p| format!("https://www.dinmedia.de/en/standard/{p}"))
        .collect();
    if pages.is_empty() {
        return miss(format!("{base} has no DIN Media page (DIN lists current standards and drafts; a withdrawn one may be gone)"));
    }
    let mut editions = Vec::new();
    for u in &pages {
        match c.get(u, false) {
            Ok(r) => {
                if let Some(mut e) = din_page(&String::from_utf8_lossy(&r.data)) {
                    e["link"] = json!(u);
                    editions.push(e);
                }
            }
            Err(e) => c.note(u, &e.0),
        }
    }
    let first = editions.first().cloned().ok_or_else(|| Miss(format!("DIN Media's page for {base} could not be read")))?;
    Ok(json!({
        "designation": base,
        "body": "DIN",
        "asked": first["reference"],
        "title": first["title"],
        "status": first["status"],
        "editions": editions,
        "link": first["link"],
        "access": status_only("DIN Media"),
        "source": "DIN Media product page (dinmedia.de)",
        "source_type": "standard",
    }))
}

// ---------------------------------------------------------------------------
// BSI

pub fn bsi_slug(title: &str) -> String {
    let mut s = String::new();
    for ch in title.to_lowercase().chars() {
        if ch.is_alphanumeric() {
            s.push(ch);
        } else if !s.ends_with('-') {
            s.push('-');
        }
    }
    s.trim_matches('-').to_string()
}

/// Designation, status and dates from a BSI Knowledge product page. A
/// withdrawn standard shows "Standard|Withdrawn|BS ...|title", a current one
/// "Standard|BS ...|title|Current".
pub fn bsi_page(html: &str) -> Option<Value> {
    let t = page_text(html);
    let i = t.find("BSI Knowledge|Standard|")? + "BSI Knowledge|Standard|".len();
    let parts: Vec<&str> = t[i..].split('|').take(5).map(str::trim).collect();
    let is_status = |p: &str| {
        ["current", "withdrawn", "superseded", "draft", "confirmed", "obsolescent", "revised"].contains(&p.to_lowercase().as_str())
    };
    let at = parts.iter().position(|p| ["BS ", "PD ", "PAS ", "DD "].iter().any(|x| p.starts_with(x)))?;
    let status = parts[..at]
        .iter()
        .chain(parts.get(at + 2))
        .find(|p| is_status(p))
        .map(|p| p.to_lowercase())
        .unwrap_or_else(|| "unknown".into());
    Some(json!({
        "reference": parts[at],
        "title": parts.get(at + 1).copied().unwrap_or(""),
        "status": status,
        "published": field_after(&t, "Published:"),
        "withdrawn": field_after(&t, "Withdrawn:"),
    }))
}

pub fn bsi(c: &Client, db: &str, designation: &str, title: Option<&str>, refresh: bool) -> R<Value> {
    let (base, _) = crate::standards::split_designation(designation);
    // BSI's page addresses carry the title, not the number: take the title
    // from ISO's or IEC's catalogue for an adoption, or from --title.
    let title = match title {
        Some(t) => t.to_string(),
        None => {
            let intl = base.find("ISO").or_else(|| base.find("IEC")).map(|i| base[i..].to_string());
            let found = match intl.as_deref() {
                Some(d) if d.starts_with("ISO") => crate::standards::iso(c, db, d, refresh)
                    .ok()
                    .and_then(|v| v["current"]["title"].as_str().map(String::from)),
                Some(d) => iec(c, d).ok().and_then(|v| v["title"].as_str().map(String::from)),
                None => None,
            };
            found.ok_or_else(|| {
                Miss(format!("BSI's pages are found by title: give {base}'s title with --title, or use its ISO or IEC number"))
            })?
        }
    };
    let slug = bsi_slug(&title.replace(['—', '–'], " "));
    let mut editions = Vec::new();
    let mut misses = 0;
    for n in 0..10 {
        let url = if n == 0 { format!("{BSI_PRODUCT}{slug}") } else { format!("{BSI_PRODUCT}{slug}-{n}") };
        match c.get(&url, false) {
            // A missing page can still answer 200, without product data.
            Ok(r) if r.status < 400 && bsi_page(&String::from_utf8_lossy(&r.data)).is_some() => {
                misses = 0;
                let mut e = bsi_page(&String::from_utf8_lossy(&r.data)).unwrap_or_default();
                let (eb, _) = crate::standards::split_designation(e["reference"].as_str().unwrap_or(""));
                // Tracked-change copies repeat a reference: keep the first page.
                if eb == base && !editions.iter().any(|x: &Value| x["reference"] == e["reference"]) {
                    e["link"] = json!(url);
                    editions.push(e);
                }
            }
            _ => {
                misses += 1;
                if misses >= 3 {
                    break;
                }
            }
        }
    }
    if editions.is_empty() {
        return miss(format!("no BSI Knowledge page found for {base} under the title \"{title}\""));
    }
    editions.sort_by_key(|e| std::cmp::Reverse(e["reference"].as_str().unwrap_or("").to_string()));
    let current = editions.iter().find(|e| e["status"] == "current").cloned();
    Ok(json!({
        "designation": base,
        "body": "BSI",
        "title": editions[0]["title"],
        "status": match &current {
            Some(c) => format!("current edition: {}", c["reference"].as_str().unwrap_or("")),
            None => format!(
                "no current edition found under the title \"{title}\"; every edition found is withdrawn, and BSI may list a newer one under a changed title"
            ),
        },
        "current": current.as_ref().map(|c| c["reference"].clone()),
        "editions": editions,
        "access": status_only("BSI"),
        "source": "BSI Knowledge product pages (knowledge.bsigroup.com)",
        "source_type": "standard",
    }))
}

// ---------------------------------------------------------------------------
// CEN

pub fn cen(designation: &str) -> Value {
    json!({
        "designation": designation,
        "body": "CEN",
        "status": "not checked",
        "note": "CEN's catalogue site disallows automated access (robots.txt), so onpaper does not query it. A European Norm is published by national bodies: check its DIN EN or BS EN adoption, or for EN ISO the ISO standard itself.",
        "link": CEN_SEARCH,
        "access": status_only("CEN's national members"),
        "source_type": "standard",
    })
}

/// A European Norm through its German adoption ("EN 10034" -> "DIN EN 10034"),
/// since CEN's own catalogue is closed to automated access.
pub fn cen_via_din(c: &Client, db: &str, designation: &str, refresh: bool) -> Value {
    let mut v = cen(designation);
    let base = designation.split(':').next().unwrap_or(designation).trim();
    if !base.starts_with("EN ") {
        return v;
    }
    match din(c, db, &format!("DIN {base}"), refresh) {
        Ok(d) => {
            v["status"] = json!(format!("{} (as its German adoption {})", d["status"].as_str().unwrap_or("unknown"), d["asked"].as_str().unwrap_or("")));
            v["title"] = d["title"].clone();
            v["link"] = d["link"].clone();
            v["national_adoption"] = d;
            v["note"] = json!("CEN's catalogue site disallows automated access (robots.txt), so the status shown is that of the DIN adoption, which follows the EN.");
        }
        Err(e) => v["national_adoption"] = json!({"designation": format!("DIN {base}"), "error": e.0}),
    }
    v
}

// ---------------------------------------------------------------------------
// NIST

/// "NIST.SP.800-53r5" -> ("SP", "800-53r5").
pub fn nist_series(doi: &str) -> Option<(String, String)> {
    let tail = doi.split('/').nth(1)?;
    let mut parts = tail.splitn(3, '.');
    let org = parts.next()?;
    if !(org.eq_ignore_ascii_case("nist") || org.eq_ignore_ascii_case("nbs")) {
        return None;
    }
    let series = parts.next()?.to_uppercase();
    let number = parts.next().unwrap_or("").to_string();
    Some((series, number))
}

fn nist_hit(it: &Value) -> Option<Value> {
    let doi = it["DOI"].as_str()?.to_lowercase();
    let (series, number) = nist_series(&doi).unwrap_or_default();
    let title = clean(&crate::text::strip_markup(it["title"][0].as_str().unwrap_or("")));
    Some(json!({
        "designation": if series.is_empty() { Value::Null } else { json!(format!("NIST {series} {number}")) },
        "title": title,
        "year": it["issued"]["date-parts"][0][0],
        "doi": doi,
        "link": format!("https://doi.org/{doi}"),
        "pdf": it["resource"]["primary"]["URL"],
        "access": format!("free (US government work); read the full text with: onpaper fetch {doi}"),
        "source_type": if series == "FIPS" { "standard" } else { "report" },
    }))
}

/// NIST technical publications matching words, through Crossref.
pub fn nist_search(c: &Client, query: &str, limit: usize) -> R<Value> {
    if crate::text::words(query).is_empty() {
        return miss("enter search words");
    }
    let v = c.api(&format!(
        "{CROSSREF}?query.bibliographic={}&filter=prefix:10.6028&rows={}&select=DOI,title,issued,type,resource",
        enc(query),
        limit.clamp(1, 100)
    ));
    let items = v["message"]["items"].as_array().ok_or_else(|| Miss("Crossref did not answer".into()))?;
    let hits: Vec<Value> = items.iter().filter_map(nist_hit).collect();
    Ok(json!({
        "checked": ["Crossref (NIST technical series, DOI prefix 10.6028)"],
        "returned": hits.len(),
        "publications": hits,
        "note": "NIST publications are free; Special Publications and reports are guidance, FIPS are standards",
    }))
}

/// One NIST publication by its designation, with its revisions.
pub fn nist(c: &Client, designation: &str) -> R<Value> {
    static D: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:NIST\s*)?(SP|IR|AMS|TN|GCR|FIPS)\s*(?:PUB\s*)?([0-9][0-9A-Za-z.\-]*)$").unwrap());
    let d = designation.trim();
    let d = if d.to_uppercase().starts_with("NISTIR") { format!("NIST IR {}", d[6..].trim()) } else { d.to_string() };
    let m = D.captures(&d).ok_or_else(|| Miss("give a NIST designation such as NIST SP 800-53 or NIST AMS 100-50".into()))?;
    let (series, number) = (m[1].to_uppercase(), m[2].to_lowercase());
    // "800-53r5" -> stem "800-53", asked revision 5. Crossref's search does not
    // index DOI suffixes, so the revisions are asked for by DOI.
    static REV: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.*?)r(\d)$").unwrap());
    let (stem_no, asked_rev) = match REV.captures(&number) {
        Some(c) => (c[1].to_string(), Some(c[2].to_string())),
        None => (number.clone(), None),
    };
    let stem = format!("10.6028/nist.{}.{stem_no}", series.to_lowercase());
    let filter: Vec<String> = std::iter::once(format!("doi:{stem}")).chain((1..=9).map(|r| format!("doi:{stem}r{r}"))).collect();
    let v = c.api(&format!("{CROSSREF}?filter={}&rows=20&select=DOI,title,issued,type,resource", filter.join(",")));
    if !v["message"]["items"].is_array() {
        return miss("Crossref did not answer");
    }
    let mut revs: Vec<Value> = v["message"]["items"].as_array().into_iter().flatten().filter_map(nist_hit).collect();
    if revs.is_empty() {
        return miss(format!("NIST {series} {stem_no} has no DOI record (10.6028/NIST.{series}.{stem_no}) in Crossref; try `onpaper nist WORDS`"));
    }
    let rev_of = |r: &Value| r["doi"].as_str().and_then(|d| d.strip_prefix(&stem)).and_then(|x| x.strip_prefix('r')).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    revs.sort_by_key(|r| std::cmp::Reverse((rev_of(r), r["year"].as_i64().unwrap_or(0))));
    let latest = revs[0].clone();
    let asked = match &asked_rev {
        Some(n) => revs.iter().find(|r| rev_of(r).to_string() == *n).cloned(),
        None => Some(latest.clone()),
    };
    let status = match &asked {
        None => format!("no revision {} in Crossref; the latest is {}", asked_rev.unwrap_or_default(), latest["designation"].as_str().unwrap_or("")),
        Some(a) if a["doi"] == latest["doi"] => "latest revision".to_string(),
        Some(_) => format!("superseded by {}", latest["designation"].as_str().unwrap_or("")),
    };
    let shown = asked.unwrap_or_else(|| latest.clone());
    Ok(json!({
        "designation": format!("NIST {series} {stem_no}"),
        "body": "NIST",
        "title": shown["title"],
        "asked": shown["designation"],
        "status": status,
        "current": latest["designation"],
        "editions": revs,
        "link": shown["link"],
        "pdf": shown["pdf"],
        "access": shown["access"],
        "note": "Revisions are those with DOIs in Crossref; NIST marks withdrawn publications on csrc.nist.gov and nist.gov",
        "source": "Crossref records of NIST's technical series (DOI prefix 10.6028)",
        "source_type": shown["source_type"],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_and_extract() {
        assert_eq!(classify("STEP AP242").1, "ISO 10303-242");
        assert_eq!(classify("Y14.5-2018"), (Body::Asme, "ASME Y14.5-2018".into()));
        assert_eq!(classify("GB/T 1182-2018").0, Body::Gb);
        assert_eq!(classify("BS EN ISO 1101:2017").0, Body::Bsi);
        assert_eq!(classify("DIN EN ISO 1101").0, Body::Din);
        assert_eq!(classify("NIST SP 800-53").0, Body::Nist);
        let t = "Drawings follow ASME Y14.5-2018 and ISO 1101:2017; models are exchanged as STEP AP242 \
                 (ISO 10303-242). General tolerances per ISO 2768-1, see also EN ISO 8015 and GB/T 1182-2018. \
                 Again ISO 1101:2017. NIST AMS 100-50 reviews this.";
        let d = designations_in(t);
        let names: Vec<&str> = d.iter().map(|(x, _)| x.as_str()).collect();
        for want in ["ASME Y14.5-2018", "ISO 1101:2017", "ISO 10303-242", "ISO 2768-1", "ISO 8015", "GB/T 1182-2018", "NIST AMS 100-50"] {
            assert!(names.contains(&want), "{want} missing from {names:?}");
        }
        assert_eq!(d.iter().find(|(x, _)| x == "ISO 1101:2017").unwrap().1, 2);
    }

    #[test]
    fn asme_embedded_data() {
        let html = r#"<script>var p={"Editions":["2018","2009","1994"],"DisplayYears":{"2018":"2018 (R2024)","2009":"2009","1994":"1994 (R2004)"},"FullDesignator":["Y14.5"]};
            var q={"Title":"Y14.5 - Dimensioning and Tolerancing","Pages":"344","ISBN":"9780791872192","DisplayYear":2018,"ReaffirmationYear":2024}</script>"#;
        let a = asme_data(html).unwrap();
        assert_eq!(a.designator, "Y14.5");
        assert_eq!(a.editions, vec!["2018", "2009", "1994"]);
        let v = asme_value(&a, "Y14.5", Some("2009"), "u");
        assert_eq!(v["status"], "superseded by ASME Y14.5-2018 (R2024)");
        let v = asme_value(&a, "Y14.5", None, "u");
        assert_eq!(v["status"], "current edition (reaffirmed 2024)");
        assert_eq!(v["editions"][0]["pages"], "344");
        assert!(v["access"].as_str().unwrap().starts_with("status only"));
    }

    #[test]
    fn asme_product_api() {
        let v = serde_json::json!({"results": [
            {"FullDesignator": "Y14.5.1", "DesignatorYear": 2019, "IsPrimaryProduct": true, "Title": "x", "ProductURL": "/a"},
            {"FullDesignator": "Y14.5", "DesignatorYear": 2018, "ReaffirmationYear": 2024, "Pages": "344", "IsPrimaryProduct": true,
             "Title": "Y14.5 - Dimensioning and Tolerancing", "ProductURL": "/codes-standards/find-codes-standards/y14-5-dimensioning-tolerancing?productKey=N00518",
             "WebsiteProductGrouping": {"URL": "/codes-standards/find-codes-standards/y14-5-dimensioning-tolerancing"}}
        ]});
        let (a, url) = asme_api_data(&v, "Y14.5").unwrap();
        assert_eq!(url, "https://www.asme.org/codes-standards/find-codes-standards/y14-5-dimensioning-tolerancing");
        let out = asme_value(&a, "Y14.5", None, &url);
        assert_eq!(out["current"], "ASME Y14.5-2018 (R2024)");
        assert_eq!(out["status"], "current edition (reaffirmed 2024)");
        assert_eq!(out["editions"][0]["pages"], "344");
        assert!(asme_api_data(&v, "Y14.41").is_none());
    }

    #[test]
    fn iec_editions() {
        let hits = serde_json::json!([
            {"_source": {"reference": "IEC 60204-1:2016+AMD1:2021 CSV", "edition": "6.1", "status": "PUBLISHED", "title": "Safety of machinery", "id": 71256}},
            {"_source": {"reference": "IEC 60204-1:2005", "edition": "5.0", "status": "REVISED", "title": "Safety of machinery", "id": 1021}},
            {"_source": {"reference": "IEC 60204-11:2018", "edition": "2.0", "status": "PUBLISHED", "title": "Other", "id": 9}}
        ]);
        let v = iec_value(hits.as_array().unwrap(), "IEC 60204-1", Some("2005")).unwrap();
        assert_eq!(v["editions"].as_array().unwrap().len(), 2);
        assert_eq!(v["current"], "IEC 60204-1:2016+AMD1:2021 CSV");
        assert!(v["status"].as_str().unwrap().starts_with("revised"));
    }

    #[test]
    fn din_and_bsi_pages() {
        assert_eq!(din_slug("DIN EN ISO 1101"), "din-en-iso-1101");
        let din = r#"<script type="application/ld+json">{"itemListElement":[{"item":{"name": "DIN EN ISO 1101:2017-09"}}]}</script>
            <script type="application/ld+json">{"name":"Geometrical product specifications (GPS)","offers":[]}</script>
            <div>Standard</div><div>[CURRENT]</div><div>Publication date</div><div>2017-09</div><div>Pages</div><div>159</div>"#;
        let d = din_page(din).unwrap();
        assert_eq!(d["reference"], "DIN EN ISO 1101:2017-09");
        assert_eq!(d["status"], "current");
        assert_eq!(d["pages"], "159");
        assert_eq!(
            bsi_slug("Geometrical product specifications (GPS) — Geometrical tolerancing — Tolerances of form, orientation, location and run-out"),
            "geometrical-product-specifications-gps-geometrical-tolerancing-tolerances-of-form-orientation-location-and-run-out"
        );
        let bsi = "<p>BSI Knowledge</p><p>Standard</p><p>Withdrawn</p><p>BS EN ISO 1101:2013</p><p>Geometrical tolerancing</p><p>Published:</p><p>31 May 2013</p><p>Withdrawn:</p><p>28 Feb 2017</p>";
        let b = bsi_page(bsi).unwrap();
        assert_eq!(b["status"], "withdrawn");
        assert_eq!(b["reference"], "BS EN ISO 1101:2013");
        assert_eq!(b["withdrawn"], "28 Feb 2017");
        let cur = "<p>BSI Knowledge</p><p>Standard</p><p>BS EN ISO 1101:2017</p><p>Geometrical tolerancing</p><p>Current</p><p>•</p><p>Published:</p><p>28 Feb 2017</p>";
        let b = bsi_page(cur).unwrap();
        assert_eq!((b["status"].as_str(), b["reference"].as_str()), (Some("current"), Some("BS EN ISO 1101:2017")));
    }

    #[test]
    fn nist_designations() {
        assert_eq!(nist_series("10.6028/NIST.SP.800-53r5"), Some(("SP".into(), "800-53r5".into())));
        assert_eq!(nist_series("10.6028/NIST.AMS.100-50"), Some(("AMS".into(), "100-50".into())));
    }
}
