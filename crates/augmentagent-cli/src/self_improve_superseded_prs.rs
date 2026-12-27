//! Bot PRs whose linked issue was resolved some other way.
//!
//! An autoship PR (`agent-fix/issue-N`) stays open when its issue is closed by
//! another PR, a human's or another bot's: nothing in the workflow loop looks
//! at it again, so it lingers until someone closes it by hand. The closed-target
//! sweep runs this pass first: every open PR authored by the autoship app whose
//! linked issues are all closed, either as completed by a different PR or by a
//! commit that is not on this PR's branch, or as not planned or a duplicate
//! with no closer, is closed with one comment naming why. The closed-target
//! settle that follows retires its workflow.
//!
//! It leaves alone: PRs by anyone else, PRs or issues routed away from autoship
//! (`autoship-manual`, the CI agent's label or branch), an issue that is still
//! open, closed as completed by hand with no closer, or closed by this PR's own
//! commit, and any PR whose workflow is owner-paused, leased or mid-operation.
//! The comment carries [`MARKER`], so a later pass never comments twice.
use super::*;
use tracing::debug;

pub(super) const MARKER: &str = "<!-- autoship:superseded-pr -->";
const LINKED_LIMIT: usize = 10;

/// One open bot PR whose linked issues include a closed one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    pub pr: u64,
    pub issues: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Close the PR. `None`: this pass already commented, close only.
    Close { comment: Option<String> },
    Keep(String),
}

/// `ship-systems-autoship[bot]` and `app/ship-systems-autoship` name the same app.
pub(super) fn app_slug(login: &str) -> &str {
    let login = login.trim();
    let login = login.strip_prefix("app/").unwrap_or(login);
    login.strip_suffix("[bot]").unwrap_or(login)
}

fn by_app(row: &serde_json::Value, app: &str) -> bool {
    !app.is_empty()
        && row.pointer("/author/__typename").and_then(|v| v.as_str()) == Some("Bot")
        && row.pointer("/author/login").and_then(|v| v.as_str()).is_some_and(|login| app_slug(login).eq_ignore_ascii_case(app))
}

/// A GraphQL row as `agent_claims::routed_away` reads it, or `None` when its
/// labels are missing or saturated, which cannot prove the absence of a
/// routing label.
fn routing_row(row: &serde_json::Value) -> Option<serde_json::Value> {
    let labels = row.pointer("/labels/nodes")?.as_array()?;
    if labels.len() >= 100 {
        return None;
    }
    Some(serde_json::json!({
        "headRefName": row["headRefName"],
        "labels": labels.iter().map(|label| serde_json::json!({"name": label["name"]})).collect::<Vec<_>>(),
    }))
}

fn routed(row: &serde_json::Value) -> bool {
    routing_row(row).is_none_or(|row| agent_claims::routed_away(&row).is_some())
}

/// Open bot PRs from one search page whose linked issues include a closed one.
pub(super) fn candidates(listing: &serde_json::Value, app: &str) -> Result<Vec<Candidate>> {
    let nodes = listing
        .pointer("/data/search/nodes")
        .and_then(|v| v.as_array())
        .context("bot PR listing unavailable")?;
    let mut found = Vec::new();
    for row in nodes {
        let Some(pr) = row["number"].as_u64().filter(|n| *n > 0) else { continue };
        if row["state"] != "OPEN" || row["isCrossRepository"] != false || !by_app(row, app) || routed(row) {
            continue;
        }
        let Some(refs) = row.pointer("/closingIssuesReferences/nodes").and_then(|v| v.as_array()) else { continue };
        if refs.is_empty() || refs.len() >= LINKED_LIMIT {
            continue;
        }
        if !refs.iter().any(|issue| issue["state"] == "CLOSED") {
            continue;
        }
        let issues: Vec<u64> = refs.iter().filter_map(|issue| issue["number"].as_u64().filter(|n| *n > 0)).collect();
        if issues.len() == refs.len() {
            found.push(Candidate { pr, issues });
        }
    }
    found.sort_by_key(|candidate| candidate.pr);
    found.dedup_by_key(|candidate| candidate.pr);
    Ok(found)
}

