//! `ContactsSource` trait + the fill-blanks-only wiki upsert engine (#62).
//!
//! Both backends (Google People API, generic CardDAV) produce a
//! `Vec<VCard>`; the engine here normalizes phones to E.164, merges into
//! `wiki/people/<slug>.md` via the shared
//! [`augmentagent_wiki::merge_person_page`] (never overwrites, empty stays
//! empty), and maintains the `identity_phone` reverse index so message
//! triage can resolve an inbound number to an existing page before forking a
//! new one.
//!
//! Default is a **dry run**: a JSON [`ContactsReport`] and no writes.

use async_trait::async_trait;
use serde::Serialize;
use tracing::warn;

use augmentagent_store::{PhoneIdentity, Store};
use augmentagent_wiki::person_save::{save_person_page, SaveError};
use augmentagent_wiki::{
    get_or_create_person, merge_person_page, slug_from_email, IdentityIndex, PersonPatch,
    WikiLayout,
};

use crate::phone;
use crate::vcard::VCard;

#[derive(Debug, thiserror::Error)]
pub enum ContactsError {
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("backend: {0}")]
    Backend(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("store: {0}")]
    Store(String),
}

/// One pull of contacts from a backend. `sync_token` is the opaque cursor
/// (Google `syncToken` / CardDAV `getctag`) to persist for the next delta;
/// `None` means the backend doesn't support delta (full every time).
pub struct ContactsPull {
    pub cards: Vec<VCard>,
    pub next_sync_token: Option<String>,
}

/// The seam both backends implement and tests fake.
#[async_trait]
pub trait ContactsSource: Send + Sync {
    /// Stable backend id for the `contacts_sync_state` key
    /// (`google_people` | `carddav`).
    fn backend_id(&self) -> &'static str;

    /// Fetch contacts. `since_token` is the previously-persisted cursor (or
    /// `None` for a full pull).
    async fn list_contacts(
        &self,
        since_token: Option<&str>,
    ) -> Result<ContactsPull, ContactsError>;
}

/// Per-contact plan for the dry-run report.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ContactDiff {
    pub name: String,
    pub slug: String,
    /// `create` | `update` | `noop` | `rejected`.
    pub action: String,
    pub filled: Vec<String>,
    /// E.164 phones indexed for reverse lookup.
    pub phones_indexed: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ContactsReport {
    pub backend: String,
    pub contacts_seen: usize,
    pub created: usize,
    pub updated: usize,
    pub noop: usize,
    /// Pages left as they were because the result was not safe to save (#3658).
    pub rejected: usize,
    pub phones_indexed: usize,
    pub applied: bool,
    pub diffs: Vec<ContactDiff>,
}

impl ContactsReport {
    pub fn discord_summary(&self) -> String {
        format!(
            "**Contacts sync** ({})\n{} new · {} updated · {} unchanged\n\
             {} phone numbers indexed{}",
            self.backend,
            self.created,
            self.updated,
            self.noop,
            self.phones_indexed,
            if self.applied {
                ""
            } else {
                "\n_(dry run — no wiki writes)_"
            },
        )
    }
}

/// Wiki slug for a contact. Prefers the first email (shares the slug space
/// with email-sourced pages so the same person doesn't fork); else a
/// name-derived slug.
pub fn contact_slug(c: &VCard) -> String {
    if let Some(first_email) = c.emails.first() {
        return slug_from_email(first_email);
    }
    // Name → slug via the same normalizer fed a synthetic local-part.
    let base = if !c.full_name.is_empty() {
        c.full_name.clone()
    } else if !c.phones.is_empty() {
        c.phones[0].clone()
    } else {
        "unknown".to_string()
    };
    slug_from_email(&format!("{base}@contact"))
}

/// Build the fill-blanks patch for a contact. `e164_phones` are the
/// already-normalized numbers. Pure — unit-tested without IO.
pub fn contact_patch(c: &VCard, e164_phones: &[String], today: &str) -> PersonPatch {
    let mut p = PersonPatch::new()
        .with_display_name(c.full_name.clone())
        .source(format!("Imported from contacts on {today}"));

    for e in e164_phones {
        p = p.identity("phone", e);
    }
    for email in &c.emails {
        p = p.identity("email", email);
    }
    if let Some(addr) = &c.address {
        p = p.identity("address", addr);
        p = p.profile_row("Address", addr);
    }
    if let Some(org) = &c.organization {
        p = p.profile_row("Company", org);
    }
    if let Some(title) = &c.title {
        p = p.profile_row("Role", title);
    }
    if let Some(bday) = &c.birthday {
        p = p.profile_row("Birthday", bday);
    }
    if let Some(first) = e164_phones.first() {
        p = p.profile_row("Phone", first);
    }
    p
}

