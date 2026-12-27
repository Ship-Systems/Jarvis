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


/// Answers at once; the filing call (recognised by its prompt) waits on a
/// release signal, then reports which tools it was given.
struct SlowFiling {
    prompts: Arc<std::sync::Mutex<Vec<String>>>,
    filing_tools: Arc<std::sync::Mutex<Option<Vec<String>>>>,
    release: Arc<tokio::sync::Notify>,
    fail_filing: bool,
}
#[async_trait::async_trait]
impl Reasoner for SlowFiling {
    async fn call(&self, opts: &ReasonerOpts, prompt: &str) -> anyhow::Result<String> {
        self.prompts.lock().unwrap().push(prompt.to_string());
        if prompt.contains("durable-facts filing pass") {
            self.release.notified().await;
            *self.filing_tools.lock().unwrap() = Some(opts.allowed_tools.clone());
            if self.fail_filing {
                anyhow::bail!("filing provider down");
            }
            return Ok("nothing to file".into());
        }
        Native.call(opts, prompt).await?;
        Ok("the answer".into())
    }
}

async fn eventually(mut check: impl FnMut() -> bool) -> bool {
    for _ in 0..200 {
        if check() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    false
}

/// #404 — with deferred filing on, a chat turn is told to skip the
/// durable-facts pass and its answer returns while the filing call is still
/// running; that call then gets the exchange and only the wiki file tools.
/// A failed filing call never touches the reply. Off, nothing changes.
#[tokio::test]
async fn deferred_filing_answers_first_and_files_after() {
    use crate::QueryHandler;
    let Ok(root) = std::env::var("DEFERRED_FILING_TEST_ROOT") else {
        for (mode, fail, delivered) in [("on", "0", "1"), ("on", "1", "1"), ("on", "0", "0"), ("off", "0", "1")] {
            let d = tempfile::tempdir().unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "chat_turn_metrics_tests::deferred_filing_answers_first_and_files_after", "--nocapture"])
                .env("DEFERRED_FILING_TEST_ROOT", d.path())
                .env("AUGMENTAGENT_DEFERRED_FILING", mode)
                .env("DEFERRED_FILING_FAIL", fail)
                .env("DEFERRED_FILING_DELIVERED", delivered)
                .env("DISCORD_QUERY_CHANNEL_ID", "2")
                .env("AUGMENTAGENT_MODEL_SELECTION_CONFIG", d.path().join("selection.json"))
                .env("AUGMENTAGENT_MODEL_ROUTER_CONFIG", d.path().join("router.json"))
                .env("AUGMENTAGENT_STATE_DIR", d.path().join("state"))
                .output()
                .unwrap();
            assert!(out.status.success(), "mode={mode} fail={fail}\n{}\n{}",
                String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        }
        return;
    };
    let on = std::env::var("AUGMENTAGENT_DEFERRED_FILING").as_deref() == Ok("on");
    let fail = std::env::var("DEFERRED_FILING_FAIL").as_deref() == Ok("1");
    let delivered = std::env::var("DEFERRED_FILING_DELIVERED").as_deref() == Ok("1");
    let root = std::path::PathBuf::from(root);
    let wiki = root.join("wiki");
    std::fs::create_dir_all(&wiki).unwrap();
    let store = Arc::new(Store::open(root.join("db")).unwrap());
    let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let filing_tools = Arc::new(std::sync::Mutex::new(None));
    let release = Arc::new(tokio::sync::Notify::new());
    let provider = SlowFiling {
        prompts: Arc::clone(&prompts),
        filing_tools: Arc::clone(&filing_tools),
        release: Arc::clone(&release),
        fail_filing: fail,
    };
    let reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![(ProviderKind::Claude, Arc::new(provider))],
        CooldownLatch::at(root.join("cooldowns.json")),
    ));
    let q = crate::wiki_querier(reasoner, wiki, root.clone(), store.clone(), true);

    use augmentagent_approval_discord::interaction::ReplyFollowup;
    let followup = ReplyFollowup::default();
    let audit = ctx("2:1", true);
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        followup.scope(q.answer_turn(&audit, "", "Ben moved to Denver last week")),
    ).await.expect("the reply never waits on filing").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(prompts.lock().unwrap().len(), 1, "filing must wait for delivery");
    followup.complete(delivered);
    assert!(answer.contains("the answer"), "{answer}");
    let first = prompts.lock().unwrap()[0].clone();
    assert_eq!(first.contains("<turn_rules>"), on, "{first}");
    if !on || !delivered {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(prompts.lock().unwrap().len(), 1, "filing requires the switch and a delivered reply");
        return;
    }
    assert!(eventually(|| prompts.lock().unwrap().len() == 2).await, "filing call started");
    let filing = prompts.lock().unwrap()[1].clone();
    assert!(filing.contains("<owner_message>\nBen moved to Denver last week\n</owner_message>"), "{filing}");
    assert!(filing.contains("the answer"), "{filing}");
    release.notify_one();
    assert!(eventually(|| filing_tools.lock().unwrap().is_some()).await);
    assert_eq!(filing_tools.lock().unwrap().clone().unwrap(), vec!["Read", "Grep", "Glob", "Write", "Edit"]);
    // A voice turn defers nothing even with the switch on.
    augmentagent_approval_discord::interaction::voice_turn(
        q.answer_turn(&ctx("2:2", true), "", "voice note")).await.unwrap();
    let voice = prompts.lock().unwrap().last().cloned().unwrap();
    assert!(!voice.contains("<turn_rules>"), "{voice}");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(prompts.lock().unwrap().len(), 3, "voice starts no filing call");
}

