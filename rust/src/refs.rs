//! Citation trails: every reference of a work is resolved to a link and the
//! link is checked against the cited work's own registry record. Anything
//! that can't be confirmed is reported as unresolved, never guessed.

use std::sync::LazyLock;

use regex_lite::Regex;
use serde::Serialize;
use serde_json::{json, Value};

use crate::extract::{html_doc, looks_like_jats, xml_doc};
use crate::fetch::{parse_ref, DOI_RE};
use crate::meta::{self, Record, RefIn, CROSSREF, DATACITE, OPENALEX};
use crate::net::{citable_url, doi_link, doi_path, enc, miss, Client, R};
use crate::search::arxiv_query;
use crate::text::{joined, name_in, title_score, title_similarity, words};

static ARXIV_IN_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:arxiv[:\s]*|arxiv\.org/(?:abs|pdf)/)(\d{4}\.\d{4,5}|[a-z.-]+/\d{7})").unwrap()
});
static DOI_IN_TEXT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)\b(10\.\d{4,9}/[^\s"<>]+)"#).unwrap());
static URL_IN_TEXT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https://[^\s"<>]+"#).unwrap());
static YEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(1[5-9]\d\d|20\d\d)\b").unwrap());
static REF_HEADING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^[ \t]*(?:\d{1,2}\.?[ \t]*)?(references|bibliography|literature cited|works cited)[ \t]*$").unwrap());
static APPENDIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*(?:[A-H]\.?[ \t]+)?(appendix|appendices|supplementary (?:material|materials|information)|checklist)\b").unwrap()
});
static BRACKET_NUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^[ \t]*\[(\d{1,3})\][ \t]*").unwrap());
static DOT_NUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^[ \t]*(\d{1,3})\.[ \t]+").unwrap());

#[derive(Serialize, Default, Clone, Debug)]
pub struct Score {
    pub title: f64,
    pub author: bool,
    pub year: bool,
    pub volume_page: bool,
    pub confidence: f64,
}

#[derive(Serialize, Debug)]
pub struct Trail {
    pub n: usize,
    pub text: String,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<Score>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<String>,
}

fn ref_years(r: &RefIn) -> Vec<i64> {
    let mut ys: Vec<i64> = YEAR.captures_iter(&format!("{} {}", r.year, r.text)).filter_map(|c| c[1].parse().ok()).collect();
    ys.dedup();
    ys
}

/// How well a registry record matches the reference as printed.
pub fn score(r: &RefIn, rec: &Record) -> Score {
    let text = format!("{} {} {}", r.author, r.title, r.text);
    let title = if !r.title.is_empty() {
        title_similarity(&r.title, &rec.title).max(title_score(&rec.title, &r.title))
    } else {
        title_score(&rec.title, &r.text)
    };
    // References often print the main title without the registry's subtitle.
    let title = match rec.title.split_once([':', '?']) {
        Some((main, rest)) if words(main).len() >= 3 && !rest.trim().is_empty() => {
            let m = if r.title.is_empty() { title_score(main, &r.text) } else { title_similarity(&r.title, main) };
            title.max(m * 0.97)
        }
        _ => title,
    };
    // A short registry title found inside a long reference proves little.
    let short = words(&rec.title).len() <= 2;
    let hay = joined(&text);
    let author = rec.authors.first().is_some_and(|a| name_in(a, &hay));
    let ys = ref_years(r);
    let year = match rec.year {
        Some(y) => !ys.is_empty() && ys.iter().any(|ry| (ry - y).abs() <= 1),
        None => false,
    };
    let volume_page = !r.volume.is_empty()
        && r.volume == rec.volume
        && !r.first_page.is_empty()
        && rec.page_range.split(['-', '–']).next() == Some(r.first_page.as_str());
    let mut confidence = 0.6 * title * if short { 0.7 } else { 1.0 } + 0.25 * f64::from(author as u8) + 0.15 * f64::from(year as u8);
    if volume_page && author {
        confidence = confidence.max(0.92);
    }
    Score { title, author, year, volume_page, confidence: (confidence * 100.0).round() / 100.0 }
}

