use super::*;
use augmentagent_store::slack_ingest::SlackMessageKey;

const TS: &str = "1700000000.000100";
const DAY: i64 = 1_797_940_800_000; // 2026-12-22T12:00:00Z

fn fixture(pages: &[(&str, String)]) -> (tempfile::TempDir, Store, Vec<ClaimReview>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();
    std::fs::create_dir_all(dir.path().join("wiki/people")).unwrap();
    for (rel, body) in pages {
        std::fs::write(dir.path().join("wiki").join(rel), body).unwrap();
    }
    store
        .apply_slack_delete(&SlackMessageKey::new("T1", "C1", TS).unwrap(), DAY)
        .unwrap();
    augmentagent_wiki::source_review::scan(&store, &dir.path().join("wiki"), DAY).unwrap();
    let pending = store.pending_claim_reviews().unwrap();
    (dir, store, pending)
}

fn ada() -> (&'static str, String) {
    (
        "people/ada.md",
        format!("## Surgery SENTINEL\n\n- SENTINEL text (m: C1:{TS}) (m: other-message)\n"),
    )
}

#[test]
fn the_card_names_the_place_and_never_the_claim() {
    let (_dir, _store, reviews) = fixture(&[
        ada(),
        (
            "people/bob.md",
            format!("---\nsources: [C1:{TS}]\n---\n\nSENTINEL\n"),
        ),
    ]);
    let notice = SourceReviewNotice { reviews };
    let json = serde_json::to_value(notice_message(&notice)).unwrap();
    let content = json["content"].as_str().unwrap();
    assert!(!json.to_string().contains("SENTINEL"), "{json}");
    for want in [
        "Slack message",
        "2026-12-22",
        "people/ada.md",
        "line 3",
        "1 other source",
        "people/bob.md",
        "may quote",
    ] {
        assert!(content.contains(want), "missing {want:?}: {content}");
    }
    let ids: Vec<Vec<String>> = json["components"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            row["components"]
                .as_array()
                .unwrap()
                .iter()
                .map(|b| b["custom_id"].as_str().unwrap().to_string())
                .collect()
        })
        .collect();
    let (a, b) = (notice.reviews[0].id, notice.reviews[1].id);
    // Ada's claim has another source, so it is not for one press to delete.
    // Bob's page only lists the source, so there is no claim to change.
    assert_eq!(
        ids,
        vec![
            vec![format!("wr:keep:{a}"), format!("wr:edit:{a}")],
            vec![format!("wr:keep:{b}")]
        ]
    );
    let (_dir, _store, reviews) = fixture(&[("people/cy.md", format!("- X (m: C1:{TS})\n"))]);
    let labels: Vec<_> = controls(&reviews[0]).into_iter().map(|(_, l)| l).collect();
    assert_eq!(labels, ["Keep", "View or edit", "Remove"]);
}

#[test]
fn a_full_card_fits_discord() {
    let (_dir, _store, reviews) = fixture(&[ada()]);
    let mut review = reviews[0].clone();
    review.at.page = format!("people/{}.md", "x".repeat(200));
    let notice = SourceReviewNotice {
        reviews: vec![review; MAX_CLAIMS],
    };
    let json = serde_json::to_value(notice_message(&notice)).unwrap();
    assert!(json["content"].as_str().unwrap().chars().count() <= 2000);
    assert_eq!(json["components"].as_array().unwrap().len(), 5);
}

#[test]
fn controls_roundtrip_and_reject_junk() {
    for c in [
        Control::Keep(1),
        Control::Edit(2),
        Control::Remove(3),
        Control::Save {
            id: 4,
            shown: "0123456789abcdef".into(),
        },
    ] {
        assert_eq!(Control::parse(&c.custom_id()), Some(c.clone()));
        assert!(c.custom_id().starts_with(CUSTOM_ID_PREFIX) && c.custom_id().len() < 100);
    }
    for junk in [
        "au:keep:1",
        "wr:keep:x",
        "wr:keep:",
        "wr:keep:1:2",
        "wr:save:1",
        "wr:save:1:",
        "wr:save:1:zz",
        "wr:save:1:0123",
        "wr:burn:1",
    ] {
        assert_eq!(Control::parse(junk), None, "{junk}");
    }
}

