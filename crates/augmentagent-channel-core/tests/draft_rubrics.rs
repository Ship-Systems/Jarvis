use augmentagent_channel_core::draft_rubrics::*;
fn scope() -> Scope { Scope::new("email", "known", "reply").unwrap() }
fn examples() -> Vec<Example> {
    (0..20).map(|i| Example {
        id: format!("e{i}"), action: format!("a{i}"), thread: format!("t{i}"),
        owner_attributed: true, finished: true, draft: "fingerprint".into(),
        feedback_draft: "fingerprint".into(),
        outcome: if i < 10 { Outcome::Approve } else { Outcome::Revise },
        scores: vec![if i < 10 { 1.0 } else { 0.0 };4],
    }).collect()
}
#[test]
fn rejects_training_group_leakage() {
    let held = examples();
    let mut training = held[0].clone();
    training.id = "training".into();
    assert!(qualify(&[training.clone()], &held, 4, Policy::default()).is_err());
    training.action = "different".into();
    assert!(qualify(&[training], &held, 4, Policy::default()).is_err());
}
#[test]
fn qualification_boundaries_and_exclusions() {
    let mut held = examples();
    let fit = qualify(&[], &held, 4, Policy::default()).unwrap();
    assert!(fit.qualified);
    assert_eq!(fit.auroc, Some(1.0));
    for e in &mut held { e.scores = vec![0.5;4]; }
    assert_eq!(qualify(&[], &held, 4, Policy::default()).unwrap().auroc, Some(0.5));
    assert!(!qualify(&[], &held, 4, Policy::default()).unwrap().qualified);
    assert!(!qualify(&[], &held[..10], 4, Policy::default()).unwrap().qualified);
    held[0].scores[0] = f64::NAN;
    assert!(qualify(&[], &held, 4, Policy::default()).is_err());
    let mut held = examples();
    held[0].owner_attributed = false;
    held[1].finished = false;
    held[2].feedback_draft = "other".into();
    held.push(held[3].clone());
    let fit = qualify(&[], &held, 4, Policy::default()).unwrap();
    assert_eq!(fit.excluded.values().sum::<usize>(), 5);
    assert!(!fit.qualified);
    assert!(qualify(&[], &[], 4, Policy { threshold: f64::NAN, ..Policy::default() }).is_err());
}
#[test]
fn storage_preserves_edits_and_invalidates_fit() {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repository::new(dir.path()).unwrap();
    let criteria = vec!["Answer the question".to_owned();4];
    let page = repo.propose(&scope(), &criteria).unwrap();
    assert!(!page.proposal);
    let fit = qualify(&[], &examples(), 4, Policy::default()).unwrap();
    repo.record_fit(&scope(), &page.fingerprint, &fit).unwrap();
    assert!(repo.fit(&scope()).unwrap().unwrap().qualified);
    assert!(repo.propose(&scope(), &criteria).unwrap().proposal);
    std::fs::write(dir.path().join("rubrics").join(format!("{}.md", scope().id())), "Owner edit").unwrap();
    let repo = Repository::new(dir.path()).unwrap();
    assert!(repo.fit(&scope()).unwrap().is_none());
    assert!(repo.record_fit(&scope(), &page.fingerprint, &fit).is_err());
    assert_eq!(repo.read(&scope()).unwrap(), "Owner edit");
    assert!(Scope::new("", "known", "reply").is_err());
    assert!(Scope::new("email", "unknown", "reply").is_err());
    assert!(!ScopeConfig::default().enabled);
    assert!(!ScopeConfig { enabled: true }.live_available());
}
#[test]
fn storage_rejects_traversal_and_symlinks() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    assert!(Repository::new(&dir.path().join("..")).is_err());
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), dir.path().join("rubrics")).unwrap();
    assert!(Repository::new(dir.path()).is_err());
    let clean = tempfile::tempdir().unwrap();
    let repo = Repository::new(clean.path()).unwrap();
    symlink(outside.path().join("page"), clean.path().join("rubrics").join(format!("{}.md", scope().id()))).unwrap();
    assert!(repo.read(&scope()).is_err());
    assert!(repo.propose(&scope(), &vec!["Criterion".into();4]).is_err());
}
#[test]
fn cohort_rates_keep_denominators_and_reject_overlap() {
    let before = examples();
    let summary = summarize(&before, &[]).unwrap();
    assert_eq!(summary.before.total, 20);
    assert_eq!(summary.before.revise_rate, Some(0.5));
    assert_eq!(summary.after.skip_rate, None);
    assert!(summarize(&before, &before).is_err());
}
