use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

const REGISTRY_HEADERS: [&str; 7] = [
    "stage",
    "reason",
    "action",
    "sole owner",
    "automatic exit",
    "backoff",
    "spend limit",
];

const STAGES: [&str; 12] = [
    "intake", "scope", "build", "verify", "review", "reconcile", "publish", "await_checks",
    "merge", "held", "retired", "merged",
];

#[derive(Debug, PartialEq, Eq)]
struct Row {
    stage: String,
    reason: String,
    action: String,
    owner: String,
    automatic_exit: String,
    backoff: String,
    spend_limit: String,
}

fn cells(line: &str) -> Result<Vec<String>, String> {
    let line = line.trim();
    if !line.starts_with('|') || !line.ends_with('|') {
        return Err("table row must begin and end with a pipe".into());
    }
    Ok(line[1..line.len() - 1]
        .split('|')
        .map(|cell| cell.trim().to_owned())
        .collect())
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

fn parse_table(markdown: &str, headers: &[&str]) -> Result<Vec<Vec<String>>, String> {
    let lines: Vec<_> = markdown.lines().collect();
    let header_index = lines
        .iter()
        .position(|line| cells(line).ok().as_deref() == Some(headers))
        .ok_or_else(|| format!("missing table headers: {}", headers.join(", ")))?;

    if !lines
        .get(header_index + 1)
        .is_some_and(|line| is_separator(line, headers.len()))
    {
        return Err("table header must be followed by a valid separator".into());
    }

    let mut rows = Vec::new();
    for line in &lines[header_index + 2..] {
        if line.trim().is_empty() {
            break;
        }
        if !line.trim_start().starts_with('|') {
            break;
        }
        let row = cells(line)?;
        if row.len() != headers.len() {
            return Err("table row has a different number of cells than its header".into());
        }
        rows.push(row);
    }
    if rows.is_empty() {
        return Err("table has no rows".into());
    }
    Ok(rows)
}

fn valid_backoff(value: &str) -> bool {
    value == "none"
        || value
            .strip_suffix(['s', 'm', 'h', 'd'])
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
}

fn valid_spend_limit(value: &str) -> bool {
    value == "none"
        || value == "0"
        || value
            .strip_suffix(" calls")
            .or_else(|| value.strip_suffix(" tokens"))
            .is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
            })
}

fn validate_registry(markdown: &str) -> Result<Vec<Row>, String> {
    let rows = parse_table(markdown, &REGISTRY_HEADERS)?;
    let mut pairs = HashSet::new();
    let mut owners = HashMap::new();
    rows.into_iter()
        .map(|cells| Row {
            stage: cells[0].clone(),
            reason: cells[1].clone(),
            action: cells[2].clone(),
            owner: cells[3].clone(),
            automatic_exit: cells[4].clone(),
            backoff: cells[5].clone(),
            spend_limit: cells[6].clone(),
        })
        .map(|row| {
            if [
                &row.stage,
                &row.reason,
                &row.action,
                &row.owner,
                &row.automatic_exit,
                &row.backoff,
                &row.spend_limit,
            ]
            .iter()
            .any(|value| value.is_empty())
            {
                return Err("registry fields must not be blank".into());
            }
            if !STAGES.contains(&row.stage.as_str()) {
                return Err(format!("unknown stage: {}", row.stage));
            }
            if !matches!(row.automatic_exit.as_str(), "yes" | "no") {
                return Err("automatic exit must be yes or no".into());
            }
            if !valid_backoff(&row.backoff) {
                return Err(format!("invalid backoff: {}", row.backoff));
            }
            if !valid_spend_limit(&row.spend_limit) {
                return Err(format!("invalid spend limit: {}", row.spend_limit));
            }
            if !pairs.insert((row.reason.clone(), row.action.clone())) {
                return Err("duplicate reason/action row".into());
            }
            if let Some(owner) = owners.insert(row.reason.clone(), row.owner.clone()) {
                if owner != row.owner {
                    return Err(format!("reason has multiple owners: {}", row.reason));
                }
            }
            Ok(row)
        })
        .collect()
}

fn registry_fixture(rows: &str) -> String {
    format!(
        "| stage | reason | action | sole owner | automatic exit | backoff | spend limit |\n         | --- | --- | --- | --- | --- | --- |\n{rows}\n"
    )
}