/// Run a contacts sync end-to-end: pull → normalize → merge → index.
pub struct ContactsSyncer<'a> {
    pub source: &'a dyn ContactsSource,
    pub layout: &'a WikiLayout,
    pub store: &'a Store,
    pub today: String,
    pub apply: bool,
}

impl<'a> ContactsSyncer<'a> {
    pub async fn run(
        &self,
        account_id: &str,
    ) -> Result<ContactsReport, ContactsError> {
        let backend = self.source.backend_id();
        let since = self
            .store
            .get_contacts_sync_token(backend, account_id)
            .map_err(|e| ContactsError::Store(e.to_string()))?;

        let pull = self
            .source
            .list_contacts(since.as_deref())
            .await?;

        let mut report = ContactsReport {
            backend: backend.to_string(),
            applied: self.apply,
            ..Default::default()
        };

        let mut index = IdentityIndex::build(self.layout)?;
        // A page someone else was writing is retried on the next run, which
        // sees it again only if the cursor stays where it is.
        let mut retry = false;
        for card in &pull.cards {
            report.contacts_seen += 1;
            let e164: Vec<String> = card
                .phones
                .iter()
                .filter_map(|raw| phone::normalize(raw))
                .collect();
            // De-dupe E.164 within a card.
            let mut seen = std::collections::BTreeSet::new();
            let e164: Vec<String> =
                e164.into_iter().filter(|p| seen.insert(p.clone())).collect();

            // Resolve before create (#3183): a card whose phone or email is
            // already on a page fills that page instead of forking one.
            let patch = contact_patch(card, &e164, &self.today);
            let target =
                get_or_create_person(self.layout, &mut index, &patch, &contact_slug(card));
            let (slug, path) = (target.slug, target.path);
            let existing = std::fs::read_to_string(&path).ok();
            let merged = merge_person_page(existing.as_deref(), &patch);

            if self.apply && merged.changed {
                let saved =
                    save_person_page(&path, existing.as_deref(), &merged.content, merged.unnamed);
                if let Err(e) = saved {
                    if !e.is_page_specific() {
                        return Err(ContactsError::Io(std::io::Error::other(e)));
                    }
                    // Nor is the phone indexed: it would point at a page that
                    // does not list it.
                    warn!(slug = %slug, problem = %e, "contacts: page skipped");
                    retry |= matches!(e, SaveError::Changed | SaveError::Locked);
                    report.rejected += 1;
                    report.diffs.push(ContactDiff {
                        name: card.full_name.clone(),
                        slug,
                        action: "rejected".to_string(),
                        filled: Vec::new(),
                        phones_indexed: Vec::new(),
                    });
                    continue;
                }
            }

            let action = if !merged.changed {
                "noop"
            } else if merged.created {
                "create"
            } else {
                "update"
            };
            match action {
                "create" => report.created += 1,
                "update" => report.updated += 1,
                _ => report.noop += 1,
            }

            if self.apply {
                // Reverse index every valid phone → this person, regardless
                // of whether the page changed (the index is a separate
                // concern and must stay fresh).
                for e in &e164 {
                    self.store
                        .upsert_phone_identity(&PhoneIdentity {
                            phone: e.clone(),
                            person_slug: slug.clone(),
                            display_name: if card.full_name.is_empty() {
                                None
                            } else {
                                Some(card.full_name.clone())
                            },
                            source: backend.to_string(),
                        })
                        .map_err(|e| ContactsError::Store(e.to_string()))?;
                }
            }
            report.phones_indexed += e164.len();
            report.diffs.push(ContactDiff {
                name: card.full_name.clone(),
                slug,
                action: action.to_string(),
                filled: merged.filled,
                phones_indexed: e164,
            });
        }

        if self.apply && !retry {
            if let Some(tok) = &pull.next_sync_token {
                if let Err(e) =
                    self.store
                        .set_contacts_sync_token(backend, account_id, tok)
                {
                    warn!("failed to persist contacts sync token: {e}");
                }
            }
        }

        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcard::VCard;

    struct FakeSource {
        cards: Vec<VCard>,
        token: Option<String>,
    }
    #[async_trait]
    impl ContactsSource for FakeSource {
        fn backend_id(&self) -> &'static str {
            "google_people"
        }
        async fn list_contacts(
            &self,
            _since: Option<&str>,
        ) -> Result<ContactsPull, ContactsError> {
            Ok(ContactsPull {
                cards: self.cards.clone(),
                next_sync_token: self.token.clone(),
            })
        }
    }

