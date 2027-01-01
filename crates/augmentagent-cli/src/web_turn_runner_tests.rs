//! Jarvis Dashboard turn runner (spec web-dashboard-v2 §6 item 6a): the
//! shared session conformance scenario plus the web-specific turn rules,
//! all against the production `WikiQuerier` with only the provider replaced
//! by the offline recording stand-in. Each test re-runs itself in a child
//! process (see `surface_conformance_tests::isolated`).

use super::*;
use crate::surface_conformance_tests::{isolated, querier};
use crate::web_turn_runner::{in_web_turn, web_audit_ctx, WebTurnRunner};
use augmentagent_channel_core::providers::ProviderKind;
use augmentagent_channel_core::surface_conformance::{
    native_session_conformance, ConformanceAdapter, RecordingNativeProvider,
};
use augmentagent_channel_core::{Reasoner, ReasonerOpts};
use augmentagent_store::rusqlite::OptionalExtension;
use augmentagent_store::web_chat::{
    web_conversation, web_turn_ref, WebChatError, WebTurn, WebTurnErrorCode, WebTurnStatus,
};
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

fn runner(
    root: &Path,
    provider: &Arc<RecordingNativeProvider>,
) -> (Arc<Store>, Arc<WebTurnRunner>) {
    let handler = querier(root, provider);
    let store = handler.conversation_store.clone().unwrap();
    let runner = WebTurnRunner::new(
        Arc::clone(&store),
        Arc::new(handler),
        root.display().to_string(),
    );
    (store, runner)
}

/// A message sent as the daemon stops is not recorded, so the restart sweep
/// cannot fail it: the dashboard retries until the next process takes it.
#[tokio::test]
async fn a_turn_submitted_while_stopping_is_left_for_the_next_process() {
    let Some(root) = isolated(
        "web_turn_runner_tests::a_turn_submitted_while_stopping_is_left_for_the_next_process",
        "WEB_TURN_STOPPING_ROOT",
    ) else {
        return;
    };
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let (store, mut runner) = runner(&root, &provider);
    let thread = store.web_create_thread(None).unwrap().id;
    let work = augmentagent_approval_discord::owner_work::OwnerWork::new();
    Arc::get_mut(&mut runner).unwrap().work = work.clone();

    runner.submit(&thread, "t1", "hello").unwrap();
    let hour = std::time::Duration::from_secs(3600);
    work.close_when_idle(|| false, hour, hour).await;
    assert_eq!(store.web_turn("t1").unwrap().status, WebTurnStatus::Done, "the stop waited for the running turn");

    let refused = runner.submit(&thread, "t2", "and this?").unwrap_err();
    assert_eq!(refused.code(), "jarvis_offline");
    assert!(matches!(store.web_turn("t2"), Err(WebChatError::TurnNotFound)));
}

async fn wait_for(store: &Store, turn_id: &str, done: impl Fn(&WebTurn) -> bool) -> WebTurn {
    for _ in 0..1000 {
        if let Ok(turn) = store.web_turn(turn_id) {
            if done(&turn) {
                return turn;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!(
        "turn {turn_id} never reached the expected state: {:?}",
        store.web_turn(turn_id)
    );
}

async fn terminal(store: &Store, turn_id: &str) -> WebTurn {
    wait_for(store, turn_id, |t| {
        !matches!(t.status, WebTurnStatus::Queued | WebTurnStatus::Running)
    })
    .await
}

async fn status(store: &Store, turn_id: &str, status: WebTurnStatus) -> WebTurn {
    wait_for(store, turn_id, |t| t.status == status).await
}

fn reply(store: &Store, turn_id: &str) -> Option<String> {
    store
        .with_conn(|c| {
            c.query_row(
                "SELECT text FROM web_chat_messages WHERE turn_id = ?1 AND role = 'jarvis'",
                [turn_id],
                |r| r.get(0),
            )
            .optional()
        })
        .unwrap()
}

fn release_all(provider: &RecordingNativeProvider, n: usize) {
    for _ in 0..n {
        provider.release.notify_one();
    }
}

struct WebAdapter {
    root: PathBuf,
    provider: Arc<RecordingNativeProvider>,
    current: Mutex<(Arc<Store>, Arc<WebTurnRunner>)>,
    threads: Mutex<HashMap<String, String>>,
}

#[async_trait]
impl ConformanceAdapter for WebAdapter {
    fn name(&self) -> &str {
        "web"
    }

    async fn turn(&self, conversation: &str, turn: &str, text: &str) -> anyhow::Result<String> {
        let (store, runner) = self.current.lock().unwrap().clone();
        let thread = {
            let mut threads = self.threads.lock().unwrap();
            match threads.get(conversation) {
                Some(id) => id.clone(),
                None => {
                    let id = store.web_create_thread(None)?.id;
                    threads.insert(conversation.into(), id.clone());
                    id
                }
            }
        };
        let turn_id = format!("{conversation}-{turn}");
        runner.submit(&thread, &turn_id, text)?;
        let done = terminal(&store, &turn_id).await;
        anyhow::ensure!(done.status == WebTurnStatus::Done, "{done:?}");
        reply(&store, &turn_id).context("done without a reply")
    }

    async fn restart(&self) {
        let (store, runner) = runner(&self.root, &self.provider);
        store.web_restart_sweep().unwrap();
        *self.current.lock().unwrap() = (store, runner);
    }
}

#[tokio::test]
async fn web_turns_pass_the_shared_session_conformance_scenario() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_turns_pass_the_shared_session_conformance_scenario",
        "WEB_TURN_CONFORMANCE_ROOT",
    ) else {
        return;
    };
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let adapter = WebAdapter {
        current: Mutex::new(runner(&root, &provider)),
        root,
        provider: Arc::clone(&provider),
        threads: Mutex::default(),
    };
    native_session_conformance(&adapter, &provider).await;
    for call in provider.calls() {
        let id = call.audit_session_id.unwrap_or_default();
        assert!(
            id.starts_with("web:") && id.matches(':').count() == 2,
            "{id}"
        );
    }
}

struct OptsCapture(Arc<Mutex<Vec<ReasonerOpts>>>);

#[async_trait]
impl Reasoner for OptsCapture {
    async fn call(&self, opts: &ReasonerOpts, _prompt: &str) -> anyhow::Result<String> {
        self.0.lock().unwrap().push(opts.clone());
        Ok("ok".into())
    }
}

/// What a turn's tool surface is: allowed tools, MCP servers and env names.
fn surface(opts: &ReasonerOpts) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = opts
        .allowed_tools
        .iter()
        .map(|t| format!("tool {t}"))
        .collect();
    if let Some(settings) = opts.settings_json.as_deref() {
        let settings: serde_json::Value = serde_json::from_str(settings).unwrap();
        if let Some(servers) = settings["mcpServers"].as_object() {
            out.extend(servers.keys().map(|k| format!("mcp {k}")));
        }
    }
    out.extend(opts.env.iter().map(|(k, _)| format!("env {k}")));
    out
}

