//! Reading and extending a page's top-level `sources:` list (#3660).
//!
//! The schema writes each entry as a map (`- id: …` with `resource:` lines
//! under it); older pages hold plain strings, in a block or a flow list. An
//! entry is moved as a whole and in the shape it was written in.

use serde_yaml_ng::Value;

/// One entry of the list.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SourceEntry {
    /// The map's `id`, or the text of a plain string.
    pub id: String,
    /// The entry as block-list lines, `- ` at column 0, newline-terminated.
    text: String,
}

/// The `sources:` key inside a front-matter block, as byte offsets.
struct Located<'a> {
    start: usize,
    end: usize,
    /// Indentation of the items when written as a block list.
    block_indent: Option<&'a str>,
    entries: Vec<SourceEntry>,
}

fn indent(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

fn is_item(line: &str) -> bool {
    let t = line.trim();
    t == "-" || t.starts_with("- ")
}

/// Lines from `sources:` to the next top-level key. `None` when the key is
/// absent or its value is not a list that can be read as YAML.
fn locate(fm: &str) -> Option<Located<'_>> {
    let mut start = None;
    let mut end = fm.len();
    let mut offset = 0;
    let mut lines: Vec<&str> = Vec::new();
    for line in fm.split_inclusive('\n') {
        if start.is_some() {
            let inside =
                line.trim().is_empty() || line.starts_with([' ', '\t', ']', '}']) || is_item(line);
            if !inside {
                end = offset;
                break;
            }
            lines.push(line);
        } else if line.starts_with("sources:") {
            start = Some(offset);
            lines.push(line);
        }
        offset += line.len();
    }
    let start = start?;
    // Blank lines before the next key belong to nobody.
    while lines.len() > 1 && lines.last().is_some_and(|l| l.trim().is_empty()) {
        end -= lines.pop()?.len();
    }

    let doc: Value = serde_yaml_ng::from_str(&fm[start..end]).ok()?;
    let values = match doc.get("sources")? {
        Value::Null => Vec::new(),
        Value::Sequence(items) => items.clone(),
        scalar => vec![scalar.clone()],
    };
    let first = lines.iter().skip(1).find(|l| !l.trim().is_empty());
    let block_indent = first.filter(|l| is_item(l)).map(|l| indent(l));
    let mut texts: Vec<String> = Vec::new();
    if let Some(own) = block_indent {
        for line in &lines[1..] {
            if is_item(line) && indent(line) == own {
                texts.push(String::new());
            }
            if let Some(text) = texts.last_mut() {
                text.push_str(
                    line.strip_prefix(own)
                        .unwrap_or(line)
                        .trim_end_matches('\n'),
                );
                text.push('\n');
            }
        }
    }
    if texts.len() != values.len() {
        texts = values.iter().map(render).collect();
    }
    let entries = values
        .iter()
        .zip(texts)
        .map(|(v, text)| SourceEntry { id: id_of(v), text });
    Some(Located {
        start,
        end,
        block_indent,
        entries: entries.collect(),
    })
}

fn render(entry: &Value) -> String {
    serde_yaml_ng::to_string(std::slice::from_ref(entry)).unwrap_or_default()
}

fn id_of(entry: &Value) -> String {
    match entry.get("id").unwrap_or(entry) {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        other => render(other).trim().to_string(),
    }
}

/// Every entry of the front matter's `sources:`; empty without a usable list.
pub(crate) fn entries(fm: &str) -> Vec<SourceEntry> {
    locate(fm).map(|l| l.entries).unwrap_or_default()
}

/// `fm` with `fresh` added after its last entry. The list keeps its own
/// indentation; a flow list becomes a block list. Bytes outside `sources:`
/// do not change. `None` when `sources:` exists but cannot be read, because
/// adding to it could only break the page further.
pub(crate) fn extend(fm: &str, fresh: &[SourceEntry]) -> Option<String> {
    let indented = |entries: &[SourceEntry], by: &str| -> String {
        entries
            .iter()
            .flat_map(|e| e.text.lines())
            .map(|l| {
                if l.is_empty() {
                    "\n".to_string()
                } else {
                    format!("{by}{l}\n")
                }
            })
            .collect()
    };
    let Some(found) = locate(fm) else {
        if fm.lines().any(|l| l.starts_with("sources:")) {
            return None;
        }
        let gap = if fm.is_empty() || fm.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        return Some(format!("{fm}{gap}sources:\n{}", indented(fresh, "  ")));
    };
    let (before, list, after) = (
        &fm[..found.start],
        &fm[found.start..found.end],
        &fm[found.end..],
    );
    Some(match found.block_indent {
        Some(own) => format!("{before}{list}{}{after}", indented(fresh, own)),
        None => format!(
            "{before}sources:\n{}{}{after}",
            indented(&found.entries, "  "),
            indented(fresh, "  ")
        ),
    })
}
