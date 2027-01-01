use super::quality_cusum::*;
use chrono::{TimeZone, Utc, Duration};
fn json(value: impl serde::Serialize) -> serde_json::Value { serde_json::to_value(value).unwrap() }
#[test]
fn offline_replay_contract() {
    let start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let config = Config { baseline_hours: 3, predictor_hours: 2, threshold: 1.0,
        retention_hours: 24, min_exposure: 1, target_days: 30 };
    let bucket = |hour, successes, coverage| Bucket { stream: Stream::DraftApproved,
        hour: start + Duration::hours(hour), successes, trials: 100, coverage };
    let cutoff = start + Duration::hours(7);
    let mut state = State::new(config.clone()).unwrap();
    let baseline: Vec<_> = (0..5).map(|h| bucket(h, 50, Coverage::Complete)).collect();
    state.replay(&baseline, start + Duration::hours(5), &[], &[]).unwrap();
    assert!(state.streams[&Stream::DraftApproved].alarm.is_none());
    assert_eq!(state.streams[&Stream::DraftApproved].up, 0.0);
    // The first shifted bucket cannot influence its own predictor.
    state.replay(&[bucket(5, 100, Coverage::Complete)], start + Duration::hours(6), &[], &[]).unwrap();
    assert_eq!(state.streams[&Stream::DraftApproved].up, 0.0);
    state.replay(&[bucket(6, 100, Coverage::Complete)], start + Duration::hours(7), &[], &[]).unwrap();
    assert!(state.streams[&Stream::DraftApproved].alarm.is_some());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    state.save(&path).unwrap();
    let mut restarted = State::load(&path, &config).unwrap();
    restarted.replay(&[bucket(6, 100, Coverage::Complete)], cutoff, &[], &[]).unwrap();
    assert_eq!(json(&state), json(&restarted));
    let mut wrong = config.clone();
    wrong.threshold = 2.0;
    assert!(State::load(&path, &wrong).is_err());
    std::fs::write(&path, b"corrupt").unwrap();
    assert!(State::load(&path, &config).is_err());
    let mut insufficient = State::new(config.clone()).unwrap();
    insufficient.replay(&baseline[..2], start + Duration::hours(2), &[], &[]).unwrap();
    assert_eq!(insufficient.streams[&Stream::DraftApproved].status, "warm_up");
    assert!(insufficient.streams[&Stream::DraftApproved].alarm.is_none());
    let mut validation = State::new(config.clone()).unwrap();
    assert!(validation.replay(&[bucket(0, 101, Coverage::Complete)], cutoff, &[], &[]).is_err());
    assert!(validation.replay(&[bucket(0, 1, Coverage::Complete), bucket(0, 1, Coverage::Complete)],
        cutoff, &[], &[]).is_err());
    for (initial, successes) in [(0, 100), (100, 0), (50, 0), (50, 100)] {
        let mut s = State::new(config.clone()).unwrap();
        let mut records: Vec<_> = (0..5).map(|h| bucket(h, initial, Coverage::Complete)).collect();
        records.extend([bucket(5, successes, Coverage::Complete), bucket(6, successes, Coverage::Complete)]);
        s.replay(&records, cutoff, &[], &[]).unwrap();
        assert!(s.streams[&Stream::DraftApproved].alarm.is_some());
        assert!(s.streams[&Stream::DraftApproved].up.is_finite());
        assert!(s.streams[&Stream::DraftApproved].down.is_finite());
    }
    for coverage in [Coverage::Missing, Coverage::Stale, Coverage::Malformed, Coverage::Incomplete] {
        let mut s = State::new(config.clone()).unwrap();
        s.replay(&baseline, start + Duration::hours(5), &[], &[]).unwrap();
        s.replay(&[bucket(5, 100, coverage)], start + Duration::hours(6), &[], &[]).unwrap();
        assert_eq!(s.streams[&Stream::DraftApproved].status, "suspended");
        s.replay(&[bucket(6, 100, Coverage::Complete)], start + Duration::hours(7), &[], &[]).unwrap();
        assert_eq!(s.streams[&Stream::DraftApproved].status, "warm_up");
    }
    let mut s = State::new(config.clone()).unwrap();
    s.replay(&baseline, start + Duration::hours(5), &[], &[]).unwrap();
    s.replay(&[bucket(7, 100, Coverage::Complete)], start + Duration::hours(8), &[], &[]).unwrap();
    assert_eq!(s.streams[&Stream::DraftApproved].status, "warm_up");
    let mut zero = bucket(8, 0, Coverage::Complete);
    zero.trials = 0;
    s.replay(&[zero], start + Duration::hours(9), &[], &[]).unwrap();
    assert_eq!(s.streams[&Stream::DraftApproved].status, "suspended");
    assert!(validation.replay(&[bucket(7, 1, Coverage::Complete)], cutoff, &[], &[]).is_err());
    assert!(parse_buckets("{not json}\n").is_err());
    assert!(parse_buckets("{\"stream\":\"arbitrary\"}\n").is_err());
    let deploys = vec![
        Deploy { hour: start, sha: "a".repeat(40), verified: true },
        Deploy { hour: start + Duration::hours(9), sha: "b".repeat(40), verified: true }];
    let mut s = State::new(config.clone()).unwrap();
    s.replay(&baseline, start + Duration::hours(5), &deploys, &[]).unwrap();
    s.replay(&[bucket(5, 100, Coverage::Complete), bucket(6, 100, Coverage::Complete)], start + Duration::hours(7), &deploys, &[]).unwrap();
    assert_eq!(s.streams[&Stream::DraftApproved].alarm.as_ref().unwrap().deploy_sha.as_deref(), Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    assert!(state.streams[&Stream::DraftApproved].alarm.as_ref().unwrap().deploy_sha.is_none());
    s.replay(&[], start + Duration::hours(40), &[], &[]).unwrap();
    assert!(s.streams[&Stream::DraftApproved].history.is_empty());
    assert_eq!(s.streams[&Stream::DraftApproved].status, "suspended");
    for stream in [Stream::DraftApproved, Stream::DraftRevised, Stream::DraftSkipped,
        Stream::TriageFlag, Stream::Fallback, Stream::ChannelCompletion] {
        let records: Vec<_> = baseline.iter().cloned().map(|mut b| { b.stream = stream; b }).collect();
        let mut state = State::new(config.clone()).unwrap();
        let cutoff = start + Duration::hours(5) + Duration::minutes(30);
        state.replay(&records, cutoff, &[], &[]).unwrap();
        assert_eq!(state.streams[&stream].coverage, Coverage::Complete,
            "an open hour is not missing evidence");
        assert_eq!(state.streams[&stream].status,
            if stream == Stream::ChannelCompletion { "unsupported" } else { "monitoring" });
        state.save(&path).unwrap();
        let mut restarted = State::load(&path, &config).unwrap();
        restarted.replay(&records, cutoff, &[], &[]).unwrap();
        assert_eq!(json(&state), json(&restarted));
        restarted.replay(&[], start + Duration::hours(6), &[], &[]).unwrap();
        assert_eq!(restarted.streams[&stream].coverage, Coverage::Missing);
        assert_eq!(restarted.streams[&stream].status,
            if stream == Stream::ChannelCompletion { "unsupported" } else { "suspended" });
        let mut incomplete = records[0].clone();
        incomplete.coverage = Coverage::Incomplete;
        let mut missing = State::new(config.clone()).unwrap();
        missing.replay(&[incomplete], start + Duration::hours(1), &[], &[]).unwrap();
        assert_eq!(missing.streams[&stream].coverage, Coverage::Incomplete);
        assert_eq!(missing.streams[&stream].status,
            if stream == Stream::ChannelCompletion { "unsupported" } else { "suspended" });
    }
    wrong.threshold = f64::NAN;
    assert!(State::new(wrong).is_err());
    state.save(&path).unwrap();
    for extension in ["lock", "tmp"] {
        std::fs::write(path.with_extension(extension), b"").unwrap();
        assert!(state.save(&path).is_err());
        std::fs::remove_file(path.with_extension(extension)).unwrap();
    }
    assert_eq!(json(State::load(&path, &config).unwrap()), json(&state));
    let mut uninterrupted = State::new(config.clone()).unwrap();
    let mut full = baseline.clone();
    full.extend([bucket(5, 100, Coverage::Complete), bucket(6, 100, Coverage::Complete)]);
    uninterrupted.replay(&full, cutoff, &[], &[]).unwrap();
    // Compare scored stream: other absent streams record their suspension cutoffs.
    assert_eq!(json(&uninterrupted.streams[&Stream::DraftApproved]), json(&state.streams[&Stream::DraftApproved]));
    let incidents = [Incident { kind: IncidentKind::ReasonerGateFreeze,
        start: start + Duration::hours(5), end: cutoff, noticed: Some(cutoff) }];
    let incident_report = state.report(&incidents);
    assert_eq!(incident_report["incident_reports"][0]["windows"][0]["delay_seconds"], 3600);
    assert_eq!(incident_report["incident_reports"][0]["windows"][0]["noticed_delay_seconds"], 7200);
    assert_eq!(incident_report["alarms_outside_incident_windows"].as_array().unwrap().len(), 0);
    let input = dir.path().join("aggregates.jsonl");
    let local_state = dir.path().join("local.json");
    std::fs::write(&input, full.iter().map(|b| serde_json::to_string(b).unwrap())
        .collect::<Vec<_>>().join("\n")).unwrap();
    use clap::Parser;
    let cli = super::Cli::try_parse_from(["augmentagent", "quality-cusum", "replay",
        "--input", input.to_str().unwrap(), "--state", local_state.to_str().unwrap(),
        "--cutoff", "2026-01-01T07:00:00Z", "--baseline-hours", "3",
        "--predictor-hours", "2", "--min-exposure", "1", "--threshold", "1",
        "--retention-hours", "24"]).unwrap();
    if let super::Cmd::QualityCusum { op } = cli.cmd {
        run(&op).unwrap();
    } else { panic!("expected offline command"); }
    assert!(local_state.is_file());
    assert!(!dir.path().join("data.db").exists());
    let report = serde_json::to_string(&s.report(&[])).unwrap();
    assert!(report.contains("\"delivery\":\"disabled\""));
    assert!(report.contains("pending_evidence"));
    assert!(!report.contains("recipient"));
    let source = include_str!("main.rs");
    assert!(source.find("return quality_cusum::run").unwrap() < source.find("let _ = dotenvy::dotenv()").unwrap());
}
