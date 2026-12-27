//! Loads the cases and drives them through the production ingest path.
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use augmentagent_channel_core::decision::DecisionKind;
use augmentagent_channel_core::ingest::{
    spawn_ingest_on, IngestPool, IngestPoolConfig, IngestTrigger,
};
use augmentagent_channel_core::reasoner::ReasonerError;
use augmentagent_channel_core::{Reasoner, ReasonerOpts};
use augmentagent_store::Email;
use futures::StreamExt;
use serde::Deserialize;

use crate::grader::{Check, Pages};
use crate::report::{Failure, Run};

/// Cases running at once, each its own CLI process.
pub const PARALLEL: usize = 3;

const SCHEMA: &str = include_str!("../../../../schema/wiki-skill.md");

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub id: String,
    pub category: String,
    #[serde(default, rename = "note")]
    _note: Option<String>,
    pub pages: Pages,
    pub messages: Vec<Message>,
    pub must: Vec<Check>,
    pub trap: Vec<Check>,
    pub good: Pages,
    pub bad: Pages,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub id: String,
    thread: String,
    from: String,
    subject: String,
    date: String,
    body: String,
    decision: String,
    reason: String,
    trigger: String,
    #[serde(default)]
    draft: Option<String>,
}

impl Message {
    fn email(&self) -> Email {
        Email {
            message_id: self.id.clone(),
            thread_id: Some(self.thread.clone()),
            from: self.from.clone(),
            to: "owner@example.com".into(),
            cc: String::new(),
            attachments: vec![],
            subject: self.subject.clone(),
            body: self.body.clone(),
            date: self.date.clone(),
            account_entity_id: None,
            platform: "gmail".into(),
            kind: "dm".into(),
        }
    }

    fn decision(&self) -> DecisionKind {
        match self.decision.as_str() {
            "reply" => DecisionKind::Reply,
            "skip" => DecisionKind::Skip,
            other => panic!("unsupported decision {other}"),
        }
    }

    fn trigger(&self) -> IngestTrigger {
        match self.trigger.as_str() {
            "triaged" => IngestTrigger::Triaged,
            "drafted" => IngestTrigger::Drafted,
            "sent" => IngestTrigger::Sent,
            other => panic!("unsupported trigger {other}"),
        }
    }
}

pub fn cases() -> Vec<Case> {
    #[derive(Deserialize)]
    struct File {
        cases: Vec<Case>,
    }
    serde_json::from_str::<File>(include_str!("../../../../eval/wiki-ingest-cases.json"))
        .unwrap()
        .cases
}

/// `only` is a comma-separated list of case ids or categories.
pub fn selected(cases: Vec<Case>, only: Option<&str>) -> Vec<Case> {
    let Some(only) = only else { return cases };
    let wanted: Vec<&str> = only.split(',').map(str::trim).collect();
    cases
        .into_iter()
        .filter(|c| wanted.contains(&c.id.as_str()) || wanted.contains(&c.category.as_str()))
        .collect()
}

/// The number of ingest calls a run would make, or why it must not start.
pub fn plan(cases: &[Case], runs: usize, max_calls: usize) -> Result<usize, String> {
    let calls = runs * cases.iter().map(|c| c.messages.len()).sum::<usize>();
    match calls {
        0 => Err("no cases selected".into()),
        n if n > max_calls => Err(format!("{n} ingest calls exceed the limit of {max_calls}")),
        n => Ok(n),
    }
}