/// T1 (#2777): a web turn gets exactly the tools, MCP servers, env and brief
/// of a Discord owner turn. The channel-scoped tools bind to the web thread
/// instead of a Discord channel. Not compared: phone tools (no phone
/// transport scope on either turn), voice (needs a Discord voice channel) and
/// the Discord origin notifier sink.
#[tokio::test]
async fn web_turns_get_the_discord_owner_tool_surface() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_turns_get_the_discord_owner_tool_surface",
        "WEB_TURN_T1_ROOT",
    ) else {
        return;
    };
    // Make every channel-scoped tool attachable.
    std::fs::create_dir_all(root.join("sidecars/computer-use")).unwrap();
    std::fs::write(root.join("sidecars/computer-use/mcp.mjs"), "").unwrap();
    let token = root.join("tabagent.token");
    std::fs::write(&token, "token-for-tests\n").unwrap();
    std::fs::set_permissions(&token, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    std::env::set_var("AUGMENTAGENT_TABAGENT_TOKEN_FILE", &token);
    std::env::set_var("NEWSLETTERBUDDY_URL", "http://127.0.0.1:9");

    let captured = Arc::new(Mutex::new(Vec::new()));
    let mut handler = querier(
        &root,
        &Arc::new(RecordingNativeProvider::new(ProviderKind::Claude)),
    );
    handler.reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![(
            ProviderKind::Claude,
            Arc::new(OptsCapture(Arc::clone(&captured))) as Arc<dyn Reasoner>,
        )],
        augmentagent_channel_core::cooldown::CooldownLatch::at(root.join("cooldowns.json")),
    ));
    let discord = augmentagent_approval_discord::AuditCtx {
        session_id: "2:10".into(),
        guild_id: Some(1),
        http: None,
        channel_id: Some(serenity::model::id::ChannelId::new(2)),
        owner_authorized: true,
    };
    augmentagent_approval_discord::interaction::owner_history(true, handler.answer(&discord, "hi"))
        .await
        .unwrap();
    let web = web_audit_ctx("thread", "turn");
    in_web_turn(
        "thread",
        augmentagent_approval_discord::interaction::owner_history(true, handler.answer(&web, "hi")),
    )
    .await
    .unwrap();
    // A bare web-shaped context outside a web turn gets none of them.
    handler.answer(&web, "hi").await.unwrap();

    let calls = captured.lock().unwrap();
    let (discord_opts, web_opts, bare) = (&calls[0], &calls[1], &calls[2]);
    let d = surface(discord_opts);
    for tool in [
        "mcp computer",
        "mcp tabagent",
        "mcp model",
        "env NEWSLETTERBUDDY_REQUEST_ID",
    ] {
        assert!(d.contains(tool), "fixture did not attach {tool}: {d:?}");
        assert!(
            !surface(bare).contains(tool),
            "{tool} without a web turn scope"
        );
    }
    let w = surface(web_opts);
    let missing: Vec<&String> = d.difference(&w).collect();
    let extra: Vec<&String> = w.difference(&d).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "discord-only {missing:?}, web-only {extra:?}"
    );
    assert!(
        web_opts.system_prompt == discord_opts.system_prompt,
        "same brief and owner rules"
    );
    assert_eq!(web_opts.session_id.as_deref(), Some("web:thread:turn"));
    assert!(
        web_opts
            .allowed_tools
            .iter()
            .any(|t| t.contains("approvals history")),
        "approval history is owner-private context on the web too"
    );
    // The tools are keyed on the web thread, not a Discord channel.
    let settings: serde_json::Value =
        serde_json::from_str(web_opts.settings_json.as_deref().unwrap()).unwrap();
    assert_eq!(settings["mcpServers"]["computer"]["args"][1], "web:thread");
    let model_args = settings["mcpServers"]["model"]["args"].to_string();
    assert!(
        model_args.contains("\"--channel\",\"web:thread\""),
        "{model_args}"
    );
    assert!(
        settings["mcpServers"]["tabagent"]["env"]
            .get(crate::tabagent_handoff::CHANNEL_ENV)
            .is_none(),
        "no Discord handoff channel for a web turn"
    );
}

#[tokio::test]
async fn web_resend_after_restart_succeeds() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_resend_after_restart_succeeds",
        "WEB_TURN_RESEND_ROOT",
    ) else {
        return;
    };
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let (store, _) = runner(&root, &provider);
    let thread = store.web_create_thread(None).unwrap().id;
    // A daemon died mid-turn: recorded, running, claimed, never finished.
    store
        .web_submit_turn(&thread, "lost", "lost question")
        .unwrap();
    store.web_start_turn("lost").unwrap();
    store
        .claim_surface_turn(&web_turn_ref(&thread, "lost"))
        .unwrap();
    drop(store);

    let (store, runner) = runner(&root, &provider);
    assert_eq!(store.web_restart_sweep().unwrap(), 1);
    assert_eq!(
        store.web_turn("lost").unwrap().error_code,
        Some(WebTurnErrorCode::Interrupted)
    );
    runner.submit(&thread, "again", "lost question").unwrap();
    assert_eq!(terminal(&store, "again").await.status, WebTurnStatus::Done);
    assert_eq!(provider.calls().len(), 1);
}

/// #2858: "use codex for this thread" on the web. The model-switch tool
/// persists the choice under the thread's tool scope, and the thread's next
/// turn is served by codex.
#[tokio::test]
async fn web_model_switch_routes_the_next_turn_to_the_chosen_profile() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_model_switch_routes_the_next_turn_to_the_chosen_profile",
        "WEB_TURN_MODEL_SWITCH_ROOT",
    ) else {
        return;
    };
    let selection = root.join("model-selection.json");
    std::env::set_var("AUGMENTAGENT_MODEL_SELECTION_CONFIG", &selection);
    let claude = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let codex = Arc::new(RecordingNativeProvider::new(ProviderKind::Codex));
    let mut handler = querier(&root, &claude);
    handler.reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![
            (ProviderKind::Claude, Arc::clone(&claude) as Arc<dyn Reasoner>),
            (ProviderKind::Codex, Arc::clone(&codex) as Arc<dyn Reasoner>),
        ],
        augmentagent_channel_core::cooldown::CooldownLatch::at(root.join("cooldowns.json")),
    ));
    let store = handler.conversation_store.clone().unwrap();
    let runner = WebTurnRunner::new(
        Arc::clone(&store),
        Arc::new(handler),
        root.display().to_string(),
    );
    let thread = store.web_create_thread(None).unwrap().id;
    let scope = in_web_turn(&thread, async {
        crate::web_turn_runner::web_thread_scope()
    })
    .await
    .unwrap();
    let reply = augmentagent_channel_core::model_selection::run_command(
        &augmentagent_channel_core::model_selection::SelectionStore::new(&selection),
        &scope,
        "model set codex",
        |_| Ok(()),
    )
    .unwrap();
    assert!(reply.contains("set to codex"), "{reply}");

    runner.submit(&thread, "after-switch", "hello").unwrap();
    let done = terminal(&store, "after-switch").await;
    assert_eq!(done.status, WebTurnStatus::Done, "{done:?}");
    assert_eq!(codex.calls().len(), 1, "the turn after the switch runs on codex");
    assert!(claude.calls().is_empty(), "claude served a codex-selected thread");
}

