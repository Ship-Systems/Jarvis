//! #3458 — `docs/autoship/current-state-registry.md` is the checked-in contract
//! for autoship current-state descriptions. The parser below is deliberately
//! dependency-free and offline so the registry stays plain readable Markdown and
//! this test never reaches the network, the environment or production data.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

/// The controller `Stage` vocabulary in its serialized snake-case form, as
/// declared by `augmentagent-cli`'s `autoship_workflow::Stage`.
const STAGES: &[&str] = &[
    "intake",
    "scope",
    "build",
    "verify",
    "review",
    "reconcile",
    "publish",
    "await_checks",
    "merge",
    "held",
    "retired",
    "merged",
];

const REGISTRY_HEADERS: &[&str] = &[
    "stage",
    "reason",
    "action",
    "sole owner",
    "automatic exit",
    "backoff",
    "spend limit",
];

const TRANSITION_HEADERS: &[&str] = &["stage", "legal next stages"];

/// The seed pair this registry was created to document (#3458).
const SEED_PAIR: (&str, &str) = (
    "acceptance_contract_invalid",
    "await_acceptance_input_change",
);

#[derive(Debug)]
struct Row {
    stage: String,
    reason: String,
    action: String,
    owner: String,
    automatic_exit: String,
    backoff: String,
    spend_limit: String,
}

fn registry_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/autoship/current-state-registry.md")
}

fn registry_document() -> String {
    fs::read_to_string(registry_path()).expect("checked-in current-state registry")
}

/// Splits one Markdown table row. A blank cell is a missing required field, so
/// it is rejected here rather than silently read as an empty value.
fn cells(line: &str) -> Result<Vec<String>, String> {
    let line = line.trim();
    if !line.starts_with('|') || !line.ends_with('|') || line.len() < 2 {
        return Err("table row must begin and end with a pipe".into());
    }
    let values: Vec<String> = line[1..line.len() - 1]
        .split('|')
        .map(|cell| cell.trim().to_owned())
        .collect();
    if values.iter().any(String::is_empty) {
        return Err("table row has a blank cell".into());
    }
    Ok(values)
}

fn is_separator(line: &str, columns: usize) -> bool {
    cells(line).is_ok_and(|cells| {
        cells.len() == columns
            && cells.iter().all(|cell| {
                let dashes = cell.trim_matches(':');
                dashes.len() >= 3 && dashes.bytes().all(|byte| byte == b'-')
            })
    })
}

/// Locates the table whose header is exactly `headers` and returns its body
/// rows. Misaligned, malformed or absent rows fail instead of being skipped.
fn table(markdown: &str, headers: &[&str]) -> Result<Vec<Vec<String>>, String> {
    let lines: Vec<&str> = markdown.lines().collect();
    let header = lines
        .iter()
        .position(|line| cells(line).is_ok_and(|cells| cells == headers))
        .ok_or_else(|| format!("missing table headers: {}", headers.join(", ")))?;
    if !lines
        .get(header + 1)
        .is_some_and(|line| is_separator(line, headers.len()))
    {
        return Err("table header must be followed by a valid separator".into());
    }

    let mut rows = Vec::new();
    for line in lines[header + 2..]
        .iter()
        .take_while(|line| line.trim_start().starts_with('|'))
    {
        let row = cells(line)?;
        if row.len() != headers.len() {
            return Err("table row has a different cell count than its header".into());
        }
        rows.push(row);
    }
    if rows.is_empty() {
        return Err("table has no rows".into());
    }
    Ok(rows)
}

