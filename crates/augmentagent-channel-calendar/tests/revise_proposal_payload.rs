//! #2677 — Revise stages its one guarded write as a `gcal`/`create_event`
//! card whose body is the machine payload `approve_gcal` executes. Revise
//! lives in channel-core, which cannot name [`EventDraft`] (this crate
//! depends on channel-core, not the reverse), so it serializes its own
//! [`ProposedEvent`]. This test is the contract between the two: if the
//! executable payload ever gains a required field or renames one, the staged
//! card stops being approvable and this fails instead of the owner's click.

use augmentagent_channel_calendar::EventDraft;
use augmentagent_channel_core::draft_workflow::{parse_edit_response, EditResponse, ProposedEvent};

/// The proposal the edit call answers with, as the model writes it.
fn proposed() -> ProposedEvent {
    let line = concat!(
        r#"PROPOSE_EVENT: {"summary":"Intro call","start_datetime":"2027-03-02T15:00:00-05:00","#,
        r#""duration_minutes":30,"attendees":["peer@example.invalid"],"#,
        r#""description":"Agenda in the thread.","create_meeting_room":true}"#
    );
    match parse_edit_response(line).unwrap() {
        EditResponse::ProposeEvent(proposal) => proposal,
        other => panic!("expected a proposal, got {other:?}"),
    }
}

#[test]
fn staged_proposal_body_parses_as_the_draft_approve_executes() {
    let proposal = proposed();
    let body = serde_json::to_string(&proposal).unwrap();
    let draft: EventDraft = serde_json::from_str(&body).expect("staged body must be an EventDraft");

    assert_eq!(draft.summary, proposal.summary);
    assert_eq!(draft.start_datetime, proposal.start_datetime);
    assert_eq!(draft.duration_minutes, proposal.duration_minutes);
    assert_eq!(draft.attendees, proposal.attendees);
    assert_eq!(draft.description, proposal.description);
    assert_eq!(draft.create_meeting_room, proposal.create_meeting_room);
}

#[test]
fn a_staged_proposal_is_a_one_off_event() {
    // Revise never proposes a series, so the fields it omits must keep
    // defaulting to one-off rather than becoming required.
    let draft: EventDraft = serde_json::from_str(&serde_json::to_string(&proposed()).unwrap())
        .expect("staged body must be an EventDraft");
    assert!(draft.recurrence.is_empty());
    assert_eq!(draft.time_zone, None);
}
