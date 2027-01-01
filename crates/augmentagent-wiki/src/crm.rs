//! Fill-blanks-only person-page upsert for CRM ingestion (#61, #62, #64).
//!
//! Three ingestion sources — LinkedIn 1st-degree connections, Google /
//! CardDAV contacts, and email-signature parsing — all need to merge
//! self-reported third-party facts into `wiki/people/<slug>.md` under one
//! **iron rule**: *never overwrite, never invent.* An empty wiki field may be
//! filled; a non-empty one is left exactly as the human (or a higher-trust
//! source) left it. Running any ingest twice is a no-op.
//!
//! This module is the single deterministic, unit-tested implementation of
//! that merge. It owns *only* the in-memory string transform — no IO, no LLM,
//! no network. Callers (`augmentagent-channel-linkedin`, `-contacts`,
//! `-email`) decide *what* to merge and *whether* to write; this decides
//! *how* a merge changes the page text and *whether anything changed*.
//!
//! Page model:
//!
//! - **YAML frontmatter** carries the machine-readable `identities:` block
//!   ([`crate::identity::Identities`]). We append missing identity keys there
//!   so [`IdentityIndex`](crate::identity::IdentityIndex) keeps resolving.
//! - **Markdown body** carries human-facing facts under headed sections. We
//!   maintain a `## Profile` section (Role / Company / LinkedIn URL /
//!   Connected / Phone / Address / Website) and a `## Source` provenance
//!   section. A key already present with a non-empty value is never touched.
//!
//! New stub pages get a minimal frontmatter (`kind: person`) + the two
//! sections so the very next [`IdentityIndex::build`] resolves them.

use std::collections::BTreeMap;

use serde_yaml_ng::{Mapping, Value};

use crate::normalize::normalize_identity;
use crate::tags::carry_classifier_tags;

/// One fill-blanks-only patch against a single person page.
///
/// Every field is "set only if the page has no value for it". `identities`
/// are merged into frontmatter; `profile` rows into the `## Profile` section;
/// `sources` are *appended* to `## Source` (provenance is additive — multiple
/// imports legitimately each leave a line, deduped on exact text).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersonPatch {
    /// Display name — only used when creating a brand-new stub (`name:` and
    /// the `# ` heading).
    pub display_name: Option<String>,
    /// `platform -> id` identity pairs for the frontmatter `identities:` map.
    /// `email` is multi-valued; everything else is single-valued (matches
    /// [`crate::identity::Identities`]).
    pub identities: Vec<(String, String)>,
    /// Ordered profile rows rendered as `- **Key:** value` under `## Profile`.
    /// Order is preserved for *new* keys; existing keys keep their position.
    pub profile: Vec<(String, String)>,
    /// Provenance lines appended to `## Source` (deduped on exact text).
    pub sources: Vec<String>,
}

impl PersonPatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = Some(name.into());
        self
    }

    /// Add an identity pair. `platform` is one of the keys
    /// [`crate::identity::Identities`] understands (`email`, `linkedin`,
    /// `discord`, `twitter`, `slack`, `whatsapp`, `instagram`, plus the
    /// CRM-only `phone` / `address`). Empty ids are dropped.
    ///
    /// Ids are stored normalized (#3183, [`stored_identity`]), so every writer
    /// puts one spelling of a number or address on disk.
    pub fn identity(mut self, platform: impl Into<String>, id: impl Into<String>) -> Self {
        let platform = platform.into();
        if let Some(id) = stored_identity(&platform, &id.into()) {
            self.identities.push((platform, id));
        }
        self
    }

    /// Add a profile row. Empty values are dropped (we never write a blank
    /// `- **Role:**` line — that would defeat fill-blanks detection).
    pub fn profile_row(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let value = value.into();
        if !value.trim().is_empty() {
            self.profile.push((key.into(), value));
        }
        self
    }

    /// Add an explicit affiliation fact from a matched social profile. Like
    /// all profile fields this fills only a missing `Affiliation` row.
    pub fn affiliation(self, value: impl Into<String>) -> Self {
        self.profile_row("Affiliation", value)
    }

    pub fn source(mut self, line: impl Into<String>) -> Self {
        let line = line.into();
        if !line.trim().is_empty() {
            self.sources.push(line);
        }
        self
    }

    /// True if the patch carries nothing to write.
    pub fn is_empty(&self) -> bool {
        self.identities.is_empty() && self.profile.is_empty() && self.sources.is_empty()
    }
}

/// The form an identity is written to a page in (#3183): its normalized
/// value ([`normalize_identity`]) when the platform has one, so phones are
/// E.164 and emails lowercase. An id that does not normalize (a short code, a
/// word where Discord has numbers) is dropped rather than stored as a lookup
/// key, and so is anything with a space in it: that is text from a message,
/// not a handle (#3296). WhatsApp JIDs are kept verbatim, because the channel
/// matches senders by JID; the index still sees `<n>@s.whatsapp.net` as a
/// phone. `address` is free text and keeps its trimmed value.
pub fn stored_identity(platform: &str, id: &str) -> Option<String> {
    let id = id.trim();
    match platform {
        "address" => (!id.is_empty()).then(|| id.to_string()),
        "whatsapp" => {
            (!id.is_empty() && !id.contains(char::is_whitespace)).then(|| id.to_string())
        }
        _ => {
            let key = normalize_identity(platform, id)?;
            (!key.value.contains(char::is_whitespace)).then_some(key.value)
        }
    }
}

/// What [`merge_person_page`] changed. The boolean `changed` gates whether the
/// caller writes the file at all (no-op merges must not churn git / mtime).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResult {
    /// The full new page text. Equal to the input when `!changed`.
    pub content: String,
    /// True iff at least one field/identity/source line was actually added.
    pub changed: bool,
    /// True iff there was no prior page (a stub was created).
    pub created: bool,
    /// Human-readable list of what was filled, for the dry-run JSON dump and
    /// the Discord summary card ("Role, Company, linkedin").
    pub filled: Vec<String>,
    /// True iff a stub was created for someone whose name is not known: it has
    /// no `name:`, and its heading is their handle (#3180).
    pub unnamed: bool,
}

/// Fill-blanks-only merge of `patch` into `existing` page text.
///
/// - `existing == None` → a fresh stub is created with frontmatter +
///   `## Profile` + `## Source`.
/// - A profile key already present with a non-empty value is **left
///   untouched** (even if `patch` carries a different value — we never
///   overwrite third-party self-reported data over the human's).
/// - An identity key already present in frontmatter is left untouched;
///   `email` is union-merged (multi-valued) but never deduped-away.
/// - `## Source` lines are appended unless the exact line already exists.
///
/// Idempotent: `merge(merge(p)) == merge(p)` and the second call reports
/// `changed == false`.
pub fn merge_person_page(existing: Option<&str>, patch: &PersonPatch) -> MergeResult {
    match existing {
        None => create_stub(patch),
        Some(src) => merge_into_existing(src, patch),
    }
}

/// The patch's display name when it names a person (#3180), on one line and
/// without control characters. `None` when the source only had a phone
/// number, an address, one of the handles, or a stand-in for "no name".
fn known_name(patch: &PersonPatch) -> Option<String> {
    let raw: String = patch
        .display_name
        .as_deref()?
        .chars()
        .filter(|c| c.is_whitespace() || !c.is_control())
        .collect();
    let name = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let one_word = !name.contains(' ');
    let is_handle = (one_word && name.contains('@'))
        || patch.identities.iter().any(|(_, id)| *id == name);
    let names_someone = name.chars().any(char::is_alphabetic)
        && !is_handle
        && !name.eq_ignore_ascii_case("unknown");
    names_someone.then_some(name)
}

fn create_stub(patch: &PersonPatch) -> MergeResult {
    let name = known_name(patch);
    let handle = patch.identities.iter().find(|(kind, _)| kind != "address");
    let heading = match (&name, handle) {
        (Some(name), _) => name.as_str(),
        (None, Some((_, handle))) => handle.as_str(),
        (None, None) => "No name yet",
    };

    let mut fm = String::from("---\nkind: person\n");
    if let Some(name) = &name {
        let quoted = name.replace('\\', "\\\\").replace('"', "\\\"");
        fm.push_str(&format!("name: \"{quoted}\"\n"));
    }
    if !patch.identities.is_empty() {
        fm.push_str("identities:\n");
        for (plat, id) in collapse_identities(&patch.identities) {
            if is_multi_valued(&plat) {
                fm.push_str(&format!("  {plat}:\n"));
                for e in id.split('\u{1f}') {
                    fm.push_str(&format!("    - {}\n", yaml_scalar(e)));
                }
            } else {
                fm.push_str(&format!("  {plat}: {}\n", yaml_scalar(&id)));
            }
        }
    }
    fm.push_str("---\n");

    let mut body = format!("\n# {heading}\n\n## Profile\n\n");
    let mut filled: Vec<String> = Vec::new();
    for (k, v) in dedupe_profile(&patch.profile) {
        body.push_str(&format!("- **{k}:** {v}\n"));
        filled.push(k);
    }
    body.push_str("\n## Source\n\n");
    for s in dedupe_preserve_order(&patch.sources) {
        body.push_str(&format!("- {s}\n"));
    }
    for (plat, _) in collapse_identities(&patch.identities) {
        filled.push(plat);
    }

    MergeResult {
        content: format!("{fm}{body}"),
        changed: true,
        created: true,
        filled,
        unnamed: name.is_none(),
    }
}

