//! Wiki pages for the people who DM the owner through SocialAPI (#1981).
//!
//! The person page is written by code, not by the ingest model, so the
//! `instagram:` identity is always there for the next lookup and a second
//! message can only land on the same page. Ingest then adds what was said.

use std::path::Path;

use anyhow::Context;
use augmentagent_wiki::person_save::save_person_page_locked;
use augmentagent_wiki::{
    get_or_create_person, merge_person_page, slug_from_email, with_page_lock, IdentityIndex,
    PersonPatch, WikiLayout,
};

use crate::inbound::SocialApiDmPayload;

/// The sender's Instagram username. The live endpoint often gives only a
/// numeric id, which the wiki cannot hold and no person page declares, or a
/// display name, which is no identity: both are `None`. Usernames ignore case,
/// so one spelling is used throughout.
fn instagram_username(dm: &SocialApiDmPayload) -> Option<String> {
    if !dm.sub_platform.trim().eq_ignore_ascii_case("instagram") {
        return None;
    }
    [&dm.author_name, &dm.author]
        .into_iter()
        .map(|h| h.trim().trim_start_matches('@'))
        .find(|h| {
            (1..=30).contains(&h.len())
                && h.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_')
                && !h.bytes().all(|b| b.is_ascii_digit())
        })
        .map(str::to_ascii_lowercase)
}

/// Make sure the sender has a person page: the one that already declares the
/// username, else a new one. Returns its slug, or `None` when the sender's
/// username is unknown.
pub(crate) async fn ensure_person(
    wiki_root: &Path,
    dm: &SocialApiDmPayload,
) -> anyhow::Result<Option<String>> {
    let Some(username) = instagram_username(dm) else {
        return Ok(None);
    };
    let layout = WikiLayout::new(wiki_root);
    let patch = PersonPatch::new()
        .with_display_name(&username)
        .identity("instagram", &username)
        .source(format!("Instagram DMs from @{username}"));
    let mut index = IdentityIndex::build(&layout).context("read the people pages")?;
    let new_slug = slug_from_email(&format!("{username}@instagram"));
    let target = get_or_create_person(&layout, &mut index, &patch, &new_slug);
    std::fs::create_dir_all(layout.people_dir())?;
    with_page_lock(&target.path, || async {
        let existing = std::fs::read_to_string(&target.path).ok();
        let merged = merge_person_page(existing.as_deref(), &patch);
        if merged.changed || merged.created {
            save_person_page_locked(
                &target.path,
                existing.as_deref(),
                &merged.content,
                merged.unnamed,
            )?;
        }
        Ok(())
    })
    .await
    .context("write the person page")?;
    Ok(Some(target.slug))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dm(author: &str, author_name: &str, network: &str) -> SocialApiDmPayload {
        SocialApiDmPayload {
            conversation_id: "conv_1".into(),
            account_id: "acc_1".into(),
            with: "x".into(),
            message_id: "m1".into(),
            author: author.into(),
            author_name: author_name.into(),
            conversation_kind: None,
            text: "hey".into(),
            created_at: "2026-05-28T00:00:00Z".into(),
            sub_platform: network.into(),
            attachment_url: None,
        }
    }

    fn pages(root: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(root.join("people"))
            .into_iter()
            .flatten()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".md"))
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn an_unknown_sender_gets_one_page_and_a_second_dm_reuses_it() {
        let dir = tempfile::tempdir().unwrap();
        let first = ensure_person(dir.path(), &dm("1174961", "jane_ig", "instagram"))
            .await
            .unwrap()
            .unwrap();
        let page = dir.path().join(format!("people/{first}.md"));
        let written = std::fs::read_to_string(&page).unwrap();
        // The live endpoint and a push name the same person differently.
        let again = ensure_person(dir.path(), &dm("Jane_IG", "", "Instagram"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(again, first);
        assert_eq!(pages(dir.path()).len(), 1);
        assert_eq!(
            std::fs::read_to_string(&page).unwrap(),
            written,
            "nothing new to record"
        );
        let index = IdentityIndex::build(&WikiLayout::new(dir.path())).unwrap();
        assert_eq!(
            index.lookup("instagram", "jane_ig").unwrap().slug,
            first,
            "the front matter parses"
        );
    }

    #[tokio::test]
    async fn a_declared_username_attaches_to_its_page() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("people")).unwrap();
        std::fs::write(
            dir.path().join("people/jane-roe.md"),
            "---\nkind: person\nidentities:\n  instagram: jane_ig\n---\n# Jane Roe\n\n## Tone\n\n- Short.\n",
        )
        .unwrap();
        let slug = ensure_person(dir.path(), &dm("jane_ig", "", "instagram"))
            .await
            .unwrap();
        assert_eq!(slug.as_deref(), Some("jane-roe"));
        assert_eq!(pages(dir.path()), ["jane-roe.md"]);
        let page = std::fs::read_to_string(dir.path().join("people/jane-roe.md")).unwrap();
        assert!(
            page.contains("# Jane Roe") && page.contains("- Short."),
            "{page}"
        );
    }

    /// Known limit: without a username there is nothing to file the sender under.
    #[tokio::test]
    async fn a_sender_without_a_username_gets_no_page() {
        let dir = tempfile::tempdir().unwrap();
        for dm in [
            dm("1174961", "", "instagram"),
            dm("1174961", "Jane Roe", "instagram"),
            dm("jane", "", "linkedin"),
        ] {
            assert_eq!(ensure_person(dir.path(), &dm).await.unwrap(), None);
        }
        assert!(pages(dir.path()).is_empty());
    }
}
