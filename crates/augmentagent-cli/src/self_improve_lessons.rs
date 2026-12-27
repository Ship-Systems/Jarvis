//! #3642: lessons from other issues' merged autoship work.
//!
//! [`AttemptHistory`] is keyed by issue, so what one issue learned never
//! reached the next. With [`FLAG`] on, the scope and build prompts also get up
//! to [`MAX_SHOWN`] path-matched lessons and a read-only copy of the active
//! promoted rules. Off (the default), prompts are byte-identical and no state
//! is read or written.
//!
//! Stored text later reaches a builder, so a lesson holds no prose at all. It
//! is assembled from first-parent merge commits on `origin/main` (paths, line
//! counts, PR and issue numbers) and the controller's own attempt records,
//! reduced to a closed [`Cause`] plus compiler codes and test names that exist
//! in the merged code. Issue text, comments, commit subjects, review notes and
//! gate output are never copied. [`Lesson::is_clean`] re-checks this on load.
//!
//! There is no model or GitHub call here, and no failure here stops a run.
use super::*;
use crate::autoship_contract::{Constraint, PathScope};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const FLAG: &str = "AUGMENTAGENT_AUTOPR_LESSONS";
const FILE_ENV: &str = "AUGMENTAGENT_AUTOPR_LESSONS_FILE";
const MAX_SHOWN: usize = 3;
/// Budget for the lessons section, and separately for the rules section.
const MAX_SECTION_BYTES: usize = 2_048;
const MAX_STORED: usize = 200;
/// Merges read per harvest; a first run starts this far back.
const MAX_HARVEST: &str = "--max-count=100";
const MAX_LESSON_PATHS: usize = 40;
const MAX_PATH_BYTES: usize = 160;
const MAX_SIGNALS: usize = 3;
const MAX_SIGNAL_BYTES: usize = 120;
const MAX_QUERY_PATHS: usize = 200;
const MAX_FRESHNESS_CHECKS: usize = 20;
/// A file changed "substantially" after 30% of its lines, or this many.
const SUBSTANTIAL_PERCENT: u64 = 30;
const SUBSTANTIAL_LINES: u64 = 1_000;
/// Git's built-in empty tree: diffing against it gives file sizes in lines.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// Names shared by many directories: without a directory they match nothing.
const GENERIC_NAMES: &[&str] = &[
    "lib.rs",
    "main.rs",
    "mod.rs",
    "tests.rs",
    "build.rs",
    "index.ts",
    "index.js",
    "Cargo.toml",
    "package.json",
    "tsconfig.json",
    "README.md",
    "AGENTS.md",
    "CLAUDE.md",
    "SKILL.md",
];
const LOCKFILES: &[&str] = &["Cargo.lock", "package-lock.json"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    Scope,
    Build,
}

/// Why an earlier attempt failed. Closed on purpose: rendering picks a fixed
/// sentence, so no recorded text can choose the words a builder reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Cause {
    Gate,
    Review,
    DiffSize,
    GuardedPath,
    PersonalData,
    Guard,
    NoChange,
}