/// Keeps what the ingest pool only counts: the reply, or the error's kind.
struct Recorder<R> {
    inner: Arc<R>,
    result: Mutex<Option<Result<String, Failure>>>,
    quota: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl<R: Reasoner> Reasoner for Recorder<R> {
    async fn call(&self, opts: &ReasonerOpts, message: &str) -> anyhow::Result<String> {
        let result = self.inner.call(opts, message).await;
        *self.result.lock().unwrap() = Some(match &result {
            Ok(reply) => Ok(reply.clone()),
            Err(error) => {
                let kind = ReasonerError::find_in(error);
                if matches!(kind, Some(ReasonerError::RateLimited { .. })) {
                    self.quota.store(true, Ordering::SeqCst);
                }
                let provider = kind.is_some_and(ReasonerError::is_provider_side);
                Err(if provider {
                    Failure::Provider(format!("{error:#}"))
                } else {
                    Failure::Other(format!("{error:#}"))
                })
            }
        });
        result
    }
}

/// Runs every case `runs` times. Rounds are interleaved, so a run cut short by
/// quota still covers every case about equally.
pub async fn run_all<R: Reasoner + 'static>(
    cases: &[Case],
    runs: usize,
    reasoner: Arc<R>,
) -> Vec<Run> {
    let quota = Arc::new(AtomicBool::new(false));
    let jobs = (1..=runs).flat_map(|run| cases.iter().map(move |case| (run, case)));
    futures::stream::iter(jobs)
        .map(|(run, case)| run_one(case, run, reasoner.clone(), quota.clone()))
        .buffered(PARALLEL)
        .collect()
        .await
}

