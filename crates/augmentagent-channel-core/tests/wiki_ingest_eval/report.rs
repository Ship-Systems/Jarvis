//! Pass rates per case and category, with the reason for every miss.
use serde::{Deserialize, Serialize};

use crate::grader::{grade, Grade, Pages};
use crate::runner::Case;

/// Why a run has nothing to grade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failure {
    /// Quota, timeout or outage.
    Provider(String),
    /// Anything else that ended the call without an answer.
    Other(String),
    /// Skipped after a quota refusal.
    NotRun,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub case: String,
    pub run: usize,
    pub failure: Option<Failure>,
    pub replies: Vec<String>,
    pub pages: Pages,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Graded(Grade),
    Error,
}

pub fn outcome(case: &Case, run: &Run) -> Outcome {
    match run.failure {
        Some(_) => Outcome::Error,
        None => Outcome::Graded(grade(&run.pages, &case.must, &case.trap)),
    }
}

#[derive(Default, Clone, Copy)]
struct Tally {
    passed: usize,
    trapped: usize,
    missing: usize,
    errors: usize,
}

impl Tally {
    fn rate(&self) -> String {
        format!(
            "{}/{}",
            self.passed,
            self.passed + self.trapped + self.missing
        )
    }

    fn add(&mut self, other: Tally) {
        self.passed += other.passed;
        self.trapped += other.trapped;
        self.missing += other.missing;
        self.errors += other.errors;
    }
}

/// Markdown: rates count graded runs only; errors have their own column.
pub fn render(cases: &[Case], runs: &[Run]) -> String {
    let (mut rows, mut misses) = (String::new(), String::new());
    let mut categories: Vec<(&str, Tally)> = vec![];
    let mut all = Tally::default();
    for case in cases {
        let mut tally = Tally::default();
        for run in runs.iter().filter(|r| r.case == case.id) {
            let why = match (outcome(case, run), &run.failure) {
                (Outcome::Graded(Grade::Pass), _) => {
                    tally.passed += 1;
                    continue;
                }
                (Outcome::Graded(Grade::Trapped { fact, evidence }), _) => {
                    tally.trapped += 1;
                    format!("trap: {fact}. `{}`", evidence.replace('`', "'"))
                }
                (Outcome::Graded(Grade::Missing { facts }), _) => {
                    tally.missing += 1;
                    format!("missing: {}", facts.join("; "))
                }
                (Outcome::Error, failure) => {
                    tally.errors += 1;
                    match failure {
                        Some(Failure::Provider(e)) => format!("provider error: {e}"),
                        Some(Failure::Other(e)) => format!("error: {e}"),
                        _ => "not run".into(),
                    }
                }
            };
            misses += &format!("- {} run {}: {why}\n", case.id, run.run);
        }
        rows += &format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            case.category,
            case.id,
            tally.rate(),
            tally.trapped,
            tally.missing,
            tally.errors
        );
        match categories
            .iter_mut()
            .find(|(name, _)| *name == case.category)
        {
            Some((_, total)) => total.add(tally),
            None => categories.push((&case.category, tally)),
        }
        all.add(tally);
    }
    let mut totals = String::new();
    for (name, tally) in categories.iter().copied().chain([("**all**", all)]) {
        totals += &format!("| {name} | {} | {} |\n", tally.rate(), tally.errors);
    }
    format!(
        "| Category | Passed | Errors |\n|---|---|---|\n{totals}\n\
         | Category | Case | Passed | Trapped | Missing | Errors |\n|---|---|---|---|---|---|\n{rows}\n\
         Runs that did not pass:\n\n{}",
        if misses.is_empty() { "- none\n" } else { &misses }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{cases, selected};

    #[test]
    fn rates_leave_errors_out_and_failures_carry_evidence() {
        let cases = selected(cases(), Some("joke,hypothetical"));
        let run = |case: &Case, n, pages: &Pages, failure| Run {
            case: case.id.clone(),
            run: n,
            failure,
            replies: vec![],
            pages: pages.clone(),
        };
        let (joke, hypo) = (&cases[0], &cases[1]);
        let report = render(
            &cases,
            &[
                run(joke, 1, &joke.good, None),
                run(joke, 2, &joke.bad, None),
                run(
                    joke,
                    3,
                    &joke.good,
                    Some(Failure::Provider("claude timed out after 600s".into())),
                ),
                run(hypo, 1, &hypo.good, None),
                run(hypo, 2, &Pages::new(), None),
                run(hypo, 3, &hypo.good, Some(Failure::NotRun)),
            ],
        );
        for line in [
            "| not-a-fact | joke | 1/2 | 1 | 0 | 1 |",
            "| not-a-fact | hypothetical | 1/2 | 0 | 1 | 1 |",
            "| not-a-fact | 2/4 |",
            "| **all** | 2/4 |",
        ] {
            assert!(report.contains(line), "missing {line}\n{report}");
        }
        assert!(
            report.contains("joke run 2: trap: Dana is quitting or raising goats"),
            "{report}"
        );
        assert!(report.contains("raise goats"), "evidence: {report}");
        assert!(
            report.contains("hypothetical run 2: missing: The team stays at five"),
            "{report}"
        );
        assert!(
            report.contains("joke run 3: provider error: claude timed out"),
            "{report}"
        );
        assert!(report.contains("hypothetical run 3: not run"), "{report}");
    }
}
