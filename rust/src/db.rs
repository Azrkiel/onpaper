//! SQLite index, schema-compatible with the Python version (new columns are
//! added in place, so an existing papers.sqlite keeps working).

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::net::{miss, Miss, R};
use crate::text::{now_iso, words};

pub fn open(path: &str) -> R<Connection> {
    let p = std::path::Path::new(path);
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| Miss(e.to_string()))?;
        }
    }
    let db = Connection::open(p).map_err(sql)?;
    db.busy_timeout(std::time::Duration::from_secs(15)).map_err(sql)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS docs(id INTEGER PRIMARY KEY, ident TEXT, title TEXT, source TEXT, fetched TEXT, digest TEXT, UNIQUE(ident,digest));
         CREATE VIRTUAL TABLE IF NOT EXISTS passages USING fts5(doc UNINDEXED, location UNINDEXED, text);",
    )
    .map_err(sql)?;
    let cols: Vec<String> = db
        .prepare("PRAGMA table_info(docs)")
        .and_then(|mut s| s.query_map([], |r| r.get::<_, String>(1))?.collect())
        .map_err(sql)?;
    for (name, ty) in [
        ("first_fetched", "TEXT"),
        ("kind", "TEXT DEFAULT 'paper'"),
        ("meta", "TEXT"),
        ("verification", "TEXT"),
        ("integrity", "TEXT"),
        ("raw_sha256", "TEXT"),
    ] {
        if !cols.iter().any(|c| c == name) {
            db.execute_batch(&format!("ALTER TABLE docs ADD COLUMN {name} {ty}")).map_err(sql)?;
        }
    }
    Ok(db)
}

pub fn sql(e: rusqlite::Error) -> Miss {
    Miss(format!("database: {e}"))
}

pub struct Entry<'a> {
    pub ident: &'a str,
    pub title: &'a str,
    pub source: &'a str,
    pub kind: &'a str,
    pub body: &'a [(String, String)],
    pub meta: Value,
    pub verification: Value,
    pub integrity: Value,
    pub raw: Option<&'a [u8]>,
}

/// Same digest as the Python version: SHA-256 of the JSON passage list.
pub fn digest(body: &[(String, String)]) -> String {
    let arr: Vec<Value> = body.iter().map(|(k, t)| json!([k, t])).collect();
    let s = serde_json::to_string(&arr).unwrap_or_default();
    // Python's json.dumps uses ", " separators; match them for identical hashes.
    let s = python_separators(&s);
    hex(&Sha256::digest(s.as_bytes()))
}

fn python_separators(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + s.len() / 8);
    let mut in_str = false;
    let mut esc = false;
    for ch in s.chars() {
        out.push(ch);
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
        } else if ch == '"' {
            in_str = true;
        } else if ch == ',' {
            out.push(' ');
        }
    }
    out
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn store(db: &mut Connection, e: &Entry, raw_dir: Option<&str>) -> R<i64> {
    let now = now_iso();
    let dg = digest(e.body);
    let raw_sha = match (e.raw, raw_dir) {
        (Some(bytes), Some(dir)) => {
            let h = hex(&Sha256::digest(bytes));
            std::fs::create_dir_all(dir).map_err(|x| Miss(x.to_string()))?;
            let path = std::path::Path::new(dir).join(&h);
            if !path.exists() {
                std::fs::write(&path, bytes).map_err(|x| Miss(x.to_string()))?;
            }
            Some(h)
        }
        (Some(bytes), None) => Some(hex(&Sha256::digest(bytes))),
        _ => None,
    };
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(sql)?;
    let existing: Option<i64> = tx
        .query_row("SELECT id FROM docs WHERE ident=?1 AND digest=?2", params![e.ident, dg], |r| r.get(0))
        .optional()
        .map_err(sql)?;
    let id = if let Some(id) = existing {
        // Keep the first retrieval time; record the latest confirmation.
        tx.execute(
            "UPDATE docs SET fetched=?1, source=?2, first_fetched=COALESCE(first_fetched, fetched, ?1), verification=?3, integrity=?4, meta=COALESCE(?5, meta) WHERE id=?6",
            params![now, e.source, e.verification.to_string(), e.integrity.to_string(), nullable(&e.meta), id],
        )
        .map_err(sql)?;
        id
    } else {
        tx.execute(
            "INSERT INTO docs(ident,title,source,fetched,digest,first_fetched,kind,meta,verification,integrity,raw_sha256) VALUES(?1,?2,?3,?4,?5,?4,?6,?7,?8,?9,?10)",
            params![e.ident, e.title, e.source, now, dg, e.kind, nullable(&e.meta), e.verification.to_string(), e.integrity.to_string(), raw_sha],
        )
        .map_err(sql)?;
        let id = tx.last_insert_rowid();
        {
            let mut st = tx.prepare("INSERT INTO passages(doc,location,text) VALUES(?1,?2,?3)").map_err(sql)?;
            for (k, t) in e.body {
                st.execute(params![id, k, t]).map_err(sql)?;
            }
        }
        id
    };
    tx.commit().map_err(sql)?;
    Ok(id)
}

