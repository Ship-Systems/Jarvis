use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

/// The controller's `Stage` variants are the stage vocabulary, so the registry
/// has to describe all of them and nothing else.
const STAGES: [&str; 12] = [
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
const HISTORICAL_MARKER: &str = "<!-- AUTOSHIP-HISTORICAL:";
const STAGE_COLUMNS: [&str; 2] = ["From", "Legal next stages"];
const REQUIRED_COLUMNS: [&str; 7] = [
    "Reason",
    "Action",
    "Stage",
    "Owner",
    "Automatic exit",
    "Backoff",
    "Spend limit",
];

fn registry() -> String {
    fs::read_to_string(docs_root().join("current-state-registry.md"))
        .expect("registry document is readable")
}

fn cells(line: &str) -> Vec<&str> {
    line.trim_matches('|').split('|').map(str::trim).collect()
}

fn require_separator(line: Option<&str>, columns: usize) -> Result<(), String> {
    let line = line.map(str::trim).unwrap_or_default();
    let separator = cells(line);
    if !line.starts_with('|')
        || !line.ends_with('|')
        || separator.len() != columns
        || separator
            .iter()
            .any(|cell| cell.len() < 3 || !cell.bytes().all(|byte| byte == b'-'))
    {
        return Err(format!("malformed table separator: {line}"));
    }
    Ok(())
}

fn registered_stages(document: &str) -> Result<BTreeSet<String>, String> {
    let header = format!("| {} |", STAGE_COLUMNS.join(" | "));
    let start = document
        .lines()
        .position(|line| line.trim() == header)
        .ok_or("stage table header missing")?;
    require_separator(document.lines().nth(start + 1), STAGE_COLUMNS.len())?;
    let rows: Vec<_> = document
        .lines()
        .skip(start + 2)
        .map(str::trim)
        .take_while(|line| line.starts_with('|'))
        .map(|line| {
            let cells = cells(line);
            if cells.len() != STAGE_COLUMNS.len() || cells.iter().any(|cell| cell.is_empty()) {
                return Err(format!("malformed stage row: {line}"));
            }
            Ok((cells[0], cells[1]))
        })
        .collect::<Result<_, _>>()?;
    let stages: BTreeSet<_> = rows.iter().map(|(stage, _)| (*stage).to_owned()).collect();
    if stages.is_empty() {
        return Err("registry has no stages".into());
    }
    if stages.len() != rows.len() {
        return Err("duplicate stage row".into());
    }
    for (_, next) in rows {
        if next.split(", ").any(|stage| !stages.contains(stage)) {
            return Err(format!("unknown legal next stage: {next}"));
        }
    }
    Ok(stages)
}

fn require_controller_stages(stages: &BTreeSet<String>) -> Result<(), String> {
    for stage in STAGES {
        if !stages.contains(stage) {
            return Err(format!("stage {stage} is not registered"));
        }
    }
    if stages.len() != STAGES.len() {
        return Err("registry describes a stage the controller does not have".into());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Entry {
    reason: String,
    action: String,
    stage: String,
    owner: String,
    exit: String,
    backoff: String,
    spend: String,
}

fn table_rows(document: &str) -> Result<Vec<Entry>, String> {
    let header = format!("| {} |", REQUIRED_COLUMNS.join(" | "));
    let start = document
        .lines()
        .position(|line| line.trim() == header)
        .ok_or("registry table header missing")?;
    require_separator(document.lines().nth(start + 1), REQUIRED_COLUMNS.len())?;
    let mut rows = Vec::new();
    for line in document.lines().skip(start + 2) {
        let line = line.trim();
        if !line.starts_with('|') {
            break;
        }
        let cells = cells(line);
        if cells.len() != REQUIRED_COLUMNS.len() || cells.iter().any(|cell| cell.is_empty()) {
            return Err(format!("malformed registry row: {line}"));
        }
        rows.push(Entry {
            reason: cells[0].into(),
            action: cells[1].into(),
            stage: cells[2].into(),
            owner: cells[3].into(),
            exit: cells[4].into(),
            backoff: cells[5].into(),
            spend: cells[6].into(),
        });
    }
    if rows.is_empty() {
        return Err("registry has no rows".into());
    }
    Ok(rows)
}

fn machine_code(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn component(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
}

fn minutes(value: &str) -> Option<u64> {
    let (number, scale) = value
        .strip_suffix('m')
        .map(|number| (number, 1))
        .or_else(|| value.strip_suffix('h').map(|number| (number, 60)))?;
    number
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0)
        .map(|number| number * scale)
}

/// `none`, observation polling, or `exponential <floor>-<ceiling>` in whole
/// minutes or hours with a ceiling above the floor.
fn valid_backoff(value: &str) -> bool {
    if value == "none" || value == "fixed polling" {
        return true;
    }
    let Some(window) = value.strip_prefix("exponential ") else {
        return false;
    };
    let Some((floor, ceiling)) = window.split_once('-') else {
        return false;
    };
    match (minutes(floor), minutes(ceiling)) {
        (Some(floor), Some(ceiling)) => floor < ceiling,
        _ => false,
    }
}

/// `none`, or `bounded <count> <unit>` with a positive count.
fn valid_spend_limit(value: &str) -> bool {
    if value == "none" {
        return true;
    }
    let Some(limit) = value.strip_prefix("bounded ") else {
        return false;
    };
    let Some((count, unit)) = limit.split_once(' ') else {
        return false;
    };
    count.parse::<u64>().is_ok_and(|count| count > 0) && !unit.trim().is_empty()
}

fn validate(entries: &[Entry], stages: &BTreeSet<String>) -> Result<(), String> {
    let mut pairs = BTreeSet::new();
    let mut owners = BTreeMap::new();
    for entry in entries {
        if !stages.contains(entry.stage.as_str()) {
            return Err(format!("unknown stage {}", entry.stage));
        }
        if !machine_code(&entry.reason) || !machine_code(&entry.action) {
            return Err(format!(
                "reason and action must be machine codes: {}/{}",
                entry.reason, entry.action
            ));
        }
        if !component(&entry.owner) {
            return Err(format!("invalid owner {}", entry.owner));
        }
        if entry.exit == "none" {
            return Err(format!("{} declares no automatic exit", entry.reason));
        }
        if !pairs.insert((entry.reason.clone(), entry.action.clone())) {
            return Err(format!(
                "duplicate reason/action pair {}/{}",
                entry.reason, entry.action
            ));
        }
        if let Some(previous) = owners.insert(entry.reason.clone(), entry.owner.clone()) {
            if previous != entry.owner {
                return Err(format!("duplicate component ownership for {}", entry.reason));
            }
        }
        if !valid_backoff(&entry.backoff) {
            return Err(format!("invalid backoff {}", entry.backoff));
        }
        if !valid_spend_limit(&entry.spend) {
            return Err(format!("invalid spend limit {}", entry.spend));
        }
    }
    Ok(())
}

fn validate_document(document: &str) -> Result<Vec<Entry>, String> {
    let stages = registered_stages(document)?;
    require_controller_stages(&stages)?;
    let entries = table_rows(document)?;
    validate(&entries, &stages)?;
    Ok(entries)
}

fn docs_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/autoship")
}

fn emitted_pairs(source: &str, declaration: &str) -> Result<BTreeSet<(String, String)>, String> {
    let start = source
        .find(declaration)
        .ok_or_else(|| format!("missing bounded declaration {declaration}"))?;
    let declaration = &source[start..];
    let end = declaration
        .find("];")
        .ok_or_else(|| format!("unterminated bounded declaration {declaration}"))?;
    let declaration = &declaration[..end];
    let mut pairs = BTreeSet::new();
    let mut rest = declaration;
    while let Some(start) = rest.find("(\"") {
        rest = &rest[start + 2..];
        let Some((reason, tail)) = rest.split_once("\",") else {
            return Err("malformed emitted reason".into());
        };
        let tail = tail.trim_start();
        let Some(tail) = tail.strip_prefix("\"") else {
            return Err("emitted action is dynamic".into());
        };
        let Some((action, tail)) = tail.split_once("\"") else {
            return Err("malformed emitted action".into());
        };
        if !machine_code(reason) || !machine_code(action) {
            return Err("emitted reason/action must be a literal machine code".into());
        }
        pairs.insert((reason.into(), action.into()));
        rest = tail;
    }
    if pairs.is_empty() {
        return Err(format!("no emitted pairs in {declaration}"));
    }
    Ok(pairs)
}

fn source_emitted_pairs() -> Result<BTreeSet<(String, String)>, String> {
    let source = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../augmentagent-cli/src/autoship_workflow.rs"),
    )
    .map_err(|error| error.to_string())?;
    let mut pairs = emitted_pairs(&source, "const TERMINAL_PARK_RECOVERY_REASONS")?;
    pairs.extend(emitted_pairs(&source, "const INITIAL_INPUT_WAITS")?);
    Ok(pairs)
}

fn require_coverage(entries: &[Entry], emitted: &BTreeSet<(String, String)>) -> Result<(), String> {
    let registered: BTreeSet<_> = entries
        .iter()
        .map(|entry| (entry.reason.clone(), entry.action.clone()))
        .collect();
    for pair in emitted {
        if !registered.contains(pair) {
            return Err(format!("unregistered emitted pair {}/{}", pair.0, pair.1));
        }
    }
    Ok(())
}

fn fixture_row(cells: [&str; 7]) -> String {
    format!("| {} |", cells.join(" | "))
}

const INTAKE_ROW: [&str; 7] = [
    "intake_reason",
    "intake_action",
    "intake",
    "stage-controller",
    "intake checkpoint is recorded",
    "none",
    "none",
];

fn complete_fixture() -> String {
    let stages = STAGES
        .map(|stage| format!("| {stage} | {stage} |"))
        .join("\n");
    let entries = STAGES
        .map(|stage| {
            fixture_row([
                &format!("{stage}_reason"),
                &format!("{stage}_action"),
                stage,
                "stage-controller",
                &format!("{stage} checkpoint is recorded"),
                "none",
                "none",
            ])
        })
        .join("\n");
    format!(
        "## Stages and legal transitions\n\n| {} |\n| --- | --- |\n{stages}\n\n## Reason and action registry\n\n| {} |\n| --- | --- | --- | --- | --- | --- | --- |\n{entries}\n",
        STAGE_COLUMNS.join(" | "),
        REQUIRED_COLUMNS.join(" | "),
    )
}

#[test]
fn registry_is_complete_and_historical_documents_link_to_it() {
    let registry = registry();
    let entries = validate_document(&registry).expect("registry is internally consistent");
    require_coverage(&entries, &source_emitted_pairs().expect("autoship sources parse"))
        .expect("every emitted pair is registered");
    assert!(
        entries.iter().any(|entry| entry.reason == "acceptance_contract_invalid"
            && entry.action == "await_acceptance_input_change"
            && entry.stage == "scope"),
        "the acceptance-input wait is not registered"
    );

    for path in fs::read_dir(docs_root()).unwrap().map(Result::unwrap) {
        let path = path.path();
        if path.file_name().unwrap() == "current-state-registry.md"
            || path.extension().is_none_or(|extension| extension != "md")
        {
            continue;
        }
        let document = fs::read_to_string(&path).unwrap();
        assert!(
            document.contains(HISTORICAL_MARKER) && document.contains("current-state-registry.md"),
            "{} is not visibly historical", path.display()
        );
    }
}

#[test]
fn registry_rejects_unregistered_pair_duplicate_owner_and_malformed_rows() {
    let valid = "| Reason | Action | Stage | Owner | Automatic exit | Backoff | Spend limit |\n| --- | --- | --- | --- | --- | --- | --- |\n| known | continue | scope | scope-controller | completion | none | bounded 1 attempt |";
    let entries = table_rows(valid).unwrap();
    let stages = BTreeSet::from([String::from("scope")]);
    validate(&entries, &stages).unwrap();

    let emitted = BTreeSet::from([(String::from("unknown"), String::from("continue"))]);
    assert!(require_coverage(&entries, &emitted).is_err());

    let duplicate_owner = valid.replace(
        "| known | continue | scope | scope-controller | completion | none | bounded 1 attempt |",
        "| known | continue | scope | scope-controller | completion | none | bounded 1 attempt |\n| known | wait | scope | recovery-sweep | completion | none | bounded 1 attempt |",
    );
    assert!(validate(&table_rows(&duplicate_owner).unwrap(), &stages).is_err());
    assert!(table_rows("| Reason | Action | Stage | Owner | Automatic exit | Backoff | Spend limit |\n| --- | --- | --- | --- | --- | --- |\n| broken |").is_err());

    let original_stage_table = "| From | Legal next stages |\n| --- | --- |\n| intake | scope, held, retired |\n| scope | held, retired |\n| held | intake, scope, retired |\n| retired | retired |";
    assert!(registered_stages(original_stage_table).is_ok());
    assert!(registered_stages(&original_stage_table.replace("scope, held, retired", "scope, unregistered")).is_err());
    assert!(registered_stages(&format!("{original_stage_table}\n| scope | held |")).is_err());
}

#[test]
fn complete_valid_fixture_covers_controller_stages() {
    let entries = validate_document(&complete_fixture()).expect("fixture is a valid registry");
    assert_eq!(entries.len(), STAGES.len());
}

#[test]
fn registry_rejects_malformed_and_incomplete_rows() {
    for (index, column) in REQUIRED_COLUMNS.iter().enumerate() {
        let mut incomplete = INTAKE_ROW;
        incomplete[index] = "";
        let document = complete_fixture().replacen(
            &fixture_row(INTAKE_ROW),
            &fixture_row(incomplete),
            1,
        );
        assert!(validate_document(&document).is_err(), "empty {column}");
    }

    let dropped_cell = complete_fixture().replacen(
        &fixture_row(INTAKE_ROW),
        "| intake_reason | intake_action | intake | stage-controller | none | none |",
        1,
    );
    assert!(validate_document(&dropped_cell).is_err());

    let malformed_separator = complete_fixture().replacen(
        "| --- | --- | --- | --- | --- | --- | --- |",
        "| --- | --- | --- | --- | --- | --- |",
        1,
    );
    assert!(validate_document(&malformed_separator).is_err());
}

#[test]
fn registry_table_ends_at_a_following_heading_without_a_blank_line() {
    let document = complete_fixture().replacen("\n\n## Reason and action registry", "\n## Reason and action registry", 1);
    assert!(validate_document(&document).is_ok());
}

#[test]
fn registry_requires_every_controller_stage() {
    let missing = complete_fixture().replacen("| merged | merged |\n", "", 1);
    let stages = registered_stages(&missing).expect("stage table still parses");
    assert!(require_controller_stages(&stages).is_err());

    let unknown = complete_fixture().replacen("| merged | merged |", "| archived | archived |", 1);
    let stages = registered_stages(&unknown).expect("stage table still parses");
    assert!(require_controller_stages(&stages).is_err());
}

#[test]
fn registry_rejects_unknown_stages_and_invalid_limits() {
    let swapped = |cells: [&str; 7]| {
        complete_fixture().replacen(&fixture_row(INTAKE_ROW), &fixture_row(cells), 1)
    };
    let with = |index: usize, value: &'static str| {
        let mut cells = INTAKE_ROW;
        cells[index] = value;
        swapped(cells)
    };

    assert!(validate_document(&with(2, "unregistered")).is_err());
    assert!(validate_document(&with(0, "Intake Reason")).is_err());
    assert!(validate_document(&with(1, "intake-action")).is_err());
    assert!(validate_document(&with(3, "Stage Controller")).is_err());
    assert!(validate_document(&with(4, "none")).is_err());

    for backoff in [
        "tomorrow",
        "exponential 5m",
        "exponential 60m-5m",
        "exponential 0m-5m",
        "exponential 5x-60x",
    ] {
        assert!(validate_document(&with(5, backoff)).is_err(), "backoff {backoff}");
    }
    for spend in ["unlimited", "bounded", "bounded 0 attempts", "bounded many attempts"] {
        assert!(validate_document(&with(6, spend)).is_err(), "spend {spend}");
    }
    assert!(validate_document(&with(5, "exponential 5m-1h")).is_ok());
    assert!(validate_document(&with(6, "bounded 8 attempts")).is_ok());
}

#[test]
fn registry_rejects_duplicate_pairs_and_conflicting_owners() {
    let duplicate = complete_fixture().replacen(
        "| verify_reason | verify_action |",
        "| build_reason | build_action |",
        1,
    );
    assert!(validate_document(&duplicate).is_err());

    let conflict = complete_fixture().replacen(
        "| verify_reason | verify_action | verify | stage-controller |",
        "| build_reason | verify_action | verify | verify-controller |",
        1,
    );
    assert!(validate_document(&conflict).is_err());
}
