//! #1649 — a meeting about to start becomes an owner alert, which the existing
//! alert schedule texts to the phone. Off unless a lead time is configured.

use augmentagent_store::alert_schedule::meeting_start_alert_id;
use augmentagent_store::owner_alerts::{NewOwnerAlert, Urgency};
use augmentagent_store::{Store, StoreResult};
use chrono::{DateTime, Duration, Utc};

use crate::alerts::{is_upcoming, AlertCandidate};
use crate::types::{truncate, CalendarEvent};

/// `AUGMENTAGENT_ALERT_MEETINGS` as minutes before start; unset, zero or
/// unreadable means off. Raised to the calendar poll interval, because a
/// meeting that starts between two polls would otherwise never text.
pub fn lead_minutes(setting: Option<&str>, poll_interval: Option<&str>) -> Option<i64> {
    let lead = setting?
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|m| (1..=1440).contains(m))?;
    let poll = poll_interval
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|m| (1..=60).contains(m))
        .unwrap_or(30);
    Some(lead.max(poll))
}

/// Bring one polled event's start alert in line with the calendar: withdraw
/// alerts for a start that no longer holds, and raise one for a start inside
/// `lead`. The alert ID carries the start time, so a re-poll is silent and a
/// reschedule raises exactly one more. A meeting moved away and then back to a
/// start it was already announced for stays silent.
pub(crate) fn sync(
    store: &Store,
    ev: &CalendarEvent,
    entity_id: &str,
    calendar_id: &str,
    lead: Duration,
    now: DateTime<Utc>,
) -> StoreResult<()> {
    let meeting = format!("{entity_id}:{calendar_id}:{}", ev.id);
    let now_ms = now.timestamp_millis();
    let cancelled = ev
        .status
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("cancelled"));
    let private = ev.visibility.as_deref().is_some_and(|v| {
        v.eq_ignore_ascii_case("private") || v.eq_ignore_ascii_case("confidential")
    });
    let candidate = AlertCandidate::from_event(ev, entity_id, calendar_id);
    if candidate.is_none() && !cancelled && !private {
        // Unreadable or not a meeting: no evidence that it was called off.
        return Ok(());
    }
    let Some(c) = candidate.filter(|c| !private && c.blocks_time()) else {
        return store.withdraw_meeting_start_alerts(&meeting, None, now_ms);
    };
    let start = c.payload.start.timestamp_millis();
    store.withdraw_meeting_start_alerts(&meeting, Some(start), now_ms)?;
    if !is_upcoming(&c, now, lead) {
        return Ok(());
    }

    // Names only: an address is not something to text around.
    let others = c
        .payload
        .attendees
        .iter()
        .filter(|a| !a.is_self && !a.is_resource);
    let mut guests: Vec<String> = others
        .clone()
        .filter_map(|a| a.display_name.clone())
        .collect();
    let unnamed = others.count() - guests.len();
    if unnamed > 0 || guests.is_empty() {
        guests.push(match unnamed {
            0 => "Calendar".into(),
            1 => "1 guest".into(),
            n => format!("{n} guests"),
        });
    }
    let guests = guests.join(", ");
    let link = |url: Option<String>| url.filter(|u| u.starts_with("https://") && u.len() <= 1500);
    let link = link(ev.join_url())
        .or_else(|| link(ev.html_link.clone()))
        .unwrap_or_else(|| "https://calendar.google.com/calendar/".into());
    store.insert_owner_alert(
        &NewOwnerAlert {
            id: &meeting_start_alert_id(&meeting, start),
            source_url: &link,
            sender: &truncate(&guests, 110),
            action: &truncate(&format!("Join {}", c.payload.summary), 200),
            reason: "This meeting is about to start",
            urgency: Urgency::Critical,
            due_at_ms: Some(start),
            timezone: &augmentagent_channel_email::owner_alerts::timezone(),
            meeting_id: Some(&meeting),
            expires_at_ms: start,
            text_after_ms: now_ms,
        },
        now_ms,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::lead_minutes;

    #[test]
    fn lead_is_off_unless_set_and_never_shorter_than_a_poll() {
        for off in [
            None,
            Some(""),
            Some("0"),
            Some("-5"),
            Some("soon"),
            Some("99999"),
        ] {
            assert_eq!(lead_minutes(off, None), None, "{off:?}");
        }
        assert_eq!(lead_minutes(Some(" 45 "), None), Some(45));
        assert_eq!(lead_minutes(Some("15"), Some("5")), Some(15));
        assert_eq!(lead_minutes(Some("15"), None), Some(30), "default poll");
        assert_eq!(lead_minutes(Some("15"), Some("junk")), Some(30));
    }
}
