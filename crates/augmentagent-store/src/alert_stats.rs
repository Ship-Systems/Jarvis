//! What the owner-alert gate assessed, alerted on and turned down, per local
//! day and source (#1650). Counts and fixed category names only: no message
//! text, sender, recipient or message ID leaves this module.
use crate::{Store, StoreError, StoreResult};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};
use serde::Serialize;
use std::collections::BTreeMap;

pub const MAX_DAYS: u32 = 90;
const DAY_MS: i64 = 86_400_000;

/// Why an assessed message did not become an alert. A closed list, because
/// free-text model reasons can quote the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclineReason {
    /// The model saw nothing that needs the owner.
    NoRequest,
    /// The owner muted this sender.
    MutedSender,
    /// The model claimed a request but its quote is not in the message.
    UnsupportedEvidence,
    /// The deadline had already passed.
    DeadlinePassed,
    /// A real request, but with no deadline or supported consequence.
    NotUrgent,
}
impl DeclineReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoRequest => "no_request",
            Self::MutedSender => "muted_sender",
            Self::UnsupportedEvidence => "unsupported_evidence",
            Self::DeadlinePassed => "deadline_passed",
            Self::NotUrgent => "not_urgent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssessmentOutcome {
    Alerted,
    Declined(DeclineReason),
}

/// One local day and source. `alerts_*` and everything below it count alerts
/// created that day, whatever became of them since.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SourceStats {
    pub source: String,
    pub assessed: u64,
    pub declined: u64,
    /// Declines by [`DeclineReason`] name, most common first.
    pub decline_reasons: Vec<(String, u64)>,
    /// Assessed before outcomes were recorded.
    pub outcome_unrecorded: u64,
    pub alerts_critical: u64,
    pub alerts_high: u64,
    pub alerts_routine: u64,
    pub texted: u64,
    pub texts_cancelled: u64,
    pub acknowledged: u64,
    pub resolved: u64,
    pub expired: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DayStats {
    pub date: String,
    /// Empty on a day with no activity.
    pub sources: Vec<SourceStats>,
}

pub(crate) fn migrate(c: &Connection) -> StoreResult<()> {
    for column in ["source", "outcome", "decline_reason"] {
        let present: bool = c.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('owner_alert_assessments') WHERE name=?1",
            [column],
            |r| r.get(0),
        )?;
        if !present {
            c.execute_batch(&format!(
                "ALTER TABLE owner_alert_assessments ADD COLUMN {column} TEXT"
            ))?;
        }
    }
    Ok(())
}

/// The platform part of `<platform>:<id>`, if it is a plain name.
pub fn source_prefix(id: &str) -> Option<&str> {
    let (prefix, _) = id.split_once(':')?;
    let plain = !prefix.is_empty()
        && prefix.len() <= 32
        && prefix.starts_with(|c: char| c.is_ascii_lowercase())
        && prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    plain.then_some(prefix)
}