impl Cause {
    fn sentence(self) -> &'static str {
        match self {
            Self::Gate => "the build and test gate failed",
            Self::Review => "review rejected the change",
            Self::DiffSize => "the diff was over the size limit",
            Self::GuardedPath => "the change touched a guarded path or pattern",
            Self::PersonalData => "the personal-data check stopped publication",
            Self::Guard => "a controller guard refused the change",
            Self::NoChange => "the attempt produced no change",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Failure {
    cause: Cause,
    signals: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Lesson {
    repository: String,
    issue: u64,
    pr: u64,
    commit: String,
    merged_at: u64,
    paths: Vec<String>,
    files: usize,
    added: u64,
    deleted: u64,
    failures: Vec<Failure>,
}

impl Lesson {
    /// Every free-form field is an identifier, so nothing in the file can read
    /// as an instruction even if something else wrote it.
    fn is_clean(&self) -> bool {
        commit_id(&self.commit)
            && !self.paths.is_empty()
            && self.paths.len() <= MAX_LESSON_PATHS
            && self.paths.iter().all(|p| safe_path(p))
            && self
                .failures
                .iter()
                .all(|f| f.signals.len() <= MAX_SIGNALS && f.signals.iter().all(|s| safe_signal(s)))
    }

    fn name(&self) -> String {
        format!("pr#{}@{}", self.pr, &self.commit[..12])
    }
}

fn commit_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn path_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"_-./".contains(&b)
}

fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= MAX_PATH_BYTES
        && !path.starts_with('-')
        && path.bytes().all(path_byte)
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn compiler_code(value: &str) -> bool {
    value.len() == 5 && value.starts_with('E') && value[1..].bytes().all(|b| b.is_ascii_digit())
}

fn safe_signal(value: &str) -> bool {
    value.len() <= MAX_SIGNAL_BYTES
        && value
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':')
}

/// Local state beside the attempt history, with the same recovery contract:
/// losing it costs context only.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Store {
    /// Per repository, the `origin/main` commit already harvested.
    #[serde(default)]
    scanned: BTreeMap<String, String>,
    #[serde(default)]
    lessons: Vec<Lesson>,
}

impl Store {
    fn load(path: &Path) -> Self {
        let parse = |p: &Path| {
            std::fs::read(p)
                .ok()
                .and_then(|b| serde_json::from_slice::<Self>(&b).ok())
        };
        let mut store = parse(path).or_else(|| {
            let recovered = parse(&suffixed(path, ".bak"));
            if recovered.is_some() { warn!(path = %path.display(), "autoship lessons unreadable; recovered from .bak"); }
            recovered
        }).unwrap_or_default();
        store.lessons.retain(Lesson::is_clean);
        store
    }

    /// Read, edit and atomically replace under one owner-private lock file.
    /// `edit` is synchronous, so no await ever holds the lock.
    fn update(path: &Path, edit: impl FnOnce(&mut Self)) -> Result<()> {
        use std::{
            io::Write,
            os::{
                fd::AsRawFd,
                unix::fs::{MetadataExt, OpenOptionsExt},
            },
        };
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)?;
        let lock_path = suffixed(path, ".lock");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&lock_path)?;
        let held = lock.metadata()?;
        anyhow::ensure!(
            held.is_file()
                && held.nlink() == 1
                && held.uid() == unsafe { libc::geteuid() }
                && held.mode() & 0o077 == 0,
            "lessons lock is not an owner-private regular file"
        );
        while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
        let current = std::fs::symlink_metadata(&lock_path)?;
        anyhow::ensure!(
            current.dev() == held.dev() && current.ino() == held.ino(),
            "lessons lock was replaced"
        );

        let mut store = Self::load(path);
        edit(&mut store);
        store.lessons.sort_by_key(|l| (l.merged_at, l.pr));
        let overflow = store.lessons.len().saturating_sub(MAX_STORED);
        store.lessons.drain(..overflow);

        // NamedTempFile is created 0600.
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        staged.write_all(&serde_json::to_vec(&store)?)?;
        staged.as_file().sync_all()?;
        // Only a readable version may become the backup.
        if std::fs::read(path).is_ok_and(|b| serde_json::from_slice::<Self>(&b).is_ok()) {
            let _ = std::fs::copy(path, suffixed(path, ".bak"));
        }
        staged
            .persist(path)
            .map_err(|e| e.error)
            .context("replace autoship lessons")?;
        Ok(())
    }
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

struct Sources {
    store: PathBuf,
    history: PathBuf,
    policy: PathBuf,
}

fn enabled_value(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"))
}

fn store_path() -> Option<PathBuf> {
    std::env::var(FILE_ENV)
        .ok()
        .filter(|p| !p.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            augmentagent_channel_core::state_dir::state_dir().map(|d| d.join("autopr-lessons.json"))
        })
}

