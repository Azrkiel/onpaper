//! Retraction, correction and preprint checks. Crossref carries publisher
//! notices and the Retraction Watch database (source "retraction-watch");
//! OpenAlex adds its own retraction flag.

use serde_json::{json, Value};

use crate::meta::{self, Notice, Record, CROSSREF, OPENALEX};
use crate::net::{doi_link, doi_path, enc, Client};
use crate::text::{joined, name_in, title_similarity, words};

fn rank(kind: &str) -> u8 {
    let k = kind.to_lowercase();
    if k.contains("retract") {
        5
    } else if k.contains("withdraw") || k.contains("removal") {
        4
    } else if k.contains("concern") {
        3
    } else if k.contains("correct") || k.contains("errat") || k.contains("corrigend") || k.contains("addend") {
        2
    } else {
        1
    }
}

fn label(r: u8) -> &'static str {
    match r {
        5 => "retracted",
        4 => "withdrawn",
        3 => "expression of concern",
        2 => "corrected",
        _ => "updated",
    }
}

/// Notices that point at `doi`, found by asking Crossref which works update it.
/// None when Crossref did not answer, so a failed lookup never reads as clean.
fn notices_pointing_at(c: &Client, doi: &str) -> Option<Vec<Notice>> {
    let v = c.api(&format!("{CROSSREF}?filter=updates:{}&rows=20", enc(doi)));
    let items = v["message"]["items"].as_array()?;
    let mut out = Vec::new();
    for it in items {
        let notice_doi = it["DOI"].as_str().unwrap_or("").to_lowercase();
        for u in it["update-to"].as_array().into_iter().flatten() {
            if u["DOI"].as_str().is_some_and(|d| d.eq_ignore_ascii_case(doi)) {
                out.push(Notice {
                    kind: u["type"].as_str().unwrap_or("update").to_lowercase().replace('_', " "),
                    doi: notice_doi.clone(),
                    source: u["source"].as_str().unwrap_or("publisher").into(),
                    date: u["updated"]["date-parts"][0]
                        .as_array()
                        .map(|p| p.iter().map(|x| x.to_string()).collect::<Vec<_>>().join("-"))
                        .unwrap_or_default(),
                });
            }
        }
    }
    Some(out)
}

/// A journal article matching a preprint's title and first author.
pub fn published_version(c: &Client, pre: &Record) -> Option<(String, &'static str)> {
    published_version_lookup(c, pre).ok().flatten()
}

/// As `published_version`, but `Err(())` when Crossref could not be asked,
/// so "none found" is not reported when nothing was checked.
pub fn published_version_lookup(c: &Client, pre: &Record) -> Result<Option<(String, &'static str)>, ()> {
    if let Some(d) = pre.preprint_of.first() {
        return Ok(Some((d.clone(), "registry relation")));
    }
    if pre.title.split_whitespace().count() < 3 {
        return Ok(None);
    }
    let v = c.api(&format!(
        "{CROSSREF}?query.bibliographic={}&filter=type:journal-article,type:proceedings-article&rows=10",
        enc(&pre.title)
    ));
    if !v["message"]["items"].is_array() {
        return Err(());
    }
    let first = pre.authors.first().map(|a| a.to_lowercase()).unwrap_or_default();
    let mut near: Option<(f64, String)> = None;
    for it in v["message"]["items"].as_array().into_iter().flatten() {
        let r = meta::from_crossref(it);
        if r.doi.is_empty() || r.doi.starts_with("10.48550/") {
            continue;
        }
        if let (Some(a), Some(b)) = (pre.year, r.year) {
            if b < a - 1 {
                continue;
            }
        }
        let authors = joined(&r.authors.join(" "));
        if first.is_empty() || !name_in(&first, &authors) {
            continue;
        }
        let sim = title_similarity(&pre.title, &r.title);
        if sim >= 0.95 {
            return Ok(Some((r.doi, "title and first-author match")));
        }
        // Titles are often reworded slightly on publication ("Models" becomes
        // "Designs"). Accept a close title only when most of the author list
        // agrees too.
        let named: Vec<&String> = pre.authors.iter().filter(|a| words(a).iter().any(|w| w.len() >= 3)).take(6).collect();
        let shared = named.iter().filter(|a| name_in(a, &authors)).count();
        if sim >= 0.8 && named.len() >= 2 && shared * 4 >= named.len() * 3 && near.as_ref().is_none_or(|(s, _)| sim > *s) {
            near = Some((sim, r.doi));
        }
    }
    Ok(near.map(|(_, doi)| (doi, "close title and most authors match")))
}

fn looks_like_notice(title: &str) -> bool {
    let t = title.trim_start();
    [
        "retraction", "notice of retraction", "correction", "erratum", "corrigendum", "addendum",
        "expression of concern", "editorial expression of concern", "withdrawal", "withdrawn:", "removal",
        "notice of", "publisher's note", "author correction", "publisher correction",
    ]
    .iter()
    .any(|p| t.starts_with(p))
}

