use rusqlite::{
    params,
    types::Value,
    OptionalExtension,
};
use uuid::Uuid;

use crate::{
    models::UserLoop,
    store::row_to_user_loop,
    Store, StoreError, StoreResult,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredLoop {
    pub key: String,
    pub prompt: String,
    pub interval_secs: i64,
    pub cron_expr: Option<String>,
    pub tz: Option<String>,
    pub model_profile: Option<String>,
    pub channel: String,
    pub channel_ref: String,
    pub enabled: bool,
    pub nag_until_ack: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpsertOutcome {
    Created(String),
    Updated {
        id: String,
        fields: Vec<&'static str>,
    },
    Unchanged(String),
}

impl Store {
    pub fn upsert_declared_user_loop(
        &self,
        owner: &str,
        declaration: &DeclaredLoop,
        now: i64,
    ) -> StoreResult<UpsertOutcome> {
        if let Some(model) = declaration.model_profile.as_deref() {
            if !matches!(model, "claude" | "qwen" | "glm" | "codex") {
                return Err(StoreError::InvalidInput(format!(
                    "unsupported loop model profile: {model}"
                )));
            }
        }

        let guard = self.conn.lock().expect("store mutex poisoned");
        let existing = guard
            .query_row(
                "SELECT id, owner, channel, channel_ref, interval_secs, prompt, \
                        status, last_run_ms, last_status, fail_count, \
                        created_at_ms, updated_at_ms, expires_at_ms, \
                        cron_expr, tz, model_profile, nag_until_ack, nag_cycle_ms, declared_key \
                   FROM user_loops \
                  WHERE owner = ?1 AND declared_key = ?2 AND declared_key IS NOT NULL",
                params![owner, declaration.key],
                row_to_user_loop,
            )
            .optional()?;

        let status = if declaration.enabled { "active" } else { "stopped" };
        let Some(existing) = existing else {
            let id = Uuid::new_v4().to_string();
            guard.execute(
                "INSERT INTO user_loops \
                     (id, owner, declared_key, channel, channel_ref, interval_secs, prompt, \
                      status, fail_count, created_at_ms, updated_at_ms, cron_expr, tz, \
                      model_profile, nag_until_ack) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?9, ?10, ?11, ?12, ?13)",
                params![
                    id,
                    owner,
                    declaration.key,
                    declaration.channel,
                    declaration.channel_ref,
                    declaration.interval_secs,
                    declaration.prompt,
                    status,
                    now,
                    declaration.cron_expr,
                    declaration.tz,
                    declaration.model_profile,
                    declaration.nag_until_ack,
                ],
            )?;
            return Ok(UpsertOutcome::Created(id));
        };

        let mut fields = Vec::new();
        let mut assignments = Vec::new();
        let mut values = Vec::new();
        macro_rules! changed {
            ($field:literal, $column:literal, $old:expr, $new:expr, $value:expr) => {
                if $old != $new {
                    fields.push($field);
                    assignments.push(concat!($column, " = ?").to_string());
                    values.push($value);
                }
            };
        }
        changed!(
            "prompt",
            "prompt",
            existing.prompt,
            declaration.prompt,
            Value::Text(declaration.prompt.clone())
        );
        changed!(
            "interval_secs",
            "interval_secs",
            existing.interval_secs,
            declaration.interval_secs,
            Value::Integer(declaration.interval_secs)
        );
        changed!(
            "cron_expr",
            "cron_expr",
            existing.cron_expr,
            declaration.cron_expr,
            declaration.cron_expr.clone().map(Value::Text).unwrap_or(Value::Null)
        );
        changed!(
            "tz",
            "tz",
            existing.tz,
            declaration.tz,
            declaration.tz.clone().map(Value::Text).unwrap_or(Value::Null)
        );
        changed!(
            "model_profile",
            "model_profile",
            existing.model_profile,
            declaration.model_profile,
            declaration.model_profile.clone().map(Value::Text).unwrap_or(Value::Null)
        );
        changed!(
            "channel",
            "channel",
            existing.channel,
            declaration.channel,
            Value::Text(declaration.channel.clone())
        );
        changed!(
            "channel_ref",
            "channel_ref",
            existing.channel_ref,
            declaration.channel_ref,
            Value::Text(declaration.channel_ref.clone())
        );
        changed!(
            "status",
            "status",
            existing.status,
            status,
            Value::Text(status.into())
        );
        changed!(
            "nag_until_ack",
            "nag_until_ack",
            existing.nag_until_ack,
            declaration.nag_until_ack,
            Value::Integer(if declaration.nag_until_ack { 1 } else { 0 })
        );

        if fields.is_empty() {
            return Ok(UpsertOutcome::Unchanged(existing.id));
        }

        assignments.push("updated_at_ms = ?".into());
        values.push(Value::Integer(now));
        values.push(Value::Text(existing.id.clone()));
        guard.execute(
            &format!(
                "UPDATE user_loops SET {} WHERE id = ?",
                assignments.join(", ")
            ),
            rusqlite::params_from_iter(values),
        )?;
        Ok(UpsertOutcome::Updated {
            id: existing.id,
            fields,
        })
    }

    pub fn list_declared_user_loops(&self, owner: &str) -> StoreResult<Vec<UserLoop>> {
        let guard = self.conn.lock().expect("store mutex poisoned");
        let mut stmt = guard.prepare(
            "SELECT id, owner, channel, channel_ref, interval_secs, prompt, \
                    status, last_run_ms, last_status, fail_count, \
                    created_at_ms, updated_at_ms, expires_at_ms, \
                    cron_expr, tz, model_profile, nag_until_ack, nag_cycle_ms, declared_key \
               FROM user_loops \
              WHERE owner = ?1 AND declared_key IS NOT NULL \
              ORDER BY created_at_ms DESC",
        )?;
        let rows = stmt.query_map(params![owner], row_to_user_loop)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}
