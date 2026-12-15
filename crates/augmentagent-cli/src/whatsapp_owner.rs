use augmentagent_store::SurfaceConversationRef;

const JOURNAL_DONE_REFUSAL: &str =
    "Composing a journal entry from WhatsApp needs stored WhatsApp history, which this connection does not keep yet. Use !journal <text>.";

pub(crate) fn whatsapp_loop_ref(conversation: &SurfaceConversationRef) -> String {
    format!(
        "whatsapp:{}",
        serde_json::to_string(conversation).expect("a conversation ref serializes")
    )
}

pub(crate) fn parse_whatsapp_loop_ref(channel_ref: &str) -> Option<SurfaceConversationRef> {
    let conversation: SurfaceConversationRef =
        serde_json::from_str(channel_ref.strip_prefix("whatsapp:")?).ok()?;
    (conversation.account().platform().as_str() == "whatsapp").then_some(conversation)
}

fn journal_done_reply() -> String {
    JOURNAL_DONE_REFUSAL.into()
}

fn selected_model(key: &str) -> Result<Option<String>, String> {
    augmentagent_channel_core::model_selection::SelectionStore::new(
        augmentagent_channel_core::model_selection::config_path(),
    )
    .describe(key)
    .map(|(model, source)| {
        (source == "conversation").then(|| model.map(|kind| kind.name().to_string())).flatten()
    })
    .map_err(|error| error.to_string())
}

fn whatsapp_context() -> Option<(SurfaceConversationRef, String)> {
    let turn = augmentagent_phone::context::current()?;
    let conversation = turn.origin.conversation;
    (conversation.account().platform().as_str() == "whatsapp")
        .then(|| (conversation, turn.origin.owner.sender_id().to_string()))
}

/// WhatsApp `loop …`: loops are owned by `whatsapp|<sender>` and deliver back
/// to this conversation. Reminder loops are closed with `loop ack <id>` or
/// `loop dismiss <id>`, the commands the WhatsApp reminder text names.
async fn loop_command(
    store: Option<&augmentagent_store::Store>,
    parser: Option<&dyn augmentagent_approval_discord::LoopCommandParser>,
    conversation: &SurfaceConversationRef,
    sender: &str,
    text: &str,
    model: Option<&str>,
) -> String {
    let owner = format!("whatsapp|{sender}");
    let rest = text.trim().strip_prefix("loop").unwrap_or(text).trim();
    let (sub, id) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let sub = sub.to_ascii_lowercase();
    if matches!(sub.as_str(), "ack" | "acknowledge" | "dismiss") {
        let Some(store) = store else {
            return "loop registry unavailable (store not wired)".into();
        };
        let id = id.trim();
        if id.is_empty() || id.contains(char::is_whitespace) {
            return format!("usage: `loop {sub} <id>` (get ids from `loop list`)");
        }
        return close_reminder(store, &owner, id, sub == "dismiss");
    }
    augmentagent_approval_discord::handle_loop_command_on(
        store,
        parser,
        "whatsapp",
        &owner,
        &whatsapp_loop_ref(conversation),
        text,
        model,
    )
    .await
}

fn close_reminder(store: &augmentagent_store::Store, owner: &str, id: &str, dismiss: bool) -> String {
    let row = match store.list_user_loops(owner) {
        Ok(loops) => loops.into_iter().find(|row| row.id == id),
        Err(e) => return format!("⚠️ failed to read loops: {e}"),
    };
    let Some(row) = row else {
        return format!("No loop `{id}` of yours.");
    };
    let Some(cycle) = row.nag_cycle_ms else {
        return format!("Loop `{id}` has no open reminder.");
    };
    match store.acknowledge_nag_cycle(id, cycle) {
        Ok(0) => "Already handled.".into(),
        Ok(_) if dismiss => "💤 dismissed — I'll remind you next cycle.".into(),
        Ok(_) => "✅ acknowledged — done for now.".into(),
        Err(e) => format!("⚠️ failed to close the reminder: {e}"),
    }
}

