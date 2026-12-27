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
    summaries: Mutex<Vec<String>>,
}

impl Cards {
    fn posted(&self) -> (usize, usize) {
        (
            self.sizes.lock().unwrap().len(),
            self.summaries.lock().unwrap().len(),
        )
    }
}

#[async_trait]
impl ApprovalBroker for Cards {
    async fn post_approval(&self, _: &str, _: &Email, _: &str) -> Result<(), ApprovalError> {
        Ok(())
    }
    async fn post_flag_notice(&self, _: &Email, _: &str) -> Result<(), ApprovalError> {
        Ok(())
    }
    async fn post_digest(&self, title: &str, body: &str) -> Result<(), ApprovalError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(ApprovalError::Discord("down".into()));
        }
        self.summaries
            .lock()
            .unwrap()
            .push(format!("{title}\n{body}"));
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

const MIN: i64 = 60_000;
const DAY: i64 = 24 * 60 * MIN;

/// `n` deleted messages, each cited on a page of its own.
fn cleared_out(dir: &std::path::Path, n: usize) -> Store {
    let store = Store::open(dir.join("data.db")).unwrap();
    let people = dir.join("wiki/people");
    std::fs::create_dir_all(&people).unwrap();
    for i in 0..n {
        let ts = format!("1700000000.{i:06}");
        let page = format!("- SENTINEL {i} (m: C1:{ts})\n");
        std::fs::write(people.join(format!("p{i:02}.md")), page).unwrap();
        store
            .apply_slack_delete(&SlackMessageKey::new("T1", "C1", &ts).unwrap(), i as i64)
            .unwrap();
    }
    augmentagent_wiki::source_review::scan(&store, &dir.join("wiki"), 5).unwrap();
    store
}

/// Clearing out many cited notes at once must not flood the owner, and must
/// not lose any of them.
#[tokio::test]
async fn a_mass_deletion_is_capped_summarised_once_and_finished_later() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = cleared_out(dir.path(), 20);
    let cards = Cards::default();
    let mut now = DAY;
    announce(&store, &cards, now).await.unwrap();
    assert_eq!(cards.posted(), (3, 0), "one scan posts a few cards");
    for _ in 0..10 {
        now += MIN;
        // A restart does not give the budget back.
        drop(store);
        store = Store::open(dir.path().join("data.db")).unwrap();
        announce(&store, &cards, now).await.unwrap();
    }
    assert_eq!(cards.posted(), (6, 1), "one day's cards, then one summary");
    let summary = cards.summaries.lock().unwrap()[0].clone();
    assert!(
        summary.contains("14 more") && summary.contains("augmentagent wiki reviews"),
        "{summary}"
    );
    assert!(!summary.contains("SENTINEL"), "{summary}");
    // Every claim is still listed and its page still marked.
    assert_eq!(store.pending_claim_reviews().unwrap().len(), 20);
    assert_eq!(store.pages_awaiting_source_review().unwrap().len(), 20);

    // Each later day posts its share until every claim has had a card.
    for _ in 0..4 {
        now += DAY;
        for scan in 0..5 {
            announce(&store, &cards, now + scan * MIN).await.unwrap();
        }
        now += 5 * MIN;
    }
    assert_eq!(
        cards.posted(),
        (20, 3),
        "no summary once nothing is left over"
    );
    assert!(store
        .pending_claim_reviews()
        .unwrap()
        .iter()
        .all(|r| r.notified));
}

#[tokio::test]
async fn claims_decided_before_their_card_leave_the_queue_and_a_failed_summary_is_retried() {
    let dir = tempfile::tempdir().unwrap();
    let store = cleared_out(dir.path(), 8);
    let cards = Cards::default();
    announce(&store, &cards, DAY).await.unwrap();
    announce(&store, &cards, DAY + MIN).await.unwrap();
    assert_eq!(
        cards.posted(),
        (6, 1),
        "the pass that spends the budget says so"
    );

    let other = tempfile::tempdir().unwrap();
    let store = cleared_out(other.path(), 7);
    let cards = Cards::default();
    announce(&store, &cards, DAY).await.unwrap();
    // The last claim is settled from the command line: nothing to summarise.
    let last = store.pending_claim_reviews().unwrap()[6].id;
    let kept = augmentagent_store::source_deletions::ClaimReviewStatus::Kept;
    store.settle_claim_review(last, kept, None, DAY).unwrap();
    announce(&store, &cards, DAY + MIN).await.unwrap();
    announce(&store, &cards, DAY + 2 * MIN).await.unwrap();
    assert_eq!(cards.posted(), (6, 0));

    // More arrive with the budget spent; the summary fails, then goes out.
    let more = cleared_out(other.path(), 9);
    cards.down.store(true, Ordering::SeqCst);
    assert!(announce(&more, &cards, DAY + 3 * MIN).await.is_err());
    cards.down.store(false, Ordering::SeqCst);
    announce(&more, &cards, DAY + 33 * MIN).await.unwrap();
    announce(&more, &cards, DAY + 34 * MIN).await.unwrap();
    assert_eq!(cards.posted(), (6, 1));
}

/// Every message of a junk sender is one subject: the owner gets one list, not
/// a card per message.
#[tokio::test]
async fn a_junk_senders_claims_share_cards() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("data.db")).unwrap();
    let wiki = dir.path().join("wiki");
    std::fs::create_dir_all(wiki.join("people")).unwrap();
    let mut page = String::new();
    for i in 0..4 {
        store.upsert_message_trust("gmail", &format!("g{i}"), "email:spam@x.example", "junk", &[], 1, 1).unwrap();
        page.push_str(&format!("- Claim {i} (m: g{i})\n"));
    }
    std::fs::write(wiki.join("people/ada.md"), page).unwrap();
    assert_eq!(store.review_junk_sender("gmail", "email:spam@x.example", 5).unwrap(), 4);
    augmentagent_wiki::source_review::scan(&store, &wiki, 5).unwrap();
    let cards = Cards::default();
    assert_eq!(announce(&store, &cards, 6).await.unwrap(), 4);
    assert_eq!(*cards.sizes.lock().unwrap(), [4]);
}