#[tokio::test]
async fn web_cancel_while_queued_never_runs_the_turn() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_cancel_while_queued_never_runs_the_turn",
        "WEB_TURN_CANCEL_QUEUED_ROOT",
    ) else {
        return;
    };
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude).holding_on("HOLD"));
    let (store, runner) = runner(&root, &provider);
    let threads: Vec<String> = (0..4)
        .map(|_| store.web_create_thread(None).unwrap().id)
        .collect();
    // Behind its thread's queue: the token stops it.
    runner.submit(&threads[0], "a1", "HOLD a1").unwrap();
    status(&store, "a1", WebTurnStatus::Running).await;
    runner.submit(&threads[0], "a2", "a2").unwrap();
    assert_eq!(runner.cancel("a2").unwrap(), WebTurnStatus::Cancelled);
    // The CAS race: cancelled in the store while waiting for a permit, with
    // no token fired; the queued → running swap fails and nothing runs.
    runner.submit(&threads[1], "b1", "HOLD b1").unwrap();
    runner.submit(&threads[2], "c1", "HOLD c1").unwrap();
    status(&store, "b1", WebTurnStatus::Running).await;
    status(&store, "c1", WebTurnStatus::Running).await;
    runner.submit(&threads[3], "d1", "d1 raced").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        store.web_cancel_queued_turn("d1").unwrap(),
        WebTurnStatus::Cancelled
    );
    release_all(&provider, 3);
    for id in ["a1", "b1", "c1"] {
        assert_eq!(terminal(&store, id).await.status, WebTurnStatus::Done);
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    for id in ["a2", "d1"] {
        assert_eq!(
            store.web_turn(id).unwrap().status,
            WebTurnStatus::Cancelled,
            "{id}"
        );
        assert!(reply(&store, id).is_none());
    }
    assert_eq!(provider.calls().len(), 3);
    assert!(!provider
        .calls()
        .iter()
        .any(|c| c.prompt.contains("raced") || c.prompt.contains("a2")));
}

#[tokio::test]
async fn web_cancel_while_running_tears_the_turn_down() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_cancel_while_running_tears_the_turn_down",
        "WEB_TURN_CANCEL_RUNNING_ROOT",
    ) else {
        return;
    };
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude).holding_on("HOLD"));
    let (store, runner) = runner(&root, &provider);
    let thread = store.web_create_thread(None).unwrap().id;
    runner.submit(&thread, "t1", "HOLD me").unwrap();
    provider.started.notified().await;
    assert_eq!(runner.cancel("t1").unwrap(), WebTurnStatus::Running);
    assert_eq!(
        terminal(&store, "t1").await.status,
        WebTurnStatus::Cancelled
    );
    assert_eq!(provider.dropped_mid_turn(), 1);
    assert!(reply(&store, "t1").is_none());
    let claim = store
        .surface_turn_state(&web_turn_ref(&thread, "t1"))
        .unwrap()
        .unwrap();
    assert_eq!(
        claim.resolution,
        Some(augmentagent_store::SurfaceTurnResolution::Cancelled)
    );
    // The thread continues: the next turn runs.
    runner.submit(&thread, "t2", "next").unwrap();
    assert_eq!(terminal(&store, "t2").await.status, WebTurnStatus::Done);
}

#[tokio::test]
async fn web_busy_thread_refuses_a_fourth_turn_and_reset_but_not_other_threads() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_busy_thread_refuses_a_fourth_turn_and_reset_but_not_other_threads",
        "WEB_TURN_BUSY_ROOT",
    ) else {
        return;
    };
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude).holding_on("HOLD"));
    let (store, runner) = runner(&root, &provider);
    let a = store.web_create_thread(None).unwrap().id;
    let b = store.web_create_thread(None).unwrap().id;
    runner.submit(&a, "a1", "HOLD a1").unwrap();
    status(&store, "a1", WebTurnStatus::Running).await;
    runner.submit(&a, "a2", "a2").unwrap();
    runner.submit(&a, "a3", "a3").unwrap();
    assert!(matches!(
        runner.submit(&a, "a4", "a4"),
        Err(WebChatError::ThreadBusy)
    ));
    assert!(matches!(
        runner.reset_session(&a),
        Err(WebChatError::ThreadBusy)
    ));
    // One busy thread does not block another.
    runner.submit(&b, "b1", "b1").unwrap();
    assert_eq!(terminal(&store, "b1").await.status, WebTurnStatus::Done);
    assert_eq!(store.web_turn("a1").unwrap().status, WebTurnStatus::Running);
    release_all(&provider, 1);
    for id in ["a1", "a2", "a3"] {
        assert_eq!(terminal(&store, id).await.status, WebTurnStatus::Done);
    }
    runner.reset_session(&a).unwrap();
    assert!(store
        .surface_conversation(&web_conversation(&a))
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn web_turns_are_capped_at_three_concurrent() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_turns_are_capped_at_three_concurrent",
        "WEB_TURN_CAP_ROOT",
    ) else {
        return;
    };
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude).holding_on("HOLD"));
    let (store, runner) = runner(&root, &provider);
    let threads: Vec<String> = (0..4)
        .map(|_| store.web_create_thread(None).unwrap().id)
        .collect();
    for (i, thread) in threads.iter().take(3).enumerate() {
        runner
            .submit(thread, &format!("h{i}"), &format!("HOLD {i}"))
            .unwrap();
        status(&store, &format!("h{i}"), WebTurnStatus::Running).await;
    }
    runner.submit(&threads[3], "fourth", "fourth").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        store.web_turn("fourth").unwrap().status,
        WebTurnStatus::Queued
    );
    release_all(&provider, 1);
    assert_eq!(terminal(&store, "fourth").await.status, WebTurnStatus::Done);
    release_all(&provider, 2);
    for i in 0..3 {
        assert_eq!(
            terminal(&store, &format!("h{i}")).await.status,
            WebTurnStatus::Done
        );
    }
}

struct Failing;

struct SessionGone;

#[async_trait]
impl Reasoner for SessionGone {
    async fn call(&self, _opts: &ReasonerOpts, _prompt: &str) -> anyhow::Result<String> {
        Err(augmentagent_channel_core::ReasonerError::SessionMissing { provider: "claude".into() }.into())
    }
}

/// Full mode reports a started turn's failure as its reply. A session the CLI
/// does not have started nothing, so the error must reach the turn runner,
/// which answers in a fresh session; and no other provider is tried or latched.
#[tokio::test]
async fn a_full_mode_turn_hands_a_missing_session_back_to_the_turn_runner() {
    let Some(root) = isolated(
        "web_turn_runner_tests::a_full_mode_turn_hands_a_missing_session_back_to_the_turn_runner",
        "WEB_TURN_FULL_SESSION_GONE_ROOT",
    ) else {
        return;
    };
    std::env::set_var("AUGMENTAGENT_FULL_MODE", "on");
    let (handler, codex_calls, latch) = chain_querier(&root, Arc::new(SessionGone));
    let error = augmentagent_approval_discord::interaction::full_mode_turn(
        true,
        handler.answer(&discord_ctx(2), "hi"),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        augmentagent_channel_core::ReasonerError::find_in(&error),
        Some(augmentagent_channel_core::ReasonerError::SessionMissing { .. })
    ), "{error:#}");
    assert!(codex_calls.lock().unwrap().is_empty());
    assert!(!latch.exists(), "claude is fine for every other conversation");
}

