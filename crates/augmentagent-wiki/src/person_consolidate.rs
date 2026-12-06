//! #3319 — fold `## Merged from <slug>` blocks back into a person page's own
//! sections.
//!
//! A merge that pasted the absorbed page's whole body under a
//! `## Merged from <slug>` heading leaves a page with two Identity sections,
//! two Relationship sections, the absorbed page's own `# Title`, and the same
//! bullet twice. [`consolidate_person_page`] puts such a page back into one
//! section per heading: the page's own text first, then whatever the absorbed
//! blocks add that it does not already say, identical paragraphs and bullets
//! once, empty absorbed sections dropped, and one `- Merged from <slug>` line
//! per block in `## Source`. Frontmatter is never touched. Lines inside code
//! fences are text, never headings. A page with nothing to fold comes back
//! byte for byte, so a second run changes nothing.

/// The consolidated page and what changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consolidated {
    pub content: String,
    pub changed: bool,
    /// Slugs of the `## Merged from` blocks that were folded in.
    pub folded: Vec<String>,
}

const MERGED_PREFIX: &str = "Merged from ";
/// Prose an absorbed page had above its first section goes here.
const LOOSE_TEXT_SECTION: &str = "Notes";

struct Section {
    heading: String,
    lines: Vec<String>,
    /// Came from a `## Merged from` block rather than the page itself.
    absorbed: bool,
}

pub fn consolidate_person_page(src: &str) -> Consolidated {
    let (frontmatter, body) = split_frontmatter(src);
    let (preamble, sections, folded) = parse(body);
    let mut seen = std::collections::HashSet::new();
    let duplicate_headings = sections.iter().any(|s| !seen.insert(key(&s.heading)));
    if folded.is_empty() && !duplicate_headings {
        return Consolidated { content: src.to_string(), changed: false, folded };
    }

    // Group by heading: the page's own sections in their order, then the
    // ones only absorbed blocks have, then `## Source` last.
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, (String, Vec<Vec<String>>, bool)> = Default::default();
    for s in &sections {
        let k = key(&s.heading);
        let entry = groups.entry(k.clone()).or_insert_with(|| {
            order.push(k.clone());
            (s.heading.clone(), Vec::new(), !s.absorbed)
        });
        entry.1.extend(blocks(&s.lines));
    }
    let mut order: Vec<String> = order
        .iter()
        .filter(|k| groups[*k].2 && *k != "source")
        .chain(order.iter().filter(|k| !groups[*k].2 && *k != "source"))
        .cloned()
        .collect();
    if !folded.is_empty() && !groups.contains_key("source") {
        groups.insert("source".into(), ("Source".into(), Vec::new(), false));
    }
    if groups.contains_key("source") {
        order.push("source".into());
    }
    if let Some(source) = groups.get_mut("source") {
        for slug in &folded {
            source.1.push(vec![format!("- {MERGED_PREFIX}{slug}")]);
        }
    }

    let mut out = String::from(frontmatter);
    let pre = trim_blank_edges(&preamble);
    if !pre.is_empty() {
        if body.starts_with('\n') {
            out.push('\n');
        }
        out.push_str(&pre.join("\n"));
        out.push('\n');
    }
    let mut first = pre.is_empty() && !body.starts_with('\n');
    for k in &order {
        let (heading, raw, own) = &groups[k];
        let merged = combine(raw);
        if merged.is_empty() && !own {
            continue;
        }
        if !first {
            out.push('\n');
        }
        first = false;
        out.push_str("## ");
        out.push_str(heading);
        out.push('\n');
        for b in &merged {
            out.push('\n');
            out.push_str(&b.join("\n"));
            out.push('\n');
        }
    }
    let changed = out != src;
    Consolidated { content: out, changed, folded }
}

/// `(frontmatter including its closing fence line, body)`.
fn split_frontmatter(src: &str) -> (&str, &str) {
    if let Some(rest) = src.strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---\n") {
            let cut = 4 + end + 5;
            return (&src[..cut], &src[cut..]);
        }
        if rest.ends_with("\n---") {
            return (src, "");
        }
    }
    ("", src)
}

fn is_fence(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with("```") || t.starts_with("~~~")
}

