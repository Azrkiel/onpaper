//! Patents. Search uses the patent offices' own free APIs, each with a free
//! key: EPO Open Patent Services (worldwide, EPO_OPS_KEY and EPO_OPS_SECRET)
//! and USPTO's PatentsView (US grants, PATENTSVIEW_API_KEY). Reading one
//! patent uses its public Google Patents page (patents.google.com/patent/ is
//! open to robots; its search is not, so it is never queried). Patents are
//! stored as kind "patent": claims are legal text, not peer-reviewed findings.

use rusqlite::Connection;
use scraper::{Html, Selector};
use serde::Serialize;
use serde_json::{Value, json};

use crate::db;
use crate::net::{Client, Miss, R, enc, miss};
use crate::text::{clean, words};

pub const EPO_AUTH: &str = "https://ops.epo.org/3.2/auth/accesstoken";
pub const EPO_SEARCH: &str = "https://ops.epo.org/3.2/rest-services/published-data/search/biblio";
pub const PATENTSVIEW: &str = "https://search.patentsview.org/api/v1/patent/";

#[derive(Serialize, Clone, Debug, Default)]
pub struct PatentHit {
    pub number: String,
    pub title: String,
    pub date: String,
    pub applicants: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub abstract_start: String,
    pub link: String,
    pub listed_by: &'static str,
    pub source_type: &'static str,
}

/// "US 10,123,456 B2" -> "US10123456B2".
pub fn normalize_number(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_uppercase()
}

