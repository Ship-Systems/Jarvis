//! `augmentagent chat metrics` (#3406): per-phase timing for chat turns, from
//! the `chat_turn_metrics` rows the daemon records. Prints no message text.
//!
//! Rows are rolled up per turn (`turn_uid`): tool counts are summed across
//! the turn's calls (retries and fallback providers included), turn time runs
//! from receipt to the last call's result, and phase splits come from the
//! turn's first Claude call. The headline number is the surface turn time:
//! what the owner waited, as `surface_native_turns` recorded it.
use anyhow::{bail, Result};
use augmentagent_store::phone::nearest_rank_percentile;
use augmentagent_store::{ChatTurnMetricRow, Store};
use std::collections::BTreeMap;

/// Fewer turns than this and the percentiles say nothing.
pub const MIN_TURNS: usize = 10;

#[derive(Debug, Clone, PartialEq)]
pub struct TurnSummary {
    pub claimed: bool,
    pub surface_ms: Option<i64>,
    pub turn_ms: i64,
    pub received_to_spawn_ms: Option<i64>,
    pub spawn_to_init_ms: Option<i64>,
    pub init_to_first_event_ms: Option<i64>,
    pub first_event_to_result_ms: Option<i64>,
    pub tool_calls: u32,
    pub read_grep_glob: u32,
    pub has_parallel: bool,
    pub primer_outcome: Option<String>,
    pub primer_ms: Option<i64>,
}

impl TurnSummary {
    pub fn primer_injected(&self) -> bool {
        self.primer_outcome.as_deref() == Some("ok")
    }
}

fn diff(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    Some(b? - a?).filter(|d| *d >= 0)
}

/// One summary per turn, in the order the turns were received.
pub fn summarize(rows: &[ChatTurnMetricRow]) -> Vec<TurnSummary> {
    let mut turns: BTreeMap<(i64, String), Vec<&ChatTurnMetricRow>> = BTreeMap::new();
    for row in rows {
        turns
            .entry((row.metric.received_at_ms, row.metric.turn_uid.clone()))
            .or_default()
            .push(row);
    }
    turns
        .into_values()
        .map(|mut calls| {
            calls.sort_by_key(|r| r.metric.call_seq);
            let first = &calls[0].metric;
            let claude = calls
                .iter()
                .map(|r| &r.metric)
                .find(|m| m.provider == "claude");
            let end = calls
                .iter()
                .map(|r| r.metric.result_at_ms.unwrap_or(r.metric.ended_at_ms))
                .max()
                .unwrap_or(first.ended_at_ms);
            let names = calls
                .iter()
                .flat_map(|r| r.metric.tool_names.iter().flatten());
            TurnSummary {
                claimed: first.keys.is_some(),
                surface_ms: calls.iter().find_map(|r| r.surface_turn_ms),
                turn_ms: (end - first.received_at_ms).max(0),
                received_to_spawn_ms: claude
                    .and_then(|m| diff(Some(m.received_at_ms), m.spawn_at_ms)),
                spawn_to_init_ms: claude.and_then(|m| diff(m.spawn_at_ms, m.init_at_ms)),
                init_to_first_event_ms: claude
                    .and_then(|m| diff(m.init_at_ms, m.first_event_at_ms)),
                first_event_to_result_ms: claude
                    .and_then(|m| diff(m.first_event_at_ms, m.result_at_ms)),
                tool_calls: calls.iter().map(|r| r.metric.tool_calls).sum(),
                read_grep_glob: names
                    .filter(|n| matches!(n.as_str(), "Read" | "Grep" | "Glob"))
                    .count() as u32,
                has_parallel: calls.iter().any(|r| r.metric.parallel_messages > 0),
                primer_outcome: first.primer_outcome.clone(),
                primer_ms: first.primer_ms,
            }
        })
        .collect()
}

fn percentiles(mut samples: Vec<i64>) -> (usize, Option<i64>, Option<i64>) {
    samples.sort_unstable();
    (
        samples.len(),
        nearest_rank_percentile(&samples, 50),
        nearest_rank_percentile(&samples, 90),
    )
}

fn cell(v: Option<i64>) -> String {
    v.map_or_else(|| "-".into(), |v| v.to_string())
}

fn line(out: &mut String, name: &str, samples: Vec<i64>) {
    let (n, p50, p90) = percentiles(samples);
    out.push_str(&format!(
        "{name:<28} {n:>7} {:>8} {:>8}\n",
        cell(p50),
        cell(p90)
    ));
}

