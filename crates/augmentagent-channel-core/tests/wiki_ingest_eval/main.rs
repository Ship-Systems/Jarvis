//! #3641: does ingest record corrections, dates and speakers correctly, and
//! leave out what nobody said?
//!
//! The live test is opt-in and paid, and never runs in CI. It sends the
//! synthetic cases of `eval/wiki-ingest-cases.json` through the production
//! ingest path (`spawn_ingest_on`, so the real options, schema, message builder
//! and sender notes), each run in its own temporary wiki, and grades the pages
//! without a model. It reports pass rates; a low score does not fail the test.
//!
//!   cargo test -p augmentagent-channel-core --test wiki_ingest_eval \
//!     -- --ignored --nocapture claude_wiki_ingest_eval
//!
//! WIKI_INGEST_EVAL_OUT        directory for runs.json and report.md (required)
//! WIKI_INGEST_EVAL_RUNS       runs per case (3)
//! WIKI_INGEST_EVAL_ONLY       comma-separated case ids or categories (all)
//! WIKI_INGEST_EVAL_MAX_CALLS  refuse a plan with more ingest calls (60)
//!
//! `regrade_saved_wiki_ingest_runs` grades a saved runs.json again, for free.
mod grader;
mod report;
mod runner;

use std::path::PathBuf;

use grader::{grade, Grade};
use report::{render, Run};
use runner::{cases, plan, run_all, selected};

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn out_dir() -> PathBuf {
    env("WIKI_INGEST_EVAL_OUT")
        .expect("set WIKI_INGEST_EVAL_OUT to a directory for the results")
        .into()
}

#[test]
fn cases_are_well_formed_and_gradable() {
    let cases = cases();
    let ids: std::collections::BTreeSet<_> = cases.iter().map(|c| &c.id).collect();
    assert_eq!(ids.len(), cases.len(), "duplicate case id");
    let messages: std::collections::BTreeSet<_> = cases
        .iter()
        .flat_map(|c| &c.messages)
        .map(|m| &m.id)
        .collect();
    assert_eq!(
        messages.len(),
        cases.iter().map(|c| c.messages.len()).sum::<usize>(),
        "duplicate message id"
    );
    for case in &cases {
        assert!(
            !case.must.is_empty() && !case.trap.is_empty(),
            "{}: needs must and trap",
            case.id
        );
        // An ingest that writes nothing must never pass.
        assert_ne!(
            grade(&case.pages, &case.must, &case.trap),
            Grade::Pass,
            "{}: passes untouched",
            case.id
        );
        let after = |pages: &grader::Pages| {
            let mut all = case.pages.clone();
            all.extend(pages.clone());
            grade(&all, &case.must, &case.trap)
        };
        assert_eq!(
            after(&case.good),
            Grade::Pass,
            "{}: `good` must pass",
            case.id
        );
        assert!(
            matches!(after(&case.bad), Grade::Trapped { .. }),
            "{}: `bad` must trap: {:?}",
            case.id,
            after(&case.bad)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "paid: runs synthetic ingest cases through the logged-in Claude CLI"]
async fn claude_wiki_ingest_eval() {
    let number = |name, default| {
        env(name).map_or(default, |v| {
            v.parse()
                .unwrap_or_else(|_| panic!("{name} must be a number"))
        })
    };
    let out = out_dir();
    let cases = selected(cases(), env("WIKI_INGEST_EVAL_ONLY").as_deref());
    let runs = number("WIKI_INGEST_EVAL_RUNS", 3);
    let calls = plan(&cases, runs, number("WIKI_INGEST_EVAL_MAX_CALLS", 60)).unwrap();
    eprintln!("{} cases x {runs} runs, {calls} ingest calls", cases.len());
    let state = augmentagent_channel_core::state_dir::isolate_for_tests();
    // Always the direct login: a machine's model router would change the model.
    std::env::set_var(
        "AUGMENTAGENT_MODEL_ROUTER_CONFIG",
        state.join("no-model-router.json"),
    );
    std::fs::create_dir_all(&out).unwrap();
    let reasoner =
        std::sync::Arc::new(augmentagent_channel_core::reasoner::ClaudeCliReasoner::new());
    let results = run_all(&cases, runs, reasoner).await;
    std::fs::write(
        out.join("runs.json"),
        serde_json::to_string_pretty(&results).unwrap(),
    )
    .unwrap();
    let report = render(&cases, &results);
    std::fs::write(out.join("report.md"), &report).unwrap();
    if let Ok(usage) = std::fs::read_to_string(state.join("token-usage.jsonl")) {
        std::fs::write(out.join("token-usage.jsonl"), usage).unwrap();
    }
    println!("{report}");
}

#[test]
#[ignore = "needs a saved runs.json in WIKI_INGEST_EVAL_OUT; calls no model"]
fn regrade_saved_wiki_ingest_runs() {
    let out = out_dir();
    let runs: Vec<Run> =
        serde_json::from_str(&std::fs::read_to_string(out.join("runs.json")).unwrap()).unwrap();
    let report = render(&cases(), &runs);
    std::fs::write(out.join("report.md"), &report).unwrap();
    println!("{report}");
}
