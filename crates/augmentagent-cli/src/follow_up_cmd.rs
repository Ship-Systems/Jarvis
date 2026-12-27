//! `augmentagent follow-up` (#3675): the owner's controls for follow-ups, and
//! the mailbox search the reminder runner uses. When and whether to remind is
//! decided in `augmentagent_proactive::follow_ups`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use augmentagent_approval_discord::timeparse;
use augmentagent_channel_email::gmail::GmailApi;
use augmentagent_channel_email::outbound::parse_rfc2822_or_ms;
use augmentagent_proactive::follow_ups::{AccountCheck, FoundMail, ReplySearch};
use augmentagent_store::follow_ups::{FollowUpStatus, NewFollowUp};
use augmentagent_store::Store;
use augmentagent_wiki::crm_contacts::{load_contacts, resolve, Resolved};
use chrono::{Duration, NaiveDate, TimeZone};
use clap::Subcommand;

/// Follow-ups are due at this hour, the owner's time.
const DUE_HOUR: u32 = 9;
const MAX_DAYS: i64 = 366;
/// Enough that a few automatic replies cannot hide a real one.
const SEARCH_LIMIT: u32 = 20;

#[derive(Subcommand, Debug, Clone)]
pub enum FollowUpOp {
    /// Remind me about someone unless they reply first.
    Add {
        /// Name or page slug, as `/crm who` takes it.
        person: String,
        /// How long from today: 3d or 2w. Due at 09:00 that day.
        #[arg(long = "in", value_name = "3d|2w", conflicts_with = "on", required_unless_present = "on")]
        in_: Option<String>,
        /// The day to be reminded, at 09:00.
        #[arg(long, value_name = "YYYY-MM-DD")]
        on: Option<String>,
        /// Shown with the reminder; at most 200 characters.
        #[arg(long, default_value = "")]
        note: String,
    },
    /// Open follow-ups, soonest first.
    List,
    /// Cancel an open follow-up.
    Cancel { id: String },
}

/// Told to the chat agent together with [`grants`].
pub const PROMPT_NOTE: &str = "\n\n## Follow-up reminders\n\n\
`augmentagent follow-up` reminds the owner to chase someone unless they reply first. Use it for \
\"remind me about Sam in 3 days if he doesn't reply\"; use `loop` for any other schedule.\n\
- `augmentagent follow-up add \"<person>\" --in 3d [--note \"<text>\"]` (or `--in 2w`, or `--on YYYY-MM-DD`), \
due at 09:00 the owner's time\n\
- `augmentagent follow-up list`, `augmentagent follow-up cancel <id>`\n\n\
Tell the owner the name and due time it prints. If the name matches several people, ask which one; never pick.\n";

/// The chat agent may run these commands only in the owner's own
/// conversation, where it may also see conversation history.
pub fn grants(owner_conversation: bool, bin: &Path) -> Vec<String> {
    if !owner_conversation {
        return Vec::new();
    }
    ["augmentagent".to_string(), bin.display().to_string()]
        .into_iter()
        .map(|bin| format!("Bash({bin} follow-up *)"))
        .collect()
}

