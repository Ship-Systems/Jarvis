//! Opt-in, page-local fact versions. Metadata is an additive end-of-line comment:
//! `<!-- fact: fact_id=id; fact_key=employer; valid_from=2026-01-01; source=record; supersedes=old -->`
//! IDs and keys are ASCII tokens; source identifies the evidence supporting the
//! effective date (not the ingest date). Claims and citations are never rewritten.
//! No filesystem operations or inferred relationships are performed here.

use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone)]
pub struct Fact {
    pub line: usize,
    pub fact_id: String,
    pub fact_key: String,
    pub supersedes: Option<String>,
    pub valid_from: chrono::NaiveDate,
    pub source: String,
}

#[derive(Debug)]
pub struct Projection {
    pub text: String,
    pub diagnostics: Vec<String>,
}

struct Line<'a> {
    raw: &'a str,
    history: bool,
    marked: bool,
}

struct Page<'a> {
    lines: Vec<Line<'a>>,
    facts: Vec<Fact>,
    diagnostics: Vec<String>,
}

fn token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

fn parse_fact(line: &str, index: usize) -> Option<Fact> {
    let (claim, metadata) = line.split_once("<!-- fact:")?;
    if claim.trim().is_empty() || claim.contains("<!-- fact") {
        return None;
    }
    let metadata = metadata.trim().strip_suffix("-->")?.trim();
    let mut fields = BTreeMap::new();
    for field in metadata.split(';') {
        let (key, value) = field.trim().split_once('=')?;
        if fields.insert(key.trim(), value.trim()).is_some() {
            return None;
        }
    }
    if fields.keys().any(|k| !matches!(*k, "fact_id" | "fact_key" | "supersedes" | "valid_from" | "source")) {
        return None;
    }
    let id = *fields.get("fact_id")?;
    let key = *fields.get("fact_key")?;
    let supersedes = fields.get("supersedes").copied();
    let source = *fields.get("source")?;
    if !token(id) || !token(key) || supersedes.is_some_and(|v| !token(v)) || source.is_empty() {
        return None;
    }
    let date = *fields.get("valid_from")?;
    let valid_from = chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    if valid_from.format("%Y-%m-%d").to_string() != date {
        return None;
    }
    Some(Fact {
        line: index,
        fact_id: id.into(),
        fact_key: key.into(),
        supersedes: supersedes.map(str::to_owned),
        valid_from,
        source: source.into(),
    })
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let level = trimmed.bytes().take_while(|c| *c == b'#').count();
    if !(1..=6).contains(&level) || !trimmed[level..].starts_with(char::is_whitespace) {
        return None;
    }
    Some((level, trimmed[level..].trim().trim_end_matches('#').trim_end()))
}

fn parse(page: &str) -> Page<'_> {
    let mut result = Page { lines: vec![], facts: vec![], diagnostics: vec![] };
    let mut history = false;
    let mut fence: Option<(u8, usize)> = None;
    let mut frontmatter = false;
    for (index, raw) in page.split_inclusive('\n').enumerate() {
        let line = raw.trim_end_matches(['\r', '\n']);
        if index == 0 && line == "---" {
            frontmatter = true;
            result.lines.push(Line { raw, history: false, marked: false });
            continue;
        }
        if frontmatter {
            if matches!(line, "---" | "...") {
                frontmatter = false;
            }
            result.lines.push(Line { raw, history: false, marked: false });
            continue;
        }
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let mut fenced = fence.is_some();
        if let Some((character, length)) = fence {
            let count = trimmed.bytes().take_while(|b| *b == character).count();
            if indent <= 3 && count >= length && trimmed[count..].trim().is_empty() {
                fence = None;
            }
        } else if indent <= 3 {
            let character = trimmed.as_bytes().first().copied().unwrap_or_default();
            let count = trimmed.bytes().take_while(|b| *b == character).count();
            if matches!(character, b'`' | b'~') && count >= 3 {
                fence = Some((character, count));
                fenced = true;
            }
        }
        if !fenced {
            if let Some((level, title)) = heading(line) {
                if level <= 2 {
                    history = level == 2 && title.eq_ignore_ascii_case("History");
                }
            }
        }
        let marked = !fenced && line.contains("<!-- fact");
        if marked {
            if let Some(fact) = parse_fact(line, index) {
                result.facts.push(fact);
            } else {
                result.diagnostics.push("Malformed fact metadata; marked facts withheld".into());
            }
        }
        result.lines.push(Line { raw, history, marked });
    }
    result
}

