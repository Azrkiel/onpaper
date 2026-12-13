//! Registry search: Crossref, DataCite and arXiv, with Europe PMC as a fallback.

use serde::Serialize;
use serde_json::Value;

use crate::meta::{self, ARXIV_API, CROSSREF, DATACITE, EP};
use crate::net::{enc, Client};
use crate::text::{strip_markup, title_matches, words};

#[derive(Serialize, Clone, Debug)]
pub struct Hit {
    pub title: String,
    pub doi: String,
    pub year: Option<i64>,
    pub authors: Vec<String>,
    pub registry: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub kind: String,
    /// Share of the hit's title found, in order, in the query (0..1). A printed
    /// reference carries its title whole, so 0.9 or more marks a confident match.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_match: Option<f64>,
    /// paper, preprint or dataset: what kind of source this is.
    pub source_type: &'static str,
}

/// What kind of source a registry record is, from its registry and type.
pub fn source_type_of(registry: &str, kind: &str) -> &'static str {
    let k = kind.to_lowercase();
    if registry.eq_ignore_ascii_case("arxiv") || k == "preprint" || k == "posted-content" {
        "preprint"
    } else if k == "dataset" || k == "software" {
        "dataset"
    } else {
        "paper"
    }
}

/// Below this share of its title in the query, a hit is a guess, not a match.
pub const CONFIDENT: f64 = 0.9;

fn year_of(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.get(..4).and_then(|y| y.parse().ok()),
        _ => None,
    }
}

pub fn crossref_hits(v: &Value) -> Vec<Hit> {
    v["message"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        // Figures, tables and supplementary files ("component") are parts of
        // another work, not works to cite.
        .filter(|it| it["type"].as_str() != Some("component"))
        .filter_map(|it| {
            let title = strip_markup(it["title"][0].as_str()?);
            let doi = it["DOI"].as_str()?.to_lowercase();
            (!title.is_empty()).then(|| Hit {
                title,
                doi,
                year: year_of(&it["issued"]["date-parts"][0][0]),
                authors: it["author"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|a| a["family"].as_str().or(a["name"].as_str()).unwrap_or("").to_string())
                    .collect(),
                registry: "Crossref".into(),
                kind: it["type"].as_str().unwrap_or("").into(),
                source_type: "paper",
                title_match: None,
            })
        })
        .collect()
}

pub fn datacite_hits(v: &Value) -> Vec<Hit> {
    v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let a = &r["attributes"];
            Some(Hit {
                title: strip_markup(a["titles"][0]["title"].as_str()?),
                doi: a["doi"].as_str()?.to_lowercase(),
                year: year_of(&a["publicationYear"]),
                authors: a["creators"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| c["familyName"].as_str().or(c["name"].as_str()).unwrap_or("").to_string())
                    .collect(),
                registry: "DataCite".into(),
                kind: a["types"]["resourceTypeGeneral"].as_str().unwrap_or("").into(),
                source_type: "paper",
                title_match: None,
            })
        })
        .collect()
}

