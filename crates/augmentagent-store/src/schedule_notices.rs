//! #2695 — durable pointers for scheduled-send notices on text surfaces.
//!
//! A scheduled send gets one notice per surface conversation ("Sends Tuesday
//! at 10:00 — sendnow / requeue / cancel"). These are not approval cards: they
//! show a schedule, not a draft, so they live here and never in
//! `surface_approval_cards`, whose reconcile sweep redraws cards from the
//! draft and would otherwise re-post every notice.
//!
//! * `message_id` is `NULL` until the notice is confirmed posted. A notice
//!   left `pending` (a failed or interrupted first post) is posted again by
//!   the surface's notice sweep.
//! * `shown_status` is the action status the notice last showed.
//! * `state`: `pending` (owed a post), `live` (posted, schedule still armed),
//!   `settled` (the action left `scheduled` and the owner was told).

use rusqlite::{params, Connection, OptionalExtension};

use crate::store::{now_millis, Store, StoreError, StoreResult};
use crate::surface::{SurfaceAccountRef, SurfaceConversationRef, SurfacePlatform};

/// Additive, idempotent schema. Called from `Store::migrate`.
pub(crate) fn migrate(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        r#"CREATE TABLE IF NOT EXISTS surface_schedule_notices (
            platform TEXT NOT NULL,
            account_id TEXT NOT NULL,
            conversation_id TEXT NOT NULL,
            action_id TEXT NOT NULL,
            message_id TEXT,
            sends_at_local TEXT NOT NULL,
            to_display TEXT NOT NULL,
            shown_status TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('pending', 'live', 'settled')),
            updated_at_ms INTEGER NOT NULL,
            PRIMARY KEY(platform, account_id, conversation_id, action_id)
        );
        CREATE INDEX IF NOT EXISTS idx_surface_schedule_notices_state
        ON surface_schedule_notices(platform, state);"#,
    )?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleNoticeState {
    Pending,
    Live,
    Settled,
}

impl ScheduleNoticeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Live => "live",
            Self::Settled => "settled",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "live" => Some(Self::Live),
            "settled" => Some(Self::Settled),
            _ => None,
        }
    }
}

/// One surface's notice for one scheduled action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleNotice {
    pub conversation: SurfaceConversationRef,
    pub action_id: String,
    /// `None` until the post is confirmed.
    pub message_id: Option<String>,
    pub sends_at_local: String,
    /// The send target the notice names, so a repaired post says the same.
    pub to_display: String,
    pub shown_status: String,
    pub state: ScheduleNoticeState,
}

/// A notice the sweep still owes something, with its action's current status
/// (`None` when the action row is gone).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenScheduleNotice {
    pub notice: ScheduleNotice,
    pub action_status: Option<String>,
}

const COLUMNS: &str = "n.platform, n.account_id, n.conversation_id, n.action_id, n.message_id, \
    n.sends_at_local, n.shown_status, n.state, n.to_display";

fn notice(r: &rusqlite::Row<'_>) -> rusqlite::Result<(Vec<String>, Option<String>)> {
    let mut fields = Vec::with_capacity(8);
    for index in [0, 1, 2, 3, 5, 6, 7, 8] {
        fields.push(r.get::<_, String>(index)?);
    }
    Ok((fields, r.get(4)?))
}

fn parse((fields, message_id): (Vec<String>, Option<String>)) -> StoreResult<ScheduleNotice> {
    let bad = |what: &str| StoreError::InvalidInput(format!("stored schedule notice: {what}"));
    let [platform, account, conversation, action_id, sends_at_local, shown_status, state, to_display]: [String; 8] =
        fields.try_into().map_err(|_| bad("columns"))?;
    let platform = SurfacePlatform::new(platform).map_err(|e| bad(&e.to_string()))?;
    let account = SurfaceAccountRef::new(platform, account).map_err(|e| bad(&e.to_string()))?;
    let conversation =
        SurfaceConversationRef::new(account, conversation, None).map_err(|e| bad(&e.to_string()))?;
    Ok(ScheduleNotice {
        conversation,
        action_id,
        message_id,
        sends_at_local,
        to_display,
        shown_status,
        state: ScheduleNoticeState::parse(&state).ok_or_else(|| bad("state"))?,
    })
}

fn key(conversation: &SurfaceConversationRef) -> (&str, &str, &str) {
    (
        conversation.account().platform().as_str(),
        conversation.account().account_id(),
        conversation.conversation_id(),
    )
}

