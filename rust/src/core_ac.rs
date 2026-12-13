//! CORE (core.ac.uk): open-access copies of papers gathered from repositories
//! and journals. Search works without a key at a low rate; full text needs a
//! free API key in CORE_API_KEY (register at https://core.ac.uk/services/api).
//! Without one, onpaper uses the repository addresses CORE lists, since
//! core.ac.uk's own download pages sit behind a browser challenge.

use serde_json::{Value, json};

use crate::net::{Client, R, enc, miss};

const API: &str = "https://api.core.ac.uk/v3";

pub fn has_key() -> bool {
    std::env::var("CORE_API_KEY").is_ok_and(|k| !k.trim().is_empty())
}

/// Authorization for api.core.ac.uk when a key is set.
pub fn auth_header(host: &str) -> Option<(&'static str, String)> {
    if host != "api.core.ac.uk" {
        return None;
    }
    let k = std::env::var("CORE_API_KEY").ok()?;
    let k = k.trim();
    (!k.is_empty()).then(|| ("Authorization", format!("Bearer {k}")))
}

fn works(c: &Client, q: &str, limit: usize) -> R<Vec<Value>> {
    // The trailing slash matters: without it CORE answers with a redirect page.
    let v = c.api(&format!("{API}/search/works/?q={}&limit={}", enc(q), limit.clamp(1, 100)));
    match v["results"].as_array() {
        Some(r) => Ok(r.clone()),
        None => miss(match v["message"].as_str() {
            Some(m) => format!("CORE: {m}"),
            None => "CORE did not answer (its keyless rate limit is low; set CORE_API_KEY)".into(),
        }),
    }
}

/// CORE merges records, so one person can be listed as "Talebi, Saeed" and "Saeed Talebi".
fn authors(w: &Value) -> Vec<String> {
    let mut seen: Vec<Vec<String>> = Vec::new();
    let mut out = Vec::new();
    for a in w["authors"].as_array().into_iter().flatten() {
        let Some(n) = a["name"].as_str() else { continue };
        let mut key: Vec<String> = n
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| t.len() > 1)
            .map(|t| t.to_lowercase())
            .collect();
        key.sort();
        if key.is_empty() || seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(n.trim().to_string());
    }
    out
}

fn output_ids(w: &Value) -> Vec<String> {
    w["outputs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o.as_str()?.rsplit('/').next().map(String::from))
        .collect()
}

/// Where a work's open copy can be read: CORE's API (with a key) and the source repositories.
fn sources(w: &Value) -> Vec<String> {
    let mut out: Vec<String> = w["sourceFulltextUrls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|u| u.as_str())
        .filter(|u| !u.contains("core.ac.uk/"))
        .map(String::from)
        .collect();
    out.dedup();
    out
}

fn has_text(w: &Value) -> bool {
    w["fullText"].as_str().is_some_and(|t| t.len() > 200)
}

fn hit(w: &Value) -> Value {
    let doi = w["doi"].as_str().filter(|d| !d.is_empty()).map(|d| d.to_lowercase());
    let id = w["id"].as_i64().unwrap_or(0);
    let outputs = output_ids(w);
    let src = sources(w);
    let kind = w["documentType"].as_str().unwrap_or("");
    let read = if let Some(d) = &doi {
        format!("onpaper fetch {d}")
    } else if has_key() && !outputs.is_empty() {
        format!("onpaper fetch {API}/outputs/{}/download", outputs[0])
    } else if let Some(u) = src.first() {
        format!("onpaper fetch {u}")
    } else {
        format!("no copy onpaper can read without CORE_API_KEY; open https://core.ac.uk/works/{id} in a browser")
    };
    json!({
        "title": w["title"],
        "authors": authors(w),
        "year": w["yearPublished"],
        "doi": doi,
        "document_type": kind,
        "core_id": id,
        "providers": w["dataProviders"].as_array().into_iter().flatten().filter_map(|p| p["name"].as_str()).collect::<Vec<_>>(),
        "link": format!("https://core.ac.uk/works/{id}"),
        "repository_copies": src,
        "full_text": if !has_key() {
            "needs CORE_API_KEY (CORE gives keyless users metadata only)".to_string()
        } else if has_text(w) {
            format!("available from CORE ({} characters)", w["fullText"].as_str().unwrap_or("").len())
        } else {
            "CORE holds no text for this record".to_string()
        },
        "read_with": read,
        // A repository copy may be a preprint or accepted manuscript even when a DOI exists.
        "source_type": if doi.is_some() && kind != "thesis" { "paper" } else if kind == "thesis" { "report" } else { "preprint" },
    })
}

/// Open-access works matching words (or CORE's own query syntax, such as doi:"…").
pub fn search(c: &Client, query: &str, limit: usize) -> R<Value> {
    if query.trim().is_empty() {
        return miss("enter search words");
    }
    let mut list = works(c, query, limit)?;
    // CORE can list one deposit twice.
    let mut seen = std::collections::HashSet::new();
    list.retain(|w| {
        seen.insert((
            w["title"].as_str().unwrap_or("").to_lowercase(),
            w["yearPublished"].as_i64(),
            w["doi"].as_str().unwrap_or("").to_lowercase(),
        ))
    });
    Ok(json!({
        "checked": ["CORE (core.ac.uk)"],
        "key": if has_key() { "CORE_API_KEY set" } else { "no key: metadata only, low rate limit" },
        "returned": list.len(),
        "works": list.iter().map(hit).collect::<Vec<_>>(),
        "note": "CORE aggregates open-access copies from repositories and journals; a copy may be a preprint or accepted manuscript, not the version of record",
    }))
}

/// Places to try for the open copy of a DOI.
pub fn candidates(c: &Client, doi: &str) -> Vec<(String, bool)> {
    let Ok(list) = works(c, &format!("doi:\"{doi}\""), 5) else { return vec![] };
    let mut out = Vec::new();
    for w in list.iter().filter(|w| w["doi"].as_str().is_some_and(|d| d.eq_ignore_ascii_case(doi))) {
        if has_key() {
            for id in output_ids(w).into_iter().take(2) {
                out.push((format!("{API}/outputs/{id}/download"), true));
            }
        }
        for u in sources(w).into_iter().take(4) {
            out.push((u, false));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_record() {
        let w = json!({
            "id": 4788532, "doi": "10.1016/S0924-0136(97)00459-7", "documentType": "research article",
            "authors": [{"name": "Talebi, Saeed"}, {"name": "Saeed Talebi"}, {"name": "Koskela, Lauri"}],
            "outputs": ["https://api.core.ac.uk/v3/outputs/11369463"],
            "sourceFulltextUrls": ["https://core.ac.uk/download/11369463.pdf", "https://iris.polito.it/x.pdf"],
            "fullText": "Not available for public API users."
        });
        assert_eq!(authors(&w), vec!["Talebi, Saeed", "Koskela, Lauri"]);
        assert_eq!(output_ids(&w), vec!["11369463"]);
        assert_eq!(sources(&w), vec!["https://iris.polito.it/x.pdf"]);
        assert!(!has_text(&w));
        let h = hit(&w);
        assert_eq!(h["doi"], "10.1016/s0924-0136(97)00459-7");
        assert_eq!(h["source_type"], "paper");
        assert_eq!(h["read_with"], "onpaper fetch 10.1016/s0924-0136(97)00459-7");
    }

    #[test]
    fn key_only_for_core() {
        assert!(auth_header("api.crossref.org").is_none());
    }
}
