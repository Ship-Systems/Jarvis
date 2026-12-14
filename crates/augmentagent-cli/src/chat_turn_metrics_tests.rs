//! #3406 — chat turns through the real query handler record timing rows;
//! voice turns never do.
use super::*;
use augmentagent_channel_core::native_session::{Launch, CURRENT};
use augmentagent_channel_core::providers::ProviderKind;
use augmentagent_channel_core::reasoner::ReasonerOpts;
use augmentagent_channel_core::{CooldownLatch, Reasoner};

/// Joins the native session the way the CLI adapters do, then answers.
struct Native;
#[async_trait::async_trait]
impl Reasoner for Native {
    async fn call(&self, _opts: &ReasonerOpts, _prompt: &str) -> anyhow::Result<String> {
        if let Ok(session) = CURRENT.try_with(Arc::clone) {
            let mut lease = session.begin(ProviderKind::Claude)?;
            let id = match lease.launch() {
                Launch::Create {
                    requested_id: Some(id),
                }
                | Launch::Resume { id } => id,
                _ => anyhow::bail!("missing session"),
            };
            lease.observe(&id)?;
            lease.finish()?;
        }
        Ok("answered".into())
    }
}

fn ctx(session: &str, owner: bool) -> augmentagent_approval_discord::AuditCtx {
    augmentagent_approval_discord::AuditCtx {
        session_id: session.into(),
        guild_id: Some(1),
        http: None,
        channel_id: Some(serenity::model::id::ChannelId::new(2)),
        owner_authorized: owner,
    }
}

#[tokio::test]
async fn text_turns_record_timing_rows_and_voice_turns_do_not() {
    use crate::QueryHandler;
    // Model selection, router and state paths are process-wide env: run in a
    // child process with private ones, like the approval-context harness.
    let Ok(root) = std::env::var("CHAT_TURN_METRICS_TEST_ROOT") else {
        let d = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "chat_turn_metrics_tests::text_turns_record_timing_rows_and_voice_turns_do_not",
                "--nocapture",
            ])
            .env("CHAT_TURN_METRICS_TEST_ROOT", d.path())
            .env("DISCORD_QUERY_CHANNEL_ID", "2")
            .env(
                "AUGMENTAGENT_MODEL_SELECTION_CONFIG",
                d.path().join("selection.json"),
            )
            .env(
                "AUGMENTAGENT_MODEL_ROUTER_CONFIG",
                d.path().join("router.json"),
            )
            .env("AUGMENTAGENT_STATE_DIR", d.path().join("state"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    };
    let root = std::path::PathBuf::from(root);
    let wiki = root.join("wiki");
    std::fs::create_dir_all(&wiki).unwrap();
    let store = Arc::new(Store::open(root.join("db")).unwrap());
    let reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![(ProviderKind::Claude, Arc::new(Native))],
        CooldownLatch::at(root.join("cooldowns.json")),
    ));
    let q = crate::wiki_querier(reasoner, wiki, root.clone(), store.clone(), true);

    // An owner text turn in a guild channel runs as a claimed surface turn.
    q.answer_turn(&ctx("2:1", true), "", "what is on today")
        .await
        .unwrap();
    // A non-owner turn takes the legacy route: recorded, never claimed.
    q.answer_turn(&ctx("2:2", false), "", "hello")
        .await
        .unwrap();
    // A voice turn is never recorded.
    augmentagent_approval_discord::interaction::voice_turn(q.answer_turn(
        &ctx("2:3", true),
        "",
        "voice transcript",
    ))
    .await
    .unwrap();

    let rows = store.chat_turn_metrics(0, None).unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    let claimed = rows[0]
        .metric
        .keys
        .clone()
        .expect("claimed text turn has keys");
    assert_eq!(
        (
            claimed.platform.as_str(),
            claimed.account_id.as_str(),
            claimed.conversation_id.as_str(),
            claimed.turn_id.as_str()
        ),
        ("discord", "1", "2", "2:1")
    );
    assert_eq!(rows[0].metric.outcome, "ok");
    assert_eq!(rows[1].metric.keys, None);
    assert_ne!(rows[0].metric.turn_uid, rows[1].metric.turn_uid);
}
