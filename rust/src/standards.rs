//! Standards lookup from ISO Open Data (the iso_deliverables_metadata dump,
//! ODC-By 1.0). Gives each edition's status and what replaced it, so a
//! withdrawn standard is never cited as current. Other bodies (ASME, ASTM,
//! IEC alone) publish no open catalogue data; for those, `page` stores the
//! catalogue page and marks it as a web page.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use crate::net::{Client, R, miss};

pub const ISO_DUMP: &str = "https://isopublicstorageprod.blob.core.windows.net/opendata/_latest/iso_deliverables_metadata/json/iso_deliverables_metadata.jsonl";
const MAX_AGE: Duration = Duration::from_secs(7 * 86_400);
const ATTRIBUTION: &str =
    "ISO Open Data, iso_deliverables_metadata (ODC-By 1.0), https://www.iso.org/open-data.html";

/// "iso 2768-1:1989" -> ("ISO 2768-1", Some("1989")). Spacing and case are
/// normalised; amendments and corrigenda keep their suffix.
pub fn split_designation(s: &str) -> (String, Option<String>) {
    let up = s
        .trim()
        .to_uppercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let up = up.replace(" :", ":").replace(": ", ":");
    // The year sits after the first colon of the base standard.
    match up.split_once(':') {
        Some((base, rest)) => {
            let year: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            let after = &rest[year.len()..];
            let base = if after.is_empty() {
                base.to_string()
            } else {
                format!("{base}{after}")
            };
            (base, (year.len() == 4).then_some(year))
        }
        None => (up, None),
    }
}

pub fn status_of(stage: i64) -> &'static str {
    match stage {
        9599 => "withdrawn",
        9093 => "published (confirmed at review)",
        9092 => "published (to be revised)",
        9060 | 9020 => "published (under review)",
        6060 => "published",
        s if s >= 9000 => "published",
        s if s >= 6000 => "being published",
        s if s > 0 => "under development",
        _ => "unknown",
    }
}

fn record(v: &Value) -> Value {
    let id = v["id"].as_i64().unwrap_or(0);
    let stage = v["currentStage"].as_i64().unwrap_or(0);
    json!({
        "reference": v["reference"],
        "title": v["title"]["en"],
        "status": status_of(stage),
        "stage": stage,
        "publication_date": v["publicationDate"],
        "edition": v["edition"],
        "pages": v["pages"]["en"],
        "committee": v["ownerCommittee"],
        "link": format!("https://www.iso.org/standard/{id}.html"),
        "source_type": "standard",
    })
}

fn cache_path(db: &str) -> PathBuf {
    let dir = Path::new(db)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    dir.join("iso_deliverables_metadata.jsonl")
}

fn ensure_dump(c: &Client, db: &str, refresh: bool) -> R<(PathBuf, String)> {
    let path = cache_path(db);
    let fresh = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < MAX_AGE);
    if refresh || !fresh {
        match c.download(ISO_DUMP, &path, 1 << 30) {
            Ok(_) => {}
            Err(e) if path.exists() => c.note(ISO_DUMP, &format!("{}; using the older copy", e.0)),
            Err(e) => return miss(format!("ISO Open Data download failed: {}", e.0)),
        }
    }
    let when = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok((
        path,
        format!(
            "{} days old",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|n| n.as_secs())
                .unwrap_or(0)
                .saturating_sub(when)
                / 86_400
        ),
    ))
}

/// One streaming pass over the dump, keeping only records `keep` selects.
fn scan(path: &Path, pre: Option<&str>, mut keep: impl FnMut(&Value) -> bool) -> R<Vec<Value>> {
    let f = std::fs::File::open(path).map_err(|e| crate::net::Miss(e.to_string()))?;
    let mut out = Vec::new();
    for line in std::io::BufReader::new(f).lines() {
        let Ok(line) = line else { continue };
        // Parse only lines that can match: the file has tens of thousands of rows.
        if pre.is_some_and(|p| !line.contains(p)) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if keep(&v) {
            out.push(v);
        }
    }
    Ok(out)
}

