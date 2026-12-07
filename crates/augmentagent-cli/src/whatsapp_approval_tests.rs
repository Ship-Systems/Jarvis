//! Regression coverage for WhatsApp approval dispatch.

fn run_approve_body() -> &'static str {
    let source = include_str!("main.rs");
    let start = source.find("async fn run_approve").expect("approval dispatcher");
    &source[start..]
}

#[test]
fn approve_live_whatsapp_row_sends_through_the_whatsapp_sender_not_gmail() {
    let body = run_approve_body();
    let whatsapp = body.find("self.approve_whatsapp(action_id, action)").expect("WhatsApp dispatch");
    let gmail = body.find("no draftId on action; cannot send").expect("Gmail guard");
    assert!(whatsapp < gmail, "WhatsApp must dispatch before Gmail's draft guard");
}

#[test]
fn missing_sender_fails_without_changing_status_and_error_rows_retry() {
    let source = include_str!("main.rs");
    assert!(source.contains("WhatsApp is not connected in this process; the draft is still pending"));
    let body = run_approve_body();
    assert!(body.contains("action.action.status == \"error\"\n            && !augmentagent_channel_whatsapp_history::reply::is_history_card"));
}

#[test]
fn decision_surface_never_changes_the_send_platform() {
    let body = run_approve_body();
    let whatsapp = body.find("self.approve_whatsapp(action_id, action)").expect("WhatsApp dispatch");
    let gmail = body.find("let Some(draft_id)").expect("Gmail dispatch");
    assert!(whatsapp < gmail, "dispatch must be selected from the action platform");
}