/// Records every prompt it is sent, joining the native session like [`Native`].
struct Prompts(Arc<std::sync::Mutex<Vec<String>>>);
#[async_trait::async_trait]
impl Reasoner for Prompts {
    async fn call(&self, opts: &ReasonerOpts, prompt: &str) -> anyhow::Result<String> {
        self.0.lock().unwrap().push(prompt.to_string());
        Native.call(opts, prompt).await
    }
}

fn primer_block(prompt: &str) -> &str {
    let start = prompt.find("<wiki_context>").expect("primer present");
    let end = prompt.find("</wiki_context>").expect("primer closed");
    &prompt[start..end]
}

/// #3407 — with the primer on, a chat turn's prompt carries the wiki pages
/// the owner's *current* message names, never pages that only the history
/// names, in the order time line, owner rules, primer, question. A voice
/// turn gets no primer. The outcome lands in the turn's timing row.
#[tokio::test]
async fn chat_turns_get_the_wiki_primer_for_the_current_message_only() {
    use crate::QueryHandler;
    let Ok(root) = std::env::var("CHAT_PRIMER_TEST_ROOT") else {
        let d = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "chat_turn_metrics_tests::chat_turns_get_the_wiki_primer_for_the_current_message_only", "--nocapture"])
            .env("CHAT_PRIMER_TEST_ROOT", d.path())
            .env("AUGMENTAGENT_CHAT_PRIMER", "on")
            .env("DISCORD_QUERY_CHANNEL_ID", "2")
            .env("AUGMENTAGENT_MODEL_SELECTION_CONFIG", d.path().join("selection.json"))
            .env("AUGMENTAGENT_MODEL_ROUTER_CONFIG", d.path().join("router.json"))
            .env("AUGMENTAGENT_STATE_DIR", d.path().join("state"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}\n{}",
            String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        return;
    };
    let root = std::path::PathBuf::from(root);
    let wiki = root.join("wiki");
    for (path, body) in [
        ("about/me.md", "# Me\n\n## Writing style preferences\n\n- No emojis in drafts.\n"),
        ("projects/harbor.md", "# Harbor Migration\n\nOwner: [Ben Ito](../people/ben-ito.md).\n"),
        ("people/ben-ito.md", "# Ben Ito\n\nCutover scheduled for June 9.\n"),
        ("orgs/bluefin.md", "# Bluefin Studio\n\nDesign agency.\n"),
    ] {
        let file = wiki.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }
    let store = Arc::new(Store::open(root.join("db")).unwrap());
    let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![(ProviderKind::Claude, Arc::new(Prompts(Arc::clone(&prompts))))],
        CooldownLatch::at(root.join("cooldowns.json")),
    ));
    let q = crate::wiki_querier(reasoner, wiki, root.clone(), store.clone(), true);
    let current = "When is the Harbor migration cutover?";
    let history = "user: what does Bluefin Studio do again?";

    // Native (claimed) route and legacy route: history reaches the prompt on
    // the legacy route, never the primer.
    q.answer_turn(&ctx("2:1", true), history, current).await.unwrap();
    q.answer_turn(&ctx("2:2", false), history, current).await.unwrap();
    // A voice turn gets no primer.
    augmentagent_approval_discord::interaction::voice_turn(
        q.answer_turn(&ctx("2:3", true), "", current)).await.unwrap();

    let prompts = prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 3, "{prompts:?}");
    for prompt in &prompts[..2] {
        let block = primer_block(prompt);
        assert!(block.contains("projects/harbor"), "{block}");
        assert!(!block.contains("bluefin"), "{block}");
        let rules = prompt.find("<owner_rules>").expect("owner rules present");
        let primer = prompt.find("<wiki_context>").unwrap();
        let question = prompt.rfind(current).unwrap();
        assert!(rules < primer && primer < question, "{prompt}");
    }
    assert!(prompts[1].contains("Bluefin Studio do again"), "legacy prompt keeps its history");
    assert!(!prompts[2].contains("<wiki_context>"), "{}", prompts[2]);

    let rows = store.chat_turn_metrics(0, None).unwrap();
    let outcomes: Vec<_> = rows.iter().map(|r| r.metric.primer_outcome.clone()).collect();
    assert_eq!(outcomes, vec![Some("ok".to_string()), Some("ok".to_string())]);
    assert!(rows.iter().all(|r| r.metric.primer_chars.unwrap_or(0) > 0 && r.metric.primer_ms.is_some()));
}

