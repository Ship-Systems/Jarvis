use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

const STAGES: &[&str] = &[
    "intake", "scope", "build", "verify", "review", "reconcile", "publish",
    "await_checks", "merge", "held", "retired", "merged",
];
const TRANSITION_COLUMNS: &[&str] = &["stage", "legal destinations"];
const ENTRY_COLUMNS: &[&str] = &[
    "stage", "reason", "action", "sole owner", "automatic exit", "backoff", "spend limit",
];

fn parse_table(source: &str, heading: &str, columns: &[&str]) -> Result<Vec<Vec<String>>, String> {
    let lines: Vec<_> = source.lines().collect();
    let start = lines.iter().position(|line| line.trim() == heading)
        .ok_or_else(|| format!("missing {heading}"))?;
    let header = lines.get(start + 1).ok_or("missing table header")?;
    let separator = lines.get(start + 2).ok_or("missing table separator")?;
    let cells = |line: &str| -> Result<Vec<String>, String> {
        let line = line.trim();
        if !line.starts_with('|') || !line.ends_with('|') {
            return Err("malformed table row".into());
        }
        Ok(line[1..line.len() - 1].split('|').map(|cell| cell.trim().to_string()).collect())
    };
    let header = cells(header)?;
    if header.len() != columns.len() || header.iter().map(String::as_str).ne(columns.iter().copied()) {
        return Err("unexpected table headers".into());
    }
    let unique: HashSet<_> = header.iter().collect();
    if unique.len() != header.len() {
        return Err("duplicate table headers".into());
    }
    let separator = cells(separator)?;
    if separator.len() != columns.len()
        || separator.iter().any(|cell| cell.len() < 3 || !cell.bytes().all(|byte| byte == b'-'))
    {
        return Err("malformed table separator".into());
    }

    let mut rows = Vec::new();
    for line in lines.iter().skip(start + 3) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            break;
        }
        let row = cells(line)?;
        if row.len() != columns.len() || row.iter().any(|cell| cell.is_empty()) {
            return Err("malformed or incomplete table row".into());
        }
        rows.push(row);
    }
    if rows.is_empty() {
        return Err("table has no rows".into());
    }
    Ok(rows)
}