/// `none`, or an unsigned count of seconds, minutes or hours (`30s`, `15m`, `1h`).
fn valid_backoff(value: &str) -> bool {
    value == "none"
        || value.strip_suffix(['s', 'm', 'h']).is_some_and(|count| {
            !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// `none`, or an unsigned budget in one of the `Snapshot` spend units
/// (`4 model_calls`, `20000 tokens`).
fn valid_spend_limit(value: &str) -> bool {
    value == "none"
        || value
            .strip_suffix(" model_calls")
            .or_else(|| value.strip_suffix(" tokens"))
            .is_some_and(|count| !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit()))
}

fn registry_rows(markdown: &str) -> Result<Vec<Row>, String> {
    table(markdown, REGISTRY_HEADERS)?
        .into_iter()
        .map(|cells| {
            let row = Row {
                stage: cells[0].clone(),
                reason: cells[1].clone(),
                action: cells[2].clone(),
                owner: cells[3].clone(),
                automatic_exit: cells[4].clone(),
                backoff: cells[5].clone(),
                spend_limit: cells[6].clone(),
            };
            if !STAGES.contains(&row.stage.as_str()) {
                return Err(format!("unknown stage: {}", row.stage));
            }
            if !matches!(row.automatic_exit.as_str(), "yes" | "no") {
                return Err(format!("automatic exit must be yes or no: {}", row.automatic_exit));
            }
            if !valid_backoff(&row.backoff) {
                return Err(format!("invalid backoff: {}", row.backoff));
            }
            if !valid_spend_limit(&row.spend_limit) {
                return Err(format!("invalid spend limit: {}", row.spend_limit));
            }
            Ok(row)
        })
        .collect()
}

/// Validates the registry table and asserts every `emitted` reason/action pair
/// the controller can produce has exactly one registry entry.
fn validate_registry(markdown: &str, emitted: &[(&str, &str)]) -> Result<(), String> {
    let rows = registry_rows(markdown)?;
    let mut pairs = HashSet::new();
    let mut owners: HashMap<&str, &str> = HashMap::new();
    for row in &rows {
        if !pairs.insert((row.reason.as_str(), row.action.as_str())) {
            return Err(format!("duplicate reason/action row: {}", row.reason));
        }
        if let Some(owner) = owners.insert(&row.reason, &row.owner) {
            if owner != row.owner {
                return Err(format!("reason has more than one sole owner: {}", row.reason));
            }
        }
    }
    for pair in emitted {
        if !pairs.contains(pair) {
            return Err(format!("unregistered emitted pair: {} / {}", pair.0, pair.1));
        }
    }
    Ok(())
}

/// Every `Stage` variant needs exactly one entry whose legal next stages are
/// either `none` (terminal) or known distinct stages.
fn validate_transitions(markdown: &str) -> Result<(), String> {
    let mut documented = HashSet::new();
    for row in table(markdown, TRANSITION_HEADERS)? {
        if !STAGES.contains(&row[0].as_str()) {
            return Err(format!("unknown transition stage: {}", row[0]));
        }
        if !documented.insert(row[0].clone()) {
            return Err(format!("duplicate transition stage: {}", row[0]));
        }
        if row[1] != "none" {
            let mut next = HashSet::new();
            for stage in row[1].split(',').map(str::trim) {
                if !STAGES.contains(&stage) || !next.insert(stage) {
                    return Err(format!("invalid legal next stages for {}: {}", row[0], row[1]));
                }
            }
        }
    }
    for stage in STAGES {
        if !documented.contains(*stage) {
            return Err(format!("missing transition entry for stage: {stage}"));
        }
    }
    Ok(())
}

fn registry_fixture(rows: &[&str]) -> String {
    let mut lines = vec![
        format!("| {} |", REGISTRY_HEADERS.join(" | ")),
        "| --- | --- | --- | --- | --- | --- | --- |".to_owned(),
    ];
    lines.extend(rows.iter().map(|row| (*row).to_owned()));
    lines.join("\n")
}

fn complete_fixture() -> String {
    registry_fixture(&[
        "| scope | acceptance_contract_invalid | await_acceptance_input_change | acceptance_contract | no | none | none |",
        "| await_checks | ci_pending | await_check_completion | hosted_checks | yes | 15m | 4 model_calls |",
    ])
}

#[test]
fn complete_valid_fixture_is_accepted() {
    assert_eq!(validate_registry(&complete_fixture(), &[SEED_PAIR]), Ok(()));
}

#[test]
fn malformed_rows_are_rejected() {
    let unfenced = registry_fixture(&[
        "| scope | acceptance_contract_invalid | await_acceptance_input_change | acceptance_contract | no | none | none",
    ]);
    assert!(registry_rows(&unfenced).is_err());

    let bad_separator = complete_fixture().replace("| --- | --- | --- | --- | --- | --- | --- |", "| -- | x |");
    assert!(registry_rows(&bad_separator).is_err());

    let misaligned = registry_fixture(&[
        "| scope | acceptance_contract_invalid | await_acceptance_input_change | acceptance_contract | no | none | none | extra |",
    ]);
    assert!(registry_rows(&misaligned).is_err());

    assert!(registry_rows(&registry_fixture(&[])).is_err());
}

#[test]
fn missing_required_fields_are_rejected() {
    let blank_owner = complete_fixture().replace("| acceptance_contract | no |", "|  | no |");
    assert!(registry_rows(&blank_owner).is_err());

    let missing_column = [
        "| stage | reason | action | sole owner | automatic exit | backoff |",
        "| --- | --- | --- | --- | --- | --- |",
        "| scope | acceptance_contract_invalid | await_acceptance_input_change | acceptance_contract | no | none |",
    ]
    .join("\n");
    assert!(registry_rows(&missing_column).is_err());
}

#[test]
fn unknown_stages_are_rejected() {
    let unknown = complete_fixture().replace("| scope |", "| triage |");
    assert!(registry_rows(&unknown).is_err());
}

#[test]
fn invalid_backoff_and_spend_limit_formats_are_rejected() {
    for backoff in ["soon", "15 minutes", "-5s", "s", "1w"] {
        let fixture = complete_fixture().replace("| 15m | 4 model_calls |", &format!("| {backoff} | none |"));
        assert!(registry_rows(&fixture).is_err(), "accepted backoff {backoff}");
    }
    for spend in ["many", "4 calls", "4model_calls", "tokens"] {
        let fixture = complete_fixture().replace("| 15m | 4 model_calls |", &format!("| none | {spend} |"));
        assert!(registry_rows(&fixture).is_err(), "accepted spend limit {spend}");
    }
}

#[test]
fn duplicate_pairs_and_conflicting_owners_are_rejected() {
    let duplicate = registry_fixture(&[
        "| scope | acceptance_contract_invalid | await_acceptance_input_change | acceptance_contract | no | none | none |",
        "| held | acceptance_contract_invalid | await_acceptance_input_change | acceptance_contract | no | none | none |",
    ]);
    assert!(validate_registry(&duplicate, &[]).is_err());

    let conflicting_owner = registry_fixture(&[
        "| scope | acceptance_contract_invalid | await_acceptance_input_change | acceptance_contract | no | none | none |",
        "| held | acceptance_contract_invalid | retry_acceptance_contract | hosted_checks | yes | 15m | none |",
    ]);
    assert!(validate_registry(&conflicting_owner, &[]).is_err());
}

#[test]
fn emitted_pair_without_a_registry_entry_is_rejected() {
    let unregistered = ("readiness_assessment_invalid", "await_readiness_input_change");
    assert!(validate_registry(&complete_fixture(), &[SEED_PAIR, unregistered]).is_err());
}

#[test]
fn incomplete_transition_tables_are_rejected() {
    let header = format!("| {} |\n| --- | --- |\n", TRANSITION_HEADERS.join(" | "));
    let duplicate = format!("{header}| intake | scope |\n| intake | retired |\n");
    assert!(validate_transitions(&duplicate).is_err());

    let missing_stage = format!("{header}| intake | scope |\n");
    assert!(validate_transitions(&missing_stage).is_err());

    let unknown_next = format!("{header}| intake | triage |\n");
    assert!(validate_transitions(&unknown_next).is_err());
}

#[test]
fn checked_in_registry_is_a_valid_offline_contract() {
    validate_registry(&registry_document(), &[SEED_PAIR]).expect("valid registry contract");
}

#[test]
fn checked_in_registry_documents_every_stage_transition() {
    validate_transitions(&registry_document()).expect("complete stage transition table");
}
