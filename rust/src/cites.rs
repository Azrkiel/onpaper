//! Forward citations: works that cite a given paper, so a trail reaches newer
//! work and not only older references. OpenAlex and Semantic Scholar each
//! keep their own citation index; results from both are merged, and each
//! entry says which index listed it. These are the indexes' matches, not
//! checked against the citing paper's printed references: fetch a paper to
//! verify it before citing it.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::{Value, json};

use crate::fetch::parse_ref;
use crate::meta::{self, OPENALEX};
use crate::net::{Client, R, doi_link, doi_path, enc, miss};
use crate::text::words;

pub const S2: &str = "https://api.semanticscholar.org/graph/v1/paper";

#[derive(Serialize, Clone, Debug, Default)]
pub struct Citing {
    pub title: String,
    pub year: Option<i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub doi: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub arxiv: String,
    pub link: String,
    pub authors: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cited_by: Option<i64>,
    pub source_type: &'static str,
    pub listed_by: Vec<&'static str>,
}

#[derive(Clone, Debug)]
pub struct Opts {
    pub limit: usize,
    pub since: Option<i64>,
    pub query: Option<String>,
    /// "recent", "cited" or "relevance".
    pub sort: String,
}

fn link(doi: &str, arxiv: &str) -> String {
    if !arxiv.is_empty() {
        format!("https://arxiv.org/abs/{arxiv}")
    } else if !doi.is_empty() {
        doi_link(doi)
    } else {
        String::new()
    }
}

fn key(c: &Citing) -> String {
    if !c.arxiv.is_empty() {
        format!("arxiv:{}", c.arxiv.to_lowercase())
    } else if let Some(id) = meta::arxiv_id_of(&c.doi) {
        format!("arxiv:{id}")
    } else if !c.doi.is_empty() {
        c.doi.to_lowercase()
    } else {
        words(&c.title).join(" ")
    }
}

pub fn openalex_hits(v: &Value) -> Vec<Citing> {
    v["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|it| {
            let title = it["title"]
                .as_str()
                .or(it["display_name"].as_str())?
                .to_string();
            let doi = it["doi"]
                .as_str()
                .unwrap_or("")
                .trim_start_matches("https://doi.org/")
                .to_lowercase();
            let arxiv = meta::arxiv_id_of(&doi).unwrap_or_default();
            let kind = it["type"].as_str().unwrap_or("");
            Some(Citing {
                link: link(&doi, &arxiv),
                year: it["publication_year"].as_i64(),
                authors: it["authorships"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(3)
                    .filter_map(|a| a["author"]["display_name"].as_str().map(meta::last_name))
                    .collect(),
                cited_by: it["cited_by_count"].as_i64(),
                source_type: if kind == "preprint" || !arxiv.is_empty() {
                    "preprint"
                } else {
                    "paper"
                },
                listed_by: vec!["OpenAlex"],
                title,
                doi,
                arxiv,
            })
        })
        .collect()
}

pub fn s2_hits(v: &Value) -> Vec<Citing> {
    v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let p = &row["citingPaper"];
            let title = p["title"].as_str()?.to_string();
            let doi = p["externalIds"]["DOI"]
                .as_str()
                .unwrap_or("")
                .to_lowercase();
            let arxiv = p["externalIds"]["ArXiv"].as_str().unwrap_or("").to_string();
            Some(Citing {
                link: link(&doi, &arxiv),
                year: p["year"].as_i64(),
                authors: p["authors"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(3)
                    .filter_map(|a| a["name"].as_str().map(meta::last_name))
                    .collect(),
                cited_by: p["citationCount"].as_i64(),
                source_type: if doi.is_empty() || doi.starts_with("10.48550/") {
                    "preprint"
                } else {
                    "paper"
                },
                listed_by: vec!["Semantic Scholar"],
                title,
                doi: if doi.is_empty() && !arxiv.is_empty() {
                    format!("10.48550/arxiv.{}", arxiv.to_lowercase())
                } else {
                    doi
                },
                arxiv,
            })
        })
        .collect()
}

/// Merge lists from both indexes, filter and sort.
pub fn merge(lists: Vec<Vec<Citing>>, o: &Opts) -> Vec<Citing> {
    let mut by: HashMap<String, Citing> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for c in lists.into_iter().flatten() {
        let k = key(&c);
        match by.get_mut(&k) {
            Some(prev) => {
                for s in c.listed_by {
                    if !prev.listed_by.contains(&s) {
                        prev.listed_by.push(s);
                    }
                }
                prev.cited_by = prev.cited_by.max(c.cited_by);
                if prev.year.is_none() {
                    prev.year = c.year;
                }
            }
            None => {
                order.push(k.clone());
                by.insert(k, c);
            }
        }
    }
    let qw: Vec<String> = o.query.as_deref().map(words).unwrap_or_default();
    let mut out: Vec<Citing> = order
        .into_iter()
        .filter_map(|k| by.remove(&k))
        .filter(|c| o.since.is_none_or(|s| c.year.is_some_and(|y| y >= s)))
        .filter(|c| {
            // Every query word in the title: the indexes' own full-text match
            // reaches abstracts too, so the filter here only tightens.
            qw.is_empty() || {
                let tw = words(&c.title);
                qw.iter()
                    .all(|w| tw.iter().any(|t| t.starts_with(w.as_str())))
            }
        })
        .collect();
    let rel = |c: &Citing| -> usize { qw.iter().filter(|w| words(&c.title).contains(w)).count() };
    match o.sort.as_str() {
        "cited" => out.sort_by(|a, b| b.cited_by.cmp(&a.cited_by)),
        "relevance" => out.sort_by(|a, b| rel(b).cmp(&rel(a)).then(b.cited_by.cmp(&a.cited_by))),
        _ => out.sort_by(|a, b| b.year.cmp(&a.year).then(b.cited_by.cmp(&a.cited_by))),
    }
    out.truncate(o.limit);
    out
}

