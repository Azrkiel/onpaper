//! Bibliographic records from Crossref, DataCite, arXiv and OpenAlex,
//! normalised into one shape that the verifier, citation trails and
//! integrity checks share.

use serde::Serialize;
use serde_json::Value;

use crate::net::{doi_link, doi_path, enc, Client};
use crate::text::{clean, strip_markup};

pub const CROSSREF: &str = "https://api.crossref.org/works";
pub const DATACITE: &str = "https://api.datacite.org/dois";
pub const ARXIV_API: &str = "https://export.arxiv.org/api/query";
pub const OPENALEX: &str = "https://api.openalex.org/works";
pub const EP: &str = "https://www.ebi.ac.uk/europepmc/webservices/rest";

#[derive(Debug, Clone, Default, Serialize)]
pub struct Notice {
    pub kind: String,
    pub doi: String,
    pub source: String,
    pub date: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RefIn {
    pub key: String,
    pub doi: String,
    pub text: String,
    pub year: String,
    pub author: String,
    pub title: String,
    pub journal: String,
    pub volume: String,
    pub first_page: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Record {
    pub doi: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub arxiv: String,
    pub title: String,
    pub authors: Vec<String>,
    pub year: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<u32>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub page_range: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub volume: String,
    pub venue: String,
    pub kind: String,
    pub registry: String,
    pub is_preprint: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub preprint_of: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub has_preprint: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub updates: Vec<Notice>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub update_to: Vec<Notice>,
    #[serde(skip)]
    pub references: Vec<RefIn>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub journal_ref: String,
}

fn s(v: &Value) -> String {
    match v {
        Value::String(x) => x.clone(),
        Value::Number(n) => n.to_string(),
        Value::Array(a) => a.first().map(s).unwrap_or_default(),
        _ => String::new(),
    }
}

fn page_count(range: &str) -> Option<u32> {
    let r = range.replace('–', "-");
    let (a, b) = r.split_once('-')?;
    let (a, b): (u32, u32) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    (b >= a && b - a < 2000).then(|| b - a + 1)
}

fn notices(v: &Value) -> Vec<Notice> {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|n| Notice {
                    kind: s(&n["type"]).to_lowercase().replace('_', " "),
                    doi: s(&n["DOI"]).to_lowercase(),
                    source: s(&n["source"]),
                    date: n["updated"]["date-parts"][0]
                        .as_array()
                        .map(|p| p.iter().map(|x| x.to_string()).collect::<Vec<_>>().join("-"))
                        .unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn rel_ids(m: &Value, key: &str) -> Vec<String> {
    m["relation"][key]
        .as_array()
        .map(|a| a.iter().filter(|r| s(&r["id-type"]) == "doi").map(|r| s(&r["id"]).to_lowercase()).collect())
        .unwrap_or_default()
}

pub fn from_crossref(m: &Value) -> Record {
    if !m.is_object() {
        return Record::default();
    }
    let range = s(&m["page"]);
    let title = strip_markup(&clean(
        &m["title"].as_array().map(|a| a.iter().map(s).collect::<Vec<_>>().join(" ")).unwrap_or_default(),
    ));
    let subtitle = strip_markup(&s(&m["subtitle"]));
    let year = m["issued"]["date-parts"][0][0]
        .as_i64()
        .or_else(|| m["published"]["date-parts"][0][0].as_i64())
        .or_else(|| m["created"]["date-parts"][0][0].as_i64());
    let kind = s(&m["type"]);
    let references = m["reference"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|r| {
                    let mut x = RefIn {
                        key: s(&r["key"]),
                        doi: s(&r["DOI"]).to_lowercase(),
                        text: strip_markup(&s(&r["unstructured"])),
                        year: s(&r["year"]),
                        author: s(&r["author"]),
                        title: strip_markup(&s(&r["article-title"])),
                        journal: strip_markup(&s(&r["journal-title"])),
                        volume: s(&r["volume"]),
                        first_page: s(&r["first-page"]),
                    };
                    if x.title.is_empty() {
                        x.title = strip_markup(&s(&r["volume-title"]));
                    }
                    if x.text.is_empty() {
                        x.text = clean(&format!(
                            "{} {} {} {} {} {}",
                            x.author, x.title, x.journal, x.volume, x.first_page, x.year
                        ));
                    }
                    x
                })
                .collect()
        })
        .unwrap_or_default();
    Record {
        doi: s(&m["DOI"]).to_lowercase(),
        title: if subtitle.is_empty() || title.contains(&subtitle) { title } else { format!("{title}: {subtitle}") },
        authors: m["author"]
            .as_array()
            .map(|a| a.iter().map(|x| if x["family"].is_string() { s(&x["family"]) } else { s(&x["name"]) }).filter(|n| !n.is_empty()).collect())
            .unwrap_or_default(),
        year,
        pages: page_count(&range),
        page_range: range,
        volume: s(&m["volume"]),
        venue: strip_markup(&s(&m["container-title"])),
        is_preprint: kind == "posted-content" && s(&m["subtype"]) != "other",
        kind,
        registry: "Crossref".into(),
        preprint_of: rel_ids(m, "is-preprint-of"),
        has_preprint: rel_ids(m, "has-preprint"),
        updates: notices(&m["updated-by"]),
        update_to: notices(&m["update-to"]),
        references,
        ..Default::default()
    }
}

pub fn from_datacite(a: &Value) -> Record {
    if !a.is_object() {
        return Record::default();
    }
    let doi = s(&a["doi"]).to_lowercase();
    let arxiv = doi.strip_prefix("10.48550/arxiv.").map(String::from).unwrap_or_default();
    let related = |types: &[&str]| -> Vec<String> {
        a["relatedIdentifiers"]
            .as_array()
            .map(|r| {
                r.iter()
                    .filter(|x| s(&x["relatedIdentifierType"]) == "DOI" && types.contains(&s(&x["relationType"]).as_str()))
                    .map(|x| s(&x["relatedIdentifier"]).to_lowercase().trim_start_matches("https://doi.org/").to_string())
                    .filter(|d| !d.starts_with("10.48550/"))
                    .collect()
            })
            .unwrap_or_default()
    };
    let kind = s(&a["types"]["resourceTypeGeneral"]);
    Record {
        title: strip_markup(&s(&a["titles"][0]["title"])),
        authors: a["creators"]
            .as_array()
            .map(|c| {
                c.iter()
                    .map(|x| {
                        let f = s(&x["familyName"]);
                        if f.is_empty() { last_name(&s(&x["name"])) } else { f }
                    })
                    .collect()
            })
            .unwrap_or_default(),
        year: a["publicationYear"].as_i64().or_else(|| s(&a["publicationYear"]).parse().ok()),
        venue: s(&a["publisher"]),
        is_preprint: !arxiv.is_empty() || kind == "Preprint",
        preprint_of: related(&["IsPreviousVersionOf", "IsPreprintOf"]),
        kind,
        registry: "DataCite".into(),
        doi,
        arxiv,
        ..Default::default()
    }
}

/// "Lastname, First" or "First M. Lastname" -> "Lastname".
pub fn last_name(name: &str) -> String {
    if let Some((family, _)) = name.split_once(',') {
        return family.trim().to_string();
    }
    let parts: Vec<&str> = name.split_whitespace().collect();
    match parts.as_slice() {
        [] => String::new(),
        [one] => one.to_string(),
        [.., penult, last] if matches!(penult.to_lowercase().as_str(), "van" | "von" | "de" | "der" | "da" | "le" | "la" | "di" | "del") => {
            format!("{penult} {last}")
        }
        [.., last] => last.trim_end_matches(['.', ',']).to_string(),
    }
}

/// Parse an arXiv Atom feed into records.
pub fn parse_arxiv_feed(data: &[u8]) -> Vec<Record> {
    let Ok(text) = std::str::from_utf8(data) else { return vec![] };
    let Ok(doc) = roxmltree::Document::parse(text) else { return vec![] };
    let mut out = Vec::new();
    for entry in doc.descendants().filter(|n| n.tag_name().name() == "entry") {
        let child = |name: &str| -> String {
            entry
                .children()
                .find(|n| n.tag_name().name() == name)
                .map(|n| clean(&n.descendants().filter(|t| t.is_text()).filter_map(|t| t.text()).collect::<String>()))
                .unwrap_or_default()
        };
        let id = child("id");
        let Some(raw) = id.split("/abs/").nth(1).map(String::from) else { continue };
        // Strip only a trailing version suffix like v3.
        let base = match raw.rfind('v') {
            Some(i) if i + 1 < raw.len() && raw[i + 1..].chars().all(|c| c.is_ascii_digit()) => raw[..i].to_string(),
            _ => raw.clone(),
        };
        let title = child("title");
        if title.is_empty() || title == "Error" {
            continue;
        }
        let authors = entry
            .children()
            .filter(|n| n.tag_name().name() == "author")
            .filter_map(|a| a.children().find(|n| n.tag_name().name() == "name").and_then(|n| n.text()))
            .map(last_name)
            .collect();
        let published = child("published");
        out.push(Record {
            doi: format!("10.48550/arxiv.{}", base.to_lowercase()),
            arxiv: base,
            title,
            authors,
            year: published.get(..4).and_then(|y| y.parse().ok()),
            venue: "arXiv".into(),
            kind: "preprint".into(),
            registry: "arXiv".into(),
            is_preprint: true,
            preprint_of: {
                let d = child("doi").to_lowercase();
                if d.is_empty() { vec![] } else { vec![d] }
            },
            journal_ref: child("journal_ref"),
            ..Default::default()
        });
    }
    out
}

pub fn crossref(c: &Client, doi: &str) -> Option<Record> {
    let v = c.api(&format!("{CROSSREF}/{}", doi_path(doi)));
    let r = from_crossref(&v["message"]);
    (!r.doi.is_empty()).then_some(r)
}

pub fn datacite(c: &Client, doi: &str) -> Option<Record> {
    let v = c.api(&format!("{DATACITE}/{}", doi_path(doi)));
    let r = from_datacite(&v["data"]["attributes"]);
    (!r.doi.is_empty()).then_some(r)
}

pub fn arxiv(c: &Client, id: &str) -> Option<Record> {
    let r = c.get_limited(&format!("{ARXIV_API}?id_list={}", enc(id)), false, 1 << 20).ok()?;
    parse_arxiv_feed(&r.data).into_iter().next()
}

pub fn arxiv_id_of(doi: &str) -> Option<String> {
    doi.to_lowercase().strip_prefix("10.48550/arxiv.").map(String::from)
}

/// Best available record for a DOI (or arXiv ID).
pub fn lookup(c: &Client, doi: &str, arxiv_id: &str) -> Option<Record> {
    let ax = if arxiv_id.is_empty() { arxiv_id_of(doi).unwrap_or_default() } else { arxiv_id.to_string() };
    if !ax.is_empty() {
        if let Some(r) = arxiv(c, &ax) {
            return Some(r);
        }
        return datacite(c, &format!("10.48550/arxiv.{ax}"));
    }
    crossref(c, doi).or_else(|| datacite(c, doi))
}

/// "Jumper J, Evans R, Pritzel A, et al. (2021). Title. Venue 596, 583-589. https://doi.org/..."
pub fn citation(r: &Record, link: &str) -> String {
    let mut au: Vec<String> = r.authors.iter().take(3).cloned().collect();
    if r.authors.len() > 3 {
        au.push("et al.".into());
    }
    let mut out = String::new();
    if !au.is_empty() {
        out.push_str(&au.join(", "));
        out.push(' ');
    }
    if let Some(y) = r.year {
        out.push_str(&format!("({y}). "));
    }
    out.push_str(r.title.trim_end_matches('.'));
    out.push_str(". ");
    if !r.venue.is_empty() {
        out.push_str(&r.venue);
        if !r.volume.is_empty() {
            out.push_str(&format!(" {}", r.volume));
        }
        if !r.page_range.is_empty() {
            out.push_str(&format!(", {}", r.page_range));
        }
        out.push_str(". ");
    }
    out.push_str(link);
    out
}

pub fn link_for(r: &Record) -> String {
    if !r.doi.is_empty() {
        doi_link(&r.doi)
    } else if !r.arxiv.is_empty() {
        format!("https://arxiv.org/abs/{}", r.arxiv)
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(last_name("Ashish Vaswani"), "Vaswani");
        assert_eq!(last_name("Laurens van der Maaten"), "der Maaten");
        assert_eq!(last_name("Kingma, Diederik P."), "Kingma");
        assert_eq!(page_count("583-589"), Some(7));
        assert_eq!(page_count("e124"), None);
    }

    #[test]
    fn arxiv_feed() {
        let feed = br#"<feed xmlns="http://www.w3.org/2005/Atom" xmlns:arxiv="http://arxiv.org/schemas/atom"><entry><id>http://arxiv.org/abs/1412.6980v9</id><published>2014-12-22T13:54:29Z</published><title>Adam: A Method for
 Stochastic Optimization</title><author><name>Diederik P. Kingma</name></author><author><name>Jimmy Ba</name></author></entry></feed>"#;
        let r = parse_arxiv_feed(feed);
        assert_eq!(r[0].arxiv, "1412.6980");
        assert_eq!(r[0].title, "Adam: A Method for Stochastic Optimization");
        assert_eq!(r[0].authors, ["Kingma", "Ba"]);
        assert_eq!(r[0].doi, "10.48550/arxiv.1412.6980");
    }
}