fn assert_registered(rows: &[Row], reason: &str, action: &str) -> Result<(), String> {
    rows.iter()
        .any(|row| row.reason == reason && row.action == action)
        .then_some(())
        .ok_or_else(|| format!("unregistered emitted pair: {reason} / {action}"))
}

fn validate_transitions(markdown: &str) -> Result<(), String> {
    let headers = ["stage", "legal next stages"];
    let rows = parse_table(markdown, &headers)?;
    let mut documented_stages = HashSet::new();

    for row in rows {
        if !STAGES.contains(&row[0].as_str()) {
            return Err(format!("unknown transition stage: {}", row[0]));
        }
        if !documented_stages.insert(row[0].clone()) {
            return Err(format!("duplicate transition stage: {}", row[0]));
        }
        if row[1].is_empty()
            || !row[1]
                .split(',')
                .map(str::trim)
                .all(|stage| STAGES.contains(&stage))
        {
            return Err(format!("invalid legal next stages: {}", row[1]));
        }
    }

    if documented_stages.len() != STAGES.len() {
        return Err("missing transition stage".into());
    }
    Ok(())
}

#[test]
fn complete_valid_fixture_is_accepted() {
    let fixture = registry_fixture(
        "| scope | acceptance_contract_invalid | await_acceptance_input_change | acceptance | yes | 1h | 0 |\n         | verify | ci_pending | await_checks | verification | yes | none | 10 calls |",
    );

    assert_eq!(validate_registry(&fixture).unwrap().len(), 2);
}

#[test]
fn malformed_rows_and_missing_required_fields_are_rejected() {
    assert!(validate_registry("| stage | reason | action |\\n| --- | --- | --- |").is_err());

    let malformed = "| stage | reason | action | sole owner | automatic exit | backoff | spend limit |\n                     | --- | --- | --- | --- | --- | --- |\n                     | scope | reason | action | owner | yes | none |";
    assert!(validate_registry(malformed).is_err());

    let incomplete = registry_fixture("| scope | reason | action |  | yes | none | 0 |");
    assert!(validate_registry(&incomplete).is_err());
}

#[test]
fn unknown_stages_and_invalid_formats_are_rejected() {
    let unknown = registry_fixture("| unknown | reason | action | owner | yes | none | 0 |");
    assert!(validate_registry(&unknown).is_err());

    let bad_backoff = registry_fixture("| scope | reason | action | owner | yes | someday | 0 |");
    assert!(validate_registry(&bad_backoff).is_err());

    let bad_spend = registry_fixture("| scope | reason | action | owner | yes | none | few |");
    assert!(validate_registry(&bad_spend).is_err());
}

#[test]
fn duplicate_pairs_and_conflicting_owners_are_rejected() {
    let duplicate = registry_fixture(
        "| scope | reason | action | owner | yes | none | 0 |\n         | scope | reason | action | owner | yes | none | 0 |",
    );
    assert!(validate_registry(&duplicate).is_err());

    let conflicting_owner = registry_fixture(
        "| scope | reason | action_one | owner_one | yes | none | 0 |\n         | scope | reason | action_two | owner_two | yes | none | 0 |",
    );
    assert!(validate_registry(&conflicting_owner).is_err());
}

#[test]
fn emitted_pair_without_registry_entry_is_rejected() {
    let rows = validate_registry(&registry_fixture(
        "| scope | registered_reason | registered_action | owner | yes | none | 0 |",
    ))
    .unwrap();

    assert!(assert_registered(&rows, "emitted_reason", "emitted_action").is_err());
}

#[test]
fn duplicate_or_missing_transition_stages_are_rejected() {
    let duplicate = [
        "| stage | legal next stages |",
        "| --- | --- |",
        "| intake | scope |",
        "| intake | retired |",
    ]
    .join("\n");
    assert!(validate_transitions(&duplicate).is_err());

    let missing = [
        "| stage | legal next stages |",
        "| --- | --- |",
        "| intake | scope |",
    ]
    .join("\n");
    assert!(validate_transitions(&missing).is_err());
}

#[test]
fn checked_in_registry_is_a_valid_complete_contract() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/autoship/current-state-registry.md");
    let document = fs::read_to_string(path).expect("checked-in registry must exist");
    let rows = validate_registry(&document).expect("registry entries must be valid");

    assert_registered(
        &rows,
        "acceptance_contract_invalid",
        "await_acceptance_input_change",
    )
    .unwrap();

    validate_transitions(&document).expect("transition table must be valid");
}
