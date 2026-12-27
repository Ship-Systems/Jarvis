//! #3643 — the claims on a wiki page that cite one source message, and the
//! edits an owner decision makes to them. Pure text in, text out.
//!
//! Citation forms matched, always against the whole id:
//! * frontmatter `sources:` entries (a bare id, `x-jarvis-message-id`, or a
//!   `jarvis:source/<URI-encoded id>` resource);
//! * `source_message_id:` on an `events` / `affiliations` entry;
//! * inline `(m: <id>)`, `| m: <id>`, `(source: messageId <id>)`, or the bare
//!   id anywhere in the body;
//! * footnotes: `[^label]`, where the label is the `id` of a matching
//!   `sources:` entry or its definition names the source;
//! * for an Apple Note, its capture ids (`apple-notes:<uuid>:capture:<time>`).
//!
//! Not matched (pinned in tests): a shortened id, a batch id that covers
//! several messages (`…:batch:N`), and ids with an added prefix.

use std::collections::BTreeSet;
use std::ops::Range;

use augmentagent_store::source_deletions::ClaimKind;
use serde_yaml_ng::Value;
use sha2::{Digest, Sha256};

use crate::migrate::split_frontmatter;

/// The deleted source: its stored message id and platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Source<'a> {
    pub id: &'a str,
    pub platform: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub kind: ClaimKind,
    /// Identifies the claim on its page: a hash of its kind and text.
    pub hash: String,
    /// A section name from the wiki schema; any other heading is `None`,
    /// because a free-form heading may itself quote the source.
    pub section: Option<&'static str>,
    /// 1-based line of the first copy.
    pub line: usize,
    pub other_sources: usize,
    pub removable: bool,
    /// The claim as written. Shown to the owner on request only; never stored.
    pub text: String,
    /// Line ranges, one per identical copy.
    spans: Vec<Range<usize>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// No such claim on the page now.
    Missing,
    /// Removing it would take other content along or break the page.
    NotRemovable,
    /// Only text in the page body can be replaced here.
    NotEditable,
    Empty,
}

/// Section names the wiki schema prescribes.
const SECTIONS: &[&str] = &[
    "Identity",
    "Relationship",
    "Recent threads",
    "Commitments",
    "Tone",
    "Subject",
    "Participants",
    "Timeline",
    "Open questions",
    "Commitments made",
    "Summary",
    "Profile",
];

/// Frontmatter lists whose entries carry their own `source_message_id`.
const FIELD_LISTS: &[&str] = &["events", "affiliations"];

pub fn text_hash(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn claim_hash(kind: ClaimKind, text: &str) -> String {
    text_hash(&format!("{}\n{text}", kind.as_str()))
}

impl Source<'_> {
    /// `id` names this source: the stored id itself or, for an Apple Note,
    /// the id of one of its captures.
    fn is(&self, id: &str) -> bool {
        let Some(rest) = id.strip_prefix(self.id) else {
            return false;
        };
        rest.is_empty()
            || self.platform == "apple_notes"
                && rest
                    .strip_prefix(":capture:")
                    .is_some_and(|stamp| !stamp.is_empty())
    }

    /// `text` contains a whole citation of this source.
    fn cited_in(&self, text: &str) -> bool {
        if self.id.is_empty() {
            return false;
        }
        text.match_indices(self.id).any(|(at, _)| {
            let before = &text[..at];
            let word = &before[before.trim_end_matches(is_id_char).len()..];
            let id = id_at(&text[at..]);
            (word.is_empty() || LABELS.contains(&word)) && self.is(id)
        }) || uri_ids(text).any(|id| self.is(&id))
    }
}

/// Words that may stand directly before an id, as in `(m:<id>)`.
const LABELS: &[&str] = &[
    "m:",
    "messageId:",
    "source:",
    "message_id:",
    "source_message_id:",
];

fn is_id_char(c: char) -> bool {
    c.is_alphanumeric() || "_-.:/@+=%#~$!".contains(c)
}

/// The id `text` starts with, without the punctuation that ends a sentence.
fn id_at(text: &str) -> &str {
    let end = text.find(|c| !is_id_char(c)).unwrap_or(text.len());
    text[..end].trim_end_matches(['.', ':', '!'])
}

