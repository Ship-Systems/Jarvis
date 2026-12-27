//! Wiki page touches (#3094): which page Jarvis read, wrote or found in a
//! search, by which actor, and when. Feeds the dashboard's Brain view.
//!
//! Rows carry a wiki-relative path and a short actor code only, never message
//! text. Retention is bounded: every insert prunes rows older than 7 days.
use super::*;

/// How long a touch is kept.
pub const WIKI_TOUCH_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Kinds accepted by the `wiki_touches.kind` CHECK constraint.
pub const WIKI_TOUCH_KINDS: [&str; 3] = ["read", "write", "search_hit"];
const MAX_ACTOR_LEN: usize = 64;
const MAX_PATH_LEN: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WikiTouch {
    pub id: i64,
    pub path: String,
    pub kind: String,
    pub actor: String,
    pub at_ms: i64,
    /// The dashboard turn it was for, when known (#3647).
    pub turn_id: Option<String>,
}

pub(super) fn migrate(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS wiki_touches (
            id INTEGER PRIMARY KEY,
            path TEXT NOT NULL,
            kind TEXT NOT NULL CHECK(kind IN ('read','write','search_hit')),
            actor TEXT NOT NULL,
            at_ms INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS idx_wiki_touches_at ON wiki_touches(at_ms);",
    )?;
    let has_turn: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('wiki_touches') WHERE name = 'turn_id')",
        [],
        |r| r.get(0),
    )?;
    if !has_turn {
        conn.execute("ALTER TABLE wiki_touches ADD COLUMN turn_id TEXT", [])?;
    }
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_wiki_touches_turn ON wiki_touches(turn_id) WHERE turn_id IS NOT NULL",
        [],
    )?;
    Ok(())
}

impl Store {
    /// Record one touch now. Callers treat failures as best-effort.
    pub fn record_wiki_touch(&self, path: &str, kind: &str, actor: &str) -> StoreResult<()> {
        self.record_wiki_touch_at(path, kind, actor, now_millis())
    }

    /// Record one touch at `at_ms`, pruning rows older than the retention
    /// window relative to it.
    pub fn record_wiki_touch_at(
        &self,
        path: &str,
        kind: &str,
        actor: &str,
        at_ms: i64,
    ) -> StoreResult<()> {
        self.insert_wiki_touch(path, kind, actor, None, at_ms)
    }

    /// Record a touch made for the dashboard turn `turn_id`.
    pub fn record_turn_wiki_touch(
        &self,
        path: &str,
        kind: &str,
        actor: &str,
        turn_id: &str,
    ) -> StoreResult<()> {
        self.insert_wiki_touch(path, kind, actor, Some(turn_id), now_millis())
    }

