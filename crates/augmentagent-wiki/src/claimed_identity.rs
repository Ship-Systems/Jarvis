//! #3418 — an identity on a person page needs evidence outside the message.
//!
//! Anyone can write "I'm also pat@example.com" or sign with someone's number.
//! If ingest files that under `identities:`, the sender inherits that person's
//! history and trust. So while ingest handles a message, it may add to a person
//! page only an identity the message was really sent from, and only to a new
//! page or to the page that already is that sender. Merging two pages, which
//! moves identities too, is left to the owner (`augmentagent person merge`).
//!
//! `scripts/aa-journal-guard.sh` asks this before every Write or Edit under
//! `people/`. The owner's own words (journal, voice memos, notes) are not
//! limited: ingest passes no [`Envelope`] for them.
//!
//! Limits: values that [`normalize_identity`] does not recognise (a short code,
//! a Discord username) are not checked; nothing resolves a sender by them. A
//! display name is not evidence, so a page that lists no identity gets its
//! first one from the owner or a contact import, not from a message.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::identity::page_facts;
use crate::normalize::{normalize_identity, IdentityKey};

/// Who a message came from and who else it was addressed to, as `(platform,
/// id)` pairs taken from its transport and never from its text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    /// One party. Several pairs are several ids of that same party.
    pub sender: Vec<(String, String)>,
    /// Other participants, each a party of its own.
    pub others: Vec<(String, String)>,
}

/// Why an edit is refused. Names platforms, never values: this is logged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClaimedIdentity {
    #[error(
        "This edit adds an identity ({}) that the message was not sent from, or adds the sender to \
         another person's page. Leave `identities:` as it is and keep the claim as a note on the \
         sender's own page, marked unverified.", .0.join(", ")
    )]
    Unproven(Vec<&'static str>),
    #[error("A message cannot merge two person pages. Leave both pages; the owner merges them.")]
    Merge,
}

/// Whether ingest of a message with `envelope` may turn `before` (`None`: a
/// new page) into `after`.
pub fn check(before: Option<&str>, after: &str, envelope: &Envelope) -> Result<(), ClaimedIdentity> {
    // Unparseable text resolves nobody and is undone after the turn. When it is
    // `before`, every identity counts as added, so that breaking a page and
    // then repairing it with one more identity does not get past this.
    let Ok(new) = page_facts(after) else { return Ok(()) };
    let old = before.and_then(|text| page_facts(text).ok());
    if new.redirects && !old.as_ref().is_some_and(|page| page.redirects) {
        return Err(ClaimedIdentity::Merge);
    }
    let had = old.map(|page| page.keys).unwrap_or_default();
    let added: Vec<&IdentityKey> = new.keys.iter().filter(|key| !had.contains(key)).collect();
    if added.is_empty() {
        return Ok(());
    }
    let sender = keys(&envelope.sender);
    let from_sender = added.iter().all(|key| sender.contains(key));
    let proven = match before {
        None => from_sender || matches!(added[..], [one] if keys(&envelope.others).contains(one)),
        Some(_) => from_sender && had.iter().any(|key| sender.contains(key)),
    };
    if proven {
        return Ok(());
    }
    let mut kinds: Vec<&'static str> = added.iter().map(|key| key.kind).collect();
    kinds.dedup();
    Err(ClaimedIdentity::Unproven(kinds))
}

fn keys(pairs: &[(String, String)]) -> Vec<IdentityKey> {
    pairs.iter().filter_map(|(kind, id)| normalize_identity(kind, id)).collect()
}