fn validate(page: &mut Page<'_>) {
    let mut ids = BTreeMap::new();
    for fact in &page.facts {
        if ids.insert(fact.fact_id.as_str(), fact).is_some() {
            page.diagnostics.push("Duplicate fact ID".into());
        }
    }
    let mut replaced = BTreeSet::new();
    let mut terminals: BTreeMap<&str, usize> = BTreeMap::new();
    for fact in &page.facts {
        if let Some(previous) = fact.supersedes.as_deref() {
            if !replaced.insert(previous) {
                page.diagnostics.push("Forked fact replacements".into());
            }
            match ids.get(previous) {
                None => page.diagnostics.push("Missing page-local fact target".into()),
                Some(target) => {
                    if target.fact_key != fact.fact_key {
                        page.diagnostics.push("Replacement fact key mismatch".into());
                    }
                    if fact.valid_from <= target.valid_from {
                        page.diagnostics.push("Fact source chronology is not increasing".into());
                    }
                }
            }
        }
        let mut seen = BTreeSet::new();
        let mut cursor = Some(fact);
        while let Some(current) = cursor {
            if !seen.insert(current.fact_id.as_str()) {
                page.diagnostics.push("Cyclic fact replacements".into());
                break;
            }
            cursor = current.supersedes.as_deref().and_then(|id| ids.get(id).copied());
        }
    }
    for fact in &page.facts {
        if !replaced.contains(fact.fact_id.as_str()) {
            *terminals.entry(&fact.fact_key).or_default() += 1;
        }
    }
    if terminals.values().any(|count| *count > 1) {
        page.diagnostics.push("Conflicting current fact values".into());
    }
    page.diagnostics.sort();
    page.diagnostics.dedup();
}

/// Parse and validate all marked lines, including archived predecessors.
/// On any ambiguity all marked facts are withheld, rather than guessing which
/// disconnected claims are safe. Unmarked content retains its original meaning.
pub fn parse_facts(page: &str) -> Result<Vec<Fact>, Vec<String>> {
    let mut parsed = parse(page);
    validate(&mut parsed);
    if parsed.diagnostics.is_empty() {
        Ok(parsed.facts)
    } else {
        Err(parsed.diagnostics)
    }
}

/// Project before applying caller budgets. Legacy pages are byte-for-byte
/// unchanged. History is never returned on a page containing fact metadata.
pub fn project_current(page: &str) -> Projection {
    let mut parsed = parse(page);
    if !parsed.lines.iter().any(|line| line.marked) {
        return Projection { text: page.into(), diagnostics: vec![] };
    }
    validate(&mut parsed);
    let replaced: BTreeSet<_> = parsed.facts.iter().filter_map(|f| f.supersedes.as_deref()).collect();
    let superseded_lines: BTreeSet<_> = parsed.facts.iter()
        .filter(|f| replaced.contains(f.fact_id.as_str())).map(|f| f.line).collect();
    let text = parsed.lines.iter().enumerate().filter(|(index, line)| {
        !line.history && !superseded_lines.contains(index)
            && !(line.marked && !parsed.diagnostics.is_empty())
    }).map(|(_, line)| line.raw).collect();
    Projection { text, diagnostics: parsed.diagnostics }
}

/// Return a replacement document, retaining the exact predecessor in History.
/// This is not a save API: callers still need checked saves and edit protection.
pub fn render_replacement(page: &str, replacement: &str) -> Result<String, String> {
    let incoming = parse(replacement);
    if incoming.lines.len() != 1 || incoming.facts.len() != 1 || !incoming.diagnostics.is_empty() {
        return Err("Replacement must be one marked fact line".into());
    }
    let new = &incoming.facts[0];
    let facts = parse_facts(page).map_err(|errors| errors.join("; "))?;
    let parsed = parse(page);
    if let Some(existing) = facts.iter().find(|f| f.fact_id == new.fact_id) {
        if parsed.lines[existing.line].raw.trim_end_matches(['\r', '\n'])
            == replacement.trim_end_matches(['\r', '\n']) {
            return Ok(page.into());
        }
        return Err("Fact ID already exists with different content".into());
    }
    let previous = new.supersedes.as_deref().ok_or("Replacement requires supersedes")?;
    let target = facts.iter().find(|f| f.fact_id == previous).ok_or("Missing page-local fact target")?;
    if facts.iter().any(|f| f.supersedes.as_deref() == Some(previous)) {
        return Err("Replacement target is already superseded".into());
    }
    let mut candidate = page.to_owned();
    if !candidate.ends_with('\n') { candidate.push('\n'); }
    candidate.push_str(replacement);
    parse_facts(&candidate).map_err(|errors| errors.join("; "))?;
    // Place the new current value outside any History section. The original
    // target bytes are archived, including their citations and stable ID.
    let mut rendered = String::new();
    for (index, line) in parsed.lines.iter().enumerate() {
        if index != target.line { rendered.push_str(line.raw); }
    }
    if !rendered.ends_with('\n') { rendered.push('\n'); }
    rendered.push_str("\n## Current facts\n");
    rendered.push_str(replacement);
    if !rendered.ends_with('\n') { rendered.push('\n'); }
    rendered.push_str("\n## History\n");
    rendered.push_str(parsed.lines[target.line].raw);
    Ok(rendered)
}
