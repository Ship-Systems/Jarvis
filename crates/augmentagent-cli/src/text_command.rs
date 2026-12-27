//! `text <person>: <message>` on Discord (#1639): card an iMessage without a
//! model turn, through the same resolution and refusals as
//! `imessage compose --post`.

use crate::imessage_compose::{compose, post_card_now, ComposeConfig, ComposeOutcome};
use augmentagent_store::Store;

const WHICH_APP: &str = "Which app? Say `text Jane: …` for iMessage, or ask me in a sentence for email or Slack.";

/// (`text` or `compose`, person, message). The person is one short line before
/// the first colon; anything else is a sentence for the agent.
fn parse(input: &str) -> Option<(&'static str, &str, &str)> {
    let (word, rest) = input.trim().split_once(char::is_whitespace)?;
    let verb = match word.to_ascii_lowercase().as_str() {
        "text" | "imessage" => "text",
        "compose" => "compose",
        _ => return None,
    };
    let (person, message) = rest.split_once(':')?;
    let person = person.trim();
    let plausible = !person.is_empty()
        && person.chars().count() <= 60
        && !person.contains('\n')
        && person.split_whitespace().count() <= 5;
    plausible.then_some((verb, person, message.trim()))
}

pub(crate) async fn run(store: &Store, config: &ComposeConfig, input: &str) -> Option<String> {
    let (verb, person, message) = parse(input)?;
    if verb == "compose" {
        return Some(WHICH_APP.into());
    }
    if let Err(error) = crate::inbound_cmd::refuse_low_trust_links(store, message) {
        return Some(format!("Not carded: {error}."));
    }
    Some(match compose(store, config, person, message, false) {
        ComposeOutcome::Card { action_id, recipient, superseded, .. } => {
            let reference = &action_id[..8.min(action_id.len())];
            let replaced = if superseded.is_empty() { "" } else { " It replaces the earlier one." };
            let place = if post_card_now(store, &action_id).await.is_ok() {
                "The card is up"
            } else {
                // As `imessage compose` does: hand it to the ordinary queue.
                let _ = store.with_conn(|c| {
                    c.execute("UPDATE actions SET nudgeCount=0 WHERE id=?1 AND status='pending'", [&action_id])
                });
                "The card is queued"
            };
            format!("{place}: iMessage to {} (ref {reference}). Nothing is sent until you approve it.{replaced}", recipient.label())
        }
        ComposeOutcome::Ambiguous { query, candidates } => {
            format!("“{query}” matches more than one person; nothing was carded. Use one of: {}", candidates.join("; "))
        }
        ComposeOutcome::Unknown { reason, .. } => format!("Not carded: {reason}. If that was not a text, ask me in a sentence."),
        ComposeOutcome::Preview { .. } => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_person_and_a_message_is_a_command() {
        assert_eq!(parse("text Jane Doe: on my way: 5 min"), Some(("text", "Jane Doe", "on my way: 5 min")));
        assert_eq!(parse(" iMessage +15555550100: hi"), Some(("text", "+15555550100", "hi")));
        assert_eq!(parse("compose Jane: hi"), Some(("compose", "Jane", "hi")));
        for sentence in [
            "text", "text Jane", "text Jane on my way", "sms Jane: hi", "texting Jane: hi", "text : hi",
            "text me the summary of what happened in the meeting today: all of it", "text\nJane\nSmith: hi", "what did Jane say: anything?",
        ] {
            assert_eq!(parse(sentence), None, "{sentence}");
        }
    }

    fn bundle(titles: &[(&str, &str)]) -> (tempfile::TempDir, Store, ComposeConfig) {
        let dir = tempfile::tempdir().unwrap();
        let conversations = dir.path().join("bundle/conversations");
        std::fs::create_dir_all(&conversations).unwrap();
        let index: serde_json::Map<String, serde_json::Value> = titles
            .iter()
            .map(|(handle, title)| {
                (handle.to_string(), serde_json::json!({"identifier":handle,"dir":handle.trim_start_matches('+'),
                    "title":title,"participants":[handle],"service":"iMessage"}))
            })
            .collect();
        std::fs::write(conversations.join("index.json"), serde_json::to_vec(&index).unwrap()).unwrap();
        let people = dir.path().join("wiki/people");
        std::fs::create_dir_all(&people).unwrap();
        for (handle, name) in titles {
            let slug = name.to_lowercase().replace(' ', "-");
            let page = format!("---\nkind: person\nname: {name}\nidentities:\n  phone: ['{handle}']\n---\n# {name}\n");
            std::fs::write(people.join(format!("{slug}.md")), page).unwrap();
        }
        let store = Store::open(dir.path().join("test.db")).unwrap();
        for (handle, _) in titles {
            store.allow_imessage_outbound(handle).unwrap();
        }
        let config = ComposeConfig { bundle_dir: Some(dir.path().join("bundle")), send_enabled: true, wiki_root: Some(dir.path().join("wiki")), ..Default::default() };
        (dir, store, config)
    }

    fn pending(store: &Store) -> i64 {
        store.with_conn(|c| c.query_row("SELECT COUNT(*) FROM actions WHERE status='pending'", [], |r| r.get(0))).unwrap()
    }

    #[tokio::test]
    async fn a_number_cards_one_message_and_an_ambiguous_name_cards_nothing() {
        let (_dir, store, config) = bundle(&[("+15555550100", "Jane Doe"), ("+15555550101", "Jane Roe")]);
        let reply = run(&store, &config, "text Jane: hi").await.unwrap();
        assert!(reply.contains("more than one person"), "{reply}");
        assert_eq!(run(&store, &config, "compose Jane: hi").await.unwrap(), WHICH_APP);
        assert_eq!(run(&store, &config, "text me when Jane replies").await, None);
        assert_eq!(pending(&store), 0);
        let reply = run(&store, &config, "text +15555550100: on my way").await.unwrap();
        assert!(reply.contains("(ref ") && reply.contains("until you approve"), "{reply}");
        assert_eq!(pending(&store), 1);
    }
}
