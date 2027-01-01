//! #2919 — what the tag classifier sees beyond a person's own direct messages.
//!
//! A relative is often identified in the owner's thread with another relative,
//! and a friend in a group chat. This gathers those traces: other wiki pages
//! that name the person, mentions in other conversations, the groups they
//! share with the owner, and their meetings and emails.
//!
//! Every line the classifier may cite carries its id, and only ids of lines
//! that fit under the size cap are returned, so the evidence rule in
//! [`crate::crm_tags::parse_answer`] keeps holding.

use std::collections::BTreeSet;
use std::path::Path;

use augmentagent_store::rusqlite::{params_from_iter, Connection, Row};
use augmentagent_store::Store;

use crate::crm_tags::{in_list, strip_tag_fields, Candidate};

/// Most characters all sections together may take in the prompt.
pub const MAX_CHARS: usize = 9_000;
/// Each of the four sections may use this much, so none crowds out another.
const SECTION_CHARS: usize = MAX_CHARS / 4;
const LINE_CHARS: usize = 300;
const MENTIONS: usize = 25;
/// Newest mentions looked at before picking [`MENTIONS`]: a common first name
/// has many, and one in a relative's thread says more.
const MENTION_POOL: usize = 200;
const GROUP_MESSAGES: usize = 30;
const GROUPS: usize = 5;
const MEMBERS: usize = 12;
const MEETINGS_AND_EMAILS: usize = 15;
const WIKI_LINES_PER_PAGE: usize = 3;

/// Text to add to the prompt, and the ids it shows.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Breadcrumbs {
    pub text: String,
    pub ids: BTreeSet<String>,
}

/// One wiki page, read once per run.
struct WikiPage {
    /// Path inside the wiki, `people/pat-doe.md`.
    rel: String,
    name: Option<String>,
    text: String,
}

/// The wiki's pages without their tag fields: no person's private tag may
/// reach the prompt about another person.
#[derive(Default)]
pub struct WikiText {
    pages: Vec<WikiPage>,
}

impl WikiText {
    pub fn load(root: &Path) -> Self {
        let mut pages = Vec::new();
        for dir in ["about", "people", "orgs", "projects", "threads"] {
            let Ok(entries) = std::fs::read_dir(root.join(dir)) else {
                continue;
            };
            for path in entries.flatten().map(|e| e.path()) {
                let Some(file) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !file.ends_with(".md") {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(&path) {
                    pages.push(WikiPage {
                        rel: format!("{dir}/{file}"),
                        name: augmentagent_wiki::crm_contacts::parse_contact(&path, &text)
                            .map(|c| c.name),
                        text: strip_tag_fields(&text),
                    });
                }
            }
        }
        pages.sort_by(|a, b| a.rel.cmp(&b.rel));
        Self { pages }
    }

    fn person(&self, slug: &str) -> Option<&WikiPage> {
        let rel = format!("people/{slug}.md");
        self.pages.iter().find(|p| p.rel == rel)
    }
}

/// How others refer to the person.
struct Names {
    full: Option<String>,
    first: Option<String>,
    surname: Option<String>,
    /// Aliases, addresses and phone numbers, as written.
    other: Vec<String>,
}

fn names(page: Option<&WikiPage>, aliases: &[String], handles: &[String]) -> Names {
    let name = page.and_then(|p| p.name.clone()).unwrap_or_default();
    let words: Vec<&str> = name.split_whitespace().collect();
    // Two letters are more often a word than a name.
    let usable = |w: &&str| w.chars().count() > 2;
    let mut other = aliases.to_vec();
    for handle in handles {
        if let Some(address) = handle.strip_prefix("email:") {
            other.push(address.to_string());
        } else if let Some(phone) = handle.strip_prefix("phone:+") {
            other.push(phone.to_string());
            if let Some(us) = phone.strip_prefix('1').filter(|d| d.len() == 10) {
                other.push(format!("{} {} {}", &us[..3], &us[3..6], &us[6..]));
            }
        }
    }
    Names {
        full: (words.len() > 1).then(|| words.join(" ")),
        first: words.first().filter(|w| usable(w)).map(|w| w.to_string()),
        surname: (words.len() > 1)
            .then(|| words[words.len() - 1])
            .filter(|w| usable(w))
            .map(str::to_string),
        other,
    }
}

/// Whether `text` holds `term` as whole words, in any case.
fn mentions(text: &str, term: &str) -> Option<usize> {
    let (text, term) = (text.to_lowercase(), term.to_lowercase());
    let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
    text.match_indices(&term).map(|(at, _)| at).find(|at| {
        edge(text[..*at].chars().next_back()) && edge(text[at + term.len()..].chars().next())
    })
}

fn clip(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(LINE_CHARS)
        .collect()
}

/// The part of a message around the first of `terms` it mentions.
fn around(text: &str, terms: &[&str]) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    // Lowercasing can change byte lengths, so count characters.
    let at = terms
        .iter()
        .find_map(|t| mentions(&flat, t))
        .map_or(0, |at| flat.to_lowercase()[..at].chars().count());
    let skip = at.saturating_sub(LINE_CHARS / 3);
    let part: String = flat.chars().skip(skip).take(LINE_CHARS).collect();
    if skip > 0 {
        format!("...{part}")
    } else {
        part
    }
}

