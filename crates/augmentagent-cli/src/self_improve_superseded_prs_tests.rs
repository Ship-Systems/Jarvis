//! Bot PRs whose linked issue was resolved by another PR or commit are closed
//! once, with a comment, and their workflow retires. Everything else stays.
use super::superseded_prs::{candidates, verdict, Candidate, Verdict, MARKER};
use serde_json::{json, Value};

const APP: &str = "ship-systems-autoship";
const OWN: &str = "1111111111111111111111111111111111111111";
const OTHER: &str = "2222222222222222222222222222222222222222";

fn bot() -> Value {
    json!({"__typename": "Bot", "login": APP})
}

fn pr(labels: &[&str], branch: &str, author: Value, comments: Vec<Value>) -> Value {
    json!({"number": 42, "state": "OPEN", "headRefName": branch, "author": author,
        "labels": {"nodes": labels.iter().map(|name| json!({"name": name})).collect::<Vec<_>>()},
        "commits": {"totalCount": 1, "nodes": [{"commit": {"oid": OWN}}]},
        "comments": {"nodes": comments}})
}

fn issue(number: u64, state: &str, reason: Option<&str>, closer: Value, labels: &[&str]) -> Value {
    json!({"number": number, "state": state, "stateReason": reason,
        "labels": {"nodes": labels.iter().map(|name| json!({"name": name})).collect::<Vec<_>>()},
        "timelineItems": {"nodes": if state == "CLOSED" {vec![json!({"closer": closer})]} else {vec![]}}})
}

fn by_pr(number: u64) -> Value {
    json!({"__typename": "PullRequest", "number": number})
}

fn by_commit(oid: &str) -> Value {
    json!({"__typename": "Commit", "oid": oid})
}

fn detail(pr: Value, issues: &[Value]) -> Value {
    let mut detail = json!({"pullRequest": pr});
    for issue in issues {
        detail[format!("i{}", issue["number"])] = issue.clone();
    }
    detail
}

fn bot_pr() -> Value {
    pr(&[], "agent-fix/issue-7", bot(), vec![])
}

fn closes(verdict: Verdict) -> String {
    match verdict {
        Verdict::Close { comment: Some(comment) } => comment,
        other => panic!("expected a close with a comment, got {other:?}"),
    }
}

fn keeps(verdict: Verdict) {
    assert!(matches!(verdict, Verdict::Keep(_)), "expected the PR kept open, got {verdict:?}");
}

/// Triage 2026-12-14: an autoship PR whose issue another PR closed lingered.
#[test]
fn issue_closed_by_another_pr_closes_the_bot_pr_with_one_comment() {
    let comment = closes(verdict(42, APP, &[7], &detail(bot_pr(), &[issue(7, "CLOSED", Some("COMPLETED"), by_pr(50), &[])])));
    assert!(comment.starts_with("Closing: #7 was resolved by #50."), "{comment}");
    assert!(comment.contains(MARKER), "idempotency marker missing: {comment}");
}

#[test]
fn issue_closed_by_a_commit_not_on_this_branch_closes_the_bot_pr() {
    let comment = closes(verdict(42, APP, &[7], &detail(bot_pr(), &[issue(7, "CLOSED", Some("COMPLETED"), by_commit(OTHER), &[])])));
    assert!(comment.starts_with("Closing: #7 was resolved by commit 2222222."), "{comment}");
}

#[test]
fn issue_closed_as_not_planned_with_no_closer_says_so() {
    let comment = closes(verdict(42, APP, &[7], &detail(bot_pr(), &[issue(7, "CLOSED", Some("NOT_PLANNED"), Value::Null, &[])])));
    assert!(comment.starts_with("Closing: #7 was closed as not planned."), "{comment}");
}

#[test]
fn issue_closed_as_duplicate_with_no_closer_says_so() {
    let comment = closes(verdict(42, APP, &[7], &detail(bot_pr(), &[issue(7, "CLOSED", Some("DUPLICATE"), Value::Null, &[])])));
    assert!(comment.starts_with("Closing: #7 was closed as a duplicate."), "{comment}");
}