    fn insert_wiki_touch(
        &self,
        path: &str,
        kind: &str,
        actor: &str,
        turn_id: Option<&str>,
        at_ms: i64,
    ) -> StoreResult<()> {
        if turn_id.is_some_and(|t| {
            t.is_empty() || t.len() > 80 || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        }) {
            return Err(StoreError::InvalidInput("wiki touch turn id".into()));
        }
        if !WIKI_TOUCH_KINDS.contains(&kind) {
            return Err(StoreError::InvalidInput(format!(
                "wiki touch kind `{kind}`"
            )));
        }
        if path.is_empty() || path.len() > MAX_PATH_LEN {
            return Err(StoreError::InvalidInput("wiki touch path length".into()));
        }
        if actor.is_empty() || actor.len() > MAX_ACTOR_LEN || actor.contains(char::is_whitespace) {
            return Err(StoreError::InvalidInput(
                "wiki touch actor must be a short code".into(),
            ));
        }
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO wiki_touches (path, kind, actor, at_ms, turn_id) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![path, kind, actor, at_ms, turn_id],
        )?;
        tx.execute(
            "DELETE FROM wiki_touches WHERE at_ms < ?1",
            params![at_ms.saturating_sub(WIKI_TOUCH_RETENTION_MS)],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Touches at or after `at_ms`, oldest first, at most `limit` rows.
    pub fn wiki_touches_since(&self, at_ms: i64, limit: usize) -> StoreResult<Vec<WikiTouch>> {
        let conn = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, path, kind, actor, at_ms, turn_id FROM wiki_touches
             WHERE at_ms >= ?1 ORDER BY at_ms, id LIMIT ?2",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt
            .query_map(params![at_ms, limit], |r| {
                Ok(WikiTouch {
                    id: r.get(0)?,
                    path: r.get(1)?,
                    kind: r.get(2)?,
                    actor: r.get(3)?,
                    at_ms: r.get(4)?,
                    turn_id: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
#[test]
fn records_and_prunes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("db")).unwrap();
    let day = 24 * 60 * 60 * 1000;
    let t0 = 1_000 * day;
    store
        .record_wiki_touch_at("people/sam.md", "read", "wiki_ask", t0)
        .unwrap();
    store
        .record_wiki_touch_at("projects/x.md", "search_hit", "loop:7", t0 + day)
        .unwrap();
    let all = store.wiki_touches_since(0, 10).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(
        (
            all[0].path.as_str(),
            all[0].kind.as_str(),
            all[0].actor.as_str(),
            all[0].at_ms
        ),
        ("people/sam.md", "read", "wiki_ask", t0)
    );
    assert_eq!(store.wiki_touches_since(t0 + 1, 10).unwrap().len(), 1);
    assert_eq!(store.wiki_touches_since(0, 1).unwrap().len(), 1);

    // Eight days later the first row falls out of the 7-day window; the
    // second (seven days old exactly) is kept.
    store
        .record_wiki_touch_at("threads/t.md", "write", "ingest", t0 + 8 * day)
        .unwrap();
    let kept: Vec<_> = store
        .wiki_touches_since(0, 10)
        .unwrap()
        .into_iter()
        .map(|t| t.path)
        .collect();
    assert_eq!(kept, ["projects/x.md", "threads/t.md"]);

    // Unknown kinds and message-like actors are refused.
    assert!(store.record_wiki_touch("a.md", "delete", "ingest").is_err());
    assert!(store
        .record_wiki_touch("a.md", "read", "hello there friend")
        .is_err());
    assert!(store
        .record_wiki_touch("a.md", "read", &"x".repeat(65))
        .is_err());
}

#[cfg(test)]
#[test]
fn touches_carry_their_turn_and_older_tables_still_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    drop(Store::open(&path).unwrap());
    // The table as it was before #3647, with a row in it.
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "DROP TABLE wiki_touches;
             CREATE TABLE wiki_touches (id INTEGER PRIMARY KEY, path TEXT NOT NULL,
                kind TEXT NOT NULL CHECK(kind IN ('read','write','search_hit')),
                actor TEXT NOT NULL, at_ms INTEGER NOT NULL);",
        )
        .unwrap();
        c.execute(
            "INSERT INTO wiki_touches(path, kind, actor, at_ms) VALUES ('a.md', 'read', 'ingest', ?1)",
            [now_millis()],
        )
        .unwrap();
    }
    let store = Store::open(&path).unwrap();
    store.record_turn_wiki_touch("b.md", "read", "wiki_ask", "turn-1").unwrap();
    store.record_wiki_touch("c.md", "read", "wiki_ask").unwrap();
    let turns: Vec<_> = store
        .wiki_touches_since(0, 10)
        .unwrap()
        .into_iter()
        .map(|t| (t.path, t.turn_id))
        .collect();
    assert_eq!(
        turns,
        [
            ("a.md".to_string(), None),
            ("b.md".to_string(), Some("turn-1".to_string())),
            ("c.md".to_string(), None),
        ]
    );
    for bad in ["", "a b", "x:y"] {
        assert!(store.record_turn_wiki_touch("b.md", "read", "wiki_ask", bad).is_err(), "{bad:?}");
    }
}
