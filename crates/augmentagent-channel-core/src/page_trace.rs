//! #3647 — which wiki pages a dashboard answer opened. The provider adapters
//! already audit every tool call with its turn; this turns the page reads and
//! writes among them into wiki touches that carry the turn id, so the Brain
//! page can show them.
//!
//! Known limit: only file tools name a page. A page the model sees through a
//! search result or a shell command is not listed.
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use augmentagent_wiki::{TouchEvent, TouchKind};

use crate::tool_audit::AuditRecord;

type TurnTouchSink = Arc<dyn Fn(TouchEvent, &str) + Send + Sync>;
static SINK: OnceLock<(PathBuf, TurnTouchSink)> = OnceLock::new();

/// Install the sink for pages under `wiki_root`. First call wins.
pub fn install(wiki_root: PathBuf, sink: TurnTouchSink) {
    let root = std::fs::canonicalize(&wiki_root).unwrap_or(wiki_root);
    let _ = SINK.set((root, sink));
}

/// Report `record` if it opened a wiki page for a dashboard turn.
pub(crate) fn note(record: &AuditRecord) {
    let Some((root, sink)) = SINK.get() else {
        return;
    };
    if let Some((event, turn)) = page_touch(root, record) {
        sink(event, &turn);
    }
}

/// The page touch in one audited call, with its dashboard turn id. Audit
/// sessions of dashboard turns are `web:<thread>:<turn>`.
pub fn page_touch(root: &Path, record: &AuditRecord) -> Option<(TouchEvent, String)> {
    let turn = record
        .session_id
        .strip_prefix("web:")?
        .rsplit_once(':')?
        .1;
    // Bridges prefix their tool names (`mcp__server__Read`).
    let kind = match record.tool.rsplit("__").next()? {
        "Read" => TouchKind::Read,
        "Write" | "Edit" | "MultiEdit" => TouchKind::Write,
        _ => return None,
    };
    if turn.is_empty() || record.stderr_truncated.is_some() {
        return None;
    }
    let named = ["file_path", "path"]
        .iter()
        .find_map(|k| record.args.get(k)?.as_str())?;
    let relative = match Path::new(named) {
        p if p.is_absolute() => p.strip_prefix(root).ok()?,
        p => p,
    };
    let mut parts = Vec::new();
    for part in relative.components() {
        match part {
            Component::CurDir => {}
            Component::Normal(s) if !s.to_str()?.starts_with('.') => parts.push(s.to_str()?),
            _ => return None,
        }
    }
    let page = parts.join("/");
    // The generated index and log are not pages of the graph.
    if !page.ends_with(".md") || matches!(page.as_str(), "index.md" | "log.md") {
        return None;
    }
    Some((TouchEvent::new(page, kind, "wiki_ask"), turn.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderKind;
    use crate::tool_audit::build_audit_record;
    use serde_json::{json, Value};

    fn call(session: &str, tool: &str, args: Value, failed: bool) -> AuditRecord {
        build_audit_record(
            ProviderKind::Claude,
            "2026-03-01T00:00:00Z".into(),
            session.into(),
            tool.into(),
            args,
            "content",
            failed,
        )
    }

    fn touch(tool: &str, path: &str) -> Option<(String, TouchKind, String)> {
        let record = call("web:t-1:turn-9", tool, json!({ "file_path": path }), false);
        page_touch(Path::new("/w/wiki"), &record).map(|(e, turn)| (e.path, e.kind, turn))
    }

    #[test]
    fn page_reads_and_writes_carry_their_turn() {
        let read = Some(("people/robin.md".to_string(), TouchKind::Read, "turn-9".to_string()));
        assert_eq!(touch("Read", "/w/wiki/people/robin.md"), read);
        assert_eq!(touch("Read", "people/robin.md"), read);
        assert_eq!(touch("mcp__jarvis__Read", "./people/robin.md"), read);
        for tool in ["Write", "Edit", "MultiEdit"] {
            assert_eq!(touch(tool, "/w/wiki/orgs/acme.md").unwrap().1, TouchKind::Write, "{tool}");
        }
    }

    #[test]
    fn everything_else_is_left_out() {
        for (tool, path) in [
            ("Read", "/w/repo/README.md"),
            ("Read", "/w/wiki/../repo/README.md"),
            ("Read", "../secrets.md"),
            ("Read", "/w/wiki/people/photo.png"),
            ("Read", "/w/wiki/index.md"),
            ("Read", "/w/wiki/.git/x.md"),
            ("Grep", "/w/wiki/people/robin.md"),
            ("Bash", "/w/wiki/people/robin.md"),
        ] {
            assert_eq!(touch(tool, path), None, "{tool} {path}");
        }
        let root = Path::new("/w/wiki");
        let args = json!({ "file_path": "/w/wiki/people/robin.md" });
        // Another surface's turn, no turn at all, a failed read, no path.
        for record in [
            call("discord:1:2", "Read", args.clone(), false),
            call("heartbeat:5", "Read", args.clone(), false),
            call("web:t-1:", "Read", args.clone(), false),
            call("web:t-1:turn-9", "Read", args, true),
            call("web:t-1:turn-9", "Read", json!({}), false),
        ] {
            assert!(page_touch(root, &record).is_none(), "{record:?}");
        }
    }
}
