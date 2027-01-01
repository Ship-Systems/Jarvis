//! `wiki people-audit` (#3050): which `people/` pages are not people.
//!
//! A dry-run report for the owner to review before any page moves. It reads
//! the wiki and the message index and changes neither. The [`apply`] module
//! acts on a list the owner reviewed.
//!
//! The rules lean towards keeping a page. One message from the owner, one
//! message in a chat or group, or any identity other than an email address
//! keeps it. A page nothing is known about is kept and counted, not proposed.
//!
//! Limit: the owner's own mail is only known as far as it was indexed or sent
//! after recipients began to be recorded, so an old correspondent can appear as
//! one-way. That is why this is a report.

use std::collections::BTreeMap;
use std::path::Path;

use augmentagent_store::Store;
use augmentagent_wiki::{IdentityIndex, PersonPage, WikiLayout};
use serde::Serialize;

use crate::ingest::automated_sender_note;

pub mod apply;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// The owner wrote to them, or they share a chat.
    Contact,
    /// `kind: org` under `people/`, or only automated or shared addresses.
    Organization,
    /// Email from them and never a message from the owner.
    OneWaySender,
    /// Named by a phone number or a messaging id only.
    Unnamed,
    /// Nothing to judge by.
    NoEvidence,
}

impl Class {
    pub fn proposal(self) -> &'static str {
        match self {
            Class::Contact | Class::NoEvidence => "keep",
            Class::Organization => "move to orgs/",
            Class::OneWaySender => "mark deprecated",
            Class::Unnamed => "name or deprecate",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Counts {
    /// 1:1 messages and mail from the owner.
    pub from_owner: i64,
    pub chat_in: i64,
    pub email_in: i64,
    pub group: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Row {
    pub slug: String,
    pub class: Class,
    pub proposal: &'static str,
    pub reason: &'static str,
    pub counts: Counts,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub dry_run: bool,
    pub pages: usize,
    pub by_class: BTreeMap<Class, usize>,
    /// Pages with a proposal other than `keep`.
    pub proposed: Vec<Row>,
}

/// Only digits, separators or a messaging id: `+15550100`, `1555…@lid`.
fn is_bare_handle(name: &str) -> bool {
    let local = name.split('@').next().unwrap_or(name);
    let digits = local.chars().filter(char::is_ascii_digit).count();
    digits >= 5 && !local.chars().any(char::is_alphabetic)
}

/// `owner_wrote` covers mail the owner sent that the index does not hold.
fn classify(page: &PersonPage, counts: &Counts, owner_wrote: bool) -> (Class, &'static str) {
    if counts.from_owner > 0 || owner_wrote {
        return (Class::Contact, "the owner wrote to them");
    }
    let name = page.name.as_deref().unwrap_or(&page.slug);
    if is_bare_handle(name) && is_bare_handle(&page.slug) {
        return (Class::Unnamed, "no name, only a number or id");
    }
    if counts.chat_in > 0 || counts.group > 0 {
        return (Class::Contact, "messages in a chat");
    }
    if page.close || page.do_not_contact || !page.household.is_empty() {
        return (Class::Contact, "marked by the owner");
    }
    let emails = &page.identities.email;
    if emails.is_empty() || page.keys.iter().any(|key| !emails.iter().any(|email| page_key_is_email(key, email))) {
        return (Class::NoEvidence, "an identity other than email, or none");
    }
    if emails.iter().all(|email| automated_sender_note("email", email).is_some()) {
        return (Class::Organization, "only automated or shared company addresses");
    }
    if counts.email_in > 0 {
        return (Class::OneWaySender, "email from them, never a message from the owner");
    }
    (Class::NoEvidence, "no messages indexed")
}

fn page_key_is_email(key: &augmentagent_wiki::IdentityKey, email: &str) -> bool {
    augmentagent_wiki::normalize_identity("email", email).as_ref() == Some(key)
}

fn message_counts(store: &Store) -> anyhow::Result<BTreeMap<String, Counts>> {
    Ok(store.with_conn(|c| {
        let mut stmt = c.prepare(
            "SELECT mp.person_key, \
             SUM(mi.from_me = 1 AND mi.conv_kind IN ('dm','email')), \
             SUM(mi.from_me = 0 AND mi.conv_kind = 'dm'), \
             SUM(mi.from_me = 0 AND mi.conv_kind = 'email'), \
             SUM(mi.conv_kind IN ('group','channel')) \
             FROM message_index mi JOIN message_people mp ON mp.handle = \
             CASE WHEN mi.from_me = 1 THEN mi.counterpart_handle ELSE mi.sender_handle END \
             GROUP BY mp.person_key",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get(0)?, Counts { from_owner: r.get(1)?, chat_in: r.get(2)?, email_in: r.get(3)?, group: r.get(4)? }))
        })?;
        rows.collect()
    })?)
}

