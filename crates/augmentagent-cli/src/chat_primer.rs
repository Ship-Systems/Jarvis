//! #3407 — the #3099 `<wiki_context>` primer for chat turns.
//!
//! Built from the owner's current message only (never the history-laden
//! prompt), on a blocking thread, one build at a time, behind a deadline.
//! `AUGMENTAGENT_CHAT_PRIMER` picks the mode: `off` (default), `shadow`
//! (build and measure, never inject), `ab` (inject on one stable half of
//! turns) or `on`. Wiki touches are recorded only for a primer that is
//! actually injected, so shadow and timed-out builds leave no trace. Every
//! outcome lands in the turn's #3406 timing row.
use augmentagent_channel_core::chat_turn::{self, PrimerRecord};
use augmentagent_store::Store;
use augmentagent_wiki::touch::TouchEvent;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Off,
    Shadow,
    Ab,
    On,
}

impl Mode {
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            None | Some("") | Some("off") => Mode::Off,
            Some("shadow") => Mode::Shadow,
            Some("ab") => Mode::Ab,
            Some("on") => Mode::On,
            Some(other) => {
                tracing::warn!(
                    value = other,
                    "AUGMENTAGENT_CHAT_PRIMER not off|shadow|ab|on; primer off"
                );
                Mode::Off
            }
        }
    }

    pub fn from_env() -> Self {
        Self::parse(std::env::var("AUGMENTAGENT_CHAT_PRIMER").ok().as_deref())
    }
}

/// How long a turn waits for the primer before going on without it.
pub const DEADLINE: Duration = Duration::from_millis(1_500);

/// The A/B arm. FNV-1a, so a turn's arm is the same on every build and host.
pub fn injects_in_ab(turn_id: &str) -> bool {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in turn_id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash % 2 == 0
}

/// One primer build at a time across the daemon; a turn that finds it busy
/// goes on without one rather than queueing behind a slow graph build.
pub fn gate() -> Arc<Semaphore> {
    static GATE: OnceLock<Arc<Semaphore>> = OnceLock::new();
    Arc::clone(GATE.get_or_init(|| Arc::new(Semaphore::new(1))))
}

/// The primer text and the touches injecting it would record.
pub type Built = (String, Vec<TouchEvent>);

/// The production primer for the running chat turn, or `None`.
pub async fn prime(wiki_root: &Path, mode: Mode) -> Option<String> {
    let wiki_root = wiki_root.to_path_buf();
    prime_with(mode, DEADLINE, gate(), move |store, question| {
        crate::wiki_ask_context_collect(
            &wiki_root,
            &store,
            &question,
            augmentagent_wiki::ask_context::DEFAULT_NEIGHBORS,
        )
    })
    .await
}