fn parse(body: &str) -> (Vec<String>, Vec<Section>, Vec<String>) {
    let mut preamble = Vec::new();
    let mut sections: Vec<Section> = Vec::new();
    let mut folded = Vec::new();
    let mut current: Option<Section> = None;
    let mut in_fence = false;
    // Inside a `## Merged from` block, before its first section.
    let mut absorbed_preamble = false;
    let mut absorbed = false;
    for line in body.lines() {
        if is_fence(line) {
            in_fence = !in_fence;
        } else if !in_fence {
            if let Some(h) = line.strip_prefix("## ") {
                let h = h.trim();
                if let Some(slug) = h.strip_prefix(MERGED_PREFIX) {
                    sections.extend(current.take());
                    folded.push(slug.trim().trim_end_matches(".md").to_string());
                    absorbed = true;
                    absorbed_preamble = true;
                    continue;
                }
                sections.extend(current.take());
                current = Some(Section { heading: h.to_string(), lines: Vec::new(), absorbed });
                absorbed_preamble = false;
                continue;
            }
            if absorbed_preamble {
                // The absorbed page's own `# Title` (and blank lines) go.
                if line.starts_with("# ") || line.trim().is_empty() {
                    continue;
                }
                current = Some(Section { heading: LOOSE_TEXT_SECTION.into(), lines: Vec::new(), absorbed: true });
                absorbed_preamble = false;
            }
        }
        match current.as_mut() {
            Some(s) => s.lines.push(line.to_string()),
            None => preamble.push(line.to_string()),
        }
    }
    sections.extend(current);
    (preamble, sections, folded)
}