/// 09:00 in `zone` on the day `in_` or `on` names, in the future.
fn due_at(
    in_: Option<&str>,
    on: Option<&str>,
    now_ms: i64,
    zone: chrono_tz::Tz,
) -> Result<i64> {
    let today = timeparse::at_in(now_ms, &zone).date_naive();
    let day = match (in_, on) {
        (Some(text), None) => {
            let bad = || format!("`{text}` is not a time from now; use 3d or 2w");
            let text = text.trim();
            let (count, unit) = text.split_at(text.len() - text.chars().last().map_or(0, char::len_utf8));
            let days = match unit {
                "d" | "D" => 1,
                "w" | "W" => 7,
                _ => anyhow::bail!(bad()),
            } * count.parse::<u16>().with_context(bad)? as i64;
            anyhow::ensure!(days > 0, bad());
            anyhow::ensure!(days <= MAX_DAYS, "a follow-up can be at most a year away");
            today + Duration::days(days)
        }
        (None, Some(text)) => NaiveDate::parse_from_str(text.trim(), "%Y-%m-%d")
            .with_context(|| format!("`{text}` is not a date; use YYYY-MM-DD"))?,
        _ => anyhow::bail!("say when: --in 3d or --on 2026-05-04"),
    };
    let wall = day.and_hms_opt(DUE_HOUR, 0, 0).context("invalid date")?;
    // 09:00 exists on every day in practice; if a zone skips it, an hour later does.
    let due = zone
        .from_local_datetime(&wall)
        .earliest()
        .or_else(|| zone.from_local_datetime(&(wall + Duration::hours(1))).earliest())
        .context("that time does not exist in your time zone")?
        .timestamp_millis();
    anyhow::ensure!(due > now_ms, "{day} at 09:00 has already passed");
    anyhow::ensure!(
        day <= today + Duration::days(MAX_DAYS),
        "a follow-up can be at most a year away"
    );
    Ok(due)
}

pub fn run(op: &FollowUpOp, store: &Store, wiki_dir: Option<&Path>) -> Result<()> {
    let wiki = wiki_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("WIKI_ROOT").map(PathBuf::from));
    let now_ms = chrono::Utc::now().timestamp_millis();
    println!(
        "{}",
        execute(op, store, wiki.as_deref(), now_ms, timeparse::owner_zone())?
    );
    Ok(())
}

fn execute(
    op: &FollowUpOp,
    store: &Store,
    wiki: Option<&Path>,
    now_ms: i64,
    zone: chrono_tz::Tz,
) -> Result<String> {
    let when = |ms| timeparse::at_in(ms, &zone).format("%a %b %-d, %Y at %-I:%M %p %Z");
    match op {
        FollowUpOp::Add { person, in_, on, note } => {
            let wiki = wiki.context("no wiki directory: pass --wiki-dir or set WIKI_ROOT")?;
            let due_at_ms = due_at(in_.as_deref(), on.as_deref(), now_ms, zone)?;
            let people = load_contacts(&wiki.join("people"));
            let found = match resolve(&people, person) {
                Resolved::One(c) => c,
                Resolved::None => anyhow::bail!("No one in the CRM matches `{person}`."),
                Resolved::Many(many) => {
                    let names: Vec<_> = many.iter().map(|c| format!("- {} ({})", c.name, c.slug)).collect();
                    anyhow::bail!(
                        "`{person}` matches {} people; nothing was saved. Be more specific:\n{}",
                        many.len(),
                        names.join("\n")
                    )
                }
            };
            let saved = store.create_follow_up(
                NewFollowUp { person_key: &found.slug, person_name: &found.name, note, due_at_ms },
                now_ms,
            )?;
            let mut out = format!(
                "I'll remind you about {} on {} unless they reply first.\nid: {}",
                saved.person_name,
                when(saved.due_at_ms),
                saved.id
            );
            if saved.handles.is_empty() {
                out.push_str("\nNo address or number is known for them, so replies can't be detected.");
            }
            Ok(out)
        }
        FollowUpOp::List => {
            let open = store.open_follow_ups(None)?;
            if open.is_empty() {
                return Ok("No open follow-ups.".into());
            }
            Ok(open
                .iter()
                .map(|f| {
                    let note = if f.note.is_empty() { String::new() } else { format!("  {}", f.note) };
                    format!("{}  {}  {}{note}", f.id, when(f.due_at_ms), f.person_name)
                })
                .collect::<Vec<_>>()
                .join("\n"))
        }
        FollowUpOp::Cancel { id } => {
            let id = id.trim();
            let found = store.follow_up(id)?.with_context(|| format!("no follow-up has the id `{id}`"))?;
            anyhow::ensure!(
                store.close_follow_up(id, FollowUpStatus::Cancelled, now_ms)?,
                "that follow-up is already closed"
            );
            Ok(format!("Cancelled the follow-up with {}.", found.person_name))
        }
    }
}

/// Searches every active Gmail account, read mail included.
pub struct GmailReplySearch<G> {
    pub store: Arc<Store>,
    pub gmail: Arc<G>,
}

