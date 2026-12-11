//! Turn fetched bytes (PDF, JATS XML, HTML) into located passages plus the
//! identity evidence the verifier needs.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use regex_lite::Regex;
use scraper::{ElementRef, Html, Node};
use std::sync::LazyLock;

use crate::meta::RefIn;
use crate::net::{miss, site_of, Miss, R};
use crate::text::{clean, strip_markup, word_count};

#[derive(Debug, Clone, Default)]
pub struct Doc {
    pub kind: &'static str,
    pub title: String,
    pub doi: String,
    pub authors: Vec<String>,
    pub body: Vec<(String, String)>,
    /// Physical page count (PDF only).
    pub pages: Option<u32>,
    /// Text of the first one or two pages, or the head of the article.
    pub first: String,
    /// Peer-review or discussion thread rather than the paper.
    pub discussion: bool,
    pub structure: &'static str,
    pub refs: Vec<RefIn>,
}

impl Doc {
    pub fn words(&self) -> usize {
        self.body.iter().map(|(_, t)| word_count(t)).sum()
    }
}

/// Supplements, peer-review files and reporting summaries by URL.
pub static SUPP_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(moesm\d|_esm\.|/esm/|/suppl(ementary)?[_/-]|supplement(ary|al)?[_-]?(material|information|data|file)|/suppinfo|supporting[_-]?info|/dc\d+/|/media-\d+\.pdf|[_-]si[_-]?\d*\.pdf|[_-]sm\.pdf|peer[_-]?review[_-]?file|reporting[_-]?summary|/extended[_-]data)").unwrap()
});

/// Supplements, corrections and review files by their opening text.
pub static SUPP_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)(^\s*(supplementary|supplemental|supporting)\s+(information|materials?|data|text|methods|appendix|notes?|figures?|tables?)\b|\b(supplementary|supplemental|supporting)\s+(information|materials?|data|text|methods)\s+(for|to)\b|^\s*(extended data|peer review (file|information)|reporting summary|author correction|publisher correction|retraction note|erratum|corrigendum|correction to)\b)").unwrap()
});

static SECTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(introduction|background|methods?|methodology|materials|results?|discussion|conclusions?|concluding remarks|experiments?|experimental|evaluation|implementation|main|findings|analysis|limitations|related work|approach|case (report|presentation)|summary)\b").unwrap()
});

static REVIEW_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(official (review|comment)|meta[- ]?review|paper decision|public comment|author (rebuttal|response)|reviewer #?\w+|summary of the review)").unwrap()
});

pub fn pdf_doc(data: &[u8]) -> R<Doc> {
    let dir = tempdir()?;
    let src = dir.join("paper.pdf");
    let dst = dir.join("text");
    std::fs::write(&src, data).map_err(|e| Miss(format!("temp file: {e}")))?;
    let res = run_with_timeout(
        Command::new("pdftotext").args(["-enc", "UTF-8"]).arg(&src).arg(&dst),
        Duration::from_secs(35),
    );
    let text = std::fs::read_to_string(&dst).ok();
    let info_title = pdf_info_title(&src);
    let _ = std::fs::remove_dir_all(&dir);
    match res {
        Err(e) if e.0.contains("No such file") || e.0.contains("not found") => {
            return miss("PDF extraction needs Poppler pdftotext");
        }
        Err(e) => return Err(e),
        Ok(false) => return miss("unreadable PDF"),
        Ok(true) => {}
    }
    let text = text.ok_or_else(|| Miss("unreadable PDF".into()))?;
    let raw_pages: Vec<&str> = text.split('\u{c}').collect();
    let n_pages = raw_pages.iter().rposition(|p| !p.trim().is_empty()).map(|i| i + 1).unwrap_or(0);
    let body: Vec<(String, String)> = raw_pages
        .iter()
        .enumerate()
        .filter(|(_, p)| !p.trim().is_empty())
        .map(|(i, p)| (format!("Page {}", i + 1), dehyphenate(p.trim())))
        .collect();
    if body.is_empty() {
        return miss("PDF has no extractable text (scanned image? OCR it first)");
    }
    let first = raw_pages.iter().take(2).cloned().collect::<Vec<_>>().join("\n");
    let title = info_title.unwrap_or_else(|| first_page_title(raw_pages[0]));
    Ok(Doc { kind: "pdf", title, body, pages: Some(n_pages as u32), first, structure: "pages", ..Default::default() })
}

