//! #3458 — `docs/autoship/current-state-registry.md` is the checked-in contract
//! for autoship current-state descriptions. The parser below is deliberately
//! dependency-free and offline so the registry stays plain readable Markdown and
//! this test never reaches the network, the environment or production data. It
//! reads checked-in text only and runs no controller code, so it constrains the
//! document rather than the binaries built from those sources.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

fn registry() -> String {
    fs::read_to_string(docs_root().join("current-state-registry.md"))
        .expect("registry document is readable")
}
const HISTORICAL_MARKER: &str = "<!-- AUTOSHIP-HISTORICAL:";
const REQUIRED_COLUMNS: [&str; 7] = [
    "Reason",
    "Action",
    "Stage",
    "Owner",
    "Automatic exit",
    "Backoff",
    "Spend limit",
];

fn registered_stages(document: &str) -> Result<BTreeSet<String>, String> {
    let start = document
        .lines()
        .position(|line| line.trim() == "| From | Legal next stages |")
        .ok_or("stage table header missing")?;
    let rows: Vec<_> = document
        .lines()
        .skip(start + 2)
        .map(str::trim)
        .take_while(|line| line.starts_with('|'))
        .map(|line| {
            let cells: Vec<_> = line.trim_matches('|').split('|').map(str::trim).collect();
            if cells.len() != 2 || cells.iter().any(|cell| cell.is_empty()) {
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

/// The controller `Stage` vocabulary in its serialized snake-case form, read
/// out of `autoship_workflow::Stage` rather than copied here: a hand-kept list
/// would let a new variant land with no registry row and still pass.
fn stage_vocabulary(source: &str) -> Result<BTreeSet<String>, String> {
    let start = source
        .find("pub enum Stage {")
        .ok_or("missing Stage declaration")?;
    let body = &source[start..];
    let open = body.find('{').expect("the matched declaration opens a body");
    let end = body.find('}').ok_or("unterminated Stage declaration")?;
    let stages = body[open + 1..end]
        .split(',')
        .map(str::trim)
        .filter(|variant| !variant.is_empty())
        .map(|variant| {
            if !variant.chars().all(|character| character.is_ascii_alphanumeric()) {
                return Err(format!("unexpected Stage variant: {variant}"));
            }
            Ok(snake_case(variant))
        })
        .collect::<Result<BTreeSet<_>, _>>()?;
    if stages.is_empty() {
        return Err("Stage declares no variants".into());
    }
    Ok(stages)
}

fn snake_case(variant: &str) -> String {
    let mut name = String::new();
    for (index, character) in variant.char_indices() {
        if character.is_ascii_uppercase() && index > 0 {
            name.push('_');
        }
        name.push(character.to_ascii_lowercase());
    }
    name
}

/// Every `Stage` variant needs its own legal-next-stage row; an undocumented
/// stage is a state no reader can place.
fn require_stage_vocabulary(
    stages: &BTreeSet<String>,
    vocabulary: &BTreeSet<String>,
) -> Result<(), String> {
    if stages != vocabulary {
        return Err(format!("stage table does not match the controller stages: {stages:?}"));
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
    let mut rows = Vec::new();
    for line in document.lines().skip(start + 2) {
        let line = line.trim();
        if !line.starts_with('|') {
            break;
        }
        let cells: Vec<_> = line
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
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

/// An unsigned count of seconds, minutes or hours (`30s`, `15m`, `1h`).
fn valid_duration(value: &str) -> bool {
    value.strip_suffix(['s', 'm', 'h']).is_some_and(|count| {
        !count.is_empty() && count.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// `none`, `fixed polling` (observation, not retry), or an exponential range
/// written as `exponential <from>-<to>` (`exponential 5m-60m`).
fn valid_backoff(value: &str) -> bool {
    value == "none"
        || value == "fixed polling"
        || value
            .strip_prefix("exponential ")
            .and_then(|range| range.split_once('-'))
            .is_some_and(|(from, to)| valid_duration(from) && valid_duration(to))
}

/// `none`, or an unsigned budget with its unit (`bounded 8 attempts`).
fn valid_spend_limit(value: &str) -> bool {
    value == "none"
        || value
            .strip_prefix("bounded ")
            .and_then(|budget| budget.split_once(' '))
            .is_some_and(|(count, unit)| {
                !count.is_empty()
                    && count.bytes().all(|byte| byte.is_ascii_digit())
                    && !unit.is_empty()
            })
}

fn validate(entries: &[Entry], stages: &BTreeSet<String>) -> Result<(), String> {
    let mut pairs = BTreeSet::new();
    let mut owners = BTreeMap::new();
    for entry in entries {
        if !stages.contains(entry.stage.as_str()) {
            return Err(format!("unknown stage {}", entry.stage));
        }
        if !pairs.insert((entry.reason.clone(), entry.action.clone())) {
            return Err(format!("duplicate reason/action pair {}/{}", entry.reason, entry.action));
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
        if !reason
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            || !action
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
        {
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

fn controller_source() -> String {
    fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../augmentagent-cli/src/autoship_workflow.rs"),
    )
    .expect("controller source is readable")
}

fn source_emitted_pairs(source: &str) -> Result<BTreeSet<(String, String)>, String> {
    let mut pairs = emitted_pairs(source, "const TERMINAL_PARK_RECOVERY_REASONS")?;
    pairs.extend(emitted_pairs(source, "const INITIAL_INPUT_WAITS")?);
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

/// Fixtures are built from `REQUIRED_COLUMNS` so a header change cannot leave a
/// "valid" fixture that the parser silently rejects.
fn fixture(rows: &[&str]) -> String {
    let mut lines = vec![
        format!("| {} |", REQUIRED_COLUMNS.join(" | ")),
        format!("|{}", " --- |".repeat(REQUIRED_COLUMNS.len())),
    ];
    lines.extend(rows.iter().map(|row| (*row).to_owned()));
    lines.join("\n")
}

const VALID_ROW: &str =
    "| known | continue | scope | scope-controller | completion | none | bounded 1 attempt |";

fn fixture_stages() -> BTreeSet<String> {
    BTreeSet::from([String::from("scope")])
}

#[test]
fn registry_is_complete_and_historical_documents_link_to_it() {
    let registry = registry();
    let source = controller_source();
    let stages = registered_stages(&registry).expect("stage registry parses");
    let vocabulary = stage_vocabulary(&source).expect("controller stages parse");
    require_stage_vocabulary(&stages, &vocabulary).expect("every controller stage is documented");
    let entries = table_rows(&registry).expect("registry parses");
    validate(&entries, &stages).expect("registry is internally consistent");
    require_coverage(&entries, &source_emitted_pairs(&source).expect("autoship sources parse"))
        .expect("every emitted pair is registered");

    for path in fs::read_dir(docs_root()).unwrap().map(Result::unwrap) {
        let path = path.path();
        if path.file_name().unwrap() == "current-state-registry.md"
            || path.extension().is_none_or(|extension| extension != "md")
        {
            continue;
        }
        let document = fs::read_to_string(&path).unwrap();
        assert!(
            document.contains(HISTORICAL_MARKER)
                && document.contains("current-state-registry.md"),
            "{} is not visibly historical", path.display()
        );
    }
}

#[test]
fn registry_rejects_unregistered_pair_duplicate_owner_and_malformed_rows() {
    let valid = fixture(&[VALID_ROW]);
    let entries = table_rows(&valid).unwrap();
    let stages = fixture_stages();
    validate(&entries, &stages).unwrap();

    let emitted = BTreeSet::from([(String::from("unknown"), String::from("continue"))]);
    assert!(require_coverage(&entries, &emitted).is_err());

    let duplicate_owner = fixture(&[
        VALID_ROW,
        "| known | wait | scope | recovery-sweep | completion | none | bounded 1 attempt |",
    ]);
    assert!(validate(&table_rows(&duplicate_owner).unwrap(), &stages).is_err());
    assert!(table_rows(&fixture(&["| broken |"])).is_err());

    let original_stage_table = "| From | Legal next stages |\n| --- | --- |\n| intake | scope, held, retired |\n| scope | held, retired |\n| held | intake, scope, retired |\n| retired | retired |";
    assert!(registered_stages(original_stage_table).is_ok());
    assert!(registered_stages(&original_stage_table.replace("scope, held, retired", "scope, unregistered")).is_err());
    assert!(registered_stages(&format!("{original_stage_table}\n| scope | held |")).is_err());
}

#[test]
fn the_stage_table_must_cover_every_controller_variant() {
    let declaration = "pub enum Stage {\n    Intake,\n    Scope,\n    AwaitChecks,\n}";
    let vocabulary = stage_vocabulary(declaration).unwrap();
    assert_eq!(
        vocabulary,
        BTreeSet::from([
            String::from("intake"),
            String::from("scope"),
            String::from("await_checks"),
        ])
    );

    let short_table = "| From | Legal next stages |\n| --- | --- |\n| intake | scope |\n| scope | intake |";
    assert!(require_stage_vocabulary(&registered_stages(short_table).unwrap(), &vocabulary).is_err());
    let full_table = format!("{short_table}\n| await_checks | scope |");
    assert!(require_stage_vocabulary(&registered_stages(&full_table).unwrap(), &vocabulary).is_ok());

    assert!(stage_vocabulary("pub enum Other {\n    Intake,\n}").is_err());
    assert!(stage_vocabulary("pub enum Stage {\n}").is_err());
    assert!(stage_vocabulary("pub enum Stage {\n    Intake(String),\n}").is_err());
}

#[test]
fn missing_required_fields_are_rejected() {
    let blank_owner = fixture(&[&VALID_ROW.replace("| scope-controller |", "|  |")]);
    assert!(table_rows(&blank_owner).is_err());

    let missing_column = [
        "| Reason | Action | Stage | Owner | Automatic exit | Backoff |",
        "| --- | --- | --- | --- | --- | --- |",
        "| known | continue | scope | scope-controller | completion | none |",
    ]
    .join("\n");
    assert!(table_rows(&missing_column).is_err());

    let extra_column = fixture(&[&VALID_ROW.replace("bounded 1 attempt |", "bounded 1 attempt | extra |")]);
    assert!(table_rows(&extra_column).is_err());

    assert!(table_rows(&fixture(&[])).is_err());
}

#[test]
fn unknown_stages_and_duplicate_pairs_are_rejected() {
    let unknown_stage = fixture(&[&VALID_ROW.replace("| scope |", "| triage |")]);
    assert!(validate(&table_rows(&unknown_stage).unwrap(), &fixture_stages()).is_err());

    let duplicate_pair = fixture(&[VALID_ROW, VALID_ROW]);
    assert!(validate(&table_rows(&duplicate_pair).unwrap(), &fixture_stages()).is_err());
}

#[test]
fn invalid_backoff_and_spend_limit_formats_are_rejected() {
    for backoff in ["soon", "15 minutes", "exponential 5-60", "exponential 5m", "polling"] {
        let entries =
            table_rows(&fixture(&[&VALID_ROW.replace("| none |", &format!("| {backoff} |"))]))
                .unwrap();
        assert!(
            validate(&entries, &fixture_stages()).is_err(),
            "accepted backoff {backoff}"
        );
    }
    for spend in ["many", "bounded attempts", "bounded 4", "4 attempts"] {
        let entries = table_rows(&fixture(&[
            &VALID_ROW.replace("| bounded 1 attempt |", &format!("| {spend} |"))
        ]))
        .unwrap();
        assert!(
            validate(&entries, &fixture_stages()).is_err(),
            "accepted spend limit {spend}"
        );
    }
}