/// Why one linked issue no longer needs this PR, or why it still might.
fn resolution(pr: u64, number: u64, issue: &serde_json::Value, commits: Option<&[String]>) -> std::result::Result<String, String> {
    if issue["number"].as_u64() != Some(number) {
        return Err(format!("#{number} unavailable"));
    }
    if routed(issue) {
        return Err(format!("#{number} is routed away from autoship"));
    }
    if issue["state"] != "CLOSED" {
        return Err(format!("#{number} is still open"));
    }
    let closer = issue.pointer("/timelineItems/nodes/0/closer").filter(|v| !v.is_null());
    match (issue["stateReason"].as_str(), closer) {
        (Some("COMPLETED"), Some(closer)) => match closer["__typename"].as_str() {
            Some("PullRequest") => match closer["number"].as_u64() {
                Some(by) if by == pr => Err(format!("#{number} was closed by this PR")),
                Some(by) => Ok(format!("#{number} was resolved by #{by}.")),
                None => Err(format!("#{number} closer unknown")),
            },
            Some("Commit") => {
                let oid = closer["oid"].as_str().filter(|oid| oid.len() >= 7).ok_or(format!("#{number} closer unknown"))?;
                let commits = commits.ok_or(format!("#{number} closing commit cannot be checked against this branch"))?;
                if commits.iter().any(|own| own.eq_ignore_ascii_case(oid)) {
                    Err(format!("#{number} was closed by this PR's own commit"))
                } else {
                    Ok(format!("#{number} was resolved by commit {}.", &oid[..7]))
                }
            }
            _ => Err(format!("#{number} closer unknown")),
        },
        (Some("COMPLETED"), None) => Err(format!("#{number} was closed by hand with no closing PR or commit")),
        (Some("NOT_PLANNED"), None) => Ok(format!("#{number} was closed as not planned.")),
        (Some("DUPLICATE"), None) => Ok(format!("#{number} was closed as a duplicate.")),
        _ => Err(format!("#{number} was closed in a way this sweep does not act on")),
    }
}

/// The decision for one PR from a fresh observation of it and its issues
/// (`pullRequest` and `i<N>` per issue, as [`detail_query`] asks).
pub(super) fn verdict(pr: u64, app: &str, issues: &[u64], detail: &serde_json::Value) -> Verdict {
    let row = &detail["pullRequest"];
    if row["number"].as_u64() != Some(pr) {
        return Verdict::Keep("PR unavailable".into());
    }
    if row["state"] != "OPEN" {
        return Verdict::Keep("PR is no longer open".into());
    }
    if !by_app(row, app) {
        return Verdict::Keep("PR is not the autoship app's".into());
    }
    if routed(row) {
        return Verdict::Keep("PR is routed away from autoship".into());
    }
    if issues.is_empty() {
        return Verdict::Keep("PR links no issue".into());
    }
    let oids: Vec<String> = row
        .pointer("/commits/nodes")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|node| node.pointer("/commit/oid").and_then(|v| v.as_str()).map(str::to_string))
        .collect();
    let complete = row.pointer("/commits/totalCount").and_then(|v| v.as_u64()) == Some(oids.len() as u64);
    let commits = complete.then_some(oids.as_slice());
    let mut reasons = Vec::new();
    for number in issues {
        match resolution(pr, *number, &detail[format!("i{number}")], commits) {
            Ok(reason) => reasons.push(reason),
            Err(why) => return Verdict::Keep(why),
        }
    }
    let comments = row.pointer("/comments/nodes").and_then(|v| v.as_array());
    let Some(comments) = comments else { return Verdict::Keep("PR comments unavailable".into()) };
    let commented = comments
        .iter()
        .any(|comment| by_app(comment, app) && comment["body"].as_str().is_some_and(|body| body.contains(MARKER)));
    Verdict::Close {
        comment: (!commented).then(|| format!("Closing: {}\n\n{MARKER}", reasons.join(" "))),
    }
}

const LIST_QUERY: &str = "query($q:String!){search(query:$q,type:ISSUE,first:100){nodes{...on PullRequest{number state isCrossRepository headRefName author{__typename login} labels(first:100){nodes{name}} closingIssuesReferences(first:10){nodes{number state}}}}}}";

fn detail_query(issues: &[u64]) -> String {
    let mut query = String::from("query($owner:String!,$name:String!,$pr:Int!){repository(owner:$owner,name:$name){pullRequest(number:$pr){number state headRefName author{__typename login} labels(first:100){nodes{name}} commits(last:100){totalCount nodes{commit{oid}}} comments(last:100){nodes{body author{__typename login}}}}");
    for number in issues {
        query.push_str(&format!(" i{number}:issue(number:{number}){{number state stateReason labels(first:100){{nodes{{name}}}} timelineItems(itemTypes:[CLOSED_EVENT],last:1){{nodes{{...on ClosedEvent{{closer{{__typename ...on PullRequest{{number}} ...on Commit{{oid}}}}}}}}}}}}"));
    }
    query.push_str("}}");
    query
}