#[test]
fn an_open_issue_keeps_the_pr() {
    keeps(verdict(42, APP, &[7], &detail(bot_pr(), &[issue(7, "OPEN", None, Value::Null, &[])])));
}

#[test]
fn an_issue_closed_by_this_pr_or_its_own_commit_keeps_the_pr() {
    keeps(verdict(42, APP, &[7], &detail(bot_pr(), &[issue(7, "CLOSED", Some("COMPLETED"), by_pr(42), &[])])));
    keeps(verdict(42, APP, &[7], &detail(bot_pr(), &[issue(7, "CLOSED", Some("COMPLETED"), by_commit(OWN), &[])])));
}

/// A commit closer can only be ruled out when every commit of the PR is known.
#[test]
fn a_commit_closer_against_an_incomplete_commit_list_keeps_the_pr() {
    let mut row = bot_pr();
    row["commits"]["totalCount"] = json!(101);
    keeps(verdict(42, APP, &[7], &detail(row, &[issue(7, "CLOSED", Some("COMPLETED"), by_commit(OTHER), &[])])));
}

/// Closed as completed by hand, with no PR or commit: left to the owner.
#[test]
fn completed_with_no_closer_keeps_the_pr() {
    keeps(verdict(42, APP, &[7], &detail(bot_pr(), &[issue(7, "CLOSED", Some("COMPLETED"), Value::Null, &[])])));
}

#[test]
fn not_planned_with_a_pr_closer_keeps_the_pr() {
    keeps(verdict(42, APP, &[7], &detail(bot_pr(), &[issue(7, "CLOSED", Some("NOT_PLANNED"), by_pr(50), &[])])));
}

#[test]
fn only_the_autoship_apps_prs_are_closed() {
    let closed = issue(7, "CLOSED", Some("COMPLETED"), by_pr(50), &[]);
    for author in [json!({"__typename": "User", "login": APP}), json!({"__typename": "Bot", "login": "dependabot"}),
        json!({"__typename": "User", "login": "nolan"}), Value::Null] {
        keeps(verdict(42, APP, &[7], &detail(pr(&[], "agent-fix/issue-7", author, vec![]), &[closed.clone()])));
    }
    // The app's login in any of GitHub's spellings is the app.
    closes(verdict(42, APP, &[7], &detail(pr(&[], "agent-fix/issue-7", json!({"__typename": "Bot", "login": "ship-systems-autoship[bot]"}), vec![]), &[closed])));
}

/// Manual routing: `autoship-manual`, the CI agent's label or branch, on the
/// PR or on its issue, keeps automation off the PR.
#[test]
fn prs_and_issues_routed_away_from_autoship_are_never_closed() {
    let closed = |labels: &[&str]| issue(7, "CLOSED", Some("COMPLETED"), by_pr(50), labels);
    keeps(verdict(42, APP, &[7], &detail(pr(&["autoship-manual"], "agent-fix/issue-7", bot(), vec![]), &[closed(&[])])));
    keeps(verdict(42, APP, &[7], &detail(pr(&["ci-agent"], "agent-fix/issue-7", bot(), vec![]), &[closed(&[])])));
    keeps(verdict(42, APP, &[7], &detail(pr(&[], "ci-agent/fix-7", bot(), vec![]), &[closed(&[])])));
    keeps(verdict(42, APP, &[7], &detail(bot_pr(), &[closed(&["autoship-manual"])])));
    keeps(verdict(42, APP, &[7], &detail(bot_pr(), &[closed(&["ci-agent"])])));
}

