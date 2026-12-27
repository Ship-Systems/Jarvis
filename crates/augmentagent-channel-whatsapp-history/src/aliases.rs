//! Keep verified WhatsApp aliases on person pages (#3092).
//!
//! WhatsApp names one person by phone or by an opaque `<id>@lid`. The
//! exporter's identity map says which phone a LID is, but only for the chats in
//! that bundle, so a later message that carries the bare LID matched nobody and
//! ingest started a second page. Writing the pair onto the page the person
//! already has lets every later lookup find it. No page is created here, and a
//! pair that already sits on two pages is proposed for merge review, not merged.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use augmentagent_channel_imessage::Conversation;
use augmentagent_store::Store;
use augmentagent_wiki::person_save::save_person_page_locked;
use augmentagent_wiki::{
    merge_person_page, with_page_lock, IdentityIndex, PersonPatch, WikiLayout,
};

/// `<id>@lid` → E.164 phone.
pub type Aliases = BTreeMap<String, String>;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct AliasReport {
    /// Pages that gained the missing half of a pair.
    pub linked: usize,
    /// Pairs split across two pages, now awaiting merge review.
    pub conflicts: usize,
}

/// Every pair the bundle vouches for. A LID given two phones is left out.
pub fn read(bundle: &Path) -> Result<Aliases> {
    let index: BTreeMap<String, Conversation> = serde_json::from_str(&std::fs::read_to_string(
        bundle.join("conversations/index.json"),
    )?)
    .context("invalid WhatsApp conversation index")?;
    let mut found: BTreeMap<String, Option<String>> = BTreeMap::new();
    for (lid, phone) in index
        .into_values()
        .filter(|c| c.service == "WhatsApp")
        .flat_map(|c| c.identity)
    {
        if !lid.ends_with("@lid") || !phone.starts_with('+') {
            continue;
        }
        found
            .entry(lid)
            .and_modify(|known| {
                if known.as_ref() != Some(&phone) {
                    *known = None;
                }
            })
            .or_insert(Some(phone.clone()));
    }
    Ok(found
        .into_iter()
        .filter_map(|(lid, phone)| Some((lid, phone?)))
        .collect())
}