fn merge_into_existing(src: &str, patch: &PersonPatch) -> MergeResult {
    let mut filled: Vec<String> = Vec::new();

    // 1. Frontmatter identity merge (fill-blanks; email is union).
    let (mut page, fm_filled) = merge_frontmatter_identities(src, &patch.identities);
    filled.extend(fm_filled);

    // 2. `## Profile` rows — add only keys that are absent / blank.
    let (page2, prof_filled) = merge_section_rows(&page, "Profile", &patch.profile);
    page = page2;
    filled.extend(prof_filled);

    // 3. `## Source` provenance — append unseen lines.
    let (page3, src_added) = append_source_lines(&page, &patch.sources);
    page = page3;
    if src_added {
        filled.push("source".to_string());
    }

    let changed = page != src;
    MergeResult {
        content: page,
        changed,
        created: false,
        filled,
        unnamed: false,
    }
}

/// Identity platforms that are YAML lists in `schema/wiki-skill.md`
/// (`email: [..]`, `phone: [..]`, `imessage: [..]`). Everything else is a
/// scalar. Writer and reader (`identity::Identities`) must agree on this
/// set — a scalar written under a list key makes the whole page unparseable
/// and silently drops it from the identity index.
const MULTI_VALUED: &[&str] = &["email", "phone", "imessage", "whatsapp"];

fn is_multi_valued(platform: &str) -> bool {
    MULTI_VALUED.contains(&platform)
}

/// Collapse a `Vec<(platform,id)>` into ordered unique platforms. For the
/// multi-valued platforms we keep every distinct value joined by US
/// (`\u{1f}`) — an in-band separator that can't appear in an address or
/// phone — so the caller renders a YAML list. All other platforms keep the
/// first-seen value (single-valued).
fn collapse_identities(pairs: &[(String, String)]) -> Vec<(String, String)> {
    let mut order: Vec<String> = Vec::new();
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for (plat, id) in pairs {
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        if is_multi_valued(plat) {
            let entry = map.entry(plat.clone()).or_default();
            let already = entry.split('\u{1f}').any(|e| e.eq_ignore_ascii_case(id));
            if !already {
                if entry.is_empty() {
                    *entry = id.to_string();
                } else {
                    entry.push('\u{1f}');
                    entry.push_str(id);
                }
            }
        } else {
            map.entry(plat.clone()).or_insert_with(|| id.to_string());
        }
        if !order.contains(plat) {
            order.push(plat.clone());
        }
    }
    order
        .into_iter()
        .map(|p| {
            let v = map.get(&p).cloned().unwrap_or_default();
            (p, v)
        })
        .collect()
}

/// Merge identity pairs into the YAML frontmatter `identities:` block,
/// fill-blanks-only. Returns the new page + the list of platforms newly
/// added. Single-valued platforms already present are skipped; `email`
/// gains only addresses not already listed (case-insensitive).
fn merge_frontmatter_identities(
    src: &str,
    pairs: &[(String, String)],
) -> (String, Vec<String>) {
    if pairs.is_empty() {
        return (src.to_string(), Vec::new());
    }
    let collapsed = collapse_identities(pairs);

    let Some((fm_inner, close_off)) = split_frontmatter(src) else {
        // No frontmatter — synthesize a minimal one at the very top so the
        // identity index can resolve this page. Body is preserved verbatim.
        let mut fm = String::from("---\nkind: person\nidentities:\n");
        let mut added = Vec::new();
        for (plat, id) in &collapsed {
            if is_multi_valued(plat) {
                fm.push_str(&format!("  {plat}:\n"));
                for e in id.split('\u{1f}') {
                    fm.push_str(&format!("    - {}\n", yaml_scalar(e)));
                }
            } else {
                fm.push_str(&format!("  {plat}: {}\n", yaml_scalar(id)));
            }
            added.push(plat.clone());
        }
        fm.push_str("---\n");
        return (format!("{fm}{src}"), added);
    };

    let fm_inner = fm_inner.to_string();
    let mut added: Vec<String> = Vec::new();
    let mut new_lines: Vec<String> = Vec::new();

    let has_identities_key = fm_inner
        .lines()
        .any(|l| l.trim_end() == "identities:" || l.starts_with("identities:"));

    // List-valued keys already on the page are extended *in place* (a legacy
    // scalar, a flow list or a block list — whichever shape is there), so a
    // new value never lands after an unrelated key where it would be invalid
    // YAML. Absent keys and scalar keys are appended before the closing `---`.
    let mut fm_new = fm_inner.clone();
    for (plat, id) in &collapsed {
        if is_multi_valued(plat) {
            let existing = extract_list_values(&fm_new, plat);
            let fresh: Vec<String> = id
                .split('\u{1f}')
                .filter(|v| !existing.iter().any(|x| x.eq_ignore_ascii_case(v)))
                .map(str::to_string)
                .collect();
            if fresh.is_empty() {
                continue;
            }
            match extend_list_key(&fm_new, plat, &fresh) {
                Some(rewritten) => fm_new = rewritten,
                None => new_lines.push(format!("  {plat}: {}", flow_list(&fresh))),
            }
            added.push(plat.clone());
        } else if !identity_key_present(&fm_new, plat) {
            new_lines.push(format!("  {plat}: {}", yaml_scalar(id)));
            added.push(plat.clone());
        }
    }

    if fm_new == fm_inner && new_lines.is_empty() {
        return (src.to_string(), Vec::new());
    }

    if !new_lines.is_empty() {
        let mut block = new_lines.join("\n");
        block.push('\n');
        if has_identities_key {
            // Inside the block, not before the closing `---`: a top-level key
            // may follow it (`bump_updated` appends `updated:`), and an
            // indented line after that key is not valid YAML.
            fm_new.insert_str(identities_block_end(&fm_new), &block);
        } else {
            fm_new.push_str("identities:\n");
            fm_new.push_str(&block);
        }
    }

    let mut out = String::with_capacity(src.len() + fm_new.len());
    out.push_str("---\n");
    out.push_str(&fm_new);
    out.push_str(&src[close_off..]);
    (out, added)
}

/// Byte offset just past the last indented line of the `identities:` block.
fn identities_block_end(fm_inner: &str) -> usize {
    let mut offset = 0;
    let mut inside = false;
    for line in fm_inner.split_inclusive('\n') {
        if inside && !line.starts_with([' ', '\t']) {
            break;
        }
        inside |= line.starts_with("identities:");
        offset += line.len();
    }
    offset
}

/// `[a, b]` with each value YAML-quoted only when needed.
fn flow_list(values: &[String]) -> String {
    let items: Vec<String> = values.iter().map(|v| yaml_scalar(v)).collect();
    format!("[{}]", items.join(", "))
}

/// Add `fresh` values to the existing `key:` entry inside `fm_inner`,
/// touching only that key's lines. Handles every shape found on disk:
///
/// - block list (`key:` + `  - v` items) — items appended after the last one
/// - flow list (`key: [a, b]`) — rewritten as one flow list
/// - legacy scalar (`key: "+1…"`) — promoted to a flow list `[old, new]`
///
/// `None` when the key is absent; the caller appends a fresh list. The
/// trailing-newline state of `fm_inner` is preserved.
fn extend_list_key(fm_inner: &str, key: &str, fresh: &[String]) -> Option<String> {
    let lines: Vec<&str> = fm_inner.lines().collect();
    let head_idx = lines.iter().position(|l| {
        let t = l.trim_start();
        t == format!("{key}:") || t.starts_with(&format!("{key}: "))
    })?;
    let head = lines[head_idx];
    let indent = &head[..head.len() - head.trim_start().len()];
    let rest = head.trim_start()[key.len() + 1..].trim();

    let mut out: Vec<String> = lines[..head_idx].iter().map(|l| l.to_string()).collect();
    let mut resume = head_idx + 1;
    if rest.is_empty() {
        // Block list: keep the header and existing items, append after them.
        out.push(head.to_string());
        let mut item_indent = format!("{indent}  ");
        while resume < lines.len() {
            let l = lines[resume];
            let lead = &l[..l.len() - l.trim_start().len()];
            if lead.len() > indent.len() && l.trim_start().starts_with("- ") {
                item_indent = lead.to_string();
                out.push(l.to_string());
                resume += 1;
            } else {
                break;
            }
        }
        for v in fresh {
            out.push(format!("{item_indent}- {}", yaml_scalar(v)));
        }
    } else {
        let mut all: Vec<String> = if rest.starts_with('[') {
            split_flow_list(rest)
        } else {
            vec![unquote(rest).to_string()]
        };
        all.extend(fresh.iter().cloned());
        out.push(format!("{indent}{key}: {}", flow_list(&all)));
    }
    out.extend(lines[resume..].iter().map(|l| l.to_string()));

    let mut joined = out.join("\n");
    if fm_inner.ends_with('\n') {
        joined.push('\n');
    }
    Some(joined)
}