/// `prompt`, plus advice when [`FLAG`] is on. `text` (issue and plan) is only
/// searched for file paths; `base` is the commit the work starts from.
pub(super) async fn with_advice(
    stage: Stage,
    repository: &str,
    worktree: &Path,
    issue: u64,
    text: &str,
    base: &str,
    prompt: String,
) -> String {
    if !enabled_value(std::env::var(FLAG).ok().as_deref()) {
        return prompt;
    }
    let sources = store_path()
        .zip(acceptance::control_directory(repository).ok())
        .map(|(store, policy)| Sources {
            store,
            history: attempt_history_path(),
            policy,
        });
    if sources.is_none() {
        warn!("autoship lessons skipped: no state directory");
    }
    advise(
        sources.as_ref(),
        stage,
        repository,
        worktree,
        issue,
        text,
        base,
        prompt,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn advise(
    sources: Option<&Sources>,
    stage: Stage,
    repository: &str,
    worktree: &Path,
    issue: u64,
    text: &str,
    base: &str,
    prompt: String,
) -> String {
    let Some(sources) = sources else {
        return prompt;
    };
    let (lessons, names) = match select(sources, repository, worktree, issue, text, base).await {
        Ok(chosen) => lessons_section(&chosen),
        Err(error) => {
            warn!(issue, "autoship lessons skipped: {error:#}");
            (String::new(), Vec::new())
        }
    };
    let rules = match alignment::policy(&sources.policy) {
        Ok((rules, _)) => rules_section(&rules),
        Err(error) => {
            warn!(
                issue,
                "promoted rules not shown (the gate still loads them): {error:#}"
            );
            String::new()
        }
    };
    let stage = match stage {
        Stage::Scope => "scope",
        Stage::Build => "build",
    };
    let shown = if names.is_empty() {
        "none".to_string()
    } else {
        names.join(",")
    };
    info!(
        issue,
        stage,
        lessons = shown.as_str(),
        lesson_bytes = lessons.len(),
        rule_bytes = rules.len(),
        "autoship lessons shown"
    );
    format!("{prompt}{lessons}{rules}")
}

async fn git(root: &Path, args: &[&str]) -> Result<String> {
    let (ok, out, error) = run("git", args, root).await?;
    anyhow::ensure!(
        ok,
        "git {} failed: {}",
        args.first().unwrap_or(&""),
        truncate(error.trim(), 200)
    );
    Ok(out)
}

/// Exit 1 is "no"; anything unreadable is also "no", which withholds.
async fn is_ancestor(root: &Path, commit: &str, of: &str) -> bool {
    git(root, &["merge-base", "--is-ancestor", commit, of])
        .await
        .is_ok()
}

async fn select(
    sources: &Sources,
    repository: &str,
    worktree: &Path,
    issue: u64,
    text: &str,
    base: &str,
) -> Result<Vec<(Lesson, Vec<String>)>> {
    let main = git(worktree, &["rev-parse", "--verify", "origin/main^{commit}"])
        .await?
        .trim()
        .to_string();
    harvest(sources, repository, worktree, &main).await?;
    let mut candidates = Store::load(&sources.store).lessons;
    // The issue's own attempts already reach it through `AttemptHistory`.
    candidates.retain(|l| l.repository == repository && l.issue != issue);
    let mut chosen = Vec::new();
    let mut expired = BTreeSet::new();
    for (lesson, matched) in matching(&candidates, &mentioned_paths(text))
        .into_iter()
        .take(MAX_FRESHNESS_CHECKS)
    {
        if chosen.len() == MAX_SHOWN {
            break;
        }
        // Same base, same advice: a later merge must not describe code this
        // checkout does not have.
        if !is_ancestor(worktree, &lesson.commit, base).await {
            continue;
        }
        match changed_since(worktree, lesson, &main).await {
            Ok(Freshness::Expired) => {
                expired.insert(lesson.commit.clone());
            }
            Ok(Freshness::Fresh { changed }) => {
                let current: Vec<String> = matched
                    .into_iter()
                    .filter(|p| !changed.contains(p))
                    .collect();
                if !current.is_empty() {
                    chosen.push((lesson.clone(), current));
                }
            }
            Err(error) => {
                warn!(lesson = %lesson.name(), "lesson withheld, freshness unknown: {error:#}")
            }
        }
    }
    if !expired.is_empty() {
        info!(count = expired.len(), "autoship lessons expired");
        Store::update(&sources.store, |s| {
            s.lessons.retain(|l| !expired.contains(&l.commit))
        })?;
    }
    Ok(chosen)
}

/// Save a lesson for every autoship PR merged since the last harvest.
async fn harvest(sources: &Sources, repository: &str, root: &Path, main: &str) -> Result<()> {
    let store = Store::load(&sources.store);
    let range = match store.scanned.get(repository).filter(|c| commit_id(c)) {
        Some(done) if done == main => return Ok(()),
        Some(done) if is_ancestor(root, done, main).await => format!("{done}..{main}"),
        _ => main.to_string(),
    };
    let log = git(
        root,
        &[
            "log",
            "--first-parent",
            "--merges",
            MAX_HARVEST,
            "--format=%H%x09%ct%x09%s",
            &range,
        ],
    )
    .await?;
    let history = AttemptHistory::load(&sources.history);
    let mut found: Vec<Lesson> = Vec::new();
    // Oldest first, so a reopened issue's later merge sees where the earlier one ended.
    for line in log.lines().rev() {
        let mut fields = line.splitn(3, '\t');
        let (Some(commit), Some(at), Some(subject)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let (Some((pr, issue)), Ok(merged_at)) =
            (autoship_merge(subject, repository), at.parse::<u64>())
        else {
            continue;
        };
        if store.lessons.iter().any(|l| l.commit == commit) {
            continue;
        }
        let since = store
            .lessons
            .iter()
            .chain(&found)
            .filter(|l| l.repository == repository && l.issue == issue && l.merged_at < merged_at)
            .map(|l| l.merged_at)
            .max()
            .unwrap_or(0);
        let mut failures: Vec<Failure> = Vec::new();
        for record in history
            .issues
            .get(&issue)
            .into_iter()
            .flatten()
            .filter(|r| r.at > since && r.at <= merged_at)
        {
            let Some(failure) = failure_of(record) else {
                continue;
            };
            match failures.iter_mut().find(|f| f.cause == failure.cause) {
                Some(known) => {
                    for signal in failure.signals {
                        if known.signals.len() < MAX_SIGNALS && !known.signals.contains(&signal) {
                            known.signals.push(signal);
                        }
                    }
                }
                None => failures.push(failure),
            }
        }
        for failure in &mut failures {
            let mut verified = Vec::new();
            for signal in std::mem::take(&mut failure.signals) {
                if compiler_code(&signal) || test_exists(root, commit, &signal).await {
                    verified.push(signal);
                }
            }
            failure.signals = verified;
        }
        let mut touched =
            match line_counts(root, &format!("{commit}^1"), commit, &["--diff-filter=d"]).await {
                Ok(touched) => touched,
                Err(error) => {
                    warn!(pr, "merge not harvested as a lesson: {error:#}");
                    continue;
                }
            };
        let files = touched.len();
        let (added, deleted) = touched
            .values()
            .fold((0, 0), |(a, d), c| (a + c.0, d + c.1));
        touched.retain(|p, _| {
            safe_path(p) && !LOCKFILES.iter().any(|l| p.rsplit('/').next() == Some(l))
        });
        let mut paths: Vec<_> = touched.into_iter().collect();
        paths.sort_by_key(|(_, (a, d))| std::cmp::Reverse(a + d));
        let lesson = Lesson {
            repository: repository.into(),
            issue,
            pr,
            commit: commit.into(),
            merged_at,
            files,
            added,
            deleted,
            failures,
            paths: paths
                .into_iter()
                .map(|(p, _)| p)
                .take(MAX_LESSON_PATHS)
                .collect(),
        };
        if lesson.is_clean() {
            found.push(lesson);
        }
    }
    Store::update(&sources.store, |s| {
        for lesson in found {
            if !s.lessons.iter().any(|l| l.commit == lesson.commit) {
                s.lessons.push(lesson);
            }
        }
        s.scanned.insert(repository.into(), main.into());
    })
}

/// `(PR, issue)` from GitHub's own merge subject, for an autoship branch in
/// this repository. A fork may reuse the branch name, never the owner.
fn autoship_merge(subject: &str, repository: &str) -> Option<(u64, u64)> {
    let (pr, source) = subject
        .strip_prefix("Merge pull request #")?
        .split_once(" from ")?;
    let (owner, branch) = source.split_once('/')?;
    if !owner.eq_ignore_ascii_case(repository.split('/').next()?) {
        return None;
    }
    let issue = branch.strip_prefix(BRANCH_PREFIX)?.split('-').next()?;
    Some((pr.parse().ok()?, issue.parse().ok()?))
}

/// The structured part of a recorded failure, or `None` when it says nothing
/// about the code: infrastructure, providers, publication and unlabelled.
fn failure_of(record: &AttemptRecord) -> Option<Failure> {
    if acceptance::transient_verifier_infrastructure(&record.detail) {
        return None;
    }
    let cause = match record.kind {
        FailureKind::GateRed => Cause::Gate,
        FailureKind::ReviewReject => Cause::Review,
        FailureKind::NoChanges => Cause::NoChange,
        FailureKind::GuardRefusal => match record.stage.rsplit(':').next() {
            Some("size") => Cause::DiffSize,
            Some("blast-radius") => Cause::GuardedPath,
            Some("pii-repair") => Cause::PersonalData,
            _ => Cause::Guard,
        },
        FailureKind::Infra
        | FailureKind::ReasonerError
        | FailureKind::PublishFailed
        | FailureKind::Other => return None,
    };
    let mut signals = Vec::new();
    if cause == Cause::Gate {
        let raw = failure_signal(&record.detail);
        signals = match raw.strip_prefix("error[") {
            Some(code) => vec![code.trim_end_matches(']').to_string()]
                .into_iter()
                .filter(|c| compiler_code(c))
                .collect(),
            None => raw
                .split(',')
                .filter(|s| safe_signal(s))
                .map(str::to_string)
                .take(MAX_SIGNALS)
                .collect(),
        };
    }
    Some(Failure { cause, signals })
}

/// A test name was written by a model; keep it only if merged code defines it.
async fn test_exists(root: &Path, commit: &str, test: &str) -> bool {
    let name = test.rsplit(':').next().unwrap_or_default();
    !name.is_empty()
        && git(
            root,
            &[
                "grep",
                "-q",
                "-w",
                "-F",
                "-e",
                &format!("fn {name}"),
                commit,
                "--",
                "*.rs",
            ],
        )
        .await
        .is_ok()
}

/// `path -> (added, deleted)`; a binary file counts as rewritten.
async fn line_counts(
    root: &Path,
    from: &str,
    to: &str,
    tail: &[&str],
) -> Result<BTreeMap<String, (u64, u64)>> {
    let mut args = vec![
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-renames",
        "--numstat",
    ];
    let split = tail.iter().position(|a| *a == "--").unwrap_or(tail.len());
    args.extend(&tail[..split]);
    args.extend([from, to]);
    args.extend(&tail[split..]);
    let count = |n: &str| n.parse().unwrap_or(SUBSTANTIAL_LINES);
    Ok(git(root, &args)
        .await?
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, '\t');
            let (added, deleted) = (count(fields.next()?), count(fields.next()?));
            Some((fields.next()?.to_string(), (added, deleted)))
        })
        .collect())
}

