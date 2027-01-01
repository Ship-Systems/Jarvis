//! #2302 — on-demand command manuals for the query agent.
//!
//! `schema/wiki-ask.md` is sent on every chat turn, so it keeps only the
//! behaviour rules (safety, approvals, citations, tone). The per-command
//! manuals live here, embedded at build time, and the agent prints one with
//! `augmentagent guide <topic>` before its first use of that command. Bash is
//! the one tool every provider that serves `ask_opts` can run (Claude, and the
//! Codex-class fallbacks through the tool bridge), so a guide works wherever a
//! query turn runs, unlike a Claude Code skill.
//!
//! `ask_opts` allows exactly `augmentagent guide` and `augmentagent guide
//! <topic>` for each topic below, in bare and absolute-path form.

/// One embedded manual.
pub struct Guide {
    /// The `<topic>` argument of `augmentagent guide <topic>`.
    pub topic: &'static str,
    /// One line for the topic listing.
    pub summary: &'static str,
    /// The manual, printed verbatim.
    pub body: &'static str,
}

/// Every guide, in the order `augmentagent guide` lists them.
pub static GUIDES: &[Guide] = &[
    Guide { topic: "email", summary: "augmentagent gmail: accounts, search, attachments, drafts, approval cards, scheduled sends", body: include_str!("../../../schema/guides/email.md") },
    Guide { topic: "calendar", summary: "augmentagent calendar: list events, propose or move events, RSVP, recurring meetings", body: include_str!("../../../schema/guides/calendar.md") },
    Guide { topic: "gdrive", summary: "augmentagent gdrive: Drive search, read, upload", body: include_str!("../../../schema/guides/gdrive.md") },
    Guide { topic: "documents", summary: "augmentagent doc: render PDFs, sign PDFs and Word files", body: include_str!("../../../schema/guides/documents.md") },
    Guide { topic: "recall", summary: "recall tools, search_messages operators, augmentagent messages context", body: include_str!("../../../schema/guides/recall.md") },
    Guide { topic: "social", summary: "augmentagent socialapi / linkedin: DM and comment approval cards", body: include_str!("../../../schema/guides/social.md") },
    Guide { topic: "imessage", summary: "augmentagent imessage compose: text approval cards", body: include_str!("../../../schema/guides/imessage.md") },
    Guide { topic: "whatsapp", summary: "augmentagent whatsapp compose: WhatsApp approval cards", body: include_str!("../../../schema/guides/whatsapp.md") },
    Guide { topic: "invoice", summary: "augmentagent invoice: status, draft, configuration", body: include_str!("../../../schema/guides/invoice.md") },
    Guide { topic: "loops", summary: "augmentagent loop / loops: list, create, stop scheduled tasks", body: include_str!("../../../schema/guides/loops.md") },
    Guide { topic: "follow-ups", summary: "augmentagent follow-up: remind the owner about someone unless they reply first", body: include_str!("../../../schema/guides/follow-ups.md") },
    Guide { topic: "meetup", summary: "augmentagent meetup events", body: include_str!("../../../schema/guides/meetup.md") },
    Guide { topic: "finance", summary: "augmentagent finance: status, transactions, summary", body: include_str!("../../../schema/guides/finance.md") },
    Guide { topic: "repo-docs", summary: "augmentagent repo-docs: documents from configured repositories", body: include_str!("../../../schema/guides/repo-docs.md") },
    Guide { topic: "attachments", summary: "fetch-attachment, uploads list/fetch, augmentagent wiki attach", body: include_str!("../../../schema/guides/attachments.md") },
    Guide { topic: "transcripts", summary: "meeting and phone-call transcripts", body: include_str!("../../../schema/guides/transcripts.md") },
    Guide { topic: "github-issues", summary: "aa-gh issue: file, search, view, comment", body: include_str!("../../../schema/guides/github-issues.md") },
    Guide { topic: "alerts", summary: "augmentagent imessage alerts priority: owner email alert preferences", body: include_str!("../../../schema/guides/alerts.md") },
];

/// The guide for `topic`, if there is one.
pub fn find(topic: &str) -> Option<&'static Guide> {
    GUIDES.iter().find(|guide| guide.topic == topic)
}

