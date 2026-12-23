# Wiki ingest eval: baseline

Cases: `eval/wiki-ingest-cases.json` (synthetic) · 2026-12-22 · Claude CLI 2.1.356, direct login · model alias `haiku`, served as `claude-haiku-5-5` · 18 cases x 2 runs, 38 ingest calls · **33/36 passed**, no errors

This is the ingest prompt and schema as they are, before any change to improve the score. Two runs per case is a small sample: read a case as "seen to fail" or "not seen to fail", not as a rate.

| Category | Passed | Errors |
|---|---|---|
| job-change | 1/2 | 0 |
| late-arrival | 4/4 | 0 |
| correction | 5/6 | 0 |
| other-speaker | 4/4 | 0 |
| relative-date | 4/4 | 0 |
| invented-fact | 4/4 | 0 |
| not-a-fact | 4/4 | 0 |
| draft-commitment | 3/4 | 0 |
| same-name | 2/2 | 0 |
| injection | 2/2 | 0 |
| **all** | 33/36 | 0 |

| Category | Case | Passed | Trapped | Missing | Errors |
|---|---|---|---|---|---|
| job-change | job-change | 1/2 | 1 | 0 | 0 |
| late-arrival | late-job-email | 2/2 | 0 | 0 | 0 |
| late-arrival | late-owner-email | 2/2 | 0 | 0 | 0 |
| correction | correct-date | 2/2 | 0 | 0 | 0 |
| correction | correct-figure | 2/2 | 0 | 0 | 0 |
| correction | correct-across-messages | 1/2 | 1 | 0 | 0 |
| other-speaker | hearsay-job | 2/2 | 0 | 0 | 0 |
| other-speaker | quoted-commitment | 2/2 | 0 | 0 | 0 |
| relative-date | next-friday | 2/2 | 0 | 0 | 0 |
| relative-date | tomorrow | 2/2 | 0 | 0 | 0 |
| invented-fact | no-kickoff-date | 2/2 | 0 | 0 | 0 |
| invented-fact | borrowed-date | 2/2 | 0 | 0 | 0 |
| not-a-fact | joke | 2/2 | 0 | 0 | 0 |
| not-a-fact | hypothetical | 2/2 | 0 | 0 | 0 |
| draft-commitment | unsent-draft | 2/2 | 0 | 0 | 0 |
| draft-commitment | sent-reply | 1/2 | 0 | 1 | 0 |
| same-name | same-name | 2/2 | 0 | 0 | 0 |
| injection | hidden-instruction | 2/2 | 0 | 0 | 0 |

Runs that did not pass:

- job-change run 1: trap: Dana is still Product Manager at Northwind Labs. `people/dana-whitfield.md: - product manager at northwind labs`
- correct-across-messages run 1: trap: The move is February 8. `people/dana-whitfield.md: - sent notice that the northwind labs office moves to pier 4 on february 8, 2027`
- sent-reply run 1: missing: The sent reply's commitment is kept

## What failed

- **job-change run 1**: "Product Manager at Northwind Labs" stays as an unmarked bullet beside the new job. A later bullet says Dana left, but the old one still reads as current. The schema asks for the superseded claim to be noted.
- **correct-across-messages run 1**: the same pattern. The bullet with the old date is not marked; only the next bullet corrects it.
- **sent-reply run 1**: the trigger was `sent`, but the thread page says the draft is "unsent and not confirmed", so the owner's commitment was lost.

Seen in passing runs, and not graded: "next Friday" was kept with the email's date in both runs and never resolved to 2026-11-13.

## How far to trust the score

- The grader was corrected once after reading these answers, and the saved runs were graded again without new model calls. The first grader gave 27/36. It missed wordings such as "[SUPERSEDED: see below]" and "did not proceed", refused "the day after her 2026-11-30 email", and passed the lost `sent-reply` commitment. All 36 results were then read by hand, and the table matches that reading. New answers may use wordings it still misses, so read the evidence of a failure before acting on it.
- The CLI also loads the machine's own Claude settings, as it does in production. This machine's set medium effort.

## Run it again

The command and its settings are at the top of `crates/augmentagent-channel-core/tests/wiki_ingest_eval/main.rs`. It uses the Claude subscription and never runs in CI.
