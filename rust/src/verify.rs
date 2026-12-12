//! The wrong-document guard. A document is kept only when it is the paper
//! the caller asked for: not a supplement, review thread, correction notice,
//! cover page or a different paper that shares words with the title.

use serde::Serialize;

use crate::extract::{Doc, SUPP_TEXT, SUPP_URL};
use crate::net::{miss, R};
use crate::text::{joined, name_in, title_score, unglue_marks, unsmallcap, words};

#[derive(Debug, Clone, Default)]
pub struct Expect {
    pub title: String,
    pub doi: String,
    pub authors: Vec<String>,
    pub pages: Option<u32>,
    /// The candidate is the version of record, so page counts must agree.
    pub version_of_record: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Evidence {
    pub confidence: &'static str,
    pub format: &'static str,
    pub structure: &'static str,
    pub words: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_match: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authors_found: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doi: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<String>,
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

pub fn verify(doc: &Doc, ex: &Expect, url: &str) -> R<Evidence> {
    let n = doc.words();
    if n < 180 {
        return miss("insufficient body text (abstract, login page or scan)");
    }
    let decoded = percent_encoding::percent_decode_str(url).decode_utf8_lossy();
    if SUPP_URL.is_match(&decoded) {
        return miss("supplementary or review file, not the paper");
    }
    let head: String = doc.first.chars().take(1500).collect();
    if SUPP_TEXT.is_match(&head) {
        return miss("document is a supplement, correction or review file, not the paper");
    }
    if doc.discussion {
        return miss("page is a review or discussion thread, not the paper");
    }
    let mut ev = Evidence { format: doc.kind, structure: doc.structure, words: n, ..Default::default() };

    // DOI: an embedded DOI that disagrees is decisive.
    let edoi = ex.doi.to_lowercase();
    let mut doi_ok = false;
    if !edoi.is_empty() {
        if !doc.doi.is_empty() {
            if doc.doi.to_lowercase() != edoi {
                return miss(format!("document DOI {} does not match {edoi}", doc.doi));
            }
            ev.doi = Some("embedded, matches");
            doi_ok = true;
        } else if doc.first.to_lowercase().contains(&edoi) {
            ev.doi = Some("printed on first page");
            doi_ok = true;
        }
    }

    // Title, checked against the document's own title and its opening pages.
    let mut title_ok = None;
    if !ex.title.is_empty() {
        // Small-caps titles come out of pdftotext split ("G ENERATING"); score
        // a rejoined reading too, alongside the text as printed.
        let ts = [doc.title.as_str(), doc.first.as_str()]
            .iter()
            .flat_map(|t| [title_score(&ex.title, t), title_score(&ex.title, &unsmallcap(t))])
            .fold(0.0, f64::max);
        ev.title_match = Some(round2(ts));
        let short = words(&ex.title).len() <= 4;
        title_ok = Some(ts >= if short { 1.0 } else { 0.9 });
    }

    // Authors from the registry record.
    let mut authors_ok = None;
    let names: Vec<&String> = ex.authors.iter().filter(|a| !words(a).is_empty()).take(5).collect();
    if !names.is_empty() {
        // Affiliation marks are often glued to surnames in PDF text ("Seff1").
        let hay = joined(&unglue_marks(&format!("{} {}", doc.authors.join(" "), doc.first)));
        let found = names.iter().filter(|a| name_in(a, &hay)).count();
        ev.authors_found = Some(format!("{found}/{}", names.len()));
        authors_ok = Some(found >= names.len().min(2));
    }

    // Page count against the record's page range, for the version of record.
    if let (Some(p), Some(q)) = (doc.pages, ex.pages) {
        ev.pages = Some(format!("{p} (record: {q})"));
        if ex.version_of_record && (p > (2 * q).max(q + 8) || (p as f64) < q as f64 / 2.0 - 1.0) {
            return miss(format!("page count {p} does not match the record's {q} pages"));
        }
    }

    if authors_ok == Some(false) && !doi_ok {
        return miss("the record's authors are not in the document");
    }
    match (title_ok, doi_ok) {
        (Some(false), false) => return miss("document identity could not be confirmed (title not found)"),
        (Some(false), true) if authors_ok != Some(true) => return miss("title not found and authors unconfirmed"),
        (None, false) => return miss("no title or DOI to confirm identity (give the DOI or --title)"),
        _ => {}
    }
    let strong = [title_ok == Some(true), doi_ok, authors_ok == Some(true)].iter().filter(|x| **x).count();
    ev.confidence = match strong {
        3 => "high",
        2 => "high",
        _ => "medium",
    };
    if strong < 2 && authors_ok.is_none() && !doi_ok {
        ev.confidence = "medium";
    }
    Ok(ev)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(first: &str, pages: u32) -> Doc {
        let text = "Freshwater samples were collected and compared across sites. ".repeat(40);
        Doc { kind: "pdf", body: vec![("Page 1".into(), format!("{first}\n{text}"))], pages: Some(pages), first: first.into(), structure: "pages", ..Default::default() }
    }

    fn expect() -> Expect {
        Expect {
            title: "Highly accurate protein structure prediction with AlphaFold".into(),
            doi: "10.1038/s41586-021-03819-2".into(),
            authors: vec!["Jumper".into(), "Evans".into(), "Pritzel".into()],
            pages: Some(7),
            version_of_record: true,
        }
    }

    #[test]
    fn accepts_the_paper() {
        let d = doc("Article\nHighly accurate protein structure prediction with AlphaFold\nJohn Jumper, Richard Evans, Alexander Pritzel", 12);
        let ev = verify(&d, &expect(), "https://www.nature.com/articles/s41586-021-03819-2.pdf").unwrap();
        assert_eq!(ev.confidence, "high");
    }

    #[test]
    fn rejects_supplement_by_text_pages_and_url() {
        let d = doc("Supplementary information for: Highly accurate protein structure prediction with AlphaFold\nJohn Jumper, Richard Evans", 62);
        assert!(verify(&d, &expect(), "https://example.org/x.pdf").unwrap_err().0.contains("supplement"));
        let d = doc("Highly accurate protein structure prediction with AlphaFold\nJohn Jumper, Richard Evans", 62);
        assert!(verify(&d, &expect(), "https://example.org/x.pdf").unwrap_err().0.contains("page count"));
        assert!(verify(&d, &expect(), "https://x.org/MOESM1_ESM.pdf").is_err());
    }

    #[test]
    fn accepts_glued_affiliations_and_small_caps() {
        // arXiv 2502.09819 and 2411.06206 were rejected in the live test for these.
        let ex = Expect {
            title: "A Solver-Aided Hierarchical Language for LLM-Driven CAD Design".into(),
            authors: vec!["Jones".into(), "Yavartanoo".into(), "Zhang".into()],
            ..Default::default()
        };
        let d = doc("A S OLVER -A IDED H IERARCHICAL L ANGUAGE FOR LLM-D RIVEN CAD D ESIGN\nBenjamin T. Jones1 Mohsen Yavartanoo2,∗ Felix Hähnlein1 Zihan Zhang¹", 20);
        let ev = verify(&d, &ex, "https://arxiv.org/pdf/2502.09819").unwrap();
        assert_eq!(ev.authors_found.as_deref(), Some("3/3"));
        assert!(ev.title_match.unwrap() >= 0.9);
    }

    #[test]
    fn rejects_other_paper_with_same_title_words() {
        let d = doc("Highly accurate protein structure prediction with AlphaFold\nA commentary by Ann Smith and Bo Lee", 7);
        assert!(verify(&d, &expect(), "https://example.org/x.pdf").unwrap_err().0.contains("authors"));
    }
}
