//! #404 — file durable facts after the reply, not before it.
//!
//! `schema/wiki-ask.md` asks for an end-of-turn durable-facts pass before
//! the reply, so the owner waits while the agent files (a p50 of 14 s on the
//! turns that file, about 38 % of the turn). With
//! `AUGMENTAGENT_DEFERRED_FILING=on`, a chat turn (#3406) is told to skip that
//! pass, its answer goes out at once, and a detached second call files the
//! exchange with the wiki file tools only. A failed or killed filing call
//! is logged. Discord starts filing only after all reply chunks are sent.
//! Other entry points run the usual filing pass during the answer.
use augmentagent_channel_core::reasoner::{ask_opts, ReasonerOpts};
use augmentagent_channel_core::{FallbackReasoner, Reasoner};
use std::path::Path;
use std::sync::Arc;

/// The per-turn rule that moves the pass out of the answering call. An edit
/// the owner asks for in the message itself is not that pass.
pub const TURN_RULES: &str = "<turn_rules>\nThis turn only: skip the end-of-turn durable-facts \
pass and do not mention filing in your reply. A separate pass files durable facts from this \
exchange right after your reply is sent. A wiki change the owner explicitly asks for in this \
message is not that pass: make it.\n</turn_rules>\n\n";

/// Defer filing only on chat turns whose transport confirms delivery.
pub fn active() -> bool {
    enabled(
        std::env::var("AUGMENTAGENT_DEFERRED_FILING")
            .ok()
            .as_deref(),
    ) && augmentagent_channel_core::chat_turn::current().is_some()
        && augmentagent_approval_discord::interaction::can_follow_up_after_reply()
}

pub fn enabled(value: Option<&str>) -> bool {
    value.map(str::trim) == Some("on")
}

/// The query preset cut down to the wiki file tools: no commands, web,
/// mail, memory or approval tools. The wiki scope guard stays.
pub fn opts(wiki_root: &Path, repo_root: &Path) -> ReasonerOpts {
    let mut opts = ask_opts(wiki_root.to_path_buf(), repo_root.to_path_buf());
    opts.allowed_tools
        .retain(|tool| matches!(tool.as_str(), "Read" | "Grep" | "Glob" | "Write" | "Edit"));
    opts
}

/// What the filing call is asked to do with the finished exchange.
pub fn prompt(current: &str, answer: &str) -> String {
    format!(
        "You are the durable-facts filing pass for a chat turn whose reply was already sent. \
Do exactly what \"The end-of-turn durable-facts pass\" in your instructions says for this \
exchange: persist any durable fact it surfaced, batching edits and skipping cosmetic index \
churn. Do not answer the owner, contact anyone or run commands. End with one line naming the \
pages you changed, or \"nothing to file\".\n\n<owner_message>\n{current}\n</owner_message>\n\n\
<your_reply>\n{answer}\n</your_reply>\n"
    )
}

/// Start the filing call on its own task. It holds no conversation queue,
/// native session or chat turn, so the owner's next message never waits on it.
pub fn spawn(
    reasoner: Arc<FallbackReasoner>,
    opts: ReasonerOpts,
    current: String,
    answer: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        match reasoner.call(&opts, &prompt(&current, &answer)).await {
            Ok(summary) => {
                let last = summary
                    .lines()
                    .last()
                    .unwrap_or_default()
                    .chars()
                    .take(200)
                    .collect::<String>();
                tracing::info!(summary = %last, "deferred durable-facts filing finished");
            }
            Err(error) => {
                tracing::warn!(%error, "deferred durable-facts filing failed; the reply was already sent")
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_one_word_and_off_by_default() {
        assert!(!enabled(None));
        assert!(!enabled(Some("yes")));
        assert!(enabled(Some(" on ")));
    }

    #[test]
    fn the_filing_call_gets_only_the_wiki_file_tools_and_keeps_the_scope_guard() {
        let dir = tempfile::tempdir().unwrap();
        let full = ask_opts(dir.path().into(), dir.path().into());
        let filing = opts(dir.path(), dir.path());
        assert_eq!(
            filing.allowed_tools,
            vec!["Read", "Grep", "Glob", "Write", "Edit"]
        );
        assert!(full.allowed_tools.len() > filing.allowed_tools.len());
        assert_eq!(
            filing.settings_json, full.settings_json,
            "the wiki scope guard stays"
        );
        assert_eq!(filing.system_prompt, full.system_prompt);
    }

    #[test]
    fn outside_a_chat_turn_nothing_is_deferred() {
        assert!(!active());
    }

    /// Live check against the real `claude` CLI: point DEFERRED_FILING_LIVE_WIKI
    /// at a scratch copy of the wiki (never the real one). The call must file
    /// the new fact into the wiki and run nothing else.
    #[tokio::test]
    #[ignore = "spends a real Claude call; run with a scratch wiki"]
    async fn live_filing_call_writes_the_fact_into_the_wiki() {
        let wiki = std::path::PathBuf::from(std::env::var("DEFERRED_FILING_LIVE_WIKI").unwrap());
        let reasoner = augmentagent_channel_core::build_reasoner();
        let marker = format!("Zephyrine-{}", std::process::id());
        let before = std::process::Command::new("grep")
            .args(["-rl", &marker])
            .arg(&wiki)
            .output()
            .unwrap();
        assert!(before.stdout.is_empty());
        spawn(
            reasoner,
            opts(&wiki, &std::env::current_dir().unwrap()),
            format!("fyi my cousin {marker} just moved to Lisbon and works as a ceramicist"),
            "Got it, thanks for the update.".into(),
        )
        .await
        .unwrap();
        let after = std::process::Command::new("grep")
            .args(["-rl", &marker])
            .arg(&wiki)
            .output()
            .unwrap();
        let files = String::from_utf8_lossy(&after.stdout);
        assert!(!files.trim().is_empty(), "the fact was not filed");
        println!("filed into: {files}");
    }

    #[test]
    fn the_filing_prompt_carries_the_exchange_and_forbids_replying() {
        let p = prompt("add that to my rules", "Done, noted.");
        assert!(p.contains("<owner_message>\nadd that to my rules\n</owner_message>"));
        assert!(p.contains("<your_reply>\nDone, noted.\n</your_reply>"));
        assert!(p.contains("Do not answer the owner"));
    }
}