#[test]
fn every_linked_issue_must_be_resolved_elsewhere() {
    let done = issue(7, "CLOSED", Some("COMPLETED"), by_pr(50), &[]);
    keeps(verdict(42, APP, &[7, 8], &detail(bot_pr(), &[done.clone(), issue(8, "OPEN", None, Value::Null, &[])])));
    let comment = closes(verdict(42, APP, &[7, 8], &detail(bot_pr(), &[done, issue(8, "CLOSED", Some("NOT_PLANNED"), Value::Null, &[])])));
    assert!(comment.starts_with("Closing: #7 was resolved by #50. #8 was closed as not planned."), "{comment}");
}

/// A pass whose close failed after its comment landed closes without a
/// second comment.
#[test]
fn an_earlier_comment_from_this_sweep_is_not_repeated() {
    let earlier = json!({"author": {"__typename": "Bot", "login": APP}, "body": format!("Closing: #7 was resolved by #50.\n\n{MARKER}")});
    let row = pr(&[], "agent-fix/issue-7", bot(), vec![earlier]);
    assert_eq!(verdict(42, APP, &[7], &detail(row, &[issue(7, "CLOSED", Some("COMPLETED"), by_pr(50), &[])])), Verdict::Close { comment: None });
    // Someone else quoting the marker does not count.
    let quoted = json!({"author": {"__typename": "User", "login": "nolan"}, "body": MARKER});
    let row = pr(&[], "agent-fix/issue-7", bot(), vec![quoted]);
    closes(verdict(42, APP, &[7], &detail(row, &[issue(7, "CLOSED", Some("COMPLETED"), by_pr(50), &[])])));
}

#[test]
fn a_pr_that_is_no_longer_open_is_left_alone() {
    let mut row = bot_pr();
    row["state"] = json!("CLOSED");
    keeps(verdict(42, APP, &[7], &detail(row, &[issue(7, "CLOSED", Some("COMPLETED"), by_pr(50), &[])])));
}

#[test]
fn candidates_are_open_unrouted_app_prs_with_a_closed_linked_issue() {
    let row = |number: u64, author: Value, labels: &[&str], branch: &str, issues: Value| json!({
        "number": number, "state": "OPEN", "isCrossRepository": false, "headRefName": branch, "author": author,
        "labels": {"nodes": labels.iter().map(|name| json!({"name": name})).collect::<Vec<_>>()},
        "closingIssuesReferences": {"nodes": issues}});
    let closed = |n: u64| json!({"number": n, "state": "CLOSED"});
    let open = |n: u64| json!({"number": n, "state": "OPEN"});
    let listing = json!({"data": {"search": {"nodes": [
        row(42, bot(), &[], "agent-fix/issue-7", json!([closed(7)])),
        row(43, bot(), &[], "agent-fix/issue-8", json!([open(8)])),
        row(44, json!({"__typename": "User", "login": "nolan"}), &[], "fix/9", json!([closed(9)])),
        row(45, bot(), &["autoship-manual"], "agent-fix/issue-10", json!([closed(10)])),
        row(46, bot(), &[], "ci-agent/x", json!([closed(11)])),
        row(47, bot(), &[], "agent-fix/issue-12", json!([])),
        row(48, bot(), &[], "agent-fix/issue-13", json!([closed(13), open(14)])),
    ]}}});
    assert_eq!(candidates(&listing, APP).unwrap(), vec![
        Candidate { pr: 42, issues: vec![7] },
        Candidate { pr: 48, issues: vec![13, 14] },
    ]);
    assert!(candidates(&json!({"message": "rate limited"}), APP).is_err());
}