#[async_trait]
impl Reasoner for Failing {
    async fn call(&self, _opts: &ReasonerOpts, _prompt: &str) -> anyhow::Result<String> {
        anyhow::bail!("provider unavailable")
    }
}

#[tokio::test]
async fn web_failures_are_classified_by_store_probe() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_failures_are_classified_by_store_probe",
        "WEB_TURN_FAILURE_ROOT",
    ) else {
        return;
    };
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let (store, runner) = runner(&root, &provider);
    let thread = store.web_create_thread(None).unwrap().id;
    store
        .bind_surface_conversation(&augmentagent_store::NativeConversation {
            conversation: web_conversation(&thread),
            provider: "claude".into(),
            native_session_id: "s-uncertain".into(),
            cwd: root.display().to_string(),
            uncertain: true,
        })
        .unwrap();
    runner
        .submit(&thread, "u1", "after an uncertain turn")
        .unwrap();
    // A session that broke off is replaced, not a reason to refuse.
    assert_eq!(terminal(&store, "u1").await.status, WebTurnStatus::Done);
    assert_ne!(provider.calls()[0].native_session_id, "s-uncertain");

    let mut handler = querier(&root, &provider);
    handler.reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![(ProviderKind::Claude, Arc::new(Failing) as Arc<dyn Reasoner>)],
        augmentagent_channel_core::cooldown::CooldownLatch::at(root.join("cooldowns-failing.json")),
    ));
    let runner = WebTurnRunner::new(
        Arc::clone(&store),
        Arc::new(handler),
        root.display().to_string(),
    );
    let other = store.web_create_thread(None).unwrap().id;
    runner.submit(&other, "p1", "hello").unwrap();
    let failed = terminal(&store, "p1").await;
    assert_eq!(
        failed.error_code,
        Some(WebTurnErrorCode::ProviderError),
        "{failed:?}"
    );
    assert!(reply(&store, "p1").is_none(), "failures are not messages");
}

/// Stand-in for the model loop parser (#2817).
struct GrammarParser;
#[async_trait::async_trait]
impl augmentagent_approval_discord::LoopCommandParser for GrammarParser {
    async fn parse(
        &self,
        raw: &str,
        _model: Option<&str>,
    ) -> std::result::Result<augmentagent_approval_discord::ParsedLoop, String> {
        augmentagent_approval_discord::parse_create_args(raw)
    }
}

#[tokio::test]
async fn web_loop_commands_are_answered_before_the_model() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_loop_commands_are_answered_before_the_model",
        "WEB_TURN_LOOP_ROOT",
    ) else {
        return;
    };
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let handler = querier(&root, &provider);
    let store = handler.conversation_store.clone().unwrap();
    let commands = crate::web_loop_commands::WebLoopCommands::new(
        Arc::clone(&store),
        Arc::new(GrammarParser),
        "owner-2817".into(),
    );
    let runner = WebTurnRunner::with_commands(
        Arc::clone(&store),
        Arc::new(handler),
        root.display().to_string(),
        vec![Arc::new(commands)],
    );
    let thread = store.web_create_thread(None).unwrap().id;

    runner.submit(&thread, "c1", "loop 5m say hi").unwrap();
    assert_eq!(terminal(&store, "c1").await.status, WebTurnStatus::Done);
    assert!(reply(&store, "c1").unwrap().contains("created"));
    runner
        .submit(&thread, "c2", "remind me in 2 minutes to [Jarvis QA] check")
        .unwrap();
    assert_eq!(terminal(&store, "c2").await.status, WebTurnStatus::Done);
    assert!(reply(&store, "c2").unwrap().contains("remind you in 2m"));
    runner.submit(&thread, "c3", "loop list").unwrap();
    assert_eq!(terminal(&store, "c3").await.status, WebTurnStatus::Done);
    let loops = store.list_user_loops("owner-2817").unwrap();
    assert_eq!(loops.len(), 2);
    assert!(loops
        .iter()
        .all(|l| l.channel == "web" && l.channel_ref == format!("web:{thread}")));
    assert!(provider.calls().is_empty(), "commands never reach the model");

    runner.submit(&thread, "c4", "hello there").unwrap();
    assert_eq!(terminal(&store, "c4").await.status, WebTurnStatus::Done);
    assert_eq!(provider.calls().len(), 1, "plain chat still goes to the model");
}

#[tokio::test]
async fn web_phone_commands_are_unavailable_without_app_parity() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_phone_commands_are_unavailable_without_app_parity",
        "WEB_TURN_PHONE_ROOT",
    ) else {
        return;
    };
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let (store, runner) = runner(&root, &provider);
    let thread = store.web_create_thread(None).unwrap().id;

    runner.submit(&thread, "phone-off", "phone call").unwrap();

    assert_eq!(terminal(&store, "phone-off").await.status, WebTurnStatus::Done);
    assert_eq!(
        reply(&store, "phone-off").as_deref(),
        Some("Phone controls are unavailable in the app.")
    );
    assert!(provider.calls().is_empty(), "phone commands never reach the model");
}

struct PromptCapture(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl Reasoner for PromptCapture {
    async fn call(&self, _opts: &ReasonerOpts, prompt: &str) -> anyhow::Result<String> {
        self.0.lock().unwrap().push(prompt.to_string());
        Ok("codex answered".into())
    }
}

/// #2812: a latched Claude must not fail a web turn. Like a Discord owner
/// turn, it falls back down the chain (here to codex), which never resumes
/// the Claude session: it gets the thread's fallback history instead, and
/// the binding is dropped so the next turn starts a new session with it.
#[tokio::test]
async fn web_turn_falls_back_to_codex_when_claude_is_latched() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_turn_falls_back_to_codex_when_claude_is_latched",
        "WEB_TURN_FALLBACK_ROOT",
    ) else {
        return;
    };
    let claude = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let codex_prompts = Arc::new(Mutex::new(Vec::new()));
    let latch_path = root.join("cooldowns-fallback.json");
    let mut handler = querier(&root, &claude);
    handler.reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![
            (ProviderKind::Claude, Arc::clone(&claude) as Arc<dyn Reasoner>),
            (
                ProviderKind::Codex,
                Arc::new(PromptCapture(Arc::clone(&codex_prompts))) as Arc<dyn Reasoner>,
            ),
        ],
        augmentagent_channel_core::cooldown::CooldownLatch::at(latch_path.clone()),
    ));
    let store = handler.conversation_store.clone().unwrap();
    let runner = WebTurnRunner::new(
        Arc::clone(&store),
        Arc::new(handler),
        root.display().to_string(),
    );
    let thread = store.web_create_thread(None).unwrap().id;
    runner.submit(&thread, "f1", "first question").unwrap();
    assert_eq!(terminal(&store, "f1").await.status, WebTurnStatus::Done);
    let chat = web_conversation(&thread);
    assert!(store.surface_conversation(&chat).unwrap().is_some(), "claude bound the thread");

    augmentagent_channel_core::cooldown::CooldownLatch::at(latch_path.clone()).latch(
        "claude",
        chrono::Utc::now() + chrono::Duration::minutes(5),
        "native executable unavailable",
    );
    runner.submit(&thread, "f2", "second question").unwrap();
    let done = terminal(&store, "f2").await;
    assert_eq!(done.status, WebTurnStatus::Done, "{done:?}");
    assert_eq!(reply(&store, "f2").as_deref(), Some("codex answered"));
    assert_eq!(claude.calls().len(), 1, "a latched claude is never called");
    let prompts = codex_prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0].contains("Owner: first question") && prompts[0].contains("second question"),
        "codex gets the fallback history: {}",
        prompts[0]
    );
    assert!(
        store.surface_conversation(&chat).unwrap().is_none(),
        "the claude session is not resumed after another provider answered"
    );
}