pub fn page_url(number: &str) -> String {
    format!(
        "https://patents.google.com/patent/{}/en",
        normalize_number(number)
    )
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn start(s: &str) -> String {
    let s = clean(s);
    if s.chars().count() > 300 {
        format!("{}…", s.chars().take(300).collect::<String>())
    } else {
        s
    }
}

/// Parse an OPS biblio search answer (XML).
pub fn epo_hits(xml: &str) -> Vec<PatentHit> {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return vec![];
    };
    let named = |n: &roxmltree::Node, name: &str| n.tag_name().name() == name;
    doc.descendants()
        .filter(|n| named(n, "exchange-document"))
        .map(|d| {
            let number = format!(
                "{}{}{}",
                d.attribute("country").unwrap_or(""),
                d.attribute("doc-number").unwrap_or(""),
                d.attribute("kind").unwrap_or("")
            );
            let lang_text = |tag: &str| -> String {
                let all: Vec<roxmltree::Node> = d.descendants().filter(|n| named(n, tag)).collect();
                let pick = all
                    .iter()
                    .find(|n| n.attribute("lang") == Some("en"))
                    .or(all.first());
                pick.map(|n| {
                    n.descendants()
                        .filter(|t| t.is_text())
                        .filter_map(|t| t.text())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default()
            };
            let date = d
                .descendants()
                .filter(|n| named(n, "publication-reference"))
                .flat_map(|p| {
                    p.descendants()
                        .filter(|n| named(n, "date"))
                        .collect::<Vec<_>>()
                })
                .find_map(|n| n.text())
                .unwrap_or("")
                .to_string();
            let date = if date.len() == 8 {
                format!("{}-{}-{}", &date[..4], &date[4..6], &date[6..])
            } else {
                date
            };
            let mut applicants: Vec<String> = d
                .descendants()
                .filter(|n| named(n, "applicant") && n.attribute("data-format") != Some("docdb"))
                .filter_map(|a| {
                    a.descendants()
                        .find(|n| named(n, "name"))
                        .and_then(|n| n.text())
                        .map(clean)
                })
                .collect();
            applicants.dedup();
            PatentHit {
                link: page_url(&number),
                title: clean(&lang_text("invention-title")),
                abstract_start: start(&lang_text("abstract")),
                number,
                date,
                applicants,
                listed_by: "EPO Open Patent Services",
                source_type: "patent",
            }
        })
        .filter(|h| !h.number.is_empty())
        .collect()
}

pub fn patentsview_hits(v: &Value) -> Vec<PatentHit> {
    v["patents"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            let id = p["patent_id"].as_str().unwrap_or("");
            let number = format!("US{id}");
            PatentHit {
                link: page_url(&number),
                number,
                title: p["patent_title"].as_str().map(clean).unwrap_or_default(),
                date: p["patent_date"].as_str().unwrap_or("").into(),
                applicants: p["assignees"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a["assignee_organization"].as_str().map(clean))
                    .collect(),
                abstract_start: start(p["patent_abstract"].as_str().unwrap_or("")),
                listed_by: "USPTO PatentsView",
                source_type: "patent",
            }
        })
        .collect()
}

fn epo(
    c: &Client,
    key: &str,
    secret: &str,
    query: &str,
    since: Option<i64>,
    limit: usize,
) -> R<Vec<PatentHit>> {
    let tok = c.post_form(EPO_AUTH, key, secret, "grant_type=client_credentials")?;
    let token = tok["access_token"]
        .as_str()
        .ok_or_else(|| Miss("EPO OPS gave no access token".into()))?;
    let terms: Vec<String> = words(query);
    let mut cql = format!("ta all \"{}\"", terms.join(" "));
    if let Some(y) = since {
        cql.push_str(&format!(" and pd>={y}"));
    }
    let url = format!(
        "{EPO_SEARCH}?q={}&Range=1-{}",
        enc(&cql),
        limit.clamp(1, 100)
    );
    let r = c.get_with(
        &url,
        &[
            ("Authorization", format!("Bearer {token}")),
            ("Accept", "application/xml".into()),
        ],
        8 << 20,
    )?;
    Ok(epo_hits(&String::from_utf8_lossy(&r.data)))
}

fn patentsview(
    c: &Client,
    key: &str,
    query: &str,
    since: Option<i64>,
    limit: usize,
) -> R<Vec<PatentHit>> {
    let text = json!({"_or": [{"_text_all": {"patent_title": query}}, {"_text_all": {"patent_abstract": query}}]});
    let q = match since {
        Some(y) => json!({"_and": [text, {"_gte": {"patent_date": format!("{y}-01-01")}}]}),
        None => text,
    };
    let f = json!([
        "patent_id",
        "patent_title",
        "patent_date",
        "patent_abstract",
        "assignees.assignee_organization"
    ]);
    let url = format!(
        "{PATENTSVIEW}?q={}&f={}&s={}&o={}",
        enc(&q.to_string()),
        enc(&f.to_string()),
        enc(&json!([{"patent_date": "desc"}]).to_string()),
        enc(&json!({"size": limit.clamp(1, 100)}).to_string())
    );
    let r = c.get_with(&url, &[("X-Api-Key", key.to_string())], 8 << 20)?;
    let v: Value =
        serde_json::from_slice(&r.data).map_err(|_| Miss("PatentsView: invalid JSON".into()))?;
    Ok(patentsview_hits(&v))
}

pub fn search(c: &Client, query: &str, since: Option<i64>, limit: usize) -> R<Value> {
    if words(query).is_empty() {
        return miss("enter search words");
    }
    let mut hits: Vec<PatentHit> = Vec::new();
    let mut checked = Vec::new();
    if let (Some(k), Some(s)) = (env("EPO_OPS_KEY"), env("EPO_OPS_SECRET")) {
        match epo(c, &k, &s, query, since, limit) {
            Ok(h) => {
                checked.push("EPO Open Patent Services");
                hits.extend(h);
            }
            Err(e) => c.note(EPO_SEARCH, &e.0),
        }
    }
    if let Some(k) = env("PATENTSVIEW_API_KEY") {
        match patentsview(c, &k, query, since, limit) {
            Ok(h) => {
                checked.push("USPTO PatentsView");
                hits.extend(h);
            }
            Err(e) => c.note(PATENTSVIEW, &e.0),
        }
    }
    if checked.is_empty() {
        return miss(
            "patent search needs a free key: EPO_OPS_KEY and EPO_OPS_SECRET (worldwide, register at developers.epo.org) or PATENTSVIEW_API_KEY (US grants, request at patentsview.org); `patent NUMBER` reads one patent without a key",
        );
    }
    // The same invention can come back from both offices only under different
    // numbers, so merge on number alone.
    let mut seen = std::collections::HashSet::new();
    hits.retain(|h| seen.insert(h.number.clone()));
    hits.sort_by(|a, b| b.date.cmp(&a.date));
    hits.truncate(limit);
    Ok(
        json!({"checked": checked, "returned": hits.len(), "patents": hits,
        "note": "patents describe what an applicant claims, not tested results; read the claims before relying on one"}),
    )
}

/// The readable parts of a Google Patents page.
pub struct PatentPage {
    pub number: String,
    pub title: String,
    pub abstract_text: String,
    pub claims: String,
    pub description: String,
    pub inventors: Vec<String>,
    pub assignees: Vec<String>,
    pub priority_date: String,
    pub publication_date: String,
    pub cited_by: Vec<String>,
}

pub fn parse_page(html: &str) -> PatentPage {
    let doc = Html::parse_document(html);
    let sel = |s: &str| Selector::parse(s).unwrap();
    let meta = |name: &str| -> Vec<String> {
        doc.select(&sel(&format!("meta[name=\"{name}\"]")))
            .filter_map(|m| m.value().attr("content").map(clean))
            .collect()
    };
    let meta_scheme = |name: &str, scheme: &str| -> Vec<String> {
        doc.select(&sel(&format!("meta[name=\"{name}\"][scheme=\"{scheme}\"]")))
            .filter_map(|m| m.value().attr("content").map(clean))
            .collect()
    };
    let text_of = |css: &str| -> String {
        doc.select(&sel(css))
            .next()
            .map(|e| clean(&e.text().collect::<Vec<_>>().join(" ")))
            .unwrap_or_default()
    };
    let itemprop = |p: &str| -> String { text_of(&format!("[itemprop=\"{p}\"]")) };
    // The page's own publication number carries the kind code (B2, A1).
    let number = Some(normalize_number(&text_of(
        "dl dd[itemprop=\"publicationNumber\"]",
    )))
    .filter(|n| !n.is_empty())
    .or_else(|| {
        meta("citation_patent_publication_number")
            .first()
            .or(meta("citation_patent_number").first())
            .map(|n| normalize_number(n))
    })
    .unwrap_or_default();
    let claims = {
        let parts: Vec<String> = doc
            .select(&sel(
                "section[itemprop=\"claims\"] .claim, section[itemprop=\"claims\"] claim",
            ))
            .filter(|e| {
                e.value()
                    .attr("class")
                    .is_none_or(|c| !c.contains("claim-ref"))
            })
            .map(|e| {
                clean(&e.text().collect::<Vec<_>>().join(" "))
                    .replace(" ,", ",")
                    .replace(" ;", ";")
            })
            .filter(|t| !t.is_empty())
            .collect();
        let mut seen = std::collections::HashSet::new();
        // Nested claim elements repeat their parent's text; keep the outermost.
        let mut out: Vec<String> = Vec::new();
        for p in parts {
            if out.last().is_some_and(|l| l.contains(&p)) || !seen.insert(p.clone()) {
                continue;
            }
            out.push(p);
        }
        out.join("\n\n")
    };
    PatentPage {
        title: meta("DC.title").first().cloned().unwrap_or_else(|| itemprop("title")),
        abstract_text: {
            let a = text_of("section[itemprop=\"abstract\"] .abstract");
            if a.is_empty() { meta("DC.description").first().cloned().unwrap_or_default() } else { a }
        },
        claims: if claims.is_empty() { text_of("section[itemprop=\"claims\"]") } else { claims },
        description: text_of("section[itemprop=\"description\"]"),
        inventors: meta_scheme("DC.contributor", "inventor"),
        assignees: meta_scheme("DC.contributor", "assignee"),
        priority_date: itemprop("priorityDate"),
        publication_date: itemprop("publicationDate"),
        cited_by: doc
            .select(&sel("tr[itemprop=\"forwardReferencesOrig\"] [itemprop=\"publicationNumber\"], tr[itemprop=\"forwardReferencesFamily\"] [itemprop=\"publicationNumber\"]"))
            .map(|e| clean(&e.text().collect::<String>()))
            .filter(|s| !s.is_empty())
            .collect(),
        number,
    }
}

fn chunks(label: &str, text: &str, size: usize) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for sentence in text.split_inclusive(". ") {
        if cur.len() + sentence.len() > size && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        cur.push_str(sentence);
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    let n = out.len();
    out.into_iter()
        .enumerate()
        .map(|(i, t)| {
            (
                if n > 1 {
                    format!("{label} ({}/{n})", i + 1)
                } else {
                    label.to_string()
                },
                t.trim().to_string(),
            )
        })
        .collect()
}

pub fn patent(c: &Client, dbc: &mut Connection, number: &str, keep_raw: Option<&str>) -> R<Value> {
    let want = normalize_number(number);
    if want.len() < 5 || !want.chars().take(2).all(|ch| ch.is_ascii_alphabetic()) {
        return miss(
            "give a patent publication number with its country code, such as US10984580B2 or EP3654212A1",
        );
    }
    let url = page_url(&want);
    let r = c.get(&url, false)?;
    let p = parse_page(&String::from_utf8_lossy(&r.data));
    // Kind codes are optional in what people type; the rest must agree.
    let strip_kind = |s: &str| {
        s.trim_end_matches(|ch: char| ch.is_ascii_digit())
            .trim_end_matches(|ch: char| ch.is_ascii_alphabetic() && ch != 'S')
            .to_string()
    };
    if p.number.is_empty()
        || !(p.number.starts_with(&want)
            || strip_kind(&p.number) == strip_kind(&want)
            || want.starts_with(&p.number))
    {
        return miss(format!(
            "page is for {} not {want}",
            if p.number.is_empty() {
                "an unknown document"
            } else {
                &p.number
            }
        ));
    }
    if p.claims.is_empty() && p.abstract_text.is_empty() {
        return miss("patent page has no abstract or claims text");
    }
    let mut body = vec![("Abstract".to_string(), p.abstract_text.clone())];
    body.extend(chunks("Claims", &p.claims, 6000));
    body.extend(chunks("Description", &p.description, 6000));
    body.retain(|(_, t)| !t.is_empty());
    let cite = format!(
        "{}. {}. {}{}. {url}",
        if p.assignees.is_empty() {
            p.inventors.join(", ")
        } else {
            p.assignees.join(", ")
        },
        p.title,
        p.number,
        if p.publication_date.is_empty() {
            String::new()
        } else {
            format!(", published {}", p.publication_date)
        }
    );
    let meta_v = json!({
        "cite": cite, "number": p.number, "inventors": p.inventors, "assignees": p.assignees,
        "priority_date": p.priority_date, "publication_date": p.publication_date, "cited_by": p.cited_by,
    });
    let verification =
        json!({"source": "Google Patents page", "number_matches": true, "source_type": "patent"});
    let id = db::store(
        dbc,
        &db::Entry {
            ident: &format!("patent:{}", p.number),
            title: &p.title,
            source: &url,
            kind: "patent",
            body: &body,
            meta: meta_v.clone(),
            verification,
            integrity: json!({"status": "not checked (patent)"}),
            raw: Some(&r.data),
        },
        keep_raw,
    )?;
    Ok(json!({
        "id": id,
        "number": p.number,
        "title": p.title,
        "cite": cite,
        "priority_date": p.priority_date,
        "publication_date": p.publication_date,
        "assignees": p.assignees,
        "claims_words": p.claims.split_whitespace().count(),
        "cited_by_patents": p.cited_by.len(),
        "source_type": "patent",
        "note": "a patent states what its applicant claims; it is not a peer-reviewed result",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        assert_eq!(normalize_number("US 10,984,580 B2"), "US10984580B2");
        assert_eq!(
            page_url("ep3654212a1"),
            "https://patents.google.com/patent/EP3654212A1/en"
        );
    }

    #[test]
    fn epo_xml() {
        let xml = r#"<ops:world-patent-data xmlns:ops="http://ops.epo.org" xmlns="http://www.epo.org/exchange"><ops:biblio-search total-result-count="1"><ops:search-result>
          <exchange-documents><exchange-document country="EP" doc-number="4123456" kind="A1" family-id="1">
            <bibliographic-data>
              <publication-reference><document-id document-id-type="docdb"><country>EP</country><doc-number>4123456</doc-number><kind>A1</kind><date>20240117</date></document-id></publication-reference>
              <parties><applicants>
                <applicant sequence="1" data-format="docdb"><applicant-name><name>DASSAULT SYSTEMES [FR]</name></applicant-name></applicant>
                <applicant sequence="1" data-format="epodoc"><applicant-name><name>DASSAULT SYSTEMES</name></applicant-name></applicant>
              </applicants></parties>
              <invention-title lang="fr">Conception</invention-title><invention-title lang="en">Designing a 3D modeled object</invention-title>
            </bibliographic-data>
            <abstract lang="en"><p>A computer-implemented method for designing a CAD model.</p></abstract>
          </exchange-document></exchange-documents></ops:search-result></ops:biblio-search></ops:world-patent-data>"#;
        let h = epo_hits(xml);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].number, "EP4123456A1");
        assert_eq!(h[0].title, "Designing a 3D modeled object");
        assert_eq!(h[0].date, "2024-01-17");
        assert_eq!(h[0].applicants, vec!["DASSAULT SYSTEMES"]);
        assert!(h[0].abstract_start.starts_with("A computer-implemented"));
    }

    #[test]
    fn patentsview_json() {
        let v = json!({"patents": [{"patent_id": "11954412", "patent_title": "Generating CAD models", "patent_date": "2024-04-09", "patent_abstract": "x", "assignees": [{"assignee_organization": "Autodesk, Inc."}]}]});
        let h = patentsview_hits(&v);
        assert_eq!(h[0].number, "US11954412");
        assert_eq!(h[0].applicants, vec!["Autodesk, Inc."]);
    }

    #[test]
    fn google_page() {
        let html = r#"<html><head><meta name="DC.title" content="Machine learning for CAD">
          <meta name="citation_patent_publication_number" content="US:11200000:B2">
          <meta name="DC.contributor" content="Ann Lee" scheme="inventor"><meta name="DC.contributor" content="Acme Corp" scheme="assignee"></head><body>
          <section itemprop="abstract"><div class="abstract">A method generates parametric CAD models from text.</div></section>
          <section itemprop="claims"><div class="claims"><div class="claim">1. A method comprising <div class="claim-text">receiving a prompt;</div></div><div class="claim">2. The method of <span class="claim-ref">claim 1</span>, wherein the model is parametric.</div></div></section>
          <section itemprop="description"><p>Background. CAD is used widely. The invention improves it.</p></section>
          <dl><dd itemprop="publicationNumber">US11200000B2</dd></dl><dd itemprop="priorityDate">2020-05-01</dd><dd itemprop="publicationDate">2021-12-14</dd>
          <table><tr itemprop="forwardReferencesOrig"><td><span itemprop="publicationNumber">US11999999B1</span></td></tr></table>
          </body></html>"#;
        let p = parse_page(html);
        assert_eq!(p.number, "US11200000B2");
        assert_eq!(p.title, "Machine learning for CAD");
        assert!(
            p.claims
                .starts_with("1. A method comprising receiving a prompt;")
        );
        assert!(p.claims.contains("2. The method of claim 1"));
        assert_eq!(p.assignees, vec!["Acme Corp"]);
        assert_eq!(p.priority_date, "2020-05-01");
        assert_eq!(p.cited_by, vec!["US11999999B1"]);
    }
}