pub fn lookup_in(path: &Path, designation: &str) -> R<Value> {
    let (base, year) = split_designation(designation);
    if base.len() < 5 {
        return miss("give a standard designation such as ISO 1101 or ISO 2768-1:1989");
    }
    let number = base.rsplit(' ').next().unwrap_or(&base).to_string();
    let mut editions = scan(path, Some(&number), |v| {
        v["reference"]
            .as_str()
            .is_some_and(|r| split_designation(r).0 == base)
            && v["supplementType"].is_null()
    })?;
    if editions.is_empty() {
        return miss(format!(
            "{base} is not in ISO's catalogue data (only ISO and ISO/IEC deliverables are covered)"
        ));
    }
    editions.sort_by_key(|v| v["publicationDate"].as_str().unwrap_or("").to_string());
    // Follow replacedBy links, up to three generations.
    let mut known: std::collections::HashMap<i64, Value> = editions
        .iter()
        .filter_map(|v| Some((v["id"].as_i64()?, v.clone())))
        .collect();
    for _ in 0..3 {
        let want: std::collections::HashSet<i64> = known
            .values()
            .flat_map(|v| v["replacedBy"].as_array().cloned().unwrap_or_default())
            .filter_map(|x| x.as_i64())
            .filter(|id| !known.contains_key(id))
            .collect();
        if want.is_empty() {
            break;
        }
        for v in scan(path, None, |v| {
            v["id"].as_i64().is_some_and(|id| want.contains(&id))
        })? {
            if let Some(id) = v["id"].as_i64() {
                known.insert(id, v);
            }
        }
    }
    let replaced = |v: &Value| -> Vec<Value> {
        v["replacedBy"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| known.get(&x.as_i64()?))
            .map(record)
            .collect()
    };
    let out_editions: Vec<Value> = editions
        .iter()
        .map(|v| {
            let mut r = record(v);
            let rb = replaced(v);
            if !rb.is_empty() {
                r["replaced_by"] = json!(rb);
            }
            r
        })
        .collect();
    // The current document: follow the asked-for (or latest) edition forward.
    let start = year
        .as_ref()
        .and_then(|y| {
            editions.iter().find(|v| {
                split_designation(v["reference"].as_str().unwrap_or(""))
                    .1
                    .as_deref()
                    == Some(y.as_str())
            })
        })
        .or(editions.last())
        .cloned()
        .unwrap_or(Value::Null);
    let mut cur = start.clone();
    for _ in 0..4 {
        let next = cur["replacedBy"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| known.get(&x.as_i64()?))
            .find(|v| v["currentStage"].as_i64().unwrap_or(0) >= 6060)
            .cloned();
        match next {
            Some(n) => cur = n,
            None => break,
        }
    }
    let asked = record(&start);
    let current = record(&cur);
    let mut note = String::new();
    if asked["status"] == "withdrawn" {
        note = if cur["id"] != start["id"] {
            format!(
                "{} is withdrawn; the current document is {}",
                asked["reference"].as_str().unwrap_or(""),
                current["reference"].as_str().unwrap_or("")
            )
        } else {
            format!(
                "{} is withdrawn and ISO lists no replacement",
                asked["reference"].as_str().unwrap_or("")
            )
        };
    }
    let mut v = json!({
        "designation": base,
        "asked": asked,
        "current": current,
        "editions": out_editions,
        "source": ATTRIBUTION,
    });
    if !note.is_empty() {
        v["note"] = json!(note);
    }
    Ok(v)
}

/// An ISO or ISO/IEC standard from ISO's open catalogue data.
pub fn iso(c: &Client, db: &str, designation: &str, refresh: bool) -> R<Value> {
    let (base, _) = split_designation(designation);
    if !base.starts_with("ISO") {
        return miss(format!("{base} is not an ISO designation"));
    }
    let (path, age) = ensure_dump(c, db, refresh)?;
    let mut v = lookup_in(&path, designation)?;
    v["body"] = json!("ISO");
    v["catalogue_copy"] = json!(age);
    v["access"] = json!("status only: the text is sold by ISO; onpaper does not retrieve it");
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn designations() {
        assert_eq!(
            split_designation("iso 2768-1:1989"),
            ("ISO 2768-1".into(), Some("1989".into()))
        );
        assert_eq!(split_designation("ISO 1101"), ("ISO 1101".into(), None));
        assert_eq!(
            split_designation("ISO/IEC 25010 : 2023"),
            ("ISO/IEC 25010".into(), Some("2023".into()))
        );
        assert_eq!(
            split_designation("ISO 10303-242:2020/Amd 1:2022").0,
            "ISO 10303-242/AMD 1:2022"
        );
    }

    #[test]
    fn withdrawn_edition_points_to_replacement() {
        let dir = std::env::temp_dir().join(format!("onp-iso-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("iso.jsonl");
        let rows = [
            json!({"id": 7748, "reference": "ISO 2768-1:1989", "title": {"en": "General tolerances — Part 1"}, "currentStage": 9599, "publicationDate": "1989-11-02", "replacedBy": [88888], "supplementType": null}),
            json!({"id": 88888, "reference": "ISO 2768:2026", "title": {"en": "General tolerances"}, "currentStage": 6060, "publicationDate": "2026-03-01", "replacedBy": [], "supplementType": null}),
            json!({"id": 5, "reference": "ISO 2768-1:1989/Cor 1:1990", "currentStage": 9599, "supplementType": "cor"}),
        ];
        std::fs::write(
            &p,
            rows.iter()
                .map(|r| r.to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let v = lookup_in(&p, "ISO 2768-1").unwrap();
        assert_eq!(v["asked"]["status"], "withdrawn");
        assert_eq!(v["current"]["reference"], "ISO 2768:2026");
        assert_eq!(v["editions"].as_array().unwrap().len(), 1);
        assert!(v["note"].as_str().unwrap().contains("ISO 2768:2026"));
        assert!(lookup_in(&p, "ISO 9999").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
