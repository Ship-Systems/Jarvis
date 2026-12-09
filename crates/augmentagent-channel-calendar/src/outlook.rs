//! Microsoft Graph implementation of [`CalendarApi`](crate::CalendarApi).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::gcal::{CalendarApi, CalendarError, CreatedEvent, EventDraft, RsvpResponse};
use crate::types::{CalendarEvent, EventTime, RawAttendee};

/// Calendar client for an Outlook account authenticated with a Microsoft Graph
/// access token. The token is deliberately kept on the client rather than
/// passed through calendar operations.
pub struct OutlookCalendarClient {
    http: reqwest::Client,
    base_url: String,
    access_token: String,
}

impl OutlookCalendarClient {
    pub fn new(access_token: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            base_url: "https://graph.microsoft.com/v1.0".into(),
            access_token,
        }
    }

    pub fn with_base_url(mut self, base_url: String) -> Self {
        self.base_url = base_url.trim_end_matches('/').to_string();
        self
    }

    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, CalendarError> {
        let mut request = self
            .http
            .request(
                method,
                if path.starts_with("https://") {
                    path.to_string()
                } else {
                    format!("{}/{}", self.base_url, path)
                },
            )
            .bearer_auth(&self.access_token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await?;
        let status = response.status();
        if status.is_success() {
            if status == reqwest::StatusCode::NO_CONTENT {
                return Ok(Value::Null);
            }
            return response.json().await.map_err(CalendarError::Http);
        }
        let detail = response.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::FORBIDDEN {
            return Err(CalendarError::Forbidden {
                message: format!("Microsoft Graph {path} → {status}: {detail}"),
            });
        }
        Err(CalendarError::Outlook {
            message: format!("Microsoft Graph {path} → {status}: {detail}"),
        })
    }
}

#[async_trait]
impl CalendarApi for OutlookCalendarClient {
    async fn list_events(
        &self,
        _entity_id: &str,
        calendar_id: &str,
        time_min: DateTime<Utc>,
        time_max: DateTime<Utc>,
    ) -> Result<Vec<CalendarEvent>, CalendarError> {
        let path = format!(
            "me/calendars/{}/calendarView?startDateTime={}&endDateTime={}",
            crate::gcal::path_segment(calendar_id),
            crate::gcal::path_segment(&time_min.to_rfc3339()),
            crate::gcal::path_segment(&time_max.to_rfc3339()),
        );
        const MAX_PAGES: u32 = 10;
        let mut next = Some(path);
        let mut events = Vec::new();
        for _ in 0..MAX_PAGES {
            let Some(path) = next.take() else { break };
            let response = self.request(reqwest::Method::GET, &path, None).await?;
            let page = response["value"]
                .as_array()
                .ok_or_else(|| CalendarError::Decode("Microsoft Graph returned no event list".into()))?;
            events.extend(page.iter().map(outlook_event).collect::<Result<Vec<_>, _>>()?);
            next = response["@odata.nextLink"].as_str().map(str::to_string);
        }
        Ok(events)
    }

    async fn get_event(
        &self,
        _entity_id: &str,
        calendar_id: &str,
        event_id: &str,
    ) -> Result<CalendarEvent, CalendarError> {
        let path = format!(
            "me/calendars/{}/events/{}",
            crate::gcal::path_segment(calendar_id),
            crate::gcal::path_segment(event_id),
        );
        outlook_event(&self.request(reqwest::Method::GET, &path, None).await?)
    }

    async fn create_event(
        &self,
        _entity_id: &str,
        calendar_id: &str,
        draft: &EventDraft,
    ) -> Result<CreatedEvent, CalendarError> {
        let path = format!("me/calendars/{}/events", crate::gcal::path_segment(calendar_id));
        let end = DateTime::parse_from_rfc3339(&draft.start_datetime)
            .map_err(|e| CalendarError::Invalid(format!("invalid event start: {e}")))?
            + chrono::Duration::minutes(draft.duration_minutes);
        let body = json!({
            "subject": draft.summary,
            "body": draft.description.as_ref().map(|content| json!({"contentType": "text", "content": content})),
            "start": {"dateTime": draft.start_datetime, "timeZone": draft.time_zone.as_deref().unwrap_or("UTC")},
            "end": {"dateTime": end.to_rfc3339(), "timeZone": draft.time_zone.as_deref().unwrap_or("UTC")},
            "attendees": draft.attendees.iter().map(|address| json!({"emailAddress": {"address": address}, "type": "required"})).collect::<Vec<_>>(),
            "isOnlineMeeting": draft.create_meeting_room,
        });
        let event = self.request(reqwest::Method::POST, &path, Some(body)).await?;
        Ok(CreatedEvent {
            id: event["id"].as_str().map(str::to_string),
            html_link: event["webLink"].as_str().map(str::to_string),
            attendees: event["attendees"].as_array().map(|items| items.iter().map(outlook_attendee).collect()),
            hangout_link: event.pointer("onlineMeeting/joinUrl").and_then(Value::as_str).map(str::to_string),
            conference_data: None,
        })
    }