/// The answer to one Claude `PreToolUse` event for a Write or Edit of `page`:
/// `None` allows it. Fails when the event is not one of those, so the caller
/// refuses what it cannot judge.
pub fn check_tool_event(event: &str, page: &Path, envelope: &Envelope) -> anyhow::Result<Option<ClaimedIdentity>> {
    #[derive(Deserialize)]
    struct Event {
        tool_name: String,
        tool_input: Input,
    }
    #[derive(Deserialize)]
    struct Input {
        content: Option<String>,
        old_string: Option<String>,
        new_string: Option<String>,
        #[serde(default)]
        replace_all: bool,
    }
    let Event { tool_name, tool_input: input } = serde_json::from_str(event)?;
    let before = match std::fs::read_to_string(page) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let after = match (tool_name.as_str(), input.content, input.old_string, input.new_string) {
        ("Write", Some(content), _, _) => content,
        ("Edit", _, Some(old), Some(new)) => match before.as_deref() {
            // An empty `old_string` creates the file.
            None => new,
            Some(text) if input.replace_all => text.replace(&old, &new),
            Some(text) => text.replacen(&old, &new, 1),
        },
        _ => anyhow::bail!("not a Write or Edit of a page"),
    };
    Ok(check(before.as_deref(), &after, envelope).err())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAT: &str = "---\nkind: person\nname: Pat Doe\nidentities:\n  email: [pat@example.com]\n---\n\n# Pat Doe\n";

    fn from(id: &str) -> Envelope {
        Envelope { sender: vec![("email".into(), id.into())], others: Vec::new() }
    }

    fn page(identities: &str) -> String {
        format!("---\nkind: person\nname: Sam Roe\nidentities:\n{identities}---\n\n# Sam Roe\n")
    }

    /// The attack in #3418: a stranger says in the body that they are Pat.
    #[test]
    fn a_sender_who_claims_to_be_someone_never_joins_that_page() {
        let stranger = from("Pat Doe <pat@attacker.example>");
        let joined = PAT.replace("[pat@example.com]", "[pat@example.com, pat@attacker.example]");
        assert_eq!(check(Some(PAT), &joined, &stranger), Err(ClaimedIdentity::Unproven(vec!["email"])));
        // The same through a merge, in either direction.
        let stub = page("  email: [pat@attacker.example]\n");
        let redirect = stub.replace("kind: person\n", "kind: person\nredirect: pat-doe\n");
        assert_eq!(check(Some(&stub), &redirect, &stranger), Err(ClaimedIdentity::Merge));
        assert_eq!(check(None, &redirect, &stranger), Err(ClaimedIdentity::Merge));
        // Or by breaking Pat's page first and repairing it with the address.
        let broken = PAT.replace("name: Pat Doe\n", "name: Pat Doe\n- x\n");
        assert_eq!(check(Some(PAT), &broken, &stranger), Ok(()));
        assert!(check(Some(&broken), &joined, &stranger).is_err());
    }

    #[test]
    fn an_identity_named_in_the_text_is_refused_on_the_senders_own_page() {
        let pat = from("pat@example.com");
        for claim in ["  phone: ['+12155550123']\n", "  instagram: pat_ig\n", "  linkedin: pat-doe\n"] {
            let after = PAT.replace("---\n\n#", &format!("{claim}---\n\n#"));
            assert!(check(Some(PAT), &after, &pat).is_err(), "{claim}");
            assert!(check(None, &after, &pat).is_err(), "new page: {claim}");
        }
    }

    #[test]
    fn the_address_a_message_came_from_is_accepted() {
        assert_eq!(check(None, PAT, &from("Pat Doe <Pat@Example.com>")), Ok(()));
        // Two spellings of one WhatsApp number.
        let whatsapp = Envelope {
            sender: vec![("whatsapp".into(), "12155550123@s.whatsapp.net".into())], // pii-ok synthetic
            others: Vec::new(),
        };
        let both = page("  whatsapp: ['12155550123@s.whatsapp.net']\n  phone: ['+12155550123']\n"); // pii-ok synthetic
        assert_eq!(check(None, &both, &whatsapp), Ok(()));
        // The sender's second id, on a page that already is the sender.
        let mut two = from("pat@example.com");
        two.sender.push(("slack".into(), "U00000001".into()));
        let after = PAT.replace("---\n\n#", "  slack: U00000001\n---\n\n#");
        assert_eq!(check(Some(PAT), &after, &two), Ok(()));
    }

    #[test]
    fn another_participant_can_get_a_page_but_not_join_one() {
        let mut envelope = from("pat@example.com");
        envelope.others = vec![("email".into(), "sam@example.org".into()), ("email".into(), "lee@example.org".into())];
        assert_eq!(check(None, &page("  email: [sam@example.org]\n"), &envelope), Ok(()));
        assert!(check(None, &page("  email: [sam@example.org, lee@example.org]\n"), &envelope).is_err());
        let joined = PAT.replace("[pat@example.com]", "[pat@example.com, sam@example.org]");
        assert!(check(Some(PAT), &joined, &envelope).is_err());
    }

    #[test]
    fn edits_that_add_no_identity_are_accepted() {
        let nobody = Envelope::default();
        assert_eq!(check(Some(PAT), &format!("{PAT}\n- Says they also use p@example.net (unverified)\n"), &nobody), Ok(()));
        assert_eq!(check(None, "---\nkind: person\nname: Lee Poe\n---\n# Lee Poe\n", &nobody), Ok(()));
        let redirect = PAT.replace("kind: person\n", "kind: person\nredirect: x\n");
        assert_eq!(check(Some(&redirect), &format!("{redirect}\nnote\n"), &nobody), Ok(()));
    }

    /// Documented limits.
    #[test]
    fn a_name_is_no_evidence_and_unrecognised_values_are_not_checked() {
        let pat = from("Pat Doe <pat@example.com>");
        let bare = "---\nkind: person\nname: Pat Doe\n---\n# Pat Doe\n";
        assert!(check(Some(bare), PAT, &pat).is_err());
        let username = PAT.replace("---\n\n#", "  discord: pat.doe\n---\n\n#");
        assert_eq!(check(Some(PAT), &username, &pat), Ok(()));
    }

    #[test]
    fn a_tool_event_is_judged_by_the_page_it_would_leave() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pat-doe.md");
        let judge = |event: serde_json::Value| check_tool_event(&event.to_string(), &path, &from("pat@example.com"));
        let write = |content: &str| serde_json::json!({"tool_name": "Write", "tool_input": {"file_path": "x", "content": content}});
        assert_eq!(judge(write(PAT)).unwrap(), None);
        std::fs::write(&path, PAT).unwrap();
        let edit = |old: &str, new: &str, all: bool| {
            serde_json::json!({"tool_name": "Edit", "tool_input": {"file_path": "x", "old_string": old, "new_string": new, "replace_all": all}})
        };
        assert_eq!(judge(edit("# Pat Doe\n", "# Pat Doe\n\nMet in May.\n", false)).unwrap(), None);
        for all in [false, true] {
            assert!(judge(edit("[pat@example.com]", "[pat@example.com, p2@example.com]", all)).unwrap().is_some());
        }
        assert!(judge(write(&PAT.replace("pat@", "p2@"))).unwrap().is_some());
        // What cannot be judged is an error, which the guard turns into a refusal.
        assert!(judge(serde_json::json!({"tool_name": "NotebookEdit", "tool_input": {}})).is_err());
        assert!(judge(serde_json::json!({"tool_name": "Edit", "tool_input": {"old_string": "x"}})).is_err());
    }
}