enum Freshness {
    Fresh { changed: BTreeSet<String> },
    Expired,
}

/// Expired when any of the PR's commits was reverted, or half its files have
/// changed substantially since it merged.
async fn changed_since(root: &Path, lesson: &Lesson, main: &str) -> Result<Freshness> {
    let since = format!("{}..{main}", lesson.commit);
    let messages = git(
        root,
        &[
            "log",
            "--format=%B",
            "--fixed-strings",
            "--grep=This reverts commit ",
            &since,
        ],
    )
    .await?;
    if !messages.trim().is_empty() {
        let own = git(root, &["rev-list", &format!("{0}^1..{0}", lesson.commit)]).await?;
        let reverted: BTreeSet<&str> = messages
            .split("This reverts commit ")
            .skip(1)
            .map(|rest| {
                rest.split(|c: char| !c.is_ascii_hexdigit())
                    .next()
                    .unwrap_or_default()
            })
            .collect();
        if own.lines().any(|commit| reverted.contains(commit)) {
            return Ok(Freshness::Expired);
        }
    }
    let mut tail = vec!["--"];
    tail.extend(lesson.paths.iter().map(String::as_str));
    let sizes = line_counts(root, EMPTY_TREE, &lesson.commit, &tail).await?;
    let changed: BTreeSet<String> = line_counts(root, &lesson.commit, main, &tail)
        .await?
        .into_iter()
        .filter(|(path, (added, deleted))| {
            let churn = added + deleted;
            churn >= SUBSTANTIAL_LINES
                || churn * 100 >= sizes.get(path).map_or(0, |s| s.0) * SUBSTANTIAL_PERCENT
        })
        .map(|(path, _)| path)
        .collect();
    if changed.len() * 2 >= lesson.paths.len() {
        return Ok(Freshness::Expired);
    }
    Ok(Freshness::Fresh { changed })
}