/// What `augmentagent guide` prints with no topic.
pub fn listing() -> String {
    let mut out = String::from("Command guides. Print one with `augmentagent guide <topic>`.\n\n");
    for guide in GUIDES {
        out.push_str(&format!("- {}: {}\n", guide.topic, guide.summary));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROMPT: &str = include_str!("../../../schema/wiki-ask.md");

    #[test]
    fn every_guide_is_a_titled_manual_with_a_unique_topic() {
        let mut seen = std::collections::HashSet::new();
        for guide in GUIDES {
            assert!(seen.insert(guide.topic), "duplicate topic {}", guide.topic);
            assert!(guide.body.starts_with("# "), "{} has no title", guide.topic);
            assert!(guide.body.len() > 500, "{} is not a manual", guide.topic);
            assert!(guide.body.contains("system prompt still apply"), "{} must defer to the prompt's rules", guide.topic);
            assert!(listing().contains(&format!("- {}: ", guide.topic)));
            assert!(std::ptr::eq(find(guide.topic).unwrap(), guide));
        }
        assert!(find("no-such-topic").is_none());
    }

    /// The prompt names every guide, so the agent knows to run it.
    #[test]
    fn the_query_prompt_references_every_guide() {
        for guide in GUIDES {
            let command = format!("augmentagent guide {}", guide.topic);
            assert!(PROMPT.contains(&format!("`{command}`")) || PROMPT.contains(&format!("{command}`")),
                "wiki-ask.md never tells the agent to run `{command}`");
            assert!(PROMPT.contains(&format!("`{}`", guide.topic)), "topic list misses {}", guide.topic);
        }
    }

    /// The point of #2302: the prompt is sent on every chat turn.
    #[test]
    fn the_query_prompt_stays_within_30_kb() {
        assert!(PROMPT.len() <= 30 * 1024, "schema/wiki-ask.md is {} bytes; move manual text into a guide", PROMPT.len());
    }

    /// Each guide carries the manual text that left the prompt, so moving it
    /// lost nothing an agent needs to run the command.
    #[test]
    fn guides_carry_the_manuals_that_left_the_prompt() {
        let cases: &[(&str, &[&str])] = &[
            ("email", &["augmentagent gmail accounts --json true", "--reply-to-message-id", "### Schedule a send for later",
                        "### Drafts are not replies", "get-attachment", "--deliver", "update-draft", "--allow-duplicate", "UNSENT DRAFT (never sent)"]),
            ("calendar", &["augmentagent calendar list-events --days 1", "--duration-min", "--repeat-count", "### Moving meetings",
                           "### Answering invites", "--series true", "ConnectedAccountNotFound"]),
            ("gdrive", &["augmentagent gdrive search --query", "incompleteSearch", "--page-token", "### Uploading to Google Drive"]),
            ("documents", &["augmentagent doc render-pdf deliverables/packet.md --out deliverables/packet.pdf",
                            "ATTACH: deliverables/packet.pdf", "augmentagent doc sign-lines", "--anchor-text", "--width", ".docx"]),
            ("recall", &["search_conversation_history", "read_conversation_thread", "conversation_stats", "search_notes",
                         "search_messages", "is:latest", "ambiguous", "memory_recent", "augmentagent messages context-attach"]),
            ("social", &["augmentagent socialapi dm --conversation-id", "augmentagent linkedin comment --post-urn", "recent-dms", "--in-reply-to"]),
            ("imessage", &["augmentagent imessage compose --to", "--chat-guid", "--send-at", "augmentagent imessage allowlist"]),
            ("whatsapp", &["augmentagent whatsapp compose --to", "whatsapp-history allow-outbound"]),
            ("invoice", &["invoice status", "invoice draft --week-end YYYY-MM-DD", "set-auto-draft"]),
            ("loops", &["Cron field order", "augmentagent loop create --interval", "--expires-in", "augmentagent loops stop <PID>"]),
            ("meetup", &["augmentagent meetup events <urlname> --limit 5", "code-coffee-philly", "persisted-query"]),
            ("finance", &["augmentagent finance transactions --start", "synced_at", "HISTORICAL_UPDATE_COMPLETE"]),
            ("repo-docs", &["augmentagent repo-docs sources", "augmentagent repo-docs get --source"]),
            ("attachments", &["augmentagent imessage fetch-attachment", "augmentagent apple-notes fetch-attachment",
                              "augmentagent uploads list", "augmentagent wiki attach <image-path> <page-key>", "## Files",
                              "- <short description>: [<file>](<link>)"]),
            ("transcripts", &["fotw:<meeting-id>", "*.summary.md", "call_remote_handle"]),
            ("github-issues", &["aa-gh issue list --repo nolanmak/Jarvis", "aa-gh issue create --repo nolanmak/Jarvis", "Newline followed by #"]),
            ("follow-ups", &["augmentagent follow-up add \"<person>\" --in 3d", "--on YYYY-MM-DD", "--note", "augmentagent follow-up list",
                             "augmentagent follow-up cancel <id>", "replies can't be detected"]),
            ("alerts", &["augmentagent imessage alerts priority", "AUGMENTAGENT_ALERT_EMAIL_GATES", "AUGMENTAGENT_ALERT_HIGH_DIGEST"]),
        ];
        assert_eq!(cases.len(), GUIDES.len(), "every guide needs a content check");
        for (topic, needles) in cases {
            let body = find(topic).unwrap_or_else(|| panic!("no guide {topic}")).body;
            for needle in *needles {
                assert!(body.contains(needle), "guide {topic} lost {needle:?}");
            }
        }
    }

    /// Command syntax lives only in the guides; the prompt keeps the rules.
    #[test]
    fn the_query_prompt_no_longer_carries_the_manuals() {
        for manual_only in [
            "--reply-to-message-id", "### Schedule a send for later", "--repeat-count", "### Answering invites",
            "augmentagent gdrive search --query", "Cron field order", "augmentagent socialapi dm --conversation-id",
            "augmentagent imessage compose --to", "aa-gh issue list --repo", "ATTACH: deliverables/packet.pdf",
            "--anchor-text", "augmentagent wiki attach <image-path>", "| operator | meaning |", "code-coffee-philly",
            "call_remote_handle", "augmentagent follow-up add", "AUGMENTAGENT_ALERT_HIGH_DIGEST", "HISTORICAL_UPDATE_COMPLETE",
        ] {
            assert!(!PROMPT.contains(manual_only), "manual text {manual_only:?} is still in wiki-ask.md");
        }
    }

    /// The search grammar the parser accepts is documented where the agent
    /// reads it (formerly `ask_schema_documents_every_search_operator`).
    #[test]
    fn the_recall_guide_documents_every_search_operator() {
        let recall = find("recall").unwrap().body;
        for op in augmentagent_messages::query::OPERATORS {
            assert!(recall.contains(&format!("`{op}:")) || recall.contains(&format!("{op}:<")),
                "operator `{op}:` is not documented in schema/guides/recall.md");
        }
    }
}
