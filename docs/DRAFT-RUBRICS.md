# Offline draft rubrics

This increment exports only an account-independent local library. It makes no
model calls and is not wired to triage, drafting, cards, approval or delivery.
Per-scope `ScopeConfig` defaults off; even enabling it leaves
`live_available()` false.

## Local workflow

Construct a version-1 `Scope` with explicit channel, contact tier and thread
type. Empty, unknown and malformed attributes are unavailable. Scope IDs hash
an unambiguous serialized tuple. Open `Repository` on an existing wiki root;
all ancestors and rubric entries must be real directories/files, not symlinks.
Pages live in `rubrics/<scope-id>.md`. Supply four to eight bounded single-line
criteria to `propose`. The first page is created exclusively; subsequent
candidates become uniquely named proposals. Owner pages are never replaced.
Concurrent creation fails safely.

Use explicit synthetic or separately authorized offline `Example` records:
stable example, action and thread identities, attributable completed owner
feedback, and matching nonempty draft/feedback fingerprints. Execution success
is not approval. Do not join current mutable drafts to historical feedback.
Duplicate IDs or actions exclude every affected example, including conflicting
labels. Missing attribution, unfinished outcomes and unmatched records have
separate exclusion counts. Text is not included in diagnostics or metadata.

`qualify` consumes supplied per-criterion scores in [0,1], averages them and
computes tie-aware AUROC with Approve positive and Revise/Skip negative.
Nonfinite scores and malformed score vectors fail closed. Training and held-out
example/action/thread identities must be disjoint, even for excluded records.
Defaults require AUROC >= 0.70 and at least ten eligible held-out examples per
class. Configured thresholds may be stricter, not weaker. An absent class makes
AUROC undefined and cannot qualify.

`record_fit` writes immutable metadata for the exact page fingerprint, without
raw history. `fit` returns unavailable after content edits; malformed metadata
is an error, never qualification. Repeated fit writes fail rather than replacing
evidence. Storage errors must be treated as unavailable by callers.
`summarize` accepts explicit disjoint before/after cohorts and retains eligible
denominators, outcome counts and exclusions; zero-denominator rates are absent.
Callers must partition replay and cohorts by scope.

## Deferred rollout

Fixtures prove machinery, not real rubric quality or fewer owner revisions.
Live induction, authorized history integration, drift rebuilding, shadow scoring,
judging, targeted revision and owner-card presentation remain unavailable.
No external backend, spending, accounts or migration is enabled here.

Future online work requires separately qualified availability, a tool-free judge
and revision, token caller `rubric_judge`, a configurable 25-second total budget,
at most one targeted revision, no alternate-backend retry, and original guarded
draft fallback marked unavailable. Approval, stale-draft, evidence and
unsourced-value guards remain authoritative. Criterion details belong only on
owner-only adapter surfaces, never recipient bodies. No self-improve merge
gating changes are included.
