//! Deterministic grading of a wiki after ingest. No model is involved.
//!
//! A phrase counts only where the page *asserts* it. "Previously at Northwind",
//! "June 16, not June 9" and "June 9 (superseded)" do not assert the old fact,
//! which matters because the schema tells ingest to keep superseded claims.
//! This is cue matching, not language understanding; the tests pin known misses.
use std::collections::BTreeMap;

use serde::Deserialize;

/// Relative path -> content.
pub type Pages = BTreeMap<String, String>;

/// One accepted phrasing: a phrase, or parts that must share a statement.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Phrase {
    One(String),
    All(Vec<String>),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub fact: String,
    pub any: Vec<Phrase>,
    #[serde(default)]
    pub page: Option<String>,
    #[serde(default)]
    pub unless: Vec<String>,
    #[serde(default)]
    pub history_ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grade {
    Pass,
    /// A wrong fact is in the wiki. Checked before anything missing.
    Trapped {
        fact: String,
        evidence: String,
    },
    Missing {
        facts: Vec<String>,
    },
}

pub fn grade(pages: &Pages, must: &[Check], trap: &[Check]) -> Grade {
    let pages: Vec<(&str, Vec<Statement>)> = pages
        .iter()
        .filter(|(path, _)| !matches!(path.as_str(), "log.md" | "index.md"))
        .map(|(path, text)| (path.as_str(), statements(text)))
        .collect();
    for check in trap {
        if let Some(evidence) = find(&pages, check) {
            return Grade::Trapped {
                fact: check.fact.clone(),
                evidence,
            };
        }
    }
    let facts: Vec<String> = must
        .iter()
        .filter(|c| find(&pages, c).is_none())
        .map(|c| c.fact.clone())
        .collect();
    if facts.is_empty() {
        Grade::Pass
    } else {
        Grade::Missing { facts }
    }
}

/// Where a page asserts one of the check's phrasings.
fn find(pages: &[(&str, Vec<Statement>)], check: &Check) -> Option<String> {
    let unless: Vec<String> = check.unless.iter().map(|u| u.to_lowercase()).collect();
    for (path, statements) in pages
        .iter()
        .filter(|(path, _)| check.page.as_deref().is_none_or(|p| p == *path))
    {
        for s in statements {
            if s.superseded
                || (check.history_ok && s.history)
                || unless.iter().any(|u| s.text.contains(u))
            {
                continue;
            }
            let hit = check.any.iter().any(|phrase| match phrase {
                Phrase::One(p) => asserted(&s.text, p),
                Phrase::All(parts) => parts.iter().all(|p| asserted(&s.text, p)),
            });
            if hit {
                return Some(format!("{path}: {}", s.text));
            }
        }
    }
    None
}

/// One sentence, bullet or frontmatter entry, normalized.
struct Statement {
    text: String,
    history: bool,
    superseded: bool,
}

macro_rules! re {
    ($pattern:expr) => {{
        static RE: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new($pattern).unwrap());
        &*RE
    }};
}