/// End to end through the closed-target pass with a scripted `gh`: the
/// superseded PR is closed once with its comment and its workflow retires;
/// a second pass does nothing. Paused, manual and foreign PRs stay open.
#[tokio::test]
async fn closed_target_pass_closes_superseded_bot_prs_once_and_retires_their_workflow() {
    use crate::autoship_workflow::{Binding, NextAction, Stage, WorkflowStore};
    use std::os::unix::fs::PermissionsExt;
    const CHILD: &str = "AUTOSHIP_SUPERSEDED_PR_FIXTURE";
    if let Some(root) = std::env::var_os(CHILD).map(std::path::PathBuf::from) {
        for case in ["superseded", "not-planned", "paused", "manual", "foreign", "own-commit", "open"] {
            let path = root.join(format!("{case}.db"));
            let mut store = WorkflowStore::open(&path).unwrap();
            let now = chrono::Utc::now().timestamp_millis();
            let id = crate::autoship_workflow::workflow_id("owner/repo", 7).unwrap();
            // Only workflow-less PRs for the cases the existing closed-source
            // path would also act on; this pass must leave them alone itself.
            let with_workflow = matches!(case, "superseded" | "paused");
            if with_workflow {
                let binding = Binding { head: OWN.into(), contract: "contract".into(), evidence_hash: "evidence".into() };
                store.register(&id, "agent-fix/issue-7", binding, now).unwrap();
                let lease = store.claim(&id, "original", now, 60_000).unwrap().unwrap();
                store.attach_pr_in_repo(&lease, "owner/repo", 42, now).unwrap();
                let mut cp = store.snapshot(&id).unwrap().unwrap().checkpoint;
                cp.stage = Stage::Reconcile;
                cp.next = NextAction { reason: "verification_infrastructure_retry".into(), action: "retry_verification".into(), eligible_at_ms: 0 };
                store.checkpoint(&lease, &cp, now).unwrap();
                store.release(&lease, now).unwrap();
                if case == "paused" {
                    store.set_owner_pause(&id, "github:owner", 0, true, now).unwrap();
                }
            }
            let (state, reason, closer) = match case {
                "not-planned" => ("CLOSED", "NOT_PLANNED", Value::Null),
                "own-commit" => ("CLOSED", "COMPLETED", by_commit(OWN)),
                "open" => ("OPEN", "", Value::Null),
                _ => ("CLOSED", "COMPLETED", by_pr(50)),
            };
            let author = if case == "foreign" { json!({"__typename": "User", "login": "nolan"}) } else { bot() };
            let labels: Vec<&str> = if case == "manual" { vec!["autoship-manual"] } else { vec![] };
            let _ = std::fs::remove_file(root.join("calls"));
            std::fs::write(root.join("scenario.json"), json!({
                "pr": {"state": "OPEN", "author": author, "labels": labels, "comments": []},
                "issue": {"state": state, "stateReason": if reason.is_empty() {Value::Null} else {json!(reason)}, "closer": closer},
            }).to_string()).unwrap();
            let repo = root.as_path();
            for _ in 0..2 {
                super::closed_targets::closed_pass(repo, &path, "owner/repo", chrono::Utc::now().timestamp_millis()).await.unwrap();
            }
            let calls = std::fs::read_to_string(root.join("calls")).unwrap_or_default();
            let closes: Vec<&str> = calls.lines().filter(|line| line.starts_with("close ")).collect();
            match case {
                "superseded" | "not-planned" => {
                    assert_eq!(closes.len(), 1, "{case}: not closed exactly once: {calls}");
                    let expected = if case == "superseded" { "Closing: #7 was resolved by #50." } else { "Closing: #7 was closed as not planned." };
                    assert!(closes[0].contains(expected) && closes[0].contains(MARKER), "{case}: {}", closes[0]);
                }
                _ => assert!(closes.is_empty(), "{case}: closed a PR it must leave alone: {calls}"),
            }
            if with_workflow {
                let after = store.snapshot(&id).unwrap().unwrap();
                if case == "superseded" {
                    assert_eq!(after.checkpoint.stage, Stage::Retired, "superseded PR's workflow not reconciled");
                    assert_eq!(after.checkpoint.next.reason, "target_closed");
                } else {
                    assert_eq!(after.checkpoint.stage, Stage::Reconcile, "{case}: owner-paused workflow changed");
                }
            }
        }
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let gh = root.join("gh.py");
    augmentagent_test_support::write_executable(&gh, &format!(r#"#!/usr/bin/env python3
import json,os,pathlib,sys
root=pathlib.Path(os.environ['{CHILD}']);s=json.loads((root/'scenario.json').read_text());a=sys.argv[1:]
calls=root/'calls'
def log(line):
 with calls.open('a') as f:f.write(line.replace('\n',' ')+'\n')
closed=calls.exists() and any(l.startswith('close ') for l in calls.read_text().splitlines())
comments=[{{'author':{{'__typename':'Bot','login':'{APP}'}},'body':l[6:]}} for l in (calls.read_text().splitlines() if calls.exists() else []) if l.startswith('close ') and len(l)>6]
pr_state='CLOSED' if closed else s['pr']['state']
labels={{'nodes':[{{'name':n}} for n in s['pr']['labels']]}}
issue=s['issue']
def q():
 for x in a:
  if x.startswith('query='):return x[6:]
 return ''
if a[:2]==['repo','view']:print('ADMIN' if 'viewerPermission' in a else 'owner/repo')
elif a[:2]==['api','graphql'] and 'viewer' in q():print(json.dumps({{'data':{{'viewer':{{'login':'{APP}[bot]'}}}}}}))
elif a[:2]==['api','graphql'] and 'search(' in q():
 assert 'q=repo:owner/repo is:pr is:open author:app/{APP}' in a,a
 nodes=[] if closed else [{{'number':42,'state':pr_state,'isCrossRepository':False,'headRefName':'agent-fix/issue-7','author':s['pr']['author'],'labels':labels,
  'closingIssuesReferences':{{'nodes':[{{'number':7,'state':issue['state']}}]}}}}]
 print(json.dumps({{'data':{{'search':{{'nodes':nodes}}}}}}))
elif a[:2]==['api','graphql'] and 'pullRequest(' in q():
 assert 'pr=42' in a and 'owner=owner' in a and 'name=repo' in a,a
 tl={{'nodes':[{{'closer':issue['closer']}}] if issue['state']=='CLOSED' else []}}
 print(json.dumps({{'data':{{'repository':{{'pullRequest':{{'number':42,'state':pr_state,'headRefName':'agent-fix/issue-7','author':s['pr']['author'],'labels':labels,
  'commits':{{'totalCount':1,'nodes':[{{'commit':{{'oid':'{OWN}'}}}}]}},'comments':{{'nodes':comments}}}},
  'i7':{{'number':7,'state':issue['state'],'stateReason':issue['stateReason'],'labels':{{'nodes':[]}},'timelineItems':tl}}}}}}}}))
elif a[:1]==['api'] and a[1].startswith('repos/owner/repo/issues?'):
 rows=[{{'number':7,'state':'closed'}}] if issue['state']=='CLOSED' else []
 if closed:rows.append({{'number':42,'state':'closed','pull_request':{{}}}})
 print(json.dumps(rows))
elif a[:1]==['api'] and a[1]=='repos/owner/repo/issues/7':
 print(json.dumps({{'number':7,'state':issue['state'].lower(),'html_url':'https://github.com/owner/repo/issues/7'}}))
elif a[:2]==['pr','view']:
 assert a[2]=='42',a
 print(json.dumps({{'number':42,'state':pr_state,'url':'https://github.com/owner/repo/pull/42','mergeCommit':None}}))
elif a[:2]==['pr','close']:
 assert a[2]=='42' and a[a.index('--repo')+1]=='owner/repo',a
 log('close '+(a[a.index('--comment')+1] if '--comment' in a else ''))
else:raise Exception('unexpected GitHub call '+repr(a))
"#)).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "self_improve::superseded_prs_tests::closed_target_pass_closes_superseded_bot_prs_once_and_retires_their_workflow", "--nocapture"])
        .env(CHILD, &root).env("GH_BIN", gh).env("XDG_STATE_HOME", root.join("state"))
        .env("AUGMENTAGENT_NATIVE_VM_POLICY", root.join("must-not-be-opened-policy"))
        .output().unwrap();
    assert!(result.status.success(), "{}\n{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
}