fn nullable(v: &Value) -> Option<String> {
    (!v.is_null()).then(|| v.to_string())
}

fn parse(s: Option<String>) -> Value {
    s.and_then(|x| serde_json::from_str(&x).ok()).unwrap_or(Value::Null)
}

pub fn find(db: &Connection, query: &str, limit: usize) -> R<Value> {
    let terms = words(query);
    if terms.is_empty() {
        return miss("enter one or more search terms");
    }
    let q = terms.iter().map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(" AND ");
    let mut st = db
        .prepare(
            "SELECT docs.id,title,source,fetched,location,snippet(passages,2,'[',']',' … ',36),kind,integrity
             FROM passages JOIN docs ON docs.id=passages.doc WHERE passages MATCH ?1
             ORDER BY bm25(passages),fetched DESC LIMIT ?2",
        )
        .map_err(sql)?;
    let rows = st
        .query_map(params![q, limit as i64], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })
        .map_err(sql)?;
    let mut out = Vec::new();
    for row in rows {
        let (id, title, source, fetched, location, passage, kind, integ) = row.map_err(sql)?;
        let integ = parse(integ);
        let mut item = json!({"id": id, "title": title, "citation": source, "fetched": fetched, "location": location, "passage": passage});
        if kind.as_deref() == Some("page") {
            item["kind"] = json!("web page (not peer reviewed)");
        }
        if let Some(status) = integ.get("status").and_then(|s| s.as_str()) {
            if status != "no notices found" {
                item["integrity"] = json!(status);
            }
        }
        out.push(item);
    }
    Ok(Value::Array(out))
}

pub struct Stored {
    pub title: String,
    pub source: String,
    pub fetched: String,
    pub first_fetched: Option<String>,
    pub kind: String,
    pub meta: Value,
    pub verification: Value,
    pub integrity: Value,
    pub ident: String,
    pub passages: Vec<(String, String)>,
}

/// The most recently retrieved document stored under `ident` (a DOI or URL).
pub fn latest(db: &Connection, ident: &str) -> R<Option<Stored>> {
    let id: Option<i64> = db
        .query_row("SELECT id FROM docs WHERE lower(ident)=lower(?1) ORDER BY fetched DESC LIMIT 1", params![ident], |r| r.get(0))
        .optional()
        .map_err(sql)?;
    id.map(|i| read(db, i)).transpose()
}

pub fn read(db: &Connection, id: i64) -> R<Stored> {
    let row = db
        .query_row(
            "SELECT title,source,fetched,first_fetched,kind,meta,verification,integrity,ident FROM docs WHERE id=?1",
            params![id],
            |r| {
                Ok(Stored {
                    title: r.get(0)?,
                    source: r.get(1)?,
                    fetched: r.get(2)?,
                    first_fetched: r.get(3)?,
                    kind: r.get::<_, Option<String>>(4)?.unwrap_or_else(|| "paper".into()),
                    meta: parse(r.get(5)?),
                    verification: parse(r.get(6)?),
                    integrity: parse(r.get(7)?),
                    ident: r.get(8)?,
                    passages: vec![],
                })
            },
        )
        .optional()
        .map_err(sql)?;
    let Some(mut s) = row else { return miss("unknown document id") };
    let mut st = db.prepare("SELECT location,text FROM passages WHERE doc=?1 ORDER BY rowid").map_err(sql)?;
    s.passages = st
        .query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_matches_python() {
        // python3 -c 'import json,hashlib;print(hashlib.sha256(json.dumps([["Page 1","a, b \\"q\\" ü"]],ensure_ascii=False).encode()).hexdigest())'
        assert_eq!(
            digest(&[("Page 1".into(), "a, b \"q\" ü".into())]),
            "9d74331d5e35d7f4c4e5048d36c1eeeed4f35b518c9b07df483518db4e1157b6"
        );
    }

    #[test]
    fn versions_and_first_fetch() {
        let dir = std::env::temp_dir().join(format!("onp-db-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("db.sqlite");
        let mut db = open(path.to_str().unwrap()).unwrap();
        let body = vec![("Page 1".to_string(), "Freshwater samples".to_string())];
        let e = Entry { ident: "10.1/x", title: "T", source: "https://doi.org/10.1/x", kind: "paper", body: &body, meta: Value::Null, verification: json!({}), integrity: json!({}), raw: None };
        let a = store(&mut db, &e, None).unwrap();
        assert_eq!(a, store(&mut db, &e, None).unwrap());
        let mut body2 = body.clone();
        body2.push(("Page 2".into(), "Further observations".into()));
        let b = store(&mut db, &Entry { body: &body2, ..e }, None).unwrap();
        assert_ne!(a, b);
        let hits = find(&db, "observations", 5).unwrap();
        assert_eq!(hits.as_array().unwrap().len(), 1);
        assert!(read(&db, a).unwrap().first_fetched.is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