/// A section under construction: lines are added until its budget is spent.
struct Section<'a> {
    out: &'a mut Breadcrumbs,
    title: &'static str,
    left: usize,
    open: bool,
}

impl<'a> Section<'a> {
    fn new(out: &'a mut Breadcrumbs, title: &'static str) -> Self {
        Self {
            out,
            title,
            left: SECTION_CHARS,
            open: false,
        }
    }

    fn line(&mut self, id: Option<&str>, text: &str) {
        let line = match id {
            Some(id) => format!("[{id}] {text}\n"),
            None => format!("{text}\n"),
        };
        let heading = if self.open {
            String::new()
        } else {
            format!("\n{}\n", self.title)
        };
        let size = line.chars().count() + heading.chars().count();
        if size > self.left {
            self.left = 0;
            return;
        }
        self.left -= size;
        self.open = true;
        self.out.text.push_str(&heading);
        self.out.text.push_str(&line);
        self.out.ids.extend(id.map(str::to_string));
    }
}

/// One stored message, with who wrote it and where.
struct Line {
    id: String,
    day: String,
    who: String,
    /// Page slug of the other party or sender, when known.
    person: Option<String>,
    title: String,
    subject: String,
    body: String,
}

const LINE_COLUMNS: &str = "mi.message_id, mi.ts_ms, mi.from_me, mp.person_key, \
     COALESCE(mi.sender_label, mi.sender_handle), COALESCE(mi.conversation_title, ''), \
     e.subject, substr(COALESCE(e.body, ''), 1, 20000)";

/// `mp` is the counterpart when the owner wrote, else the sender.
const LINE_JOINS: &str = "JOIN emails e ON e.messageId = mi.message_id \
     LEFT JOIN message_people mp ON mp.handle = \
       CASE WHEN mi.from_me = 1 THEN mi.counterpart_handle ELSE mi.sender_handle END";

fn read_line(r: &Row<'_>) -> augmentagent_store::rusqlite::Result<Line> {
    let person: Option<String> = r.get(3)?;
    let from_me: bool = r.get(2)?;
    let label: String = r.get(4)?;
    Ok(Line {
        id: r.get(0)?,
        day: chrono::DateTime::from_timestamp_millis(r.get(1)?)
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_default(),
        who: if from_me {
            "owner".into()
        } else {
            person.clone().unwrap_or(label)
        },
        person,
        title: r.get(5)?,
        subject: r.get(6)?,
        body: r.get(7)?,
    })
}

fn lines(
    c: &Connection,
    sql: &str,
    bound: &[String],
) -> augmentagent_store::rusqlite::Result<Vec<Line>> {
    c.prepare(sql)?
        .query_map(params_from_iter(bound), read_line)?
        .collect()
}

