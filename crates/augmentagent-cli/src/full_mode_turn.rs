//! An owner full-mode turn (#3491, spec `docs/specs/owner-full-mode.md` D3,
//! D7). The Discord handler and the dashboard turn runner decide a turn is
//! full mode and set the marker; this module builds it. Unlike `answer`, it
//! attaches no per-surface tools: the owner's own Claude settings, skills and
//! MCP servers load in the CLI, and the host is the boundary (spec D1).
use augmentagent_channel_core::providers::ProviderKind;
use augmentagent_channel_core::Reasoner as _;

impl crate::WikiQuerier {
    /// Whether this conversation may run in full mode. Full mode is
    /// Claude-only; a conversation that selected another provider keeps the
    /// normal preset on that provider.
    pub(crate) fn full_mode_provider_ok(
        &self,
        ctx: &augmentagent_approval_discord::AuditCtx,
    ) -> anyhow::Result<bool> {
        let selected = match augmentagent_channel_core::native_session::CURRENT
            .try_with(|session| session.provider())
        {
            Ok(provider) => Some(provider),
            Err(_) => match augmentagent_channel_core::model_selection::conversation_selection() {
                Some(selected) => selected,
                None => augmentagent_channel_core::model_selection::SelectionStore::new(
                    augmentagent_channel_core::model_selection::config_path(),
                )
                .selected(
                    ctx.channel_id
                        .as_ref()
                        .map(|channel| channel.get().to_string())
                        .as_deref(),
                )?,
            },
        };
        Ok(matches!(selected, None | Some(ProviderKind::Claude)))
    }

    /// Answer one full-mode turn. `question` already holds the history the
    /// surface collected and the current message.
    pub(crate) async fn answer_full(
        &self,
        ctx: &augmentagent_approval_discord::AuditCtx,
        question: &str,
    ) -> anyhow::Result<String> {
        let question =
            crate::approval_context::inject(self.conversation_store.as_deref(), true, question)?;
        let mut opts = augmentagent_channel_core::reasoner::owner_full_opts(
            self.wiki_root.clone(),
            self.repo_root.clone(),
        );
        if let Some(store) = self.conversation_store.as_ref() {
            let db = store.db_path();
            let db = if db.is_absolute() {
                db.to_path_buf()
            } else {
                std::env::current_dir()?.join(db)
            };
            opts.env.retain(|(name, _)| name != "AUGMENTAGENT_DB");
            opts.env
                .push(("AUGMENTAGENT_DB".into(), db.display().to_string()));
        }
        // #1288 — per-turn environment from the surface running this turn.
        opts.env
            .extend(augmentagent_channel_core::surface_turn::turn_env());
        // The audit id stays per turn; the Claude session (resume) comes from
        // the surface's native-session binding, not from this id.
        opts.session_id = Some(ctx.session_id.clone());
        let prompt = crate::owner_prompt(&self.wiki_root, &question);
        // Claude only: an exact pin, with no provider chain behind it.
        let answer = augmentagent_channel_core::model_selection::SELECTED_PROFILE
            .scope(
                Some(ProviderKind::Claude),
                self.reasoner.call_transcript(&opts, &prompt),
            )
            .await;
        crate::sweep_imessage_attachments(&opts.env);
        answer
    }
}