fn machine_code(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn valid_backoff(value: &str) -> bool {
    value == "event"
        || value.strip_prefix("PT").is_some_and(|rest| {
            let Some(unit) = rest.chars().last() else { return false };
            matches!(unit, 'S' | 'M' | 'H')
                && rest[..rest.len() - unit.len_utf8()].parse::<u64>().is_ok_and(|number| number > 0)
        })
}

fn valid_spend_limit(value: &str) -> bool {
    value == "0" || value.strip_suffix("_tokens").is_some_and(|number| {
        !number.is_empty() && number.parse::<u64>().is_ok_and(|number| number > 0)
    })
}

fn validate(source: &str) -> Result<Vec<Vec<String>>, String> {
    let transitions = parse_table(source, "## Legal stage transitions", TRANSITION_COLUMNS)?;
    let mut transition_stages = HashSet::new();
    for row in transitions {
        if !STAGES.contains(&row[0].as_str()) || !transition_stages.insert(row[0].clone()) {
            return Err("unknown or duplicate transition stage".into());
        }
        for destination in row[1].split(", ") {
            if destination != "none" && !STAGES.contains(&destination) {
                return Err("unknown transition destination".into());
            }
        }
    }
    if transition_stages.len() != STAGES.len() {
        return Err("transition table does not cover every stage".into());
    }

    let entries = parse_table(source, "## Canonical entries", ENTRY_COLUMNS)?;
    let mut pairs = HashSet::new();
    let mut owners = HashMap::new();
    for row in &entries {
        let [stage, reason, action, owner, exit, backoff, spend] = row.as_slice() else { unreachable!() };
        if !STAGES.contains(&stage.as_str()) || !machine_code(reason) || !machine_code(action)
            || !machine_code(owner) || !machine_code(exit) || !valid_backoff(backoff)
            || !valid_spend_limit(spend)
        {
            return Err("invalid registry value".into());
        }
        if !pairs.insert((reason.clone(), action.clone())) {
            return Err("duplicate reason/action pair".into());
        }
        if owners.insert(reason.clone(), owner.clone()).is_some_and(|previous| previous != *owner) {
            return Err("reason has conflicting sole owners".into());
        }
    }
    Ok(entries)
}

fn complete_fixture() -> String {
    let transitions = STAGES.iter().map(|stage| format!("| {stage} | none |")).collect::<Vec<_>>().join("\n");
    let entries = STAGES.iter().map(|stage| format!("| {stage} | {stage}_reason | {stage}_action | controller | on_event | event | 0 |")).collect::<Vec<_>>().join("\n");
    format!("## Legal stage transitions\n| stage | legal destinations |\n| --- | --- |\n{transitions}\n\n## Canonical entries\n| stage | reason | action | sole owner | automatic exit | backoff | spend limit |\n| --- | --- | --- | --- | --- | --- | --- |\n{entries}\n")
}

#[test]
fn complete_valid_fixture_covers_controller_stages() {
    assert!(validate(&complete_fixture()).is_ok());
}

#[test]
fn registry_rejects_malformed_and_incomplete_rows() {
    let malformed = complete_fixture().replace("| intake | none |", "intake | none |");
    assert!(validate(&malformed).is_err());
    let row = "| intake | intake_reason | intake_action | controller | on_event | event | 0 |";
    for (field, incomplete_row) in [
        ("stage", "|  | intake_reason | intake_action | controller | on_event | event | 0 |"),
        ("reason", "| intake |  | intake_action | controller | on_event | event | 0 |"),
        ("action", "| intake | intake_reason |  | controller | on_event | event | 0 |"),
        ("owner", "| intake | intake_reason | intake_action |  | on_event | event | 0 |"),
        ("exit", "| intake | intake_reason | intake_action | controller |  | event | 0 |"),
        ("backoff", "| intake | intake_reason | intake_action | controller | on_event |  | 0 |"),
        ("spend", "| intake | intake_reason | intake_action | controller | on_event | event |  |"),
    ] {
        let incomplete = complete_fixture().replacen(row, incomplete_row, 1);
        assert!(validate(&incomplete).is_err(), "field {field}");
    }
}

#[test]
fn registry_table_ends_at_a_following_heading_without_a_blank_line() {
    let source = complete_fixture().replace(
        "\n\n## Canonical entries",
        "\n## Canonical entries",
    );
    assert!(validate(&source).is_ok());
}

#[test]
fn registry_rejects_unknown_stages_and_invalid_formats() {
    assert!(validate(&complete_fixture().replacen("| intake | none |", "| unknown | none |", 1)).is_err());
    assert!(validate(&complete_fixture().replacen("| intake | intake_reason | intake_action | controller | on_event | event | 0 |", "| intake | intake_reason | intake_action | controller | on_event | tomorrow | 0 |", 1)).is_err());
    assert!(validate(&complete_fixture().replacen("| intake | intake_reason | intake_action | controller | on_event | event | 0 |", "| intake | intake_reason | intake_action | controller | on_event | event | unlimited |", 1)).is_err());
}

#[test]
fn registry_rejects_duplicate_pairs_and_conflicting_owners() {
    let duplicate = complete_fixture().replacen("verify_reason | verify_action", "build_reason | build_action", 1);
    assert!(validate(&duplicate).is_err());
    let conflict = complete_fixture().replacen("verify_reason | verify_action | controller", "build_reason | verify_action | builder", 1);
    assert!(validate(&conflict).is_err());
}

fn require_emitted_pairs(entries: &[Vec<String>], emitted: &[(&str, &str)]) -> Result<(), String> {
    for (reason, action) in emitted {
        if !entries.iter().any(|row| row[1] == *reason && row[2] == *action) {
            return Err("emitted reason/action pair is not registered".into());
        }
    }
    Ok(())
}

#[test]
fn registry_rejects_unregistered_emitted_pair() {
    let entries = validate(&complete_fixture()).unwrap();
    assert!(require_emitted_pairs(&entries, &[("emitted_reason", "emitted_action")]).is_err());
}

#[test]
fn committed_registry_is_complete_and_contains_acceptance_input_wait() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/autoship/current-state-registry.md");
    let source = fs::read_to_string(path).expect("committed registry");
    let entries = validate(&source).expect("valid committed registry");
    assert!(entries.iter().any(|row| {
        row[0] == "scope"
            && row[1] == "acceptance_contract_invalid"
            && row[2] == "await_acceptance_input_change"
            && row[4] == "on_changed_input"
            && row[5] == "event"
            && row[6] == "0"
    }));
}