/// Rejoin words that the PDF broke at a line end ("estima-\ntion" becomes
/// "estimation"). Only a letter, a hyphen, a line break and a lower-case
/// letter qualify, so dashes, numbers and capitalised names stay as printed.
pub fn dehyphenate(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < lines.len() {
        let mut line = lines[i].to_string();
        while i + 1 < lines.len() {
            let t = line.trim_end();
            let before = t.strip_suffix('-').and_then(|x| x.chars().last());
            // pdftotext sometimes leaves one blank line inside a broken word.
            let j = if lines[i + 1].trim().is_empty() && i + 2 < lines.len() { i + 2 } else { i + 1 };
            let next = lines[j].trim_start();
            let after = next.chars().next();
            if before.is_some_and(char::is_alphabetic) && !t.ends_with("--") && after.is_some_and(char::is_lowercase) {
                let (word, rest) = next.split_once(char::is_whitespace).unwrap_or((next, ""));
                line = format!("{}{word}", &t[..t.len() - 1]);
                // The rest of the next line stays on a line of its own.
                if !rest.trim().is_empty() {
                    out.push_str(&line);
                    out.push('\n');
                    line = rest.trim_start().to_string();
                }
                i = j;
            } else {
                break;
            }
        }
        out.push_str(&line);
        if i + 1 < lines.len() {
            out.push('\n');
        }
        i += 1;
    }
    out
}

/// The document title from the PDF's own metadata, when it looks like a title
/// rather than a file name or a word-processor default.
fn pdf_info_title(src: &std::path::Path) -> Option<String> {
    let out = Command::new("pdfinfo").args(["-enc", "UTF-8"]).arg(src).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    let t = s.lines().find_map(|l| l.strip_prefix("Title:"))?.trim().to_string();
    let lower = t.to_lowercase();
    let bad = ["microsoft word", "untitled", ".doc", ".pdf", ".tex", ".indd", "powerpoint"];
    (word_count(&t) >= 2 && !bad.iter().any(|b| lower.contains(b)) && t.len() < 300).then_some(t)
}

/// The first prominent line block of page one: the first line of at least three
/// words that is mostly letters, joined with the line after it when that one
/// continues the phrase.
pub fn first_page_title(page: &str) -> String {
    let lines: Vec<&str> = page.lines().map(str::trim).collect();
    let ok = |l: &str| {
        let letters = l.chars().filter(|c| c.is_alphabetic()).count();
        word_count(l) >= 3 && letters * 10 >= l.chars().count() * 7 && !l.contains('@') && !l.to_lowercase().contains("http")
    };
    for (i, l) in lines.iter().enumerate() {
        if ok(l) {
            let mut t = l.to_string();
            if let Some(n) = lines.get(i + 1) {
                if !n.is_empty() && word_count(n) <= 8 && n.chars().filter(|c| c.is_alphabetic()).count() * 10 >= n.chars().count() * 7 && !t.ends_with('.') {
                    t = format!("{t} {n}");
                }
            }
            return t;
        }
    }
    String::new()
}

fn tempdir() -> R<std::path::PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let p = std::env::temp_dir().join(format!("onpaper-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir(&p).map_err(|e| Miss(format!("temp dir: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700));
    }
    Ok(p)
}

pub fn run_with_timeout(cmd: &mut Command, limit: Duration) -> R<bool> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| Miss(e.to_string()))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Ok(st.success()),
            Ok(None) if start.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                return miss("timed out");
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return miss(e.to_string()),
        }
    }
}

// ---------------------------------------------------------------- JATS XML

pub fn looks_like_jats(data: &[u8], content_type: &str) -> bool {
    let head = &data[..data.len().min(4000)];
    let has = |n: &[u8]| head.windows(n.len()).any(|w| w == n);
    matches!(content_type, "text/xml" | "application/xml" | "application/jats+xml")
        || (data.trim_ascii_start().starts_with(b"<?xml") || data.trim_ascii_start().starts_with(b"<!DOCTYPE article"))
            && has(b"<article")
}

