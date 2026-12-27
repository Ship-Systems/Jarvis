//! Find invitations still waiting for the owner's answer (#2292), for the
//! heartbeat sweep. Reads further ahead than the meeting poll, but rarely.
use augmentagent_store::calendar_invitations::CalendarInvitation;
use augmentagent_store::Store;
use chrono::{DateTime, Duration, Utc};

use crate::alerts::AlertCandidate;
use crate::gcal::CalendarApi;
use crate::types::CalendarEvent;

const LOOKAHEAD_DAYS: i64 = 14;
/// Invitations are only offered after two days, so a few checks a day do.
const CHECK_EVERY_MS: i64 = 6 * 60 * 60 * 1000;

/// The events that ask the owner for an answer they have not given. A private
/// event's title stays in the calendar, so private events are left out.
pub fn unanswered(
    events: &[CalendarEvent],
    account: &str,
    calendar_id: &str,
    now: DateTime<Utc>,
) -> Vec<CalendarInvitation> {
    let mut found: Vec<CalendarInvitation> = Vec::new();
    for ev in events {
        let private = ev.visibility.as_deref().is_some_and(|v| {
            v.eq_ignore_ascii_case("private") || v.eq_ignore_ascii_case("confidential")
        });
        let waiting = ev.attendees.iter().flatten().any(|a| {
            a.self_ == Some(true)
                && a.organizer != Some(true)
                && a.response_status
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case("needsAction"))
        });
        if private || !waiting {
            continue;
        }
        let Some(c) = AlertCandidate::from_event(ev, account, calendar_id) else {
            continue;
        };
        if c.payload.start <= now {
            continue;
        }
        let invitation = CalendarInvitation {
            account: account.into(),
            invite_id: ev
                .recurring_event_id
                .clone()
                .unwrap_or_else(|| ev.id.clone()),
            summary: c.payload.summary,
            organizer: c
                .payload
                .organizer_email
                .unwrap_or_else(|| "unknown organizer".into()),
            start_ms: c.payload.start.timestamp_millis(),
            first_seen_ms: now.timestamp_millis(),
        };
        match found
            .iter_mut()
            .find(|f| f.invite_id == invitation.invite_id)
        {
            Some(earlier) if earlier.start_ms <= invitation.start_ms => {}
            Some(later) => *later = invitation,
            None => found.push(invitation),
        }
    }
    found
}

/// Check one account if it is due. A failed listing keeps what is stored.
pub async fn check<C: CalendarApi>(
    store: &Store,
    api: &C,
    account: &str,
    calendar_id: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let now_ms = now.timestamp_millis();
    if !store.calendar_invitations_due(account, CHECK_EVERY_MS, now_ms)? {
        return Ok(());
    }
    let events = api
        .list_events(
            account,
            calendar_id,
            now,
            now + Duration::days(LOOKAHEAD_DAYS),
        )
        .await?;
    store.replace_calendar_invitations(
        account,
        &unanswered(&events, account, calendar_id, now),
        now_ms,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{EventTime, RawAttendee, RawOrganizer};

    fn now() -> DateTime<Utc> {
        "2026-12-01T12:00:00Z".parse().unwrap()
    }

    fn invite(id: &str, days: i64, response: &str) -> CalendarEvent {
        let start = now() + Duration::days(days);
        let time = |t: DateTime<Utc>| {
            Some(EventTime {
                date_time: Some(t.to_rfc3339()),
                ..Default::default()
            })
        };
        CalendarEvent {
            id: id.into(),
            status: Some("confirmed".into()),
            summary: Some(format!("Meeting {id}")),
            start: time(start),
            end: time(start + Duration::hours(1)),
            organizer: Some(RawOrganizer {
                email: Some("host@example.test".into()),
                ..Default::default()
            }),
            attendees: Some(vec![
                RawAttendee {
                    email: Some("host@example.test".into()),
                    organizer: Some(true),
                    response_status: Some("accepted".into()),
                    ..Default::default()
                },
                RawAttendee {
                    email: Some("owner@example.test".into()),
                    self_: Some(true),
                    response_status: Some(response.into()),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        }
    }

    #[test]
    fn only_the_owners_open_invitations_count_and_a_series_counts_once() {
        let mut others = invite("others", 3, "accepted");
        others.attendees.as_mut().unwrap()[0].response_status = Some("needsAction".into());
        let mut own = invite("own", 3, "needsAction");
        own.attendees.as_mut().unwrap()[1].organizer = Some(true);
        let mut cancelled = invite("cancelled", 3, "needsAction");
        cancelled.status = Some("cancelled".into());
        let mut private = invite("private", 3, "needsAction");
        private.visibility = Some("private".into());
        let series = |n: i64| CalendarEvent {
            recurring_event_id: Some("weekly".into()),
            ..invite(&format!("weekly_{n}"), n, "needsAction")
        };
        let events = [
            invite("open", 5, "needsAction"),
            series(9),
            series(2),
            invite("yes", 3, "accepted"),
            invite("no", 3, "declined"),
            invite("maybe", 3, "tentative"),
            invite("started", 0, "needsAction"),
            others,
            own,
            cancelled,
            private,
        ];
        let found = unanswered(&events, "acc", "primary", now());
        let seen: Vec<_> = found
            .iter()
            .map(|i| {
                (
                    i.invite_id.as_str(),
                    (i.start_ms - now().timestamp_millis()) / 86_400_000,
                )
            })
            .collect();
        assert_eq!(seen, [("open", 5), ("weekly", 2)]);
        assert_eq!(
            (found[0].organizer.as_str(), found[0].summary.as_str()),
            ("host@example.test", "Meeting open")
        );
    }
}
