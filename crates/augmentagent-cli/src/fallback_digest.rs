//! The digest's line about work a fallback provider did (#667). Failover is
//! quiet by design, and that is how a weaker model ends up triaging an inbox
//! for weeks before anyone notices.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::Path;

use augmentagent_channel_core::providers::parse_chain;
use augmentagent_channel_core::token_usage::UsageRecord;
use chrono::{DateTime, Utc};

/// `None` when the primary served everything since `since`.
///
/// Only labelled calls (`ReasonerOpts::caller`) count: unlabelled ones include
/// the autoship reviewers, which pick another provider on purpose. Gemini does
/// not write to the usage log, so its share is missing.
pub(crate) fn line(chain: &str, usage_log: &Path, since: DateTime<Utc>) -> Option<String> {
    let chain = parse_chain(chain).providers;
    let (_primary, fallbacks) = chain.split_first()?;
    let file = std::fs::File::open(usage_log).ok()?;
    let mut served: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    let (mut first, mut last) = (None, None);
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(rec) = serde_json::from_str::<UsageRecord>(&line) else {
            continue;
        };
        let Ok(at) = DateTime::parse_from_rfc3339(&rec.ts).map(|t| t.with_timezone(&Utc)) else {
            continue;
        };
        let Some(caller) = rec.caller.filter(|_| at >= since && rec.outcome.is_none()) else {
            continue;
        };
        if !fallbacks.iter().any(|p| p.name() == rec.provider) {
            continue;
        }
        *served
            .entry(rec.provider)
            .or_default()
            .entry(caller)
            .or_default() += 1;
        first = Some(first.map_or(at, |f: DateTime<Utc>| f.min(at)));
        last = Some(last.map_or(at, |l: DateTime<Utc>| l.max(at)));
    }
    let local = |at: DateTime<Utc>| at.with_timezone(&chrono::Local).format("%a %H:%M");
    let work: Vec<String> = served
        .iter()
        .map(|(provider, callers)| {
            let calls: Vec<String> = callers
                .iter()
                .map(|(caller, n)| format!("{n} {caller}"))
                .collect();
            format!("{provider} served {}", calls.join(", "))
        })
        .collect();
    Some(format!(
        "Fallback model at work between {} and {}: {} (calls).",
        local(first?),
        local(last?),
        work.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(at: &str, provider: &str, caller: Option<&str>, outcome: Option<&str>) -> String {
        serde_json::json!({
            "ts": at, "provider": provider, "model": "m", "class": "TextOnly", "input": 1, "output": 1,
            "cache_creation": 0, "cache_read": 0, "caller": caller, "outcome": outcome,
        })
        .to_string()
    }

    #[test]
    fn the_digest_names_what_the_fallback_served() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("token-usage.jsonl");
        let since: DateTime<Utc> = "2026-12-26T12:00:00Z".parse().unwrap();
        let quiet = [
            row("2026-12-27T01:00:00Z", "claude", Some("triage"), None),
            row("2026-12-26T01:00:00Z", "codex", Some("triage"), None),
            row("2026-12-27T01:00:00Z", "codex", None, None),
            row(
                "2026-12-27T01:00:00Z",
                "codex",
                Some("triage"),
                Some("unfinished"),
            ),
            row("2026-12-27T01:00:00Z", "yolo", Some("yolo"), None),
            "truncated".into(),
        ];
        std::fs::write(&log, quiet.join("\n")).unwrap();
        assert_eq!(line("claude,codex", &log, since), None);

        let busy = [
            row("2026-12-27T02:10:00Z", "codex", Some("triage"), None),
            row("2026-12-27T04:40:00Z", "codex", Some("triage"), None),
            row("2026-12-27T03:00:00Z", "codex", Some("draft"), None),
        ];
        std::fs::write(&log, format!("{}\n{}", quiet.join("\n"), busy.join("\n"))).unwrap();
        let text = line("claude,codex", &log, since).unwrap();
        assert!(text.contains("codex served 1 draft, 2 triage"), "{text}");
        assert_eq!(
            line("codex", &log, since),
            None,
            "codex as the primary is not a fallback"
        );
        assert_eq!(
            line("claude,codex", &dir.path().join("missing"), since),
            None
        );
    }
}
