//! #3406 — the chat-turn context and the per-call timing recorder.
//!
//! A text entry point (Discord/WhatsApp/iMessage-owner `answer_turn`, the web
//! runner, the Slack harness) wraps its turn in [`ChatTurn::scope`]. Voice
//! paths never do: Discord voice runs inside
//! `augmentagent_approval_discord::interaction::voice_turn`, which makes
//! [`begin_text_turn`] refuse, and the phone agent calls `answer` directly.
//! The fallback chain wraps each provider attempt in [`call_scope`]; the
//! Claude CLI reasoner reports its phases through the hook functions below.
//! Outside a chat turn every hook is a no-op and nothing is recorded.
//!
//! Content-free by construction: only tool names, MCP server names and
//! timestamps are kept, never arguments, results or message text.
use augmentagent_store::{ChatTurnKeys, ChatTurnMetric, Store};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// What the wiki primer (#3407) did on this turn. Written on the turn's first
/// call only.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrimerRecord {
    pub ms: Option<i64>,
    pub outcome: Option<String>,
    pub chars: Option<i64>,
}

/// One owner text turn.
pub struct ChatTurn {
    turn_uid: String,
    current_message: String,
    received_at_ms: i64,
    store: Option<Arc<Store>>,
    keys: Mutex<Option<ChatTurnKeys>>,
    call_seq: AtomicU32,
    primer: Mutex<PrimerRecord>,
}

tokio::task_local! {
    static TURN: Arc<ChatTurn>;
    static CALL: Arc<Mutex<Call>>;
}

impl ChatTurn {
    /// A new turn for the owner's `current_message`. Rows go to `store`; with
    /// no store the turn still runs and nothing is recorded.
    pub fn new(current_message: &str, store: Option<Arc<Store>>) -> Arc<Self> {
        Arc::new(Self {
            turn_uid: uuid::Uuid::new_v4().to_string(),
            current_message: current_message.to_string(),
            received_at_ms: now_ms(),
            store,
            keys: Mutex::new(None),
            call_seq: AtomicU32::new(0),
            primer: Mutex::new(PrimerRecord::default()),
        })
    }

    /// Run `future` as this turn.
    pub async fn scope<F: Future>(self: Arc<Self>, future: F) -> F::Output {
        TURN.scope(self, future).await
    }

    pub fn turn_uid(&self) -> &str {
        &self.turn_uid
    }

    /// The owner's current message, without history or attachments' bodies.
    pub fn current_message(&self) -> &str {
        &self.current_message
    }

    pub fn store(&self) -> Option<&Arc<Store>> {
        self.store.as_ref()
    }