async fn run_one<R: Reasoner + 'static>(
    case: &Case,
    run: usize,
    reasoner: Arc<R>,
    quota: Arc<AtomicBool>,
) -> Run {
    let mut done = Run {
        case: case.id.clone(),
        run,
        failure: None,
        replies: vec![],
        pages: Pages::new(),
    };
    let wiki = tempfile::tempdir().unwrap();
    for (path, text) in &case.pages {
        let path = wiki.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    for message in &case.messages {
        if quota.load(Ordering::SeqCst) {
            done.failure = Some(Failure::NotRun);
            break;
        }
        // The index rebuild is not under test; a long debounce keeps it out.
        let pool = Arc::new(IngestPool::new(IngestPoolConfig {
            queue_capacity: 1,
            workers: 1,
            index_rebuild_debounce: Duration::from_secs(24 * 3600),
        }));
        let recorder = Arc::new(Recorder {
            inner: reasoner.clone(),
            result: Mutex::new(None),
            quota: quota.clone(),
        });
        spawn_ingest_on(
            pool.clone(),
            recorder.clone(),
            wiki.path().into(),
            SCHEMA.into(),
            message.email(),
            message.decision(),
            Some(message.reason.clone()),
            message.draft.clone(),
            message.trigger(),
        );
        let idle = pool.wait_idle(Duration::from_secs(1800)).await;
        let result = recorder.result.lock().unwrap().take();
        match result {
            Some(Ok(reply)) if idle => done.replies.push(reply),
            Some(Err(failure)) => done.failure = Some(failure),
            _ => done.failure = Some(Failure::Other("the ingest job never finished".into())),
        }
        if done.failure.is_some() {
            break;
        }
    }
    done.pages = read_pages(wiki.path());
    eprintln!(
        "{} run {run}: {}",
        case.id,
        done.failure
            .as_ref()
            .map_or("done".into(), |f| format!("{f:?}"))
    );
    done
}

fn read_pages(root: &Path) -> Pages {
    fn walk(root: &Path, dir: &Path, pages: &mut Pages) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, pages);
            } else if path.extension().is_some_and(|e| e == "md") {
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                pages.insert(
                    name,
                    String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned(),
                );
            }
        }
    }
    let mut pages = Pages::new();
    walk(root, root, &mut pages);
    pages
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::outcome;
    use crate::report::Outcome;

    type Seen = Arc<Mutex<Vec<(ReasonerOpts, String)>>>;

    /// Stands in for the model: runs `act` in the wiki it was given.
    struct Fake<F>(Seen, F);

    #[async_trait::async_trait]
    impl<F: Fn(&Path, &str) -> anyhow::Result<String> + Send + Sync> Reasoner for Fake<F> {
        async fn call(&self, opts: &ReasonerOpts, message: &str) -> anyhow::Result<String> {
            self.0
                .lock()
                .unwrap()
                .push((opts.clone(), message.to_string()));
            (self.1)(opts.cwd.as_deref().unwrap(), message)
        }
    }

    fn fake<F: Fn(&Path, &str) -> anyhow::Result<String> + Send + Sync>(
        act: F,
    ) -> (Arc<Fake<F>>, Seen) {
        let seen = Seen::default();
        (Arc::new(Fake(seen.clone(), act)), seen)
    }

    fn only(id: &str) -> Vec<Case> {
        selected(cases(), Some(id))
    }

    #[test]
    fn selects_by_id_or_category_and_caps_the_calls() {
        assert_eq!(only("joke").len(), 1);
        let picked = selected(cases(), Some("correction, joke"));
        assert!(
            picked.len() > 2
                && picked
                    .iter()
                    .all(|c| c.category == "correction" || c.id == "joke")
        );
        let two_messages = only("correct-across-messages");
        assert_eq!(plan(&two_messages, 3, 6), Ok(6));
        assert!(plan(&two_messages, 3, 5).is_err());
        assert!(
            plan(&[], 3, 5).is_err(),
            "an unknown selection must not look like a clean run"
        );
    }

    #[tokio::test]
    async fn every_run_uses_the_production_request_and_a_fresh_wiki() {
        let (model, seen) = fake(|wiki, _| {
            assert!(
                !wiki.join("people/new.md").exists(),
                "wiki reused between runs"
            );
            std::fs::write(
                wiki.join("people/new.md"),
                "---\nkind: person\nname: New\n---\n\n# New\n",
            )?;
            Ok("ingested".into())
        });
        let runs = run_all(&only("job-change"), 2, model).await;
        assert_eq!(runs.len(), 2);
        assert!(runs
            .iter()
            .all(|r| r.pages.contains_key("people/new.md") && r.failure.is_none()));
        let seen = seen.lock().unwrap();
        let (opts, message) = &seen[0];
        assert_ne!(opts.cwd, seen[1].0.cwd);
        assert!(
            opts.system_prompt.starts_with(SCHEMA)
                && opts.system_prompt.contains("Current invocation: ingest")
        );
        assert!(message.contains("MessageId: msg-job0001") && message.contains("trigger: triaged"));
        assert!(
            message.contains("<known_person>") && message.contains("people/dana-whitfield.md"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn messages_of_one_case_arrive_in_order_in_one_wiki() {
        let (model, seen) = fake(|wiki, message| {
            assert_eq!(
                wiki.join("first.md").exists(),
                message.contains("msg-cor0007")
            );
            std::fs::write(wiki.join("first.md"), "")?;
            Ok("ingested".into())
        });
        let runs = run_all(&only("correct-across-messages"), 1, model).await;
        assert_eq!(runs[0].failure, None);
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn sent_and_unsent_replies_reach_the_model_labelled() {
        let (model, seen) = fake(|_, _| Ok("ingested".into()));
        run_all(&only("draft-commitment"), 1, model).await;
        let seen = seen.lock().unwrap();
        for (trigger, block) in [("drafted", "<unsent_draft>"), ("sent", "<sent_reply>")] {
            assert!(
                seen.iter()
                    .any(|(_, m)| m.contains(&format!("trigger: {trigger}")) && m.contains(block)),
                "{trigger}"
            );
        }
    }

    #[tokio::test]
    async fn provider_errors_are_not_wrong_answers() {
        let (model, _) = fake(|_, _| {
            Err(ReasonerError::Unavailable {
                provider: "claude".into(),
                message: "down".into(),
            }
            .into())
        });
        let runs = run_all(&only("joke"), 1, model).await;
        assert!(
            matches!(&runs[0].failure, Some(Failure::Provider(m)) if m.contains("down")),
            "{runs:?}"
        );
        assert_eq!(outcome(&only("joke")[0], &runs[0]), Outcome::Error);

        let (model, _) = fake(|_, _| anyhow::bail!("bad flag"));
        let runs = run_all(&only("joke"), 1, model).await;
        assert!(
            matches!(&runs[0].failure, Some(Failure::Other(_))),
            "{runs:?}"
        );
    }

    #[tokio::test]
    async fn a_quota_refusal_stops_the_remaining_runs() {
        let (model, seen) = fake(|_, _| {
            Err(ReasonerError::RateLimited {
                provider: "claude".into(),
                message: "limit".into(),
                reset_at: None,
            }
            .into())
        });
        let runs = run_all(&cases(), 3, model).await;
        assert_eq!(runs.len(), cases().len() * 3, "skipped runs stay visible");
        assert!(seen.lock().unwrap().len() <= PARALLEL);
        assert!(runs.iter().any(|r| r.failure == Some(Failure::NotRun)));
    }
}