/// [`prime`] with the deadline, gate and builder supplied.
pub async fn prime_with<B>(
    mode: Mode,
    deadline: Duration,
    gate: Arc<Semaphore>,
    build: B,
) -> Option<String>
where
    B: FnOnce(Arc<Store>, String) -> Built + Send + 'static,
{
    let turn = chat_turn::current()?;
    if mode == Mode::Off {
        return None;
    }
    let record = |outcome: &str, ms: Option<i64>, chars: Option<i64>| {
        turn.set_primer(PrimerRecord {
            ms,
            outcome: Some(outcome.into()),
            chars,
        });
    };
    let Some(store) = turn.store().cloned() else {
        record("none", None, None);
        return None;
    };
    let inject = match mode {
        Mode::On => true,
        Mode::Shadow => false,
        Mode::Ab => {
            let id = turn
                .keys()
                .map(|k| k.turn_id)
                .unwrap_or_else(|| turn.turn_uid().to_string());
            if !injects_in_ab(&id) {
                record("skipped_ab", None, None);
                return None;
            }
            true
        }
        Mode::Off => unreachable!(),
    };
    let Ok(permit) = gate.try_acquire_owned() else {
        record("busy", None, None);
        return None;
    };
    let started = Instant::now();
    let question = turn.current_message().to_string();
    let build_store = Arc::clone(&store);
    // The permit lives as long as the build, so a build that outlives its
    // deadline still holds the gate and builds never pile up.
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        build(build_store, question)
    });
    let outcome = tokio::time::timeout(deadline, task).await;
    let ms = Some(started.elapsed().as_millis() as i64);
    match outcome {
        Err(_) => {
            tracing::warn!(
                turn_uid = turn.turn_uid(),
                "chat primer timed out; turn goes on without it"
            );
            record("timeout", ms, None);
            None
        }
        Ok(Err(error)) => {
            tracing::warn!(%error, "chat primer build failed; turn goes on without it");
            record("error", ms, None);
            None
        }
        Ok(Ok((context, touches))) => {
            let chars = Some(context.chars().count() as i64);
            if !inject {
                record("shadow", ms, chars);
                return None;
            }
            if context.is_empty() {
                record("empty", ms, chars);
                return None;
            }
            let web_turn = turn
                .keys()
                .and_then(|k| k.turn_id.strip_prefix("web:").map(str::to_string));
            for event in touches {
                match &web_turn {
                    Some(id) => augmentagent_wiki::touch::record_for_turn(&store, event, id),
                    None => augmentagent_wiki::touch::record(&store, event),
                }
            }
            record("ok", ms, chars);
            Some(context)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_channel_core::chat_turn::ChatTurn;
    use augmentagent_store::ChatTurnKeys;
    use augmentagent_wiki::touch::TouchKind;

    fn wiki() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (path, body) in [
            (
                "projects/harbor.md",
                "# Harbor Migration\n\nOwner: [Ben Ito](../people/ben-ito.md).\n",
            ),
            (
                "people/ben-ito.md",
                "# Ben Ito\n\nCutover scheduled for June 9.\n",
            ),
            ("orgs/bluefin.md", "# Bluefin Studio\n\nDesign agency.\n"),
        ] {
            let file = dir.path().join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, body).unwrap();
        }
        dir
    }

    fn store(dir: &tempfile::TempDir) -> Arc<Store> {
        Arc::new(Store::open(dir.path().join("data.db")).unwrap())
    }

    fn touches(store: &Store) -> usize {
        store.wiki_touches_since(0, 1000).unwrap().len()
    }

    fn sleeper(ms: u64) -> impl FnOnce(Arc<Store>, String) -> Built + Send + 'static {
        move |_, _| {
            std::thread::sleep(Duration::from_millis(ms));
            (
                "<wiki_context>late</wiki_context>\n".into(),
                vec![TouchEvent::new(
                    "orgs/bluefin.md",
                    TouchKind::Read,
                    "wiki_ask",
                )],
            )
        }
    }

    #[tokio::test]
    async fn on_injects_the_page_the_current_message_names_and_records_its_touches() {
        let wiki = wiki();
        let db = tempfile::tempdir().unwrap();
        let store = store(&db);
        let turn = ChatTurn::new(
            "When is the Harbor migration cutover?",
            Some(Arc::clone(&store)),
        );
        let primer = Arc::clone(&turn)
            .scope(prime(wiki.path(), Mode::On))
            .await
            .unwrap();
        assert!(primer.contains("<wiki_context>"), "{primer}");
        assert!(primer.contains("projects/harbor"), "{primer}");
        assert!(!primer.contains("bluefin"), "{primer}");
        let record = turn.primer();
        assert_eq!(record.outcome.as_deref(), Some("ok"));
        assert!(record.chars.unwrap() > 0 && record.ms.is_some());
        assert!(touches(&store) > 0);
    }

    #[tokio::test]
    async fn shadow_builds_and_measures_but_never_injects_or_touches() {
        let wiki = wiki();
        let db = tempfile::tempdir().unwrap();
        let store = store(&db);
        let turn = ChatTurn::new(
            "When is the Harbor migration cutover?",
            Some(Arc::clone(&store)),
        );
        assert_eq!(
            Arc::clone(&turn)
                .scope(prime(wiki.path(), Mode::Shadow))
                .await,
            None
        );
        let record = turn.primer();
        assert_eq!(record.outcome.as_deref(), Some("shadow"));
        assert!(record.chars.unwrap() > 0);
        assert_eq!(touches(&store), 0);
    }

    #[tokio::test]
    async fn a_build_past_the_deadline_is_dropped_and_never_touches() {
        let db = tempfile::tempdir().unwrap();
        let store = store(&db);
        let turn = ChatTurn::new("anything", Some(Arc::clone(&store)));
        let started = Instant::now();
        let gate = Arc::new(Semaphore::new(1));
        let primer = Arc::clone(&turn)
            .scope(prime_with(
                Mode::On,
                Duration::from_millis(50),
                Arc::clone(&gate),
                sleeper(400),
            ))
            .await;
        assert_eq!(primer, None);
        assert!(started.elapsed() < Duration::from_millis(300));
        assert_eq!(turn.primer().outcome.as_deref(), Some("timeout"));
        // The abandoned build still holds the gate until it really ends...
        assert!(gate.clone().try_acquire_owned().is_err());
        tokio::time::sleep(Duration::from_millis(600)).await;
        // ...and its touches were never recorded.
        assert!(gate.try_acquire_owned().is_ok());
        assert_eq!(touches(&store), 0);
    }

    #[tokio::test]
    async fn a_busy_gate_means_no_primer() {
        let db = tempfile::tempdir().unwrap();
        let turn = ChatTurn::new("anything", Some(store(&db)));
        let gate = Arc::new(Semaphore::new(1));
        let _held = Arc::clone(&gate).try_acquire_owned().unwrap();
        let primer = Arc::clone(&turn)
            .scope(prime_with(Mode::On, DEADLINE, gate, sleeper(0)))
            .await;
        assert_eq!(primer, None);
        assert_eq!(turn.primer().outcome.as_deref(), Some("busy"));
    }

    #[tokio::test]
    async fn no_store_off_and_no_chat_turn_all_mean_no_primer() {
        let wiki = wiki();
        let turn = ChatTurn::new("Harbor cutover?", None);
        assert_eq!(
            Arc::clone(&turn).scope(prime(wiki.path(), Mode::On)).await,
            None
        );
        assert_eq!(turn.primer().outcome.as_deref(), Some("none"));

        let db = tempfile::tempdir().unwrap();
        let off = ChatTurn::new("Harbor cutover?", Some(store(&db)));
        assert_eq!(
            Arc::clone(&off).scope(prime(wiki.path(), Mode::Off)).await,
            None
        );
        assert_eq!(off.primer().outcome, None);

        assert_eq!(prime(wiki.path(), Mode::On).await, None);
    }

    #[tokio::test]
    async fn ab_injects_on_one_stable_half_of_turns() {
        let (mut even, mut odd) = (None, None);
        for i in 0..64 {
            let id = format!("turn-{i}");
            if injects_in_ab(&id) {
                even.get_or_insert(id)
            } else {
                odd.get_or_insert(id)
            };
        }
        let (even, odd) = (even.unwrap(), odd.unwrap());
        assert_eq!(injects_in_ab(&even), injects_in_ab(&even.clone()));
        let db = tempfile::tempdir().unwrap();
        let store = store(&db);
        for (id, expect) in [(even, Some("ok")), (odd, Some("skipped_ab"))] {
            let turn = ChatTurn::new("x", Some(Arc::clone(&store)));
            let id2 = id.clone();
            let built = Arc::clone(&turn)
                .scope(async move {
                    chat_turn::claimed(ChatTurnKeys {
                        turn_id: id2,
                        ..Default::default()
                    });
                    prime_with(Mode::Ab, DEADLINE, Arc::new(Semaphore::new(1)), |_, _| {
                        ("<wiki_context>x</wiki_context>\n".into(), Vec::new())
                    })
                    .await
                })
                .await;
            assert_eq!(turn.primer().outcome.as_deref(), expect, "{id}");
            assert_eq!(built.is_some(), expect == Some("ok"));
        }
    }

    #[test]
    fn the_mode_comes_from_one_word_and_anything_else_is_off() {
        assert_eq!(Mode::parse(None), Mode::Off);
        assert_eq!(Mode::parse(Some(" shadow ")), Mode::Shadow);
        assert_eq!(Mode::parse(Some("ab")), Mode::Ab);
        assert_eq!(Mode::parse(Some("on")), Mode::On);
        assert_eq!(Mode::parse(Some("yes")), Mode::Off);
    }
}
