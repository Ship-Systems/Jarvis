//! #3643 — a deleted source message flags the claims that cite it; only the
//! owner's decision changes a page.
use std::path::Path;

use augmentagent_store::slack_ingest::SlackMessageKey;
use augmentagent_store::source_deletions::{ClaimReview, ClaimReviewStatus, RESCAN_AFTER_MS};
use augmentagent_store::Store;
use augmentagent_wiki::source_review::{claim_text, decide, scan, Decision, Outcome};

const TS: &str = "1700000000.000100";
const CLAIM: &str = "- Send the deck SENTINEL (m: C1:1700000000.000100)";

struct Fixture {
    dir: tempfile::TempDir,
    store: Store,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("data.db")).unwrap();
        for sub in ["people", "projects", "about", "journal"] {
            std::fs::create_dir_all(dir.path().join("wiki").join(sub)).unwrap();
        }
        Self { dir, store }
    }
    fn root(&self) -> std::path::PathBuf {
        self.dir.path().join("wiki")
    }
    fn write(&self, rel: &str, body: &str) {
        std::fs::write(self.root().join(rel), body).unwrap();
    }
    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root().join(rel)).unwrap()
    }
    fn delete(&self, now: i64) {
        let key = SlackMessageKey::new("T1", "C1", TS).unwrap();
        self.store.apply_slack_delete(&key, now).unwrap();
    }
    fn pending(&self) -> Vec<ClaimReview> {
        self.store.pending_claim_reviews().unwrap()
    }
    async fn decide(&self, id: i64, decision: Decision) -> Outcome {
        decide(&self.store, &self.root(), id, decision, 500)
            .await
            .unwrap()
    }
}

fn ada() -> String {
    format!("---\nkind: person\nsources: [C1:{TS}]\n---\n\n# Ada\n\n## Commitments\n\n{CLAIM}\n- Call Bob (m: other-message)\n")
}

fn done(page: &str, status: ClaimReviewStatus) -> Outcome {
    Outcome::Done {
        page: page.into(),
        status,
    }
}

#[test]
fn a_deletion_queues_one_review_per_citing_page_and_changes_nothing() {
    let f = Fixture::new();
    f.write("people/ada.md", &ada());
    f.write(
        "projects/x.md",
        &format!(
            "---\nsources: [C1:{TS}, other-message]\n---\n\nPlan (m: C1:{TS}) (m: other-message)\n"
        ),
    );
    f.write("about/facts.md", &format!("- Fact (m: C1:{TS})\n"));
    f.write(
        "people/bob.md",
        "- Unrelated (user said, 2026-11-01) (m: gone-long-ago)\n",
    );
    f.write("journal/x.md", &format!("machine-managed C1:{TS}\n"));
    f.write("log.md", &format!("- Ingest C1:{TS}\n"));
    let before = f.read("people/ada.md");

    // Unresolved citations alone are not deletions.
    assert_eq!(scan(&f.store, &f.root(), 50).unwrap().queued, 0);
    f.delete(100);
    let report = scan(&f.store, &f.root(), 100).unwrap();
    assert_eq!((report.events, report.queued), (1, 3));
    let pending = f.pending();
    let got: Vec<(&str, i64)> = pending
        .iter()
        .map(|r| (r.at.page.as_str(), r.at.other_sources))
        .collect();
    assert_eq!(
        got,
        [
            ("about/facts.md", 0),
            ("people/ada.md", 0),
            ("projects/x.md", 1)
        ]
    );
    assert_eq!(f.read("people/ada.md"), before);

    // Nothing stored holds the claim's words.
    let dump: String = f
        .store
        .with_conn(|c| {
            let mut stmt = c.prepare("SELECT * FROM wiki_claim_reviews")?;
            let n = stmt.column_count();
            let rows = stmt.query_map([], |r| {
                (0..n)
                    .map(|i| r.get_ref(i).map(|v| format!("{v:?}")))
                    .collect::<Result<String, _>>()
            })?;
            rows.collect()
        })
        .unwrap();
    assert!(!dump.contains("SENTINEL"), "{dump}");
}

#[test]
fn a_repeated_event_and_an_uncited_id_queue_nothing_more() {
    let f = Fixture::new();
    f.write("people/ada.md", &ada());
    f.delete(100);
    f.delete(110);
    scan(&f.store, &f.root(), 120).unwrap();
    assert_eq!(
        scan(&f.store, &f.root(), 120 + RESCAN_AFTER_MS)
            .unwrap()
            .queued,
        0
    );
    assert_eq!(f.pending().len(), 1);

    let nobody = SlackMessageKey::new("T1", "C1", "1700000000.000999").unwrap();
    f.store.apply_slack_delete(&nobody, 200).unwrap();
    let report = scan(&f.store, &f.root(), 200).unwrap();
    assert_eq!((report.events, report.queued), (1, 0));
}

