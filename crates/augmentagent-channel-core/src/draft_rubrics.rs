//! Offline rubric storage and replay only. No provider or drafting integration.
use anyhow::{bail, ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::CString,
    fs::File,
    io::{Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    path::{Component, Path},
};

fn fingerprint(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Scope {
    version: u8,
    channel: String,
    contact_tier: String,
    thread_type: String,
}
impl Scope {
    pub fn new(channel: &str, contact_tier: &str, thread_type: &str) -> Result<Self> {
        for value in [channel, contact_tier, thread_type] {
            ensure!(!value.is_empty() && value.len() <= 80 && value != "unknown"
                && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
                "unavailable scope");
        }
        Ok(Self { version: 1, channel: channel.into(), contact_tier: contact_tier.into(), thread_type: thread_type.into() })
    }
    pub fn id(&self) -> String {
        fingerprint(&serde_json::to_vec(self).expect("scope serialization"))
    }
}
#[derive(Default)]
pub struct ScopeConfig { pub enabled: bool }
impl ScopeConfig {
    pub fn live_available(&self) -> bool { false }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome { Approve, Revise, Skip }
#[derive(Clone)]
pub struct Example {
    pub id: String,
    pub action: String,
    pub thread: String,
    pub owner_attributed: bool,
    pub finished: bool,
    pub draft: String,
    pub feedback_draft: String,
    pub outcome: Outcome,
    pub scores: Vec<f64>,
}
#[derive(Clone, Copy)]
pub struct Policy { pub threshold: f64, pub minimum_per_class: usize }
impl Default for Policy {
    fn default() -> Self { Self { threshold: 0.70, minimum_per_class: 10 } }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Fit {
    pub auroc: Option<f64>,
    pub approved: usize,
    pub negative: usize,
    pub qualified: bool,
    pub excluded: BTreeMap<String, usize>,
}
fn disjoint(a: &[Example], b: &[Example]) -> Result<()> {
    for x in a {
        ensure!(!b.iter().any(|y| x.id == y.id || (!x.action.is_empty() && x.action == y.action)
            || (!x.thread.is_empty() && x.thread == y.thread)), "overlapping replay groups");
    }
    Ok(())
}
fn eligible(examples: &[Example]) -> (Vec<&Example>, BTreeMap<String, usize>) {
    let mut counts = BTreeMap::new();
    let mut accepted = Vec::new();
    for e in examples {
        let reason = if !e.owner_attributed { Some("unattributable") }
        else if !e.finished { Some("unfinished") }
        else if e.id.is_empty() || e.action.is_empty() || e.thread.is_empty()
            || e.draft.is_empty() || e.draft != e.feedback_draft { Some("unmatched") }
        else if examples.iter().filter(|x| x.id == e.id || x.action == e.action).count() > 1 { Some("duplicate") }
        else { None };
        if let Some(reason) = reason { *counts.entry(reason.into()).or_insert(0) += 1; }
        else { accepted.push(e); }
    }
    (accepted, counts)
}
pub fn qualify(training: &[Example], held_out: &[Example], criteria: usize, policy: Policy) -> Result<Fit> {
    ensure!((4..=8).contains(&criteria), "invalid criterion count");
    ensure!(policy.threshold.is_finite() && (0.70..=1.0).contains(&policy.threshold)
        && policy.minimum_per_class >= 10, "invalid qualification policy");
    disjoint(training, held_out)?;
    for e in training.iter().chain(held_out) {
        ensure!(e.scores.len() == criteria && e.scores.iter().all(|s| s.is_finite() && (0.0..=1.0).contains(s)),
            "invalid criterion scores");
    }
    let (examples, excluded) = eligible(held_out);
    let score = |e: &Example| e.scores.iter().sum::<f64>() / criteria as f64;
    let positive: Vec<_> = examples.iter().filter(|e| e.outcome == Outcome::Approve).map(|e| score(e)).collect();
    let negative: Vec<_> = examples.iter().filter(|e| e.outcome != Outcome::Approve).map(|e| score(e)).collect();
    let auroc = if positive.is_empty() || negative.is_empty() { None } else {
        let wins: f64 = positive.iter().flat_map(|p| negative.iter().map(move |n| if p > n { 1.0 } else if p == n { 0.5 } else { 0.0 })).sum();
        Some(wins / positive.len() as f64 / negative.len() as f64)
    };
    Ok(Fit { approved: positive.len(), negative: negative.len(),
        qualified: positive.len() >= policy.minimum_per_class && negative.len() >= policy.minimum_per_class
            && auroc.is_some_and(|v| v >= policy.threshold), auroc, excluded })
}
#[derive(Debug)]
pub struct Counts {
    pub total: usize, pub approve: usize, pub revise: usize, pub skip: usize,
    pub revise_rate: Option<f64>, pub skip_rate: Option<f64>,
    pub excluded: BTreeMap<String, usize>,
}
pub struct Summary { pub before: Counts, pub after: Counts }
fn counts(input: &[Example]) -> Counts {
    let (rows, excluded) = eligible(input);
    let total = rows.len();
    let count = |o| rows.iter().filter(|e| e.outcome == o).count();
    let revise = count(Outcome::Revise);
    let skip = count(Outcome::Skip);
    Counts { total, approve: count(Outcome::Approve), revise, skip,
        revise_rate: (total > 0).then(|| revise as f64 / total as f64),
        skip_rate: (total > 0).then(|| skip as f64 / total as f64), excluded }
}
pub fn summarize(before: &[Example], after: &[Example]) -> Result<Summary> {
    disjoint(before, after)?;
    Ok(Summary { before: counts(before), after: counts(after) })
}

// All filesystem access is descriptor-relative and refuses symlinks, including ancestors.
fn open_at(parent: &File, name: &str, flags: i32) -> Result<File> {
    let name = CString::new(name)?;
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o600) };
    if fd < 0 { return Err(std::io::Error::last_os_error().into()); }
    Ok(unsafe { File::from_raw_fd(fd) })
}
pub struct Repository { directory: File }
pub struct Page { pub proposal: bool, pub fingerprint: String }
#[derive(Serialize, Deserialize)]
struct StoredFit { fingerprint: String, fit: Fit }
impl Repository {
    pub fn new(root: &Path) -> Result<Self> {
        let mut directory = File::open(if root.is_absolute() { "/" } else { "." })?;
        for part in root.components() {
            match part {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(name) => {
                    directory = open_at(&directory, name.to_str().ok_or_else(|| anyhow::anyhow!("invalid root"))?, libc::O_RDONLY | libc::O_DIRECTORY)?;
                }
                _ => bail!("invalid root"),
            }
        }
        let name = CString::new("rubrics")?;
        let result = unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) };
        if result < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self { directory: open_at(&directory, "rubrics", libc::O_RDONLY | libc::O_DIRECTORY)? })
    }
    fn read_file(&self, name: &str) -> Result<String> {
        let mut content = String::new();
        open_at(&self.directory, name, libc::O_RDONLY | libc::O_NONBLOCK)?.read_to_string(&mut content)?;
        Ok(content)
    }
    fn create(&self, name: &str, content: &[u8]) -> Result<()> {
        let mut file = open_at(&self.directory, name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
        file.write_all(content)?;
        file.sync_all()?;
        Ok(())
    }
    pub fn read(&self, scope: &Scope) -> Result<String> { self.read_file(&format!("{}.md", scope.id())) }
    pub fn propose(&self, scope: &Scope, criteria: &[String]) -> Result<Page> {
        ensure!((4..=8).contains(&criteria.len()) && criteria.iter().all(|c| !c.trim().is_empty() && c.len() <= 500 && !c.contains(['\n', '\r'])), "invalid criteria");
        let content = format!("# Draft rubric v1\n\n{}", criteria.iter().enumerate().map(|(i,c)| format!("- C{}: {}\n", i+1,c)).collect::<String>());
        let name = format!("{}.md", scope.id());
        let proposal = match self.read(scope) {
            Ok(_) => true,
            Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => false,
            Err(e) => return Err(e),
        };
        let name = if proposal { format!("{}.proposal-{}.md", scope.id(), uuid::Uuid::new_v4()) } else { name };
        self.create(&name, content.as_bytes())?;
        Ok(Page { proposal, fingerprint: fingerprint(content.as_bytes()) })
    }
    pub fn record_fit(&self, scope: &Scope, expected: &str, fit: &Fit) -> Result<()> {
        ensure!(fingerprint(self.read(scope)?.as_bytes()) == expected, "rubric content changed");
        ensure!(fit.auroc.is_none_or(|a| a.is_finite() && (0.0..=1.0).contains(&a))
            && (!fit.qualified || (fit.approved >= 10 && fit.negative >= 10 && fit.auroc.is_some_and(|a| a >= 0.70))), "invalid fit");
        self.create(&format!("{}.{}.fit.json", scope.id(), expected),
            &serde_json::to_vec(&StoredFit { fingerprint: expected.into(), fit: fit.clone() })?)
    }
    pub fn fit(&self, scope: &Scope) -> Result<Option<Fit>> {
        let current = fingerprint(self.read(scope)?.as_bytes());
        let content = match self.read_file(&format!("{}.{}.fit.json", scope.id(), current)) {
            Ok(c) => c,
            Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => return Ok(None),
            Err(e) => return Err(e),
        };
        let stored: StoredFit = serde_json::from_str(&content)?;
        ensure!(stored.fingerprint == current, "invalid fit fingerprint");
        Ok(Some(stored.fit))
    }
}