fn status_of(s: &Score, r: &RefIn) -> &'static str {
    let year_known = !ref_years(r).is_empty();
    if (s.title >= 0.9 && s.author && (s.year || !year_known)) || (s.volume_page && s.author && s.year) {
        "verified"
    } else if s.confidence >= 0.75 && s.title >= 0.8 && (s.author || s.year) {
        "probable"
    } else {
        "unresolved"
    }
}

/// The longest ". "-separated segment that doesn't look like an author list.
pub fn guess_title(text: &str) -> String {
    // The title is normally the first sentence after the author list that is not
    // itself a venue ("In: ...", "Proceedings ...", "arXiv preprint ...").
    text.split(". ")
        .find(|seg| {
            let ws: Vec<&str> = seg.split_whitespace().collect();
            let initials = ws
                .iter()
                .filter(|w| {
                    let t = w.trim_end_matches([',', '.', ';']);
                    matches!(t, "et" | "al" | "&" | "and")
                        || (!t.is_empty() && t.chars().count() <= 4 && t.chars().all(|c| c.is_uppercase() || c == '.' || c == '-'))
                })
                .count();
            let low = seg.trim().to_lowercase();
            let venue = ["in:", "in ", "proceedings", "arxiv", "corr", "advances in", "doi:"].iter().any(|p| low.starts_with(p));
            let digits = seg.chars().filter(|c| c.is_ascii_digit()).count();
            ws.len() >= 2 && initials * 3 < ws.len() && !seg.contains("http") && !venue && digits * 3 < seg.len()
        })
        .unwrap_or("")
        .trim()
        .to_string()
}

/// The reference list printed in a stored full text (a PDF's last pages or an
/// HTML article), split into entries. Used when no registry carries the list,
/// as for most arXiv preprints.
pub fn printed_refs(passages: &[(String, String)]) -> Vec<RefIn> {
    let text: String = passages.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>().join("\n");
    let Some(h) = REF_HEADING.find_iter(&text).last() else { return vec![] };
    let mut tail = &text[h.end()..];
    if let Some(a) = APPENDIX.find(tail) {
        tail = &tail[..a.start()];
    }
    // Page numbers and running heads left between pages.
    let tail: String = tail.lines().filter(|l| !l.trim().chars().all(|c| c.is_ascii_digit())).collect::<Vec<_>>().join("\n");
    let split_at = |re: &Regex| -> Vec<String> {
        let starts: Vec<(usize, usize)> = re.find_iter(&tail).map(|m| (m.start(), m.end())).collect();
        starts
            .iter()
            .enumerate()
            .map(|(i, (_, e))| tail[*e..starts.get(i + 1).map(|n| n.0).unwrap_or(tail.len())].to_string())
            .collect()
    };
    let entries: Vec<String> = if BRACKET_NUM.find_iter(&tail).count() >= 3 {
        split_at(&BRACKET_NUM)
    } else if DOT_NUM.captures_iter(&tail).take(3).enumerate().all(|(i, c)| c[1].parse::<usize>().ok() == Some(i + 1))
        && DOT_NUM.find_iter(&tail).count() >= 3
    {
        split_at(&DOT_NUM)
    } else {
        // Author-year lists: a new entry starts after a line ending in a full
        // stop, on a capitalised line with a comma early on ("Wu, R., ...").
        let mut out: Vec<String> = Vec::new();
        let mut prev_end = true;
        for l in tail.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let starts = l.chars().next().is_some_and(char::is_uppercase) && l.chars().take(40).any(|c| c == ',');
            if prev_end && starts || out.is_empty() {
                out.push(l.to_string());
            } else if let Some(last) = out.last_mut() {
                last.push(' ');
                last.push_str(l);
            }
            prev_end = l.ends_with('.');
        }
        out
    };
    entries
        .into_iter()
        .map(|e| crate::text::clean(&e))
        .filter(|e| (20..=1200).contains(&e.len()))
        .take(300)
        .enumerate()
        .map(|(i, text)| {
            let (volume, first_page) = VOL_PAGE.captures(&text).map(|m| (m[1].to_string(), m[2].to_string())).unwrap_or_default();
            RefIn { key: (i + 1).to_string(), text, volume, first_page, ..Default::default() }
        })
        .collect()
}

struct Cand {
    rec: Record,
    via: &'static str,
}

