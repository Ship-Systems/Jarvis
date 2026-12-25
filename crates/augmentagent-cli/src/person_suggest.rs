//! Read-only JSON report for person merge suggestions.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

fn people_slugs(wiki_root: &Path) -> Result<BTreeSet<String>> {
    let people = wiki_root.join("people");
    let mut slugs = BTreeSet::new();
    for entry in std::fs::read_dir(&people).with_context(|| format!("reading {}", people.display()))? {
        let path = entry?.path();
        if path.is_file() && path.extension().and_then(|extension| extension.to_str()) == Some("md") {
            if let Some(slug) = path.file_stem().and_then(|stem| stem.to_str()) {
                slugs.insert(slug.to_owned());
            }
        }
    }
    Ok(slugs)
}

pub fn suggest_merges_report(
    store: &augmentagent_store::Store,
    wiki_root: &Path,
    limit: usize,
    window_days: u32,
    _now: DateTime<Utc>,
) -> Result<Value> {
    let slugs = people_slugs(wiki_root)?;
    let mut suggestions = Vec::new();
    let mut rejected = 0usize;
    let mut pending = 0usize;

    for (stub_slug, candidate_slug) in crate::high_confidence_merge_candidates(wiki_root)? {
        if !slugs.contains(&stub_slug) || !slugs.contains(&candidate_slug) {
            continue;
        }
        let message_id = format!("merge:{stub_slug}->{candidate_slug}");
        if let Some((_, status, _)) = store.latest_action_for_message(&message_id)? {
            match status.as_str() {
                "rejected" => {
                    rejected += 1;
                    continue;
                }
                "pending" | "sent" => {
                    pending += 1;
                    continue;
                }
                _ => {}
            }
        }
        if suggestions.len() >= limit {
            continue;
        }

        let merge = crate::execute_person_merge(Some(wiki_root), store, &stub_slug, &candidate_slug, false)?;
        let (inbound, payload, draft) = crate::build_identity_merge_card(&merge);
        crate::record_identity_merge_proposal(store, &inbound, &payload, &draft)?;
        let (signal, evidence) = match merge.shown.match_evidence {
            Some(crate::MatchEvidence::Body) => ("body_text", json!(merge.shown.matched)),
            _ => ("shared_identity", json!(merge.shared_identities)),
        };
        suggestions.push(json!({
            "handle": stub_slug,
            "stub_slug": merge.from,
            "candidate_slug": merge.into,
            "signal": signal,
            "evidence": evidence,
            "left_behind": merge.shown.left_behind,
        }));
    }

    Ok(json!({
        "window_days": window_days,
        "suggestions": suggestions,
        "skipped": {"rejected": rejected, "pending": pending},
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_wiki::crm::{merge_person_page, PersonPatch};

    fn fixture() -> (tempfile::TempDir, augmentagent_store::Store, std::path::PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let store = augmentagent_store::Store::open(temp.path().join("store.db")).unwrap();
        let wiki = temp.path().join("wiki");
        augmentagent_wiki::WikiLayout::new(wiki.clone()).bootstrap().unwrap();
        for slug in ["kevin-mckenna_at_contact", "kevin-mckenna"] {
            let page = merge_person_page(
                None,
                &PersonPatch::new()
                    .with_display_name("Kevin Mckenna")
                    .identity("phone", "+15550000001"),
            )
            .content;
            std::fs::write(wiki.join("people").join(format!("{slug}.md")), page).unwrap();
        }
        (temp, store, wiki)
    }

    #[test]
    fn cli_defaults_and_rejects_apply() {
        use clap::Parser;

        let cli = crate::Cli::try_parse_from(["augmentagent", "person", "suggest-merges"]).unwrap();
        assert!(matches!(cli.cmd, crate::Cmd::Person { op: crate::PersonOp::SuggestMerges { limit: 20, window_days: 30 } }));
        assert!(crate::Cli::try_parse_from(["augmentagent", "person", "suggest-merges", "--apply"]).is_err());
    }

    #[test]
    fn report_lists_suggestions_and_records_them_proposed() {
        let (_temp, store, wiki) = fixture();
        let report = suggest_merges_report(&store, &wiki, 20, 30, Utc::now()).unwrap();
        assert_eq!(report["window_days"], 30);
        assert_eq!(report["suggestions"].as_array().unwrap().len(), 1);
        assert_eq!(report["suggestions"][0]["stub_slug"], "kevin-mckenna_at_contact");
        let action = store.latest_action_for_message("merge:kevin-mckenna_at_contact->kevin-mckenna").unwrap().unwrap();
        assert_eq!(action.1, "pending");
    }

    #[test]
    fn a_body_text_match_is_not_reported_as_a_shared_identity() {
        let (_temp, store, wiki) = fixture();
        let page = "---\nkind: person\n---\n\n# Kevin\n\nAssistant: +15550000001\n";
        std::fs::write(wiki.join("people/kevin-mckenna.md"), page).unwrap();
        let report = suggest_merges_report(&store, &wiki, 20, 30, Utc::now()).unwrap();
        assert_eq!(report["suggestions"][0]["signal"], "body_text");
        assert_eq!(report["suggestions"][0]["evidence"], json!(["phone:+15550000001"]));
    }

    #[test]
    fn second_run_does_not_repeat_pending_suggestions() {
        let (_temp, store, wiki) = fixture();
        suggest_merges_report(&store, &wiki, 20, 30, Utc::now()).unwrap();
        let report = suggest_merges_report(&store, &wiki, 20, 30, Utc::now()).unwrap();
        assert!(report["suggestions"].as_array().unwrap().is_empty());
        assert_eq!(report["skipped"]["pending"], 1);
    }
}