/// A web thread set to Claude falls back like one with no selection: a
/// latched Claude is skipped and the next provider answers.
#[tokio::test]
async fn web_thread_set_to_claude_falls_back_to_codex_when_claude_is_latched() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_thread_set_to_claude_falls_back_to_codex_when_claude_is_latched",
        "WEB_TURN_CLAUDE_SELECTION_FALLBACK_ROOT",
    ) else {
        return;
    };
    let claude = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let codex_prompts = Arc::new(Mutex::new(Vec::new()));
    let latch_path = root.join("cooldowns-selection.json");
    let mut handler = querier(&root, &claude);
    handler.reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![
            (ProviderKind::Claude, Arc::clone(&claude) as Arc<dyn Reasoner>),
            (
                ProviderKind::Codex,
                Arc::new(PromptCapture(Arc::clone(&codex_prompts))) as Arc<dyn Reasoner>,
            ),
        ],
        augmentagent_channel_core::cooldown::CooldownLatch::at(latch_path.clone()),
    ));
    let store = handler.conversation_store.clone().unwrap();
    let runner = WebTurnRunner::new(
        Arc::clone(&store),
        Arc::new(handler),
        root.display().to_string(),
    );
    let thread = store.web_create_thread(None).unwrap().id;
    augmentagent_channel_core::model_selection::SelectionStore::new(
        augmentagent_channel_core::model_selection::config_path(),
    )
    .set(Some(&format!("web:{thread}")), Some(ProviderKind::Claude))
    .unwrap();
    augmentagent_channel_core::cooldown::CooldownLatch::at(latch_path).latch(
        "claude",
        chrono::Utc::now() + chrono::Duration::minutes(5),
        "login expired",
    );
    runner.submit(&thread, "p1", "hello").unwrap();
    let done = terminal(&store, "p1").await;
    assert_eq!(done.status, WebTurnStatus::Done, "{done:?}");
    assert_eq!(reply(&store, "p1").as_deref(), Some("codex answered"));
    assert!(claude.calls().is_empty(), "a latched claude is never called");
    assert_eq!(codex_prompts.lock().unwrap().len(), 1);
}

/// #3276 — a web turn whose unlatched Claude is refused is answered by the
/// next provider with the thread's history, and is not left failed.
#[tokio::test]
async fn web_turn_falls_back_when_an_unlatched_claude_fails_provider_side() {
    let Some(root) = isolated(
        "web_turn_runner_tests::web_turn_falls_back_when_an_unlatched_claude_fails_provider_side",
        "WEB_TURN_UNLATCHED_FAILURE_ROOT",
    ) else {
        return;
    };
    let recording = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let claude = Arc::new(crate::surface_conformance_tests::RefusedLogin(Default::default()));
    let codex_prompts = Arc::new(Mutex::new(Vec::new()));
    let mut handler = querier(&root, &recording);
    handler.reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![
            (ProviderKind::Claude, Arc::clone(&claude) as Arc<dyn Reasoner>),
            (
                ProviderKind::Codex,
                Arc::new(PromptCapture(Arc::clone(&codex_prompts))) as Arc<dyn Reasoner>,
            ),
        ],
        augmentagent_channel_core::cooldown::CooldownLatch::at(root.join("cooldowns-unlatched.json")),
    ));
    let store = handler.conversation_store.clone().unwrap();
    let runner = WebTurnRunner::new(
        Arc::clone(&store),
        Arc::new(handler),
        root.display().to_string(),
    );
    let thread = store.web_create_thread(None).unwrap().id;
    runner.submit(&thread, "u1", "hello there").unwrap();
    let done = terminal(&store, "u1").await;
    assert_eq!(done.status, WebTurnStatus::Done, "{done:?}");
    assert_eq!(reply(&store, "u1").as_deref(), Some("codex answered"));
    assert_eq!(claude.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    let prompts = codex_prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("hello there"), "{}", prompts[0]);
}

/// #2845: TabAgent closes (and uploads) a turn's browser recording only when
/// the turn's REST session ends. The tabagent-tool child can be killed before
/// it ends it, so the runner ends it once the turn is over: done, failed or
/// cancelled, with the turn's session and run id.
#[tokio::test]
async fn web_turn_end_ends_the_turns_tabagent_session() {
    use std::os::unix::fs::PermissionsExt;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let Some(root) = isolated(
        "web_turn_runner_tests::web_turn_end_ends_the_turns_tabagent_session",
        "WEB_TURN_TABAGENT_END_ROOT",
    ) else {
        return;
    };
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/session/end"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(&mock)
        .await;
    let token = root.join("tabagent.token");
    std::fs::write(&token, "fixture-scoped-value").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
    // Only this child process runs; nothing else reads these.
    std::env::set_var(crate::tabagent_tool::URL_ENV, mock.uri());
    std::env::set_var(crate::tabagent_tool::TOKEN_FILE_ENV, &token);

    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude).holding_on("HOLD"));
    let (store, runner) = runner(&root, &provider);
    let thread = store.web_create_thread(None).unwrap().id;
    runner.submit(&thread, "done-1", "a question").unwrap();
    assert_eq!(terminal(&store, "done-1").await.status, WebTurnStatus::Done);
    runner.submit(&thread, "cancel-1", "HOLD this").unwrap();
    status(&store, "cancel-1", WebTurnStatus::Running).await;
    runner.cancel("cancel-1").unwrap();
    assert_eq!(terminal(&store, "cancel-1").await.status, WebTurnStatus::Cancelled);

    let mut ended = Vec::new();
    for _ in 0..500 {
        ended = mock
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let h = |name: &str| r.headers.get(name).map(|v| v.to_str().unwrap().to_string());
                (h("x-tabagent-session"), h("x-tabagent-run"), h("authorization"))
            })
            .collect();
        if ended.len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    ended.sort();
    let bearer = Some("Bearer fixture-scoped-value".to_string());
    assert_eq!(
        ended,
        vec![
            (Some(format!("web:{thread}:cancel-1")), Some("web:cancel-1".into()), bearer.clone()),
            (Some(format!("web:{thread}:done-1")), Some("web:done-1".into()), bearer),
        ]
    );
}

fn owner_message(store: &Store, turn_id: &str) -> String {
    store
        .with_conn(|c| {
            c.query_row(
                "SELECT text FROM web_chat_messages WHERE turn_id = ?1 AND role = 'owner'",
                [turn_id],
                |r| r.get(0),
            )
        })
        .unwrap()
}