/// Record `aliases` on the pages they belong to.
pub async fn retain(
    wiki_root: &Path,
    store: &Store,
    aliases: &Aliases,
    now_ms: i64,
) -> Result<AliasReport> {
    let layout = WikiLayout::new(wiki_root.to_path_buf());
    let mut report = AliasReport::default();
    if aliases.is_empty() {
        return Ok(report);
    }
    let index = IdentityIndex::build(&layout)?;
    let mut additions: BTreeMap<std::path::PathBuf, Vec<(String, String)>> = BTreeMap::new();
    for (lid, phone) in aliases {
        let by_lid = ("whatsapp".to_string(), lid.clone());
        let by_phone = ("phone".to_string(), phone.clone());
        let lid_page = index.resolve_person(std::slice::from_ref(&by_lid), None);
        let phone_page = index.resolve_person(std::slice::from_ref(&by_phone), None);
        match (lid_page, phone_page) {
            (Some(a), Some(b)) if a.slug != b.slug => {
                report.conflicts += 1;
                // Keeps the owner's earlier verdict on the same two pages.
                store.propose_merge_suggestion(
                    &a.slug,
                    &b.slug,
                    "whatsapp-alias",
                    "WhatsApp's own contact data says the LID on one page and the phone on the other are one account.",
                    now_ms,
                )?;
            }
            (None, Some(page)) => additions.entry(page.path.clone()).or_default().push(by_lid),
            (Some(page), None) => additions
                .entry(page.path.clone())
                .or_default()
                .push(by_phone),
            _ => {}
        }
    }
    for (path, identities) in additions {
        let target = path.clone();
        let changed = with_page_lock(&path, move || async move {
            // Read under the lock: an ingest may be editing the page.
            let page = std::fs::read_to_string(&target)?;
            let merged = merge_person_page(
                Some(&page),
                &PersonPatch {
                    identities,
                    ..Default::default()
                },
            );
            if !merged.changed {
                return anyhow::Ok(false);
            }
            match save_person_page_locked(&target, Some(&page), &merged.content, false) {
                Ok(()) => Ok(true),
                Err(e) if e.is_page_specific() => {
                    tracing::warn!(page = ?target.file_stem(), problem = %e, "whatsapp alias: page skipped");
                    Ok(false)
                }
                Err(e) => Err(e.into()),
            }
        })
        .await?;
        report.linked += usize::from(changed);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHONE: &str = "+14155550123"; // pii-ok synthetic
    const LID: &str = "123456789012345@lid";

    fn wiki(pages: &[(&str, &str)]) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("people")).unwrap();
        for (slug, identities) in pages {
            let page = format!("---\nkind: person\nidentities:\n{identities}---\n# {slug}\n\n## Profile\n\nKeep this line.\n");
            std::fs::write(dir.path().join(format!("people/{slug}.md")), page).unwrap();
        }
        (dir, Store::open(":memory:").unwrap())
    }

    fn who(dir: &tempfile::TempDir, kind: &str, id: &str) -> Option<String> {
        let index = IdentityIndex::build(&WikiLayout::new(dir.path().to_path_buf())).unwrap();
        index
            .resolve_person(&[(kind.into(), id.into())], None)
            .map(|p| p.slug.clone())
    }

    fn pair() -> Aliases {
        [(LID.to_string(), PHONE.to_string())].into()
    }

    #[tokio::test]
    async fn a_bare_lid_resolves_to_the_phone_page_and_the_other_way_round() {
        for (identities, missing) in [
            ("  phone: ['+14155550123']\n", ("whatsapp", LID)), // pii-ok synthetic
            (
                "  whatsapp: ['14155550123@s.whatsapp.net']\n",
                ("whatsapp", LID),
            ), // pii-ok synthetic
            ("  whatsapp: ['123456789012345@lid']\n", ("phone", PHONE)),
        ] {
            let (dir, store) = wiki(&[
                ("pat-doe", identities),
                ("other", "  email: [o@example.com]\n"),
            ]);
            assert_eq!(who(&dir, missing.0, missing.1), None, "{identities}");
            assert_eq!(
                retain(dir.path(), &store, &pair(), 1).await.unwrap(),
                AliasReport {
                    linked: 1,
                    conflicts: 0
                }
            );
            assert_eq!(
                who(&dir, "whatsapp", LID).as_deref(),
                Some("pat-doe"),
                "{identities}"
            );
            assert_eq!(
                who(&dir, "phone", PHONE).as_deref(),
                Some("pat-doe"),
                "{identities}"
            );
            let page = std::fs::read_to_string(dir.path().join("people/pat-doe.md")).unwrap();
            assert!(page.contains("Keep this line."), "{page}");
            assert_eq!(
                retain(dir.path(), &store, &pair(), 2).await.unwrap(),
                AliasReport::default(),
                "settled"
            );
        }
    }

    #[tokio::test]
    async fn a_pair_on_two_pages_goes_to_review_and_keeps_the_owners_answer() {
        let (dir, store) = wiki(&[
            ("pat", "  whatsapp: ['123456789012345@lid']\n"),
            ("pat-doe", "  phone: ['+14155550123']\n"), // pii-ok synthetic
        ]);
        let before = std::fs::read_to_string(dir.path().join("people/pat.md")).unwrap();
        for now in [1, 2] {
            assert_eq!(
                retain(dir.path(), &store, &pair(), now).await.unwrap(),
                AliasReport {
                    linked: 0,
                    conflicts: 1
                }
            );
        }
        let open = store.list_merge_suggestions(Some("proposed")).unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(
            (open[0].stub_slug.as_str(), open[0].candidate_slug.as_str()),
            ("pat", "pat-doe")
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("people/pat.md")).unwrap(),
            before
        );
        store
            .set_merge_suggestion_status("pat", "pat-doe", "rejected", 3)
            .unwrap();
        retain(dir.path(), &store, &pair(), 4).await.unwrap();
        assert!(store
            .list_merge_suggestions(Some("proposed"))
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn an_unknown_person_or_a_shared_name_changes_nothing() {
        let (dir, store) = wiki(&[("pat-doe", "  email: [pat@example.com]\n")]);
        assert_eq!(
            retain(dir.path(), &store, &pair(), 1).await.unwrap(),
            AliasReport::default()
        );
        assert_eq!(
            std::fs::read_dir(dir.path().join("people"))
                .unwrap()
                .count(),
            1,
            "no page is created"
        );
        assert_eq!(who(&dir, "whatsapp", LID), None);
    }

    #[test]
    fn a_lid_the_bundle_gives_two_phones_is_not_an_alias() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("conversations")).unwrap();
        let chat = |id: &str, service: &str, identity: serde_json::Value| {
            (
                id.to_string(),
                serde_json::json!({
            "identifier": id, "dir": "d", "title": "t", "participants": [], "service": service, "identity": identity}),
            )
        };
        let index: serde_json::Map<String, serde_json::Value> = [
            chat(
                "1@g.us",
                "WhatsApp",
                serde_json::json!({LID: PHONE, "222@lid": "+14155550177"}),
            ), // pii-ok synthetic
            chat(
                "2@g.us",
                "WhatsApp",
                serde_json::json!({LID: PHONE, "222@lid": "+14155550188"}),
            ), // pii-ok synthetic
            chat(
                "3@g.us",
                "WhatsApp",
                serde_json::json!({"222@lid": "+14155550177", "333@lid": "Pat", "444": PHONE}),
            ), // pii-ok synthetic
            chat("4", "iMessage", serde_json::json!({"555@lid": PHONE})),
        ]
        .into_iter()
        .collect();
        std::fs::write(
            dir.path().join("conversations/index.json"),
            serde_json::to_vec(&index).unwrap(),
        )
        .unwrap();
        assert_eq!(read(dir.path()).unwrap(), pair());
    }
}