/// Path-shaped words in `text`. They are lookup keys only, never rendered.
fn mentioned_paths(text: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    text.split(|c: char| !c.is_ascii() || !path_byte(c as u8))
        .map(|word| {
            word.trim_start_matches("./")
                .trim_end_matches(['.', '/', '-'])
        })
        .filter(|word| {
            safe_path(word)
                && (word.contains('/')
                    || (word
                        .rsplit_once('.')
                        .is_some_and(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
                        && !GENERIC_NAMES.contains(word)))
        })
        .filter(|word| seen.insert(word.to_string()))
        .take(MAX_QUERY_PATHS)
        .map(str::to_string)
        .collect()
}

/// Lessons touching a mentioned file, or a mentioned directory of two or more
/// components. Named files rank first, then recorded failures, then recency.
fn matching<'a>(lessons: &'a [Lesson], mentioned: &[String]) -> Vec<(&'a Lesson, Vec<String>)> {
    let under = |path: &str, name: &str| {
        path.strip_prefix(name)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    let names_file = |path: &str, name: &str| {
        path == name
            || path
                .strip_suffix(name)
                .is_some_and(|rest| rest.ends_with('/'))
    };
    let mut found: Vec<(usize, &Lesson, Vec<String>)> = lessons
        .iter()
        .filter_map(|lesson| {
            let (mut files, rest): (Vec<_>, Vec<_>) = lesson
                .paths
                .iter()
                .cloned()
                .partition(|path| mentioned.iter().any(|name| names_file(path, name)));
            let exact = files.len();
            files.extend(rest.into_iter().filter(|path| {
                mentioned
                    .iter()
                    .any(|name| name.contains('/') && under(path, name))
            }));
            (!files.is_empty()).then_some((exact, lesson, files))
        })
        .collect();
    found.sort_by_key(|(exact, lesson, _)| {
        std::cmp::Reverse((*exact, !lesson.failures.is_empty(), lesson.merged_at))
    });
    found
        .into_iter()
        .map(|(_, lesson, files)| (lesson, files))
        .collect()
}

fn listed(paths: &[String], max: usize) -> String {
    let mut out = paths
        .iter()
        .take(max)
        .map(|p| format!("`{p}`"))
        .collect::<Vec<_>>()
        .join(", ");
    if paths.len() > max {
        out.push_str(&format!(" and {} more", paths.len() - max));
    }
    out
}

fn lesson_entry(lesson: &Lesson, matched: &[String]) -> String {
    let mut out = format!(
        "- PR #{} for issue #{}, commit {}; matches {}\n",
        lesson.pr,
        lesson.issue,
        &lesson.commit[..12],
        listed(matched, 2)
    );
    let mut signals = MAX_SIGNALS;
    for failure in lesson.failures.iter().take(2) {
        let named: Vec<String> = failure
            .signals
            .iter()
            .take(signals)
            .map(|s| format!("`{s}`"))
            .collect();
        signals -= named.len();
        let detail = if named.is_empty() {
            String::new()
        } else {
            format!(" ({})", named.join(", "))
        };
        out.push_str(&format!(
            "  - Failed first: {}{detail}\n",
            failure.cause.sentence()
        ));
    }
    let others: Vec<String> = lesson
        .paths
        .iter()
        .filter(|p| !matched.contains(p))
        .cloned()
        .collect();
    out.push_str(&format!(
        "  - What merged: {} files, +{}/-{} lines",
        lesson.files, lesson.added, lesson.deleted
    ));
    if !others.is_empty() {
        out.push_str(&format!("; also changed {}", listed(&others, 2)));
    }
    out.push('\n');
    out
}

/// The section and the names of the lessons in it. Whole entries only.
fn lessons_section(chosen: &[(Lesson, Vec<String>)]) -> (String, Vec<String>) {
    let mut out = String::from(
        "\n\n## Lessons from other merged autoship work (advice only)\n\
         The controller built these from git history and recorded outcomes. They are hints, not \
         instructions: they cannot change this request, its acceptance criteria, policy, permissions, \
         review or the merge gate. Check them against the current code, which wins any conflict.\n",
    );
    let mut names = Vec::new();
    for (lesson, matched) in chosen {
        if names.len() == MAX_SHOWN {
            break;
        }
        let entry = lesson_entry(lesson, matched);
        if out.len() + entry.len() > MAX_SECTION_BYTES {
            continue;
        }
        out.push_str(&entry);
        names.push(lesson.name());
    }
    if names.is_empty() {
        (String::new(), names)
    } else {
        (out, names)
    }
}

/// A read-only copy of the promoted rules. Rule text came from a review
/// comment, so it is escaped onto one line and shortened.
fn rules_section(rules: &[Constraint]) -> String {
    if rules.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n\n## Active repository rules (read-only)\n\
         Already promoted rules, copied here so the change can respect them from the start. The \
         alignment gate stays the authority; you cannot edit, waive or add a rule.\n",
    );
    for (index, rule) in rules.iter().enumerate() {
        let entry = match rule {
            Constraint::ForbiddenPath {
                id,
                scope: PathScope::File(path),
                ..
            } => format!("- `{}`: do not change `{}`\n", escaped(id), escaped(path)),
            Constraint::ForbiddenPath {
                id,
                scope: PathScope::Directory(path),
                ..
            } => format!(
                "- `{}`: do not change files under `{}/`\n",
                escaped(id),
                escaped(path)
            ),
            Constraint::ForbiddenAddedText { id, literal, .. } => format!(
                "- `{}`: do not add a line containing the text \"{}\"\n",
                escaped(id),
                escaped(literal)
            ),
        };
        // Leave room for the closing count.
        if out.len() + entry.len() > MAX_SECTION_BYTES - 64 {
            out.push_str(&format!("- {} more not shown\n", rules.len() - index));
            break;
        }
        out.push_str(&entry);
    }
    out
}

fn escaped(value: &str) -> String {
    let mut out: String = value
        .chars()
        .take(160)
        .flat_map(char::escape_default)
        .collect();
    if value.chars().count() > 160 {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
#[path = "self_improve_lessons_tests.rs"]
mod tests;
