//! `augmentagent wiki jobs` and the doctor line for stored wiki-ingest jobs.
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use augmentagent_channel_core::ingest::{waiting_text, IngestSchema, SchemaLoader};
use augmentagent_store::ingest_jobs::{IngestJobRow, IngestJobState};
use augmentagent_store::Store;

pub(crate) fn run(store: &Store, retry: bool, limit: usize) -> Result<()> {
    if retry {
        let n = store.retry_failed_ingest_jobs(chrono::Utc::now().timestamp_millis())?;
        println!("{n} failed job(s) queued again; the daemon runs them");
    }
    print!("{}", render(&store.ingest_jobs(limit)?, &summary(store)?));
    Ok(())
}

/// The wiki schema plus the rule that a personal recording leaves no trace.
pub(crate) fn meeting_schema(schema: &str) -> String {
    format!(
        "{schema}\n{}",
        augmentagent_channel_fotw::distill::RELEVANCE_GATE
    )
}

/// Reads the schema file each time a stored job runs, so a retry after an
/// update follows the current rules.
pub(crate) fn schema_loader(path: PathBuf) -> SchemaLoader {
    Arc::new(move |schema| {
        let wiki = std::fs::read_to_string(&path).ok()?;
        Some(match schema {
            IngestSchema::Wiki => wiki,
            IngestSchema::Meeting => meeting_schema(&wiki),
        })
    })
}

fn summary(store: &Store) -> Result<String> {
    let counts = store.ingest_job_counts()?;
    if counts.is_empty() {
        return Ok("no stored wiki ingest jobs".into());
    }
    let parts: Vec<_> = counts
        .iter()
        .map(|(state, n)| format!("{n} {}", state.as_str()))
        .collect();
    let mut out = format!("wiki ingest jobs: {}", parts.join(", "));
    if let Some((count, oldest)) = store.ingest_backlog()? {
        let now = chrono::Utc::now().timestamp_millis();
        out.push_str(&format!("; {}", waiting_text(count, oldest, now)));
    }
    Ok(out)
}

/// Ids, states and errors only; message text stays in the store.
fn render(rows: &[IngestJobRow], summary: &str) -> String {
    let mut out = format!("{summary}\n");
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
    let failed = store
        .ingest_job_counts()
        .map(|counts| counts.iter().any(|(s, _)| *s == IngestJobState::Failed));
    match (failed, summary(store)) {
        (Ok(failed), Ok(line)) => (failed, line),
        (Err(e), _) => (true, format!("wiki ingest job check failed: {e:#}")),
        (_, Err(e)) => (true, format!("wiki ingest job check failed: {e:#}")),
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
            schema_id: "wiki",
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
        let text = render(&store.ingest_jobs(9).unwrap(), &summary(&store).unwrap());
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
    fn the_schema_is_read_when_a_job_runs_and_meetings_add_their_gate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schema.md");
        let load = schema_loader(path.clone());
        assert_eq!(load(IngestSchema::Wiki), None);
        for rules in ["old rules", "new rules"] {
            std::fs::write(&path, rules).unwrap();
            assert_eq!(load(IngestSchema::Wiki).unwrap(), rules);
            let meeting = load(IngestSchema::Meeting).unwrap();
            assert!(meeting.starts_with(rules), "{meeting}");
            assert!(meeting.ends_with(augmentagent_channel_fotw::distill::RELEVANCE_GATE));
        }
    }

    #[test]
    fn doctor_reports_how_many_jobs_wait_and_since_when() {
        let (_dir, store) = failed_job();
        assert!(
            !health(&store).1.contains("waiting"),
            "{}",
            health(&store).1
        );
        let stored = chrono::Utc::now().timestamp_millis() - 3 * 60 * 60 * 1000 - 1;
        for message_id in ["m-2", "m-3"] {
            let job = NewIngestJob {
                message_id,
                platform: "gmail",
                trigger: "sent",
                payload: "{}",
                schema_id: "wiki",
                wiki_root: "/w",
            };
            store.enqueue_ingest_job(&job, stored).unwrap();
        }
        let (_, message) = health(&store);
        assert!(message.contains("2 waiting, oldest 3h"), "{message}");
    }

    /// The daemon arm of `main` has no seam to call, so this reads it: jobs
    /// are stored before any command can start one, and a daemon that is not
    /// a dry run replays them on the same pool.
    #[test]
    fn main_stores_jobs_and_the_daemon_replays_them() {
        let src = include_str!("main.rs");
        let main = &src[src.find("async fn main(").unwrap()..];
        let journal = main
            .find("ingest::IngestPool::global().set_journal(")
            .unwrap();
        assert!(journal < main.find("    match cli.cmd {\n").unwrap());
        let replay = main.find("ingest::replay_ingest_jobs(").unwrap();
        assert!(main[..replay]
            .rfind("if !dry_run {")
            .is_some_and(|at| replay - at < 200));
        let call = &main[replay..replay + 250];
        assert!(call.contains("IngestPool::global()") && call.contains("shutdown.clone()"));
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
