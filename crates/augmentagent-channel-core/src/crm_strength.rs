use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use augmentagent_store::{CrmStrengthRow, Store, NEVER_HEARD_DAYS};
use augmentagent_wiki::crm_contacts::Strength;
use augmentagent_wiki::person_save::save_person_page_locked;
use augmentagent_wiki::{IdentityIndex, WikiLayout};
use serde::Serialize;
use tracing::{info, warn};
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

const W_VOLUME: f64 = 40.0;
const W_RECENCY: f64 = 25.0;
const W_BALANCE: f64 = 15.0;
const W_CHANNELS: f64 = 10.0;
const W_GROUPS: f64 = 10.0;
const VOLUME_FULL: f64 = 500.0;
const RECENCY_HALF_LIFE_DAYS: f64 = 90.0;
const CHANNELS_FULL: f64 = 3.0;
const GROUPS_FULL: f64 = 5.0;

#[derive(Debug, Clone)]
pub struct ScoreRunOpts {
    pub apply: bool,
    pub window_days: i64,
}

impl Default for ScoreRunOpts {
    fn default() -> Self {
        Self {
            apply: false,
            window_days: 365,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tally {
    pub dm_in: i64,
    pub dm_out: i64,
    pub email: i64,
    pub group_msgs: i64,
    pub shared_groups: i64,
    pub channels: Vec<String>,
    /// Days since their newest 1:1 message or held meeting, over all time;
    /// [`NEVER_HEARD_DAYS`] when the store holds neither.
    pub days_since_their_last: i64,
    /// Days the owner has owed a reply, rounded up; 0 when nothing is owed.
    pub unanswered_days: i64,
}

/// An empty tally is a person nothing is known about, not one heard from
/// today: `days_since_their_last` starts at [`NEVER_HEARD_DAYS`].
impl Default for Tally {
    fn default() -> Self {
        Self {
            dm_in: 0,
            dm_out: 0,
            email: 0,
            group_msgs: 0,
            shared_groups: 0,
            channels: Vec::new(),
            days_since_their_last: NEVER_HEARD_DAYS,
            unanswered_days: 0,
        }
    }
}

impl Tally {
    pub fn msgs_365d(&self) -> i64 {
        self.dm_in + self.dm_out + self.email + self.group_msgs
    }

    /// DM balance 0-1 (a monologue scores 0); `None` without DMs.
    pub fn responsiveness(&self) -> Option<f64> {
        let hi = self.dm_in.max(self.dm_out);
        (hi > 0).then(|| self.dm_in.min(self.dm_out) as f64 / hi as f64)
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// The D2 formula: volume, recency, DM balance, channel breadth and shared
/// groups, each capped at its weight.
pub fn score(t: &Tally) -> f64 {
    let direct = (t.dm_in + t.dm_out + t.email) as f64;
    let volume = W_VOLUME * ((1.0 + direct).ln() / (1.0 + VOLUME_FULL).ln()).min(1.0);
    let recency = if t.days_since_their_last >= NEVER_HEARD_DAYS {
        0.0
    } else {
        let decay = t.days_since_their_last.max(0) as f64 / RECENCY_HALF_LIFE_DAYS;
        W_RECENCY * 0.5_f64.powf(decay)
    };
    let balance = W_BALANCE * t.responsiveness().unwrap_or(0.0);
    let channels = W_CHANNELS * (t.channels.len() as f64 / CHANNELS_FULL).min(1.0);
    let groups = W_GROUPS * (t.shared_groups as f64 / GROUPS_FULL).min(1.0);
    round1((volume + recency + balance + channels + groups).clamp(0.0, 100.0))
}

/// The page's mirror of a scored tally.
pub fn snapshot(t: &Tally, today: &str) -> Strength {
    Strength {
        score: score(t).round(),
        computed: Some(today.to_string()),
        msgs_365d: Some(t.msgs_365d()),
        days_since_last: (t.days_since_their_last < NEVER_HEARD_DAYS)
            .then_some(t.days_since_their_last),
        channels: t.channels.clone(),
    }
}

fn row(person_key: &str, t: &Tally, now_ms: i64) -> CrmStrengthRow {
    CrmStrengthRow {
        person_key: person_key.to_string(),
        score: score(t),
        msgs_365d: t.msgs_365d(),
        dm: t.dm_in + t.dm_out,
        email: t.email,
        group_msgs: t.group_msgs,
        shared_groups: t.shared_groups,
        days_since_their_last: t.days_since_their_last,
        responsiveness: t.responsiveness(),
        unanswered_days: t.unanswered_days,
        channels: t.channels.clone(),
        computed_ms: now_ms,
    }
}

/// The person a row belongs to: the counterpart of the owner's own message,
/// else the sender.
const PERSON_JOIN: &str = "JOIN message_people mp ON mp.handle = \
     CASE WHEN mi.from_me = 1 THEN mi.counterpart_handle ELSE mi.sender_handle END";

/// Whole days between `ms` and `now_ms`, never the "unknown" marker.
fn days_since(ms: i64, now_ms: i64) -> i64 {
    ((now_ms - ms).max(0) / DAY_MS).min(NEVER_HEARD_DAYS - 1)
}

/// One tally per person with a message in the window or who was ever heard
/// from, across every platform. Last contact comes from
/// [`augmentagent_store::last_contact`].
pub fn tallies(
    store: &Store,
    now_ms: i64,
    window_days: i64,
) -> anyhow::Result<BTreeMap<String, Tally>> {
    let since = now_ms - window_days * DAY_MS;
    let mut out: BTreeMap<String, Tally> = BTreeMap::new();
    let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut channels: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    store.with_conn(|c| {
        let mut stmt = c.prepare(&format!(
            "SELECT mp.person_key, mi.platform, mi.conv_kind, mi.conversation_id, mi.from_me \
             FROM message_index mi {PERSON_JOIN} \
             WHERE mi.ts_ms >= ?1 AND mi.conv_kind IN ('dm', 'email', 'group', 'channel')"
        ))?;
        let mut rows = stmt.query([since])?;
        while let Some(r) = rows.next()? {
            let key: String = r.get(0)?;
            let platform: String = r.get(1)?;
            let kind: String = r.get(2)?;
            let conversation: String = r.get(3)?;
            let from_me: i64 = r.get(4)?;
            let t = out.entry(key.clone()).or_default();
            match kind.as_str() {
                "dm" if from_me == 1 => t.dm_out += 1,
                "dm" => t.dm_in += 1,
                "email" => t.email += 1,
                _ => {
                    t.group_msgs += 1;
                    groups.entry(key.clone()).or_default().insert(conversation);
                }
            }
            channels.entry(key).or_default().insert(platform);
        }
        Ok(())
    })?;

    // Recency spans all of history: a contact last heard from two years ago is
    // quiet, not unknown, so they need a tally even with nothing in the window.
    let last = store.last_contacts(now_ms)?;
    for (key, contact) in &last {
        if contact.heard_from().is_some() {
            out.entry(key.clone()).or_default();
        }
    }

    for (key, t) in out.iter_mut() {
        let contact = last.get(key).copied().unwrap_or_default();
        t.days_since_their_last = contact
            .heard_from()
            .map_or(NEVER_HEARD_DAYS, |ms| days_since(ms, now_ms));
        t.unanswered_days = contact
            .unanswered_since()
            .map_or(0, |ms| days_since(ms - (DAY_MS - 1), now_ms).max(1));
        t.shared_groups = groups.get(key).map_or(0, |g| g.len()) as i64;
        t.channels = channels
            .get(key)
            .map(|c| c.iter().cloned().collect())
            .unwrap_or_default();
    }
    Ok(out)
}

/// What the run did. Slugs and counts only; printed by the CLI and appended
/// to the nightly log.
#[derive(Debug, Default, Clone, Serialize, PartialEq)]
pub struct ScoreRunReport {
    pub dry_run: bool,
    /// People scored; the rows `crm_strength` holds after an `--apply` run.
    pub scored: usize,
    pub pages_written: usize,
    pub pages_unchanged: usize,
    /// Pages left out of the view (`crm_exclude:`).
    pub excluded: usize,
}

fn excluded(page: &str) -> bool {
    let front = page
        .strip_prefix("---\n")
        .and_then(|after| after.find("\n---").map(|end| &after[..end]))
        .unwrap_or("");
    // crm_exclude marks the owner's own pages, bots and services.
    front.lines().any(|line| {
        let Some((key, value)) = line.split_once(':') else {
            return false;
        };
        key.trim() == "crm_exclude"
            && matches!(
                value.trim().split_whitespace().next(),
                Some("true" | "True" | "TRUE")
            )
    })
}

/// One full run: tally, score, materialize, mirror (when `opts.apply`).
pub async fn run(
    store: &Store,
    wiki_root: &Path,
    opts: &ScoreRunOpts,
    now_ms: i64,
    today: &str,
) -> anyhow::Result<ScoreRunReport> {
    let tallies = tallies(store, now_ms, opts.window_days)?;
    let index = IdentityIndex::build(&WikiLayout::new(wiki_root))?;
    let mut report = ScoreRunReport {
        dry_run: !opts.apply,
        ..Default::default()
    };
    let mut rows = Vec::new();
    let mut pages: Vec<(PathBuf, Strength)> = Vec::new();
    for page in index.pages() {
        let Some(t) = tallies.get(&page.slug) else {
            continue;
        };
        let Ok(raw) = std::fs::read_to_string(&page.path) else {
            warn!(slug = %page.slug, "crm score: page unreadable");
            continue;
        };
        if excluded(&raw) {
            report.excluded += 1;
            continue;
        }
        rows.push(row(&page.slug, t, now_ms));
        pages.push((page.path.clone(), snapshot(t, today)));
    }
    report.scored = rows.len();
    if opts.apply {
        store.replace_crm_strength(&rows)?;
        for (path, snap) in pages {
            let target = path.clone();
            let saved = augmentagent_wiki::with_page_lock(&path, move || async move {
                // Re-read under the lock: an ingest may have edited the page.
                let fresh = std::fs::read_to_string(&target)?;
                match augmentagent_wiki::strength::apply(&fresh, &snap) {
                    Some(next) => {
                        Ok(save_person_page_locked(&target, Some(&fresh), &next, false).map(|()| true))
                    }
                    None => Ok(Ok(false)),
                }
            })
            .await?;
            match saved {
                Ok(true) => report.pages_written += 1,
                Ok(false) => report.pages_unchanged += 1,
                Err(e) if e.is_page_specific() => {
                    warn!(page = ?path.file_stem(), problem = %e, "crm score: page skipped");
                    report.pages_unchanged += 1;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    info!(
        scored = report.scored,
        pages_written = report.pages_written,
        dry_run = report.dry_run,
        "crm score: done"
    );
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn score_uses_all_relationship_signals() {
        let strong = Tally {
            dm_in: 250,
            dm_out: 250,
            shared_groups: 5,
            channels: vec!["imessage".into(), "email".into(), "chat".into()],
            days_since_their_last: 0,
            ..Tally::default()
        };
        assert_eq!(score(&strong), 100.0);
        assert!(score(&Tally::default()) < score(&strong));
    }

    const NOW: i64 = 1_800_000_000_000;
    const DAY: i64 = DAY_MS;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("t.db")).unwrap();
        (dir, store)
    }

    fn person(store: &Store, handle: &str, key: &str) {
        store
            .with_conn(|c| {
                c.execute("INSERT INTO message_people(handle, person_key) VALUES (?1, ?2)", [handle, key])
            })
            .unwrap();
    }

    /// `(platform, kind, conversation, handle)`: from them, or to them when
    /// `from_me`. Gmail rows carry no counterpart, as the extractor writes them.
    fn message(store: &Store, at: (&str, &str, &str, &str), from_me: bool, ts_ms: i64) {
        let (platform, kind, conversation, handle) = at;
        let sender = if from_me { "me" } else { handle };
        let counterpart = (platform != "gmail").then_some(handle);
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO message_index(message_id, platform, conv_kind, conversation_id, \
                     sender_handle, counterpart_handle, from_me, ts_ms, has_attachment, extractor_version) \
                     SELECT 'm' || COUNT(*), ?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 4 FROM message_index",
                    augmentagent_store::rusqlite::params![
                        platform, kind, conversation, sender, counterpart, from_me, ts_ms
                    ],
                )
            })
            .unwrap();
    }

    fn tally_of(store: &Store, key: &str) -> Tally {
        tallies(store, NOW, 365).unwrap().remove(key).expect("a row")
    }

    const SAM: (&str, &str, &str, &str) = ("gmail", "email", "thread-1", "email:sam@example.com");
    const ARI: (&str, &str, &str, &str) =
        ("imessage", "dm", "imessage:+15550000001", "phone:+15550000001");

    #[test]
    fn answered_email_is_not_awaiting_reply() {
        let (_d, store) = store();
        person(&store, SAM.3, "sam");
        message(&store, SAM, false, NOW - 10 * DAY);
        assert_eq!(tally_of(&store, "sam").unanswered_days, 10);
        store
            .record_outbound_thread_event("acct", "sent-1", Some(SAM.2), NOW - 9 * DAY)
            .unwrap();
        let t = tally_of(&store, "sam");
        assert_eq!((t.unanswered_days, t.days_since_their_last), (0, 10));
    }

    #[test]
    fn held_meeting_refreshes_recency() {
        let (_d, store) = store();
        person(&store, SAM.3, "sam");
        person(&store, "email:kit@example.com", "kit");
        message(&store, SAM, false, NOW - 100 * DAY);
        for handle in [SAM.3, "email:kit@example.com"] {
            message(&store, ("gcal", "meeting", "ev-1", handle), false, NOW - 2 * DAY);
            message(&store, ("gcal", "meeting", "ev-2", handle), false, NOW + 2 * DAY);
        }
        assert_eq!(tally_of(&store, "sam").days_since_their_last, 2);
        // Meetings only: recency, but no message volume and nothing owed.
        let kit = tally_of(&store, "kit");
        assert_eq!((kit.days_since_their_last, kit.msgs_365d(), kit.unanswered_days), (2, 0, 0));
        assert_eq!(snapshot(&kit, "2027-01-15").days_since_last, Some(2));
    }

    #[test]
    fn reply_owed_since_this_morning_is_one_day() {
        let (_d, store) = store();
        person(&store, ARI.3, "ari");
        message(&store, ARI, false, NOW - DAY / 4);
        let t = tally_of(&store, "ari");
        assert_eq!((t.unanswered_days, t.days_since_their_last), (1, 0));
    }

    #[test]
    fn person_last_heard_from_two_years_ago_keeps_a_row() {
        let (_d, store) = store();
        person(&store, ARI.3, "ari");
        message(&store, ARI, false, NOW - 730 * DAY);
        assert_eq!(tally_of(&store, "ari").days_since_their_last, 730);
        // Writing to someone who never answered makes no row of its own.
        person(&store, "email:kit@example.com", "kit");
        store.record_owner_sent("gmail", "kit@example.com", NOW - DAY).unwrap();
        assert!(!tallies(&store, NOW, 365).unwrap().contains_key("kit"));
    }

    /// The figures are what the previous last-message query gave.
    #[test]
    fn weights_and_volume_are_unchanged() {
        let (_d, store) = store();
        person(&store, ARI.3, "ari");
        for i in 0..6 {
            message(&store, ARI, i % 3 == 0, NOW - (90 + i) * DAY);
        }
        let t = tally_of(&store, "ari");
        assert_eq!(
            t,
            Tally {
                dm_in: 4,
                dm_out: 2,
                channels: vec!["imessage".into()],
                days_since_their_last: 91,
                ..Tally::default()
            }
        );
        assert_eq!(score(&t), 35.8);
    }
}