pub fn xml_doc(data: &[u8]) -> R<Doc> {
    let text = std::str::from_utf8(data).map_err(|_| Miss("XML is not UTF-8".into()))?;
    let opts = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    let doc = roxmltree::Document::parse_with_options(text, opts).map_err(|e| Miss(format!("XML: {e}")))?;
    let root = doc.root_element();
    let name = |n: &roxmltree::Node, t: &str| n.is_element() && n.tag_name().name() == t;
    let txt = |n: roxmltree::Node| clean(&n.descendants().filter(|d| d.is_text()).filter_map(|d| d.text()).collect::<Vec<_>>().join(""));
    let Some(body) = root.children().find(|n| name(n, "body")) else { return miss("no JATS article body") };
    let meta = root.descendants().find(|n| name(n, "article-meta"));
    let mut d = Doc { kind: "xml", structure: "sections", ..Default::default() };
    if let Some(m) = meta {
        d.title = m.descendants().find(|n| name(n, "article-title")).map(txt).unwrap_or_default();
        d.doi = m
            .children()
            .find(|n| name(n, "article-id") && n.attribute("pub-id-type") == Some("doi"))
            .map(txt)
            .unwrap_or_default()
            .to_lowercase();
        d.authors = m
            .descendants()
            .filter(|n| name(n, "contrib") && n.attribute("contrib-type").unwrap_or("author") == "author")
            .filter_map(|c| {
                c.descendants()
                    .find(|n| name(n, "surname"))
                    .map(txt)
                    .or_else(|| c.descendants().find(|n| name(n, "collab")).map(txt))
            })
            .collect();
    }
    // Abstracts (including author summaries) belong to the paper's text too.
    if let Some(m) = meta {
        for a in m.descendants().filter(|n| name(n, "abstract") && n.attribute("abstract-type") != Some("toc")) {
            let head = a.children().find(|n| name(n, "title")).map(txt).unwrap_or_else(|| "Abstract".into());
            for p in a.descendants().filter(|n| name(n, "p")) {
                let t = txt(p);
                if !t.is_empty() {
                    d.body.push((head.clone(), t));
                }
            }
        }
    }
    let section = |n: roxmltree::Node| {
        n.ancestors()
            .find(|a| name(a, "sec"))
            .and_then(|s| s.children().find(|n| name(n, "title")))
            .map(txt)
            .unwrap_or_else(|| "Body".into())
    };
    // Paragraphs and tables in document order; a table keeps one row per line,
    // cells split by " | ", so its numbers stay searchable and quotable.
    for n in body.descendants() {
        if name(&n, "p") && !n.ancestors().skip(1).any(|a| name(&a, "table")) {
            let t = txt(n);
            if !t.is_empty() {
                d.body.push((section(n), t));
            }
        } else if name(&n, "table") {
            let rows: Vec<String> = n
                .descendants()
                .filter(|r| name(r, "tr"))
                .map(|r| r.children().filter(|c| name(c, "td") || name(c, "th")).map(txt).collect::<Vec<_>>().join(" | "))
                .filter(|r| !r.replace('|', "").trim().is_empty())
                .collect();
            if rows.is_empty() {
                continue;
            }
            let label = n
                .ancestors()
                .find(|a| name(a, "table-wrap"))
                .and_then(|w| w.children().find(|c| name(c, "label")))
                .map(txt)
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| "Table".into());
            d.body.push((format!("{} · {label}", section(n)), rows.join("\n")));
        }
    }
    d.first = format!("{}\n{}", d.title, d.body.iter().take(6).map(|(_, t)| t.as_str()).collect::<Vec<_>>().join("\n"));
    if let Some(back) = root.children().find(|n| name(n, "back")) {
        for (i, r) in back.descendants().filter(|n| name(n, "ref")).enumerate() {
            let cit = r.descendants().find(|n| name(n, "mixed-citation") || name(n, "element-citation") || name(n, "citation"));
            let Some(cit) = cit else { continue };
            let field = |t: &str| cit.descendants().find(|n| name(n, t)).map(txt).unwrap_or_default();
            d.refs.push(RefIn {
                key: r.attribute("id").unwrap_or(&format!("ref{}", i + 1)).to_string(),
                doi: cit
                    .descendants()
                    .find(|n| name(n, "pub-id") && n.attribute("pub-id-type") == Some("doi"))
                    .map(txt)
                    .unwrap_or_default()
                    .to_lowercase(),
                text: cit
                    .descendants()
                    .filter(|n| n.is_text())
                    .filter_map(|n| n.text())
                    .collect::<Vec<_>>()
                    .join(" ")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
                year: field("year"),
                author: field("surname"),
                title: field("article-title"),
                journal: field("source"),
                volume: field("volume"),
                first_page: field("fpage"),
            });
        }
    }
    Ok(d)
}

// ---------------------------------------------------------------- HTML

pub(crate) const SKIP: &[&str] = &["script", "style", "nav", "footer", "aside", "form", "noscript", "button", "svg", "template", "iframe"];
const BLOCK: &[&str] = &[
    "p", "div", "section", "article", "table", "ul", "ol", "h1", "h2", "h3", "h4", "h5", "h6", "blockquote", "figure", "pre", "dl",
];

