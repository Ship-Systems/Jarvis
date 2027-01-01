//! #2924 — which `emails` rows are drafts Jarvis wrote, not messages.
//!
//! A composed card is saved as an `emails` row whose `fromEmail` is the
//! recipient, so a reader that takes it for a message puts Jarvis's words in
//! the contact's mouth. Both signs are needed: SocialAPI, LinkedIn and Gmail
//! composes carry an ordinary `kind`, and the other channels an id with their
//! own prefix.

const KIND: &str = "compose";
const ID_PREFIX: &str = "compose:";

pub fn is_draft_row(kind: &str, message_id: &str) -> bool {
    kind == KIND || message_id.starts_with(ID_PREFIX)
}

/// [`is_draft_row`] as a SQL condition on the `emails` row named `alias`.
/// Never NULL, so it can be negated.
pub fn draft_row_sql(alias: &str) -> String {
    format!("(COALESCE({alias}.kind, '') = '{KIND}' OR {alias}.messageId GLOB '{ID_PREFIX}*')")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_and_function_agree() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        let sql = format!(
            "SELECT {} FROM (SELECT ?1 AS kind, ?2 AS messageId) e",
            draft_row_sql("e")
        );
        for (kind, id, want) in [
            ("compose", "imessage-compose:1", true),
            ("dm", "compose:socialapi:dm:conv-1", true),
            ("dm", "compose:linkedin:dm:urn:li:conv:1", true),
            ("dm", "imessage:+15555550100:0", false), // pii-ok synthetic
            ("dm", "x-compose:1", false),
            ("", "Compose:1", false),
        ] {
            assert_eq!(is_draft_row(kind, id), want, "{kind} {id}");
            let got: bool = c.query_row(&sql, [kind, id], |r| r.get(0)).unwrap();
            assert_eq!(got, want, "{kind} {id}");
        }
        let null_kind: bool = c
            .query_row(&sql, rusqlite::params![None::<String>, "m1"], |r| r.get(0))
            .unwrap();
        assert!(!null_kind);
    }
}