/// The report for one group of turns.
pub fn render(title: &str, turns: &[TurnSummary]) -> String {
    let claimed = turns.iter().filter(|t| t.claimed).count();
    let mut out = format!(
        "{title}: {} turns ({claimed} claimed, {} unclaimed)\n",
        turns.len(),
        turns.len() - claimed
    );
    out.push_str(&format!(
        "{:<28} {:>7} {:>8} {:>8}\n",
        "metric (ms unless noted)", "samples", "p50", "p90"
    ));
    line(
        &mut out,
        "surface turn (owner wait)",
        turns.iter().filter_map(|t| t.surface_ms).collect(),
    );
    line(
        &mut out,
        "received -> last result",
        turns.iter().map(|t| t.turn_ms).collect(),
    );
    line(
        &mut out,
        "received -> spawn",
        turns
            .iter()
            .filter_map(|t| t.received_to_spawn_ms)
            .collect(),
    );
    line(
        &mut out,
        "spawn -> init",
        turns.iter().filter_map(|t| t.spawn_to_init_ms).collect(),
    );
    line(
        &mut out,
        "init -> first event",
        turns
            .iter()
            .filter_map(|t| t.init_to_first_event_ms)
            .collect(),
    );
    line(
        &mut out,
        "first event -> result",
        turns
            .iter()
            .filter_map(|t| t.first_event_to_result_ms)
            .collect(),
    );
    line(
        &mut out,
        "tool calls per turn (count)",
        turns.iter().map(|t| t.tool_calls as i64).collect(),
    );
    line(
        &mut out,
        "primer build",
        turns.iter().filter_map(|t| t.primer_ms).collect(),
    );
    let rgg: u32 = turns.iter().map(|t| t.read_grep_glob).sum();
    let mean = if turns.is_empty() {
        0.0
    } else {
        f64::from(rgg) / turns.len() as f64
    };
    out.push_str(&format!("mean Read+Grep+Glob per turn: {mean:.2}\n"));
    let multi: Vec<_> = turns.iter().filter(|t| t.tool_calls >= 2).collect();
    let parallel = multi.iter().filter(|t| t.has_parallel).count();
    out.push_str(&format!(
        "multi-tool turns with a parallel message: {parallel} of {}\n",
        multi.len()
    ));
    let mut outcomes: BTreeMap<&str, usize> = BTreeMap::new();
    for t in turns {
        *outcomes
            .entry(t.primer_outcome.as_deref().unwrap_or("unrecorded"))
            .or_default() += 1;
    }
    let outcomes: Vec<String> = outcomes.iter().map(|(k, v)| format!("{k}={v}")).collect();
    out.push_str(&format!("primer outcomes: {}\n", outcomes.join(" ")));
    out
}

/// The full report, split by primer when asked. Refuses under [`MIN_TURNS`].
pub fn report(rows: &[ChatTurnMetricRow], split_primer: bool) -> Result<String> {
    let turns = summarize(rows);
    if turns.len() < MIN_TURNS {
        bail!(
            "only {} chat turns match; need at least {MIN_TURNS} for a report",
            turns.len()
        );
    }
    if !split_primer {
        return Ok(render("chat turn metrics", &turns));
    }
    let (on, off): (Vec<_>, Vec<_>) = turns.into_iter().partition(TurnSummary::primer_injected);
    Ok(format!(
        "{}\n{}",
        render("primer injected", &on),
        render("no primer", &off)
    ))
}

/// `--since` as an RFC 3339 time or a `YYYY-MM-DD` date (UTC midnight).
pub fn parse_since(value: &str) -> Result<i64> {
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(value) {
        return Ok(t.timestamp_millis());
    }
    let date = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| {
        anyhow::anyhow!("--since takes an RFC 3339 time or YYYY-MM-DD, got {value:?}")
    })?;
    Ok(date
        .and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc()
        .timestamp_millis())
}

pub fn run(
    store: &Store,
    since: Option<&str>,
    platform: Option<&str>,
    split_primer: bool,
) -> Result<()> {
    let since_ms = match since {
        Some(value) => parse_since(value)?,
        None => chrono::Utc::now().timestamp_millis() - 7 * 86_400_000,
    };
    let rows = store.chat_turn_metrics(since_ms, platform)?;
    print!("{}", report(&rows, split_primer)?);
    Ok(())
}