/// Everything found for `person`, capped at [`MAX_CHARS`].
pub fn gather(store: &Store, wiki: &WikiText, person: &Candidate) -> anyhow::Result<Breadcrumbs> {
    let mut out = Breadcrumbs::default();
    let own = wiki.person(&person.slug);
    let names = names(own, &person.aliases, &person.handles);
    let groups = store.with_conn(|c| shared_groups(c, &person.handles))?;
    let companions: BTreeSet<&str> = groups
        .iter()
        .flat_map(|g| g.members.iter().map(String::as_str))
        .collect();

    let related = wiki_lines(&mut out, wiki, person, &names, &companions);
    if person.handles.is_empty() {
        return Ok(out);
    }
    let found = store.with_conn(|c| mention_lines(c, &person.handles, &names))?;
    mention_section(&mut out, found, &names, &related);

    let (theirs, direct) = store.with_conn(|c| {
        let own = |kinds: &str, limit: usize| {
            let marks = in_list(person.handles.len(), 1);
            let sql = format!(
                "SELECT {LINE_COLUMNS} FROM message_index mi {LINE_JOINS} \
                  WHERE mi.conv_kind IN ({kinds}) AND mi.from_me = 0 \
                    AND mi.sender_handle IN ({marks}) \
                  ORDER BY mi.ts_ms DESC LIMIT {limit}"
            );
            lines(c, &sql, &person.handles)
        };
        Ok((
            own("'group'", GROUP_MESSAGES)?,
            own("'meeting', 'email'", MEETINGS_AND_EMAILS)?,
        ))
    })?;
    let mut section = Section::new(
        &mut out,
        "Their messages in group chats with the owner (newest first):",
    );
    if !theirs.is_empty() {
        for group in &groups {
            section.line(
                None,
                &format!(
                    "Group \"{}\": {}",
                    clip(&group.title),
                    group.members.join(", ")
                ),
            );
        }
    }
    for line in theirs {
        let text = format!(
            "{} in \"{}\": {}",
            line.day,
            clip(&line.title),
            clip(&line.body)
        );
        section.line(Some(&line.id), &text);
    }
    let mut section = Section::new(
        &mut out,
        "Meetings with them and emails from them (newest first):",
    );
    for line in direct {
        let text = format!("{} {}: {}", line.day, clip(&line.subject), clip(&line.body));
        section.line(Some(&line.id), &text);
    }
    Ok(out)
}

struct Group {
    title: String,
    /// Page slugs where known, else the name or handle in the chat.
    members: Vec<String>,
}