fn key(heading: &str) -> String {
    heading.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// A section's content as blank-line-separated blocks; a code fence is one
/// block whatever it holds.
fn blocks(lines: &[String]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut cur: Vec<String> = Vec::new();
    let mut in_fence = false;
    for l in lines {
        if is_fence(l) {
            in_fence = !in_fence;
            cur.push(l.clone());
            continue;
        }
        if !in_fence && l.trim().is_empty() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        cur.push(l.clone());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn is_item(line: &str) -> bool {
    let t = line.trim_start();
    if t.starts_with("- ") || t.starts_with("* ") || t.starts_with("+ ") {
        return true;
    }
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && t[digits..].starts_with(". ")
}

fn is_list(block: &[String]) -> bool {
    block.first().is_some_and(|l| is_item(l) && !l.starts_with(' '))
}

/// A list block as items, each with its indented continuation lines.
fn items(block: &[String]) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    for l in block {
        if is_item(l) && !l.starts_with(' ') || out.is_empty() {
            out.push(vec![l.clone()]);
        } else {
            out.last_mut().unwrap().push(l.clone());
        }
    }
    out
}

fn norm(lines: &[String]) -> String {
    lines.iter().flat_map(|l| l.split_whitespace()).collect::<Vec<_>>().join(" ")
}

/// The blocks in order with repeats dropped: a paragraph once, a list item
/// once, and items that follow a list join it.
fn combine(raw: &[Vec<String>]) -> Vec<Vec<String>> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut last_is_list = false;
    for b in raw {
        if is_list(b) {
            let fresh: Vec<String> = items(b)
                .into_iter()
                .filter(|it| seen.insert(norm(it)))
                .flatten()
                .collect();
            if fresh.is_empty() {
                continue;
            }
            if last_is_list {
                out.last_mut().unwrap().extend(fresh);
            } else {
                out.push(fresh);
            }
            last_is_list = true;
        } else if seen.insert(norm(b)) {
            out.push(b.clone());
            last_is_list = false;
        }
    }
    out
}

fn trim_blank_edges(lines: &[String]) -> Vec<String> {
    let start = lines.iter().position(|l| !l.trim().is_empty()).unwrap_or(lines.len());
    let end = lines.iter().rposition(|l| !l.trim().is_empty()).map_or(start, |i| i + 1);
    lines[start..end].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FM: &str = "---\nkind: person\nname: Jane Doe\nidentities:\n  email: [\"jane@example.com\"]\n---\n";

    fn page(body: &str) -> String {
        format!("{FM}{body}")
    }

    /// #3319's reproduction: jdoe folded into jane-doe by pasting its body.
    #[test]
    fn folds_a_merged_block_into_the_canonical_sections() {
        let src = page(
            "\n# Jane Doe\n\n## Identity\n\nJane, a designer in Philadelphia.\n\n## Relationship\n\n- Friend from college\n\n## Source\n\n- iMessage history\n\n\
             ## Merged from jdoe\n\n# J Doe\n\n## Identity\n\nKnown as JD in group chats.\n\n## Relationship\n\n- Friend from college\n- Climbs on Thursdays\n\n## Profile\n\n\n## Source\n\n- iMessage history\n- Gmail thread\n",
        );
        let r = consolidate_person_page(&src);
        assert!(r.changed);
        assert_eq!(r.folded, vec!["jdoe".to_string()]);
        let out = r.content;
        assert!(out.starts_with(FM), "frontmatter untouched");
        assert_eq!(out.matches("## Identity").count(), 1, "{out}");
        assert_eq!(out.matches("## Relationship").count(), 1, "{out}");
        assert_eq!(out.matches("## Source").count(), 1, "{out}");
        assert!(!out.contains("## Merged from"), "{out}");
        assert!(!out.contains("# J Doe"), "the absorbed page's title is dropped: {out}");
        assert!(!out.contains("## Profile"), "an empty absorbed section is dropped: {out}");
        assert_eq!(out.matches("Friend from college").count(), 1, "identical bullets dedupe: {out}");
        assert!(out.contains("Known as JD in group chats."), "{out}");
        assert!(out.contains("- Climbs on Thursdays"), "{out}");
        assert!(out.contains("- Gmail thread"), "{out}");
        assert_eq!(out.matches("- iMessage history").count(), 1, "{out}");
        assert!(out.contains("- Merged from jdoe"), "a one-line provenance stays: {out}");
        assert!(out.contains("\n# Jane Doe\n"), "the canonical title stays: {out}");
        let identity = section(&out, "Identity");
        assert!(identity.find("Jane, a designer").unwrap() < identity.find("Known as JD").unwrap(), "canonical text first");
    }

    #[test]
    fn folds_many_blocks_and_keeps_section_order() {
        let mut body = String::from("\n# Jane Doe\n\n## Identity\n\nJane.\n\n## Tone\n\nWarm.\n");
        for i in 1..=7 {
            body.push_str(&format!("\n## Merged from dup-{i}\n\n## Identity\n\nAlias {i}.\n\n## Recent threads\n\n- thread {i}\n"));
        }
        let r = consolidate_person_page(&page(&body));
        assert_eq!(r.folded.len(), 7);
        let out = r.content;
        assert_eq!(out.matches("## Identity").count(), 1);
        assert_eq!(out.matches("## Recent threads").count(), 1);
        for i in 1..=7 {
            assert!(out.contains(&format!("Alias {i}.")), "{out}");
            assert!(out.contains(&format!("- Merged from dup-{i}")), "{out}");
        }
        let order: Vec<usize> = ["## Identity", "## Tone", "## Recent threads", "## Source"].iter().map(|h| out.find(h).unwrap()).collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "canonical sections first, new ones after, Source last: {out}");
    }

    #[test]
    fn merges_duplicate_sections_on_a_page_with_no_merged_block() {
        let src = page("\n## Identity\n\nA.\n\n## Relationship\n\n- x\n\n## Identity\n\nA.\n\nB.\n");
        let r = consolidate_person_page(&src);
        assert!(r.changed);
        assert!(r.folded.is_empty());
        assert_eq!(r.content.matches("## Identity").count(), 1);
        assert_eq!(r.content.matches("\nA.\n").count(), 1, "{}", r.content);
        assert!(r.content.contains("\nB.\n"));
    }

    #[test]
    fn a_clean_page_is_left_byte_for_byte() {
        let src = page("\n# Jane Doe\n\n## Identity\n\nJane.\n\n## Source\n\n- iMessage\n");
        let r = consolidate_person_page(&src);
        assert!(!r.changed);
        assert_eq!(r.content, src);
    }

    #[test]
    fn is_idempotent() {
        let src = page("\n## Identity\n\nA.\n\n## Merged from b\n\n## Identity\n\nB.\n\n## Notes\n\n- n\n");
        let once = consolidate_person_page(&src);
        let twice = consolidate_person_page(&once.content);
        assert!(!twice.changed, "{}", once.content);
        assert_eq!(twice.content, once.content);
    }

    #[test]
    fn headings_inside_code_fences_are_text() {
        let src = page("\n## Notes\n\n```\n## Merged from nope\n## Identity\n```\n\n## Merged from real\n\n## Notes\n\n- kept\n");
        let r = consolidate_person_page(&src);
        assert_eq!(r.folded, vec!["real".to_string()]);
        assert!(r.content.contains("```\n## Merged from nope\n## Identity\n```"), "{}", r.content);
        assert!(r.content.contains("- kept"));
    }

    #[test]
    fn a_page_without_frontmatter_still_consolidates() {
        let r = consolidate_person_page("## Identity\n\nA.\n\n## Merged from b\n\n## Identity\n\nB.\n");
        assert!(r.changed);
        assert_eq!(r.content.matches("## Identity").count(), 1);
    }

    #[test]
    fn source_goes_last_when_a_page_is_consolidated() {
        let src = page("\n## Identity\n\nA.\n\n## Source\n\n- iMessage\n\n## Access\n\nCode.\n\n## Merged from b\n\n## Tone\n\nWarm.\n");
        let out = consolidate_person_page(&src).content;
        let at = |h: &str| out.find(h).unwrap();
        assert!(at("## Identity") < at("## Access") && at("## Access") < at("## Tone") && at("## Tone") < at("## Source"), "{out}");
    }

    fn section<'a>(page: &'a str, name: &str) -> &'a str {
        let start = page.find(&format!("## {name}\n")).unwrap();
        let rest = &page[start + 3..];
        let end = rest.find("\n## ").map(|i| start + 3 + i).unwrap_or(page.len());
        &page[start..end]
    }
}