fn unquote(v: &str) -> &str {
    let v = v.trim();
    v.strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .or_else(|| v.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')))
        .unwrap_or(v)
}

fn split_flow_list(rest: &str) -> Vec<String> {
    rest.trim_matches(|c| c == '[' || c == ']')
        .split(',')
        .map(|part| unquote(part).to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

/// Split into `(frontmatter_inner, byte_offset_of_closing_delim)`.
/// Mirrors `migrate::split_frontmatter` but kept local so `crm` has no
/// intra-crate coupling to the migration tool.
fn split_frontmatter(page: &str) -> Option<(&str, usize)> {
    let rest = page.strip_prefix("---\n")?;
    let mut offset = 4;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end_matches('\n');
        if trimmed == "---" {
            let inner = &page[4..offset];
            return Some((inner, offset));
        }
        offset += line.len();
    }
    None
}

fn identity_key_present(fm_inner: &str, key: &str) -> bool {
    let prefix = format!("{key}:");
    fm_inner.lines().any(|l| {
        let t = l.trim_start();
        t == prefix || t.starts_with(&format!("{key}: "))
    })
}

/// Pull the existing values of a list-valued `key:` — block items
/// (`    - v`), an inline flow list (`key: [a, b]`) or a legacy bare scalar
/// (`key: "v"`, written before the key became a list).
fn extract_list_values(fm_inner: &str, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block = false;
    let prefix = format!("{key}:");
    for line in fm_inner.lines() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            if !rest.is_empty() && !rest.starts_with(' ') {
                // `keyword:` is a prefix of a longer key (`phone_home:`)
                in_block = false;
                continue;
            }
            let rest = rest.trim();
            if rest.starts_with('[') {
                out.extend(split_flow_list(rest));
                in_block = false;
            } else if rest.is_empty() {
                in_block = true;
            } else {
                out.push(unquote(rest).to_string());
                in_block = false;
            }
            continue;
        }
        if in_block {
            if let Some(item) = trimmed.strip_prefix("- ") {
                out.push(unquote(item).to_string());
            } else if !trimmed.is_empty() {
                in_block = false;
            }
        }
    }
    out
}

/// Result of [`merge_stub_into`]: the rewritten target page plus what moved.
#[derive(Debug)]
pub struct StubMergeResult {
    pub content: String,
    pub changed: bool,
    /// Platforms / sections the merge actually filled on the target.
    pub moved: Vec<String>,
    /// What the stub holds that `content` does not (#3656), by field or section name
    /// only: this reaches approval cards, so it never quotes the page. The
    /// caller must not delete the stub unless this is empty.
    pub left_behind: Vec<String>,
}

/// Fold an auto-created contact stub (`<name>_at_contact.md`, produced by the
/// contacts / iMessage backfills) into a canonical person page, as one pure
/// string transform. Moves every identity, the `## Profile` rows and the
/// `## Source` provenance lines via the same fill-blanks `merge_person_page`
/// path, and appends a `Merged from …` provenance line. An owner's `do_not_contact: true`
/// moves too, and is never cleared on the target.
///
/// Whatever else the stub holds is named in `left_behind`, and the caller must
/// then refuse. Deleting the stub file and repointing `identity_phone` are the
/// caller's IO (`person merge` in the CLI) — this module never touches disk.
///
/// Idempotent: applying twice reports `changed == false` the second time.
pub fn merge_stub_into(target_src: &str, stub_src: &str, stub_slug: &str) -> StubMergeResult {
    let mut patch = PersonPatch::new();
    if let Some((fm_inner, _)) = split_frontmatter(stub_src) {
        for plat in MULTI_VALUED.iter().chain(&["address"]) {
            for v in extract_list_values(fm_inner, plat) {
                patch = patch.identity(*plat, v);
            }
        }
    }
    let front = front_matter_map(stub_src).unwrap_or_default();
    for (plat, value) in front.get("identities").and_then(Value::as_mapping).into_iter().flatten() {
        let Some(plat) = plat.as_str().filter(|p| !MULTI_VALUED.contains(p) && *p != "address") else {
            continue;
        };
        let ids = value.as_sequence().map_or(std::slice::from_ref(value), Vec::as_slice);
        for id in ids.iter().filter_map(scalar) {
            patch = patch.identity(plat, id);
        }
    }
    for (section, line) in body_lines(stub_src) {
        if section == "## Profile" {
            if let Some((key, value)) = parse_row(line) {
                patch = patch.profile_row(key, value);
            }
        }
    }
    for line in source_lines(stub_src) {
        patch = patch.source(line);
    }
    patch = patch.source(format!("Merged from {stub_slug}.md (owner-approved)"));
    let r = merge_person_page(Some(target_src), &patch);
    let (mut content, mut moved) = (r.content, r.filled);
    if let Some(tagged) = carry_classifier_tags(&content, stub_src) {
        content = tagged;
        moved.push("tags".to_string());
    }
    if says_do_not_contact(stub_src) && !says_do_not_contact(&content) {
        content = set_do_not_contact(&content);
        moved.push(DO_NOT_CONTACT.to_string());
    }
    // The identity index reads such front matter, but nothing here does: it
    // would end up in the body, `do_not_contact` included.
    let left_behind = if [target_src, stub_src].iter().any(|p| p.starts_with("---\r\n")) {
        vec!["front matter with Windows line endings".to_string()]
    } else {
        lost_by_merge(stub_src, &content)
    };
    StubMergeResult {
        changed: content != target_src,
        left_behind,
        content,
        moved,
    }
}

const DO_NOT_CONTACT: &str = "do_not_contact";

/// Top-level keys that never hold up a merge (#3656): page bookkeeping, and
/// values the nightly jobs recompute for the surviving page. `updated` is
/// carried forward by the caller, and `tag_evidence` with its tags (capped per
/// tag). `tags` and the owner's `tags_user` are not here: they are checked.
const BOOKKEEPING_KEYS: &[&str] = &[
    "kind", "type", "key", "name", "created", "updated", "migrated", "strength",
    "tag_evidence", "tags_computed",
];

fn front_matter_map(page: &str) -> Option<Mapping> {
    match split_frontmatter(page) {
        Some((fm, _)) if !fm.trim().is_empty() => serde_yaml_ng::from_str(fm).ok(),
        _ => Some(Mapping::new()),
    }
}

/// Read as the send guard reads it: a YAML `true`, nothing looser.
fn says_do_not_contact(page: &str) -> bool {
    front_matter_map(page)
        .is_some_and(|fm| fm.get(DO_NOT_CONTACT).and_then(Value::as_bool) == Some(true))
}

fn set_do_not_contact(page: &str) -> String {
    let flag = format!("{DO_NOT_CONTACT}: true\n");
    let Some((fm, close_off)) = split_frontmatter(page) else {
        return format!("---\nkind: person\n{flag}---\n{page}");
    };
    let mut front: String = fm
        .split_inclusive('\n')
        .filter(|l| !l.starts_with("do_not_contact:"))
        .collect();
    front.push_str(&flag);
    format!("---\n{front}{}", &page[close_off..])
}