/// An ingest already running when the message went writes its claim later.
#[test]
fn a_claim_written_just_after_the_deletion_is_still_found() {
    let f = Fixture::new();
    f.delete(100);
    assert_eq!(scan(&f.store, &f.root(), 100).unwrap().queued, 0);
    f.write("people/ada.md", &ada());
    assert_eq!(
        scan(&f.store, &f.root(), 100 + RESCAN_AFTER_MS)
            .unwrap()
            .queued,
        1
    );
}

/// A wiki that cannot be read keeps the event for the next pass.
#[test]
fn an_unreadable_wiki_does_not_lose_the_event() {
    let f = Fixture::new();
    f.delete(100);
    assert!(scan(&f.store, Path::new("/nonexistent-wiki"), 100).is_err());
    f.write("people/ada.md", &ada());
    assert_eq!(scan(&f.store, &f.root(), 100).unwrap().queued, 1);
}

#[tokio::test]
async fn keep_leaves_the_page_and_settles_the_review() {
    let f = Fixture::new();
    f.write("people/ada.md", &ada());
    f.delete(100);
    scan(&f.store, &f.root(), 100).unwrap();
    let id = f.pending()[0].id;
    assert_eq!(
        f.decide(id, Decision::Keep).await,
        done("people/ada.md", ClaimReviewStatus::Kept)
    );
    assert_eq!(f.read("people/ada.md"), ada());
    assert_eq!(
        f.decide(id, Decision::Remove).await,
        Outcome::AlreadySettled(ClaimReviewStatus::Kept)
    );
    assert_eq!(f.read("people/ada.md"), ada());
    assert_eq!(
        scan(&f.store, &f.root(), 100 + RESCAN_AFTER_MS)
            .unwrap()
            .queued,
        0
    );
    assert_eq!(f.decide(999, Decision::Keep).await, Outcome::NoSuchReview);
}

#[tokio::test]
async fn remove_takes_the_claim_out_of_the_page_and_the_index() {
    let f = Fixture::new();
    f.write(
        "people/ada.md",
        &format!("---\nsources: [C1:{TS}]\n---\n\n# Ada\n\n{CLAIM}\n\nNext to go (m: C1:{TS})\n"),
    );
    f.delete(100);
    scan(&f.store, &f.root(), 100).unwrap();
    augmentagent_wiki::rebuild_index(&f.root(), &|_| None).unwrap();
    let ids: Vec<i64> = f.pending().iter().map(|r| r.id).collect();
    assert_eq!(ids.len(), 2);
    assert_eq!(
        f.decide(ids[0], Decision::Remove).await,
        done("people/ada.md", ClaimReviewStatus::Removed)
    );
    assert!(!f.read("people/ada.md").contains("SENTINEL"));
    assert!(
        !f.read("people/index.md").contains("SENTINEL"),
        "the summary was derived from the claim"
    );
    // Our own write does not count as a change to the page's other claims.
    assert_eq!(
        f.decide(ids[1], Decision::Remove).await,
        done("people/ada.md", ClaimReviewStatus::Removed)
    );
    assert!(f.store.pages_awaiting_source_review().unwrap().is_empty());
}

#[tokio::test]
async fn a_page_changed_since_the_review_is_not_edited_until_asked_again() {
    let f = Fixture::new();
    f.write("people/ada.md", &ada());
    f.delete(100);
    scan(&f.store, &f.root(), 100).unwrap();
    let id = f.pending()[0].id;
    let changed = ada().replace("Call Bob", "Call Bob twice");
    f.write("people/ada.md", &changed);
    assert_eq!(
        f.decide(id, Decision::Remove).await,
        Outcome::PageChanged {
            page: "people/ada.md".into()
        }
    );
    assert_eq!(f.read("people/ada.md"), changed);
    assert_eq!(
        f.decide(id, Decision::Remove).await,
        done("people/ada.md", ClaimReviewStatus::Removed)
    );
    assert!(f.read("people/ada.md").contains("Call Bob twice"));
}

#[tokio::test]
async fn edit_replaces_only_the_claim_that_was_shown() {
    let f = Fixture::new();
    f.write("people/ada.md", &ada());
    f.delete(100);
    scan(&f.store, &f.root(), 100).unwrap();
    let review = f.pending().remove(0);
    assert_eq!(
        claim_text(&f.root(), &review).unwrap().as_deref(),
        Some(CLAIM)
    );
    let edit = |shown: &str| Decision::Edit {
        shown: shown.into(),
        text: "- Deck sent (user said, 2026-12-01)".into(),
    };
    assert_eq!(
        f.decide(review.id, edit("0123456789abcdef")).await,
        Outcome::PageChanged {
            page: "people/ada.md".into()
        }
    );
    assert_eq!(
        f.decide(review.id, edit(&review.at.claim_hash[..16])).await,
        done("people/ada.md", ClaimReviewStatus::Edited)
    );
    let page = f.read("people/ada.md");
    assert!(
        page.contains("- Deck sent (user said, 2026-12-01)\n- Call Bob")
            && !page.contains("SENTINEL"),
        "{page}"
    );
    // `sources:` still lists the message; that alone does not ask again.
    assert_eq!(
        scan(&f.store, &f.root(), 100 + RESCAN_AFTER_MS)
            .unwrap()
            .queued,
        0
    );
}