#[async_trait]
impl<G: GmailApi + 'static> ReplySearch for GmailReplySearch<G> {
    async fn mail_from(&self, addresses: &[String], since_ms: i64) -> Vec<AccountCheck> {
        let accounts = match self.store.get_active_gmail_accounts() {
            Ok(accounts) if !accounts.is_empty() => accounts,
            Ok(_) => return NoMailbox.mail_from(addresses, since_ms).await,
            Err(e) => {
                return vec![AccountCheck { account: "your email".into(), found: Err(e.to_string()) }]
            }
        };
        let query = format!("from:({}) after:{}", addresses.join(" OR "), since_ms / 1000);
        let mut checks = Vec::with_capacity(accounts.len());
        for account in accounts {
            let found = self
                .gmail
                .fetch_with_query(&account.entity_id, &query, SEARCH_LIMIT)
                .await
                .map(|mails| {
                    mails
                        .into_iter()
                        .map(|m| FoundMail {
                            at_ms: match parse_rfc2822_or_ms(&m.date) {
                                // Unreadable date: the query already says it is later.
                                0 => since_ms + 1,
                                at => at,
                            },
                            subject: m.subject,
                        })
                        .collect()
                })
                .map_err(|e| e.to_string());
            checks.push(AccountCheck { account: account.email, found });
        }
        checks
    }
}

/// No Gmail is connected, so no mailbox can be checked. It answers as one
/// failed account: the reminder must not claim there was no reply.
pub struct NoMailbox;