/// What `stub` says that `merged` does not. Checked against the merged text
/// rather than a list of what the merge copies, so a value the merge dropped
/// or garbled on the way counts too. Names only, never values: tags and body
/// text are private and this ends up on cards and in logs.
fn lost_by_merge(stub: &str, merged: &str) -> Vec<String> {
    let Some(from) = front_matter_map(stub) else {
        return vec!["front matter that does not parse".into()];
    };
    let Some(into) = front_matter_map(merged) else {
        return vec!["everything: the merged page's front matter would not parse".into()];
    };
    let mut lost: Vec<String> = Vec::new();
    for (key, value) in &from {
        let name = key.as_str().unwrap_or("a non-text key");
        let droppable = BOOKKEEPING_KEYS.contains(&name)
            || is_blank(value)
            || (name == DO_NOT_CONTACT && value.as_bool() == Some(false))
            || (name == "tags" && has_every_tag(into.get("tags"), value));
        if droppable || into.get(key) == Some(value) {
            continue;
        }
        match value.as_mapping() {
            Some(ids) if name == "identities" => lost.extend(lost_identities(ids, &into)),
            _ => lost.push(name.to_string()),
        }
    }

    let kept = body_lines(merged);
    for (section, line) in body_lines(stub) {
        let carried = match section {
            // An already-present Source line is deduped wherever it sits.
            "## Source" => kept.iter().any(|(_, l)| *l == line),
            _ => kept.contains(&(section, line)),
        };
        if carried {
            continue;
        }
        let what = match parse_row(line) {
            // The number itself is an identity; the row is a display copy.
            Some(("Phone", number)) if section == "## Profile" && holds(&into, "phone", number) => {
                continue
            }
            Some((key, _)) if section == "## Profile" => format!("Profile row `{key}`"),
            _ if section.is_empty() => "body text above the first section".into(),
            _ => format!("body text under `{section}`"),
        };
        if !lost.contains(&what) {
            lost.push(what);
        }
    }
    lost
}

fn has_every_tag(have: Option<&Value>, want: &Value) -> bool {
    let have = have.and_then(Value::as_sequence);
    want.as_sequence()
        .is_some_and(|want| want.iter().all(|tag| have.is_some_and(|have| have.contains(tag))))
}

fn lost_identities(ids: &Mapping, into: &Mapping) -> Vec<String> {
    ids.iter()
        .filter_map(|(platform, value)| {
            let platform = platform.as_str().unwrap_or("unnamed");
            let kept = match value {
                Value::Sequence(items) => {
                    items.iter().all(|v| scalar(v).is_some_and(|v| holds(into, platform, &v)))
                }
                v if is_blank(v) => true,
                v => scalar(v).is_some_and(|v| holds(into, platform, &v)),
            };
            (!kept).then(|| format!("{platform} identity"))
        })
        .collect()
}

/// True when `page`'s `identities:` lists `id` under `platform`, in any
/// spelling that normalizes the same.
fn holds(page: &Mapping, platform: &str, id: &str) -> bool {
    let same = |v: &Value| {
        scalar(v).is_some_and(|v| {
            let key = normalize_identity(platform, id);
            v == id.trim() || (key.is_some() && key == normalize_identity(platform, &v))
        })
    };
    match page.get("identities").and_then(|ids| ids.get(platform)) {
        Some(Value::Sequence(items)) => items.iter().any(same),
        Some(v) => same(v),
        None => false,
    }
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn is_blank(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.trim().is_empty(),
        Value::Sequence(s) => s.is_empty(),
        Value::Mapping(m) => m.is_empty(),
        _ => false,
    }
}

/// Every non-blank body line, trimmed, with the `## ` heading it sits under.
/// The headings themselves and the page's own `# Title` are left out.
fn body_lines(page: &str) -> Vec<(&str, &str)> {
    let body = split_frontmatter(page).map_or(page, |(_, off)| &page[off + "---".len()..]);
    let (mut section, mut titled) = ("", false);
    let mut out = Vec::new();
    for line in body.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !titled && section.is_empty() && line.starts_with("# ") {
            titled = true;
            continue;
        }
        if line.starts_with("## ") {
            section = line;
            continue;
        }
        out.push((section, line));
    }
    out
}

/// `- **Key:** value` as `(key, value)`.
fn parse_row(line: &str) -> Option<(&str, &str)> {
    let key = parse_row_key(line)?;
    Some((key, line.split_once(":**")?.1.trim()))
}

/// The `- …` items of a page's `## Source` section, without the bullet. Public
/// so a merge proposal can SHOW this provenance on its approval card (#927).
pub fn source_lines(page: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_source = false;
    for line in page.lines() {
        let t = line.trim();
        if t == "## Source" {
            in_source = true;
            continue;
        }
        if in_source {
            if t.starts_with("## ") {
                break;
            }
            if let Some(item) = t.strip_prefix("- ") {
                out.push(item.to_string());
            }
        }
    }
    out
}

/// The `(platform, value)` identity pairs a page carries for the list-valued
/// platforms (`MULTI_VALUED` — the only kind a contact stub ever holds). Public
/// so a merge proposal can SHOW who each side of the pair is (#968). A page
/// whose frontmatter doesn't parse yields an empty list rather than an error,
/// the same skip-don't-fail stance `IdentityIndex::build` takes: this feeds a
/// card's prose, and no amount of bad YAML may break the merge itself.
pub fn identity_summary(page: &str) -> Vec<(String, String)> {
    let Some((fm_inner, _)) = split_frontmatter(page) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for plat in MULTI_VALUED {
        for v in extract_list_values(fm_inner, plat) {
            out.push((plat.to_string(), v));
        }
    }
    out
}

/// Restore daemon-added list identities and top-level `sources` omitted by an
/// owner-wins rebase. Scalars and the markdown body remain untouched.
pub fn reconcile_rebased_page(base: Option<&str>, daemon: &str, rebased: &str) -> MergeResult {
    // A malformed rebased page is deliberately left alone: repairing it here
    // could rewrite owner content beyond the bounded list fields.
    if split_frontmatter(rebased).is_none() {
        return MergeResult {
            content: rebased.to_string(),
            changed: false,
            created: false,
            filled: Vec::new(),
            unnamed: false,
        };
    }

    let base_identities = base.map(identity_summary).unwrap_or_default();
    let rebased_identities = identity_summary(rebased);
    let mut patch = PersonPatch::new();
    for (platform, value) in identity_summary(daemon) {
        let in_base = base_identities.iter().any(|(p, v)| {
            p == &platform && v.eq_ignore_ascii_case(&value)
        });
        let in_rebased = rebased_identities.iter().any(|(p, v)| {
            p == &platform && v.eq_ignore_ascii_case(&value)
        });
        if !in_base && !in_rebased {
            patch = patch.identity(platform, value);
        }
    }
    let identities = merge_person_page(Some(rebased), &patch);

    let sources_of = |page: &str| {
        split_frontmatter(page).map_or_else(Vec::new, |(fm, _)| crate::page_sources::entries(fm))
    };
    let mut known: Vec<String> = base.map(sources_of).unwrap_or_default().into_iter()
        .chain(sources_of(&identities.content))
        .map(|source| source.id)
        .collect();
    let mut fresh_sources = sources_of(daemon);
    fresh_sources.retain(|source| {
        let fresh = !known.contains(&source.id);
        known.push(source.id.clone());
        fresh
    });
    let content = match split_frontmatter(&identities.content) {
        Some((fm, close_off)) if !fresh_sources.is_empty() => {
            match crate::page_sources::extend(fm, &fresh_sources) {
                Some(fm) => format!("---\n{fm}{}", &identities.content[close_off..]),
                None => identities.content.clone(),
            }
        }
        _ => identities.content.clone(),
    };
    let changed = content != rebased;
    let mut filled = identities.filled;
    if content != identities.content {
        filled.push("sources".to_string());
    }
    MergeResult {
        content,
        changed,
        created: false,
        filled,
        unnamed: false,
    }
}

/// YAML-quote a scalar only when it could be misparsed (`:` `#` leading `-`,
/// etc). Emails / urns / phone are safe bare in practice but we quote
/// defensively when in doubt.
fn yaml_scalar(s: &str) -> String {
    let needs = s.is_empty()
        || s.contains(": ")
        || s.contains(" #")
        // Leading `+` / `-` (phone numbers) — quoted so no YAML parser ever
        // coerces `+14155550100` toward a number-ish scalar.
        || s.starts_with(['-', '+', '?', '*', '&', '!', '@', '`', '"', '\'', '[', '{', '|', '>'])
        || s.contains('\n');
    if needs {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        s.to_string()
    }
}

