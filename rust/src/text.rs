//! Text normalisation and fuzzy matching shared by every module.

use unicode_normalization::UnicodeNormalization;

/// Collapse runs of whitespace into single spaces.
pub fn clean(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// NFKC, case-folded alphanumeric words (the Python `[^\W_]+` rule).
pub fn words(s: &str) -> Vec<String> {
    let norm: String = s.nfkc().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in norm.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out.into_iter().map(fold_accents).collect()
}

/// Remove combining marks so "Schrödinger" and "Schrodinger" compare equal.
fn fold_accents(w: String) -> String {
    if w.is_ascii() {
        return w;
    }
    let s: String = w
        .nfd()
        .filter(|c| !('\u{0300}'..='\u{036f}').contains(c))
        .collect();
    s.replace('ß', "ss")
}

pub fn joined(s: &str) -> String {
    format!(" {} ", words(s).join(" "))
}

/// True when the whole title appears as a contiguous phrase in the text.
pub fn title_matches(title: &str, text: &str) -> bool {
    let phrase = words(title).join(" ");
    !phrase.is_empty() && joined(text).contains(&format!(" {phrase} "))
}

/// Strip tags and decode the few entities registries put in titles.
pub fn strip_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    clean(
        &out.replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&apos;", "'")
            .replace("&nbsp;", " "),
    )
}

/// Length of the longest common subsequence of two word lists.
fn lcs(a: &[String], b: &[String]) -> usize {
    let mut prev = vec![0usize; b.len() + 1];
    let mut cur = vec![0usize; b.len() + 1];
    for x in a {
        for (j, y) in b.iter().enumerate() {
            cur[j + 1] = if x == y {
                prev[j] + 1
            } else {
                cur[j].max(prev[j + 1])
            };
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Share of the title's words found, in order, in the best window of `text`.
/// 1.0 means the title is present; line breaks, hyphenation and punctuation
/// differences are tolerated, extra or missing words lower the score.
pub fn title_score(title: &str, text: &str) -> f64 {
    let tw = words(&strip_markup(title));
    if tw.is_empty() {
        return 0.0;
    }
    let xw = words(text);
    let phrase = tw.join(" ");
    if format!(" {} ", xw.join(" ")).contains(&format!(" {phrase} ")) {
        return 1.0;
    }
    let n = tw.len();
    // Any title word can start the window: "A dual-head framework for
    // text-to-CAD generation" overlaps a query only from its fifth word.
    let mut best = 0usize;
    for (i, w) in xw.iter().enumerate() {
        if !tw.contains(w) {
            continue;
        }
        let lo = i.saturating_sub(3);
        let hi = (i + n + 4).min(xw.len());
        best = best.max(lcs(&tw, &xw[lo..hi]));
        if best == n {
            break;
        }
    }
    best as f64 / n as f64
}

/// Word-level similarity of two titles (symmetric, 0..1).
pub fn title_similarity(a: &str, b: &str) -> f64 {
    let aw = words(&strip_markup(a));
    let bw = words(&strip_markup(b));
    if aw.is_empty() || bw.is_empty() {
        return 0.0;
    }
    2.0 * lcs(&aw, &bw) as f64 / (aw.len() + bw.len()) as f64
}

/// Is a family name present as a phrase in a pre-joined haystack?
pub fn name_in(name: &str, hay_joined: &str) -> bool {
    let w = words(name);
    !w.is_empty() && hay_joined.contains(&format!(" {} ", w.join(" ")))
}

/// Separate affiliation marks that PDF text glues onto names: "Seff1,2" and
/// "Yavartanoo¹" become "Seff 1,2" and "Yavartanoo 1", so a family name
/// still matches as a whole word.
pub fn unglue_marks(s: &str) -> String {
    let norm: String = s.nfkc().collect();
    let mut out = String::with_capacity(norm.len() + 16);
    let mut prev_letter = false;
    for ch in norm.chars() {
        if prev_letter && ch.is_ascii_digit() {
            out.push(' ');
        }
        prev_letter = ch.is_alphabetic();
        out.push(ch);
    }
    out
}

static SMALL_CAPS: std::sync::LazyLock<regex_lite::Regex> =
    std::sync::LazyLock::new(|| regex_lite::Regex::new(r"\b([A-Z]) ([A-Z]{2,})\b").unwrap());

/// Rejoin words that pdftotext split when a title is set in small caps:
/// "G ENERATING CAD C ODE" becomes "GENERATING CAD CODE". Used only as an
/// extra reading of the text, never in place of the original.
pub fn unsmallcap(s: &str) -> String {
    SMALL_CAPS.replace_all(s, "$1$2").into_owned()
}

pub fn word_count(s: &str) -> usize {
    s.split_whitespace().count()
}

/// ISO-8601 UTC timestamp without a date crate.
pub fn now_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}+00:00",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_and_titles() {
        assert_eq!(words("Pre-training, BERT’s"), ["pre", "training", "bert", "s"]);
        assert!(title_matches("Attention Is All You Need", "x attention is all\nyou need y"));
        assert_eq!(title_score("Deep Residual Learning", "deep resid- ual learning"), 2.0 / 3.0);
        assert!(title_score("A survey of best practices for RNA-seq data analysis",
            "A survey of best practices for RNA-seq\ndata analysis") >= 0.99);
        assert!(name_in("Schrödinger", &joined("by E. Schrodinger")));
        assert_eq!(strip_markup("The <i>E. coli</i> &amp; me"), "The E. coli & me");
    }

    #[test]
    fn pdf_name_and_small_caps_artefacts() {
        let hay = joined(&unglue_marks("Ari Seff1,2 Wenda Zhou3∗ Mohsen Yavartanoo¹ and R2D2 Lab"));
        assert!(name_in("Seff", &hay));
        assert!(name_in("Yavartanoo", &hay));
        assert!(!name_in("Seff", &joined("Ari Seff1,2")));
        let t = "CAD-Coder: Text-to-CAD Generation with Chain-of-Thought";
        assert_eq!(unsmallcap("A S OLVER -A IDED H IERARCHICAL L ANGUAGE"), "A SOLVER -AIDED HIERARCHICAL LANGUAGE");
        assert!(title_score("A Solver-Aided Hierarchical Language", &unsmallcap("A S OLVER -A IDED H IERARCHICAL L ANGUAGE")) >= 0.99);
        assert!(title_score(t, &unsmallcap("CAD-C ODER : T EXT - TO -CAD G ENERATION WITH C HAIN - OF -T HOUGHT")) >= 0.9);
    }

    #[test]
    fn iso_time_shape() {
        let t = now_iso();
        assert_eq!(t.len(), 25);
        assert!(t.starts_with("20"));
    }
}