#[async_trait]
impl ReplySearch for NoMailbox {
    async fn mail_from(&self, _: &[String], _: i64) -> Vec<AccountCheck> {
        vec![AccountCheck {
            account: "your email".into(),
            found: Err("no Gmail connection".into()),
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use augmentagent_channel_email::gmail::GmailError;
    use augmentagent_store::Email;
    use std::sync::Mutex;

    const NEW_YORK: chrono_tz::Tz = chrono_tz::America::New_York;

    fn ms(text: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(text)
            .unwrap()
            .timestamp_millis()
    }

    /// Two Robins and one Casey; Casey has a known email.
    fn fixture() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let people = dir.path().join("wiki/people");
        std::fs::create_dir_all(&people).unwrap();
        for (slug, name) in [
            ("robin-vale", "Robin Vale"),
            ("robin-marsh", "Robin Marsh"),
            ("casey-lane", "Casey Lane"),
            ("avery-stone", "Avery Stone"),
        ] {
            std::fs::write(
                people.join(format!("{slug}.md")),
                format!("---\nkind: person\nname: {name}\n---\n\n# {name}\n"),
            )
            .unwrap();
        }
        let store = Store::open(dir.path().join("agent.db")).unwrap();
        store
            .with_conn(|c| {
                c.execute(
                    "INSERT INTO message_people(handle, person_key) VALUES ('email:casey@example.com', 'casey-lane')",
                    [],
                )
            })
            .unwrap();
        (dir, store)
    }

    fn add(person: &str, in_: Option<&str>, on: Option<&str>, note: &str) -> FollowUpOp {
        FollowUpOp::Add {
            person: person.into(),
            in_: in_.map(Into::into),
            on: on.map(Into::into),
            note: note.into(),
        }
    }

    fn go(op: &FollowUpOp, dir: &tempfile::TempDir, store: &Store, now: &str) -> Result<String> {
        execute(op, store, Some(&dir.path().join("wiki")), ms(now), NEW_YORK)
    }

    #[test]
    fn add_resolves_the_person_and_prints_the_due_time() {
        let (dir, store) = fixture();
        let op = add("Casey Lane", Some("3d"), None, "the deposit");
        let out = go(&op, &dir, &store, "2026-05-01T22:30:00-04:00").unwrap();
        let saved = store.open_follow_ups(None).unwrap().remove(0);
        assert_eq!((saved.person_key.as_str(), saved.note.as_str()), ("casey-lane", "the deposit"));
        assert_eq!(saved.due_at_ms, ms("2026-05-04T09:00:00-04:00"), "the third day from today");
        assert!(out.contains("Casey Lane") && out.contains(&saved.id), "{out}");
        assert!(out.contains("Mon May 4, 2026 at 9:00 AM EDT"), "{out}");
        assert!(!out.contains("can't be detected"), "{out}");

        // Someone with no known handle: say that a reply will go unnoticed.
        let out = go(&add("avery", Some("2w"), None, ""), &dir, &store, "2026-05-01T12:00:00-04:00").unwrap();
        assert!(out.contains("replies can't be detected"), "{out}");
    }

    #[test]
    fn ambiguous_name_creates_nothing() {
        let (dir, store) = fixture();
        let now = "2026-05-01T12:00:00-04:00";
        let many = go(&add("Robin", Some("3d"), None, ""), &dir, &store, now).unwrap_err().to_string();
        assert!(many.contains("robin-vale") && many.contains("robin-marsh"), "{many}");
        let none = go(&add("Nobody Here", Some("3d"), None, ""), &dir, &store, now).unwrap_err().to_string();
        assert!(none.contains("Nobody Here"), "{none}");
        assert!(store.open_follow_ups(None).unwrap().is_empty());
        let no_wiki = execute(&add("Casey", Some("3d"), None, ""), &store, None, ms(now), NEW_YORK);
        assert!(no_wiki.unwrap_err().to_string().contains("WIKI_ROOT"));
    }

    #[test]
    fn past_or_unreadable_date_is_rejected() {
        let (dir, store) = fixture();
        let now = "2026-05-01T12:00:00-04:00";
        for (in_, on) in [
            (Some("0d"), None),
            (Some("-3d"), None),
            (Some("3"), None),
            (Some("soon"), None),
            (Some("3é"), None),
            (Some(""), None),
            (Some("400d"), None),
            (None, Some("2026-04-30")),
            (None, Some("2026-05-01")), // 09:00 today has passed
            (None, Some("2026-02-30")),
            (None, Some("next week")),
            (None, Some("2099-01-01")),
            (None, None),
        ] {
            let op = add("Casey", in_, on, "");
            assert!(go(&op, &dir, &store, now).is_err(), "{in_:?} {on:?}");
        }
        assert!(store.open_follow_ups(None).unwrap().is_empty());
    }

    #[test]
    fn on_date_uses_the_owner_time_zone() {
        // Clocks go forward on March 8, 2026 and back on November 1.
        let before = ms("2026-03-06T12:00:00-05:00");
        assert_eq!(due_at(None, Some("2026-03-07"), before, NEW_YORK).unwrap(), ms("2026-03-07T09:00:00-05:00"));
        assert_eq!(due_at(None, Some("2026-03-09"), before, NEW_YORK).unwrap(), ms("2026-03-09T09:00:00-04:00"));
        assert_eq!(due_at(Some("3d"), None, before, NEW_YORK).unwrap(), ms("2026-03-09T09:00:00-04:00"));
        let autumn = ms("2026-10-30T12:00:00-04:00");
        assert_eq!(due_at(Some("1w"), None, autumn, NEW_YORK).unwrap(), ms("2026-11-06T09:00:00-05:00"));
        // "Today" is the owner's: it is already the 2nd in UTC.
        let late = ms("2026-05-01T22:00:00-04:00");
        assert_eq!(due_at(Some("1d"), None, late, NEW_YORK).unwrap(), ms("2026-05-02T09:00:00-04:00"));
    }

    #[test]
    fn cancel_closes_an_open_follow_up_only() {
        let (dir, store) = fixture();
        let now = "2026-05-01T12:00:00-04:00";
        assert!(go(&FollowUpOp::List, &dir, &store, now).unwrap().contains("No open follow-ups"));
        go(&add("Casey", Some("3d"), None, "deposit"), &dir, &store, now).unwrap();
        let id = store.open_follow_ups(None).unwrap()[0].id.clone();
        let list = go(&FollowUpOp::List, &dir, &store, now).unwrap();
        assert!(list.contains(&id) && list.contains("Casey Lane") && list.contains("deposit"), "{list}");
        let cancel = FollowUpOp::Cancel { id: id.clone() };
        assert!(go(&cancel, &dir, &store, now).unwrap().contains("Casey Lane"));
        assert_eq!(store.follow_up(&id).unwrap().unwrap().status, FollowUpStatus::Cancelled);
        assert!(go(&cancel, &dir, &store, now).is_err(), "already closed");
        assert!(go(&FollowUpOp::Cancel { id: "nope".into() }, &dir, &store, now).is_err());
    }

    #[test]
    fn commands_are_not_granted_outside_the_owner_conversation() {
        let bin = Path::new("/srv/jarvis/target/release/augmentagent");
        assert!(grants(false, bin).is_empty());
        assert_eq!(
            grants(true, bin),
            [
                "Bash(augmentagent follow-up *)",
                "Bash(/srv/jarvis/target/release/augmentagent follow-up *)",
            ]
        );
        // The standing chat grants must not include it by another route.
        let opts = augmentagent_channel_core::reasoner::ask_opts("/w".into(), "/r".into());
        assert!(!opts.allowed_tools.iter().any(|t| t.contains("follow-up")));
    }

    #[derive(Default)]
    struct Mailbox {
        asked: Mutex<Vec<(String, String)>>,
    }
    #[async_trait]
    impl GmailApi for Mailbox {
        async fn fetch_unread(&self, _: &str, _: u32) -> Result<Vec<Email>, GmailError> {
            panic!("read mail counts too")
        }
        async fn fetch_with_query(&self, entity: &str, query: &str, _: u32) -> Result<Vec<Email>, GmailError> {
            self.asked.lock().unwrap().push((entity.into(), query.into()));
            if entity == "broken" {
                return Err(GmailError::Composio { message: "signed out".into() });
            }
            Ok(vec![Email {
                attachments: Vec::new(),
                to: String::new(),
                cc: String::new(),
                message_id: "m1".into(),
                thread_id: None,
                from: "casey@example.com".into(),
                subject: "Re: deposit".into(),
                body: String::new(),
                date: "2026-05-02T10:00:00Z".into(),
                account_entity_id: None,
                platform: "gmail".into(),
                kind: "dm".into(),
            }])
        }
        async fn create_draft(&self, _: &str, _: &str, _: &str, _: &str, _: Option<&str>) -> Result<String, GmailError> {
            unreachable!()
        }
        async fn send_draft(&self, _: &str, _: &str) -> Result<Option<String>, GmailError> {
            unreachable!()
        }
        async fn delete_draft(&self, _: &str, _: &str) -> Result<(), GmailError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn every_active_mailbox_is_searched_and_failures_are_kept() {
        let (_dir, store) = fixture();
        let store = Arc::new(store);
        store
            .with_conn(|c| {
                c.execute_batch(
                    "INSERT INTO gmail_accounts(id, connectionId, email, entityId, active, createdAt) VALUES
                       ('a', 'a', 'one@example.com', 'ok', 1, 0),
                       ('b', 'b', 'two@example.com', 'broken', 1, 0),
                       ('c', 'c', 'old@example.com', 'off', 0, 0);",
                )
            })
            .unwrap();
        let gmail = Arc::new(Mailbox::default());
        let search = GmailReplySearch { store, gmail: gmail.clone() };
        let to = ["casey@example.com".to_string(), "c.lane@example.org".to_string()];
        let checks = search.mail_from(&to, 1_777_000_000_999).await;
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].account, "one@example.com");
        assert_eq!(
            checks[0].found.as_ref().unwrap(),
            &[FoundMail { subject: "Re: deposit".into(), at_ms: ms("2026-05-02T10:00:00Z") }]
        );
        assert_eq!(checks[1].account, "two@example.com");
        assert!(checks[1].found.is_err());
        let asked = gmail.asked.lock().unwrap()[0].1.clone();
        assert_eq!(asked, "from:(casey@example.com OR c.lane@example.org) after:1777000000");
    }
}