#[tokio::test]
async fn web_turns_hand_composer_attachments_to_the_model() {
    use std::os::unix::fs::PermissionsExt;
    let Some(root) = isolated(
        "web_turn_runner_tests::web_turns_hand_composer_attachments_to_the_model",
        "WEB_TURN_ATTACH_ROOT",
    ) else {
        return;
    };
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let handler = querier(&root, &provider);
    let store = handler.conversation_store.clone().unwrap();
    let uploads = root.join("web-uploads");
    std::fs::create_dir_all(&uploads).unwrap();
    let id = "0f8fad5b-d9cb-469f-a165-70867728950e";
    for (name, bytes) in [
        (id.to_string(), b"png".to_vec()),
        (format!("{id}.json"), br#"{"name":"shot.png","mime":"image/png","size":3}"#.to_vec()),
    ] {
        let path = uploads.join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let runner = WebTurnRunner::with_uploads(
        Arc::clone(&store),
        Arc::new(handler),
        root.display().to_string(),
        Some(uploads.clone()),
    );
    let thread = store.web_create_thread(None).unwrap().id;
    let turn_id = "0193a000-0000-7000-8000-0000000000a1";

    assert!(matches!(
        runner.submit_with(&thread, turn_id, "", &["not-an-id".to_string()]),
        Err(WebChatError::BadRequest(_))
    ));
    let submitted = runner.submit_with(&thread, turn_id, "", &[id.to_string()]).unwrap();
    assert!(submitted.fresh);
    assert_eq!(owner_message(&store, turn_id), "\u{1F4CE} shot.png");
    let done = terminal(&store, turn_id).await;
    assert_eq!(done.status, WebTurnStatus::Done, "{done:?}");

    let seq = crate::web_attachments::turn_seq(turn_id);
    let image = format!("/tmp/aa-img-{seq}-0.png");
    let prompt = provider.calls().last().unwrap().prompt.clone();
    assert!(prompt.contains(&format!("IMAGE: {image}")), "{prompt}");
    assert!(!Path::new(&image).exists(), "the turn's copy is deleted when it ends");
    assert_eq!(std::fs::read_dir(&uploads).unwrap().count(), 0, "the staged upload is consumed");

    let replay = runner.submit_with(&thread, turn_id, "", &[id.to_string()]).unwrap();
    assert_eq!((replay.fresh, replay.status), (false, WebTurnStatus::Done), "a replay runs nothing");
}

fn capturing_querier(root: &Path) -> (WikiQuerier, Arc<Mutex<Vec<ReasonerOpts>>>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let mut handler = querier(root, &Arc::new(RecordingNativeProvider::new(ProviderKind::Claude)));
    handler.reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![(ProviderKind::Claude, Arc::new(OptsCapture(Arc::clone(&captured))) as Arc<dyn Reasoner>)],
        augmentagent_channel_core::cooldown::CooldownLatch::at(root.join("cooldowns.json")),
    ));
    (handler, captured)
}

/// #3491 (spec D3, D7, D12) — the full-mode marker selects the full-mode
/// preset, and only while the kill switch is on. Without the marker every
/// turn keeps the normal preset.
#[tokio::test]
async fn the_full_mode_marker_selects_owner_full_opts_only_with_the_switch_on() {
    let Some(root) = isolated(
        "web_turn_runner_tests::the_full_mode_marker_selects_owner_full_opts_only_with_the_switch_on",
        "WEB_TURN_FULL_MODE_ROOT",
    ) else {
        return;
    };
    let (handler, captured) = capturing_querier(&root);
    let discord = augmentagent_approval_discord::AuditCtx {
        session_id: "2:10".into(),
        guild_id: Some(1),
        http: None,
        channel_id: Some(serenity::model::id::ChannelId::new(2)),
        owner_authorized: true,
    };
    use augmentagent_approval_discord::interaction::full_mode_turn;
    std::env::set_var("AUGMENTAGENT_FULL_MODE", "on");
    full_mode_turn(true, handler.answer(&discord, "hi")).await.unwrap();
    full_mode_turn(false, handler.answer(&discord, "hi")).await.unwrap();
    handler.answer(&discord, "hi").await.unwrap();
    std::env::set_var("AUGMENTAGENT_FULL_MODE", "off");
    full_mode_turn(true, handler.answer(&discord, "hi")).await.unwrap();
    std::env::remove_var("AUGMENTAGENT_FULL_MODE");
    full_mode_turn(true, handler.answer(&discord, "hi")).await.unwrap();

    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 5);
    assert!(calls[4].full_mode, "unset means on (stage 3)");
    assert!(calls[0].full_mode, "marker and switch on");
    assert!(calls[0].audit_notifier.is_none(), "no high-risk pings in full mode");
    assert_eq!(calls[0].session_id.as_deref(), Some("2:10"), "audit id stays per turn");
    assert!(calls[0].system_prompt.contains("Full mode"));
    for (i, call) in calls.iter().enumerate().skip(1).take(3) {
        assert!(!call.full_mode, "call {i} must use the normal preset");
    }
}

/// #3491 (spec D3) — a dashboard turn runs in full mode only when Node sent
/// `full_mode` (an Access login); an ordinary submit stays normal.
#[tokio::test]
async fn a_dashboard_turn_runs_in_full_mode_only_when_submitted_as_full_mode() {
    let Some(root) = isolated(
        "web_turn_runner_tests::a_dashboard_turn_runs_in_full_mode_only_when_submitted_as_full_mode",
        "WEB_TURN_FULL_MODE_WEB_ROOT",
    ) else {
        return;
    };
    std::env::set_var("AUGMENTAGENT_FULL_MODE", "on");
    let (handler, captured) = capturing_querier(&root);
    let store = handler.conversation_store.clone().unwrap();
    let runner = WebTurnRunner::new(Arc::clone(&store), Arc::new(handler), root.display().to_string());
    let thread = store.web_create_thread(None).unwrap();
    let plain = "0193a000-0000-7000-8000-000000000101";
    let full = "0193a000-0000-7000-8000-000000000102";
    runner.submit_full(&thread.id, plain, "hello", &[], false).unwrap();
    terminal(&store, plain).await;
    runner.submit_full(&thread.id, full, "hello again", &[], true).unwrap();
    terminal(&store, full).await;
    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 2, "{} calls", calls.len());
    assert!(!calls[0].full_mode, "a plain dashboard submit keeps the normal preset");
    assert!(calls[1].full_mode, "an Access submit runs in full mode");
}

// ---- #3491 stage 3: turning full mode on safely (spec D8, D9, D10) ----

fn chain_querier(
    root: &Path,
    claude: Arc<dyn Reasoner>,
) -> (WikiQuerier, Arc<Mutex<Vec<ReasonerOpts>>>, PathBuf) {
    let codex_calls = Arc::new(Mutex::new(Vec::new()));
    let latch_path = root.join("cooldowns-full-mode.json");
    let mut handler = querier(root, &Arc::new(RecordingNativeProvider::new(ProviderKind::Claude)));
    handler.reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![
            (ProviderKind::Claude, claude),
            (ProviderKind::Codex, Arc::new(OptsCapture(Arc::clone(&codex_calls))) as Arc<dyn Reasoner>),
        ],
        augmentagent_channel_core::cooldown::CooldownLatch::at(latch_path.clone()),
    ));
    (handler, codex_calls, latch_path)
}