fn crossref_candidates(c: &Client, q: &str) -> Vec<Cand> {
    let v = c.api(&format!("{CROSSREF}?query.bibliographic={}&rows=5", enc(q)));
    v["message"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|it| Cand { rec: meta::from_crossref(it), via: "Crossref search" })
        .filter(|c| !c.rec.doi.is_empty())
        .collect()
}

fn datacite_candidates(c: &Client, q: &str) -> Vec<Cand> {
    let v = c.api(&format!("{DATACITE}?query={}&page[size]=5", enc(q)));
    v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| Cand { rec: meta::from_datacite(&d["attributes"]), via: "DataCite search" })
        .filter(|c| !c.rec.doi.is_empty())
        .collect()
}

fn best(r: &RefIn, cands: Vec<Cand>) -> Option<(Cand, Score)> {
    let mut scored: Vec<(Cand, Score)> = cands.into_iter().map(|c| {
        let s = score(r, &c.rec);
        (c, s)
    }).collect();
    // Publisher DOIs beat JSTOR and other registry copies on near-ties.
    scored.sort_by(|a, b| {
        // A matching volume and first page decides between reprints with the same title.
        let key = |x: &(Cand, Score)| {
            x.1.confidence - if x.0.rec.doi.starts_with("10.2307/") { 0.03 } else { 0.0 } + if x.1.volume_page { 0.05 } else { 0.0 }
        };
        let (ka, kb) = (key(a), key(b));
        kb.partial_cmp(&ka).unwrap_or(std::cmp::Ordering::Equal)
    });
    scored.into_iter().next()
}

fn doi_resolves(c: &Client, doi: &str) -> bool {
    c.api(&format!("https://doi.org/api/handles/{}", doi_path(doi)))["responseCode"].as_i64() == Some(1)
}

fn found(n: usize, r: &RefIn, cand: &Cand, s: Score, status: &'static str, flags: Vec<String>) -> Trail {
    Trail {
        n,
        text: r.text.clone(),
        status,
        link: Some(meta::link_for(&cand.rec)),
        title: Some(cand.rec.title.clone()),
        matched_by: Some(cand.via.into()),
        score: Some(s),
        flags,
    }
}

pub fn resolve(c: &Client, n: usize, r: &RefIn) -> Trail {
    let mut flags = Vec::new();
    let deposited = if !r.doi.is_empty() {
        r.doi.clone()
    } else {
        DOI_IN_TEXT.captures(&r.text).map(|m| m[1].trim_end_matches(['.', ',', ';', ')']).to_lowercase()).unwrap_or_default()
    };
    // 1. A DOI given with the reference is checked, not trusted.
    if !deposited.is_empty() {
        match meta::lookup(c, &deposited, "") {
            Some(rec) => {
                let cand = Cand { rec, via: if r.doi.is_empty() { "DOI in reference text" } else { "DOI deposited by publisher" } };
                let s = score(r, &cand.rec);
                let st = status_of(&s, r);
                if st != "unresolved" {
                    return found(n, r, &cand, s, st, flags);
                }
                flags.push(format!("deposited DOI {} points to \"{}\", which does not match the reference", deposited, cand.rec.title));
            }
            None if doi_resolves(c, &deposited) => {
                flags.push("DOI resolves but no registry metadata to check it against".into());
                return Trail {
                    n,
                    text: r.text.clone(),
                    status: "unconfirmed",
                    link: Some(doi_link(&deposited)),
                    title: None,
                    matched_by: Some("DOI (resolves, not checked)".into()),
                    score: None,
                    flags,
                };
            }
            None => flags.push(format!("DOI {deposited} does not resolve")),
        }
    }
    // 2. An arXiv identifier in the text.
    if let Some(m) = ARXIV_IN_TEXT.captures(&r.text) {
        if let Some(rec) = meta::arxiv(c, &m[1]) {
            let cand = Cand { rec, via: "arXiv identifier in reference" };
            let s = score(r, &cand.rec);
            let st = status_of(&s, r);
            if st != "unresolved" {
                return found(n, r, &cand, s, st, flags);
            }
        }
    }
    // 3. Bibliographic search across registries; the best match must still pass.
    let query = if r.text.split_whitespace().count() >= 4 { r.text.clone() } else { format!("{} {} {}", r.author, r.title, r.year) };
    let mut top = best(r, crossref_candidates(c, &query));
    let good = |t: &Option<(Cand, Score)>| t.as_ref().is_some_and(|(_, s)| status_of(s, r) == "verified");
    if !good(&top) {
        let guess = if r.title.is_empty() { guess_title(&r.text) } else { r.title.clone() };
        let mut more: Vec<Cand> = arxiv_query(c, &guess, 5).into_iter().map(|rec| Cand { rec, via: "arXiv search" }).collect();
        if !good(&top) {
            more.extend(datacite_candidates(c, &guess));
        }
        if let Some(t) = top.take() {
            more.push(t.0);
        }
        top = best(r, more);
    }
    if let Some((cand, s)) = top {
        let st = status_of(&s, r);
        if st != "unresolved" {
            return found(n, r, &cand, s, st, flags);
        }
        flags.push(format!("closest registry match \"{}\" scored {:.2}; not linked", cand.rec.title, s.confidence));
    }
    // 4. Software and web resources: the printed URL, flagged as unverified.
    if let Some(u) = URL_IN_TEXT.find(&r.text) {
        let u = citable_url(u.as_str().trim_end_matches(['.', ',', ';', ')']));
        return Trail {
            n,
            text: r.text.clone(),
            status: "url only",
            link: Some(u),
            title: None,
            matched_by: Some("URL printed in reference".into()),
            score: None,
            flags,
        };
    }
    Trail { n, text: r.text.clone(), status: "unresolved", link: None, title: None, matched_by: None, score: None, flags }
}