    fn card(name: &str, phone: &str, email: &str) -> VCard {
        VCard {
            full_name: name.into(),
            phones: vec![phone.into()],
            emails: if email.is_empty() {
                vec![]
            } else {
                vec![email.into()]
            },
            ..Default::default()
        }
    }

    fn env() -> (tempfile::TempDir, WikiLayout, Store) {
        let d = tempfile::TempDir::new().unwrap();
        let l = WikiLayout::new(d.path().join("wiki"));
        l.bootstrap().unwrap();
        // `Store::open()` is the authoritative schema owner since #97; it
        // creates every table this test touches (`emails`, `actions`,
        // `gmail_accounts`) with the full current column set (including
        // `triageResult`/`agentProcessedAt`, which a hand-rolled fixture
        // would have to keep manually in sync — see #138).
        let dbp = d.path().join("data.db");
        let store = Store::open(&dbp).unwrap();
        (d, l, store)
    }

    /// The merge refuses a stub holding anything it cannot carry, so a card
    /// with every field this sync writes has to stay mergeable.
    #[tokio::test]
    async fn a_synced_contact_stub_merges_without_loss() {
        let (_d, l, s) = env();
        let full = VCard {
            address: Some("1 Main St, Apt #2, Anytown".into()),
            organization: Some("Acme: Labs".into()),
            title: Some("Engineer".into()),
            birthday: Some("1990-01-02".into()),
            phones: vec!["(415) 555-2671".into(), "(415) 555-2672".into()],
            ..card("Jane Doe", "", "")
        };
        let src = FakeSource { cards: vec![full], token: None };
        let syncer = ContactsSyncer {
            source: &src,
            layout: &l,
            store: &s,
            today: "2026-05-18".into(),
            apply: true,
        };
        syncer.run("acc1").await.unwrap();
        let stub = std::fs::read_to_string(l.people_dir().join("jane_doe_at_contact.md")).unwrap();
        let target = "---\nkind: person\nidentities:\n  phone: [\"+14155552671\"]\n---\n\n# Jane\n";
        let merged = augmentagent_wiki::crm::merge_stub_into(target, &stub, "jane_doe_at_contact");
        assert!(merged.left_behind.is_empty(), "{:?}\n{stub}", merged.left_behind);
        assert!(merged.content.contains("- **Birthday:** 1990-01-02"), "{}", merged.content);
    }

    #[tokio::test]
    async fn dry_run_writes_nothing_but_reports() {
        let (_d, l, s) = env();
        let src = FakeSource {
            cards: vec![card("Jane Doe", "(415) 555-2671", "jane@x.example.com")],
            token: Some("tok1".into()),
        };
        let syncer = ContactsSyncer {
            source: &src,
            layout: &l,
            store: &s,
            today: "2026-05-18".into(),
            apply: false,
        };
        let r = syncer.run("acc1").await.unwrap();
        assert_eq!(r.created, 1);
        assert_eq!(r.phones_indexed, 1);
        assert!(!r.applied);
        // Nothing on disk, no token persisted, no phone index row.
        assert!(std::fs::read_dir(l.people_dir()).unwrap().next().is_none());
        assert!(s
            .get_contacts_sync_token("google_people", "acc1")
            .unwrap()
            .is_none());
        assert!(s.lookup_person_by_phone("+14155552671").unwrap().is_none());
    }

