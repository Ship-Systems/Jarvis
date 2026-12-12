use super::*;
use augmentagent_store::ActionStatus;
use std::sync::Arc;

fn seed(store: &Store) -> String {
    let email = social_card_row(
        augmentagent_channel_socialapi::PLATFORM,
        augmentagent_channel_core::trigger::kind::DM,
        "compose:socialapi:dm:conversation_1",
        "conversation_1",
        None,
        "Social User",
        "message",
        "context",
    );
    store.upsert_email(&email).unwrap();
    store.log_action(
        &email.message_id,
        email.thread_id.as_deref(),
        &email.from,
        &email.subject,
        Some(&email.body),
        Some("scheduled reply"),
        ActionStatus::Pending,
    ).unwrap()
}

#[tokio::test]
async fn schedule_arms_socialapi_dm_with_draft() {
    let tmp = tempfile::TempDir::new().unwrap();
    let store = Arc::new(Store::open(tmp.path().join("data.db")).unwrap());
    let mut approver = crate::test_support::approver_with_store(Arc::clone(&store));
    approver.socialapi = Some(Arc::new(
        augmentagent_channel_socialapi::SocialApiClient::with_base_url(
            augmentagent_channel_socialapi::SocialApiAuth::new("test-key"),
            "http://127.0.0.1:9",
        ),
    ));
    let id = seed(&store);
    let at_ms = chrono::Utc::now().timestamp_millis()
        + augmentagent_channel_core::MIN_LEAD_MS * 2;

    assert!(matches!(
        approver.run_schedule(&id, at_ms).await,
        ApprovalActionOutcome::Scheduled { .. }
    ));
    assert_eq!(store.get_action_with_email(&id).unwrap().unwrap().action.status, "scheduled");
}