impl Store {
    /// [`Store::mark_owner_alert_assessed`] plus what was decided. A message
    /// assessed again counts once, on the day of its latest assessment.
    pub fn record_owner_alert_assessment(
        &self,
        message_id: &str,
        source: &str,
        outcome: AssessmentOutcome,
        now: i64,
    ) -> StoreResult<()> {
        let (outcome, reason) = match outcome {
            AssessmentOutcome::Alerted => ("alerted", None),
            AssessmentOutcome::Declined(reason) => ("declined", Some(reason.as_str())),
        };
        self.with_conn(|c| {
            let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO owner_alert_assessments(message_id,assessed_at_ms,source,outcome,decline_reason)
                VALUES(?1,?2,?3,?4,?5) ON CONFLICT(message_id) DO UPDATE SET assessed_at_ms=excluded.assessed_at_ms,
                source=excluded.source,outcome=excluded.outcome,decline_reason=excluded.decline_reason",
                params![message_id, now, source, outcome, reason],
            )?;
            tx.execute("DELETE FROM owner_alert_assessment_failures WHERE message_id=?1", [message_id])?;
            tx.commit()
        })?;
        Ok(())
    }

    /// The last `days` local days in `timezone`, today included, oldest first.
    pub fn owner_alert_stats(
        &self,
        now: i64,
        days: u32,
        timezone: &str,
    ) -> StoreResult<Vec<DayStats>> {
        let zone: chrono_tz::Tz = timezone
            .parse()
            .map_err(|_| StoreError::InvalidInput("invalid statistics timezone".into()))?;
        if !(1..=MAX_DAYS).contains(&days) {
            return Err(StoreError::InvalidInput(format!(
                "days must be 1-{MAX_DAYS}"
            )));
        }
        let local = |ms: i64| {
            chrono::DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(&zone).date_naive())
        };
        let today =
            local(now).ok_or_else(|| StoreError::InvalidInput("invalid statistics time".into()))?;
        let mut report: BTreeMap<chrono::NaiveDate, BTreeMap<String, SourceStats>> = (0
            ..u64::from(days))
            .filter_map(|back| today.checked_sub_days(chrono::Days::new(back)))
            .map(|date| (date, BTreeMap::new()))
            .collect();
        // Wide enough for any offset or clock change; rows are bucketed by
        // their own local date below.
        let since = now - (i64::from(days) + 2) * DAY_MS;

        let assessed: Vec<(i64, String, Option<String>, Option<String>)> = self.with_conn(|c| {
            let mut q = c.prepare(
                "SELECT a.assessed_at_ms,COALESCE(a.source,e.platform,'unknown'),a.outcome,a.decline_reason
                FROM owner_alert_assessments a LEFT JOIN emails e ON e.messageId=a.message_id
                WHERE a.assessed_at_ms>=?1",
            )?;
            let rows = q.query_map([since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            rows.collect()
        })?;
        let mut reasons: BTreeMap<(chrono::NaiveDate, String), BTreeMap<String, u64>> =
            BTreeMap::new();
        for (at, source, outcome, reason) in assessed {
            let Some((date, day)) = local(at).and_then(|d| Some((d, report.get_mut(&d)?))) else {
                continue;
            };
            let row = day.entry(source.clone()).or_default();
            row.assessed += 1;
            match outcome.as_deref() {
                Some("alerted") => {}
                Some(_) => {
                    row.declined += 1;
                    *reasons
                        .entry((date, source))
                        .or_default()
                        .entry(reason.unwrap_or_else(|| "other".into()))
                        .or_default() += 1;
                }
                None => row.outcome_unrecorded += 1,
            }
        }

        struct Alert {
            at: i64,
            id: String,
            urgency: String,
            state: String,
            expired: bool,
            text: Option<String>,
            disposition: Option<String>,
        }
        let alerts: Vec<Alert> = self.with_conn(|c| {
            let mut q = c.prepare(
                "SELECT a.created_at_ms,a.id,a.urgency,a.state,a.expires_at_ms<=?2,
                    CASE WHEN EXISTS(SELECT 1 FROM owner_alert_earlier_texts e JOIN imessage_outbox eo ON eo.id=e.outbox_id
                        WHERE e.alert_id=a.id AND eo.status='sent') THEN 'sent' ELSE o.status END,t.disposition
                FROM owner_alerts a LEFT JOIN owner_alert_texts t ON t.alert_id=a.id
                LEFT JOIN imessage_outbox o ON o.id=t.outbox_id WHERE a.created_at_ms>=?1",
            )?;
            let rows = q.query_map(params![since, now], |r| Ok(Alert {
                at: r.get(0)?, id: r.get(1)?, urgency: r.get(2)?, state: r.get(3)?,
                expired: r.get(4)?, text: r.get(5)?, disposition: r.get(6)?,
            }))?;
            rows.collect()
        })?;
        for alert in alerts {
            let Some(day) = local(alert.at).and_then(|d| report.get_mut(&d)) else {
                continue;
            };
            // Operator-created alerts may use any ID; never print one.
            let row = day
                .entry(source_prefix(&alert.id).unwrap_or("other").to_string())
                .or_default();
            match alert.urgency.as_str() {
                "critical" => row.alerts_critical += 1,
                "high" => row.alerts_high += 1,
                _ => row.alerts_routine += 1,
            }
            match alert.state.as_str() {
                "acknowledged" => row.acknowledged += 1,
                "resolved" => row.resolved += 1,
                _ if alert.expired => row.expired += 1,
                _ => {}
            }
            row.texted += u64::from(alert.text.as_deref() == Some("sent"));
            row.texts_cancelled += u64::from(alert.disposition.as_deref() == Some("cancelled"));
        }

        Ok(report
            .into_iter()
            .map(|(date, sources)| DayStats {
                date: date.to_string(),
                sources: sources
                    .into_iter()
                    .map(|(source, mut row)| {
                        let mut declines: Vec<_> = reasons
                            .remove(&(date, source.clone()))
                            .unwrap_or_default()
                            .into_iter()
                            .collect();
                        declines.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                        row.decline_reasons = declines;
                        row.source = source;
                        row
                    })
                    .collect(),
            })
            .collect())
    }
}
