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
    /// With --query: where the words were found ("title", or "abstract or
    /// full text" when only OpenAlex's search matched them).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_in: Option<&'static str>,
    /// Returned by an OpenAlex search for the query words.
    #[serde(skip)]
    pub search_hit: bool,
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
                matched_in: None,
                search_hit: false,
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
                matched_in: None,
                search_hit: false,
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

/// Query alternatives: "a b OR c" is (a and b) or c. Each typed term keeps
/// its parts together, so "GD&T" must appear as "GD" then "T". Quotes are
/// ignored.
fn query_groups(q: &str) -> Vec<Vec<Vec<String>>> {
    q.split(" OR ")
        .map(|g| {
            g.replace('"', " ")
                .split_whitespace()
                .map(words)
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|g| !g.is_empty())
        .collect()
}

/// One query word against one title word. Longer words match as prefixes;
/// short ones ("ISO", "GD") only whole, so
/// they do not match "IsoGAN".
fn word_hit(q: &str, t: &str) -> bool {
    if q.chars().count() <= 3 {
        return t == q;
    }
    // A light stem, so "tolerance" also finds "tolerancing" and "tolerances".
    let stem = q.strip_suffix("es").or_else(|| q.strip_suffix('s')).or_else(|| q.strip_suffix('e')).filter(|s| s.chars().count() >= 4).unwrap_or(q);
    t.starts_with(stem)
}

/// Every term of some group appears in the title, its parts consecutive.
fn title_has(groups: &[Vec<Vec<String>>], title: &str) -> bool {
    let tw = words(title);
    groups.iter().any(|g| {
        g.iter().all(|term| {
            tw.windows(term.len())
                .any(|win| term.iter().zip(win).all(|(q, t)| word_hit(q, t)))
        })
    })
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
                prev.search_hit |= c.search_hit;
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
    let groups = o.query.as_deref().map(query_groups).unwrap_or_default();
    let mut out: Vec<Citing> = order
        .into_iter()
        .filter_map(|k| by.remove(&k))
        .filter(|c| o.since.is_none_or(|s| c.year.is_some_and(|y| y >= s)))
        .filter_map(|mut c| {
            if groups.is_empty() {
                return Some(c);
            }
            // A title match is checked here; OpenAlex's own search also reaches
            // abstracts and full text, which is where tolerancing or standards
            // work usually names its subject. Semantic Scholar's list has no
            // search, so its entries need the words in the title.
            if title_has(&groups, &c.title) {
                c.matched_in = Some("title");
                Some(c)
            } else if c.search_hit {
                c.matched_in = Some("abstract or full text (OpenAlex search; check relevance)");
                Some(c)
            } else {
                None
            }
        })
        .collect();
    let flat: Vec<String> = groups.concat().concat();
    let rel = |c: &Citing| -> (bool, usize) {
        (c.matched_in == Some("title"), flat.iter().filter(|w| words(&c.title).contains(w)).count())
    };
    match o.sort.as_str() {
        "cited" => out.sort_by(|a, b| b.cited_by.cmp(&a.cited_by)),
        "relevance" => out.sort_by(|a, b| rel(b).cmp(&rel(a)).then(b.cited_by.cmp(&a.cited_by))),
        _ => out.sort_by(|a, b| b.year.cmp(&a.year).then(b.cited_by.cmp(&a.cited_by))),
    }
    out.truncate(o.limit);
    out
}

/// The DOIs of every version of a work: the one asked for, its published
/// version if it is a preprint, and its preprints if it is published.
/// Citation indexes keep versions apart, so each is counted.
fn versions(c: &Client, doi: &str, rec: Option<&meta::Record>) -> Vec<(String, &'static str)> {
    let mut out = vec![(doi.to_lowercase(), "asked")];
    let add = |d: &str, role: &'static str, out: &mut Vec<(String, &'static str)>| {
        let d = d.to_lowercase();
        if !d.is_empty() && !out.iter().any(|(x, _)| *x == d) {
            out.push((d, role));
        }
    };
    if let Some(r) = rec {
        if r.is_preprint {
            if let Some((d, _)) = crate::integrity::published_version(c, r) {
                add(&d, "published version", &mut out);
            }
        }
        for d in &r.has_preprint {
            add(d, "preprint", &mut out);
        }
    }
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

    // OpenAlex: find each version of the work, then the works whose reference
    // lists include any of them.
    let mut ids: Vec<String> = Vec::new();
    let mut per_version = Vec::new();
    for (d, role) in versions(c, &t.doi, rec.as_ref()) {
        let w = c.api(&format!("{OPENALEX}/https://doi.org/{}?select=id,cited_by_count", doi_path(&d)));
        if let Some(id) = w["id"].as_str().and_then(|u| u.rsplit('/').next()) {
            if !ids.iter().any(|x| x == id) {
                ids.push(id.to_string());
                per_version.push(json!({"doi": doi_link(&d), "version": role, "openalex_cited_by": w["cited_by_count"]}));
            }
        }
    }
    let mut matching: Option<i64> = None;
    if !ids.is_empty() {
        let cites = format!("cites:{}", ids.join("|"));
        let mut filter = cites.clone();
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
            let mut hits = openalex_hits(&v);
            if o.query.is_some() {
                for h in &mut hits {
                    h.search_hit = true;
                }
            }
            lists.push(hits);
            if o.since.is_some() || o.query.is_some() {
                matching = v["meta"]["count"].as_i64();
                // Total across versions, counted once per citing work.
                let all = c.api(&format!("{OPENALEX}?filter={cites}&per-page=1&select=id"));
                total = all["meta"]["count"].as_i64();
            } else {
                total = v["meta"]["count"].as_i64();
            }
            // OpenAlex's listable citers can lag the count on its own record;
            // report the larger, so a single version is never under-counted.
            let best = per_version.iter().filter_map(|p| p["openalex_cited_by"].as_i64()).max();
            total = total.max(best);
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
    let mut out = json!({
        "work": work,
        "cited_by_count": total,
        "versions_counted": per_version,
        "checked": checked,
        "returned": citing.len(),
        "citing": citing,
        "note": "listed by citation indexes, not checked against each citing paper's printed references; fetch a paper before citing it",
    });
    if let Some(m) = matching {
        out["openalex_matching"] = json!(m);
    }
    if !checked.contains(&"Semantic Scholar") {
        out["unreachable"] = json!(["Semantic Scholar"]);
    }
    Ok(out)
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

    #[test]
    fn query_reaches_openalex_full_text_and_or() {
        let mut oa = openalex_hits(&json!({"results": [
            {"title": "CADEngBench: engineering-grade CAD", "doi": "https://doi.org/10.48550/arxiv.2608.09296", "publication_year": 2026, "type": "preprint", "authorships": []},
            {"title": "Tolerance-aware CAD generation", "doi": "https://doi.org/10.1/tol", "publication_year": 2026, "type": "article", "authorships": []}
        ]}));
        for h in &mut oa {
            h.search_hit = true;
        }
        let s2 = s2_hits(&json!({"data": [
            {"citingPaper": {"title": "Unrelated shape work", "year": 2026, "externalIds": {"ArXiv": "2601.00001"}, "authors": []}},
            {"citingPaper": {"title": "GD&T-aware drawing parser", "year": 2026, "externalIds": {"ArXiv": "2601.00002"}, "authors": []}}
        ]}));
        let o = Opts { query: Some("tolerance OR GD&T".into()), sort: "relevance".into(), ..opts() };
        let got = merge(vec![oa, s2], &o);
        let titles: Vec<&str> = got.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles.len(), 3, "{titles:?}");
        assert_eq!(got[0].matched_in, Some("title"));
        assert!(!titles.contains(&"Unrelated shape work"));
        let eng = got.iter().find(|c| c.title.starts_with("CADEngBench")).unwrap();
        assert!(eng.matched_in.unwrap().starts_with("abstract or full text"));
        let g = query_groups("tolerance OR GD&T OR ISO");
        assert!(!title_has(&g, "IsoGAN: isometric views"));
        assert!(!title_has(&g, "BRep-GD: graph diffusion"));
        assert!(title_has(&g, "Checking ISO 1101 callouts"));
        assert!(title_has(&g, "Tolerancing-aware generation"));
    }
}