pub fn prune(store: &Store, days: u32) -> Result<()> {
    let cutoff = chrono::Utc::now().timestamp_millis() - i64::from(days) * 86_400_000;
    let removed = store.prune_chat_turn_metrics(cutoff)?;
    println!("chat turn metrics: removed {removed} rows older than {days} days");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_store::{ChatTurnKeys, ChatTurnMetric};

    fn row(
        uid: &str,
        seq: u32,
        received: i64,
        provider: &str,
        surface: Option<i64>,
    ) -> ChatTurnMetricRow {
        ChatTurnMetricRow {
            metric: ChatTurnMetric {
                turn_uid: uid.into(),
                call_seq: seq,
                keys: surface.map(|_| ChatTurnKeys {
                    platform: "web".into(),
                    ..Default::default()
                }),
                provider: provider.into(),
                received_at_ms: received,
                call_started_at_ms: received + 5,
                spawn_at_ms: (provider == "claude").then_some(received + 100),
                init_at_ms: (provider == "claude").then_some(received + 1_100),
                first_event_at_ms: (provider == "claude").then_some(received + 3_100),
                result_at_ms: Some(received + 10_000 + i64::from(seq) * 1_000),
                ended_at_ms: received + 10_050 + i64::from(seq) * 1_000,
                tool_calls: 3,
                parallel_messages: u32::from(seq == 0),
                tool_names: vec![vec!["Read".into(), "Grep".into()], vec!["Bash".into()]],
                primer_outcome: (seq == 0).then(|| {
                    if uid.ends_with('p') {
                        "ok".into()
                    } else {
                        "skipped_ab".into()
                    }
                }),
                primer_ms: (seq == 0).then_some(400),
                outcome: "ok".into(),
                ..Default::default()
            },
            surface_turn_ms: surface,
        }
    }

    #[test]
    fn a_turn_with_a_fallback_attempt_rolls_up_into_one_summary() {
        let rows = vec![
            row("a", 0, 1_000, "claude", Some(12_000)),
            row("a", 1, 1_000, "codex", Some(12_000)),
        ];
        let turns = summarize(&rows);
        assert_eq!(turns.len(), 1);
        let t = &turns[0];
        assert!(t.claimed);
        assert_eq!(t.surface_ms, Some(12_000));
        // Last result: the codex attempt at received + 11,000.
        assert_eq!(t.turn_ms, 11_000);
        // Phases come from the Claude attempt.
        assert_eq!(t.received_to_spawn_ms, Some(100));
        assert_eq!(t.spawn_to_init_ms, Some(1_000));
        assert_eq!(t.init_to_first_event_ms, Some(2_000));
        assert_eq!(t.first_event_to_result_ms, Some(6_900));
        assert_eq!((t.tool_calls, t.read_grep_glob), (6, 4));
        assert!(t.has_parallel);
        assert_eq!(t.primer_outcome.as_deref(), Some("skipped_ab"));
    }

    #[test]
    fn a_non_claude_turn_has_no_phase_splits() {
        let turns = summarize(&[row("b", 0, 1_000, "codex", None)]);
        assert!(!turns[0].claimed);
        assert_eq!(turns[0].spawn_to_init_ms, None);
        assert_eq!(turns[0].received_to_spawn_ms, None);
    }

    #[test]
    fn the_report_refuses_under_ten_turns() {
        let rows: Vec<_> = (0..9)
            .map(|i| row(&format!("t{i}"), 0, i * 100, "claude", Some(5_000)))
            .collect();
        let err = report(&rows, false).unwrap_err().to_string();
        assert!(err.contains("only 9 chat turns"), "{err}");
    }

    #[test]
    fn the_report_prints_percentiles_and_the_primer_split() {
        let mut rows = Vec::new();
        for i in 0..12 {
            let uid = if i % 2 == 0 {
                format!("t{i}p")
            } else {
                format!("t{i}")
            };
            rows.push(row(&uid, 0, i * 100, "claude", Some(10_000 + i * 1_000)));
        }
        let all = report(&rows, false).unwrap();
        assert!(
            all.starts_with("chat turn metrics: 12 turns (12 claimed, 0 unclaimed)"),
            "{all}"
        );
        // Surface times 10,000..21,000: nearest-rank p50 is the 6th, p90 the 11th.
        assert!(
            all.contains("surface turn (owner wait)         12    15000    20000"),
            "{all}"
        );
        assert!(
            all.contains("multi-tool turns with a parallel message: 12 of 12"),
            "{all}"
        );
        assert!(all.contains("primer outcomes: ok=6 skipped_ab=6"), "{all}");
        let split = report(&rows, true).unwrap();
        assert!(split.contains("primer injected: 6 turns"), "{split}");
        assert!(split.contains("no primer: 6 turns"), "{split}");
    }

    #[test]
    fn hourly_housekeeping_prunes_chat_metrics_older_than_90_days() {
        // Read at run time, not include_str!: an embedded file would make the
        // unit a build input the updater must rebuild for.
        let unit = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../scripts/systemd/augmentagent-disk-prune.service"),
        )
        .unwrap();
        assert!(
            unit.lines().any(|l| l
                == "ExecStart=-%h/AugmentAgent/target/release/augmentagent chat metrics prune --days 90"),
            "{unit}"
        );
    }

    #[test]
    fn since_takes_a_date_or_an_rfc3339_time() {
        assert_eq!(parse_since("1970-01-02").unwrap(), 86_400_000);
        assert_eq!(parse_since("1970-01-01T00:00:01Z").unwrap(), 1_000);
        assert!(parse_since("yesterday").is_err());
    }
}
