//! Additive, offline-only owner repairs. Callers supply verified identifiers;
//! no organization membership or confirmation is inferred.
use super::{Store, StoreError, StoreResult};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RepairKey {
    pub id: String,
    pub version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxKey {
    pub platform: String,
    pub account: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelKey {
    pub mailbox: MailboxKey,
    pub channel: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepairScope {
    Person(String),
    Organization(String),
    Channel(ChannelKey),
    Mailbox(MailboxKey),
    Global,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepairEvent {
    Revise,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepairProvenance {
    Action { action_id: String, event: RepairEvent },
    OwnerEdit { edit_id: String },
}

/// Immutable content and confirmation for one exact version. Activation is
/// separate so disabling and re-enabling cannot silently edit confirmed text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedRepair {
    pub schema_version: u32,
    pub key: RepairKey,
    pub failure_type: String,
    pub repair: String,
    pub scope: RepairScope,
    pub provenance: RepairProvenance,
    pub confirmation: Option<String>,
    pub exception_to: Option<RepairKey>,
    pub unresolved_conflict: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum VerifiedIdentity {
    #[default]
    Unknown,
    Ambiguous,
    Verified(String),
}

#[derive(Debug, Clone, Default)]
pub struct RepairContext {
    pub person: VerifiedIdentity,
    pub organization: VerifiedIdentity,
    pub mailbox: Option<MailboxKey>,
    pub channel: Option<ChannelKey>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RepairSelection {
    pub enabled: bool,
}

/// Selection differences are not owner outcomes. Counts are Unicode characters
/// in newline-joined repair text, not token estimates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairComparison {
    pub global: Vec<RepairKey>,
    pub scoped: Vec<RepairKey>,
    pub selection_changed: bool,
    pub global_characters: usize,
    pub scoped_characters: usize,
}

fn invalid(message: &str) -> StoreError {
    StoreError::InvalidInput(message.into())
}

fn nonempty(value: &str) -> StoreResult<()> {
    if value.trim().is_empty() || value.len() > 16_384 {
        return Err(invalid("repair field is empty or exceeds limit"));
    }
    Ok(())
}

impl RepairKey {
    fn validate(&self) -> StoreResult<()> {
        nonempty(&self.id)?;
        if self.version == 0 {
            return Err(invalid("repair version must be positive"));
        }
        Ok(())
    }
}

impl MailboxKey {
    fn validate(&self) -> StoreResult<()> {
        nonempty(&self.platform)?;
        nonempty(&self.account)
    }
}

impl ChannelKey {
    fn validate(&self) -> StoreResult<()> {
        self.mailbox.validate()?;
        nonempty(&self.channel)
    }
}

impl ScopedRepair {
    fn validate(&self) -> StoreResult<()> {
        if self.schema_version != 1 {
            return Err(invalid("unsupported repair schema version"));
        }
        self.key.validate()?;
        nonempty(&self.failure_type)?;
        nonempty(&self.repair)?;
        match &self.scope {
            RepairScope::Person(key) | RepairScope::Organization(key) => nonempty(key)?,
            RepairScope::Channel(key) => key.validate()?,
            RepairScope::Mailbox(key) => key.validate()?,
            RepairScope::Global => {}
        }
        match &self.provenance {
            RepairProvenance::OwnerEdit { edit_id } => nonempty(edit_id)?,
            RepairProvenance::Action { action_id, event } => {
                nonempty(action_id)?;
                if *event == RepairEvent::Skip {
                    return Err(invalid("bare skip is not repair or confirmation evidence"));
                }
            }
        }
        if let Some(evidence) = &self.confirmation {
            nonempty(evidence)?;
        }
        if let Some(target) = &self.exception_to {
            target.validate()?;
            if target == &self.key || self.scope == RepairScope::Global {
                return Err(invalid("exceptions must be local and cannot reference themselves"));
            }
        }
        Ok(())
    }
}

impl RepairContext {
    fn validate(&self) -> StoreResult<()> {
        for identity in [&self.person, &self.organization] {
            if let VerifiedIdentity::Verified(key) = identity {
                nonempty(key)?;
            }
        }
        if let Some(key) = &self.mailbox {
            key.validate()?;
        }
        if let Some(key) = &self.channel {
            key.validate()?;
        }
        Ok(())
    }

    fn matches(&self, scope: &RepairScope) -> bool {
        match scope {
            RepairScope::Global => true,
            RepairScope::Person(key) => self.person == VerifiedIdentity::Verified(key.clone()),
            RepairScope::Organization(key) => self.organization == VerifiedIdentity::Verified(key.clone()),
            RepairScope::Mailbox(key) => self.mailbox.as_ref() == Some(key),
            RepairScope::Channel(key) => self.channel.as_ref() == Some(key),
        }
    }
}

pub(super) fn migrate(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS scoped_repairs (
            id TEXT NOT NULL,
            version INTEGER NOT NULL,
            record TEXT NOT NULL,
            active INTEGER NOT NULL DEFAULT 1 CHECK(active IN (0,1)),
            PRIMARY KEY(id, version));",
    )?;
    Ok(())
}

fn decode(value: &str) -> StoreResult<ScopedRepair> {
    let record: ScopedRepair = serde_json::from_str(value)
        .map_err(|_| invalid("invalid stored repair"))?;
    record.validate()?;
    Ok(record)
}

fn load(conn: &Connection) -> StoreResult<Vec<(ScopedRepair, bool)>> {
    let mut stmt = conn.prepare("SELECT record, active FROM scoped_repairs ORDER BY id, version")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))?;
    rows.map(|row| {
        let (json, active) = row?;
        Ok((decode(&json)?, active))
    }).collect()
}

fn select(records: &[(ScopedRepair, bool)], context: &RepairContext, global_only: bool) -> Vec<ScopedRepair> {
    let mut selected: Vec<_> = records.iter()
        .filter(|(r, active)| *active && r.confirmation.is_some() && !r.unresolved_conflict)
        .filter(|(r, _)| if global_only { r.scope == RepairScope::Global } else { context.matches(&r.scope) })
        .map(|(r, _)| r.clone())
        .collect();
    let suppressed: Vec<_> = selected.iter().filter_map(|r| r.exception_to.clone()).collect();
    selected.retain(|r| r.scope != RepairScope::Global || !suppressed.contains(&r.key));
    selected.sort_by(|a, b| a.key.cmp(&b.key));
    selected
}

impl Store {
    /// Idempotent insert; reusing a version for different content is an error.
    pub fn save_scoped_repair(&self, repair: &ScopedRepair) -> StoreResult<()> {
        repair.validate()?;
        let json = serde_json::to_string(repair).map_err(|_| invalid("cannot encode repair"))?;
        let mut conn = self.conn.lock().expect("store mutex poisoned");
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(target) = &repair.exception_to {
            let value: Option<String> = tx.query_row(
                "SELECT record FROM scoped_repairs WHERE id=?1 AND version=?2",
                params![target.id, target.version], |r| r.get(0),
            ).optional()?;
            let target = value.as_deref().map(decode).transpose()?
                .ok_or_else(|| invalid("exception target does not exist"))?;
            if target.scope != RepairScope::Global || target.failure_type != repair.failure_type {
                return Err(invalid("exception target must be a global of the same failure type"));
            }
        }
        let existing: Option<String> = tx.query_row(
            "SELECT record FROM scoped_repairs WHERE id=?1 AND version=?2",
            params![repair.key.id, repair.key.version], |r| r.get(0),
        ).optional()?;
        if let Some(existing) = existing {
            if decode(&existing)? != *repair {
                return Err(invalid("repair version already has different content"));
            }
        } else {
            tx.execute(
                "INSERT INTO scoped_repairs(id, version, record) VALUES (?1, ?2, ?3)",
                params![repair.key.id, repair.key.version, json],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_scoped_repair_active(&self, key: &RepairKey, active: bool) -> StoreResult<()> {
        key.validate()?;
        let conn = self.conn.lock().expect("store mutex poisoned");
        if conn.execute("UPDATE scoped_repairs SET active=?3 WHERE id=?1 AND version=?2",
            params![key.id, key.version, active])? != 1 {
            return Err(invalid("repair version does not exist"));
        }
        Ok(())
    }

    pub fn scoped_repair_records(&self) -> StoreResult<Vec<(ScopedRepair, bool)>> {
        load(&self.conn.lock().expect("store mutex poisoned"))
    }

    pub fn select_scoped_repairs(&self, config: RepairSelection, context: &RepairContext) -> StoreResult<Vec<ScopedRepair>> {
        if !config.enabled {
            return Ok(Vec::new());
        }
        context.validate()?;
        Ok(select(&self.scoped_repair_records()?, context, false))
    }

    /// Bounded offline global-only/scoped replay, with no model calls or outcome
    /// inference. The caller retains context-to-row mapping; reports omit it.
    pub fn compare_scoped_repairs(&self, config: RepairSelection, contexts: &[RepairContext]) -> StoreResult<Vec<RepairComparison>> {
        if contexts.len() > 128 {
            return Err(invalid("offline comparison exceeds 128 contexts"));
        }
        let records = if config.enabled { self.scoped_repair_records()? } else { Vec::new() };
        if records.len() > 1024 {
            return Err(invalid("offline comparison exceeds 1024 repairs"));
        }
        contexts.iter().map(|context| {
            context.validate()?;
            let global = select(&records, context, true);
            let scoped = select(&records, context, false);
            let keys = |rows: &[ScopedRepair]| rows.iter().map(|r| r.key.clone()).collect::<Vec<_>>();
            let characters = |rows: &[ScopedRepair]| rows.iter().map(|r| r.repair.chars().count()).sum::<usize>()
                + rows.len().saturating_sub(1);
            Ok(RepairComparison {
                selection_changed: keys(&global) != keys(&scoped),
                global_characters: characters(&global),
                scoped_characters: characters(&scoped),
                global: keys(&global),
                scoped: keys(&scoped),
            })
        }).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str, scope: RepairScope) -> ScopedRepair {
        ScopedRepair {
            schema_version: 1,
            key: RepairKey { id: id.into(), version: 1 },
            failure_type: "tone".into(),
            repair: "Use formal wording.".into(),
            scope,
            provenance: RepairProvenance::OwnerEdit { edit_id: "edit.test".into() },
            confirmation: Some("confirmation.test".into()),
            exception_to: None,
            unresolved_conflict: false,
        }
    }

    #[test]
    fn scoped_repairs_offline_contract() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let profile = dir.path().join("me.md");
        std::fs::write(&profile, "Synthetic owner profile.").unwrap();
        let store = Store::open(&path).unwrap();
        store.conn.lock().unwrap().execute_batch(
            "INSERT INTO approval_history
             (action_id, interaction_id, surface, actor, conversation, verb, revision, kind, summary)
             VALUES ('action.test', 'interaction.test', 'surface.test', 'actor.test',
                     'conversation.test', 'revise', '1', 'draft', 'Synthetic history.');
             CREATE TRIGGER preserve_approval_update BEFORE UPDATE ON approval_history
             BEGIN SELECT RAISE(ABORT, 'history must not change'); END;
             CREATE TRIGGER preserve_approval_delete BEFORE DELETE ON approval_history
             BEGIN SELECT RAISE(ABORT, 'history must not change'); END;"
        ).unwrap();
        let enabled = RepairSelection { enabled: true };
        let person = RepairScope::Person("person.test".into());
        let local = record("local.test", person.clone());
        store.save_scoped_repair(&local).unwrap();
        let mut context = RepairContext::default();
        context.person = VerifiedIdentity::Verified("person.test".into());
        assert_eq!(store.select_scoped_repairs(enabled, &context).unwrap(), vec![local.clone()]);
        context.person = VerifiedIdentity::Verified("other.test".into());
        assert!(store.select_scoped_repairs(enabled, &context).unwrap().is_empty());
        context.person = VerifiedIdentity::Ambiguous;
        assert!(store.select_scoped_repairs(enabled, &context).unwrap().is_empty());
        context.person = VerifiedIdentity::Unknown;
        assert!(store.select_scoped_repairs(enabled, &context).unwrap().is_empty());
        context.person = VerifiedIdentity::Verified("person.test".into());
        assert!(store.select_scoped_repairs(RepairSelection::default(), &context).unwrap().is_empty());

        let mailbox = MailboxKey { platform: "mail.test".into(), account: "account.test".into() };
        let channel = ChannelKey { mailbox: mailbox.clone(), channel: "channel.test".into() };
        for (id, scope) in [
            ("org.test", RepairScope::Organization("org.test".into())),
            ("channel.test", RepairScope::Channel(channel.clone())),
            ("mailbox.test", RepairScope::Mailbox(mailbox.clone())),
            ("global.test", RepairScope::Global),
        ] {
            store.save_scoped_repair(&record(id, scope)).unwrap();
        }
        assert_eq!(store.select_scoped_repairs(enabled, &context).unwrap().len(), 2);
        context.organization = VerifiedIdentity::Verified("org.test".into());
        context.mailbox = Some(mailbox.clone());
        context.channel = Some(channel.clone());
        assert_eq!(store.select_scoped_repairs(enabled, &context).unwrap().len(), 5);
        context.mailbox.as_mut().unwrap().account = "other.test".into();
        context.channel.as_mut().unwrap().mailbox.account = "other.test".into();
        assert_eq!(store.select_scoped_repairs(enabled, &context).unwrap().len(), 3);
        context.channel.as_mut().unwrap().mailbox = mailbox.clone();
        context.channel.as_mut().unwrap().channel = "other.test".into();
        assert_eq!(store.select_scoped_repairs(enabled, &context).unwrap().len(), 3);
        context.channel.as_mut().unwrap().mailbox.platform = "other.test".into();
        assert_eq!(store.select_scoped_repairs(enabled, &context).unwrap().len(), 3);

        for scope in [
            RepairScope::Person(" ".into()), RepairScope::Organization("".into()),
            RepairScope::Mailbox(MailboxKey { platform: "".into(), account: "account.test".into() }),
            RepairScope::Mailbox(MailboxKey { platform: "mail.test".into(), account: "".into() }),
            RepairScope::Channel(ChannelKey { mailbox: mailbox.clone(), channel: "".into() }),
        ] {
            assert!(store.save_scoped_repair(&record("invalid.test", scope)).is_err());
        }
        context.channel.as_mut().unwrap().mailbox.account.clear();
        assert!(store.select_scoped_repairs(enabled, &context).is_err());
        context.channel = None;

        let other_global = record("other-global.test", RepairScope::Global);
        store.save_scoped_repair(&other_global).unwrap();
        let mut exception = record("exception.test", person);
        exception.exception_to = Some(record("global.test", RepairScope::Global).key);
        store.save_scoped_repair(&exception).unwrap();
        let selected = store.select_scoped_repairs(enabled, &context).unwrap();
        assert!(selected.iter().any(|r| r.key == exception.key));
        assert!(selected.iter().any(|r| r.key == other_global.key));
        assert!(!selected.iter().any(|r| r.key.id == "global.test"));
        context.person = VerifiedIdentity::Ambiguous;
        assert!(store.select_scoped_repairs(enabled, &context).unwrap().iter().any(|r| r.key.id == "global.test"));
        context.person = VerifiedIdentity::Verified("person.test".into());
        store.set_scoped_repair_active(&exception.key, false).unwrap();
        assert!(store.select_scoped_repairs(enabled, &context).unwrap().iter().any(|r| r.key.id == "global.test"));
        store.set_scoped_repair_active(&exception.key, true).unwrap();

        for target in [local.key.clone(), exception.key.clone(), RepairKey { id: "missing.test".into(), version: 1 }] {
            let mut bad = record("bad.test", RepairScope::Person("person.test".into()));
            bad.exception_to = Some(target);
            assert!(store.save_scoped_repair(&bad).is_err());
        }
        let mut bad = record("self.test", RepairScope::Global);
        bad.exception_to = Some(bad.key.clone());
        assert!(store.save_scoped_repair(&bad).is_err());
        bad = record("global-exception.test", RepairScope::Global);
        bad.exception_to = exception.exception_to.clone();
        assert!(store.save_scoped_repair(&bad).is_err());

        let mut pending = local.clone();
        pending.key.version = 2;
        pending.confirmation = None;
        store.save_scoped_repair(&pending).unwrap();
        let mut conflict = record("conflict.test", local.scope.clone());
        conflict.unresolved_conflict = true;
        store.save_scoped_repair(&conflict).unwrap();
        let selected = store.select_scoped_repairs(enabled, &context).unwrap();
        assert!(!selected.iter().any(|r| r.key == pending.key || r.key == conflict.key));
        store.save_scoped_repair(&local).unwrap();
        let mut changed = local.clone();
        changed.repair = "Different wording.".into();
        assert!(store.save_scoped_repair(&changed).is_err());
        changed = local.clone();
        changed.schema_version = 2;
        assert!(store.save_scoped_repair(&changed).is_err());
        changed = local.clone();
        changed.key.id = "skip.test".into();
        changed.provenance = RepairProvenance::Action { action_id: "action.test".into(), event: RepairEvent::Skip };
        assert!(store.save_scoped_repair(&changed).is_err());
        changed.provenance = RepairProvenance::Action { action_id: "action.test".into(), event: RepairEvent::Revise };
        store.save_scoped_repair(&changed).unwrap();
        store.set_scoped_repair_active(&changed.key, false).unwrap();

        let before = store.scoped_repair_records().unwrap();
        store.conn.lock().unwrap().execute_batch(
            "CREATE TRIGGER reject_repair BEFORE INSERT ON scoped_repairs BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END;"
        ).unwrap();
        assert!(store.save_scoped_repair(&record("failed.test", RepairScope::Global)).is_err());
        assert_eq!(store.scoped_repair_records().unwrap(), before);

        let report = store.compare_scoped_repairs(enabled, &[context.clone()]).unwrap();
        assert_eq!(report.len(), 1);
        assert!(report[0].selection_changed);
        assert_eq!(report[0].global_characters, 2 * "Use formal wording.".chars().count() + 1);
        let selected = store.select_scoped_repairs(enabled, &context).unwrap();
        assert_eq!(report[0].scoped_characters, selected.iter().map(|r| r.repair.chars().count()).sum::<usize>() + selected.len() - 1);
        assert!(report[0].scoped.windows(2).all(|w| w[0] < w[1]));
        assert!(store.compare_scoped_repairs(enabled, &vec![context.clone(); 129]).is_err());
        let disabled = store.compare_scoped_repairs(RepairSelection::default(), &[context.clone()]).unwrap();
        assert!(!disabled[0].selection_changed);
        assert_eq!(disabled[0].scoped_characters, 0);
        // Reports contain only keys/counts, never repair bodies or owner outcomes.
        let debug = format!("{report:?}");
        assert!(!debug.contains(&local.repair));
        assert!(!debug.contains("revise_rate"));
        drop(store);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(std::fs::read_to_string(profile).unwrap(), "Synthetic owner profile.");
        let history: (i64, String) = reopened.conn.lock().unwrap().query_row(
            "SELECT count(*), summary FROM approval_history", [],
            |row| Ok((row.get(0)?, row.get(1)?))
        ).unwrap();
        assert_eq!(history, (1, "Synthetic history.".into()));
        assert_eq!(reopened.scoped_repair_records().unwrap(), before);
        assert_eq!(reopened.select_scoped_repairs(enabled, &context).unwrap(), selected);
    }
}