async fn graphql(repo: &Path, args: &[&str]) -> Result<serde_json::Value> {
    let (ok, out, _) = run(&gh_bin(), args, repo).await?;
    anyhow::ensure!(ok && out.len() <= 4 * 1024 * 1024, "GitHub GraphQL read failed");
    let value: serde_json::Value = serde_json::from_str(&out)?;
    anyhow::ensure!(value.get("errors").is_none_or(|e| e.is_null()), "GitHub GraphQL read returned errors");
    Ok(value)
}

/// Owner controls and live work on the PR's workflows hold the close: an
/// owner pause or follow-up, an active lease, an unresolved operation. A
/// closed-target fence does not; retiring is what it waits for.
fn held(path: &Path, repository: &str, pr: u64, issues: &[u64], now: i64) -> Result<Option<String>> {
    let Some(store) = crate::autoship_workflow::WorkflowStore::open_read_only(path)? else { return Ok(None) };
    let mut ids = std::collections::BTreeSet::new();
    ids.insert(store.resolve_pr(repository, pr)?.unwrap_or(crate::autoship_workflow::pr_workflow_id(repository, pr)?));
    for issue in issues {
        let id = crate::autoship_workflow::workflow_id(repository, *issue)?;
        if store.snapshot(&id)?.is_some_and(|row| row.pr == Some(pr)) {
            ids.insert(id);
        }
    }
    for id in ids {
        if let Err(error) = store.require_owner_dispatch(&id) {
            if error.to_string() != "target-closed-fenced" {
                return Ok(Some(format!("{id}: {error}")));
            }
        }
        let Some(row) = store.snapshot(&id)? else { continue };
        if row.lease_until_ms > now || !store.pending_operations(&id)?.is_empty() || store.merge_reconciliation_needed(&id)? {
            return Ok(Some(format!("{id}: leased or awaiting operation recovery")));
        }
    }
    Ok(None)
}

/// One pass for `repository`: returns the PRs closed. Every PR is observed
/// afresh just before it is closed; anything unreadable is left for later.
pub(super) async fn sweep(repo: &Path, path: &Path, repository: &str, now: i64) -> Result<Vec<u64>> {
    let app = agent_claims::autoship_login(repo).await.context("autoship identity unavailable")?;
    let app = app_slug(&app).to_string();
    anyhow::ensure!(!app.is_empty(), "autoship identity unavailable");
    let api = gh_budget::api_repository(repository);
    let (owner, name) = api.split_once('/').context("repository identity malformed")?;
    let search = format!("q=repo:{api} is:pr is:open author:app/{app}");
    let listing = graphql(repo, &["api", "graphql", "-f", &format!("query={LIST_QUERY}"), "-f", &search]).await?;
    let mut closed = Vec::new();
    for candidate in candidates(&listing, &app)? {
        let pr = candidate.pr;
        let detail = match graphql(repo, &["api", "graphql", "-f", &format!("query={}", detail_query(&candidate.issues)),
            "-f", &format!("owner={owner}"), "-f", &format!("name={name}"), "-F", &format!("pr={pr}")]).await {
            Ok(detail) => detail,
            Err(error) => { debug!(pr, "superseded PR check deferred: {error:#}"); continue; }
        };
        let detail = detail.pointer("/data/repository").cloned().unwrap_or_default();
        let comment = match verdict(pr, &app, &candidate.issues, &detail) {
            Verdict::Keep(why) => { debug!(pr, "bot PR kept open: {why}"); continue; }
            Verdict::Close { comment } => comment,
        };
        if let Some(why) = held(path, repository, pr, &candidate.issues, now)? {
            debug!(pr, "superseded bot PR held: {why}");
            continue;
        }
        let number = pr.to_string();
        let mut args = vec!["pr", "close", number.as_str(), "--repo", api.as_str()];
        if let Some(comment) = comment.as_deref() {
            args.extend(["--comment", comment]);
        }
        match run(&gh_bin(), &args, repo).await {
            Ok((true, _, _)) => {
                info!(pr, issues = ?candidate.issues, "linked issue resolved elsewhere; bot PR closed");
                closed.push(pr);
            }
            _ => warn!(pr, "closing superseded bot PR failed; retrying next sweep"),
        }
    }
    Ok(closed)
}