/// Resolve one reference as printed (no stored document needed).
/// "2001;322:226-231" or "2013;29(1):15-21": volume and first page.
static VOL_PAGE: std::sync::LazyLock<regex_lite::Regex> =
    std::sync::LazyLock::new(|| regex_lite::Regex::new(r"\b(\d{1,4})\s*(?:\([^)]{1,9}\))?\s*:\s*([A-Za-z]?\d{1,6})\b").unwrap());

pub fn resolve_text(c: &Client, text: &str) -> Value {
    let text = crate::text::clean(text);
    let (volume, first_page) = VOL_PAGE.captures(&text).map(|m| (m[1].to_string(), m[2].to_string())).unwrap_or_default();
    let r = RefIn { text, volume, first_page, ..Default::default() };
    serde_json::to_value(resolve(c, 1, &r)).unwrap_or(Value::Null)
}

fn openalex_refs(c: &Client, doi: &str) -> Vec<(RefIn, Record)> {
    let w = c.api(&format!("{OPENALEX}/https://doi.org/{}?select=referenced_works", doi_path(doi)));
    let ids: Vec<String> = w["referenced_works"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str()?.rsplit('/').next().map(String::from))
        .collect();
    let mut out = Vec::new();
    for chunk in ids.chunks(50) {
        let v = c.api(&format!(
            "{OPENALEX}?filter=openalex:{}&per-page=50&select=id,doi,title,publication_year,authorships",
            chunk.join("|")
        ));
        for it in v["results"].as_array().into_iter().flatten() {
            let rec = Record {
                doi: it["doi"].as_str().unwrap_or("").trim_start_matches("https://doi.org/").to_lowercase(),
                title: it["title"].as_str().unwrap_or("").into(),
                year: it["publication_year"].as_i64(),
                authors: it["authorships"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a["author"]["display_name"].as_str().map(meta::last_name))
                    .collect(),
                ..Default::default()
            };
            let r = RefIn { text: meta::citation(&rec, ""), ..Default::default() };
            out.push((r, rec));
        }
    }
    out
}

