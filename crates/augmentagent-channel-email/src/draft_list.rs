//! The drafts in a mailbox and the ids that name them (#403, #394).
//!
//! A Gmail draft has two ids: the draft id every draft command takes, and the
//! id of the message inside it, which changes on each edit and is the only one
//! `gmail search` prints. Passing the second as the first used to leave the
//! old draft in the mailbox while the command said it had been replaced.

use serde_json::Value;

/// Pages of a draft listing read before giving up: 500 drafts.
pub(crate) const MAX_PAGES: u32 = 5;

/// One draft as a mailbox lists it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftSummary {
    pub draft_id: String,
    pub message_id: Option<String>,
    /// `None` for a standalone draft. Gmail puts one in a thread of its own,
    /// named after the message, which goes away with the draft.
    pub thread_id: Option<String>,
    /// When the listing carries it.
    pub subject: Option<String>,
}

impl DraftSummary {
    /// A draft from its `drafts.get` or `drafts.list` entry.
    pub(crate) fn parse(entry: &Value) -> Option<Self> {
        let text = |paths: &[&str]| {
            paths
                .iter()
                .find_map(|p| entry.pointer(p).and_then(Value::as_str))
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        };
        let message_id = text(&["/message/id", "/message/messageId", "/message/message_id"]);
        let header = || {
            let headers = entry.pointer("/message/payload/headers")?.as_array()?;
            let subject = headers.iter().find(|h| {
                h.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.eq_ignore_ascii_case("subject"))
            })?;
            Some(subject.get("value")?.as_str()?.to_string())
        };
        Some(Self {
            draft_id: text(&["/id"])?,
            thread_id: text(&["/message/threadId", "/message/thread_id"])
                .filter(|t| message_id.as_ref().is_some_and(|m| m != t)),
            subject: text(&["/message/subject", "/subject"]).or_else(header),
            message_id,
        })
    }
}

/// One page of a draft listing, from Composio's `GMAIL_LIST_DRAFTS` envelope or
/// Google's `drafts.list`, and the token of the next page.
pub fn parse_draft_list(page: &Value) -> (Vec<DraftSummary>, Option<String>) {
    let data = page.get("data").unwrap_or(page);
    let drafts = data
        .get("drafts")
        .and_then(Value::as_array)
        .map(|drafts| drafts.iter().filter_map(DraftSummary::parse).collect())
        .unwrap_or_default();
    let next = data
        .get("next_page_token")
        .or_else(|| data.get("nextPageToken"))
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    (drafts, next)
}

/// The draft id `id` stands for: itself, or the draft whose message has that
/// id. `None` when neither is listed.
pub(crate) fn resolve(drafts: &[DraftSummary], id: &str) -> Option<String> {
    let by_draft = drafts.iter().find(|d| d.draft_id == id);
    by_draft
        .or_else(|| drafts.iter().find(|d| d.message_id.as_deref() == Some(id)))
        .map(|d| d.draft_id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_draft_list_extracts_ids_and_next_page() {
        let drafts = serde_json::json!([
            {"id":"r-1","message":{"id":"m-1","threadId":"t-1","subject":"Venue"}},
            {"id":"r-2","message":{"id":"m-2","thread_id":"t-2","payload":{"headers":[{"name":"Subject","value":"Lunch"}]}}},
            {"message":{"id":"no-draft-id"}},
        ]);
        let want = [
            ("r-1", "m-1", "t-1", "Venue"),
            ("r-2", "m-2", "t-2", "Lunch"),
        ];
        for page in [
            serde_json::json!({"successful":true,"data":{"drafts":drafts,"next_page_token":"p2"}}),
            serde_json::json!({"drafts":drafts,"nextPageToken":"p2"}),
        ] {
            let (got, next) = parse_draft_list(&page);
            let got: Vec<_> = got
                .iter()
                .map(|d| {
                    let f = |v: &'_ Option<String>| v.clone().unwrap();
                    (
                        d.draft_id.clone(),
                        f(&d.message_id),
                        f(&d.thread_id),
                        f(&d.subject),
                    )
                })
                .collect();
            let want = want
                .map(|(a, b, c, d)| (a.to_string(), b.to_string(), c.to_string(), d.to_string()));
            assert_eq!(got, want);
            assert_eq!(next.as_deref(), Some("p2"));
        }
        assert_eq!(
            parse_draft_list(&serde_json::json!({"data":{"next_page_token":""}})),
            (vec![], None)
        );
    }

    #[test]
    fn parse_draft_list_marks_standalone_drafts() {
        let (got, _) = parse_draft_list(
            &serde_json::json!({"drafts":[{"id":"r-1","message":{"id":"m-1","threadId":"m-1"}}]}),
        );
        assert_eq!(
            (got[0].message_id.as_deref(), got[0].thread_id.as_deref()),
            (Some("m-1"), None)
        );
    }

    #[test]
    fn a_draft_is_found_by_either_of_its_ids() {
        let (drafts, _) = parse_draft_list(&serde_json::json!({"drafts":[
            {"id":"r-1","message":{"id":"m-1"}}, {"id":"m-1","message":{"id":"m-2"}},
        ]}));
        assert_eq!(resolve(&drafts, "r-1").as_deref(), Some("r-1"));
        assert_eq!(resolve(&drafts, "m-2").as_deref(), Some("m-1"));
        assert_eq!(
            resolve(&drafts, "m-1").as_deref(),
            Some("m-1"),
            "a draft id wins over a message id"
        );
        assert_eq!(resolve(&drafts, "nope"), None);
    }
}
