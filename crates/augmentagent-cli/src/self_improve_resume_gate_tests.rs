use super::*;

fn rollup(rows: &[(&str, &str)]) -> serde_json::Value {
    serde_json::Value::Array(
        rows.iter()
            .map(|(name, conclusion)| serde_json::json!({"__typename":"CheckRun","name":name,"status":"COMPLETED","conclusion":conclusion}))
            .collect(),
    )
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("resume-gate-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("gate.json")
}

/// #3268: the same head against the same `main`, already approved, is not
/// re-reviewed and gets no second "Auto-resume: LGTM" comment.
#[test]
fn same_head_with_recorded_lgtm_is_not_reviewed_again() {
    let file = scratch("same-head");
    record_lgtm_at(&file, 3268, "f510a11c", "main1");
    let marker = get_at(&file, 3268);
    assert_eq!(decide(marker.as_ref(), "f510a11c", "main1", false), Decision::SkipApproved);
    // A new head, or a moved main, is reviewed again.
    assert_eq!(decide(marker.as_ref(), "abc1234", "main1", false), Decision::Resume);
    assert_eq!(decide(marker.as_ref(), "f510a11c", "main2", false), Decision::Resume);
    assert_eq!(decide(None, "f510a11c", "main1", false), Decision::Resume);
}

/// #3268: a required check failed on the current head goes to repair, never
/// to re-review, even when that head already carries an LGTM.
#[test]
fn failed_required_check_on_head_routes_to_repair_not_review() {
    let red = rollup(&[("targeted", "FAILURE"), ("privacy", "SUCCESS"), ("cli", "")]);
    assert!(required_check_failed(&red));
    let file = scratch("red");
    record_lgtm_at(&file, 3268, "f510a11c", "main1");
    let marker = get_at(&file, 3268);
    assert_eq!(decide(marker.as_ref(), "f510a11c", "main1", true), Decision::Repair);
    assert_eq!(decide(None, "f510a11c", "main1", true), Decision::Repair);
    // Parked once (its single comment posted): left alone until the head changes.
    record_parked_at(&file, 3268, "f510a11c");
    let marker = get_at(&file, 3268);
    assert_eq!(decide(marker.as_ref(), "f510a11c", "main2", true), Decision::SkipParked);
    assert_eq!(decide(marker.as_ref(), "abc1234", "main2", true), Decision::Repair);
    // A rerun that turns green leaves the park behind.
    assert_eq!(decide(marker.as_ref(), "f510a11c", "main1", false), Decision::SkipApproved);
}

#[test]
fn only_required_failures_count() {
    assert!(!required_check_failed(&rollup(&[("channels (macos-latest)", "FAILURE"), ("targeted", "SUCCESS")])));
    assert!(!required_check_failed(&rollup(&[("targeted", "")])));
    assert!(required_check_failed(&rollup(&[("gitleaks", "TIMED_OUT")])));
    let status = serde_json::json!([{"__typename":"StatusContext","context":"privacy","state":"ERROR"}]);
    assert!(required_check_failed(&status));
    assert!(!required_check_failed(&serde_json::Value::Null));
}

/// Wiring: selection skips approved/parked heads, and the resume gates
/// before its paid review, repairs red heads and records each LGTM.
#[test]
fn selection_and_resume_are_wired_to_the_gate() {
    let src = include_str!("self_improve.rs");
    let body = |name: &str| {
        let start = src.find(name).expect(name);
        &src[start..start + src[start..].find("\n}\n").expect("fn end")]
    };
    let finder = body("async fn find_resumable_draft(");
    assert!(finder.contains("resume_gate::decide_row("), "selection consults the gate");
    let resume = body("async fn resume_draft_pr(");
    let early = resume.find("resume_gate::pr_row(").expect("early gate read");
    let ledger = resume.find("AttemptLedger::mark_persist(").expect("ledger mark");
    assert!(early < ledger, "an approved head returns before spending anything");
    let red = resume.find("resume_gate::red_repair(").expect("red head routed to repair");
    let review_loop = resume.find("'resume: loop {").expect("review loop");
    assert!(red < review_loop, "repair is chosen before any review");
    let lgtm = resume.find("Auto-resume: LGTM from internal reviewers").expect("lgtm note");
    let recorded = resume.find("resume_gate::record_lgtm(").expect("lgtm recorded");
    assert!(lgtm < recorded, "the LGTM marker follows the posted note");
}