/// The groups the person wrote in most, with the others who wrote there.
fn shared_groups(
    c: &Connection,
    handles: &[String],
) -> augmentagent_store::rusqlite::Result<Vec<Group>> {
    if handles.is_empty() {
        return Ok(Vec::new());
    }
    let marks = in_list(handles.len(), 1);
    let ids: Vec<(String, String)> = c
        .prepare(&format!(
            "SELECT conversation_id, COALESCE(MAX(conversation_title), '') FROM message_index \
              WHERE conv_kind = 'group' AND from_me = 0 AND sender_handle IN ({marks}) \
              GROUP BY conversation_id ORDER BY COUNT(*) DESC, conversation_id LIMIT {GROUPS}"
        ))?
        .query_map(params_from_iter(handles), |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut members = c.prepare(&format!(
        "SELECT COALESCE(mp.person_key, mi.sender_label, mi.sender_handle) AS who \
           FROM message_index mi LEFT JOIN message_people mp ON mp.handle = mi.sender_handle \
          WHERE mi.conversation_id = ?1 AND mi.from_me = 0 \
          GROUP BY who ORDER BY COUNT(*) DESC, who LIMIT {MEMBERS}"
    ))?;
    ids.into_iter()
        .map(|(id, title)| {
            let members = members
                .query_map([id], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            Ok(Group { title, members })
        })
        .collect()
}

/// Lines of other pages that link to or name the person, and what is known
/// about people who share their surname and a group chat. Returns the slugs
/// of the people shown: their threads are the best place to look next.
fn wiki_lines(
    out: &mut Breadcrumbs,
    wiki: &WikiText,
    person: &Candidate,
    names: &Names,
    companions: &BTreeSet<&str>,
) -> BTreeSet<String> {
    let mut related = BTreeSet::new();
    let mut section = Section::new(out, "Other wiki pages that name them or may be family:");
    for page in &wiki.pages {
        let slug = page
            .rel
            .strip_prefix("people/")
            .and_then(|r| r.strip_suffix(".md"));
        if slug == Some(person.slug.as_str()) {
            continue;
        }
        // On the owner's own pages a first name is enough ("my brother Sam").
        let first = names
            .first
            .as_ref()
            .filter(|_| page.rel.starts_with("about/"));
        let named = |line: &&str| {
            mentions(line, &person.slug).is_some()
                || names
                    .full
                    .iter()
                    .chain(first)
                    .any(|n| mentions(line, n).is_some())
        };
        let mut found: Vec<&str> = page
            .text
            .lines()
            .filter(named)
            .take(WIKI_LINES_PER_PAGE)
            .collect();
        if found.is_empty() {
            let kin = slug.is_some_and(|s| companions.contains(s))
                && names.surname.as_ref().is_some_and(|surname| {
                    let last = page.name.as_ref().and_then(|n| n.split_whitespace().last());
                    last.is_some_and(|l| l.eq_ignore_ascii_case(surname))
                });
            if kin {
                let body = page.text.rsplit("\n---\n").next().unwrap_or("");
                let facts = body
                    .lines()
                    .filter(|l| !l.trim().is_empty() && !l.starts_with('#'));
                found = facts.take(WIKI_LINES_PER_PAGE).collect();
            }
        }
        for line in &found {
            section.line(Some(&format!("wiki:{}", page.rel)), &clip(line));
        }
        if !found.is_empty() {
            related.extend(slug.map(str::to_string));
        }
    }
    related
}

/// Messages by others, outside the person's own direct thread, that name them.
fn mention_lines(
    c: &Connection,
    handles: &[String],
    names: &Names,
) -> augmentagent_store::rusqlite::Result<Vec<Line>> {
    let terms: Vec<String> = names
        .first
        .iter()
        .chain(&names.full)
        .chain(&names.other)
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .map(|t| format!("\"{}\"", t.replace('"', " ")))
        .collect();
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let marks = in_list(handles.len(), 2);
    let sql = format!(
        "SELECT {LINE_COLUMNS} FROM message_fts JOIN message_index mi ON mi.rowid = message_fts.rowid \
           {LINE_JOINS} \
          WHERE message_fts MATCH ?1 AND mi.conv_kind IN ('dm', 'group') \
            AND COALESCE(mi.counterpart_handle, '') NOT IN ({marks}) \
            AND (mi.from_me = 1 OR mi.sender_handle NOT IN ({marks})) \
          ORDER BY mi.ts_ms DESC LIMIT {MENTION_POOL}"
    );
    let bound: Vec<String> = std::iter::once(format!("body : ({})", terms.join(" OR ")))
        .chain(handles.iter().cloned())
        .collect();
    lines(c, &sql, &bound)
}

fn mention_section(
    out: &mut Breadcrumbs,
    mut found: Vec<Line>,
    names: &Names,
    related: &BTreeSet<String>,
) {
    let terms: Vec<&str> = names
        .full
        .iter()
        .chain(&names.other)
        .chain(&names.first)
        .map(String::as_str)
        .collect();
    // The index stems words, so "sams" matches Sam: keep whole names only.
    let phone = |t: &&str| t.chars().all(|c| c.is_ascii_digit() || c == ' ');
    found.retain(|l| {
        terms.iter().any(|t| mentions(&l.body, t).is_some())
            || terms.iter().filter(|t| phone(t)).any(|t| {
                let digits = |s: &str| s.chars().filter(char::is_ascii_digit).collect::<String>();
                digits(&l.body).contains(&digits(t))
            })
    });
    found.sort_by_key(|l| !l.person.as_ref().is_some_and(|p| related.contains(p)));
    let mut section = Section::new(
        out,
        "Mentions in the owner's other conversations (may be someone else with the same name):",
    );
    for line in found.into_iter().take(MENTIONS) {
        let place = match (&line.person, line.who.as_str()) {
            (Some(person), "owner") => format!(" to {person}"),
            _ => String::new(),
        };
        let text = format!(
            "{} {}{place}: {}",
            line.day,
            line.who,
            around(&line.body, &terms)
        );
        section.line(Some(&line.id), &text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crm_tags::{candidates, run, TagRunOpts};
    use crate::reasoner::{Reasoner, ReasonerOpts};
    use augmentagent_store::rusqlite::params;
    use augmentagent_wiki::tags::PageTags;

    const T0: i64 = 1_764_288_000_000; // 2025-11-28T00:00:00Z
    const TODAY: &str = "2025-11-28";
    const SAM: &str = "phone:+15550000001";
    const KIT: &str = "phone:+15550000002";

    struct Fixture {
        dir: tempfile::TempDir,
        store: Store,
    }

    /// Sam, who the owner has only small talk with, and Kit.
    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        std::fs::create_dir_all(dir.path().join("wiki/people")).unwrap();
        std::fs::create_dir_all(dir.path().join("wiki/about")).unwrap();
        let f = Fixture { dir, store };
        f.page(
            "people/sam-doe.md",
            "---\nkind: person\nname: Sam Doe\n---\n# Sam Doe\n",
        );
        f.page(
            "people/kit-doe.md",
            "---\nkind: person\nname: Kit Doe\n---\n# Kit Doe\n",
        );
        for (handle, slug) in [(SAM, "sam-doe"), (KIT, "kit-doe")] {
            f.store
                .with_conn(|c| {
                    c.execute(
                        "INSERT INTO message_people(handle, person_key) VALUES (?1, ?2)",
                        [handle, slug],
                    )
                })
                .unwrap();
        }
        for i in 0..12 {
            f.message(&format!("sam-{i}"), "dm", SAM, i % 2 == 0, "ok, see you");
        }
        f
    }

    impl Fixture {
        fn wiki(&self) -> std::path::PathBuf {
            self.dir.path().join("wiki")
        }

        fn page(&self, rel: &str, text: &str) {
            std::fs::write(self.wiki().join(rel), text).unwrap();
        }

        /// A message with `other`, one conversation per kind and person; group
        /// messages share one conversation.
        fn message(&self, id: &str, kind: &str, other: &str, from_me: bool, body: &str) {
            let conversation = if kind == "group" {
                "group-1".into()
            } else {
                format!("{kind}-{other}")
            };
            let title = if kind == "group" { "Climbing crew" } else { "" };
            let sender = if from_me { "me" } else { other };
            self.store
                .with_conn(|c| {
                    let ts: i64 = T0 - 1_000_000
                        + c.query_row("SELECT COUNT(*) FROM emails", [], |r| r.get::<_, i64>(0))?;
                    c.execute(
                        "INSERT INTO emails(messageId, threadId, fromEmail, subject, body, receivedAt, \
                         firstSeenAt, platform, kind) VALUES (?1, ?2, ?3, 'Subject line', ?4, '2025-11-01', 1, 'imessage', ?5)",
                        params![id, conversation, sender, body, kind],
                    )?;
                    c.execute(
                        "INSERT INTO message_index(message_id, platform, conv_kind, conversation_id, \
                         conversation_title, sender_handle, counterpart_handle, from_me, ts_ms, has_attachment, \
                         extractor_version) VALUES (?1, 'imessage', ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 4)",
                        params![id, kind, conversation, title, sender, (kind != "group").then_some(other), from_me, ts],
                    )?;
                    c.execute(
                        "INSERT INTO message_fts(rowid, title, subject, body) \
                         SELECT rowid, '', '', ?2 FROM message_index WHERE message_id = ?1",
                        params![id, body],
                    )
                })
                .unwrap();
        }

        fn sam(&self) -> Candidate {
            let opts = TagRunOpts::default();
            let found = candidates(&self.store, &self.wiki(), T0, TODAY, &opts).unwrap();
            found.into_iter().find(|c| c.slug == "sam-doe").unwrap()
        }

        fn gather(&self) -> Breadcrumbs {
            gather(&self.store, &WikiText::load(&self.wiki()), &self.sam()).unwrap()
        }

        /// Runs the classifier with a model that answers `tag`, citing `id`.
        async fn tags_after(&self, tag: &str, id: &str) -> Vec<String> {
            struct Cites(String);
            #[async_trait::async_trait]
            impl Reasoner for Cites {
                async fn call(&self, _: &ReasonerOpts, _: &str) -> anyhow::Result<String> {
                    Ok(self.0.clone())
                }
            }
            let answer =
                serde_json::json!({"tags": [{"tag": tag, "confidence": 0.9, "evidence": [id]}]});
            let opts = TagRunOpts {
                apply: true,
                ..TagRunOpts::default()
            };
            run(
                &self.store,
                &Cites(answer.to_string()),
                &self.wiki(),
                &opts,
                T0,
                TODAY,
            )
            .await
            .unwrap();
            let page = std::fs::read_to_string(self.wiki().join("people/sam-doe.md")).unwrap();
            PageTags::from_page(&page).tags
        }
    }

    #[tokio::test]
    async fn relative_is_tagged_from_the_thread_with_another_relative() {
        let f = fixture();
        f.message(
            "kit-1",
            "dm",
            KIT,
            false,
            "Your brother Sam lands on Friday, can you pick him up?",
        );
        let crumbs = f.gather();
        assert!(crumbs.ids.contains("kit-1"), "{}", crumbs.text);
        assert!(
            crumbs.text.contains("kit-doe: Your brother Sam lands"),
            "{}",
            crumbs.text
        );
        assert_eq!(f.tags_after("family", "kit-1").await, ["family"]);
    }

    #[tokio::test]
    async fn friend_is_tagged_from_group_chat_evidence() {
        let f = fixture();
        f.message(
            "g-1",
            "group",
            SAM,
            false,
            "same wall as last week? dinner after",
        );
        f.message("g-2", "group", KIT, false, "in");
        let crumbs = f.gather();
        assert!(
            crumbs.text.contains("Climbing crew") && crumbs.text.contains("kit-doe"),
            "{}",
            crumbs.text
        );
        assert!(
            !crumbs.ids.contains("g-2"),
            "only their own messages are shown"
        );
        assert_eq!(f.tags_after("friend", "g-1").await, ["friend"]);
    }

    #[tokio::test]
    async fn an_id_that_was_not_shown_is_still_refused() {
        let f = fixture();
        f.message("kit-1", "dm", KIT, false, "nothing about anyone");
        assert!(f.tags_after("family", "kit-1").await.is_empty());
    }

    #[test]
    fn wiki_pages_that_name_them_are_shown_without_private_tags() {
        let f = fixture();
        f.page(
            "about/me.md",
            "# Me\n\n- My brother Sam lives in Oakland.\n- I like the same tea.\n",
        );
        f.page(
            "people/kit-doe.md",
            "---\nkind: person\nname: Kit Doe\ntags: [romantic]\n---\n# Kit Doe\n\n- Mother of [Sam](people/sam-doe.md).\n",
        );
        let crumbs = f.gather();
        assert!(
            crumbs
                .text
                .contains("[wiki:about/me.md] - My brother Sam lives"),
            "{}",
            crumbs.text
        );
        assert!(
            crumbs.text.contains("[wiki:people/kit-doe.md] - Mother of"),
            "{}",
            crumbs.text
        );
        assert!(
            !crumbs.text.contains("romantic") && !crumbs.text.contains("same tea"),
            "{}",
            crumbs.text
        );
        assert!(
            !crumbs.ids.contains("wiki:people/sam-doe.md"),
            "their own page is shown elsewhere"
        );
    }

    /// Same surname and a shared group: a lead worth showing, not a proof.
    #[test]
    fn same_surname_in_a_shared_group_is_shown() {
        let f = fixture();
        f.page("people/kit-doe.md", "---\nkind: person\nname: Kit Doe\n---\n# Kit Doe\n\n## Relationship\n\nThe owner's aunt.\n");
        assert!(!f.gather().text.contains("aunt"));
        f.message("g-1", "group", SAM, false, "hi");
        f.message("g-2", "group", KIT, false, "hi");
        let crumbs = f.gather();
        assert!(
            crumbs.text.contains("[wiki:people/kit-doe.md]") && crumbs.text.contains("aunt"),
            "{}",
            crumbs.text
        );
    }

    #[test]
    fn meetings_and_emails_are_listed_by_subject() {
        let f = fixture();
        f.message("ev-1", "meeting", SAM, false, "Attendees: Sam, Kit");
        f.message("em-1", "email", SAM, false, "The contract is attached.");
        let crumbs = f.gather();
        assert!(
            crumbs.ids.contains("ev-1") && crumbs.ids.contains("em-1"),
            "{}",
            crumbs.text
        );
        assert!(
            crumbs.text.contains("Subject line") && crumbs.text.contains("Attendees: Sam, Kit")
        );
    }

    #[test]
    fn size_is_capped_and_only_shown_ids_may_be_cited() {
        let f = fixture();
        for i in 0..60 {
            let long = format!("Sam {}", "word ".repeat(200));
            f.message(&format!("g-{i}"), "group", SAM, false, &long);
            f.message(&format!("k-{i}"), "dm", KIT, false, &long);
        }
        let crumbs = f.gather();
        assert!(
            crumbs.text.chars().count() <= MAX_CHARS,
            "{}",
            crumbs.text.chars().count()
        );
        assert!(!crumbs.ids.is_empty());
        for id in &crumbs.ids {
            assert!(crumbs.text.contains(&format!("[{id}] ")), "{id}");
        }
        // Both kinds got room.
        assert!(
            crumbs.ids.iter().any(|i| i.starts_with("g-"))
                && crumbs.ids.iter().any(|i| i.starts_with("k-"))
        );
    }

    #[test]
    fn a_name_inside_another_word_is_not_a_mention() {
        assert!(mentions("the same Samsung", "Sam").is_none());
        assert_eq!(mentions("ask Sam.", "sam"), Some(4));
        assert!(mentions("Sam's here", "Sam").is_some());
        assert!(
            around(&format!("{} Sam is my cousin", "x ".repeat(500)), &["Sam"])
                .contains("my cousin")
        );
    }
}