#[tokio::test]
async fn a_claim_the_owner_removed_by_hand_closes_its_review() {
    let f = Fixture::new();
    f.write("people/ada.md", &ada());
    f.delete(100);
    scan(&f.store, &f.root(), 100).unwrap();
    let id = f.pending()[0].id;
    f.write("people/ada.md", "# Ada\n");
    assert_eq!(scan(&f.store, &f.root(), 200).unwrap().gone, 1);
    assert_eq!(
        f.decide(id, Decision::Remove).await,
        Outcome::AlreadySettled(ClaimReviewStatus::Gone)
    );

    // A claim reworded meanwhile still cites the source, so it is asked about.
    f.write("people/bob.md", &format!("- One (m: C1:{TS})\n"));
    scan(&f.store, &f.root(), 100 + RESCAN_AFTER_MS).unwrap();
    f.write("people/bob.md", &format!("- One, reworded (m: C1:{TS})\n"));
    let report = scan(&f.store, &f.root(), 101 + RESCAN_AFTER_MS).unwrap();
    assert_eq!((report.gone, report.queued, f.pending().len()), (1, 1, 1));
}

#[cfg(unix)]
#[tokio::test]
async fn a_page_replaced_by_a_symlink_is_never_written() {
    let f = Fixture::new();
    f.write("people/ada.md", &ada());
    f.delete(100);
    scan(&f.store, &f.root(), 100).unwrap();
    let id = f.pending()[0].id;
    let outside = f.dir.path().join("outside.md");
    std::fs::write(&outside, ada()).unwrap();
    std::fs::remove_file(f.root().join("people/ada.md")).unwrap();
    std::os::unix::fs::symlink(&outside, f.root().join("people/ada.md")).unwrap();
    assert_eq!(
        f.decide(id, Decision::Remove).await,
        Outcome::Gone {
            page: "people/ada.md".into()
        }
    );
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), ada());
}

/// A page can be renamed or merged into another long after the deletion.
#[test]
fn a_claim_that_moves_to_another_page_is_asked_about_there() {
    let f = Fixture::new();
    f.write("people/ada.md", &ada());
    f.delete(100);
    scan(&f.store, &f.root(), 100).unwrap();
    let second = 100 + RESCAN_AFTER_MS;
    scan(&f.store, &f.root(), second).unwrap();
    std::fs::rename(
        f.root().join("people/ada.md"),
        f.root().join("people/ada-q.md"),
    )
    .unwrap();
    let moved = second + 1000;
    assert_eq!(scan(&f.store, &f.root(), moved).unwrap().gone, 1);
    assert_eq!(
        scan(&f.store, &f.root(), moved + RESCAN_AFTER_MS)
            .unwrap()
            .queued,
        1
    );
    assert_eq!(f.pending()[0].at.page, "people/ada-q.md");
}

/// The wiki directory being away for a moment is not claims disappearing.
#[test]
fn an_absent_wiki_does_not_close_reviews() {
    let f = Fixture::new();
    f.write("people/ada.md", &ada());
    f.delete(100);
    scan(&f.store, &f.root(), 100).unwrap();
    let away = f.dir.path().join("away");
    std::fs::rename(f.root(), &away).unwrap();
    assert!(scan(&f.store, &f.root(), 200).is_err());
    std::fs::rename(&away, f.root()).unwrap();
    assert_eq!(f.pending().len(), 1);
}

/// Once the owner has a card, the background scan must not vouch for a page
/// that changed after it: Remove still has to notice.
#[tokio::test]
async fn a_scan_does_not_hide_a_change_from_an_announced_review() {
    let f = Fixture::new();
    f.write("people/ada.md", &ada());
    f.delete(100);
    scan(&f.store, &f.root(), 100).unwrap();
    let id = f.pending()[0].id;
    let first = ada().replace("Call Bob", "Call Bob twice");
    f.write("people/ada.md", &first);
    // Not announced yet: the card will show the page as it is now.
    scan(&f.store, &f.root(), 200).unwrap();
    f.store.mark_claim_reviews_notified(&[id], 210).unwrap();
    let second = first.replace("twice", "again");
    f.write("people/ada.md", &second);
    scan(&f.store, &f.root(), 300).unwrap();
    let changed = Outcome::PageChanged {
        page: "people/ada.md".into(),
    };
    assert_eq!(f.decide(id, Decision::Remove).await, changed);
    assert_eq!(f.read("people/ada.md"), second);
}
