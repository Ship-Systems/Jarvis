//! Read-only lookups shared by every preset that may look things up but must
//! never change anything (#3491, spec D5a): the yolo preset and reply drafting.
//!
//! One list, two scopes. `Yolo` is every listed command. `Common` leaves out
//! the entries the list marks `yolo_only` (the owner's finance), because a
//! reply to a stranger never needs the owner's balances. Keeping both scopes
//! on one list means the presets cannot drift apart.
use std::path::Path;

/// The one list of integration commands, shared with the bridge test that
/// proves each is read-only (`scripts/tests/yolo_readonly_commands_test.py`).
const READONLY_COMMANDS: &str = include_str!("yolo_readonly_commands.json");

/// Read-only memory tools, the same seven `ask_opts` grants.
pub const MEMORY_TOOLS: [&str; 7] = [
    "mcp__memory__search_conversation_history",
    "mcp__memory__read_conversation_thread",
    "mcp__memory__search_messages",
    "mcp__memory__conversation_stats",
    "mcp__memory__search_notes",
    "mcp__memory__memory_search",
    "mcp__memory__memory_recent",
];

/// Which part of the list a preset may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupScope {
    /// Everything on the list. Only the yolo preset.
    Yolo,
    /// Everything except the `yolo_only` entries.
    Common,
}

/// `(program, command patterns)` for the given scope, in list order.
pub fn readonly_commands(scope: LookupScope) -> Vec<(String, Vec<String>)> {
    let parsed: serde_json::Value =
        serde_json::from_str(READONLY_COMMANDS).expect("fixture is valid JSON");
    let strings = |value: &serde_json::Value| -> Vec<String> {
        value
            .as_array()
            .expect("fixture lists strings")
            .iter()
            .map(|entry| entry.as_str().expect("entry is a string").to_string())
            .collect()
    };
    // `yolo_only` names `augmentagent` commands only.
    let yolo_only = strings(&parsed["yolo_only"]);
    ["augmentagent", "aa-gh"]
        .into_iter()
        .map(|program| {
            let commands = strings(&parsed[program])
                .into_iter()
                .filter(|command| {
                    scope == LookupScope::Yolo
                        || program != "augmentagent"
                        || !yolo_only.contains(command)
                })
                .collect();
            (program.to_string(), commands)
        })
        .collect()
}

/// `Bash(...)` permission entries for the scope's commands, in the bare and
/// absolute-binary forms `ask_opts` uses.
pub fn command_tools(repo_root: &Path, scope: LookupScope) -> Vec<String> {
    let binary = repo_root.join("target/release/augmentagent");
    let aa_gh = repo_root.join("scripts/aa-gh");
    let mut tools = Vec::new();
    for (program, commands) in readonly_commands(scope) {
        let absolute = if program == "augmentagent" {
            &binary
        } else {
            &aa_gh
        };
        for command in commands {
            tools.push(format!("Bash({program} {command})"));
            tools.push(format!("Bash({} {command})", absolute.display()));
        }
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patterns(scope: LookupScope) -> Vec<String> {
        readonly_commands(scope)
            .into_iter()
            .flat_map(|(program, commands)| {
                commands
                    .into_iter()
                    .map(move |command| format!("{program} {command}"))
            })
            .collect()
    }

    #[test]
    fn the_yolo_scope_is_every_listed_command_in_both_forms() {
        let repo = Path::new("/repo");
        // 18 augmentagent commands and 2 aa-gh commands, each in two forms:
        // exactly what the yolo preset granted before the list was shared.
        assert_eq!(patterns(LookupScope::Yolo).len(), 20);
        assert_eq!(command_tools(repo, LookupScope::Yolo).len(), 40);
        assert!(command_tools(repo, LookupScope::Yolo)
            .contains(&"Bash(augmentagent finance summary *)".to_string()));
        assert!(command_tools(repo, LookupScope::Yolo)
            .contains(&"Bash(/repo/target/release/augmentagent gmail search *)".to_string()));
        assert!(command_tools(repo, LookupScope::Yolo)
            .contains(&"Bash(/repo/scripts/aa-gh issue view *)".to_string()));
    }

    #[test]
    fn the_common_scope_has_no_finance_entry() {
        let common = patterns(LookupScope::Common);
        assert!(!common.is_empty());
        assert!(
            !common.iter().any(|pattern| pattern.contains("finance")),
            "{common:?}"
        );
        assert!(!command_tools(Path::new("/repo"), LookupScope::Common)
            .iter()
            .any(|tool| tool.contains("finance")));
    }

    #[test]
    fn common_is_yolo_minus_exactly_the_yolo_only_entries() {
        let yolo = patterns(LookupScope::Yolo);
        let common = patterns(LookupScope::Common);
        let removed: Vec<_> = yolo.iter().filter(|p| !common.contains(p)).collect();
        assert_eq!(removed.len(), 6, "the six finance patterns: {removed:?}");
        assert!(removed
            .iter()
            .all(|p| p.starts_with("augmentagent finance ")));
        assert!(
            common.iter().all(|p| yolo.contains(p)),
            "common adds nothing"
        );
    }

    #[test]
    fn every_yolo_only_entry_names_a_listed_command() {
        let parsed: serde_json::Value = serde_json::from_str(READONLY_COMMANDS).unwrap();
        let listed: Vec<&str> = parsed["augmentagent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let only = parsed["yolo_only"].as_array().expect("yolo_only list");
        assert!(!only.is_empty());
        for entry in only {
            let entry = entry.as_str().unwrap();
            assert!(
                listed.contains(&entry),
                "yolo_only names an unlisted command: {entry}"
            );
        }
    }

    #[test]
    fn no_scope_reaches_a_verb_that_sends_or_writes() {
        for scope in [LookupScope::Yolo, LookupScope::Common] {
            for tool in command_tools(Path::new("/repo"), scope) {
                for forbidden in [
                    "send",
                    "compose",
                    " dm",
                    "comment",
                    "create",
                    "rsvp",
                    "reschedule",
                    "sign",
                    "upload",
                    "loop",
                    "allowlist",
                    "context-attach",
                    "set-text",
                ] {
                    assert!(!tool.contains(forbidden), "{scope:?} grants {tool}");
                }
            }
        }
    }

    #[test]
    fn memory_tools_are_read_only() {
        assert_eq!(MEMORY_TOOLS.len(), 7);
        assert!(MEMORY_TOOLS
            .iter()
            .all(|tool| tool.starts_with("mcp__memory__")));
        assert!(!MEMORY_TOOLS.iter().any(|tool| tool.contains("write")));
    }
}