pub fn arxiv_query(c: &Client, query: &str, rows: usize) -> Vec<meta::Record> {
    // arXiv's search drops stop words, and an AND clause on one matches nothing.
    const STOP: &[&str] = &["a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "into", "is", "it", "its", "of", "on", "or", "that", "the", "to", "was", "with"];
    let terms: Vec<String> = words(query).into_iter().filter(|w| w.len() > 1 && !STOP.contains(&w.as_str())).take(12).collect();
    if terms.is_empty() {
        return vec![];
    }
    let q = terms.iter().map(|w| format!("all:{w}")).collect::<Vec<_>>().join(" AND ");
    match c.get(&format!("{ARXIV_API}?search_query={}&max_results={rows}", enc(&q)), false) {
        Ok(r) => meta::parse_arxiv_feed(&r.data),
        Err(e) => {
            c.note("arXiv search", &e.0);
            vec![]
        }
    }
}

pub fn search(c: &Client, query: &str, limit: usize) -> Vec<Hit> {
    let count = (2 * limit).clamp(10, 100);
    let mut results = crossref_hits(&c.api(&format!("{CROSSREF}?query.bibliographic={}&rows={count}", enc(query))));
    let qwords = words(query);
    // Use the best overlapping registry title to split a title-plus-author query.
    let mut expression = qwords.join(" ");
    for it in results.iter().take(4) {
        let tw = words(&it.title);
        if tw.len() >= 3 && title_matches(&it.title, query) {
            let extra: Vec<String> = qwords.iter().filter(|w| !tw.contains(w)).cloned().collect();
            expression = format!("titles.title:\"{}\"", tw.join(" "));
            for w in extra {
                if w.len() == 4 && w.chars().all(|c| c.is_ascii_digit()) {
                    expression += &format!(" AND publicationYear:{w}");
                } else {
                    expression += &format!(" AND creators.name:\"{w}\"");
                }
            }
            break;
        }
    }
    results.extend(datacite_hits(&c.api(&format!("{DATACITE}?query={}&page[size]={count}", enc(&expression)))));
    // arXiv-only works (many ML papers) have no Crossref record of their own.
    for r in arxiv_query(c, query, 5) {
        results.push(Hit {
            title: r.title,
            doi: r.doi,
            year: r.year,
            authors: r.authors,
            registry: "arXiv".into(),
            kind: "preprint".into(),
            source_type: "paper",
            title_match: None,
        });
    }
    if results.is_empty() {
        let v = c.api(&format!("{EP}/search?query={}&pageSize={limit}&format=json", enc(query)));
        for it in v["resultList"]["result"].as_array().into_iter().flatten() {
            if let (Some(doi), Some(title)) = (it["doi"].as_str(), it["title"].as_str()) {
                results.push(Hit {
                    title: strip_markup(title),
                    doi: doi.to_lowercase(),
                    year: year_of(&it["pubYear"]),
                    authors: vec![it["authorString"].as_str().unwrap_or("").to_string()],
                    registry: "Europe PMC".into(),
                    kind: String::new(),
                    source_type: "paper",
                    title_match: None,
                });
            }
        }
    }
    for h in results.iter_mut() {
        h.source_type = source_type_of(&h.registry, &h.kind);
    }
    let hits = rank(results, query, limit);
    if !hits.is_empty() && !hits.iter().any(|h| h.title_match.is_some_and(|m| m >= CONFIDENT)) {
        c.note(
            "search",
            "no confident match: no result's full title appears in the query; treat these as guesses and check before citing",
        );
    }
    hits
}

pub fn rank(mut results: Vec<Hit>, query: &str, limit: usize) -> Vec<Hit> {
    let qlist = words(query);
    for it in results.iter_mut() {
        let mut m = crate::text::title_score(&it.title, query);
        // A short, generic title ("Text Generation", "CAD") can sit inside almost
        // any query. Count it as found only when it appears as a phrase and is
        // most of the query, or the query also names one of its authors.
        // A short, generic title ("Text Generation", "Geometric Dimensioning
        // and Tolerancing") can sit inside a topic query. Count it as found
        // only when it appears as a phrase and the rest of the query reads as
        // a reference to it: its author or year, or nothing much else.
        let title_words = words(&it.title);
        let tw = title_words.len();
        if tw <= 5 && m >= CONFIDENT {
            let phrase = title_matches(&it.title, query);
            let hay = crate::text::joined(query);
            let author = it.authors.iter().any(|a| crate::text::name_in(a, &hay));
            let year = it.year.is_some_and(|y| qlist.contains(&y.to_string()));
            let extra = qlist.iter().filter(|w| !title_words.contains(w)).count();
            if !phrase || (!author && !year && (extra >= 2 || tw * 2 < qlist.len())) {
                m = m.min(0.6);
            }
        }
        it.title_match = Some((m * 100.0).round() / 100.0);
    }
    let qwords: std::collections::HashSet<String> = qlist.into_iter().collect();
    let key = |it: &Hit| {
        let tw: std::collections::HashSet<String> = words(&it.title).into_iter().collect();
        let aw: std::collections::HashSet<String> = words(&it.authors.join(" ")).into_iter().collect();
        let year = it.year.map(|y| y.to_string()).unwrap_or_default();
        let overlap = qwords.iter().filter(|w| tw.contains(*w) || aw.contains(*w) || **w == year).count();
        let share = qwords.iter().filter(|w| tw.contains(*w)).count() as f64 / tw.len().max(1) as f64;
        let earliest = match it.year {
            Some(y) if tw.len() >= 3 && title_matches(&it.title, query) => -y,
            _ => -9999,
        };
        // Registry copies (JSTOR 10.2307) and components lose ties to the publisher record.
        let primary = !it.doi.starts_with("10.2307/") && it.kind != "component" && it.kind != "peer-review";
        // A hit whose whole title is in the query outranks any partial overlap.
        let confident = it.title_match.is_some_and(|m| m >= CONFIDENT);
        (confident, overlap, (share * 1000.0) as i64, !aw.is_empty(), earliest, primary)
    };
    results.sort_by(|a, b| key(b).cmp(&key(a)));
    let mut seen = std::collections::HashSet::new();
    results.retain(|it| seen.insert(it.doi.to_lowercase()));
    results.truncate(limit);
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_title_and_author() {
        let mk = |t: &str, d: &str, y, a: &str| Hit {
            title: t.into(),
            doi: d.into(),
            year: Some(y),
            authors: vec![a.into()],
            registry: "Crossref".into(),
            kind: String::new(),
            source_type: "paper",
            title_match: None,
        };
        let r = rank(
            vec![
                mk("Attention is not all you need", "10.1/x", 2021, "Dong"),
                mk("Attention is all you need", "10.48550/arxiv.1706.03762", 2017, "Vaswani"),
            ],
            "attention is all you need vaswani",
            5,
        );
        assert_eq!(r[0].doi, "10.48550/arxiv.1706.03762");
        assert_eq!(r[0].title_match, Some(1.0));
    }

    #[test]
    fn short_generic_titles_are_not_confident() {
        let mk = |t: &str, a: &str| Hit {
            title: t.into(),
            doi: format!("10.1/{t}"),
            year: Some(2020),
            authors: vec![a.into()],
            registry: "Crossref".into(),
            kind: String::new(),
            source_type: "paper",
            title_match: None,
        };
        let r = rank(vec![mk("Text Generation", "Lee"), mk("CAD", "Kim")], "text-to-CAD generation", 5);
        assert!(r.iter().all(|h| h.title_match.unwrap() < CONFIDENT), "{r:?}");
        // A short title is still confident when the query is a reference naming its authors.
        let r = rank(vec![mk("Layer normalization", "Ba")], "Ba JL, Kiros JR, Hinton GE. Layer normalization. arXiv preprint 2016", 5);
        assert_eq!(r[0].title_match, Some(1.0));
        let r = rank(vec![mk("DeepCAD", "Wu")], "DeepCAD", 5);
        assert_eq!(r[0].title_match, Some(1.0));
        // A generic book title inside a topic query is a guess.
        let r = rank(
            vec![mk("Geometric Dimensioning and Tolerancing", "Krulikowski")],
            "geometric dimensioning and tolerancing large language model",
            5,
        );
        assert!(r[0].title_match.unwrap() < CONFIDENT, "{r:?}");
        // The same title cited with its year still counts.
        let r = rank(
            vec![mk("Geometric Dimensioning and Tolerancing", "Krulikowski")],
            "Geometric Dimensioning and Tolerancing. Delmar, 2020",
            5,
        );
        assert_eq!(r[0].title_match, Some(1.0));
    }

    #[test]
    fn overlap_later_in_title_counts() {
        let s = crate::text::title_score("A dual-head self-reflective framework for text-to-CAD generation", "text to CAD generation");
        assert!((s - 4.0 / 11.0).abs() < 1e-9, "{s}");
    }

    #[test]
    fn crossref_components_and_entities() {
        let v = serde_json::json!({"message": {"items": [
            {"title": ["Use of Model-Based Definition to Support Learning of GD&amp;T"], "DOI": "10.18260/1-2--29066", "type": "proceedings-article"},
            {"title": ["Table 2: Evaluation of ML models"], "DOI": "10.7717/peerj.15797/table-2", "type": "component"}
        ]}});
        let h = crossref_hits(&v);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].title, "Use of Model-Based Definition to Support Learning of GD&T");
    }

    #[test]
    fn near_miss_is_not_confident() {
        // FastQC has no registry record; a similar tool's paper must not pass as it.
        let hit = Hit {
            title: "Quack: A quality assurance tool for high throughput sequence data".into(),
            doi: "10.1/quack".into(),
            year: Some(2017),
            authors: vec!["Thrash".into()],
            registry: "Crossref".into(),
            kind: String::new(),
            source_type: "paper",
            title_match: None,
        };
        let r = rank(vec![hit], "Andrews S. FastQC: a quality control tool for high throughput sequence data. 2010", 5);
        assert!(r[0].title_match.unwrap() < CONFIDENT);
    }
}
