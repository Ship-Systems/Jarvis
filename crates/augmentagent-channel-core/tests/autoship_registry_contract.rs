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
        if entry.backoff != "none"
            && entry.backoff != "fixed polling"
            && !entry.backoff.starts_with("exponential ")
        {
            return Err(format!("invalid backoff {}", entry.backoff));
        }
        if entry.spend != "none" && !entry.spend.starts_with("bounded ") {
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

fn source_emitted_pairs() -> Result<BTreeSet<(String, String)>, String> {
    let source = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../augmentagent-cli/src/autoship_workflow.rs"),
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

#[test]
fn registry_is_complete_and_historical_documents_link_to_it() {
    let registry = registry();
    let stages = registered_stages(&registry).expect("stage registry parses");
    let entries = table_rows(&registry).expect("registry parses");
    validate(&entries, &stages).expect("registry is internally consistent");
    require_coverage(&entries, &source_emitted_pairs().expect("autoship sources parse"))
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