/// Full-mode owner turns (#3491) take their own path (`answer_full`). They
/// must still get the #3407 primer and #404 deferred filing, or neither
/// feature reaches most owner chats.
#[tokio::test]
async fn full_mode_turns_get_the_primer_and_deferred_filing() {
    use crate::QueryHandler;
    let Ok(root) = std::env::var("FULL_MODE_FEATURES_TEST_ROOT") else {
        let d = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "chat_turn_metrics_tests::full_mode_turns_get_the_primer_and_deferred_filing", "--nocapture"])
            .env("FULL_MODE_FEATURES_TEST_ROOT", d.path())
            .env("AUGMENTAGENT_FULL_MODE", "on")
            .env("AUGMENTAGENT_CHAT_PRIMER", "on")
            .env("AUGMENTAGENT_DEFERRED_FILING", "on")
            .env("DISCORD_QUERY_CHANNEL_ID", "2")
            .env("AUGMENTAGENT_MODEL_SELECTION_CONFIG", d.path().join("selection.json"))
            .env("AUGMENTAGENT_MODEL_ROUTER_CONFIG", d.path().join("router.json"))
            .env("AUGMENTAGENT_STATE_DIR", d.path().join("state"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}\n{}",
            String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        return;
    };
    let root = std::path::PathBuf::from(root);
    let wiki = root.join("wiki");
    for (path, body) in [
        ("projects/harbor.md", "# Harbor Migration\n\nOwner: [Ben Ito](../people/ben-ito.md).\n"),
        ("people/ben-ito.md", "# Ben Ito\n\nCutover scheduled for June 9.\n"),
    ] {
        let file = wiki.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }
    let store = Arc::new(Store::open(root.join("db")).unwrap());
    let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let reasoner = Arc::new(FallbackReasoner::for_tests(
        vec![(ProviderKind::Claude, Arc::new(Prompts(Arc::clone(&prompts))))],
        CooldownLatch::at(root.join("cooldowns.json")),
    ));
    let q = crate::wiki_querier(reasoner, wiki, root.clone(), store.clone(), true);
    let followup = augmentagent_approval_discord::interaction::ReplyFollowup::default();
    followup
        .scope(augmentagent_approval_discord::interaction::full_mode_turn(
            true,
            q.answer_turn(&ctx("2:1", true), "", "When is the Harbor migration cutover?"),
        ))
        .await
        .unwrap();
    let first = prompts.lock().unwrap()[0].clone();
    assert!(first.contains("<wiki_context>") && first.contains("projects/harbor"), "{first}");
    assert!(first.contains("<turn_rules>"), "{first}");
    // Filing waits for delivery, then runs as its own call.
    assert_eq!(prompts.lock().unwrap().len(), 1);
    followup.complete(true);
    assert!(eventually(|| prompts.lock().unwrap().len() == 2).await, "filing call started after delivery");
    assert!(prompts.lock().unwrap()[1].contains("durable-facts filing pass"));
    let rows = store.chat_turn_metrics(0, None).unwrap();
    assert_eq!(rows[0].metric.primer_outcome.as_deref(), Some("ok"));
}
