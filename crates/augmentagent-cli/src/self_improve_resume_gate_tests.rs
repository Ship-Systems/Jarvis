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

fn red_row(head: &str) -> serde_json::Value {
    serde_json::json!({"headRefOid": head, "statusCheckRollup": rollup(&[("targeted", "FAILURE"), ("privacy", "SUCCESS")])})
}

fn hosted(head: &str) -> super::super::ci_repair::Observation {
    use super::super::ci_repair::{Classification, Failure, Observation};
    Observation {
        head: head.into(),
        state: "failed".into(),
        outcome: augmentagent_channel_core::autoship_workflow_contract::WorkflowOutcome::CodeOrReviewFailure,
        action: "repair".into(),
        failures: vec![Failure {
            name: "targeted".into(),
            job: 1,
            run: 1,
            attempt: 1,
            workflow: "ci".into(),
            classification: Classification::TestFailure,
            family: "targeted::whatsapp".into(),
            diagnostic_sha256: String::new(),
            diagnostics: "test surface_contract::x ... FAILED".into(),
        }],
        failed_jobs: vec!["targeted".into()],
        dependency: None,
    }
}

/// PR #3383: every resume merged the moved `main` into the red head, so the
/// bound head (the unpushed merge) differed from the PR's red head and the
/// gate called it green. QA approved the merge and posted "Auto-resume: LGTM"
/// before CI had run on it; CI then failed `targeted` again, 35+ times. A
/// merge of `main` is not a repair: the red verdict carries to it.
#[test]
fn a_main_merge_on_a_red_head_is_repaired_not_approved() {
    let row = red_row("red3383");
    match route_red(Some(&row), "merge3383", Some(&hosted("red3383"))) {
        Red::Repair(input) => {
            assert_eq!(input.head, "merge3383", "the repair runs on the bound (merged) head");
            assert_eq!(input.families, vec!["targeted::whatsapp".to_owned()]);
        }
        _ => panic!("expected a repair of the merged head"),
    }
    // Same head, as before #3383.
    assert!(matches!(route_red(Some(&row), "red3383", Some(&hosted("red3383"))), Red::Repair(input) if input.head == "red3383"));
}

/// Without a diagnosis of the PR's red head, the merge parks, and the park is
/// recorded on the PR's head so the next tick's selection sees it.
#[test]
fn a_red_head_without_diagnosis_parks_on_the_published_head() {
    let row = red_row("red3383");
    assert!(matches!(route_red(Some(&row), "merge3383", None), Red::Park { head } if head == "red3383"));
    let stale = hosted("older");
    assert!(matches!(route_red(Some(&row), "merge3383", Some(&stale)), Red::Park { head } if head == "red3383"));
    let mut empty = hosted("red3383");
    empty.failures.clear();
    assert!(matches!(route_red(Some(&row), "red3383", Some(&empty)), Red::Park { head } if head == "red3383"));
}

/// A PR head with no red required check (green, or pending after a push this
/// resume made) is reviewed normally; so is an unreadable PR.
#[test]
fn a_head_without_a_red_required_check_is_reviewed() {
    let green = serde_json::json!({"headRefOid": "g1", "statusCheckRollup": rollup(&[("targeted", "SUCCESS")])});
    assert!(matches!(route_red(Some(&green), "merge", Some(&hosted("g1"))), Red::Green));
    let pending = serde_json::json!({"headRefOid": "p1", "statusCheckRollup": rollup(&[("targeted", "")])});
    assert!(matches!(route_red(Some(&pending), "p1", None), Red::Green));
    assert!(matches!(route_red(None, "merge", None), Red::Green));
}

/// One LGTM note per head: a head the marker already approved gets no second
/// identical comment, whatever `main` did meanwhile.
#[test]
fn an_lgtm_is_posted_once_per_head() {
    let file = scratch("lgtm-once");
    assert!(!lgtm_posted(get_at(&file, 3383).as_ref(), "h1"));
    record_lgtm_at(&file, 3383, "h1", "main1");
    let marker = get_at(&file, 3383);
    assert!(lgtm_posted(marker.as_ref(), "h1"));
    assert!(!lgtm_posted(marker.as_ref(), "h2"));
    assert!(!lgtm_posted(marker.as_ref(), ""));
}

/// Wiring for #3383: the red check is read fresh after integration (the early
/// read predates a checkpointed push), a park records the PR's head, an
/// unconsumable repair input parks instead of reaching review, and the LGTM
/// note is skipped for a head that already has one.
#[test]
fn the_resume_reads_red_fresh_and_never_approves_over_it() {
    let src = include_str!("self_improve.rs");
    let start = src.find("async fn resume_draft_pr(").expect("resume");
    let resume = &src[start..start + src[start..].find("\n}\n").expect("fn end")];
    let integrate = resume.find("integration_merge::integrate(").expect("integration");
    let red = resume.find("resume_gate::red_repair(").expect("red gate");
    assert!(integrate < red, "the red gate runs on the integrated head");
    let gate = &resume[red..red + 1500];
    assert!(gate.contains("resume_gate::pr_row(repo_root, pr)"), "the gate reads the PR's checks fresh");
    assert!(!gate.contains("gate_row"), "not the early pre-publication read");
    assert!(resume.contains("Red::Park { head: published }"), "parks name the PR's red head");
    assert!(resume.contains("resume_gate::record_parked(pr, &parked)"), "the park marker is the PR's head");
    assert!(resume.contains("revise_rounds() == 0"), "a repair input with no revise round parks");
    let lgtm = resume.find("Auto-resume: LGTM from internal reviewers").expect("lgtm note");
    let once = resume.find("resume_gate::lgtm_posted(").expect("lgtm dedupe");
    assert!(once < lgtm, "the identical LGTM is skipped for an approved head");
}
