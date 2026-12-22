//! `augmentagent wiki jobs` and the doctor line for stored wiki-ingest jobs.
use anyhow::Result;
use augmentagent_store::ingest_jobs::{IngestJobRow, IngestJobState};
use augmentagent_store::Store;

pub(crate) fn run(store: &Store, retry: bool, limit: usize) -> Result<()> {
    if retry {
        let n = store.retry_failed_ingest_jobs(chrono::Utc::now().timestamp_millis())?;
        println!("{n} failed job(s) queued again; the daemon runs them");
    }
    print!(
        "{}",
        render(&store.ingest_jobs(limit)?, &store.ingest_job_counts()?)
    );
    Ok(())
}

fn summary(counts: &[(IngestJobState, i64)]) -> String {
    if counts.is_empty() {
        return "no stored wiki ingest jobs".into();
    }
    let parts: Vec<_> = counts
        .iter()
        .map(|(state, n)| format!("{n} {}", state.as_str()))
        .collect();
    format!("wiki ingest jobs: {}", parts.join(", "))
}

/// Ids, states and errors only; message text stays in the store.
fn render(rows: &[IngestJobRow], counts: &[(IngestJobState, i64)]) -> String {
    let mut out = summary(counts) + "\n";
    for row in rows {
        out.push_str(&format!(
            "{}\t{}\t{}\tattempts={}\t{}\n",
            row.state.as_str(),
            row.message_id,
            row.trigger,
            row.attempts,
            row.last_error.replace(['\n', '\t'], " "),
        ));
    }
    out
}

/// `(needs attention, message)` for `augmentagent doctor`.
pub(crate) fn health(store: &Store) -> (bool, String) {
    match store.ingest_job_counts() {
        Ok(counts) => (
            counts
                .iter()
                .any(|(state, _)| *state == IngestJobState::Failed),
            summary(&counts),
        ),
        Err(e) => (true, format!("wiki ingest job check failed: {e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_store::ingest_jobs::NewIngestJob;

    fn failed_job() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("d.db")).unwrap();
        let job = NewIngestJob {
            message_id: "m-1",
            platform: "gmail",
            trigger: "sent",
            payload: "private message text",
            schema: "s",
            wiki_root: "/w",
        };
        let id = store.enqueue_ingest_job(&job, 0).unwrap();
        store
            .claim_ingest_job(&id, "t", 0, 1_000, 1)
            .unwrap()
            .unwrap();
        store
            .retry_ingest_job(&id, "t", 0, 1, 1, "synthetic outage")
            .unwrap();
        (dir, store)
    }

    #[test]
    fn a_failed_job_is_listed_without_its_text_and_can_be_retried() {
        let (_dir, store) = failed_job();
        let text = render(
            &store.ingest_jobs(9).unwrap(),
            &store.ingest_job_counts().unwrap(),
        );
        assert!(text.contains("1 failed"), "{text}");
        assert!(
            text.contains("m-1") && text.contains("sent") && text.contains("synthetic outage"),
            "{text}"
        );
        assert!(!text.contains("private message text"), "{text}");
        run(&store, true, 9).unwrap();
        assert_eq!(
            store.ingest_job_counts().unwrap(),
            [(IngestJobState::Pending, 1)]
        );
    }

    #[test]
    fn doctor_flags_failed_jobs_only() {
        let (_dir, store) = failed_job();
        let (bad, message) = health(&store);
        assert!(bad && message.contains("1 failed"), "{message}");
        store.retry_failed_ingest_jobs(1).unwrap();
        let (bad, message) = health(&store);
        assert!(!bad && message.contains("1 pending"), "{message}");
    }
}