fn discord_ctx(channel: u64) -> augmentagent_approval_discord::AuditCtx {
    augmentagent_approval_discord::AuditCtx {
        session_id: format!("{channel}:10"),
        guild_id: Some(1),
        http: None,
        channel_id: Some(serenity::model::id::ChannelId::new(channel)),
        owner_authorized: true,
    }
}

#[test]
fn the_limited_mode_tag_names_the_reset_in_eastern_time_or_says_right_now() {
    use crate::full_mode_turn::{limited_tag, Degraded};
    use chrono::TimeZone;
    let reset = chrono::Utc.with_ymd_and_hms(2026, 12, 14, 14, 30, 0).unwrap();
    let now = reset - chrono::Duration::hours(2);
    assert_eq!(limited_tag(&Degraded::ClaudeUnavailable(Some(reset)), now),
        "[limited mode: Claude unavailable until 9:30 AM ET]");
    assert_eq!(limited_tag(&Degraded::ClaudeUnavailable(Some(now + chrono::Duration::minutes(5))), now),
        "[limited mode: Claude unavailable right now]", "under ten minutes away");
    assert_eq!(limited_tag(&Degraded::ClaudeUnavailable(None), now),
        "[limited mode: Claude unavailable right now]");
    assert_eq!(limited_tag(&Degraded::Selected(ProviderKind::Codex), now), "[limited mode: codex selected]");
}

/// D9 — Claude latched before the turn: the turn runs on the normal preset
/// through the chain, and the reply says so. Claude is never called.
#[tokio::test]
async fn a_full_mode_turn_degrades_with_a_tag_while_claude_is_latched() {
    let Some(root) = isolated(
        "web_turn_runner_tests::a_full_mode_turn_degrades_with_a_tag_while_claude_is_latched",
        "WEB_TURN_FULL_DEGRADED_ROOT",
    ) else {
        return;
    };
    std::env::set_var("AUGMENTAGENT_FULL_MODE", "on");
    let claude_calls = Arc::new(Mutex::new(Vec::new()));
    let (handler, codex_calls, latch_path) =
        chain_querier(&root, Arc::new(OptsCapture(Arc::clone(&claude_calls))));
    augmentagent_channel_core::cooldown::CooldownLatch::at(latch_path).latch(
        "claude",
        chrono::Utc::now() + chrono::Duration::hours(3),
        "You've hit your session limit",
    );
    let reply = augmentagent_approval_discord::interaction::full_mode_turn(
        true,
        handler.answer(&discord_ctx(2), "hi"),
    )
    .await
    .unwrap();
    assert!(reply.starts_with("[limited mode: Claude unavailable until "), "{reply}");
    assert!(claude_calls.lock().unwrap().is_empty(), "a latched Claude is never called");
    let codex = codex_calls.lock().unwrap();
    assert_eq!(codex.len(), 1);
    assert!(!codex[0].full_mode, "the degraded turn uses the normal preset");
}

/// D9 — a full-mode turn that fails partway is reported and never replayed
/// on another provider: its side effects may already have happened.
#[tokio::test]
async fn a_full_mode_turn_that_fails_partway_is_reported_and_not_retried() {
    let Some(root) = isolated(
        "web_turn_runner_tests::a_full_mode_turn_that_fails_partway_is_reported_and_not_retried",
        "WEB_TURN_FULL_FAILED_ROOT",
    ) else {
        return;
    };
    std::env::set_var("AUGMENTAGENT_FULL_MODE", "on");
    let (handler, codex_calls, _) = chain_querier(&root, Arc::new(Failing));
    let reply = augmentagent_approval_discord::interaction::full_mode_turn(
        true,
        handler.answer(&discord_ctx(2), "hi"),
    )
    .await
    .expect("a partway failure is a reply, so no surface retries it");
    assert!(reply.starts_with("Full-mode turn failed partway:"), "{reply}");
    assert!(reply.ends_with("Nothing was retried."), "{reply}");
    assert!(codex_calls.lock().unwrap().is_empty(), "no other provider replays it");
}

/// D10 — `/stop` cancels the running turn in this conversation only.
#[test]
fn discord_stop_cancels_only_this_conversations_turn() {
    let root = tempfile::tempdir().unwrap();
    let handler = querier(root.path(), &Arc::new(RecordingNativeProvider::new(ProviderKind::Claude)));
    let (here, _here_guard) = crate::imessage_owner::begin_turn(&handler, &discord_ctx(2));
    let (there, _there_guard) = crate::imessage_owner::begin_turn(&handler, &discord_ctx(3));
    let reply = handler.conversation_control(Some(1), 2, "/stop").expect("handled");
    assert!(reply.starts_with("Stopped."), "{reply}");
    assert!(reply.contains("keeps running"), "says what /stop cannot reach: {reply}");
    assert!(here.is_cancelled());
    assert!(!there.is_cancelled(), "another conversation's turn keeps running");
    assert_eq!(handler.conversation_control(Some(1), 4, "/stop").as_deref(), Some("Nothing is running here."));
    assert_eq!(handler.conversation_control(Some(1), 2, "hello"), None, "only the commands");
}

/// D8 — `/reset` is refused while a turn runs, and otherwise starts fresh.
#[test]
fn discord_reset_waits_for_the_running_turn() {
    let root = tempfile::tempdir().unwrap();
    let handler = querier(root.path(), &Arc::new(RecordingNativeProvider::new(ProviderKind::Claude)));
    {
        let (_token, _guard) = crate::imessage_owner::begin_turn(&handler, &discord_ctx(2));
        let reply = handler.conversation_control(Some(1), 2, "/reset").unwrap();
        assert!(reply.contains("/stop"), "{reply}");
    }
    let reply = handler.conversation_control(Some(1), 2, "/reset").unwrap();
    assert!(reply.starts_with("Conversation reset."), "{reply}");
    let reply = handler.conversation_control(None, 9, "/reset").unwrap();
    assert!(reply.starts_with("Nothing to reset"), "a DM carries its history in each message: {reply}");
}


// ---- #3491 stage 5: Rework in full mode (spec D6) ----

/// A full-mode turn in a card's rework thread is told which card it is
/// reworking, where the context file is, and to post back with set-text;
/// a turn anywhere else is not.
#[tokio::test]
async fn a_full_mode_turn_in_a_rework_thread_carries_its_card() {
    let Some(root) = isolated(
        "web_turn_runner_tests::a_full_mode_turn_in_a_rework_thread_carries_its_card",
        "WEB_TURN_REWORK_ROOT",
    ) else {
        return;
    };
    std::env::set_var("AUGMENTAGENT_FULL_MODE", "on");
    let (handler, captured) = capturing_querier(&root);
    handler.conversation_store.as_ref().unwrap().record_rework_thread("act-7", 77).unwrap();
    use augmentagent_approval_discord::interaction::full_mode_turn;
    full_mode_turn(true, handler.answer(&discord_ctx(77), "make it warmer")).await.unwrap();
    full_mode_turn(true, handler.answer(&discord_ctx(78), "hi")).await.unwrap();
    let calls = captured.lock().unwrap();
    assert_eq!(calls.len(), 2);
    let rework = &calls[0].system_prompt;
    assert!(rework.contains("augmentagent approvals set-text act-7 --text-file"), "{rework}");
    assert!(rework.contains("rework/act-7.md"), "names the context file");
    assert!(rework.contains("Never send"), "says not to send directly");
    assert!(!calls[1].system_prompt.contains("approvals set-text"), "only in a rework thread");
}