/// Ensure a `## <heading>` section exists and contains a `- **Key:** value`
/// row for every key in `rows` that is *not already present with a non-empty
/// value*. Returns the new page + the list of keys actually added.
fn merge_section_rows(
    page: &str,
    heading: &str,
    rows: &[(String, String)],
) -> (String, Vec<String>) {
    if rows.is_empty() {
        return (page.to_string(), Vec::new());
    }
    let rows = dedupe_profile(rows);

    let header = format!("## {heading}");
    let mut added: Vec<String> = Vec::new();

    // Locate the section span: from the heading line to the next `## ` (or EOF).
    let lines: Vec<&str> = page.lines().collect();
    let sec_start = lines.iter().position(|l| l.trim_end() == header);

    let existing_keys: Vec<String> = if let Some(start) = sec_start {
        let mut keys = Vec::new();
        for l in &lines[start + 1..] {
            if l.starts_with("## ") {
                break;
            }
            if let Some(k) = parse_row_key(l) {
                keys.push(k.to_ascii_lowercase());
            }
        }
        keys
    } else {
        Vec::new()
    };

    let mut to_add: Vec<String> = Vec::new();
    for (k, v) in &rows {
        if !existing_keys.contains(&k.to_ascii_lowercase()) {
            to_add.push(format!("- **{k}:** {v}"));
            added.push(k.clone());
        }
    }
    if to_add.is_empty() {
        return (page.to_string(), Vec::new());
    }

    let new_page = match sec_start {
        Some(start) => {
            // Insert after the last existing row in the section (before the
            // blank line that precedes the next heading, or section end).
            let mut insert_at = start + 1;
            for (i, l) in lines.iter().enumerate().skip(start + 1) {
                if l.starts_with("## ") {
                    break;
                }
                if parse_row_key(l).is_some() {
                    insert_at = i + 1;
                }
            }
            let mut out: Vec<String> = lines[..insert_at].iter().map(|s| s.to_string()).collect();
            out.extend(to_add.iter().cloned());
            out.extend(lines[insert_at..].iter().map(|s| s.to_string()));
            join_preserving_trailing_nl(page, &out)
        }
        None => {
            // Append a fresh section at the end.
            let mut base = page.trim_end().to_string();
            base.push_str(&format!("\n\n{header}\n\n"));
            base.push_str(&to_add.join("\n"));
            base.push('\n');
            base
        }
    };
    (new_page, added)
}

/// Append every line in `sources` to a `## Source` section unless that exact
/// rendered bullet already exists anywhere in the page.
fn append_source_lines(page: &str, sources: &[String]) -> (String, bool) {
    if sources.is_empty() {
        return (page.to_string(), false);
    }
    let wanted = dedupe_preserve_order(sources);
    let to_add: Vec<String> = wanted
        .into_iter()
        .filter(|s| {
            let bullet = format!("- {s}");
            !page.lines().any(|l| l.trim_end() == bullet)
        })
        .collect();
    if to_add.is_empty() {
        return (page.to_string(), false);
    }

    let header = "## Source";
    let lines: Vec<&str> = page.lines().collect();
    let sec_start = lines.iter().position(|l| l.trim_end() == header);

    let new_page = match sec_start {
        Some(start) => {
            let mut insert_at = start + 1;
            for (i, l) in lines.iter().enumerate().skip(start + 1) {
                if l.starts_with("## ") {
                    break;
                }
                if l.trim_start().starts_with("- ") {
                    insert_at = i + 1;
                }
            }
            let mut out: Vec<String> =
                lines[..insert_at].iter().map(|s| s.to_string()).collect();
            for s in &to_add {
                out.push(format!("- {s}"));
            }
            out.extend(lines[insert_at..].iter().map(|s| s.to_string()));
            join_preserving_trailing_nl(page, &out)
        }
        None => {
            let mut base = page.trim_end().to_string();
            base.push_str("\n\n## Source\n\n");
            for s in &to_add {
                base.push_str(&format!("- {s}\n"));
            }
            base
        }
    };
    (new_page, true)
}

fn parse_row_key(line: &str) -> Option<&str> {
    let t = line.trim_start();
    let rest = t.strip_prefix("- **")?;
    let end = rest.find(":**")?;
    Some(rest[..end].trim())
}

fn dedupe_profile(rows: &[(String, String)]) -> Vec<(String, String)> {
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for (k, v) in rows {
        let lk = k.to_ascii_lowercase();
        if v.trim().is_empty() || seen.contains(&lk) {
            continue;
        }
        seen.push(lk);
        out.push((k.clone(), v.trim().to_string()));
    }
    out
}

fn dedupe_preserve_order(items: &[String]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for s in items {
        let s = s.trim().to_string();
        if s.is_empty() || seen.contains(&s) {
            continue;
        }
        seen.push(s.clone());
        out.push(s);
    }
    out
}

