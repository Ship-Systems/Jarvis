//! How the one-shot `calendar poll-once` ends (#3651, #3652).

use std::time::Duration;

use augmentagent_channel_core::ingest::IngestPool;

use crate::channel::PollOutcome;

/// Error when any account failed. Callers finish the other accounts first.
pub fn require_all_accounts(failed: usize, total: usize) -> anyhow::Result<()> {
    anyhow::ensure!(
        failed == 0,
        "{failed} of {total} calendar accounts failed; see the errors above"
    );
    Ok(())
}

/// Hold a one-shot process open until its person-page ingests finish, then
/// decide whether the run succeeded.
///
/// Every event is already marked processed by now, so an ingest that is cut
/// off, refused or failed is never retried: each of those is an error. A
/// failed poll still waits, because other accounts may have queued work. A dry
/// run queues nothing and does not wait.
pub async fn finish_poll(
    polled: anyhow::Result<PollOutcome>,
    pool: &IngestPool,
    timeout: Duration,
    dry_run: bool,
) -> anyhow::Result<()> {
    let mut problems = Vec::new();
    if !dry_run {
        let drained = pool.wait_idle(timeout).await;
        let s = pool.stats();
        if !drained || s.dropped > 0 || s.failed > 0 {
            problems.push(format!(
                "person-page ingest did not finish cleanly: {} queued, {} in flight, {} dropped, {} failed",
                s.queued, s.in_flight, s.dropped, s.failed
            ));
        }
    }
    if let Err(e) = polled.and_then(|o| {
        require_all_accounts(o.errors + o.forbidden_accounts, o.accounts_polled)
    }) {
        problems.insert(0, format!("{e:#}"));
    }
    anyhow::ensure!(problems.is_empty(), "{}", problems.join("; "));
    Ok(())
}
