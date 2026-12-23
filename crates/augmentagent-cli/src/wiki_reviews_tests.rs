//! #3643 — announcing pending reviews once, and marking them on the report.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use augmentagent_approval_discord::source_review::SourceReviewNotice;
use augmentagent_approval_discord::{ApprovalBroker, ApprovalError};
use augmentagent_store::slack_ingest::SlackMessageKey;
use augmentagent_store::{Email, Store};

use crate::wiki_reviews::{announce, report_line};

#[derive(Default)]
struct Cards {
    down: AtomicBool,
    sizes: Mutex<Vec<usize>>,
}

#[async_trait]
impl ApprovalBroker for Cards {
    async fn post_approval(&self, _: &str, _: &Email, _: &str) -> Result<(), ApprovalError> {
        Ok(())
    }
    async fn post_flag_notice(&self, _: &Email, _: &str) -> Result<(), ApprovalError> {
        Ok(())
    }
    async fn post_source_review(&self, n: &SourceReviewNotice) -> Result<(), ApprovalError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(ApprovalError::Discord("down".into()));
        }
        self.sizes.lock().unwrap().push(n.reviews.len());
        Ok(())
    }
}

#[tokio::test]
async fn pending_claims_are_announced_once_and_retried_after_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();
    let wiki = dir.path().join("wiki");
    std::fs::create_dir_all(wiki.join("people")).unwrap();
    let mut page = String::new();
    for i in 0..7 {
        page.push_str(&format!("- Claim {i} (m: C1:1700000000.000100)\n"));
    }
    page.push_str("- Other (m: C1:1700000000.000200)\n");
    std::fs::write(wiki.join("people/ada.md"), page).unwrap();
    for ts in ["1700000000.000100", "1700000000.000200"] {
        store
            .apply_slack_delete(&SlackMessageKey::new("T1", "C1", ts).unwrap(), 5)
            .unwrap();
    }
    augmentagent_wiki::source_review::scan(&store, &wiki, 5).unwrap();

    let cards = Cards::default();
    cards.down.store(true, Ordering::SeqCst);
    assert!(announce(&store, &cards, 6).await.is_err());
    cards.down.store(false, Ordering::SeqCst);
    assert_eq!(announce(&store, &cards, 7).await.unwrap(), 8);
    assert_eq!(announce(&store, &cards, 8).await.unwrap(), 0);
    assert_eq!(*cards.sizes.lock().unwrap(), [5, 2, 1]);
}

#[test]
fn the_report_lists_waiting_pages_and_is_silent_without_any() {
    assert_eq!(report_line(&BTreeMap::new()), "");
    let one = report_line(&BTreeMap::from([
        ("people/ada.md".to_string(), 2),
        ("about/x.md".to_string(), 1),
    ]));
    assert!(one.contains("about/x.md (1), people/ada.md (2)"), "{one}");
    assert!(one.contains("deleted") && one.ends_with('\n'), "{one}");
    let many: BTreeMap<String, usize> =
        (0..25).map(|i| (format!("people/p{i:02}.md"), 1)).collect();
    assert!(report_line(&many).contains("and 5 more"));
}