#[tokio::test]
async fn view_opens_the_claim_and_save_replaces_it() {
    let (dir, store, reviews) = fixture(&[ada()]);
    let root = dir.path().join("wiki");
    let id = reviews[0].id;
    let modal = serde_json::to_value(edit_modal(&store, Some(&root), id).unwrap()).unwrap();
    assert!(modal["components"][0]["components"][0]["value"]
        .as_str()
        .unwrap()
        .contains("SENTINEL text"));
    let save = Control::parse(modal["custom_id"].as_str().unwrap()).unwrap();
    let reply = handle_control(
        &store,
        Some(&root),
        &save,
        Some("- Reworded (user said, 2026-12-22)".into()),
    )
    .await;
    assert!(
        reply.contains("people/ada.md") && !reply.contains("SENTINEL"),
        "{reply}"
    );
    let page = std::fs::read_to_string(root.join("people/ada.md")).unwrap();
    assert!(page.contains("- Reworded (user said, 2026-12-22)") && !page.contains("SENTINEL text"));
    let again = handle_control(&store, Some(&root), &Control::Remove(id), None).await;
    assert!(again.contains("already"), "{again}");
}

#[tokio::test]
async fn an_edit_control_without_its_modal_changes_nothing() {
    let (dir, store, reviews) = fixture(&[ada()]);
    let root = dir.path().join("wiki");
    let id = reviews[0].id;
    for control in [
        Control::Edit(id),
        Control::Save {
            id,
            shown: reviews[0].at.claim_hash[..16].into(),
        },
    ] {
        assert!(!handle_control(&store, Some(&root), &control, None)
            .await
            .is_empty());
    }
    assert!(handle_control(&store, None, &Control::Remove(id), None)
        .await
        .contains("--wiki-dir"));
    assert_eq!(
        std::fs::read_to_string(root.join("people/ada.md")).unwrap(),
        ada().1
    );
    assert_eq!(store.pending_claim_reviews().unwrap().len(), 1);
}

/// Discord caps a modal field; a longer claim must not open cut short, since
/// saving it would drop the rest.
#[test]
fn a_claim_too_long_for_a_modal_is_edited_elsewhere() {
    let long = format!("- {} (m: C1:{TS})\n", "SENTINEL ".repeat(500));
    let (dir, store, reviews) = fixture(&[("people/ada.md", long)]);
    let why = edit_modal(&store, Some(&dir.path().join("wiki")), reviews[0].id).unwrap_err();
    assert!(
        why.contains("wiki reviews show") && !why.contains("SENTINEL"),
        "{why}"
    );
}

/// Surfaces without buttons get the same text, which names the command.
#[tokio::test]
async fn a_surface_without_buttons_gets_a_digest() {
    use crate::{ApprovalBroker, ApprovalError};
    #[derive(Default)]
    struct Plain(std::sync::Mutex<Vec<String>>);
    #[async_trait::async_trait]
    impl ApprovalBroker for Plain {
        async fn post_approval(
            &self,
            _: &str,
            _: &augmentagent_store::Email,
            _: &str,
        ) -> Result<(), ApprovalError> {
            Ok(())
        }
        async fn post_flag_notice(
            &self,
            _: &augmentagent_store::Email,
            _: &str,
        ) -> Result<(), ApprovalError> {
            Ok(())
        }
        async fn post_digest(&self, title: &str, body: &str) -> Result<(), ApprovalError> {
            self.0.lock().unwrap().push(format!("{title}\n{body}"));
            Ok(())
        }
    }
    let (_dir, _store, reviews) = fixture(&[ada()]);
    let plain = Plain::default();
    plain
        .post_source_review(&SourceReviewNotice { reviews })
        .await
        .unwrap();
    let sent = plain.0.lock().unwrap().concat();
    assert!(
        sent.contains("augmentagent wiki reviews") && !sent.contains("SENTINEL"),
        "{sent}"
    );
}

#[test]
fn a_junk_senders_card_says_why_and_still_hides_the_claim_and_the_sender() {
    let (_dir, _store, mut reviews) = fixture(&[ada()]);
    reviews[0].reason = ReviewReason::Junk;
    let notice = SourceReviewNotice { reviews };
    let content = serde_json::to_value(notice_message(&notice)).unwrap()["content"].as_str().unwrap().to_string();
    assert!(content.contains("You marked a sender as junk on 2026-12-22"), "{content}");
    assert!(content.contains("people/ada.md") && content.contains("wiki reviews"), "{content}");
    assert!(!content.contains("deleted") && !content.contains("SENTINEL"), "{content}");
    assert!(notice.title().contains("junk"), "{}", notice.title());
}
