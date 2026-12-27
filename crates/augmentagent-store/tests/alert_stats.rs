use augmentagent_store::alert_stats::{AssessmentOutcome::*, DeclineReason::*, SourceStats};
use augmentagent_store::owner_alerts::{AlertState, NewOwnerAlert, Urgency};
use augmentagent_store::{ImessageSendOutcome, Store};

const ZONE: &str = "America/New_York";

fn at(rfc3339: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .timestamp_millis()
}

fn alert(store: &Store, id: &str, urgency: Urgency, now: i64) {
    let new = NewOwnerAlert {
        id,
        source_url: "https://example.test/item",
        sender: "Private Person <private@example.test>",
        action: "Private action",
        reason: "Private reason",
        urgency,
        due_at_ms: None,
        timezone: "UTC",
        meeting_id: None,
        expires_at_ms: now + 3_600_000,
        text_after_ms: now,
    };
    assert!(store.insert_owner_alert(&new, now).unwrap());
}

#[test]
fn every_requested_local_day_is_reported_with_its_outcomes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open(&path).unwrap();
    store
        .configure_owner_alert_texts(Some("+15555550100"), true)
        .unwrap();
    // 23:59 and 00:01 New York time, both 11 March in UTC.
    let (tuesday, wednesday) = (at("2026-03-11T03:59:00Z"), at("2026-03-11T04:01:00Z"));
    for (n, reason) in [NoRequest, NoRequest, NotUrgent].into_iter().enumerate() {
        store
            .record_owner_alert_assessment(&format!("m{n}"), "gmail", Declined(reason), tuesday)
            .unwrap();
    }
    store
        .record_owner_alert_assessment("m3", "gmail", Alerted, wednesday)
        .unwrap();
    store
        .record_owner_alert_assessment("d1", "discord", Declined(MutedSender), wednesday)
        .unwrap();
    store
        .mark_owner_alert_assessed("legacy", wednesday)
        .unwrap();

    for (id, urgency) in [
        ("gmail:waiting", Urgency::Critical),
        ("gmail:seen", Urgency::High),
        ("gmail:done", Urgency::High),
        ("gmail:late", Urgency::Routine),
        ("Private Operator ID", Urgency::Routine),
    ] {
        alert(&store, id, urgency, wednesday);
    }
    store.enqueue_owner_alert_texts(wednesday).unwrap();
    // Texts go out in ID order: this one is `gmail:done`. Seeing `gmail:seen`
    // cancels its text, and `gmail:waiting` stays queued.
    let item = store
        .claim_owner_alert_text(wednesday + 1)
        .unwrap()
        .unwrap();
    store
        .complete_imessage_outbox(item.id, &ImessageSendOutcome::Sent { message_guid: None })
        .unwrap();
    store
        .set_owner_alert_state("gmail:seen", AlertState::Acknowledged, wednesday + 2)
        .unwrap();
    store
        .set_owner_alert_state("gmail:done", AlertState::Resolved, wednesday + 2)
        .unwrap();
    // What the sender's next pass does with texts nobody needs any more.
    store.reconcile_owner_alert_texts(wednesday + 3).unwrap();
    drop(store);

    let store = Store::open(&path).unwrap();
    let now = at("2026-03-12T12:00:00Z");
    let days = store.owner_alert_stats(now, 4, ZONE).unwrap();
    let dates: Vec<_> = days.iter().map(|d| d.date.as_str()).collect();
    assert_eq!(
        dates,
        ["2026-03-09", "2026-03-10", "2026-03-11", "2026-03-12"]
    );
    assert!(
        days[0].sources.is_empty() && days[3].sources.is_empty(),
        "quiet days are still listed"
    );
    assert_eq!(
        days[1].sources,
        [SourceStats {
            source: "gmail".into(),
            assessed: 3,
            declined: 3,
            decline_reasons: vec![("no_request".into(), 2), ("not_urgent".into(), 1)],
            ..Default::default()
        }]
    );
    assert_eq!(
        days[2].sources,
        [
            SourceStats {
                source: "discord".into(),
                assessed: 1,
                declined: 1,
                decline_reasons: vec![("muted_sender".into(), 1)],
                ..Default::default()
            },
            SourceStats {
                source: "gmail".into(),
                assessed: 1,
                alerts_critical: 1,
                alerts_high: 2,
                alerts_routine: 1,
                texted: 1,
                texts_cancelled: 1,
                acknowledged: 1,
                resolved: 1,
                expired: 2,
                ..Default::default()
            },
            SourceStats {
                source: "other".into(),
                alerts_routine: 1,
                expired: 1,
                ..Default::default()
            },
            SourceStats {
                source: "unknown".into(),
                assessed: 1,
                outcome_unrecorded: 1,
                ..Default::default()
            },
        ]
    );
    let json = serde_json::to_string(&days).unwrap();
    for private in [
        "rivate",
        "example.test",
        "+1555",
        "texted\":\"",
        "legacy",
        "m3",
    ] {
        assert!(!json.contains(private), "{private} in {json}");
    }
}

#[test]
fn a_reassessed_message_counts_once_on_its_latest_day() {
    let store = Store::open(":memory:").unwrap();
    let first = at("2026-03-10T12:00:00Z");
    store
        .record_owner_alert_assessment("m", "gmail", Declined(NoRequest), first)
        .unwrap();
    store
        .record_owner_alert_assessment("m", "gmail", Alerted, first + 86_400_000)
        .unwrap();
    let days = store
        .owner_alert_stats(first + 86_400_000, 2, "UTC")
        .unwrap();
    assert!(days[0].sources.is_empty());
    assert_eq!(
        (days[1].sources[0].assessed, days[1].sources[0].declined),
        (1, 0)
    );
}

#[test]
fn clock_changes_keep_one_row_per_day_and_bad_input_is_refused() {
    let store = Store::open(":memory:").unwrap();
    // New York springs forward on 8 March and falls back on 1 November 2026.
    for now in ["2026-03-09T04:30:00Z", "2026-11-02T04:30:00Z"] {
        let days = store.owner_alert_stats(at(now), 5, ZONE).unwrap();
        let mut dates: Vec<_> = days.iter().map(|d| d.date.clone()).collect();
        dates.dedup();
        assert_eq!(dates.len(), 5, "{now}");
    }
    assert!(store.owner_alert_stats(0, 0, "UTC").is_err());
    assert!(store.owner_alert_stats(0, 91, "UTC").is_err());
    assert!(store.owner_alert_stats(0, 7, "Mars/Base").is_err());
}