    pub fn keys(&self) -> Option<ChatTurnKeys> {
        self.keys.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn set_primer(&self, primer: PrimerRecord) {
        *self.primer.lock().unwrap_or_else(|p| p.into_inner()) = primer;
    }

    pub fn primer(&self) -> PrimerRecord {
        self.primer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

/// The chat turn this task is running, if any.
pub fn current() -> Option<Arc<ChatTurn>> {
    TURN.try_with(Arc::clone).ok()
}

/// Whether this task is answering a voice turn.
pub fn in_voice() -> bool {
    augmentagent_approval_discord::interaction::is_voice_turn()
}

/// Run `future` as a voice turn: no chat turn starts inside it.
pub async fn voice<F: Future>(future: F) -> F::Output {
    augmentagent_approval_discord::interaction::voice_turn(future).await
}

/// A fresh turn for a text entry point, or `None` inside a voice turn or when
/// a chat turn is already running (an outer entry point owns it).
pub fn begin_text_turn(current_message: &str, store: Option<Arc<Store>>) -> Option<Arc<ChatTurn>> {
    if in_voice() || current().is_some() {
        return None;
    }
    Some(ChatTurn::new(current_message, store))
}

/// Run `future` inside `turn` when there is one, otherwise as is.
pub async fn within<F: Future>(turn: Option<Arc<ChatTurn>>, future: F) -> F::Output {
    match turn {
        Some(turn) => turn.scope(future).await,
        None => future.await,
    }
}

/// Record that the running chat turn was claimed as a surface turn.
pub fn claimed(keys: ChatTurnKeys) {
    let _ = TURN.try_with(|turn| {
        *turn.keys.lock().unwrap_or_else(|p| p.into_inner()) = Some(keys);
    });
}

#[derive(Default)]
struct Call {
    provider: String,
    model: Option<String>,
    effort: Option<String>,
    started_ms: i64,
    spawn_ms: Option<i64>,
    admitted_ms: Option<i64>,
    prompt_written_ms: Option<i64>,
    init_ms: Option<i64>,
    first_event_ms: Option<i64>,
    first_text_ms: Option<i64>,
    result_ms: Option<i64>,
    tool_calls: u32,
    /// Tool names per assistant message, in first-seen order.
    tool_names: Vec<Vec<String>>,
    message_index: HashMap<String, usize>,
    mcp_servers: Vec<String>,
    outcome: Option<String>,
}

/// Writes the call's row when the attempt ends, including when its future is
/// dropped (watchdog, cancellation): such a call is recorded as `dropped`.
struct RowGuard {
    turn: Arc<ChatTurn>,
    seq: u32,
    call: Arc<Mutex<Call>>,
}

impl Drop for RowGuard {
    fn drop(&mut self) {
        let Some(store) = self.turn.store.as_ref() else {
            return;
        };
        let call = self.call.lock().unwrap_or_else(|p| p.into_inner());
        let primer = if self.seq == 0 {
            self.turn.primer()
        } else {
            PrimerRecord::default()
        };
        let metric = ChatTurnMetric {
            turn_uid: self.turn.turn_uid.clone(),
            call_seq: self.seq,
            keys: self.turn.keys(),
            provider: call.provider.clone(),
            model: call.model.clone(),
            effort: call.effort.clone(),
            received_at_ms: self.turn.received_at_ms,
            call_started_at_ms: call.started_ms,
            spawn_at_ms: call.spawn_ms,
            admitted_at_ms: call.admitted_ms,
            prompt_written_at_ms: call.prompt_written_ms,
            init_at_ms: call.init_ms,
            first_event_at_ms: call.first_event_ms,
            first_text_at_ms: call.first_text_ms,
            result_at_ms: call.result_ms,
            ended_at_ms: now_ms(),
            tool_calls: call.tool_calls,
            parallel_messages: call
                .tool_names
                .iter()
                .filter(|names| names.len() >= 2)
                .count() as u32,
            tool_names: call.tool_names.clone(),
            mcp_servers: call.mcp_servers.clone(),
            primer_ms: primer.ms,
            primer_outcome: primer.outcome,
            primer_chars: primer.chars,
            outcome: call.outcome.clone().unwrap_or_else(|| "dropped".into()),
        };
        // Accounting never fails a turn the model already answered.
        if let Err(error) = store.record_chat_turn_metric(&metric) {
            tracing::warn!(%error, turn_uid = %metric.turn_uid, "chat turn metric not recorded");
        }
    }
}

/// Run one provider attempt. Inside a chat turn it gets the next call number
/// and a row; outside one it just runs `future`.
pub async fn call_scope<T, F>(
    provider: &str,
    model: Option<&str>,
    effort: Option<&str>,
    future: F,
) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>>,
{
    let Some(turn) = current() else {
        return future.await;
    };
    let seq = turn.call_seq.fetch_add(1, Ordering::SeqCst);
    let call = Arc::new(Mutex::new(Call {
        provider: provider.to_string(),
        model: model.map(str::to_string),
        effort: effort.map(str::to_string),
        started_ms: now_ms(),
        ..Default::default()
    }));
    let guard = RowGuard {
        turn,
        seq,
        call: Arc::clone(&call),
    };
    let result = CALL.scope(Arc::clone(&call), future).await;
    call.lock().unwrap_or_else(|p| p.into_inner()).outcome = Some(if result.is_ok() {
        "ok".into()
    } else {
        "error".into()
    });
    drop(guard);
    result
}

fn with_call(f: impl FnOnce(&mut Call)) {
    let _ = CALL.try_with(|call| f(&mut call.lock().unwrap_or_else(|p| p.into_inner())));
}

/// The CLI is about to be spawned.
pub fn spawned() {
    with_call(|c| c.spawn_ms = Some(now_ms()));
}

/// The spawned CLI was admitted (resource and model gates passed).
pub fn admitted() {
    with_call(|c| c.admitted_ms = Some(now_ms()));
}

/// The prompt is fully written to the CLI's stdin.
pub fn prompt_written() {
    with_call(|c| c.prompt_written_ms = Some(now_ms()));
}

/// The model the call actually used, when routing chose another.
pub fn set_model(model: &str) {
    with_call(|c| c.model = Some(model.to_string()));
}

/// One line of the CLI's `stream-json` output. Assistant events are grouped
/// by `message.id`: Claude Code may emit one event per content block, so
/// several events can belong to one API message.
pub fn stream_line(line: &str) {
    if CALL.try_with(|_| ()).is_err() {
        return;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return;
    };
    let now = now_ms();
    with_call(|c| match value["type"].as_str() {
        Some("system") if value["subtype"] == "init" => {
            c.init_ms.get_or_insert(now);
            if let Some(servers) = value["mcp_servers"].as_array() {
                c.mcp_servers = servers
                    .iter()
                    .filter_map(|s| {
                        let name = s["name"].as_str()?;
                        Some(format!(
                            "{name}:{}",
                            s["status"].as_str().unwrap_or("unknown")
                        ))
                    })
                    .collect();
            }
        }
        Some("assistant") => {
            c.first_event_ms.get_or_insert(now);
            let message = &value["message"];
            let id = message["id"].as_str().map(str::to_string);
            for block in message["content"].as_array().into_iter().flatten() {
                match block["type"].as_str() {
                    Some("tool_use") => {
                        let name = block["name"].as_str().unwrap_or("unknown").to_string();
                        let index = match &id {
                            Some(id) => match c.message_index.get(id) {
                                Some(index) => *index,
                                None => {
                                    c.tool_names.push(Vec::new());
                                    let index = c.tool_names.len() - 1;
                                    c.message_index.insert(id.clone(), index);
                                    index
                                }
                            },
                            None => {
                                c.tool_names.push(Vec::new());
                                c.tool_names.len() - 1
                            }
                        };
                        c.tool_names[index].push(name);
                        c.tool_calls += 1;
                    }
                    Some("text")
                        if block["text"].as_str().is_some_and(|t| !t.trim().is_empty()) =>
                    {
                        c.first_text_ms.get_or_insert(now);
                    }
                    _ => {}
                }
            }
        }
        Some("result") => {
            c.result_ms = Some(now);
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (Arc<Store>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (
            Arc::new(Store::open(dir.path().join("data.db")).unwrap()),
            dir,
        )
    }

    fn keys() -> ChatTurnKeys {
        ChatTurnKeys {
            platform: "web".into(),
            account_id: "local".into(),
            conversation_id: "thread".into(),
            thread_id: String::new(),
            turn_id: "turn-1".into(),
        }
    }

    const STREAM: &[&str] = &[
        r#"{"type":"system","subtype":"init","session_id":"s","mcp_servers":[{"name":"memory","status":"connected"},{"name":"tabagent","status":"failed"}]}"#,
        r#"{"type":"assistant","message":{"id":"msg_a","content":[{"type":"tool_use","id":"t1","name":"Grep","input":{}}]}}"#,
        r#"{"type":"assistant","message":{"id":"msg_a","content":[{"type":"tool_use","id":"t2","name":"mcp__memory__search_messages","input":{}}]}}"#,
        r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1"}]}}"#,
        r#"{"type":"assistant","message":{"id":"msg_b","content":[{"type":"tool_use","id":"t3","name":"Read","input":{}},{"type":"text","text":"   "}]}}"#,
        r#"{"type":"assistant","message":{"id":"msg_c","content":[{"type":"text","text":"the answer"}]}}"#,
        r#"{"type":"result","result":"the answer"}"#,
    ];

    async fn stream_call() -> anyhow::Result<String> {
        spawned();
        admitted();
        prompt_written();
        for line in STREAM {
            stream_line(line);
        }
        Ok("the answer".into())
    }

    #[tokio::test]
    async fn a_call_inside_a_chat_turn_records_its_phases_and_tool_shape() {
        let (store, _dir) = store();
        let turn = ChatTurn::new("what is on my calendar", Some(Arc::clone(&store)));
        let answer = Arc::clone(&turn)
            .scope(async {
                claimed(keys());
                call_scope("claude", Some("claude-opus-5-5"), None, stream_call()).await
            })
            .await
            .unwrap();
        assert_eq!(answer, "the answer");
        let rows = store.chat_turn_metrics(0, None).unwrap();
        assert_eq!(rows.len(), 1);
        let m = &rows[0].metric;
        assert_eq!(m.turn_uid, turn.turn_uid());
        assert_eq!(m.call_seq, 0);
        assert_eq!(m.keys, Some(keys()));
        assert_eq!(m.provider, "claude");
        assert_eq!(m.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(m.tool_calls, 3);
        assert_eq!(m.parallel_messages, 1);
        assert_eq!(
            m.tool_names,
            vec![
                vec![
                    "Grep".to_string(),
                    "mcp__memory__search_messages".to_string()
                ],
                vec!["Read".to_string()]
            ]
        );
        assert_eq!(m.mcp_servers, vec!["memory:connected", "tabagent:failed"]);
        assert_eq!(m.outcome, "ok");
        let phases = [
            Some(m.received_at_ms),
            Some(m.call_started_at_ms),
            m.spawn_at_ms,
            m.admitted_at_ms,
            m.prompt_written_at_ms,
            m.init_at_ms,
            m.first_event_at_ms,
            m.first_text_at_ms,
            m.result_at_ms,
            Some(m.ended_at_ms),
        ];
        assert!(phases.iter().all(Option::is_some), "{phases:?}");
        assert!(phases.windows(2).all(|w| w[0] <= w[1]), "{phases:?}");
    }

    #[tokio::test]
    async fn outside_a_chat_turn_nothing_is_recorded_and_hooks_are_inert() {
        let (store, _dir) = store();
        let answer = call_scope("claude", None, None, stream_call())
            .await
            .unwrap();
        assert_eq!(answer, "the answer");
        assert!(current().is_none());
        assert!(store.chat_turn_metrics(0, None).unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unclaimed_turn_is_recorded_without_surface_keys() {
        let (store, _dir) = store();
        let turn = ChatTurn::new("hi", Some(Arc::clone(&store)));
        turn.scope(call_scope("claude", None, None, stream_call()))
            .await
            .unwrap();
        let rows = store.chat_turn_metrics(0, None).unwrap();
        assert_eq!(rows[0].metric.keys, None);
        assert!(!rows[0].metric.turn_uid.is_empty());
    }

    #[tokio::test]
    async fn each_attempt_gets_the_next_call_number_and_only_the_first_carries_the_primer() {
        let (store, _dir) = store();
        let turn = ChatTurn::new("hi", Some(Arc::clone(&store)));
        turn.set_primer(PrimerRecord {
            ms: Some(420),
            outcome: Some("ok".into()),
            chars: Some(900),
        });
        Arc::clone(&turn)
            .scope(async {
                let first: anyhow::Result<String> =
                    call_scope("claude", None, None, async { anyhow::bail!("quota") }).await;
                assert!(first.is_err());
                call_scope("codex", None, None, async {
                    Ok::<_, anyhow::Error>("ok".to_string())
                })
                .await
            })
            .await
            .unwrap();
        let rows = store.chat_turn_metrics(0, None).unwrap();
        let summary: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r.metric.call_seq,
                    r.metric.provider.as_str(),
                    r.metric.outcome.as_str(),
                    r.metric.primer_ms,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![(0, "claude", "error", Some(420)), (1, "codex", "ok", None)]
        );
        // A non-Claude attempt reports no stream phases.
        assert_eq!(rows[1].metric.init_at_ms, None);
        assert_eq!(rows[1].metric.spawn_at_ms, None);
    }

    #[tokio::test]
    async fn a_dropped_call_is_still_recorded() {
        let (store, _dir) = store();
        let turn = ChatTurn::new("hi", Some(Arc::clone(&store)));
        turn.scope(async {
            let slow = call_scope("claude", None, None, async {
                spawned();
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                Ok::<_, anyhow::Error>(())
            });
            let timed = tokio::time::timeout(std::time::Duration::from_millis(20), slow).await;
            assert!(timed.is_err());
        })
        .await;
        let rows = store.chat_turn_metrics(0, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].metric.outcome, "dropped");
        assert!(rows[0].metric.spawn_at_ms.is_some());
    }

    #[tokio::test]
    async fn a_store_that_cannot_record_never_fails_the_call() {
        let (store, _dir) = store();
        store
            .with_conn(|c| c.execute("DROP TABLE chat_turn_metrics", []))
            .unwrap();
        let turn = ChatTurn::new("hi", Some(Arc::clone(&store)));
        let answer = turn
            .scope(call_scope("claude", None, None, stream_call()))
            .await
            .unwrap();
        assert_eq!(answer, "the answer");
    }

    #[tokio::test]
    async fn no_text_turn_starts_inside_a_voice_turn_or_another_chat_turn() {
        assert!(begin_text_turn("hello", None).is_some());
        assert!(voice(async { begin_text_turn("hello", None) })
            .await
            .is_none());
        let outer = ChatTurn::new("outer", None);
        let inner = outer
            .scope(async { begin_text_turn("inner", None).is_none() })
            .await;
        assert!(inner);
    }
}