pub fn refs(c: &Client, db: Option<&rusqlite::Connection>, reference: &str, limit: usize) -> R<Value> {
    let t = parse_ref(reference)?;
    let mut rec = if !t.doi.is_empty() { meta::lookup(c, &t.doi, &t.arxiv) } else { None };
    let mut list: Vec<RefIn> = rec.as_ref().map(|r| r.references.clone()).unwrap_or_default();
    let mut origin = "Crossref (publisher-deposited reference list)";
    if list.is_empty() {
        let url = if !t.url.is_empty() {
            Some(t.url.clone())
        } else if t.arxiv.is_empty() {
            crate::fetch::europe_pmc(c, &t.doi, &t.pmcid)
        } else {
            None
        };
        if let Some(u) = url {
            if let Ok(resp) = c.get(&u, false) {
                if looks_like_jats(&resp.data, &resp.content_type) {
                    if let Ok(d) = xml_doc(&resp.data) {
                        list = d.refs;
                        origin = "Europe PMC full-text XML";
                    }
                } else if !resp.data.starts_with(b"%PDF-") {
                    let (d, _) = html_doc(&resp.data, &resp.final_url);
                    if rec.is_none() && !d.doi.is_empty() && DOI_RE.is_match(&d.doi) {
                        rec = meta::lookup(c, &d.doi, "");
                    }
                    list = d.refs;
                    origin = "citation_reference tags on the article page";
                }
            }
        }
    }
    // The list printed in a copy already fetched into the local index.
    if list.is_empty() {
        let ident = if !t.doi.is_empty() { t.doi.clone() } else { citable_url(&t.url) };
        if let Some(stored) = db.and_then(|d| crate::db::latest(d, &ident).ok().flatten()) {
            list = printed_refs(&stored.passages);
            if !list.is_empty() {
                origin = "reference list printed in the stored full text";
            }
        }
    }
    let work = rec.as_ref().map(|r| meta::citation(r, &meta::link_for(r))).unwrap_or_else(|| reference.to_string());
    let mut trails: Vec<Trail> = Vec::new();
    if list.is_empty() {
        let doi = rec.as_ref().map(|r| r.doi.clone()).unwrap_or_default();
        if doi.is_empty() {
            return miss("no reference list found for this work");
        }
        let oa = openalex_refs(c, &doi);
        if oa.is_empty() {
            return miss("no reference list found in Crossref, Europe PMC or OpenAlex");
        }
        origin = "OpenAlex (its own matches; the printed reference text was not available to check)";
        for (i, (r, cited)) in oa.into_iter().take(limit).enumerate() {
            trails.push(Trail {
                n: i + 1,
                text: r.text.trim_end().to_string(),
                status: "unconfirmed",
                link: Some(meta::link_for(&cited)).filter(|l| !l.is_empty()),
                title: Some(cited.title),
                matched_by: Some("OpenAlex".into()),
                score: None,
                flags: vec!["matched by OpenAlex, not checked against the printed reference".into()],
            });
        }
    } else {
        for (i, r) in list.iter().take(limit).enumerate() {
            trails.push(resolve(c, i + 1, r));
        }
    }
    let count = |s: &str| trails.iter().filter(|t| t.status == s).count();
    Ok(json!({
        "work": work,
        "references_from": origin,
        "total": list.len().max(trails.len()),
        "checked": trails.len(),
        "summary": {
            "verified": count("verified"),
            "probable": count("probable"),
            "unconfirmed": count("unconfirmed"),
            "url_only": count("url only"),
            "unresolved": count("unresolved"),
        },
        "references": trails,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(title: &str, authors: &[&str], year: i64, doi: &str) -> Record {
        Record {
            title: title.into(),
            authors: authors.iter().map(|a| a.to_string()).collect(),
            year: Some(year),
            doi: doi.into(),
            ..Default::default()
        }
    }

    #[test]
    fn verifies_and_rejects() {
        let r = RefIn {
            text: "Kingma, D. P. & Ba, J. Adam: a method for stochastic optimization. In Proc. 3rd ICLR (2015).".into(),
            ..Default::default()
        };
        let good = rec("Adam: A Method for Stochastic Optimization", &["Kingma", "Ba"], 2014, "10.48550/arxiv.1412.6980");
        let s = score(&r, &good);
        assert_eq!(status_of(&s, &r), "verified", "{s:?}");
        let wrong = rec("A method for stochastic optimization of pumps", &["Smith"], 2015, "10.1/x");
        assert_eq!(status_of(&score(&r, &wrong), &r), "unresolved");
        let short = rec("Adam", &["Jones"], 2015, "10.1/y");
        assert_eq!(status_of(&score(&r, &short), &r), "unresolved");
    }

    #[test]
    fn software_without_registry_record_stays_unresolved() {
        let r = RefIn {
            text: "Andrews, S. FastQC: a quality control tool for high throughput sequence data (2010).".into(),
            ..Default::default()
        };
        let other = rec("FastQC-based quality assessment of RNA-seq data", &["Lee"], 2019, "10.1/z");
        assert_eq!(status_of(&score(&r, &other), &r), "unresolved");
    }

    #[test]
    fn subtitles_and_reprints() {
        let r = RefIn { text: "Taubes G. Epidemiology faces its limits. Science. 1995;269:164-169.".into(), ..Default::default() };
        let full = rec("Epidemiology Faces Its Limits: The search for subtle links between diet and disease", &["Taubes"], 1995, "10.1126/science.7618077");
        assert_eq!(status_of(&score(&r, &full), &r), "verified");
        let text = "Sterne JA, Davey Smith G. Sifting the evidence - what's wrong with significance tests? BMJ. 2001;322:226-231.";
        let m = VOL_PAGE.captures(text).unwrap();
        assert_eq!((&m[1], &m[2]), ("322", "226"));
        let r = RefIn { text: text.into(), volume: "322".into(), first_page: "226".into(), ..Default::default() };
        let t = "Sifting the evidence—what's wrong with significance tests?";
        let reprint = Record { volume: "81".into(), page_range: "1464-1469".into(), ..rec(t, &["Sterne"], 2001, "10.1093/ptj/81.8.1464") };
        let bmj = Record { volume: "322".into(), page_range: "226-231".into(), ..rec(t, &["Sterne"], 2001, "10.1136/bmj.322.7280.226") };
        let cands = vec![Cand { rec: reprint, via: "x" }, Cand { rec: bmj, via: "x" }];
        assert_eq!(best(&r, cands).unwrap().0.rec.doi, "10.1136/bmj.322.7280.226");
        assert_eq!(&VOL_PAGE.captures("Bioinformatics. 2013;29(1):15-21.").unwrap()[1], "29");
    }

    #[test]
    fn printed_lists() {
        let page = |t: &str| vec![("Page 9".to_string(), t.to_string())];
        let numbered = "Conclusion\nWe did it.\nReferences\n[1] Rundi Wu, Chang Xiao, and Changxi Zheng. DeepCAD: A deep\ngenerative network for computer-aided design models. In ICCV, 2021.\n[2] Karl D. D. Willis, Yewen Pu, Jieliang Luo. Fusion 360 Gallery. ACM TOG, 40(4):54, 2021.\n12\n[3] Ari Seff, Yaniv Ovadia, Wenda Zhou, and Ryan P. Adams. SketchGraphs: A large-scale dataset. 2020.\nA Appendix\nMore tables here [4] not a reference.";
        let r = printed_refs(&page(numbered));
        assert_eq!(r.len(), 3, "{r:?}");
        assert!(r[0].text.starts_with("Rundi Wu"));
        assert!(r[0].text.contains("deep generative"));
        assert_eq!((r[1].volume.as_str(), r[1].first_page.as_str()), ("40", "54"));
        let author_year = "REFERENCES\nWu, R., Xiao, C., Zheng, C., 2021. DeepCAD: A deep generative network\nfor computer-aided design models. In: ICCV.\nWillis, K.D.D., Pu, Y., 2021. Fusion 360 Gallery: A dataset and environment\nfor programmatic CAD construction. ACM TOG.\nSeff, A., Ovadia, Y., 2020. SketchGraphs. arXiv.";
        let r = printed_refs(&page(author_year));
        assert_eq!(r.len(), 3, "{r:?}");
        assert!(r[1].text.ends_with("ACM TOG."));
        assert!(printed_refs(&page("No reference list here.")).is_empty());
    }

    #[test]
    fn title_guess() {
        assert_eq!(
            guess_title("Vinyals, O. et al. Grammar as a foreign language. Adv. Neural Inf. Process. Syst. 28 (2015)"),
            "Grammar as a foreign language"
        );
        assert_eq!(
            guess_title("Kingma DP, Ba J. Adam: A method for stochastic optimization. In: International Conference on Learning Representations; 2015."),
            "Adam: A method for stochastic optimization"
        );
        assert_eq!(guess_title("Ba JL, Kiros JR, Hinton GE. Layer normalization. arXiv preprint arXiv:1607.06450; 2016."), "Layer normalization");
        assert_eq!(guess_title("Andrews S. FastQC: a quality control tool for high throughput sequence data. 2010."), "FastQC: a quality control tool for high throughput sequence data");
    }
}
