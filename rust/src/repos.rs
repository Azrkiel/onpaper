//! Code repositories on GitHub. Repositories can hold the code and data
//! behind a paper, but anyone can publish one and nobody reviews it, so this
//! never treats one as a source of facts. It ranks them by how closely they
//! are tied to published work, reports plain quality signals, and checks the
//! figures a README states against the paper's stored text. It reads only
//! repository metadata and README text through the GitHub API: it never
//! clones, installs or runs anything from a repository.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex_lite::Regex;
use serde::Serialize;
use serde_json::{Value, json};

use crate::fetch::parse_ref;
use crate::meta;
use crate::net::{Client, R, b64_decode, enc, miss};
use crate::text::{clean, joined, title_matches, words};

pub const GITHUB_API: &str = "https://api.github.com";
pub const LABEL: &str = "unreviewed code or data; not a source of facts";

// Words that say a link is the paper's own code or data, just before the link.
static OWN_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(our|we|this work|this paper)\b[^.]{0,80}\b(code|implementation|data(set)?|models?|weights|benchmark)s?\b|\b(code|implementation|data(set)?|models?)\b[^.]{0,40}\b(is|are|will be|has been|have been)? ?(publicly )?(available|released|open[- ]sourced)\b|project page|source code")
        .unwrap()
});
static REPO_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)github\.com/([A-Za-z0-9-]{1,39})/([A-Za-z0-9._-]{1,100})").unwrap()
});
// A figure as a README states a result: 93.4, 0.812, 12.5% (not versions or dates).
static FIGURE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(^|[^\w.])(\d{1,3}\.\d{1,4})(%?)([^\w.]|$)").unwrap());
static RESULT_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)accura|precision|recall|\bf1\b|\biou\b|chamfer|\bcd\b|score|error|\bmae\b|\brmse\b|success|pass@|bleu|\bfid\b|median|mean|%|\|").unwrap()
});