/// Pages under `people/` that already say `kind: org`. The identity index
/// leaves them out.
fn org_pages(people: &Path) -> std::io::Result<Vec<String>> {
    let mut slugs = Vec::new();
    for entry in std::fs::read_dir(people)?.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Ok(page) = std::fs::read_to_string(&path) else { continue };
        let front = page.strip_prefix("---\n").and_then(|rest| rest.split_once("\n---")).map_or("", |(front, _)| front);
        let is = |key: &str, value: &str| front.lines().any(|l| l.split_once(':').is_some_and(|(k, v)| k == key && v.trim().trim_matches(['"', '\'']) == value));
        if is("kind", "org") && !is("status", "deprecated") {
            slugs.extend(path.file_stem().and_then(|s| s.to_str()).map(str::to_string));
        }
    }
    Ok(slugs)
}

pub fn audit(store: &Store, wiki_root: &Path) -> anyhow::Result<Report> {
    let layout = WikiLayout::new(wiki_root);
    anyhow::ensure!(layout.people_dir().is_dir(), "no people/ directory in {}", wiki_root.display());
    let index = IdentityIndex::build(&layout)?;
    let counts = message_counts(store)?;
    let mut rows = Vec::new();
    for page in index.pages() {
        let counts = counts.get(&page.slug).cloned().unwrap_or_default();
        let mut owner_wrote = false;
        for email in &page.identities.email {
            owner_wrote |= store.owner_sent_recipient("gmail", &email.trim().to_ascii_lowercase())?.is_some();
        }
        let (class, reason) = classify(page, &counts, owner_wrote);
        rows.push(Row { slug: page.slug.clone(), class, proposal: class.proposal(), reason, counts });
    }
    for slug in org_pages(&layout.people_dir())? {
        let class = Class::Organization;
        let counts = counts.get(&slug).cloned().unwrap_or_default();
        rows.push(Row { slug, class, proposal: class.proposal(), reason: "the page says kind: org", counts });
    }
    let mut by_class = BTreeMap::new();
    for row in &rows {
        *by_class.entry(row.class).or_insert(0) += 1;
    }
    let pages = rows.len();
    rows.retain(|row| row.proposal != "keep");
    rows.sort_by(|a, b| (a.class, &a.slug).cmp(&(b.class, &b.slug)));
    Ok(Report { dry_run: true, pages, by_class, proposed: rows })
}

impl Report {
    /// Counts only: safe to print where page names are not.
    pub fn summary(&self) -> String {
        let count = |class| self.by_class.get(&class).copied().unwrap_or(0);
        format!(
            "{} pages in people/: {} contacts, {} organizations, {} one-way senders, {} unnamed, {} without evidence. Nothing was changed.",
            self.pages, count(Class::Contact), count(Class::Organization), count(Class::OneWaySender), count(Class::Unnamed), count(Class::NoEvidence),
        )
    }

