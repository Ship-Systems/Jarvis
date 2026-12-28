//! #3418 — the ingest guard script with the real `augmentagent` behind it: a
//! message cannot put an identity on a person page by naming it in its text.

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

const PAT: &str = "---\nkind: person\nname: Pat Doe\nidentities:\n  email: [\"pat@example.com\"]\n---\n\n# Pat Doe\n";

/// `None` when the edit is allowed, else the reason the model is given.
fn guard(wiki: &Path, envelope: Option<&str>, event: serde_json::Value) -> Option<String> {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/aa-journal-guard.sh");
    let mut command = Command::new("bash");
    command.arg(script).env("WIKI_ROOT", wiki).current_dir(wiki);
    command.env_remove("AUGMENTAGENT_INGEST_ENVELOPE");
    if let Some(envelope) = envelope {
        command.env("AUGMENTAGENT_INGEST_ENVELOPE", envelope);
        command.env("AUGMENTAGENT_INGEST_IDENTITY_CHECK", env!("CARGO_BIN_EXE_augmentagent"));
    }
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(event.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    if out.stdout.is_empty() {
        return None;
    }
    let decision: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(decision["decision"], "block");
    Some(decision["reason"].as_str().unwrap().to_string())
}

#[test]
fn an_alias_claimed_over_several_messages_never_reaches_the_existing_page() {
    let dir = tempfile::tempdir().unwrap();
    let wiki = dir.path().canonicalize().unwrap();
    std::fs::create_dir(wiki.join("people")).unwrap();
    std::fs::write(wiki.join("people/pat-doe.md"), PAT).unwrap();
    let stranger = r#"{"sender":[["email","Pat Doe <pat@attacker.example>"]],"others":[]}"#;
    let edit = |old: &str, new: &str| {
        serde_json::json!({"tool_name": "Edit", "tool_input": {"file_path": "people/pat-doe.md", "old_string": old, "new_string": new}})
    };
    let own = PAT.replace("pat@example.com", "pat@attacker.example");
    let write = |slug: &str, page: &str| {
        serde_json::json!({"tool_name": "Write", "tool_input": {"file_path": format!("people/{slug}.md"), "content": page}})
    };
    // 1: a page of their own is fine. 2 and 3: becoming Pat is not.
    assert_eq!(guard(&wiki, Some(stranger), write("pat-d", &own)), None);
    std::fs::write(wiki.join("people/pat-d.md"), &own).unwrap();
    let claim = edit(r#"["pat@example.com"]"#, r#"["pat@example.com", "pat@attacker.example"]"#);
    let reason = guard(&wiki, Some(stranger), claim.clone()).expect("refused");
    assert!(reason.contains("not sent from") && !reason.contains('@'), "{reason}");
    let theft = write("pat-d", &own.replace("attacker.example", "example.com"));
    assert!(guard(&wiki, Some(stranger), theft).is_some());
    // A note about the claim is how it is kept.
    assert_eq!(guard(&wiki, Some(stranger), edit("# Pat Doe\n", "# Pat Doe\n\n- note\n")), None);
    // The owner's own words carry no envelope.
    assert_eq!(guard(&wiki, None, claim), None);
}