#[derive(Serialize, Clone, Debug, Default)]
pub struct Signals {
    pub license: Option<String>,
    /// None when GitHub did not let the file list be read.
    pub tests: Option<bool>,
    pub ci: Option<bool>,
    pub latest_release: Option<String>,
    pub last_push: String,
    pub archived: bool,
    pub fork: bool,
    pub stars: i64,
    pub forks: i64,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct Repo {
    pub name: String,
    pub link: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// 1 the paper's own (the paper presents it as its code, or it is linked
    /// from or cites the paper and an author owns it), 2 its README cites the
    /// paper, 3 the paper mentions it (possibly another group's tool), 4 found
    /// by search only; 0 when no paper was given.
    pub tier: u8,
    pub tie: String,
    pub owner_matches_author: bool,
    pub signals: Signals,
    pub cautions: Vec<String>,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub readme_check: Value,
    pub source_type: &'static str,
    pub label: &'static str,
}

/// One GitHub API read: Ok(Some) found, Ok(None) GitHub says it does not
/// exist, Err when the answer is unknown (refused, rate-limited, offline).
fn gh(c: &Client, url: &str, h: &[(&str, String)]) -> Result<Option<Value>, String> {
    match c.get_with(url, h, 8 << 20) {
        Ok(r) => serde_json::from_slice(&r.data)
            .map(Some)
            .map_err(|_| "invalid JSON".to_string()),
        Err(e) if e.0 == "HTTP 404" => Ok(None),
        Err(e) => {
            c.note(url, &e.0);
            Err(e.0)
        }
    }
}

fn headers() -> Vec<(&'static str, String)> {
    let mut h = vec![
        ("Accept", "application/vnd.github+json".to_string()),
        ("X-GitHub-Api-Version", "2022-11-28".into()),
    ];
    if let Some(t) = std::env::var("GITHUB_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty())
    {
        h.push(("Authorization", format!("Bearer {}", t.trim())));
    }
    h
}

/// owner/repo names linked anywhere in a text, in order of first mention,
/// each with whether the words just before a mention present it as the
/// paper's own code or data (a paper also links other groups' tools).
pub fn linked_repos(text: &str) -> Vec<(String, bool)> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<(String, bool)> = Vec::new();
    for c in REPO_LINK.captures_iter(text) {
        let start = c.get(0).map_or(0, |m| m.start());
        let mut from = start.saturating_sub(160);
        while !text.is_char_boundary(from) {
            from -= 1;
        }
        let own = OWN_CODE.is_match(&text[from..start]);
        let owner = &c[1];
        let repo = c[2]
            .trim_end_matches(['.', ',', ')', ';'])
            .trim_end_matches(".git");
        if [
            "orgs",
            "topics",
            "features",
            "about",
            "sponsors",
            "marketplace",
            "collections",
            "settings",
        ]
        .contains(&owner.to_lowercase().as_str())
            || repo.is_empty()
        {
            continue;
        }
        let full = format!("{owner}/{repo}");
        match seen.get(&full.to_lowercase()) {
            Some(&i) => out[i].1 |= own,
            None => {
                seen.insert(full.to_lowercase(), out.len());
                out.push((full, own));
            }
        }
    }
    out
}

/// Result figures a README states, with the line each came from.
pub fn readme_figures(readme: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut in_code = false;
    for line in readme.lines() {
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code || !RESULT_LINE.is_match(line) || (line.contains("://") && !line.contains('|')) {
            continue;
        }
        for c in FIGURE.captures_iter(line) {
            let n = c[2].to_string();
            if n.split('.')
                .next()
                .is_some_and(|i| i.len() > 1 && i.starts_with('0'))
            {
                continue;
            }
            if seen.insert(n.clone()) {
                out.push((n, clean(line).chars().take(160).collect()));
            }
        }
    }
    out
}

/// Whether a figure appears in the paper's text, allowing 0.812 = 81.2.
pub fn figure_in(fig: &str, paper: &str) -> bool {
    let present = |s: &str| {
        paper.match_indices(s).any(|(i, _)| {
            let before = paper[..i].chars().next_back();
            let after = paper[i + s.len()..].chars().next();
            !before.is_some_and(|ch| ch.is_ascii_digit() || ch == '.')
                && !after.is_some_and(|ch| ch.is_ascii_digit())
        })
    };
    if present(fig) {
        return true;
    }
    // The same value as a fraction or a percentage, to the precision printed.
    if let Ok(v) = fig.parse::<f64>() {
        let decimals = fig.split('.').nth(1).map_or(0, str::len);
        let alt = if v < 1.0 {
            format!("{:.*}", decimals.saturating_sub(2), v * 100.0)
        } else {
            format!("{:.*}", decimals + 2, v / 100.0)
        };
        if alt != fig && alt.contains('.') && present(&alt) {
            return true;
        }
    }
    false
}

pub fn check_readme(readme: &str, paper: &str) -> Value {
    let figs = readme_figures(readme);
    let missing: Vec<Value> = figs
        .iter()
        .filter(|(n, _)| !figure_in(n, paper))
        .map(|(n, l)| json!({"figure": n, "line": l}))
        .collect();
    json!({
        "figures_checked": figs.len(),
        "not_in_paper": missing.len(),
        "examples": missing.into_iter().take(8).collect::<Vec<_>>(),
    })
}

/// Searches for a paper's repositories, most specific first: the quoted
/// title, then its short name in names, descriptions and READMEs.
pub fn title_queries(title: &str) -> Vec<String> {
    let mut out = vec![format!("\"{}\"", clean(title))];
    if let Some((short, _)) = title.split_once(':') {
        let short = clean(short);
        if !short.is_empty() && short.split_whitespace().count() <= 4 {
            out.push(format!("\"{short}\" in:name,description,readme"));
        }
    }
    let w: Vec<String> = words(title)
        .into_iter()
        .filter(|w| w.len() > 3)
        .take(5)
        .collect();
    if w.len() >= 3 {
        out.push(w.join(" "));
    }
    out
}

/// The paper a search is about: its title, authors and identifiers, and its
/// stored text when it has been fetched.
#[derive(Default)]
pub struct PaperCtx {
    pub title: String,
    pub authors: Vec<String>,
    pub ids: Vec<String>,
    pub text: String,
}

pub fn paper_ctx(c: &Client, db: Option<&rusqlite::Connection>, reference: &str) -> R<PaperCtx> {
    let t = parse_ref(reference)?;
    let mut p = PaperCtx::default();
    if !t.arxiv.is_empty() {
        p.ids.push(t.arxiv.to_lowercase());
    }
    if !t.doi.is_empty() && !t.doi.starts_with("10.48550/") {
        p.ids.push(t.doi.to_lowercase());
    }
    let idents = [
        t.doi.clone(),
        format!("10.48550/arxiv.{}", t.arxiv),
        crate::net::citable_url(&t.url),
    ];
    let stored = db.and_then(|d| {
        idents
            .iter()
            .filter(|i| !i.is_empty() && !i.ends_with("arxiv."))
            .find_map(|i| crate::db::latest(d, i).ok().flatten())
    });
    if let Some(s) = stored {
        p.title = s.title.clone();
        p.authors = s.meta["authors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a.as_str().map(String::from))
            .collect();
        p.text = s
            .passages
            .iter()
            .map(|(_, t)| t.as_str())
            .collect::<Vec<_>>()
            .join("\n");
    }
    if p.title.is_empty() || p.authors.is_empty() {
        if let Some(r) = (!t.doi.is_empty())
            .then(|| meta::lookup(c, &t.doi, &t.arxiv))
            .flatten()
        {
            if p.title.is_empty() {
                p.title = r.title.clone();
            }
            if p.authors.is_empty() {
                p.authors = r.authors.clone();
            }
        }
    }
    if p.title.is_empty() && p.text.is_empty() {
        return miss("could not find that paper's title or a stored copy; fetch it first");
    }
    Ok(p)
}

/// (family name, given names) from "Given Family", "Family, Given" or "Family".
fn split_name(name: &str) -> (String, Vec<String>) {
    let lower = name.to_lowercase();
    let (fam, given) = match lower.split_once(',') {
        Some((f, g)) => (f.trim().to_string(), g.to_string()),
        None => {
            let mut parts: Vec<&str> = lower.split_whitespace().collect();
            let f = parts.pop().unwrap_or("").to_string();
            (f, parts.join(" "))
        }
    };
    let alnum = |x: &str| x.chars().filter(|c| c.is_alphanumeric()).collect::<String>();
    (
        alnum(&fam),
        given.split([' ', '-', '.']).map(alnum).filter(|g| !g.is_empty()).collect(),
    )
}

/// Whether a GitHub owner is one of the paper's authors. The profile name is
/// compared word for word, at any length (Wu, Li and Xu are family names
/// too). The login is compared as text: a family name of four or more letters
/// anywhere in it, a shorter one only joined to a given name ("rundiwu",
/// "chriswu1997"). A match only lifts a repository's tier together with other
/// evidence (the paper links it, it cites the paper, or it carries its name).
pub fn owner_matches(owner: &str, owner_name: &str, authors: &[String]) -> bool {
    let login: String = owner.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
    let name = joined(owner_name);
    let name_words: Vec<&str> = name.split(' ').filter(|w| !w.is_empty()).collect();
    authors.iter().any(|a| {
        let (f, given) = split_name(a);
        let n = f.chars().count();
        if n < 2 {
            return false;
        }
        if name_words.contains(&f.as_str())
            && (given.is_empty() || given.iter().any(|g| name_words.iter().any(|w| w.starts_with(&g[..1]))))
        {
            return true;
        }
        if n >= 4 {
            return login.contains(&f);
        }
        // Short family names: "rundiwu", "wurundi", "chriswu1997", not "awu".
        let bare = login.trim_end_matches(|c: char| c.is_ascii_digit());
        let letters = |x: &str| x.chars().count() >= 3 && x.chars().all(|c| c.is_alphabetic());
        given.iter().any(|g| login.contains(&format!("{g}{f}")) || login.contains(&format!("{f}{g}")))
            || bare.strip_suffix(f.as_str()).is_some_and(letters)
            || bare.strip_prefix(f.as_str()).is_some_and(letters)
    })
}

fn signals_from(
    r: &Value,
    root: Option<&[String]>,
    workflows: usize,
    release: Option<String>,
) -> Signals {
    let has = |names: &[&str]| {
        root.map(|root| {
            root.iter()
                .any(|n| names.contains(&n.to_lowercase().as_str()))
        })
    };
    Signals {
        license: r["license"]["spdx_id"]
            .as_str()
            .filter(|s| *s != "NOASSERTION")
            .map(String::from)
            .or_else(|| r["license"]["name"].as_str().map(String::from)),
        tests: has(&[
            "test",
            "tests",
            "spec",
            "specs",
            "__tests__",
            "pytest.ini",
            "tox.ini",
            "noxfile.py",
        ]),
        ci: has(&[
            ".travis.yml",
            ".gitlab-ci.yml",
            ".circleci",
            "azure-pipelines.yml",
            "jenkinsfile",
        ])
        .map(|c| c || workflows > 0),
        latest_release: release,
        last_push: r["pushed_at"]
            .as_str()
            .unwrap_or("")
            .chars()
            .take(10)
            .collect(),
        archived: r["archived"].as_bool().unwrap_or(false),
        fork: r["fork"].as_bool().unwrap_or(false),
        stars: r["stargazers_count"].as_i64().unwrap_or(0),
        forks: r["forks_count"].as_i64().unwrap_or(0),
    }
}

fn cautions_of(
    s: &Signals,
    tier: u8,
    this_year: i64,
    meta_known: bool,
    readme_known: bool,
) -> Vec<String> {
    let mut c = Vec::new();
    if tier == 3 {
        c.push("the paper mentions it but nothing shows it is the paper's own code".into());
    }
    if tier == 4 {
        c.push(
            if readme_known {
                "not linked from the paper and its README does not cite it"
            } else {
                "not linked from the paper; whether its README cites it is unknown"
            }
            .into(),
        );
    }
    if meta_known && s.license.is_none() {
        c.push("no license: reuse rights are unclear".into());
    }
    if s.archived {
        c.push("archived by its owner".into());
    }
    if s.fork {
        c.push("a fork of another repository".into());
    }
    if s.tests == Some(false) {
        c.push("no test folder found".into());
    }
    if let Some(y) = s.last_push.get(..4).and_then(|y| y.parse::<i64>().ok()) {
        if this_year - y >= 2 {
            c.push(format!("no changes since {y}"));
        }
    }
    c
}

/// Order: tie to the paper, then owner is an author, then quality signals,
/// with stars only to break ties.
pub fn order(list: &mut [Repo]) {
    let quality = |r: &Repo| -> i32 {
        let s = &r.signals;
        [
            s.license.is_some(),
            s.tests == Some(true),
            s.ci == Some(true),
            s.latest_release.is_some(),
            !s.archived,
            !s.fork,
        ]
        .iter()
        .filter(|b| **b)
        .count() as i32
            - r.readme_check["not_in_paper"]
                .as_i64()
                .map_or(0, |n| (n > 0) as i32)
    };
    list.sort_by(|a, b| {
        a.tier
            .cmp(&b.tier)
            .then(b.owner_matches_author.cmp(&a.owner_matches_author))
            .then(quality(b).cmp(&quality(a)))
            .then(b.signals.stars.cmp(&a.signals.stars))
    });
}

pub fn repos(
    c: &Client,
    db: Option<&rusqlite::Connection>,
    query: &str,
    paper: Option<&str>,
    limit: usize,
) -> R<Value> {
    let h = headers();
    let ctx = paper.map(|p| paper_ctx(c, db, p)).transpose()?;
    // Search words: the user's, or the paper's title. A full title rarely
    // appears in a repository's name or description, so a paper is also
    // searched by its short name (before the colon) in READMEs.
    let queries: Vec<String> = if !query.trim().is_empty() {
        vec![query.trim().to_string()]
    } else if let Some(p) = ctx.as_ref().filter(|p| !p.title.is_empty()) {
        title_queries(&p.title)
    } else {
        return miss("give search words, or --paper with a DOI or arXiv ID");
    };
    if queries.iter().all(|q| words(q).is_empty()) {
        return miss("enter search words");
    }
    let limit = limit.clamp(1, 20);
    let mut raw: Vec<(String, Value, u8, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut gone: Vec<String> = Vec::new();
    // Repositories the paper itself links to.
    if let Some(p) = &ctx {
        for (full, own) in linked_repos(&p.text).into_iter().take(5) {
            let v = match gh(c, &format!("{GITHUB_API}/repos/{full}"), &h) {
                Ok(Some(v)) => v,
                Ok(None) => {
                    gone.push(full);
                    continue;
                }
                // Unknown: keep the link the paper gives, with no metadata.
                Err(_) => json!({"full_name": full}),
            };
            if let Some(name) = v["full_name"].as_str() {
                if seen.insert(name.to_lowercase()) {
                    let (tier, tie) = if own {
                        (1, "the paper presents it as its own code or data")
                    } else {
                        (3, "mentioned in the paper's text")
                    };
                    raw.push((name.to_string(), v.clone(), tier, tie.into()));
                }
            }
        }
    }
    let mut total: Option<i64> = None;
    let mut answered = false;
    let mut q = queries[0].clone();
    for query in &queries {
        if raw.iter().filter(|r| r.2 == 4).count() >= limit {
            break;
        }
        let s = c.api_with(
            &format!(
                "{GITHUB_API}/search/repositories?q={}&per_page={}",
                enc(query),
                (limit * 2).min(30)
            ),
            &h,
        );
        let Some(items) = s["items"].as_array() else {
            continue;
        };
        answered = true;
        if !items.is_empty() && total.is_none() {
            q = query.clone();
            total = s["total_count"].as_i64();
        }
        for it in items {
            if let Some(name) = it["full_name"].as_str() {
                if seen.insert(name.to_lowercase()) {
                    raw.push((name.to_string(), it.clone(), 4, "found by search".into()));
                }
            }
        }
    }
    if !answered && raw.is_empty() {
        return miss(format!(
            "GitHub search did not answer{}",
            if std::env::var("GITHUB_TOKEN").is_err() {
                " (set GITHUB_TOKEN for a higher rate limit)"
            } else {
                ""
            }
        ));
    }
    raw.truncate(raw.iter().filter(|r| r.2 < 4).count() + limit);
    let this_year: i64 = crate::text::now_iso()
        .get(..4)
        .and_then(|y| y.parse().ok())
        .unwrap_or(2026);
    let mut owners: HashMap<String, String> = HashMap::new();
    let mut out = Vec::new();
    for (name, v, mut tier, mut tie) in raw {
        let mut unread: Vec<String> = Vec::new();
        let readme = match gh(c, &format!("{GITHUB_API}/repos/{name}/readme"), &h) {
            Ok(r) => Some(
                r.and_then(|r| {
                    r["content"]
                        .as_str()
                        .and_then(|s| b64_decode(&s.replace(['\n', '\r'], "")))
                })
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default(),
            ),
            Err(e) => {
                unread.push(format!("README ({e})"));
                None
            }
        };
        let root: Option<Vec<String>> =
            match gh(c, &format!("{GITHUB_API}/repos/{name}/contents"), &h) {
                Ok(v) => Some(
                    v.as_ref()
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|e| e["name"].as_str().map(String::from))
                        .collect(),
                ),
                Err(e) => {
                    unread.push(format!("file list ({e})"));
                    None
                }
            };
        let workflows = if root
            .as_ref()
            .is_some_and(|r| r.iter().any(|n| n == ".github"))
        {
            gh(
                c,
                &format!("{GITHUB_API}/repos/{name}/contents/.github/workflows"),
                &h,
            )
            .ok()
            .flatten()
            .and_then(|v| v.as_array().map(Vec::len))
            .unwrap_or(0)
        } else {
            0
        };
        let release = match gh(
            c,
            &format!("{GITHUB_API}/repos/{name}/releases?per_page=1"),
            &h,
        ) {
            Ok(rel) => rel.and_then(|rel| {
                rel[0]["tag_name"].as_str().map(|t| {
                    format!(
                        "{t} ({})",
                        rel[0]["published_at"]
                            .as_str()
                            .unwrap_or("")
                            .chars()
                            .take(10)
                            .collect::<String>()
                    )
                })
            }),
            Err(e) => {
                unread.push(format!("releases ({e})"));
                None
            }
        };
        let readme_known = readme.is_some();
        let readme = readme.unwrap_or_default();
        let owner = v["owner"]["login"].as_str().unwrap_or("").to_string();
        let mut owner_match = false;
        let mut readme_check = Value::Null;
        if let Some(p) = &ctx {
            let rl = readme.to_lowercase();
            let desc = v["description"].as_str().unwrap_or("");
            let cites = p.ids.iter().any(|id| rl.contains(id.as_str()))
                || (!p.title.is_empty() && (title_matches(&p.title, &readme) || title_matches(&p.title, desc)));
            if !p.authors.is_empty() && !owner.is_empty() {
                let owner_name = owners
                    .entry(owner.clone())
                    .or_insert_with(|| {
                        gh(c, &format!("{GITHUB_API}/users/{owner}"), &h)
                            .ok()
                            .flatten()
                            .and_then(|u| u["name"].as_str().map(String::from))
                            .unwrap_or_default()
                    })
                    .clone();
                owner_match = owner_matches(&owner, &owner_name, &p.authors);
            }
            let alnum = |x: &str| {
                x.chars()
                    .filter(|ch| ch.is_alphanumeric())
                    .collect::<String>()
                    .to_lowercase()
            };
            let short = p
                .title
                .split_once(':')
                .map(|(a, _)| alnum(a))
                .filter(|a| a.len() >= 4);
            let named =
                short.is_some_and(|sn| name.rsplit('/').next().is_some_and(|r| alnum(r) == sn));
            if tier > 1 && owner_match && (cites || tier == 3 || named) {
                tie = if cites {
                    "its README or description cites the paper and an author owns it"
                } else if tier == 3 {
                    "the paper links it and an author owns it"
                } else {
                    "an author owns it and it carries the paper's name"
                }
                .into();
                tier = 1;
            } else if tier > 2 && cites {
                tier = 2;
                tie = "its README or description cites the paper".into();
            }
            if !p.text.is_empty() && !readme.is_empty() {
                readme_check = check_readme(&readme, &p.text);
            }
        }
        let signals = signals_from(&v, root.as_deref(), workflows, release);
        let meta_known = v.get("id").is_some();
        if !meta_known {
            unread.insert(0, "details".into());
        }
        let mut cautions = cautions_of(
            &signals,
            if ctx.is_some() { tier } else { 0 },
            this_year,
            meta_known,
            readme_known,
        );
        if readme_check["not_in_paper"].as_i64().unwrap_or(0) > 0 {
            cautions.push(format!(
                "{} figure(s) in the README are not in the paper's text",
                readme_check["not_in_paper"]
            ));
        }
        if readme_known && readme.is_empty() {
            cautions.push("no README".into());
        }
        if !unread.is_empty() {
            cautions.push(format!(
                "GitHub did not let onpaper read its {}; those checks are unknown, not failed",
                unread.join(", ")
            ));
        }
        out.push(Repo {
            link: format!("https://github.com/{name}"),
            description: v["description"].as_str().map(clean).unwrap_or_default(),
            name,
            tier: if ctx.is_some() { tier } else { 0 },
            tie: if ctx.is_some() {
                tie
            } else {
                "found by search (no paper given to compare against)".into()
            },
            owner_matches_author: owner_match,
            signals,
            cautions,
            readme_check,
            source_type: "repository",
            label: LABEL,
        });
    }
    order(&mut out);
    Ok(json!({
        "query": q,
        "paper": ctx.as_ref().map(|p| json!({"title": p.title, "authors": p.authors, "stored_text": !p.text.is_empty()})),
        "github_total": total,
        "returned": out.len(),
        "repositories": out,
        "linked_but_gone": gone,
        "note": "repositories are unreviewed: use one to find code or data, and take facts from the paper. onpaper read only metadata and README text through the GitHub API; nothing was cloned or run",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_in_text() {
        let t = "Code: https://github.com/ChrisWu1997/DeepCAD. See also github.com/orgs/foo and (https://github.com/a-b/c_d.git), github.com/ChrisWu1997/deepcad";
        let names: Vec<String> = linked_repos(t).into_iter().map(|l| l.0).collect();
        assert_eq!(names, vec!["ChrisWu1997/DeepCAD", "a-b/c_d"]);
        // A footnote to another group's tool is not the paper's code; "our code is available at" is.
        let t2 = "phrases are used interchangeably. https://github.com/KittyCAD/modeling-app/tree/main  Our code and dataset are available at https://github.com/SadilKhan/Text2CAD.";
        assert_eq!(
            linked_repos(t2),
            vec![
                ("KittyCAD/modeling-app".to_string(), false),
                ("SadilKhan/Text2CAD".to_string(), true)
            ]
        );
    }

    #[test]
    fn readme_figures_against_paper() {
        let readme = "# Model\n\nInstall with pip install x==1.2.3\n\n| Method | Acc | CD |\n|---|---|---|\n| Ours | 93.4 | 0.812 |\n\nWe reach 12.5% higher success.\n```\nloss 0.123\n```\n";
        let figs: Vec<String> = readme_figures(readme).into_iter().map(|f| f.0).collect();
        assert_eq!(figs, vec!["93.4", "0.812", "12.5"]);
        let paper = "Our method reaches an accuracy of 93.4 and a Chamfer distance of 81.2 (x10^-3) ... improves success by 12.6 points";
        let v = check_readme(readme, paper);
        assert_eq!(v["figures_checked"], 3);
        // 0.812 is printed as 81.2 in the paper; 12.5 is not there.
        assert_eq!(v["not_in_paper"], 1);
        assert_eq!(v["examples"][0]["figure"], "12.5");
        assert!(!figure_in("3.4", paper));
    }

    #[test]
    fn paper_queries() {
        let q = title_queries(
            "Text2CAD: Generating Sequential CAD Models from Beginner-to-Expert Level Text Prompts",
        );
        assert_eq!(q[1], "\"Text2CAD\" in:name,description,readme");
        assert_eq!(q.len(), 3);
    }

    #[test]
    fn owners_and_order() {
        // DeepCAD's first author, Rundi Wu: short family names count too.
        assert!(owner_matches("ChrisWu1997", "Rundi Wu", &["Wu".into(), "Xiao".into()]));
        assert!(owner_matches("rundiwu", "", &["Wu".into()]));
        assert!(owner_matches("x", "Rundi Wu", &["Rundi Wu".into()]));
        assert!(!owner_matches("awu", "", &["Wu".into()]));
        assert!(!owner_matches("williams", "", &["Li".into()]));
        assert!(!owner_matches("x", "Wei Li", &["Rundi Li".into()]));
        assert!(owner_matches("mkhan-lab", "", &["Khan".into()]));
        assert!(owner_matches(
            "someone",
            "Mohammad Sadil Khan",
            &["Sadil Khan".into()]
        ));
        let mk = |n: &str, tier: u8, stars: i64, license: bool| Repo {
            name: n.into(),
            tier,
            signals: Signals {
                stars,
                license: license.then(|| "MIT".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut v = vec![
            mk("popular", 4, 9000, true),
            mk("mentioned", 3, 3000, true),
            mk("official", 1, 40, false),
            mk("cites", 2, 10, true),
            mk("cites-bare", 2, 500, false),
        ];
        order(&mut v);
        let names: Vec<&str> = v.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["official", "cites", "cites-bare", "mentioned", "popular"]
        );
    }
}