impl Store {
    /// Record that `conversation` owes a notice for `action_id` firing at
    /// `sends_at_local`, before anything is sent. Returns the notice as it
    /// now stands. Re-arming the same time leaves a posted notice alone; a new
    /// time (reschedule) makes the notice owed again.
    pub fn arm_schedule_notice(
        &self,
        conversation: &SurfaceConversationRef,
        action_id: &str,
        sends_at_local: &str,
        to_display: &str,
    ) -> StoreResult<ScheduleNotice> {
        if action_id.trim().is_empty() || sends_at_local.trim().is_empty() {
            return Err(StoreError::InvalidInput("schedule notice needs an action and a time".into()));
        }
        let (platform, account, chat) = key(conversation);
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO surface_schedule_notices
                 (platform, account_id, conversation_id, action_id, message_id, sends_at_local,
                  to_display, shown_status, state, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?7, '', 'pending', ?6)
                 ON CONFLICT(platform, account_id, conversation_id, action_id) DO UPDATE SET
                   message_id = CASE WHEN sends_at_local = excluded.sends_at_local
                                     THEN message_id ELSE NULL END,
                   state = CASE WHEN sends_at_local = excluded.sends_at_local AND state = 'live'
                                THEN 'live' ELSE 'pending' END,
                   sends_at_local = excluded.sends_at_local,
                   to_display = excluded.to_display,
                   updated_at_ms = excluded.updated_at_ms",
                params![platform, account, chat, action_id, sends_at_local, now_millis(), to_display],
            )?;
            Ok(())
        })?;
        self.schedule_notice(conversation, action_id)?
            .ok_or_else(|| StoreError::InvalidInput("schedule notice vanished".into()))
    }

    pub fn schedule_notice(
        &self,
        conversation: &SurfaceConversationRef,
        action_id: &str,
    ) -> StoreResult<Option<ScheduleNotice>> {
        let (platform, account, chat) = key(conversation);
        let raw = self.with_conn(|conn| {
            conn
                .query_row(
                    &format!(
                        "SELECT {COLUMNS} FROM surface_schedule_notices n
                         WHERE n.platform = ?1 AND n.account_id = ?2 AND n.conversation_id = ?3
                           AND n.action_id = ?4"
                    ),
                    params![platform, account, chat, action_id],
                    notice,
                )
                .optional()
                .map_err(Into::into)
        })?;
        raw.map(parse).transpose()
    }

    /// The notice's post was confirmed as `message_id`; it shows `scheduled`.
    pub fn mark_schedule_notice_posted(
        &self,
        conversation: &SurfaceConversationRef,
        action_id: &str,
        message_id: &str,
    ) -> StoreResult<()> {
        if message_id.trim().is_empty() {
            return Err(StoreError::InvalidInput("schedule notice needs a message id".into()));
        }
        let (platform, account, chat) = key(conversation);
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE surface_schedule_notices
                 SET message_id = ?5, shown_status = 'scheduled', state = 'live', updated_at_ms = ?6
                 WHERE platform = ?1 AND account_id = ?2 AND conversation_id = ?3 AND action_id = ?4",
                params![platform, account, chat, action_id, message_id, now_millis()],
            )?;
            Ok(())
        })
    }

    /// The notice now shows `status`; `settled` once the action left
    /// `scheduled` (nothing more will be said about it).
    pub fn mark_schedule_notice_shown(
        &self,
        conversation: &SurfaceConversationRef,
        action_id: &str,
        status: &str,
        state: ScheduleNoticeState,
    ) -> StoreResult<()> {
        let (platform, account, chat) = key(conversation);
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE surface_schedule_notices
                 SET shown_status = ?5, state = ?6, updated_at_ms = ?7
                 WHERE platform = ?1 AND account_id = ?2 AND conversation_id = ?3 AND action_id = ?4",
                params![platform, account, chat, action_id, status, state.as_str(), now_millis()],
            )?;
            Ok(())
        })
    }

    /// Every `pending` or `live` notice on `platform`, with its action's
    /// current status, oldest first.
    pub fn open_schedule_notices(
        &self,
        platform: &SurfacePlatform,
    ) -> StoreResult<Vec<OpenScheduleNotice>> {
        let rows = self.with_conn(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS}, a.status FROM surface_schedule_notices n
                 LEFT JOIN actions a ON a.id = n.action_id
                 WHERE n.platform = ?1 AND n.state IN ('pending', 'live')
                 ORDER BY n.updated_at_ms ASC, n.action_id ASC"
            ))?;
            let rows = stmt
                .query_map(params![platform.as_str()], |r| Ok((notice(r)?, r.get::<_, Option<String>>(9)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })?;
        rows.into_iter()
            .map(|(raw, action_status)| Ok(OpenScheduleNotice { notice: parse(raw)?, action_status }))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conversation() -> SurfaceConversationRef {
        let account =
            SurfaceAccountRef::new(SurfacePlatform::new("whatsapp").unwrap(), "control").unwrap();
        SurfaceConversationRef::new(account, "12025550111@s.whatsapp.net", None).unwrap()
    }

    #[test]
    fn a_notice_is_owed_until_its_post_is_confirmed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let chat = conversation();
        let armed = store.arm_schedule_notice(&chat, "action-1", "Tue 10:00", "contact@example.com").unwrap();
        assert_eq!(armed.state, ScheduleNoticeState::Pending);
        assert_eq!(armed.message_id, None);
        assert_eq!(armed.to_display, "contact@example.com");
        let open = store.open_schedule_notices(chat.account().platform()).unwrap();
        assert_eq!(open.len(), 1);

        store.mark_schedule_notice_posted(&chat, "action-1", "notice-1").unwrap();
        // Re-arming the same time (a retried schedule) leaves the post alone.
        let again = store.arm_schedule_notice(&chat, "action-1", "Tue 10:00", "contact@example.com").unwrap();
        assert_eq!(again.state, ScheduleNoticeState::Live);
        assert_eq!(again.message_id.as_deref(), Some("notice-1"));
        assert_eq!(again.shown_status, "scheduled");

        // A reschedule owes a new notice.
        let moved = store.arm_schedule_notice(&chat, "action-1", "Wed 09:00", "contact@example.com").unwrap();
        assert_eq!(moved.state, ScheduleNoticeState::Pending);
        assert_eq!(moved.message_id, None);
    }

    #[test]
    fn settled_notices_leave_the_sweep_and_never_touch_approval_cards() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("db")).unwrap();
        let chat = conversation();
        store.arm_schedule_notice(&chat, "action-1", "Tue 10:00", "contact@example.com").unwrap();
        store.mark_schedule_notice_posted(&chat, "action-1", "notice-1").unwrap();
        assert!(store.live_approval_cards(chat.account().platform()).unwrap().is_empty());
        store
            .mark_schedule_notice_shown(&chat, "action-1", "sent", ScheduleNoticeState::Settled)
            .unwrap();
        assert!(store.open_schedule_notices(chat.account().platform()).unwrap().is_empty());
    }
}