    async fn respond(
        &self,
        _entity_id: &str,
        calendar_id: &str,
        event_id: &str,
        response: RsvpResponse,
        _notify: bool,
    ) -> Result<(), CalendarError> {
        let action = match response {
            RsvpResponse::Accepted => "accept",
            RsvpResponse::Declined => "decline",
            RsvpResponse::Tentative => "tentativelyAccept",
        };
        let path = format!("me/calendars/{}/events/{}/{}", crate::gcal::path_segment(calendar_id), crate::gcal::path_segment(event_id), action);
        self.request(reqwest::Method::POST, &path, Some(json!({"sendResponse": false}))).await?;
        Ok(())
    }
}

fn outlook_event(value: &Value) -> Result<CalendarEvent, CalendarError> {
    let id = value["id"].as_str().filter(|id| !id.is_empty()).ok_or_else(|| CalendarError::Decode("Microsoft Graph event has no id".into()))?;
    Ok(CalendarEvent {
        id: id.to_string(),
        html_link: value["webLink"].as_str().map(str::to_string),
        ical_uid: value["iCalUId"].as_str().map(str::to_string),
        summary: value["subject"].as_str().map(str::to_string),
        description: value.pointer("/body/content").and_then(Value::as_str).map(str::to_string),
        start: outlook_time(value.get("start")),
        end: outlook_time(value.get("end")),
        attendees: value["attendees"].as_array().map(|items| items.iter().map(outlook_attendee).collect()),
        organizer: None,
        hangout_link: value.pointer("/onlineMeeting/joinUrl").and_then(Value::as_str).map(str::to_string),
        ..Default::default()
    })
}

fn outlook_time(value: Option<&Value>) -> Option<EventTime> {
    let value = value?;
    Some(EventTime {
        date_time: value["dateTime"].as_str().map(|time| {
            if time.ends_with('Z') || time.contains('+') { time.to_string() } else { format!("{time}Z") }
        }),
        time_zone: value["timeZone"].as_str().map(str::to_string),
        date: None,
    })
}

fn outlook_attendee(value: &Value) -> RawAttendee {
    RawAttendee {
        email: value.pointer("/emailAddress/address").and_then(Value::as_str).map(str::to_string),
        display_name: value.pointer("/emailAddress/name").and_then(Value::as_str).map(str::to_string),
        response_status: value.pointer("/status/response").and_then(Value::as_str).map(str::to_string),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use mockito::Server;

    use super::*;

    #[tokio::test]
    async fn lists_outlook_events_as_calendar_events() {
        let mut server = Server::new_async().await;
        let mock = server
            .mock("GET", "/me/calendars/primary/calendarView")
            .match_header("authorization", "Bearer token")
            .match_query(mockito::Matcher::AllOf(vec![
                mockito::Matcher::UrlEncoded("startDateTime".into(), "2026-01-01T00:00:00+00:00".into()),
                mockito::Matcher::UrlEncoded("endDateTime".into(), "2026-01-02T00:00:00+00:00".into()),
            ]))
            .with_status(200)
            .with_body(r#"{"value":[{"id":"event-1","subject":"Planning","start":{"dateTime":"2026-01-01T09:00:00","timeZone":"UTC"},"end":{"dateTime":"2026-01-01T10:00:00","timeZone":"UTC"},"attendees":[{"emailAddress":{"address":"attendee@example.com"}}]}]}"#)
            .create_async()
            .await;
        let client = OutlookCalendarClient::new("token".into()).with_base_url(server.url());

        let events = client.list_events("outlook", "primary", Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(), Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap()).await.unwrap();

        assert_eq!(events.len(), 1);
        assert_eq!(events[0].summary.as_deref(), Some("Planning"));
        assert_eq!(events[0].start.as_ref().and_then(EventTime::to_utc).unwrap(), Utc.with_ymd_and_hms(2026, 1, 1, 9, 0, 0).unwrap());
        mock.assert_async().await;
    }
}
