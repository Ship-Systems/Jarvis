//! Advisory checks for relative dates whose meaning changed while a draft waited.
use chrono::{DateTime, FixedOffset, NaiveDate};
use regex::Regex;
use augmentagent_store::{ActionRecord, Store};

use crate::relative_dates;

/// Return advisory lines for supported relative phrases whose resolved date moved.
pub fn stale_time_lines(
    draft: &str,
    drafted_at: DateTime<FixedOffset>,
    now: DateTime<FixedOffset>,
) -> Vec<String> {
    let before = relative_dates::annotate(draft, drafted_at);
    let after = relative_dates::annotate(draft, now);
    let today = now.date_naive();
    let pattern = Regex::new(r"(?i)(today|tonight|tomorrow|yesterday|(?:this|next)\s+(?:monday|tuesday|wednesday|thursday|friday|saturday|sunday)|in\s+(?:[1-9]|[12][0-9]|30)\s+days)\s+\[=([0-9-]{10})\]").unwrap();
    pattern.captures_iter(&before).zip(pattern.captures_iter(&after)).filter_map(|(old, new)| {
        let old_date: NaiveDate = old[2].parse().ok()?;
        let new_date: NaiveDate = new[2].parse().ok()?;
        (old_date != new_date).then(|| format!(
            "draft says \"{}\" (= {} {} when drafted); it is now {} {}, so it means {} {}",
            sentence_case_off(&old[1]),
            old_date.format("%a"),
            old_date,
            today.format("%a"),
            today,
            new_date.format("%a"),
            new_date,
        ))
    }).collect()
}

/// Quote a phrase as a reader would say it mid-sentence: a capital that only
/// marks the start of the draft's sentence ("Tomorrow works") is dropped,
/// while weekday names keep theirs ("next Tuesday").
fn sentence_case_off(phrase: &str) -> String {
    let mut chars = phrase.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn timestamp_in_offset(ms: i64, offset: FixedOffset) -> Option<DateTime<FixedOffset>> {
    DateTime::from_timestamp_millis(ms).map(|time| time.with_timezone(&offset))
}

/// Resolve an action's draft date warnings from its newest revision timestamp.
pub fn card_time_warnings(store: &Store, action: &ActionRecord, now_ms: i64) -> Vec<String> {
    let Some(draft) = action.draft_body.as_deref() else { return Vec::new(); };
    let created = action.created_at.parse::<DateTime<FixedOffset>>().ok();
    let offset = created
        .as_ref()
        .map(|time| *time.offset())
        .unwrap_or_else(|| FixedOffset::east_opt(0).expect("UTC offset is valid"));
    let drafted_ms = store.list_revisions_for_action(&action.id).ok()
        .and_then(|rows| rows.last().map(|row| row.created_at_ms));
    let drafted = drafted_ms
        .and_then(|ms| timestamp_in_offset(ms, offset))
        .or(created);
    let now = timestamp_in_offset(now_ms, offset);
    match (drafted, now) {
        (Some(drafted), Some(now)) => stale_time_lines(draft, drafted, now),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_timestamps_keep_the_action_timezone() {
        let offset = FixedOffset::west_opt(5 * 60 * 60).unwrap();
        let instant = "2026-11-24T01:00:00Z".parse::<DateTime<FixedOffset>>().unwrap();

        assert_eq!(
            timestamp_in_offset(instant.timestamp_millis(), offset).unwrap().date_naive(),
            "2026-11-23".parse::<NaiveDate>().unwrap(),
        );
    }

    #[test]
    fn flags_phrases_whose_date_moved_since_drafting() {
        let drafted: DateTime<FixedOffset> = "2026-11-23T10:00:00-05:00".parse().unwrap();
        let now: DateTime<FixedOffset> = "2026-11-26T10:00:00-05:00".parse().unwrap();
        let lines = stale_time_lines("Tomorrow works, or next Tuesday.", drafted, now);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("tomorrow") && lines[0].contains("Tue 2026-11-24") && lines[0].contains("Thu 2026-11-26"));
        assert!(lines[1].contains("next Tuesday") && lines[1].contains("Tue 2026-11-24") && lines[1].contains("Tue 2026-12-01"));
        assert!(stale_time_lines("Tomorrow works, or next Tuesday.", drafted, "2026-11-23T12:00:00-05:00".parse().unwrap()).is_empty());
        assert!(stale_time_lines("No date here.", drafted, now).is_empty());
    }
}