pub fn el_text(e: ElementRef) -> String {
    let mut out = String::new();
    collect_text(e, &mut out);
    clean(&out)
}

fn collect_text(e: ElementRef, out: &mut String) {
    for child in e.children() {
        match child.value() {
            Node::Text(t) => out.push_str(t),
            Node::Element(el) => {
                if SKIP.contains(&el.name()) {
                    continue;
                }
                if let Some(ce) = ElementRef::wrap(child) {
                    let block = BLOCK.contains(&el.name()) || el.name() == "br" || el.name() == "li";
                    if block {
                        out.push(' ');
                    }
                    collect_text(ce, out);
                    if block {
                        out.push(' ');
                    }
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn has_block_child(e: ElementRef) -> bool {
    e.descendants().skip(1).any(|n| matches!(n.value(), Node::Element(el) if BLOCK.contains(&el.name())))
}

pub(crate) fn meta_all(doc: &Html, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    for n in doc.root_element().descendants() {
        if let Node::Element(el) = n.value() {
            if el.name() == "meta" && el.attr("name").is_some_and(|v| v.eq_ignore_ascii_case(name)) {
                if let Some(c) = el.attr("content") {
                    out.push(c.trim().to_string());
                }
            }
        }
    }
    out
}

pub(crate) fn find_first<'a>(doc: &'a Html, pred: impl Fn(&scraper::node::Element) -> bool) -> Option<ElementRef<'a>> {
    doc.root_element()
        .descendants()
        .find(|n| matches!(n.value(), Node::Element(el) if pred(el)))
        .and_then(ElementRef::wrap)
}

struct Walk {
    label: String,
    out: Vec<(String, String)>,
    labels_seen: Vec<String>,
}

fn walk(e: ElementRef, w: &mut Walk) {
    for child in e.children() {
        let Some(ce) = ElementRef::wrap(child) else { continue };
        let tag = ce.value().name();
        if SKIP.contains(&tag) {
            continue;
        }
        match tag {
            "h1" | "h2" | "h3" | "h4" => {
                w.label = el_text(ce);
                w.labels_seen.push(w.label.clone());
            }
            "p" => {
                let t = el_text(ce);
                if !t.is_empty() && !w.label.is_empty() {
                    w.out.push((w.label.clone(), t));
                }
            }
            "div" | "span" if !has_block_child(ce) => {
                let t = el_text(ce);
                if word_count(&t) >= 25 && !w.label.is_empty() {
                    w.out.push((w.label.clone(), t));
                }
            }
            _ => walk(ce, w),
        }
    }
}

/// Parse a citation_reference meta value ("citation_title=...; citation_doi=...").
fn meta_reference(v: &str, i: usize) -> RefIn {
    let mut r = RefIn { key: format!("ref{}", i + 1), ..Default::default() };
    for part in v.split(';') {
        let Some((k, val)) = part.split_once('=') else { continue };
        let val = strip_markup(val.trim());
        match k.trim() {
            "citation_title" => r.title = val,
            "citation_doi" => r.doi = val.to_lowercase(),
            "citation_author" if r.author.is_empty() => r.author = val,
            "citation_journal_title" => r.journal = val,
            "citation_publication_date" | "citation_year" => r.year = val,
            "citation_volume" => r.volume = val,
            "citation_firstpage" => r.first_page = val,
            _ => {}
        }
    }
    r.text = clean(&format!("{} {} {} {} {} {}", r.author, r.title, r.journal, r.volume, r.first_page, r.year));
    r
}

pub fn html_doc(data: &[u8], url: &str) -> (Doc, Vec<String>) {
    let text = String::from_utf8_lossy(data);
    let doc = Html::parse_document(&text);
    let base = url::Url::parse(url).ok();
    let abs = |h: &str| base.as_ref().and_then(|b| b.join(h).ok()).map(|u| u.to_string());

    let mut d = Doc { kind: "html", ..Default::default() };
    d.title = clean(&strip_markup(&meta_all(&doc, "citation_title").first().cloned().unwrap_or_default()));
    if d.title.is_empty() {
        if let Some(h1) = find_first(&doc, |el| el.name() == "h1") {
            d.title = el_text(h1);
        }
    }
    d.doi = meta_all(&doc, "citation_doi")
        .into_iter()
        .chain(meta_all(&doc, "dc.identifier").into_iter().filter(|v| v.to_lowercase().contains("10.")))
        .map(|v| {
            let v = v.to_lowercase();
            let v = v.trim_start_matches("doi:").trim_start_matches("https://doi.org/").trim();
            v.to_string()
        })
        .find(|v| v.starts_with("10."))
        .unwrap_or_default();
    d.authors = meta_all(&doc, "citation_author").iter().map(|a| crate::meta::last_name(a)).collect();
    d.refs = meta_all(&doc, "citation_reference").iter().enumerate().map(|(i, v)| meta_reference(v, i)).collect();

    // Candidate full-text links: the declared PDF first, then same-site PDFs.
    let mut links: Vec<String> = meta_all(&doc, "citation_pdf_url").iter().filter_map(|h| abs(h)).collect();
    let site = site_of(url);
    for n in doc.root_element().descendants() {
        if let Node::Element(el) = n.value() {
            if el.name() != "a" {
                continue;
            }
            let Some(href) = el.attr("href") else { continue };
            let is_pdf = href.to_lowercase().contains(".pdf") || el.attr("type") == Some("application/pdf");
            if !is_pdf {
                continue;
            }
            if let Some(u) = abs(href) {
                if site_of(&u) == site {
                    links.push(u);
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    links.retain(|l| l.starts_with("https://") && !SUPP_URL.is_match(&percent_encoding::percent_decode_str(l).decode_utf8_lossy()) && seen.insert(l.clone()));
    links.truncate(3);

    let root = find_first(&doc, |el| {
        el.name() == "article"
            || el.attr("id") == Some("article-body")
            || el.attr("id") == Some("body")
            || el.attr("class").is_some_and(|c| c.split_whitespace().any(|x| x == "article-body" || x == "c-article-body"))
    })
    .or_else(|| find_first(&doc, |el| el.name() == "main"))
    .or_else(|| find_first(&doc, |el| el.name() == "body"))
    .unwrap_or_else(|| doc.root_element());
    let is_article_root = matches!(root.value().name(), "article" | "div" | "main");
    let mut w = Walk { label: String::new(), out: vec![], labels_seen: vec![] };
    walk(root, &mut w);
    d.discussion = w.labels_seen.iter().filter(|l| REVIEW_HEADING.is_match(l)).count() >= 1;
    let sections: std::collections::HashSet<&String> = w
        .out
        .iter()
        .filter(|(k, t)| t.len() > 45 && k.len() < 130 && SECTION.is_match(k))
        .map(|(k, _)| k)
        .collect();
    let total: usize = w.out.iter().map(|(_, t)| word_count(t)).sum();
    d.structure = if sections.len() >= 2 {
        "sections"
    } else if is_article_root && total >= 1500 {
        // Essays and perspectives often have no standard headings.
        "unsectioned"
    } else {
        w.out.clear();
        "none"
    };
    d.first = format!(
        "{}\n{}\n{}",
        d.title,
        d.authors.join(", "),
        w.out.iter().take(8).map(|(_, t)| t.as_str()).collect::<Vec<_>>().join("\n")
    );
    d.body = w.out;
    (d, links)
}

#[cfg(test)]
mod tests {
    #[test]
    fn dehyphenates_line_breaks_only() {
        assert_eq!(super::dehyphenate("the estima-\ntion of fold\nchange"), "the estimation\nof fold\nchange");
        assert_eq!(super::dehyphenate("RNA-\nSeq and Hodgkin-\nHuxley"), "RNA-\nSeq and Hodgkin-\nHuxley");
        assert_eq!(super::dehyphenate("pages 12-\n14 and a --\nnote"), "pages 12-\n14 and a --\nnote");
        assert_eq!(super::dehyphenate("one-\nline"), "oneline");
        assert_eq!(super::dehyphenate("for decom-\n\nmissioning AI"), "for decommissioning\nAI");
        assert_eq!(super::dehyphenate("of communi-\n\nAccountability"), "of communi-\n\nAccountability");
    }

    #[test]
    fn jats_tables_kept() {
        let x = r#"<?xml version="1.0"?><article><front><article-meta><article-title>T</article-title></article-meta></front><body><sec><title>Results</title><p>Text before.</p><table-wrap><label>Table 1</label><caption><p>Counts.</p></caption><table><thead><tr><th>Gene</th><th>Fold</th></tr></thead><tbody><tr><td>TP53</td><td>2.4</td></tr></tbody></table></table-wrap></sec></body></article>"#;
        let d = super::xml_doc(x.as_bytes()).unwrap();
        assert!(d.body.iter().any(|(l, t)| l == "Results · Table 1" && t == "Gene | Fold\nTP53 | 2.4"));
        assert!(d.body.iter().any(|(_, t)| t == "Counts."));
    }

    use super::*;

    const T: &str = "Freshwater samples were collected and compared across sites. ";

    #[test]
    fn supplements_detected() {
        assert!(SUPP_URL.is_match("https://static-content.springer.com/esm/art%3A10.1038/MediaObjects/41586_2021_3819_MOESM1_ESM.pdf"));
        assert!(SUPP_URL.is_match("https://www.science.org/doi/suppl/10.1126/science.abc/suppl_file/abc_sm.pdf"));
        assert!(SUPP_URL.is_match("https://www.biorxiv.org/content/biorxiv/early/2020/04/30/x/DC1/embed/media-1.pdf"));
        assert!(!SUPP_URL.is_match("https://www.nature.com/articles/s41586-021-03819-2.pdf"));
        assert!(SUPP_TEXT.is_match("Supplementary information for: Highly accurate protein structure prediction"));
        assert!(SUPP_TEXT.is_match("www.science.org/doi/10.1126/x\nSupplementary Materials for\nA title"));
        assert!(!SUPP_TEXT.is_match("Article\nHighly accurate protein structure prediction with AlphaFold\nJohn Jumper"));
    }

    #[test]
    fn html_div_paragraphs_and_sections() {
        let body = T.repeat(8);
        let page = format!(r#"<html><head><meta name="citation_title" content="Water quality"><meta name="citation_author" content="Smith, Ann"></head><body><article><h2>Introduction</h2><div class="u-margin-s-bottom">{body}</div><h2>Results</h2><div><div>{body}</div></div><h2>References</h2></article></body></html>"#);
        let (d, _) = html_doc(page.as_bytes(), "https://example.org/a");
        assert_eq!(d.structure, "sections");
        assert_eq!(d.body.len(), 2);
        assert_eq!(d.authors, ["Smith"]);
    }

    #[test]
    fn abstract_only_rejected_and_reviews_flagged() {
        let page = format!("<article><h1>Water</h1><h2>Abstract</h2><p>{}</p></article>", T.repeat(30));
        let (d, _) = html_doc(page.as_bytes(), "https://example.org/a");
        assert!(d.body.is_empty());
        let page = format!("<article><h1>Water</h1><h2>Official Review of Paper1</h2><p>{}</p><h2>Methods</h2><p>{}</p><h2>Results</h2><p>{}</p></article>", T.repeat(5), T.repeat(5), T.repeat(5));
        let (d, _) = html_doc(page.as_bytes(), "https://openreview.net/forum?id=x");
        assert!(d.discussion);
    }

    #[test]
    fn links_skip_supplements_and_other_sites() {
        let page = r#"<head><meta name="citation_pdf_url" content="https://www.nature.com/articles/x.pdf"></head><a href="https://static-content.springer.com/esm/art/MOESM1_ESM.pdf">SI</a><a href="https://arxiv.org/ftp/0804.2488.pdf">ref</a><a href="/articles/x-2.pdf">pdf</a>"#;
        let (_, links) = html_doc(page.as_bytes(), "https://www.nature.com/articles/x");
        assert_eq!(links, ["https://www.nature.com/articles/x.pdf", "https://www.nature.com/articles/x-2.pdf"]);
    }

    #[test]
    fn jats() {
        let x = format!(r#"<?xml version="1.0"?><article><front><article-meta><article-id pub-id-type="doi">10.1234/TEST</article-id><title-group><article-title>Water</article-title></title-group><contrib-group><contrib contrib-type="author"><name><surname>Smith</surname></name></contrib></contrib-group></article-meta></front><body><sec><title>Methods</title><p>{T}</p></sec></body><back><ref-list><ref id="r1"><mixed-citation><person-group><name><surname>Lee</surname></name></person-group> <article-title>Lakes</article-title> <source>J</source> <year>2001</year> <pub-id pub-id-type="doi">10.1/ABC</pub-id></mixed-citation></ref></ref-list></back></article>"#);
        let d = xml_doc(x.as_bytes()).unwrap();
        assert_eq!(d.doi, "10.1234/test");
        assert_eq!(d.authors, ["Smith"]);
        assert_eq!(d.body[0].0, "Methods");
        assert_eq!(d.refs[0].doi, "10.1/abc");
        assert_eq!(d.refs[0].title, "Lakes");
    }
}