pub fn cited_by(c: &Client, reference: &str, o: &Opts) -> R<Value> {
    let t = parse_ref(reference)?;
    if t.doi.is_empty() {
        return miss("cited-by needs a DOI or arXiv ID");
    }
    let rec = meta::lookup(c, &t.doi, &t.arxiv);
    let mut lists = Vec::new();
    let mut checked = Vec::new();
    let mut total: Option<i64> = None;

    // OpenAlex: find the work, then the works whose reference lists include it.
    let w = c.api(&format!(
        "{OPENALEX}/https://doi.org/{}?select=id,cited_by_count",
        doi_path(&t.doi)
    ));
    if let Some(id) = w["id"].as_str().and_then(|u| u.rsplit('/').next()) {
        total = w["cited_by_count"].as_i64();
        let mut filter = format!("cites:{id}");
        if let Some(s) = o.since {
            filter.push_str(&format!(",from_publication_date:{s}-01-01"));
        }
        let sort = match (o.sort.as_str(), &o.query) {
            ("cited", _) => "&sort=cited_by_count:desc",
            ("relevance", Some(_)) => "&sort=relevance_score:desc",
            _ => "&sort=publication_date:desc",
        };
        let search = o
            .query
            .as_deref()
            .map(|q| format!("&search={}", enc(q)))
            .unwrap_or_default();
        let v = c.api(&format!(
            "{OPENALEX}?filter={filter}{search}{sort}&per-page={}&select=id,doi,title,publication_year,authorships,cited_by_count,type",
            o.limit.clamp(10, 200)
        ));
        if v["results"].is_array() {
            checked.push("OpenAlex");
            lists.push(openalex_hits(&v));
        }
    }
    // Semantic Scholar: often lists arXiv preprints sooner.
    let s2_id = if !t.arxiv.is_empty() {
        format!("ARXIV:{}", t.arxiv)
    } else {
        format!("DOI:{}", t.doi)
    };
    let v = c.api(&format!(
        "{S2}/{}/citations?fields=title,year,externalIds,authors,citationCount&limit=1000",
        enc(&s2_id)
    ));
    if v["data"].is_array() {
        checked.push("Semantic Scholar");
        lists.push(s2_hits(&v));
    }
    if checked.is_empty() {
        return miss("no citation index answered (OpenAlex and Semantic Scholar)");
    }
    let citing = merge(lists, o);
    let work = rec
        .as_ref()
        .map(|r| meta::citation(r, &meta::link_for(r)))
        .unwrap_or_else(|| doi_link(&t.doi));
    Ok(json!({
        "work": work,
        "cited_by_count": total,
        "checked": checked,
        "returned": citing.len(),
        "citing": citing,
        "note": "listed by citation indexes, not checked against each citing paper's printed references; fetch a paper before citing it",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> Opts {
        Opts {
            limit: 10,
            since: None,
            query: None,
            sort: "recent".into(),
        }
    }

    #[test]
    fn merges_indexes_and_filters() {
        let oa = json!({"results": [
            {"title": "BenchCAD: industrial CAD benchmark", "doi": "https://doi.org/10.48550/arxiv.2605.10865", "publication_year": 2026, "type": "preprint", "cited_by_count": 3, "authorships": [{"author": {"display_name": "Ann Lee"}}]},
            {"title": "Old text to shape work", "doi": "https://doi.org/10.1/old", "publication_year": 2022, "type": "article", "cited_by_count": 40, "authorships": []}
        ]});
        let s2 = json!({"data": [
            {"citingPaper": {"title": "BenchCAD: Industrial CAD Benchmark", "year": 2026, "externalIds": {"ArXiv": "2605.10865"}, "authors": [{"name": "Ann Lee"}], "citationCount": 5}},
            {"citingPaper": {"title": "RealCADBench", "year": 2026, "externalIds": {"ArXiv": "2609.03773"}, "authors": [], "citationCount": 1}}
        ]});
        let all = merge(vec![openalex_hits(&oa), s2_hits(&s2)], &opts());
        assert_eq!(all.len(), 3);
        let bench = all
            .iter()
            .find(|c| c.title.starts_with("BenchCAD"))
            .unwrap();
        assert_eq!(bench.listed_by, vec!["OpenAlex", "Semantic Scholar"]);
        assert_eq!(bench.cited_by, Some(5));
        assert_eq!(bench.link, "https://arxiv.org/abs/2605.10865");
        assert_eq!(all.last().unwrap().year, Some(2022));
        let recent = merge(
            vec![openalex_hits(&oa), s2_hits(&s2)],
            &Opts {
                since: Some(2025),
                query: Some("bench".into()),
                ..opts()
            },
        );
        assert_eq!(recent.len(), 1);
        let cited = merge(
            vec![openalex_hits(&oa)],
            &Opts {
                sort: "cited".into(),
                ..opts()
            },
        );
        assert_eq!(cited[0].cited_by, Some(40));
    }
}