/// Handles owner controls whose identity is the authenticated WhatsApp phone turn.
pub(crate) async fn owner_command(
    query: &crate::WikiQuerier,
    ctx: &augmentagent_approval_discord::AuditCtx,
    text: &str,
) -> Option<String> {
    use augmentagent_approval_discord::{JournalCmd, QueryHandler};

    let (conversation, sender) = whatsapp_context()?;
    if !ctx.owner_authorized {
        return Some("Only the configured owner can use these controls.".into());
    }

    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    let key = conversation.storage_key();
    if lower == "model" || lower.starts_with("model ") {
        let store = query.conversation_store.as_deref();
        if let Some(store) = store {
            match store.surface_conversation(&conversation) {
                Ok(Some(binding)) => {
                    if let Some(reply) =
                        crate::native_model_switch_refusal(&binding.provider, &binding.native_session_id, text)
                    {
                        return Some(reply);
                    }
                }
                Ok(None) => {}
                Err(_) => return Some("Model selection unavailable: conversation storage failed".into()),
            }
        }
        use augmentagent_channel_core::model_selection::{config_path, run_command, SelectionStore};
        let selections = SelectionStore::new(config_path());
        return run_command(&selections, &key, text, |profile| {
            crate::model_profile_ready(&query.reasoner, profile)
        });
    }
    if lower == "status" {
        let model = selected_model(&key);
        let loops = query
            .conversation_store
            .as_deref()
            .map(|store| store.list_user_loops(&format!("whatsapp|{sender}")))
            .transpose()
            .map(|rows| rows.map_or(0, |rows| rows.len()))
            .unwrap_or(0);
        return Some(format!(
            "This conversation\nModel: {}\nLoops: {loops}",
            model.ok().flatten().unwrap_or_else(|| "default".into())
        ));
    }
    if lower == "loop" || lower.starts_with("loop ") {
        let parser = crate::LoopReasonerParser {
            reasoner: query.reasoner.clone(),
        };
        let model = match selected_model(&key) {
            Ok(model) => model,
            Err(error) => return Some(format!("Model selection unavailable: {error}")),
        };
        return Some(
            loop_command(
                query.conversation_store.as_deref(),
                Some(&parser),
                &conversation,
                &sender,
                text,
                model.as_deref(),
            )
            .await,
        );
    }
    if lower == "!loops"
        || lower.starts_with("!loops ")
        || lower == "!processes"
        || lower.starts_with("!processes ")
    {
        return Some(
            augmentagent_approval_discord::handle_process_command(
                &text.replacen("!processes", "!loops", 1),
                true,
            )
            .await,
        );
    }
    if let Some(command) = augmentagent_approval_discord::parse_journal_command(text) {
        if matches!(command, JournalCmd::Usage) {
            return Some(augmentagent_approval_discord::JOURNAL_USAGE.into());
        }
        if matches!(command, JournalCmd::Done { .. }) {
            return Some(journal_done_reply());
        }
        let Some(ops) =
            crate::journal_ops_for_wiki(Some(query.wiki_root.clone()), &query.reasoner).await
        else {
            return Some(augmentagent_approval_discord::JOURNAL_NOT_CONFIGURED.into());
        };
        return Some(match command {
            JournalCmd::Text(body) => ops.save_text(None, &body).await.unwrap_or_else(|error| error),
            JournalCmd::Usage | JournalCmd::Done { .. } => unreachable!(),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_channel_core::model_selection::{run_command, SelectionStore};
    use augmentagent_store::{Store, SurfaceAccountRef, SurfacePlatform};

    fn conversation() -> SurfaceConversationRef {
        SurfaceConversationRef::new(
            SurfaceAccountRef::new(SurfacePlatform::new("whatsapp").unwrap(), "device:123").unwrap(),
            "owner:456",
            None,
        )
        .unwrap()
    }

    #[test]
    fn model_set_is_keyed_to_the_whatsapp_conversation_not_channel_zero() {
        let directory = tempfile::tempdir().unwrap();
        let selections = SelectionStore::new(directory.path().join("selection.json"));
        let key = conversation().storage_key();
        run_command(&selections, &key, "model set codex", |_| Ok(())).unwrap();
        assert_eq!(selections.selected(Some(&key)).unwrap().map(|kind| kind.name()), Some("codex"));
        assert_eq!(selections.selected(Some("0")).unwrap(), None);
        run_command(&selections, &key, "model reset", |_| Ok(())).unwrap();
        assert_eq!(selections.selected(Some(&key)).unwrap(), None);
        assert_eq!(selections.selected(Some("0")).unwrap(), None);
    }

    struct FixedParser;

    #[async_trait::async_trait]
    impl augmentagent_approval_discord::LoopCommandParser for FixedParser {
        async fn parse(
            &self,
            raw: &str,
            _model_profile: Option<&str>,
        ) -> Result<augmentagent_approval_discord::ParsedLoop, String> {
            Ok(augmentagent_approval_discord::ParsedLoop {
                interval_secs: 3600,
                prompt: raw.to_string(),
                duration_secs: None,
                cron_expr: None,
                tz: None,
                nag_until_ack: true,
            })
        }
    }

    #[tokio::test]
    async fn loop_command_creates_a_whatsapp_owned_loop_that_routes_back_here() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("data.db")).unwrap();
        let conversation = conversation();
        let reply = loop_command(
            Some(&store),
            Some(&FixedParser),
            &conversation,
            "owner:456",
            "loop every 1h check inbox",
            None,
        )
        .await;
        assert!(reply.contains("created"), "{reply}");
        let rows = store.list_user_loops("whatsapp|owner:456").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].channel, "whatsapp");
        assert_eq!(parse_whatsapp_loop_ref(&rows[0].channel_ref), Some(conversation));
    }

    #[tokio::test]
    async fn loop_ack_and_dismiss_close_the_open_reminder() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("data.db")).unwrap();
        let conversation = conversation();
        let owner = "whatsapp|owner:456";
        let id = store
            .create_user_loop_with_model(
                owner,
                "whatsapp",
                &whatsapp_loop_ref(&conversation),
                3600,
                "check inbox",
                None,
                None,
                None,
                None,
                true,
            )
            .unwrap();
        let run = |text: String| {
            let store = &store;
            let conversation = &conversation;
            async move { loop_command(Some(store), None, conversation, "owner:456", &text, None).await }
        };
        assert!(run(format!("loop ack {id}")).await.contains("no open reminder"));
        assert!(store.open_nag_cycle(&id, 1_000).unwrap());
        assert!(run(format!("loop dismiss {id}")).await.contains("dismissed"));
        assert!(run(format!("loop ack {id}")).await.contains("no open reminder"));
        assert!(store.open_nag_cycle(&id, 2_000).unwrap());
        assert!(run(format!("loop acknowledge {id}")).await.contains("acknowledged"));
        assert!(run("loop ack someone-elses-loop".into()).await.contains("No loop"));
    }

    #[test]
    fn journal_done_without_whatsapp_history_names_the_blocker() {
        assert_eq!(
            journal_done_reply(),
            "Composing a journal entry from WhatsApp needs stored WhatsApp history, which this connection does not keep yet. Use !journal <text>."
        );
    }
}