    #[tokio::test]
    async fn apply_writes_indexes_and_is_idempotent() {
        let (_d, l, s) = env();
        let src = FakeSource {
            cards: vec![card("Jane Doe", "+1 415 555 2671", "jane@x.example.com")],
            token: Some("tok1".into()),
        };
        let syncer = ContactsSyncer {
            source: &src,
            layout: &l,
            store: &s,
            today: "2026-05-18".into(),
            apply: true,
        };
        let r1 = syncer.run("acc1").await.unwrap();
        assert_eq!(r1.created, 1);
        let page = l
            .people_dir()
            .join(format!("{}.md", contact_slug(&card("Jane Doe", "", "jane@x.example.com"))));
        assert!(page.is_file());
        let body = std::fs::read_to_string(&page).unwrap();
        assert!(body.contains("  phone:\n    - \"+14155552671\"\n"), "{body}");
        assert!(body.contains("- **Phone:** +14155552671"));

        // Reverse index resolves.
        let pid = s.lookup_person_by_phone("+14155552671").unwrap().unwrap();
        assert_eq!(pid.display_name.as_deref(), Some("Jane Doe"));
        // Token persisted.
        assert_eq!(
            s.get_contacts_sync_token("google_people", "acc1").unwrap(),
            Some("tok1".to_string())
        );

        // Second run: fill-blanks → noop, page byte-identical.
        let r2 = syncer.run("acc1").await.unwrap();
        assert_eq!(r2.created, 0);
        assert_eq!(r2.noop, 1);
        assert_eq!(std::fs::read_to_string(&page).unwrap(), body);
    }

    /// #3183: a card whose number is already on a page, written in another
    /// format, fills that page; two cards for one number make one page.
    #[tokio::test]
    async fn known_identity_fills_the_existing_page_instead_of_a_duplicate() {
        let (_d, l, s) = env();
        let existing = l.people_dir().join("14155552671.md");
        std::fs::write(
            &existing,
            "---\nkind: person\nidentities:\n  phone: ['14155552671']\n---\n\n# 14155552671\n",
        )
        .unwrap();
        let src = FakeSource {
            cards: vec![
                card("Jane Doe", "(415) 555-2671", "jane@x.example.com"),
                card("Jane D", "+1 415 555 2671", ""),
            ],
            token: None,
        };
        let syncer = ContactsSyncer {
            source: &src,
            layout: &l,
            store: &s,
            today: "2026-05-18".into(),
            apply: true,
        };
        let r = syncer.run("acc1").await.unwrap();
        assert_eq!(r.created, 0, "{:?}", r.diffs);
        assert!(r.diffs.iter().all(|d| d.slug == "14155552671"), "{:?}", r.diffs);
        let pages: Vec<_> = std::fs::read_dir(l.people_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".md") && n != "index.md")
            .collect();
        assert_eq!(pages, vec!["14155552671.md".to_string()]);
        let body = std::fs::read_to_string(&existing).unwrap();
        assert!(body.contains("jane@x.example.com"), "{body}");
        let pid = s.lookup_person_by_phone("+14155552671").unwrap().unwrap();
        assert_eq!(pid.person_slug, "14155552671");
    }

    #[test]
    fn slug_prefers_email_for_shared_space() {
        let c = card("Jane Doe", "+1555", "jane@x.example.com");
        assert_eq!(contact_slug(&c), slug_from_email("jane@x.example.com"));
    }

    /// #3658 — a page with broken front matter is not in the index, so the
    /// sync lands on its file by slug and could only write it broken again.
    #[tokio::test]
    async fn rejected_save_leaves_the_file_and_index_rows_untouched() {
        let (_d, l, s) = env();
        let first = card("Jane Doe", "+1 415 555 0123", "");
        let broken = "---\nkind: person\nupdated: 2026-11-02\n- id: x\n---\n\n# Jane Doe\n";
        let path = l.people_dir().join(format!("{}.md", contact_slug(&first)));
        std::fs::write(&path, broken).unwrap();
        let source = FakeSource {
            cards: vec![first, card("Sam Roe", "+1 415 555 0124", "")],
            token: Some("next".into()),
        };
        let syncer = ContactsSyncer {
            source: &source,
            layout: &l,
            store: &s,
            apply: true,
            today: "2026-11-03".into(),
        };
        let report = syncer.run("acct").await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        assert!(s.lookup_person_by_phone("+14155550123").unwrap().is_none());
        // The rest of the batch is saved, and the cursor moves on.
        assert!(s.lookup_person_by_phone("+14155550124").unwrap().is_some());
        assert_eq!((report.created, report.updated, report.rejected), (1, 0, 1));
        assert_eq!(s.get_contacts_sync_token("google_people", "acct").unwrap().as_deref(), Some("next"));
    }
}