/// Re-join `lines` while restoring the original page's trailing-newline state
/// (`str::lines()` drops it).
fn join_preserving_trailing_nl(original: &str, lines: &[String]) -> String {
    let mut s = lines.join("\n");
    if original.ends_with('\n') {
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_store_identities_in_normalized_form() {
        let p = PersonPatch::new()
            .identity("phone", "(415) 555-0123")
            .identity("email", "Matt Elder <Matt@Example.com>")
            .identity("imessage", "+1 415 555 0123")
            .identity("whatsapp", " 14155550123@s.whatsapp.net ") // pii-ok synthetic
            .identity("instagram", "@Matt.Elder")
            .identity("linkedin", "urn:li:fsd_profile:ACoAAB")
            .identity("address", " 1 Main St ")
            .identity("phone", "29694")
            .identity("imessage", "72849");
        let got: Vec<(&str, &str)> =
            p.identities.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert_eq!(
            got,
            vec![
                ("phone", "+14155550123"),
                ("email", "matt@example.com"),
                ("imessage", "+14155550123"),
                ("whatsapp", "14155550123@s.whatsapp.net"), // pii-ok synthetic
                ("instagram", "matt.elder"),
                ("linkedin", "urn:li:fsd_profile:ACoAAB"),
                ("address", "1 Main St"),
            ],
            "short codes are dropped, JIDs and opaque ids kept verbatim"
        );
    }
    use crate::identity::IdentityIndex;
    use crate::layout::WikiLayout;

    #[test]
    fn creates_stub_with_sections_and_identities() {
        let patch = PersonPatch::new()
            .with_display_name("Jane Doe")
            .identity("linkedin", "jane-doe-123")
            .profile_row("Role", "Staff Engineer")
            .profile_row("Company", "Acme")
            .source("Imported from LinkedIn 1st-degree connections on 2026-05-18");
        let r = merge_person_page(None, &patch);
        assert!(r.created && r.changed);
        assert!(r.content.starts_with("---\nkind: person\n"));
        assert!(r.content.contains("linkedin: jane-doe-123"));
        assert!(r.content.contains("# Jane Doe"));
        assert!(r.content.contains("## Profile"));
        assert!(r.content.contains("- **Role:** Staff Engineer"));
        assert!(r.content.contains("- **Company:** Acme"));
        assert!(r.content.contains("## Source"));
        assert!(r
            .content
            .contains("- Imported from LinkedIn 1st-degree connections on 2026-05-18"));
    }

    #[test]
    fn idempotent_second_merge_is_noop() {
        let patch = PersonPatch::new()
            .with_display_name("Jane")
            .identity("linkedin", "jane-1")
            .profile_row("Role", "Eng")
            .source("Imported from LinkedIn on 2026-05-18");
        let first = merge_person_page(None, &patch);
        let second = merge_person_page(Some(&first.content), &patch);
        assert!(!second.changed, "second merge must be a no-op");
        assert_eq!(second.content, first.content);
        assert!(second.filled.is_empty());
    }

    #[test]
    fn never_overwrites_existing_profile_value() {
        let existing = "---\nkind: person\n---\n\n# Jane\n\n## Profile\n\n- **Role:** Founder\n\n## Source\n\n";
        let patch = PersonPatch::new().profile_row("Role", "Intern");
        let r = merge_person_page(Some(existing), &patch);
        assert!(!r.changed);
        assert!(r.content.contains("- **Role:** Founder"));
        assert!(!r.content.contains("Intern"));
    }

    #[test]
    fn fills_only_missing_profile_row() {
        let existing = "---\nkind: person\n---\n\n# Jane\n\n## Profile\n\n- **Role:** Founder\n";
        let patch = PersonPatch::new()
            .profile_row("Role", "Intern")
            .profile_row("Company", "Acme");
        let r = merge_person_page(Some(existing), &patch);
        assert!(r.changed);
        assert!(r.content.contains("- **Role:** Founder"));
        assert!(r.content.contains("- **Company:** Acme"));
        assert_eq!(r.filled, vec!["Company".to_string()]);
    }

    #[test]
    fn frontmatter_identity_fill_blanks_only() {
        let existing = "---\nkind: person\nidentities:\n  linkedin: old-handle\n---\n\n# Jane\n";
        let patch = PersonPatch::new()
            .identity("linkedin", "new-handle")
            .identity("phone", "+14155550100");
        let r = merge_person_page(Some(existing), &patch);
        assert!(r.changed);
        // linkedin already present → untouched.
        assert!(r.content.contains("linkedin: old-handle"));
        assert!(!r.content.contains("new-handle"));
        // phone was blank → added, as a list (schema/wiki-skill.md).
        assert!(r.content.contains("  phone: [\"+14155550100\"]\n"), "{}", r.content);
    }

    #[test]
    fn email_identity_is_union_merged() {
        let existing = "---\nkind: person\nidentities:\n  email:\n    - a@x.example.com\n---\n\n# Jane\n";
        let patch = PersonPatch::new()
            .identity("email", "a@x.example.com")
            .identity("email", "b@y.example.com");
        let r = merge_person_page(Some(existing), &patch);
        assert!(r.changed);
        assert!(r.content.contains("- a@x.example.com"));
        assert!(r.content.contains("- b@y.example.com"));
        // a@x.example.com not duplicated.
        assert_eq!(r.content.matches("a@x.example.com").count(), 1);
    }

    #[test]
    fn synthesizes_frontmatter_when_absent() {
        let existing = "# Jane\n\nSome notes.\n";
        let patch = PersonPatch::new().identity("linkedin", "jane-9");
        let r = merge_person_page(Some(existing), &patch);
        assert!(r.changed);
        assert!(r.content.starts_with("---\nkind: person\nidentities:\n"));
        assert!(r.content.contains("linkedin: jane-9"));
        assert!(r.content.contains("Some notes."));
    }

    #[test]
    fn appends_source_lines_dedup() {
        let existing = "---\nkind: person\n---\n\n# Jane\n\n## Source\n\n- Imported from LinkedIn on 2026-01-01\n";
        let patch = PersonPatch::new()
            .source("Imported from LinkedIn on 2026-01-01")
            .source("Imported from Google Contacts on 2026-05-18");
        let r = merge_person_page(Some(existing), &patch);
        assert!(r.changed);
        assert_eq!(
            r.content
                .matches("Imported from LinkedIn on 2026-01-01")
                .count(),
            1
        );
        assert!(r
            .content
            .contains("- Imported from Google Contacts on 2026-05-18"));
    }

    #[test]
    fn creates_profile_section_when_missing() {
        let existing = "---\nkind: person\n---\n\n# Jane\n\nFreeform note.\n";
        let patch = PersonPatch::new().profile_row("Phone", "+14155550100");
        let r = merge_person_page(Some(existing), &patch);
        assert!(r.changed);
        assert!(r.content.contains("## Profile"));
        assert!(r.content.contains("- **Phone:** +14155550100"));
        assert!(r.content.contains("Freeform note."));
    }

    #[test]
    fn empty_patch_never_changes() {
        let existing = "---\nkind: person\n---\n\n# Jane\n";
        let r = merge_person_page(Some(existing), &PersonPatch::new());
        assert!(!r.changed);
        assert_eq!(r.content, existing);
    }

    #[test]
    fn phone_and_imessage_stubs_are_lists_the_identity_index_can_read() {
        // Regression: the writer emitted `phone: "+1…"` while the reader
        // declares `Vec<String>`, so every page the iMessage backfill wrote
        // was skipped by the identity index with "expected a sequence".
        let patch = PersonPatch::new()
            .with_display_name("Nav")
            .identity("imessage", "+12012757410")
            .identity("phone", "+12012757410");
        let out = merge_person_page(None, &patch);
        assert!(
            out.content.contains("  imessage:\n    - \"+12012757410\"\n"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("  phone:\n    - \"+12012757410\"\n"),
            "{}",
            out.content
        );
        let dir = tempfile::TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        std::fs::create_dir_all(layout.people_dir()).unwrap();
        std::fs::write(layout.people_dir().join("nav.md"), &out.content).unwrap();
        let index = IdentityIndex::build(&layout).unwrap();
        assert_eq!(index.len(), 1, "page must parse");
        assert!(index.lookup("imessage", "+12012757410").is_some());
        assert!(index.lookup("phone", "+12012757410").is_some());
    }

    #[test]
    fn affiliation_fills_a_blank_without_replacing_existing_content() {
        let page = "# Person\n\n## Profile\n\n- **Affiliation:** Existing group\n";
        let patch = PersonPatch::new().affiliation("Profile company");
        let out = merge_person_page(Some(page), &patch);
        assert!(!out.changed);
        assert_eq!(out.content, page);
        let filled = merge_person_page(Some("# Person\n\n## Profile\n\n"), &patch);
        assert!(filled.content.contains("- **Affiliation:** Profile company"));
        assert!(!merge_person_page(Some(&filled.content), &patch).changed);
    }

    #[test]
    fn list_keys_are_extended_in_place_whatever_their_shape() {
        // flow list not last in the block, legacy scalar phone, block email
        let page = "---\nkind: person\nidentities:\n  email: [a@example.com]\n  phone: \"+15550001\"\n  linkedin: urn:li:1\n---\n\n# P\n";
        let patch = PersonPatch::new()
            .identity("email", "b@example.com")
            .identity("phone", "+15550002")
            .identity("imessage", "+15550002");
        let out = merge_person_page(Some(page), &patch);
        assert!(out.changed);
        assert!(out.content.contains("  email: [a@example.com, b@example.com]\n"), "{}", out.content);
        assert!(
            out.content.contains("  phone: [\"+15550001\", \"+15550002\"]\n"),
            "{}",
            out.content
        );
        assert!(out.content.contains("  linkedin: urn:li:1\n"), "{}", out.content);
        assert!(
            out.content.contains("  imessage: [\"+15550002\"]\n---\n"),
            "{}",
            out.content
        );
        // still valid YAML for the strict reader, and idempotent
        let dir = tempfile::TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        std::fs::create_dir_all(layout.people_dir()).unwrap();
        std::fs::write(layout.people_dir().join("p.md"), &out.content).unwrap();
        let index = IdentityIndex::build(&layout).unwrap();
        let hit = index.lookup("phone", "+15550001").expect("old phone kept");
        assert_eq!(hit.identities.phone, vec!["+15550001", "+15550002"]);
        assert_eq!(hit.identities.email, vec!["a@example.com", "b@example.com"]);
        let again = merge_person_page(Some(&out.content), &patch);
        assert!(!again.changed, "second merge must be a no-op:\n{}", again.content);
    }

    #[test]
    fn block_list_gets_items_appended_after_the_last_existing_item() {
        let page = "---\nkind: person\nidentities:\n  email:\n    - a@example.com\n  linkedin: urn:li:1\n---\n";
        let out = merge_person_page(Some(page), &PersonPatch::new().identity("email", "b@example.com"));
        assert_eq!(
            out.content,
            "---\nkind: person\nidentities:\n  email:\n    - a@example.com\n    - b@example.com\n  linkedin: urn:li:1\n---\n"
        );
    }

    #[test]
    fn stub_merge_moves_identities_and_sources_and_is_idempotent() {
        let target = "---\nkind: person\nkey: centra\nupdated: 2026-06-01\nidentities:\n  email: [org@example.com]\n---\n\n# Centra\n\n## Profile\n\n## Source\n\n- email thread\n";
        let stub = "---\nkind: person\nidentities:\n  imessage: [\"+12067598450\"]\n  phone: [\"+12067598450\"]\nupdated: 2026-08-25\n---\n\n# Landlord\n\n## Profile\n\n## Source\n\n- iMessage history: 23 messages through 2026-08-25 (SMS)\n";
        let r = merge_stub_into(target, stub, "landlord_at_contact");
        assert!(r.changed);
        assert!(r.content.contains("  imessage: [\"+12067598450\"]"), "{}", r.content);
        assert!(r.content.contains("  phone: [\"+12067598450\"]"), "{}", r.content);
        assert!(r.content.contains("email: [org@example.com]"), "target identity kept");
        assert!(r.content.contains("- iMessage history: 23 messages through 2026-08-25 (SMS)"));
        assert!(r.content.contains("- Merged from landlord_at_contact.md (owner-approved)"));
        assert!(r.content.contains("- email thread"), "target sources kept");
        // second application is a no-op
        let again = merge_stub_into(&r.content, stub, "landlord_at_contact");
        assert!(!again.changed, "must be idempotent:\n{}", again.content);
    }

    #[test]
    fn stub_merge_unions_into_existing_phone_list() {
        let target = "---\nkind: person\nidentities:\n  phone: [\"+15550001\"]\n---\n\n# P\n\n## Source\n";
        let stub = "---\nkind: person\nidentities:\n  phone: [\"+15550002\"]\n---\n\n# Q\n\n## Source\n";
        let r = merge_stub_into(target, stub, "q_at_contact");
        assert!(r.content.contains("  phone: [\"+15550001\", \"+15550002\"]"), "{}", r.content);
    }

    const CANON: &str = "---\nkind: person\nidentities:\n  phone: [\"+15550000001\"]\n---\n\n# Jane Doe\n\n## Source\n\n- email thread\n";

    /// A stub as the iMessage sync writes it, plus `extra` front matter / body.
    fn stub_with(front: &str, body: &str) -> String {
        format!(
            "---\nkind: person\nidentities:\n  imessage:\n    - \"+15550000001\"\n  phone:\n    - \"+15550000001\"\n{front}---\n\n# Jane\n\n## Profile\n\n\n## Source\n\n- iMessage history: 3 messages through 2026-08-25 (SMS)\n{body}"
        )
    }

    fn flagged(page: &str) -> bool {
        let dir = tempfile::TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        std::fs::create_dir_all(layout.people_dir()).unwrap();
        std::fs::write(layout.people_dir().join("p.md"), page).unwrap();
        let index = IdentityIndex::build(&layout).unwrap();
        assert_eq!(index.pages().len(), 1, "the merged page must still parse:\n{page}");
        index.pages()[0].do_not_contact
    }

    #[test]
    fn merge_keeps_do_not_contact_from_either_page() {
        let no = "do_not_contact: true\n";
        let set = |page: &str, line: &str| page.replacen("---\n\n#", &format!("{line}---\n\n#"), 1);
        for target in [
            CANON.to_string(),
            set(CANON, "do_not_contact: false\n"),
            set(CANON, no),
            "# Jane Doe\n\nNo front matter.\n".to_string(),
        ] {
            let r = merge_stub_into(&target, &stub_with(no, ""), "jane_at_contact");
            assert!(flagged(&r.content), "{}", r.content);
            assert_eq!(r.content.matches("do_not_contact").count(), 1, "{}", r.content);
            assert!(r.left_behind.is_empty(), "{:?}", r.left_behind);
        }
        // Neither an unflagged stub nor an explicit `false` clears the target.
        for front in ["", "do_not_contact: false\n"] {
            let r = merge_stub_into(&set(CANON, no), &stub_with(front, ""), "jane_at_contact");
            assert!(flagged(&r.content), "{}", r.content);
            assert!(r.left_behind.is_empty(), "{:?}", r.left_behind);
        }
        assert!(!flagged(&merge_stub_into(CANON, &stub_with("", ""), "j_at_contact").content));
    }

    #[test]
    fn stub_merge_names_everything_it_left_behind_without_quoting_it() {
        let cases = [
            ("aliases: [Janey]\n", "", "aliases"),
            ("household: [sam-doe]\n", "", "household"),
            ("tags_user: [romantic]\n", "", "tags_user"),
            ("cadence: weekly\n", "", "cadence"),
            ("close: true\n", "", "close"),
            ("sources: [m-1]\n", "", "sources"),
            // Not a YAML boolean, so no reader honours it; still not droppable.
            ("do_not_contact: \"yes\"\n", "", "do_not_contact"),
            ("", "\n## Commitments\n\n- owes a secret\n", "body text under `## Commitments`"),
            ("", "\nA loose secret.\n", "body text under `## Source`"),
        ];
        for (front, body, want) in cases {
            let r = merge_stub_into(CANON, &stub_with(front, body), "jane_at_contact");
            assert_eq!(r.left_behind, vec![want.to_string()], "{front}{body}");
        }
        // A short code is not stored as an identity (#3183), so it is a loss.
        let short = stub_with("", "").replacen("- \"+15550000001\"", "- \"29694\"", 1);
        assert_eq!(merge_stub_into(CANON, &short, "j_at_contact").left_behind, ["imessage identity"]);
        let above = stub_with("", "").replace("# Jane\n", "# Jane\n\nMet at a secret place.\n");
        assert_eq!(
            merge_stub_into(CANON, &above, "j_at_contact").left_behind,
            ["body text above the first section"]
        );
    }

    #[test]
    fn stub_merge_does_not_call_a_fact_the_target_already_has_lost() {
        let target = CANON.replace("---\n\n#", "tags_user: [friend]\n---\n\n#").replace("  phone:", "  linkedin: jane-doe\n  phone:");
        let stub = stub_with("tags_user: [friend]\ntags: []\n", "").replace("  phone:", "  linkedin: jane-doe\n  phone:");
        assert!(merge_stub_into(&target, &stub, "j_at_contact").left_behind.is_empty());
    }

    #[test]
    fn bookkeeping_differences_do_not_block_a_merge() {
        let front = "key: jane_at_contact\ntype: Person\nname: Janet D\ncreated: 2026-01-01\nupdated: 2026-08-25\nmigrated: 2026-06-01\ntags: [friend]\ntag_evidence:\n  friend: [\"m-1\"]\ntags_computed: 2026-08-01\nstrength:\n  score: 12\n  computed: 2026-08-01\n";
        let r = merge_stub_into(CANON, &stub_with(front, "\n## Tone\n\n## Commitments\n"), "j_at_contact");
        assert!(r.left_behind.is_empty(), "{:?}", r.left_behind);
    }

    /// The nightly job reads only recent messages, so a tag resting on older
    /// ones would not come back on its own: it moves with its evidence.
    #[test]
    fn stub_merge_carries_classifier_tags_and_their_evidence() {
        use crate::tags::PageTags;
        let front = "tags: [friend, romantic]\ntag_evidence:\n  friend: [\"m-1\"]\n  romantic: [\"m-2\", \"m-3\"]\ntags_computed: 2026-08-01\n";
        let own = "tags: [coworker, friend]\ntags_user: [family]\ntag_evidence:\n  coworker: [\"m-8\"]\n  friend: [\"m-9\"]\ntags_computed: 2026-08-20\n";
        let target = CANON.replace("---\n\n#", &format!("{own}---\n\n#"));
        let r = merge_stub_into(&target, &stub_with(front, ""), "jane_at_contact");
        assert!(r.left_behind.is_empty(), "{:?}", r.left_behind);
        let got = PageTags::from_page(&r.content);
        assert_eq!(got.tags, ["friend", "coworker", "romantic"]);
        assert_eq!(got.tag_evidence["friend"], ["m-9", "m-1"]);
        assert_eq!(got.tag_evidence["romantic"], ["m-2", "m-3"]);
        assert_eq!(got.tags_user, Some(vec!["family".to_string()]), "the owner's tags stand");
        assert_eq!(got.tags_computed.as_deref(), Some("2026-08-20"), "the target's own review");
        assert!(!merge_stub_into(&r.content, &stub_with(front, ""), "jane_at_contact").changed);
        // An untagged target stays unreviewed, so the job looks at it next.
        let r = merge_stub_into(CANON, &stub_with(front, ""), "jane_at_contact");
        assert_eq!(PageTags::from_page(&r.content).tags, ["friend", "romantic"]);
        assert_eq!(PageTags::from_page(&r.content).tags_computed, None);
        // Not in the classifier's vocabulary: someone else wrote it.
        let r = merge_stub_into(CANON, &stub_with("tags: [climber]\n", ""), "jane_at_contact");
        assert_eq!(r.left_behind, ["tags"]);
    }

    /// Rewriting the target's tags keeps vocabulary words only, so a target
    /// with any other tag is left alone and the merge refuses instead.
    #[test]
    fn stub_merge_never_drops_the_targets_own_tags() {
        let front = "tags: [friend]\ntag_evidence:\n  friend: [\"m-1\"]\n";
        for own in [
            "tags: [climber]\n",
            "tags: [climber, coworker]\ntag_evidence:\n  coworker: [\"m-8\"]\n",
            "tags: [coworker]\ntag_evidence:\n  climber: [\"m-8\"]\n",
        ] {
            let target = CANON.replace("---\n\n#", &format!("{own}---\n\n#"));
            let r = merge_stub_into(&target, &stub_with(front, ""), "jane_at_contact");
            assert!(r.content.contains(own), "{}", r.content);
            assert_eq!(r.left_behind, ["tags"], "{own}");
        }
        // Nothing to carry: the odd tag stays and nothing blocks the merge.
        let target = CANON.replace("---\n\n#", "tags: [climber, friend]\n---\n\n#");
        let r = merge_stub_into(&target, &stub_with("tags: [friend]\n", ""), "jane_at_contact");
        assert!(r.content.contains("tags: [climber, friend]\n"), "{}", r.content);
        assert!(r.left_behind.is_empty(), "{:?}", r.left_behind);
    }

    /// The identity index reads CRLF front matter and this module does not, so
    /// a merge would push a flag such as `do_not_contact` into the body.
    #[test]
    fn stub_merge_refuses_front_matter_with_windows_line_endings() {
        let flagged = CANON.replace("---\n\n#", "do_not_contact: true\n---\n\n#");
        let refused = ["front matter with Windows line endings"];
        let r = merge_stub_into(&flagged.replace('\n', "\r\n"), &stub_with("", ""), "j_at_contact");
        assert_eq!(r.left_behind, refused);
        let r = merge_stub_into(CANON, &stub_with("", "").replace('\n', "\r\n"), "j_at_contact");
        assert_eq!(r.left_behind, refused);
    }

    #[test]
    fn stub_merge_carries_every_other_identity_filling_blanks_only() {
        let ids = "  linkedin: jane-doe\n  discord: \"123456789012345678\"\n  telegram: [\"55501\"]\n  slack: U0001\n  phone:";
        let stub = stub_with("", "").replace("  phone:", ids);
        let r = merge_stub_into(CANON, &stub, "jane_at_contact");
        assert!(r.left_behind.is_empty(), "{:?}\n{}", r.left_behind, r.content);
        let keys = crate::identity::identity_keys(&r.content);
        for key in crate::identity::identity_keys(&stub) {
            assert!(keys.contains(&key), "{key} missing:\n{}", r.content);
        }
        assert!(!merge_stub_into(&r.content, &stub, "jane_at_contact").changed, "idempotent");
        // The target holds another account, or the stub two for a field that
        // is written as one: the value that did not fit is named.
        let own = CANON.replace("  phone:", "  linkedin: j-doe\n  phone:");
        let r = merge_stub_into(&own, &stub, "jane_at_contact");
        assert!(r.content.contains("  linkedin: j-doe\n"), "{}", r.content);
        assert_eq!(r.left_behind, ["linkedin identity"]);
        let two = stub.replace("[\"55501\"]", "[\"55501\", \"55502\"]");
        assert_eq!(merge_stub_into(CANON, &two, "j_at_contact").left_behind, ["telegram identity"]);
    }

    #[test]
    fn stub_merge_refuses_front_matter_it_cannot_read() {
        let broken = stub_with("aliases: [one,\n", "");
        assert_eq!(
            merge_stub_into(CANON, &broken, "j_at_contact").left_behind,
            ["front matter that does not parse"]
        );
        let bad_target = CANON.replace("kind: person\n", "kind: person\naliases: [one,\n");
        assert_eq!(
            merge_stub_into(&bad_target, &stub_with("", ""), "j_at_contact").left_behind,
            ["everything: the merged page's front matter would not parse"]
        );
    }

    #[test]
    fn merge_carries_profile_rows_without_overwriting() {
        let stub = merge_person_page(
            None,
            &PersonPatch::new()
                .with_display_name("Jane")
                .identity("phone", "+15550000002")
                .identity("address", "1 Main St, Anytown")
                .profile_row("Address", "1 Main St, Anytown")
                .profile_row("Company", "Acme")
                .profile_row("Phone", "+15550000002")
                .source("Imported from contacts on 2026-08-25"),
        )
        .content;
        let r = merge_stub_into(CANON, &stub, "jane_at_contact");
        assert!(r.left_behind.is_empty(), "{:?}", r.left_behind);
        assert!(r.content.contains("- **Company:** Acme"), "{}", r.content);
        assert!(r.content.contains("  address: 1 Main St, Anytown"), "{}", r.content);
        // The target's own rows win. A differing Phone row is not a loss (the
        // number is in `identities:`), a differing Company is.
        let own = CANON.replace("## Source", "## Profile\n\n- **Phone:** +15550000001\n- **Company:** Initech\n\n## Source");
        let r = merge_stub_into(&own, &stub, "jane_at_contact");
        assert!(r.content.contains("- **Company:** Initech") && !r.content.contains("** Acme"));
        assert_eq!(r.left_behind, ["Profile row `Company`"]);
    }

    /// `updated:` after `identities:` is what `bump_updated` leaves behind.
    #[test]
    fn new_identities_land_inside_a_block_that_is_not_last() {
        let page = "---\nkind: person\nidentities:\n  email: [a@example.com]\nupdated: 2026-08-26\n---\n\n# Jane\n";
        let r = merge_person_page(Some(page), &PersonPatch::new().identity("phone", "+15550000001"));
        assert!(
            r.content.contains("  email: [a@example.com]\n  phone: [\"+15550000001\"]\nupdated: 2026-08-26\n---"),
            "{}",
            r.content
        );
        assert!(!flagged(&r.content));
    }

    #[test]
    fn identity_summary_reads_every_list_shape_a_page_carries() {
        let page = "---\nkind: person\nidentities:\n  email:\n    - a@example.com\n    - b@example.com\n  phone: [\"+15550000001\"]\n  imessage: \"+15550000001\"\n  phone_home: \"+15550000009\"\n---\n\n# Jane\n";
        assert_eq!(
            identity_summary(page),
            vec![
                ("email".to_string(), "a@example.com".to_string()),
                ("email".to_string(), "b@example.com".to_string()),
                ("phone".to_string(), "+15550000001".to_string()),
                ("imessage".to_string(), "+15550000001".to_string()),
            ]
        );
        // Unparseable / absent front-matter is skipped, never fatal: this only
        // feeds a card's prose.
        assert!(identity_summary("# Jane\n\nno front-matter here\n").is_empty());
        assert!(identity_summary("---\nkind: person\nidentities:\n  phone: [\"+1\"]\n").is_empty());
    }

    #[test]
    fn whatsapp_identity_is_a_list_and_extends_in_place() {
        let patch = PersonPatch::new()
            .with_display_name("W")
            .identity("whatsapp", "1234567890@s.whatsapp.net");
        let out = merge_person_page(None, &patch);
        // second handle (a @lid alias) must union into the list, not be
        // dropped as an already-present single-valued key
        let more = merge_person_page(
            Some(&out.content),
            &PersonPatch::new().identity("whatsapp", "111222333444555@lid"),
        );
        assert!(more.changed, "second handle must be added:\n{}", more.content);
        let dir = tempfile::TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        std::fs::create_dir_all(layout.people_dir()).unwrap();
        std::fs::write(layout.people_dir().join("w.md"), &more.content).unwrap();
        let index = IdentityIndex::build(&layout).unwrap();
        assert_eq!(index.len(), 1, "page must parse:\n{}", more.content);
        assert!(index.lookup("whatsapp", "1234567890@s.whatsapp.net").is_some());
        assert!(index.lookup("whatsapp", "111222333444555@lid").is_some());
    }

    #[test]
    fn reconcile_readds_a_daemon_identity_dropped_by_owner_wins_rebase() {
        let base = "---\nkind: person\nsources: [base-source]\nidentities:\n  email: [a@x.example]\n---\n\n# Jane\n";
        let daemon = "---\nkind: person\nsources: [base-source, daemon-source]\nidentities:\n  email: [a@x.example, b@z.example]\n---\n\n# Jane\n";
        let rebased = "---\nkind: person\nsources: [base-source]\nidentities:\n  email: [a@y.example]\n---\n\n# Jane\n";

        let result = reconcile_rebased_page(Some(base), daemon, rebased);
        assert!(result.changed);
        assert!(result.content.contains("a@y.example"));
        assert!(result.content.contains("b@z.example"));
        assert!(result.content.contains("daemon-source"));
        assert!(!result.content.contains("a@x.example"));
    }

    #[test]
    fn reconcile_keeps_owner_scalars_and_deletions_and_is_idempotent() {
        let base = "---\nkind: person\nidentities:\n  phone: [\"+15550000001\"]\n  linkedin: owner-old\n---\n\n# Jane\n\nbody\n";
        let daemon = "---\nkind: person\nidentities:\n  phone: [\"+15550000001\"]\n  email: [daemon@example.test]\n  linkedin: daemon-change\n---\n\n# Jane\n\nbody\n";
        let rebased = "---\nkind: person\nidentities:\n  linkedin: owner-new\n---\n\n# Jane\n\nowner body\n";

        let result = reconcile_rebased_page(Some(base), daemon, rebased);
        assert!(result.changed);
        assert!(result.content.contains("daemon@example.test"));
        assert!(!result.content.contains("+15550000001"));
        assert!(result.content.contains("linkedin: owner-new"));
        assert!(result.content.ends_with("# Jane\n\nowner body\n"));
        let again = reconcile_rebased_page(Some(base), daemon, &result.content);
        assert!(!again.changed);
    }

    #[test]
    fn identity_index_resolves_created_stub() {
        let dir = tempfile::TempDir::new().unwrap();
        let layout = WikiLayout::new(dir.path().to_path_buf());
        std::fs::create_dir_all(layout.people_dir()).unwrap();
        let patch = PersonPatch::new()
            .with_display_name("Jane Doe")
            .identity("linkedin", "jane-doe-xyz");
        let r = merge_person_page(None, &patch);
        std::fs::write(layout.people_dir().join("jane.md"), &r.content).unwrap();
        let idx = IdentityIndex::build(&layout).unwrap();
        assert!(idx.lookup("linkedin", "jane-doe-xyz").is_some());
    }
}
