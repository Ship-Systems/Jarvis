//! #3643 — wiki claims whose source message was deleted: the daemon worker
//! that finds them and posts the owner's review cards, and `augmentagent wiki
//! reviews`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use augmentagent_approval_discord::source_review::{
    describe, handle_control, Control, SourceReviewNotice, MAX_CLAIMS,
};
use augmentagent_approval_discord::ApprovalBroker;
use augmentagent_store::source_deletions::ClaimReview;
use augmentagent_store::Store;
use tokio_util::sync::CancellationToken;

const TICK: Duration = Duration::from_secs(60);
/// Wait after a card could not be posted.
const RETRY: Duration = Duration::from_secs(30 * 60);
const LIST_CAP: usize = 20;

#[derive(Clone, clap::Subcommand)]
pub enum Op {
    /// Print one claim as it is on the page now.
    Show { id: i64 },
    /// Leave the claim as it is and close the review.
    Keep { id: i64 },
    /// Take the claim out of the page.
    Remove { id: i64 },
    /// Replace the claim by the text on stdin.
    Edit { id: i64 },
}

/// The pages waiting for a review, as a line of the freshness report. Empty
/// when there are none.
pub fn report_line(pages: &BTreeMap<String, usize>) -> String {
    if pages.is_empty() {
        return String::new();
    }
    let rows: Vec<String> = pages
        .iter()
        .take(LIST_CAP)
        .map(|(page, n)| format!("{page} ({n})"))
        .collect();
    let more = match pages.len().saturating_sub(LIST_CAP) {
        0 => String::new(),
        n => format!(", … and {n} more"),
    };
    format!(
        "- a cited source was deleted, waiting for your review (`augmentagent wiki reviews`): {}{more}\n",
        rows.join(", ")
    )
}

/// Post the reviews the owner has not been told about, one card per deleted
/// source and up to [`MAX_CLAIMS`] claims a card. Returns how many claims
/// were posted.
pub async fn announce(store: &Store, broker: &dyn ApprovalBroker, now_ms: i64) -> Result<usize> {
    let mut by_source: BTreeMap<(i64, String), Vec<ClaimReview>> = BTreeMap::new();
    for review in store
        .pending_claim_reviews()?
        .into_iter()
        .filter(|r| !r.notified)
    {
        by_source
            .entry((review.deleted_at_ms, review.source_id.clone()))
            .or_default()
            .push(review);
    }
    let mut posted = 0;
    for reviews in by_source.values().flat_map(|all| all.chunks(MAX_CLAIMS)) {
        let notice = SourceReviewNotice {
            reviews: reviews.to_vec(),
        };
        broker
            .post_source_review(&notice)
            .await
            .context("posting a wiki source review")?;
        let ids: Vec<i64> = reviews.iter().map(|r| r.id).collect();
        store.mark_claim_reviews_notified(&ids, now_ms)?;
        posted += ids.len();
    }
    Ok(posted)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `serve`: scan for new deletions every minute and post what they flag.
pub async fn run_loop(
    store: Arc<Store>,
    broker: Arc<dyn ApprovalBroker>,
    root: PathBuf,
    shutdown: CancellationToken,
) -> Result<()> {
    let mut interval = tokio::time::interval(TICK);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut post_after = tokio::time::Instant::now();
    loop {
        tokio::select! { _ = shutdown.cancelled() => return Ok(()), _ = interval.tick() => {} }
        let (scan_store, scan_root) = (Arc::clone(&store), root.clone());
        let scan = tokio::task::spawn_blocking(move || {
            augmentagent_wiki::source_review::scan(&scan_store, &scan_root, now_ms())
        });
        match scan.await? {
            Ok(r) if r != Default::default() => tracing::info!(
                events = r.events,
                queued = r.queued,
                gone = r.gone,
                unreadable = r.unreadable,
                "scanned the wiki for claims whose source was deleted"
            ),
            Ok(_) => {}
            Err(e) => tracing::warn!("deleted-source wiki scan failed: {e:#}"),
        }
        if tokio::time::Instant::now() < post_after {
            continue;
        }
        if let Err(e) = announce(&store, broker.as_ref(), now_ms()).await {
            tracing::warn!("{e:#}; trying again in 30 minutes");
            post_after = tokio::time::Instant::now() + RETRY;
        }
    }
}

/// `augmentagent wiki reviews`.
pub async fn run(store: &Store, root: &Path, op: Option<Op>) -> Result<()> {
    let find = |id| {
        store
            .claim_review(id)?
            .with_context(|| format!("no wiki review {id}"))
    };
    let (control, text) = match op {
        None => {
            let pending = store.pending_claim_reviews()?;
            if pending.is_empty() {
                println!("no wiki claims are waiting for a review");
            }
            for review in &pending {
                println!("{}: {}", review.id, describe(review));
            }
            return Ok(());
        }
        Some(Op::Show { id }) => {
            let text = augmentagent_wiki::source_review::claim_text(root, &find(id)?)?;
            println!("{}", text.context("the claim is no longer on its page")?);
            return Ok(());
        }
        Some(Op::Keep { id }) => (Control::Keep(id), None),
        Some(Op::Remove { id }) => (Control::Remove(id), None),
        Some(Op::Edit { id }) => {
            let text = std::io::read_to_string(std::io::stdin()).context("reading the new text")?;
            (Control::save(&find(id)?), Some(text))
        }
    };
    println!(
        "{}",
        handle_control(store, Some(root), &control, text).await
    );
    Ok(())
}