fn uri_ids(text: &str) -> impl Iterator<Item = String> + '_ {
    const SCHEME: &str = "jarvis:source/";
    text.match_indices(SCHEME)
        .map(|(at, _)| percent_decode(id_at(&text[at + SCHEME.len()..])))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%')
            .then(|| text.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(hex.unwrap_or(bytes[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Every source `text` cites, whatever it is: message ids, footnote labels
/// (as `^label`) and the owner's own word.
fn citations(text: &str) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = uri_ids(text).collect();
    for label in ["m:", "messageId:", "messageId ", "source:"] {
        for (at, _) in text.match_indices(label) {
            if text[..at].ends_with(is_id_char) {
                continue;
            }
            let id = id_at(text[at + label.len()..].trim_start_matches([' ', '<', '`']));
            if !id.is_empty() && !id.starts_with("messageId") {
                out.insert(id.to_string());
            }
        }
    }
    out.extend(footnotes(text).map(|label| format!("^{label}")));
    if text.contains("user said") {
        out.insert("user said".into());
    }
    out
}

fn footnotes(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices("[^").filter_map(|(at, _)| {
        let rest = &text[at + 2..];
        rest.find(']')
            .map(|end| &rest[..end])
            .filter(|label| !label.is_empty())
    })
}

/// A page split into lines (each with its newline), with the frontmatter's
/// line range and the first body line.
struct Page<'a> {
    lines: Vec<&'a str>,
    frontmatter: Range<usize>,
    body: usize,
    yaml: Value,
}

impl<'a> Page<'a> {
    /// `None` when the page opens frontmatter that cannot be delimited.
    fn parse(page: &'a str) -> Option<Self> {
        let lines: Vec<&str> = page.split_inclusive('\n').collect();
        if lines.first().is_none_or(|l| l.trim_end() != "---") {
            return Some(Self {
                lines,
                frontmatter: 0..0,
                body: 0,
                yaml: Value::Null,
            });
        }
        let (inner, _) = split_frontmatter(page)?;
        let end = 1 + inner.split_inclusive('\n').count();
        let yaml = serde_yaml_ng::from_str(inner).unwrap_or(Value::Null);
        Some(Self {
            lines,
            frontmatter: 1..end,
            body: end + 1,
            yaml,
        })
    }

    fn text(&self, span: &Range<usize>) -> String {
        self.lines[span.clone()].concat()
    }
}

/// What a `sources:` entry points at.
fn entry_ids(entry: &Value) -> Vec<String> {
    match entry {
        Value::String(id) => vec![id.trim().to_string()],
        Value::Mapping(map) => map
            .iter()
            .filter_map(|(key, value)| Some((key.as_str()?, value.as_str()?)))
            .flat_map(|(key, value)| match key {
                "x-jarvis-message-id" | "messageId" | "message_id" | "source_message_id" => {
                    vec![value.trim().to_string()]
                }
                "resource" => uri_ids(value).collect(),
                _ => Vec::new(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn source_entries(yaml: &Value) -> &[Value] {
    yaml.get("sources")
        .and_then(Value::as_sequence)
        .map_or(&[], Vec::as_slice)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Heading,
    Bullet,
    Row,
    Definition,
    Other,
}

struct Block {
    kind: BlockKind,
    span: Range<usize>,
    section: Option<&'static str>,
    removable: bool,
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// The marker of a code block `line` opens or closes. A line with backticks
/// after its opening ones is inline code, as in Markdown.
fn fence(line: &str) -> Option<&'static str> {
    let line = line.trim_start();
    ["```", "~~~"].into_iter().find(|f| {
        line.strip_prefix(f)
            .is_some_and(|rest| *f == "~~~" || !rest.trim_start_matches('`').contains('`'))
    })
}

fn line_kind(line: &str) -> BlockKind {
    let t = line.trim_start();
    let hashes = t.len() - t.trim_start_matches('#').len();
    if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
        return BlockKind::Heading;
    }
    if t.starts_with('|') {
        return BlockKind::Row;
    }
    if t.starts_with("[^") && t.contains("]:") && definition_label(t).is_some() {
        return BlockKind::Definition;
    }
    let digits = t.len() - t.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let marker = ["- ", "* ", "+ "].iter().any(|m| t.starts_with(m))
        || (1..=9).contains(&digits) && [". ", ") "].iter().any(|m| t[digits..].starts_with(m));
    if marker {
        BlockKind::Bullet
    } else {
        BlockKind::Other
    }
}

fn definition_label(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix("[^")?;
    let end = rest.find(']')?;
    rest[end..].starts_with("]:").then(|| &rest[..end])
}

fn section_name(heading: &str) -> Option<&'static str> {
    let name = heading.trim().trim_start_matches('#').trim();
    SECTIONS
        .iter()
        .find(|s| s.eq_ignore_ascii_case(name))
        .copied()
}

fn blocks(page: &Page<'_>) -> Vec<Block> {
    let lines = &page.lines;
    let blank = |i: usize| lines[i].trim().is_empty();
    let mut out = Vec::new();
    let mut section = None;
    let mut i = page.body;
    while i < lines.len() {
        if blank(i) {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        if let Some(mark) = fence(lines[start]) {
            while i < lines.len() && !lines[i].trim_start().starts_with(mark) {
                i += 1;
            }
            // Without a closing line the block swallowed the rest of the page.
            let closed = i < lines.len();
            i = (i + 1).min(lines.len());
            out.push(Block {
                kind: BlockKind::Other,
                span: start..i,
                section,
                removable: closed,
            });
            continue;
        }
        let kind = line_kind(lines[start]);
        let mut removable = true;
        match kind {
            BlockKind::Heading => {
                section = section_name(lines[start]);
                removable = false;
            }
            BlockKind::Row => {
                // Not a table's header or its `|---|` line.
                let ruler = |i: usize| {
                    lines.get(i).is_some_and(|l| {
                        l.contains("--") && l.trim().chars().all(|c| "|-: ".contains(c))
                    })
                };
                removable = !ruler(start) && !ruler(i);
            }
            _ => {
                while i < lines.len()
                    && !blank(i)
                    && fence(lines[i]).is_none()
                    && line_kind(lines[i]) == BlockKind::Other
                {
                    i += 1;
                }
            }
        }
        if kind == BlockKind::Bullet {
            // Anything indented under the bullet would lose its parent.
            let next = (i..lines.len()).find(|&n| !blank(n));
            removable = next.is_none_or(|n| indent(lines[n]) <= indent(lines[start]));
        }
        out.push(Block {
            kind,
            span: start..i,
            section,
            removable,
        });
    }
    out
}

/// The line range of each entry of the top-level block list `key`. Empty for
/// any other YAML style.
fn list_items(page: &Page<'_>, key: &str) -> (usize, Vec<Range<usize>>) {
    let fm = page.frontmatter.clone();
    let Some(at) = fm
        .clone()
        .find(|&i| page.lines[i].trim_end() == format!("{key}:"))
    else {
        let at = fm
            .clone()
            .find(|&i| page.lines[i].starts_with(&format!("{key}:")));
        return (at.unwrap_or(fm.start), Vec::new());
    };
    let mut items: Vec<Range<usize>> = Vec::new();
    let mut depth = None;
    for i in at + 1..fm.end {
        let line = page.lines[i];
        let is_item = line.trim_start().starts_with("- ");
        if is_item && *depth.get_or_insert(indent(line)) == indent(line) {
            items.push(i..i + 1);
        } else if indent(line) > depth.unwrap_or(0) && !items.is_empty() {
            items.last_mut().expect("checked").end = i + 1;
        } else {
            break;
        }
    }
    (at, items)
}

fn field_claims(page: &Page<'_>, source: Source<'_>) -> Vec<Claim> {
    let mut out = Vec::new();
    for &key in FIELD_LISTS {
        let Some(entries) = page.yaml.get(key).and_then(Value::as_sequence) else {
            continue;
        };
        let (key_line, items) = list_items(page, key);
        for (n, entry) in entries.iter().enumerate() {
            let own = entry.get("source_message_id").and_then(Value::as_str);
            if !own.is_some_and(|id| source.is(id.trim())) {
                continue;
            }
            let item = items
                .get(n)
                .filter(|_| items.len() == entries.len())
                .cloned();
            // The only entry goes with its key: an empty `events:` is null.
            let span = item.map(|r| {
                if entries.len() == 1 {
                    key_line..r.end
                } else {
                    r
                }
            });
            let removable = span.as_ref().is_some_and(|span| {
                let mut expected = page.yaml.clone();
                if let Some(map) = expected.as_mapping_mut() {
                    if entries.len() == 1 {
                        map.remove(key);
                    } else if let Some(list) = map.get_mut(key).and_then(Value::as_sequence_mut) {
                        list.remove(n);
                    }
                }
                let left = page.text(&(page.frontmatter.start..span.start))
                    + &page.text(&(span.end..page.frontmatter.end));
                serde_yaml_ng::from_str::<Value>(&left).is_ok_and(|v| {
                    v == expected
                        || v.is_null() && expected.as_mapping().is_some_and(|m| m.is_empty())
                })
            });
            let text = match &span {
                Some(span) => page.text(span).trim_end().to_string(),
                None => serde_yaml_ng::to_string(entry).unwrap_or_default(),
            };
            out.push(Claim {
                kind: ClaimKind::Field,
                hash: claim_hash(
                    ClaimKind::Field,
                    &format!(
                        "{key}\n{}",
                        serde_yaml_ng::to_string(entry).unwrap_or_default()
                    ),
                ),
                section: None,
                line: match &span {
                    Some(span) if entries.len() > 1 => span.start + 1,
                    Some(span) => span.start + 2,
                    None => key_line + 1,
                },
                other_sources: 0,
                removable,
                text,
                spans: span.into_iter().collect(),
            });
        }
    }
    out
}

/// Footnote labels that stand for the source.
fn own_labels(page: &Page<'_>, blocks: &[Block], source: Source<'_>) -> BTreeSet<String> {
    let listed = source_entries(&page.yaml)
        .iter()
        .filter(|entry| entry_ids(entry).iter().any(|id| source.is(id)))
        .filter_map(|entry| Some(entry.get("id")?.as_str()?.to_string()));
    let defined = blocks
        .iter()
        .filter(|b| b.kind == BlockKind::Definition && source.cited_in(&page.text(&b.span)))
        .filter_map(|b| Some(definition_label(page.lines[b.span.start])?.to_string()));
    listed.chain(defined).collect()
}

/// Every claim on `page` that cites `source`, in page order. When the page
/// names the source but no claim does, one [`ClaimKind::Page`] entry.
pub fn find_claims(page: &str, source: Source<'_>) -> Vec<Claim> {
    let Some(parsed) = Page::parse(page) else {
        return page_claim(page, source, 0).into_iter().collect();
    };
    let blocks = blocks(&parsed);
    let labels = own_labels(&parsed, &blocks, source);
    let mut out = field_claims(&parsed, source);
    for block in &blocks {
        let raw = parsed.text(&block.span);
        let own = |cite: &String| match cite.strip_prefix('^') {
            Some(label) => labels.contains(label),
            None => source.is(cite),
        };
        let cited = citations(&raw);
        if block.kind == BlockKind::Definition || !(source.cited_in(&raw) || cited.iter().any(own))
        {
            continue;
        }
        let text = raw.trim().to_string();
        let hash = claim_hash(ClaimKind::Text, &text);
        if let Some(copy) = out.iter_mut().find(|c| c.hash == hash) {
            copy.spans.push(block.span.clone());
            copy.removable &= block.removable;
            continue;
        }
        let other_sources = cited.iter().filter(|c| !own(c)).count();
        out.push(Claim {
            kind: ClaimKind::Text,
            hash,
            section: block.section,
            line: block.span.start + 1,
            other_sources,
            // Text with other support may state facts the deleted source never
            // held. The owner can edit it, but one press must not take it all.
            removable: block.removable && other_sources == 0,
            text,
            spans: vec![block.span.clone()],
        });
    }
    if out.is_empty() {
        let others = source_entries(&parsed.yaml)
            .iter()
            .filter(|entry| !entry_ids(entry).iter().any(|id| source.is(id)))
            .count();
        out.extend(page_claim(page, source, others));
    }
    out
}

fn page_claim(page: &str, source: Source<'_>, other_sources: usize) -> Option<Claim> {
    let line = page.lines().position(|l| source.cited_in(l))?;
    Some(Claim {
        kind: ClaimKind::Page,
        hash: claim_hash(ClaimKind::Page, ""),
        section: None,
        line: line + 1,
        other_sources,
        removable: false,
        text: page.lines().nth(line)?.trim().to_string(),
        spans: Vec::new(),
    })
}

fn claim(page: &str, source: Source<'_>, hash: &str) -> Result<Claim, Refusal> {
    let mut claims = find_claims(page, source).into_iter();
    claims.find(|c| c.hash == hash).ok_or(Refusal::Missing)
}

/// `page` without the claim `hash`, nor the footnote definitions of the
/// source that nothing refers to any more.
pub fn remove_claim(page: &str, source: Source<'_>, hash: &str) -> Result<String, Refusal> {
    let claim = claim(page, source, hash)?;
    let parsed = Page::parse(page).ok_or(Refusal::NotRemovable)?;
    if !claim.removable || claim.spans.is_empty() {
        return Err(Refusal::NotRemovable);
    }
    let blocks = blocks(&parsed);
    let mut gone: BTreeSet<usize> = claim.spans.iter().cloned().flatten().collect();
    let still_used: BTreeSet<String> = blocks
        .iter()
        .filter(|b| b.kind != BlockKind::Definition && !gone.contains(&b.span.start))
        .flat_map(|b| {
            footnotes(&parsed.text(&b.span))
                .map(String::from)
                .collect::<Vec<_>>()
        })
        .collect();
    let labels = own_labels(&parsed, &blocks, source);
    let mut spans = claim.spans.clone();
    for block in blocks.iter().filter(|b| b.kind == BlockKind::Definition) {
        let label = definition_label(parsed.lines[block.span.start]).unwrap_or_default();
        if labels.contains(label)
            && claim.text.contains(&format!("[^{label}]"))
            && !still_used.contains(label)
        {
            spans.push(block.span.clone());
            gone.extend(block.span.clone());
        }
    }
    // A block between two blank lines takes one of them along.
    let blank = |i: usize| parsed.lines.get(i).is_none_or(|l| l.trim().is_empty());
    for span in spans.iter().filter(|s| s.start > parsed.body) {
        if blank(span.start - 1) && blank(span.end) {
            gone.insert(if span.end < parsed.lines.len() {
                span.end
            } else {
                span.start - 1
            });
        }
    }
    let kept = parsed
        .lines
        .iter()
        .enumerate()
        .filter(|(i, _)| !gone.contains(i));
    Ok(kept.map(|(_, line)| *line).collect())
}

/// `page` with the claim `hash` replaced by `text`, and the new claim's hash.
pub fn replace_claim(
    page: &str,
    source: Source<'_>,
    hash: &str,
    text: &str,
) -> Result<(String, String), Refusal> {
    let claim = claim(page, source, hash)?;
    if claim.kind != ClaimKind::Text {
        return Err(Refusal::NotEditable);
    }
    let text = text.trim();
    if text.is_empty() {
        return Err(Refusal::Empty);
    }
    let parsed = Page::parse(page).ok_or(Refusal::NotEditable)?;
    let mut out = String::with_capacity(page.len() + text.len());
    let mut i = 0;
    while i < parsed.lines.len() {
        let Some(span) = claim.spans.iter().find(|s| s.start == i) else {
            out.push_str(parsed.lines[i]);
            i += 1;
            continue;
        };
        out.push_str(&parsed.lines[i][..indent(parsed.lines[i])]);
        out.push_str(text);
        if parsed.lines[span.end - 1].ends_with('\n') {
            out.push('\n');
        }
        i = span.end;
    }
    Ok((out, claim_hash(ClaimKind::Text, text)))
}

#[cfg(test)]
#[path = "source_claims_tests.rs"]
mod tests;