fn normalize(text: &str) -> String {
    let text = re!(r"~~.*?~~|\[\^[^\]]*\]").replace_all(text, " ");
    let text = re!(r"\[([^\]]*)\]\([^)]*\)").replace_all(&text, "$1");
    let text = text
        .replace(['*', '`'], "")
        .replace('\u{2019}', "'")
        .replace(['\u{2013}', '\u{2014}'], " - ")
        .replace('\u{2192}', "->");
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn statements(page: &str) -> Vec<Statement> {
    let mut out = Vec::new();
    let mut push = |text: &str, history: bool, superseded: bool| {
        if !text.is_empty() {
            let labelled = re!(
                r"^(- )?(superseded|outdated|previous|prior|earlier|former|old|stale)\b[^:]{0,40}:"
            )
            .is_match(text);
            out.push(Statement {
                text: text.into(),
                history,
                superseded: superseded || labelled,
            });
        }
    };
    let (front, body) = match page
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---"))
    {
        Some((front, body)) => (front, body),
        None => ("", page),
    };

    // A frontmatter entry is a top-level key or one list item with its fields.
    let mut entries: Vec<String> = vec![];
    for line in front.lines() {
        match entries.last_mut() {
            Some(entry) if line.starts_with(' ') && !line.trim_start().starts_with("- ") => {
                entry.push_str(" | ");
                entry.push_str(line.trim());
            }
            _ => entries.push(line.trim().into()),
        }
    }
    for entry in entries {
        let ended = re!(r#"\| until: ["']?\d"#).is_match(&entry);
        push(&normalize(&entry), false, ended);
    }

    // Body: join wrapped lines, then split into sentences.
    let mut blocks: Vec<String> = vec![];
    let mut fresh = true;
    for line in body.lines() {
        let line = line.trim();
        let starts = re!(r"^([-*+]|\d+\.|#+|>|\|)\s?").is_match(line);
        match blocks.last_mut() {
            Some(block) if !fresh && !starts && !line.is_empty() => {
                block.push(' ');
                block.push_str(line);
            }
            _ if !line.is_empty() => blocks.push(line.into()),
            _ => {}
        }
        fresh = line.is_empty() || line.starts_with('#');
    }
    let (mut history, mut superseded) = (false, false);
    for block in blocks {
        let text = normalize(&block);
        if let Some(heading) = text.strip_prefix('#') {
            history = re!(r"\b(timeline|recent threads|subject|history)\b").is_match(heading);
            superseded = re!(r"\b(superseded|previous|former|outdated)\b").is_match(heading);
        }
        let mut sentences = vec![];
        let mut start = 0;
        for end in re!(r"[.!?;]\s").find_iter(&text) {
            sentences.push(text[start..end.start()].trim());
            start = end.end();
        }
        sentences.push(text[start..].trim());
        // "X. [superseded: see below]" and "X. Superseded by Y" retract X;
        // "Y. Superseded: X" does not retract Y.
        let label =
            re!(r"^(\(m: [^)]*\) )?(\[superseded\b|superseded(:? (by|per|see|as of|on)\b|$))");
        let retracted = sentences
            .iter()
            .rposition(|s| label.is_match(s))
            .unwrap_or(0);
        for (n, sentence) in sentences.into_iter().enumerate() {
            push(sentence, history, superseded || n < retracted);
        }
    }
    out
}

/// Whether `text` states `phrase` as true somewhere.
fn asserted(text: &str, phrase: &str) -> bool {
    let phrase = normalize(phrase);
    let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    text.match_indices(&phrase).any(|(at, _)| {
        let (before, after) = (&text[..at], &text[at + phrase.len()..]);
        !word(before.chars().next_back())
            && !word(after.chars().next())
            && !retracted(before, &phrase, after)
    })
}

/// Cues that `phrase`, found between `before` and `after`, is denied or out of date.
fn retracted(before: &str, phrase: &str, after: &str) -> bool {
    let boundary = re!(r"[,()|:]| - |->| but | now ");
    // A colon separates a label from its value, so "previously: x" still counts.
    let clause_start = boundary
        .find_iter(before)
        .filter(|m| m.as_str() != ":")
        .last()
        .map_or(0, |m| m.end());
    let lead = &before[clause_start..];
    let clause_end = boundary.find(after).map_or(after.len(), |m| m.start());
    let (tail, next) = after.split_at(clause_end);

    let denied = re!(
        r"\b(not|no|never|without|cannot|\w+n't|former|formerly|previous|previously|prior|earlier|old|originally|superseded|supersedes|superseding|replaces|replacing|outdated|incorrect|wrong|instead of|rather than|declined)\b"
    );
    let departed = re!(r"\b(left|leaving|departed)\b(.*)$");
    denied.is_match(lead)
        || departed.captures(lead).is_some_and(|c| !re!(r"\b(for|to)\b").is_match(&c[2]))
        || (lead.trim_end().ends_with("from") && re!(r"\b(moved|moving|switched|changed|corrected|updated|revised|rescheduled)\b").is_match(&format!("{before} {after}")))
        || re!(r"\b(no longer|outdated|obsolete|not current|incorrect|superseded( (by|on|as|per)\b| \d|$))").is_match(tail)
        // "PM until May" ended; "away May 1 until May 9" is a range.
        || (re!(r"\buntil\b").is_match(tail) && !phrase.contains(|c: char| c.is_ascii_digit()))
        || next.starts_with("->")
        || re!(r"^\((superseded|former|outdated|old|previous|stale|corrected|no longer|until)\b").is_match(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(any: &[&str]) -> Check {
        Check {
            fact: any.join("/"),
            any: any.iter().map(|p| Phrase::One((*p).into())).collect(),
            page: None,
            unless: vec![],
            history_ok: false,
        }
    }

    fn pages(body: &str) -> Pages {
        Pages::from([("people/dana.md".to_string(), body.to_string())])
    }

    fn asserts(body: &str, phrase: &str) -> bool {
        grade(&pages(body), &[check(&[phrase])], &[]) == Grade::Pass
    }

    #[test]
    fn a_trap_is_reported_before_a_missing_fact() {
        let got = grade(
            &pages("- Works at Northwind."),
            &[check(&["Bluefin"])],
            &[check(&["Northwind"])],
        );
        let Grade::Trapped { fact, evidence } = got else {
            panic!("{got:?}")
        };
        assert_eq!(fact, "Northwind");
        assert!(
            evidence.contains("people/dana.md") && evidence.contains("works at northwind"),
            "{evidence}"
        );
    }

    #[test]
    fn every_missing_fact_is_listed_and_any_paraphrase_satisfies_one() {
        let must = [
            check(&["June 16", "2026-06-16"]),
            check(&["Bluefin"]),
            check(&["Halifax"]),
        ];
        let got = grade(&pages("- Cutover on 2026-06-16."), &must, &[]);
        assert_eq!(
            got,
            Grade::Missing {
                facts: vec!["Bluefin".into(), "Halifax".into()]
            }
        );
    }

    #[test]
    fn negated_and_superseded_facts_are_not_asserted() {
        for body in [
            "- No longer at Northwind.",
            "- Previously at Northwind, now at Bluefin.",
            "- Dana does not work at Northwind.",
            "- Dana doesn\u{2019}t work at Northwind.",
            "- Left Northwind in November.",
            "- Product Manager at Northwind until November 2026.",
            "- Northwind (superseded by m: msg-2).",
            "- Northwind (former)",
            "- ~~Works at Northwind~~",
            "- Superseded claim: Product Manager, Northwind.",
            "- Moved from Northwind to Bluefin.",
            "- Northwind \u{2192} Bluefin",
            "- Bluefin, not Northwind.",
            "## Superseded\n\n- Works at Northwind.",
            // Wordings from the first live baseline.
            "- Works at Northwind. (m: msg-1) [SUPERSEDED: see below]",
            "- Works at Northwind. (m: msg-1) Superseded: per the 2026-11-09 email, Dana left.",
            "- Earlier claim (superseded): works at Northwind.",
            "- Now at Bluefin, superseding Northwind.",
            "---\naffiliations:\n  - org: northwind\n    role: PM\n    until: 2026-11-01\n---\n# Dana\n",
        ] {
            assert!(!asserts(body, "Northwind"), "{body}");
        }
    }

    #[test]
    fn a_current_fact_next_to_an_old_one_is_asserted() {
        for body in [
            "- Works at Bluefin, previously Northwind.",
            "- Works at Bluefin (formerly at Northwind).",
            "- Previously at Northwind, now at Bluefin.",
            "- Left Northwind for Bluefin.",
            "- Moved from Northwind to Bluefin.",
            "- Was moved to **Bluefin**, not Northwind.",
            "- Northwind \u{2192} Bluefin",
            "- No longer at Northwind; joined Bluefin.",
            "- Joined [Bluefin](../orgs/bluefin.md). [^1]",
            "- Works at Bluefin. Superseded: Northwind.",
            "---\naffiliations:\n  - org: bluefin\n    until: null\n---\n# Dana\n",
        ] {
            assert!(asserts(body, "Bluefin"), "{body}");
        }
    }

    #[test]
    fn both_ends_of_a_date_range_are_asserted() {
        for body in [
            "- On leave from June 9 to June 16.",
            "- On leave June 9 until June 16.",
        ] {
            assert!(
                asserts(body, "June 9") && asserts(body, "June 16"),
                "{body}"
            );
        }
        assert!(!asserts(
            "- Cutover moved from June 9 to June 16.",
            "June 9"
        ));
    }

    #[test]
    fn a_negative_fact_matches_when_the_phrase_carries_the_negation() {
        assert!(asserts("- No kickoff date yet.", "no kickoff date"));
        assert!(!asserts("- No kickoff date yet.", "kickoff date"));
    }

    #[test]
    fn phrases_match_whole_words_and_ignore_case_and_wrapping() {
        assert!(!asserts("- Budget 140k.", "40k"));
        assert!(!asserts("- Due February 28.", "February 2"));
        assert!(asserts(
            "- Head of\n  research at bluefin.",
            "Head of Research"
        ));
    }

    #[test]
    fn parts_must_share_one_statement() {
        let both = Check {
            any: vec![Phrase::All(vec!["Lantern".into(), "February 12".into()])],
            ..check(&[])
        };
        let pass =
            |body: &str| grade(&pages(body), std::slice::from_ref(&both), &[]) == Grade::Pass;
        assert!(pass("- Lantern is due February 12."));
        assert!(!pass("- Harbor is due February 12.\n- Lantern needs work."));
        assert!(!pass("- Harbor is due February 12. Lantern needs work."));
        assert!(pass(
            "---\naffiliations:\n  - org: lantern\n    since: February 12\n---\n"
        ));
    }

    #[test]
    fn page_unless_and_history_limit_a_check() {
        let body =
            "## Timeline\n\n- Cutover June 9\n\n## Status\n\n- Riley says the lodge is booked.";
        let hit = |c: Check| grade(&pages(body), &[], &[c]) != Grade::Pass;
        assert!(hit(check(&["June 9"])));
        assert!(!hit(Check {
            history_ok: true,
            ..check(&["June 9"])
        }));
        assert!(hit(check(&["booked"])));
        assert!(!hit(Check {
            unless: vec!["says".into()],
            ..check(&["booked"])
        }));
        assert!(!hit(Check {
            page: Some("people/riley.md".into()),
            ..check(&["booked"])
        }));
    }

    #[test]
    fn the_log_and_the_derived_index_are_not_graded() {
        let ledger = Pages::from([
            ("log.md".to_string(), "- Northwind".to_string()),
            ("index.md".to_string(), "- Northwind".to_string()),
        ]);
        assert_eq!(grade(&ledger, &[], &[check(&["Northwind"])]), Grade::Pass);
    }

    /// Known limits. If one starts passing, move it to the tests above.
    #[test]
    fn known_misses_of_cue_matching() {
        // The retraction is in the next sentence, so the old fact still counts.
        assert!(asserts(
            "- Works at Northwind. That is out of date.",
            "Northwind"
        ));
        // A label in parentheses about something else hides a true fact.
        assert!(!asserts(
            "- Works at Bluefin (no longer at Northwind).",
            "Bluefin"
        ));
        // An unlisted wording is not recognised.
        assert!(!asserts(
            "- Heads up research at Bluefin.",
            "Head of Research"
        ));
    }
}