pub fn check(c: &Client, rec: Option<&Record>, doi: &str) -> Value {
    let mut notices: Vec<Notice> = rec.map(|r| r.updates.clone()).unwrap_or_default();
    let mut checked = Vec::new();
    let mut unreachable = Vec::new();
    match notices_pointing_at(c, doi) {
        Some(found) => {
            checked.push("Crossref (publisher notices and Retraction Watch)");
            for n in found {
                if !notices.iter().any(|m| m.doi == n.doi && m.kind == n.kind) {
                    notices.push(n);
                }
            }
        }
        None => unreachable.push("Crossref"),
    }
    let oa = c.api(&format!("{OPENALEX}/https://doi.org/{}", doi_path(doi)));
    if !oa.is_object() {
        unreachable.push("OpenAlex");
    } else {
        checked.push("OpenAlex");
        if oa["is_retracted"].as_bool() == Some(true) && !notices.iter().any(|n| rank(&n.kind) == 5) {
            notices.push(Notice { kind: "retraction".into(), doi: String::new(), source: "OpenAlex".into(), date: String::new() });
        }
    }
    let title = rec.map(|r| r.title.to_lowercase()).unwrap_or_default();
    let mut worst = notices.iter().map(|n| rank(&n.kind)).max().unwrap_or(0);
    if title.starts_with("retracted") || title.starts_with("retracted article") {
        worst = worst.max(5);
    } else if title.starts_with("withdrawn") {
        worst = worst.max(4);
    }
    let mut status = if worst > 0 {
        label(worst).to_string()
    } else if checked.is_empty() {
        "not checked (Crossref and OpenAlex unreachable)".to_string()
    } else {
        "no notices found".to_string()
    };
    let mut flags: Vec<String> = Vec::new();
    if let Some(r) = rec {
        if let Some(target) = r.update_to.first() {
            // Publishers sometimes deposit the article itself with links to its
            // own notices. Trust the "notice" reading only when the record looks
            // like a notice, or nothing marks it as the updated article.
            if looks_like_notice(&title) || worst == 0 {
                status = format!("this is a {} notice for {}", target.kind, doi_link(&target.doi));
            } else {
                flags.push(format!(
                    "the registry lists this work as updating {}, but its title and notices show it is the article itself",
                    doi_link(&target.doi)
                ));
            }
        }
    }
    let mut out = json!({
        "status": status,
        "checked": checked,
        "notices": notices.iter().map(|n| json!({
            "type": n.kind,
            "notice": if n.doi.is_empty() { Value::Null } else { json!(doi_link(&n.doi)) },
            "source": n.source,
            "date": n.date,
        })).collect::<Vec<_>>(),
    });
    if !unreachable.is_empty() {
        out["unreachable"] = json!(unreachable);
    }
    if !flags.is_empty() {
        out["flags"] = json!(flags);
    }
    if let Some(r) = rec {
        if r.is_preprint {
            let looked = published_version_lookup(c, r);
            let pv = looked.clone().ok().flatten();
            out["preprint"] = json!({
                "is_preprint": true,
                "published_version": match &looked {
                    Ok(Some((d, _))) => json!(doi_link(d)),
                    Ok(None) => Value::Null,
                    Err(()) => json!("unknown (Crossref unreachable)"),
                },
                "matched_by": pv.as_ref().map(|(_, how)| *how),
                "journal_ref": if r.journal_ref.is_empty() { Value::Null } else { json!(r.journal_ref) },
            });
            // A retracted published version taints the preprint too.
            if let Some((pd, _)) = &pv {
                let pnotices = notices_pointing_at(c, pd).unwrap_or_default();
                if let Some(w) = pnotices.iter().map(|n| rank(&n.kind)).max() {
                    out["preprint"]["published_version_status"] = json!(label(w));
                }
            }
        } else if !r.has_preprint.is_empty() {
            out["preprint"] = json!({
                "is_preprint": false,
                "preprints": r.has_preprint.iter().map(|d| doi_link(d)).collect::<Vec<_>>(),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence() {
        assert_eq!(label(rank("retraction")), "retracted");
        assert_eq!(label(rank("expression of concern")), "expression of concern");
        assert_eq!(label(rank("correction")), "corrected");
        assert_eq!(label(rank("withdrawal")), "withdrawn");
        assert!(rank("retraction") > rank("correction"));
        assert!(looks_like_notice("retraction notice to: some paper"));
        assert!(!looks_like_notice("retracted: hydroxychloroquine or chloroquine with or without a macrolide"));
    }

    #[test]
    fn title_reworded_on_publication() {
        let a = "Text2CAD: Generating Sequential CAD Models from Beginner-to-Expert Level Text Prompts";
        let b = "Text2CAD: Generating Sequential CAD Designs from Beginner-to-Expert Level Text Prompts";
        let s = title_similarity(a, b);
        assert!((0.8..0.95).contains(&s), "{s}");
    }
}