#[test]
fn approvals_set_text_parses_an_action_and_a_text_file() {
    use clap::Parser;
    let cli = crate::Cli::try_parse_from([
        "augmentagent", "approvals", "set-text", "act-7", "--text-file", "/tmp/draft.md",
    ])
    .unwrap();
    match cli.cmd {
        crate::Cmd::Approvals { op: crate::ApprovalsOp::SetText { action_id, text_file } } => {
            assert_eq!(action_id, "act-7");
            assert_eq!(text_file, std::path::PathBuf::from("/tmp/draft.md"));
        }
        _ => panic!("wrong command"),
    }
    assert!(crate::Cli::try_parse_from(["augmentagent", "approvals", "set-text", "act-7"]).is_err(),
        "the text file is required");
}


/// `approvals set-text` sends one `action.set_text` frame to the daemon
/// socket and reports a refusal as an error.
#[test]
fn set_text_request_speaks_the_daemon_socket_protocol() {
    use std::io::{BufRead, Write};
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("web.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let server = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for reply in [r#"{"ok":true,"outcome":{"kind":"revised"}}"#, r#"{"ok":false,"code":"already_resolved","error":"sent"}"#] {
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            std::io::BufReader::new(&stream).read_line(&mut line).unwrap();
            seen.push(serde_json::from_str::<serde_json::Value>(&line).unwrap());
            (&stream).write_all(format!("{reply}\n").as_bytes()).unwrap();
        }
        seen
    });
    crate::set_text_request(&socket, "act-7", "Warmer draft").unwrap();
    let refused = crate::set_text_request(&socket, "act-8", "late").unwrap_err().to_string();
    assert!(refused.contains("already_resolved"), "{refused}");
    let seen = server.join().unwrap();
    assert_eq!(seen[0], serde_json::json!({"v": 1, "op": "action.set_text", "action_id": "act-7", "text": "Warmer draft"}));
}

/// #3491 follow-up — a full-mode turn keeps every per-turn Jarvis tool a
/// normal owner turn gets. TabAgent is the one exception: it comes from the
/// owner's own MCP server, tagged with the turn's run id so the dashboard's
/// live view and "Show work" find the browser.
#[tokio::test]
async fn full_mode_turns_keep_the_owner_tool_surface_and_tag_the_browser_run() {
    let Some(root) = isolated(
        "web_turn_runner_tests::full_mode_turns_keep_the_owner_tool_surface_and_tag_the_browser_run",
        "WEB_TURN_FULL_PARITY_ROOT",
    ) else {
        return;
    };
    std::fs::create_dir_all(root.join("sidecars/computer-use")).unwrap();
    std::fs::write(root.join("sidecars/computer-use/mcp.mjs"), "").unwrap();
    let token = root.join("tabagent.token");
    std::fs::write(&token, "token-for-tests\n").unwrap();
    std::fs::set_permissions(&token, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    std::env::set_var("AUGMENTAGENT_TABAGENT_TOKEN_FILE", &token);
    std::env::set_var("NEWSLETTERBUDDY_URL", "http://127.0.0.1:9");
    std::env::set_var("AUGMENTAGENT_FULL_MODE", "on");
    let (handler, captured) = capturing_querier(&root);
    use augmentagent_approval_discord::interaction::{full_mode_turn, owner_history};
    let discord = augmentagent_approval_discord::AuditCtx {
        session_id: "2:10".into(),
        guild_id: Some(1),
        http: None,
        channel_id: Some(serenity::model::id::ChannelId::new(2)),
        owner_authorized: true,
    };
    owner_history(true, handler.answer(&discord, "hi")).await.unwrap();
    owner_history(true, full_mode_turn(true, handler.answer(&discord, "hi"))).await.unwrap();
    let web = web_audit_ctx("thread", "turn");
    in_web_turn("thread", owner_history(true, full_mode_turn(true, handler.answer(&web, "hi"))))
        .await
        .unwrap();

    let calls = captured.lock().unwrap();
    let (normal, full, web_full) = (&calls[0], &calls[1], &calls[2]);
    assert!(!normal.full_mode && full.full_mode && web_full.full_mode);
    let servers = |opts: &ReasonerOpts| -> BTreeSet<String> {
        let settings: serde_json::Value =
            serde_json::from_str(opts.settings_json.as_deref().unwrap_or("{}")).unwrap();
        settings["mcpServers"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default()
    };
    let (normal_servers, full_servers) = (servers(normal), servers(full));
    assert!(normal_servers.contains("computer") && normal_servers.contains("model"),
        "fixture attaches the per-turn tools: {normal_servers:?}");
    for server in &normal_servers {
        if server == "tabagent" {
            continue;
        }
        assert!(full_servers.contains(server), "full mode lost the {server} tool: {full_servers:?}");
    }
    assert!(!full_servers.contains("tabagent"), "TabAgent comes from the owner's own server");
    let env = |opts: &ReasonerOpts, name: &str| opts.env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    assert_eq!(env(normal, "NEWSLETTERBUDDY_REQUEST_ID").is_some(), env(full, "NEWSLETTERBUDDY_REQUEST_ID").is_some(),
        "newsletter tools match the normal turn");
    assert_eq!(env(web_full, "TABAGENT_RUN_ID").as_deref(), Some("web:turn"),
        "the dashboard live view finds the run by this tag");
    assert_eq!(env(web_full, "AUGMENTAGENT_ORIGIN_SESSION").as_deref(), Some("web:thread:turn"),
        "a card the web turn creates is linked back to that turn");
    assert_eq!(env(full, "TABAGENT_RUN_ID").as_deref(), Some("discord:10"),
        "the Discord live status and turn page find the run by its message id (#3091)");
}

/// #3406 — a web turn runs as a chat turn: its provider call leaves one
/// timing row keyed to the claimed web surface turn.
#[tokio::test]
async fn a_web_turn_records_a_chat_timing_row() {
    let Some(root) = isolated(
        "web_turn_runner_tests::a_web_turn_records_a_chat_timing_row",
        "WEB_TURN_CHAT_METRICS_ROOT",
    ) else {
        return;
    };
    let provider = Arc::new(RecordingNativeProvider::new(ProviderKind::Claude));
    let (store, runner) = runner(&root, &provider);
    let thread = store.web_create_thread(None).unwrap().id;
    runner.submit(&thread, "t1", "what is on today").unwrap();
    assert_eq!(terminal(&store, "t1").await.status, WebTurnStatus::Done);
    let rows = store.chat_turn_metrics(0, None).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let keys = rows[0].metric.keys.clone().expect("web turn is claimed");
    assert_eq!(keys.platform, "web");
    assert_eq!(keys.turn_id, web_turn_ref(&thread, "t1").turn_id());
    assert_eq!(rows[0].metric.outcome, "ok");
}
