//! Versioned JSON declarations for scheduled loops.
//!
//! An interval loop uses seconds, minutes, hours, or days:
//! `{"version":1,"loops":[{"id":"morning-inbox","prompt":"check inbox","interval":"1h"}]}`
//!
//! A cron loop includes an IANA timezone:
//! `{"version":1,"loops":[{"id":"weekday-standup","prompt":"prepare standup","cron":"0 9 * * MON-FRI","tz":"America/New_York"}]}`

use std::collections::HashSet;
use std::fmt;

use augmentagent_approval_discord::{normalize_and_validate_cron, parse_interval, validate_tz};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopSpec {
    pub id: String,
    pub prompt: String,
    pub interval_secs: Option<i64>,
    pub cron: Option<String>,
    pub tz: Option<String>,
    pub model: Option<String>,
    pub channel_ref: Option<String>,
    pub enabled: bool,
    pub nag_until_ack: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecError(String);

impl fmt::Display for SpecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for SpecError {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDocument {
    version: u32,
    loops: Vec<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLoop {
    id: String,
    prompt: String,
    interval: Option<String>,
    cron: Option<String>,
    tz: Option<String>,
    model: Option<String>,
    channel_ref: Option<String>,
    #[serde(default = "default_enabled")]
    enabled: bool,
    nag_until_ack: Option<bool>,
}

fn default_enabled() -> bool {
    true
}

/// Parse and validate a version-1 JSON loop declaration.
pub fn parse_loop_specs(text: &str) -> Result<Vec<LoopSpec>, SpecError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| SpecError(format!("document: field json: {error}")))?;
    validate_document_fields(&value)?;

    let raw_document: RawDocument = serde_json::from_value(value)
        .map_err(|error| SpecError(format!("document: field declaration: {error}")))?;

    if raw_document.version != 1 {
        let context = raw_document
            .loops
            .first()
            .map(|loop_value| loop_context(loop_value, 0))
            .unwrap_or_else(|| "document".to_string());
        return Err(SpecError(format!("{context}: field version must be 1")));
    }

    let mut ids = HashSet::new();
    raw_document
        .loops
        .into_iter()
        .enumerate()
        .map(|(index, value)| parse_loop(value, index, &mut ids))
        .collect()
}

fn validate_document_fields(value: &Value) -> Result<(), SpecError> {
    let object = value
        .as_object()
        .ok_or_else(|| SpecError("document: field document must be an object".to_string()))?;
    for field in object.keys() {
        if !matches!(field.as_str(), "version" | "loops") {
            return Err(SpecError(format!("document: field {field} is not allowed")));
        }
    }
    Ok(())
}

fn parse_loop(
    value: Value,
    index: usize,
    ids: &mut HashSet<String>,
) -> Result<LoopSpec, SpecError> {
    let context = loop_context(&value, index);
    validate_loop_fields(&value, &context)?;
    validate_loop_value_types(&value, &context)?;

    let raw: RawLoop = serde_json::from_value(value)
        .map_err(|error| SpecError(format!("{context}: field declaration: {error}")))?;

    if !valid_id(&raw.id) {
        return Err(SpecError(format!("loop {index}: field id is invalid")));
    }
    if !ids.insert(raw.id.clone()) {
        return Err(SpecError(format!("loop {:?}: field id is duplicated", raw.id)));
    }
    if raw.prompt.trim().is_empty() {
        return Err(SpecError(format!("{context}: field prompt must not be empty")));
    }

    if raw.tz.is_some() && raw.cron.is_none() {
        return Err(SpecError(format!("{context}: field tz requires cron")));
    }

    let (interval_secs, cron, tz) = match (raw.interval, raw.cron) {
        (Some(_), Some(_)) => {
            return Err(SpecError(format!(
                "{context}: field interval cannot be used with cron"
            )));
        }
        (None, None) => {
            return Err(SpecError(format!(
                "{context}: field interval or cron is required"
            )));
        }
        (Some(interval), None) => {
            let seconds = parse_interval(&interval)
                .ok_or_else(|| SpecError(format!("{context}: field interval is invalid")))?;
            if raw.tz.is_some() {
                return Err(SpecError(format!(
                    "{context}: field tz requires cron"
                )));
            }
            (Some(seconds), None, None)
        }
        (None, Some(cron)) => {
            let tz = raw
                .tz
                .ok_or_else(|| SpecError(format!("{context}: field cron requires tz")))?;
            let cron = normalize_and_validate_cron(&cron)
                .map_err(|error| SpecError(format!("{context}: field cron: {error}")))?;
            let tz = validate_tz(&tz)
                .map_err(|error| SpecError(format!("{context}: field tz: {error}")))?;
            (None, Some(cron), Some(tz))
        }
    };

    Ok(LoopSpec {
        id: raw.id,
        prompt: raw.prompt,
        interval_secs,
        cron,
        tz,
        model: raw.model,
        channel_ref: raw.channel_ref,
        enabled: raw.enabled,
        nag_until_ack: raw.nag_until_ack,
    })
}

fn validate_loop_fields(value: &Value, context: &str) -> Result<(), SpecError> {
    let object = value
        .as_object()
        .ok_or_else(|| SpecError(format!("{context}: field loop must be an object")))?;
    for field in object.keys() {
        if !matches!(
            field.as_str(),
            "id"
                | "prompt"
                | "interval"
                | "cron"
                | "tz"
                | "model"
                | "channel_ref"
                | "enabled"
                | "nag_until_ack"
        ) {
            return Err(SpecError(format!("{context}: field {field} is not allowed")));
        }
    }
    Ok(())
}

fn validate_loop_value_types(value: &Value, context: &str) -> Result<(), SpecError> {
    let object = value.as_object().expect("loop fields were validated");
    for field in ["id", "prompt", "interval", "cron", "tz", "model", "channel_ref"] {
        if object.get(field).is_some_and(|value| !value.is_string()) {
            return Err(SpecError(format!("{context}: field {field} must be a string")));
        }
    }
    for field in ["enabled", "nag_until_ack"] {
        if object.get(field).is_some_and(|value| !value.is_boolean()) {
            return Err(SpecError(format!("{context}: field {field} must be a boolean")));
        }
    }
    Ok(())
}

fn loop_context(value: &Value, index: usize) -> String {
    value
        .as_object()
        .and_then(|object| object.get("id"))
        .and_then(Value::as_str)
        .filter(|id| valid_id(id))
        .map(|id| format!("loop {id:?}"))
        .unwrap_or_else(|| format!("loop {index}"))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

#[cfg(test)]
mod tests {
    use super::parse_loop_specs;

    #[test]
    fn invalid_schema_rejected_with_clear_error() {
        for (spec, loop_name, field) in [
            (
                r#"{"version":1,"loops":[{"id":"bad-cron","prompt":"p","cron":"not cron","tz":"UTC"}]}"#,
                "bad-cron",
                "cron",
            ),
            (
                r#"{"version":1,"loops":[{"id":"missing-tz","prompt":"p","cron":"0 9 * * MON"}]}"#,
                "missing-tz",
                "tz",
            ),
            (
                r#"{"version":1,"loops":[{"id":"unknown","prompt":"p","interval":"1h","extra":true}]}"#,
                "unknown",
                "extra",
            ),
            (
                r#"{"version":2,"loops":[{"id":"wrong-version","prompt":"p","interval":"1h"}]}"#,
                "wrong-version",
                "version",
            ),
        ] {
            let error = parse_loop_specs(spec).unwrap_err().to_string();
            assert!(error.contains(loop_name), "{error}");
            assert!(error.contains(field), "{error}");
        }
    }

    #[test]
    fn valid_spec_parses_interval_and_cron_loops() {
        let loops = parse_loop_specs(
            r#"{"version":1,"loops":[
                {"id":"morning-inbox","prompt":"check inbox","interval":"1h"},
                {"id":"weekday-standup","prompt":"prepare standup","cron":"0 9 * * MON-FRI","tz":"America/New_York","model":"fast","channel_ref":"channel-1","enabled":false,"nag_until_ack":false}
            ]}"#,
        )
        .unwrap();

        assert_eq!(loops.len(), 2);
        assert_eq!(loops[0].interval_secs, Some(3600));
        assert_eq!(loops[0].enabled, true);
        assert_eq!(loops[1].cron.as_deref(), Some("0 0 9 * * MON-FRI"));
        assert_eq!(loops[1].tz.as_deref(), Some("America/New_York"));
        assert_eq!(loops[1].model.as_deref(), Some("fast"));
        assert_eq!(loops[1].channel_ref.as_deref(), Some("channel-1"));
        assert_eq!(loops[1].enabled, false);
        assert_eq!(loops[1].nag_until_ack, Some(false));
    }

    #[test]
    fn duplicate_ids_are_rejected() {
        let error = parse_loop_specs(
            r#"{"version":1,"loops":[
                {"id":"same","prompt":"first","interval":"1h"},
                {"id":"same","prompt":"second","interval":"2h"}
            ]}"#,
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("same"), "{error}");
        assert!(error.contains("id"), "{error}");
    }
}
