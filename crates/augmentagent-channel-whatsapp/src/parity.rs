//! Runtime-checked WhatsApp parity inventory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use augmentagent_approval_discord::owner_commands::OWNER_COMMANDS;
use serde::{Deserialize, Serialize};

pub const MATRIX_PATH: &str = "docs/whatsapp-parity-matrix.json";
pub const APPROVAL_VERBS: [&str; 9] = [
    "approve", "skip", "revise", "refine", "recompose", "schedule", "send_now",
    "cancel_schedule", "back_to_queue",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityStatus {
    Supported,
    Blocked,
}

/// The WhatsApp capability column. Matrix rows must cover each key.
pub const WHATSAPP_CAPABILITIES: [(&str, CapabilityStatus); 17] = [
    ("identity", CapabilityStatus::Blocked),
    ("transport", CapabilityStatus::Blocked),
    ("lifecycle", CapabilityStatus::Blocked),
    ("recovery", CapabilityStatus::Blocked),
    ("owner-control", CapabilityStatus::Blocked),
    ("interaction", CapabilityStatus::Blocked),
    ("tools", CapabilityStatus::Blocked),
    ("conversation", CapabilityStatus::Blocked),
    ("approvals", CapabilityStatus::Blocked),
    ("contact-send", CapabilityStatus::Blocked),
    ("scheduling", CapabilityStatus::Blocked),
    ("process-controls", CapabilityStatus::Blocked),
    ("attachments", CapabilityStatus::Blocked),
    ("delivery", CapabilityStatus::Blocked),
    ("notifications", CapabilityStatus::Blocked),
    ("subscriptions", CapabilityStatus::Blocked),
    ("voice", CapabilityStatus::Blocked),
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParityMatrix {
    pub rows: Vec<ParityRow>,
    pub owner_commands: BTreeMap<String, Mapping>,
    pub approval_verbs: BTreeMap<String, Mapping>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParityRow {
    pub issue: u32,
    pub capabilities: Vec<String>,
    pub tests: Vec<String>,
    pub status: Status,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub blocker_issue: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Supported,
    Blocked,
    UnverifiedLive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    pub status: MappingStatus,
    #[serde(default)]
    pub test: Option<String>,
    #[serde(default)]
    pub blocker_issue: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MappingStatus {
    Mapped,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParityError {
    MissingIssueRow(u32),
    DuplicateIssueRow(u32),
    MissingOwnerCommand(String),
    MissingApprovalVerb(String),
    InvalidMapping(String),
    TestNotFound { row: u32, test: String },
    TestIgnored { row: u32, test: String },
    NoNamedTest(u32),
    UnknownCapability { row: u32, capability: String },
    UncoveredCapability(String),
    UnsupportedCapability { row: u32, capability: String },
    IncompleteBlocker(u32),
}

pub fn load(path: &Path) -> anyhow::Result<ParityMatrix> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| anyhow::anyhow!("read {}: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| anyhow::anyhow!("parse {}: {error}", path.display()))
}

pub fn check(matrix: &ParityMatrix) -> Result<(), Vec<ParityError>> {
    let mut errors = Vec::new();
    let mut counts = BTreeMap::new();
    for row in &matrix.rows {
        *counts.entry(row.issue).or_insert(0usize) += 1;
    }
    for issue in 1226..=1242 {
        match counts.get(&issue).copied().unwrap_or_default() {
            0 => errors.push(ParityError::MissingIssueRow(issue)),
            1 => {}
            _ => errors.push(ParityError::DuplicateIssueRow(issue)),
        }
    }

    let finder = TestFinder::new();
    for command in OWNER_COMMANDS {
        if !matrix.owner_commands.contains_key(command.name) {
            errors.push(ParityError::MissingOwnerCommand(command.name.into()));
        }
    }
    for verb in APPROVAL_VERBS {
        if !matrix.approval_verbs.contains_key(verb) {
            errors.push(ParityError::MissingApprovalVerb(verb.into()));
        }
    }
    for (name, mapping) in matrix.owner_commands.iter().chain(matrix.approval_verbs.iter()) {
        let valid = match mapping.status {
            MappingStatus::Mapped => mapping
                .test
                .as_deref()
                .is_some_and(|test| matches!(finder.find(test), TestState::Found)),
            MappingStatus::Blocked => mapping.blocker_issue.unwrap_or_default() > 0,
        };
        if !valid {
            errors.push(ParityError::InvalidMapping(name.clone()));
        }
    }

    let mut covered = BTreeSet::new();
    for row in &matrix.rows {
        if row.tests.is_empty() {
            errors.push(ParityError::NoNamedTest(row.issue));
        }
        for capability in &row.capabilities {
            match capability_status(capability) {
                None => errors.push(ParityError::UnknownCapability {
                    row: row.issue,
                    capability: capability.clone(),
                }),
                Some(status) => {
                    covered.insert(capability.as_str());
                    if row.status == Status::Supported && status != CapabilityStatus::Supported {
                        errors.push(ParityError::UnsupportedCapability {
                            row: row.issue,
                            capability: capability.clone(),
                        });
                    }
                }
            }
        }
        if matches!(row.status, Status::Blocked | Status::UnverifiedLive)
            && (row.reason.as_deref().map_or(true, |reason| reason.trim().is_empty())
                || row.blocker_issue.unwrap_or_default() == 0)
        {
            errors.push(ParityError::IncompleteBlocker(row.issue));
        }
        for test in &row.tests {
            match finder.find(test) {
                TestState::Found => {}
                TestState::Ignored => errors.push(ParityError::TestIgnored {
                    row: row.issue,
                    test: test.clone(),
                }),
                TestState::Missing => errors.push(ParityError::TestNotFound {
                    row: row.issue,
                    test: test.clone(),
                }),
            }
        }
    }
    for (capability, _) in WHATSAPP_CAPABILITIES {
        if !covered.contains(capability) {
            errors.push(ParityError::UncoveredCapability(capability.into()));
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors) }
}

fn capability_status(name: &str) -> Option<CapabilityStatus> {
    WHATSAPP_CAPABILITIES.iter().find(|(key, _)| *key == name).map(|(_, status)| *status)
}

enum TestState {
    Found,
    Ignored,
    Missing,
}

struct TestFinder {
    source: String,
}

impl TestFinder {
    fn new() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut source = String::new();
        for directory in ["src", "tests"] {
            collect_rust(&root.join(directory), &mut source);
        }
        Self { source }
    }

    fn find(&self, name: &str) -> TestState {
        let needle = format!("fn {name}");
        let mut source = self.source.as_str();
        while let Some(at) = source.find(&needle) {
            let tail = &source[at + needle.len()..];
            if tail.trim_start().starts_with('(') {
                let mut lines = source[..at].lines().rev();
                let mut attributes = Vec::new();
                while let Some(line) = lines.next() {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    if line.starts_with("#[") {
                        attributes.push(line);
                        continue;
                    }
                    break;
                }
                let attributes = attributes.join(" ");
                return if attributes.contains("#[ignore") {
                    TestState::Ignored
                } else if attributes.contains("#[test]") || attributes.contains("#[tokio::test]") {
                    TestState::Found
                } else {
                    TestState::Missing
                };
            }
            source = tail;
        }
        TestState::Missing
    }
}

fn collect_rust(directory: &Path, output: &mut String) {
    let Ok(entries) = std::fs::read_dir(directory) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rust(&path, output);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            if let Ok(text) = std::fs::read_to_string(path) {
                output.push_str(&text);
                output.push('\n');
            }
        }
    }
}
