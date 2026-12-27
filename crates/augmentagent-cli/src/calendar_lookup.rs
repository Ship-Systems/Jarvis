//! The owner's Google Calendar as an evidence source for Revise (#2626).
//!
//! "Add the meeting link" used to leave the redraft without the link, because
//! nothing could read the calendar. Read-only: the only call is `events.list`.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use augmentagent_channel_calendar::{
    connected_google_calendar_accounts, CalendarEvent, GoogleCalendar,
};
use augmentagent_channel_core::draft_evidence::{CalendarFact, CalendarLookup};
use augmentagent_channel_core::Reasoner;
use augmentagent_store::{Email, Store};
use chrono::{DateTime, Utc};

/// [`CalendarLookup`] over the primary calendar of each connected account.
struct GoogleCalendarLookup {
    google: GoogleCalendar,
    accounts: Vec<String>,
}

impl GoogleCalendarLookup {
    /// `None` when no calendar is connected: Revise then works as before.
    fn connected(store: &Store) -> Option<Self> {
        let accounts = connected_google_calendar_accounts(store)
            .ok()
            .filter(|a| !a.is_empty())?;
        let google = augmentagent_channel_email::google::GoogleGmail::from_env().ok()?;
        Some(Self {
            google: GoogleCalendar::new(Arc::new(google)),
            accounts,
        })
    }
}

#[async_trait]
impl CalendarLookup for GoogleCalendarLookup {
    /// An account that cannot be read fails the lookup: a partial list would
    /// read as "there is no such meeting".
    async fn events(
        &self,
        after: DateTime<Utc>,
        before: DateTime<Utc>,
        query: &str,
    ) -> anyhow::Result<Vec<CalendarFact>> {
        let mut facts = Vec::new();
        for account in &self.accounts {
            let events = self
                .google
                .list_events(account, "primary", after, before)
                .await?;
            facts.extend(events.iter().filter(|e| matches(e, query)).filter_map(fact));
        }
        facts.sort_by_key(|f| f.start);
        Ok(facts)
    }
}

/// Any word of the query in the title or description. The description is only
/// searched here; it never leaves this function.
fn matches(event: &CalendarEvent, query: &str) -> bool {
    let text = [&event.summary, &event.description]
        .into_iter()
        .flatten()
        .map(|s| s.to_lowercase())
        .collect::<Vec<_>>()
        .join("\n");
    let query = query.to_lowercase();
    let mut words = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 2)
        .peekable();
    words.peek().is_none() || words.any(|w| text.contains(w))
}

fn fact(event: &CalendarEvent) -> Option<CalendarFact> {
    if event.status.as_deref() == Some("cancelled") {
        return None;
    }
    Some(CalendarFact {
        event_id: event.id.clone(),
        title: event.summary.clone().unwrap_or_else(|| "(untitled)".into()),
        start: event.start.as_ref()?.to_utc()?,
        join_url: event.join_url(),
    })
}

/// `draft_workflow::redraft`, with the owner's calendar when one is connected.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn redraft(
    store: &Store,
    reasoner: &dyn Reasoner,
    email: &Email,
    action_id: &str,
    previous: &str,
    feedback: &str,
    wiki_root: Option<&Path>,
    system_prompt: &str,
) -> anyhow::Result<String> {
    let calendar = GoogleCalendarLookup::connected(store);
    augmentagent_channel_core::draft_workflow::redraft_with_calendar(
        calendar.as_ref().map(|c| c as &dyn CalendarLookup),
        store,
        reasoner,
        email,
        action_id,
        previous,
        feedback,
        wiki_root,
        system_prompt,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_channel_calendar::GoogleTokens;
    use mockito::Matcher;

    struct Tokens;
    #[async_trait]
    impl GoogleTokens for Tokens {
        async fn access_token(&self, _: &str) -> Result<String, String> {
            Ok("synthetic".into())
        }
    }

    fn lookup(server: &mockito::Server) -> GoogleCalendarLookup {
        GoogleCalendarLookup {
            google: GoogleCalendar::new(Arc::new(Tokens)).with_base_url(server.url()),
            accounts: vec!["owner@example.test".into()],
        }
    }

    async fn events(server: &mockito::Server, query: &str) -> anyhow::Result<Vec<CalendarFact>> {
        lookup(server)
            .events(
                "2026-12-11T00:00:00Z".parse()?,
                "2026-12-12T00:00:00Z".parse()?,
                query,
            )
            .await
    }

    async fn two_events() -> (mockito::ServerGuard, Vec<mockito::Mock>) {
        let mut server = mockito::Server::new_async().await;
        let list = server
            .mock("GET", "/calendars/primary/events")
            .match_query(Matcher::Any)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({"items":[
                    {"id":"e2","summary":"Budget review","description":"Bring the Venue shortlist","start":{"dateTime":"2026-12-11T15:00:00Z"}},
                    {"id":"e1","summary":"Planning Call","hangoutLink":"https://meet.example.com/abc","start":{"dateTime":"2026-12-11T10:00:00Z"}},
                    {"id":"e3","summary":"Planning Call","status":"cancelled","start":{"dateTime":"2026-12-11T11:00:00Z"}}
                ]})
                .to_string(),
            )
            .create_async()
            .await;
        // Read-only: any write would hit one of these.
        let mut writes = vec![list];
        for method in ["POST", "PATCH", "PUT", "DELETE"] {
            writes.push(
                server
                    .mock(method, Matcher::Any)
                    .expect(0)
                    .create_async()
                    .await,
            );
        }
        (server, writes)
    }

    #[tokio::test]
    async fn maps_listed_events_to_facts_with_join_url() {
        let (server, mocks) = two_events().await;
        let facts = events(&server, "").await.unwrap();
        let got: Vec<_> = facts
            .iter()
            .map(|f| (f.event_id.as_str(), f.title.as_str(), f.join_url.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                ("e1", "Planning Call", Some("https://meet.example.com/abc")),
                ("e2", "Budget review", None)
            ]
        );
        for mock in mocks {
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn query_words_filter_events_case_insensitively() {
        let (server, _mocks) = two_events().await;
        for (query, want) in [("PLANNING call", "e1"), ("venue", "e2")] {
            let ids: Vec<String> = events(&server, query)
                .await
                .unwrap()
                .into_iter()
                .map(|f| f.event_id)
                .collect();
            assert_eq!(ids, [want], "{query}");
        }
        assert!(events(&server, "dentist").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_api_error_fails_the_lookup() {
        let mut server = mockito::Server::new_async().await;
        let _list = server
            .mock("GET", "/calendars/primary/events")
            .match_query(Matcher::Any)
            .with_status(403)
            .with_body(r#"{"error":{"message":"synthetic refusal"}}"#)
            .create_async()
            .await;
        assert!(events(&server, "").await.is_err());
    }

    #[test]
    fn no_connected_calendar_means_no_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("state.db")).unwrap();
        assert!(GoogleCalendarLookup::connected(&store).is_none());
    }

    /// Every Revise in this binary goes through the calendar-aware wrapper.
    #[test]
    fn every_revision_call_site_offers_the_calendar() {
        let src = include_str!("main.rs");
        assert!(!src.contains(concat!("draft_workflow::", "redraft(")));
        assert_eq!(
            src.matches(concat!("calendar_lookup::", "redraft("))
                .count(),
            6
        );
    }
}