    pub fn markdown(&self) -> String {
        let mut out = format!("# People page audit (dry run)\n\n{}\n", self.summary());
        for class in [Class::Organization, Class::OneWaySender, Class::Unnamed] {
            let rows: Vec<&Row> = self.proposed.iter().filter(|r| r.class == class).collect();
            if rows.is_empty() {
                continue;
            }
            out.push_str(&format!("\n## {} ({})\n\n| Page | Why | Mail in |\n| --- | --- | --- |\n", class.proposal(), rows.len()));
            for r in rows {
                out.push_str(&format!("| {} | {} | {} |\n", r.slug.replace('|', "\\|"), r.reason, r.counts.email_in));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_store::rusqlite::params;

    pub(super) struct Fixture {
        pub dir: tempfile::TempDir,
        pub store: Store,
    }

    pub(super) fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("wiki/people")).unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        Fixture { dir, store }
    }

    impl Fixture {
        pub fn page(&self, slug: &str, front: &str) {
            let page = format!("---\n{front}---\n# {slug}\n\nSynthetic.\n");
            std::fs::write(self.dir.path().join(format!("wiki/people/{slug}.md")), page).unwrap();
        }
        pub fn person(&self, slug: &str, email: &str) {
            self.page(slug, &format!("kind: person\nidentities:\n  email: [\"{email}\"]\n"));
        }
        pub fn message(&self, slug: &str, kind: &str, from_me: bool) {
            let handle = format!("h:{slug}");
            self.store
                .with_conn(|c| {
                    c.execute("INSERT OR IGNORE INTO message_people(handle, person_key) VALUES (?1, ?2)", params![handle, slug])?;
                    let id = format!("{slug}-{kind}-{from_me}");
                    c.execute(
                        "INSERT INTO message_index(message_id, platform, conv_kind, conversation_id, sender_handle, \
                         counterpart_handle, from_me, ts_ms, has_attachment, extractor_version) VALUES (?1, 'x', ?2, 'c', ?3, ?4, ?5, 1, 0, 1)",
                        params![id, kind, if from_me { "owner" } else { &handle }, handle, from_me as i64],
                    )
                })
                .unwrap();
        }
        pub fn audit(&self) -> Report {
            audit(&self.store, &self.dir.path().join("wiki")).unwrap()
        }
        fn class(&self, slug: &str) -> Option<Class> {
            self.audit().proposed.iter().find(|r| r.slug == slug).map(|r| r.class)
        }
    }

    #[test]
    fn newsletters_organizations_and_bare_numbers_are_proposed() {
        let f = fixture();
        f.person("example-digest", "newsletter@example.com");
        f.person("cold-pitch", "sam@vendor.example");
        f.message("cold-pitch", "email", false);
        f.page("example-club", "kind: org\n");
        f.page("15550100999", "kind: person\nidentities:\n  whatsapp: [\"15550100999\"]\n");
        assert_eq!(f.class("example-digest"), Some(Class::Organization));
        assert_eq!(f.class("cold-pitch"), Some(Class::OneWaySender));
        assert_eq!(f.class("example-club"), Some(Class::Organization));
        assert_eq!(f.class("15550100999"), Some(Class::Unnamed));
    }

    #[test]
    fn a_page_with_two_way_messages_is_never_proposed() {
        let f = fixture();
        for (slug, kind) in [("mail-friend", "email"), ("chat-friend", "dm")] {
            f.person(slug, "newsletter@example.com");
            f.message(slug, kind, false);
            f.message(slug, kind, true);
        }
        // The owner wrote first and nobody answered.
        f.person("wrote-first", "info@example.org");
        f.message("wrote-first", "email", true);
        // A number the owner texts.
        f.page("15550100998", "identities:\n  imessage: [\"+15550100998\"]\n");
        f.message("15550100998", "dm", true);
        let report = f.audit();
        assert!(report.proposed.is_empty(), "{:?}", report.proposed);
        assert_eq!(report.by_class[&Class::Contact], 4);
    }

    #[test]
    fn mail_the_owner_sent_outside_the_index_keeps_the_page() {
        let f = fixture();
        f.person("old-client", "Pat@Client.example");
        f.message("old-client", "email", false);
        assert_eq!(f.class("old-client"), Some(Class::OneWaySender));
        f.store.record_owner_sent("gmail", "pat@client.example", 1).unwrap();
        assert_eq!(f.class("old-client"), None);
    }

    #[test]
    fn weak_evidence_keeps_the_page() {
        let f = fixture();
        f.page("met-once", "kind: person\n");
        f.page("linked", "identities:\n  email: [\"sales@example.com\"]\n  linkedin: linked-person\n");
        f.message("linked", "email", false);
        f.person("group-member", "x@example.com");
        f.message("group-member", "group", false);
        f.page("quiet-friend", "close: true\nidentities:\n  email: [\"y@example.com\"]\n");
        f.message("quiet-friend", "email", false);
        f.person("silent", "z@example.com");
        f.page("gone", "kind: org\nstatus: deprecated\n");
        let report = f.audit();
        assert!(report.proposed.is_empty(), "{:?}", report.proposed);
        assert_eq!(report.pages, 5);
    }

    #[test]
    fn the_report_changes_nothing_and_the_summary_names_nobody() {
        let f = fixture();
        f.person("cold-pitch", "sam@vendor.example");
        f.message("cold-pitch", "email", false);
        let path = f.dir.path().join("wiki/people/cold-pitch.md");
        let before = std::fs::read_to_string(&path).unwrap();
        let report = f.audit();
        assert!(report.dry_run);
        assert!(!report.summary().contains("cold-pitch"));
        assert!(report.markdown().contains("| cold-pitch | email from them, never a message from the owner | 1 |"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        assert!(audit(&f.store, &f.dir.path().join("elsewhere")).is_err());
    }

    #[test]
    fn a_number_is_only_unnamed_when_nothing_else_names_it() {
        for (name, bare) in [("+1 215-555-0199", true), ("12155550199@s.whatsapp.net", true), ("Unit 42", false), ("1234", false), ("Sam", false)] {
            assert_eq!(is_bare_handle(name), bare, "{name}");
        }
    }
}
