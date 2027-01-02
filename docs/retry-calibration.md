# Offline retry evidence readiness

Run `augmentagent reasoner-selftest --retry-calibration`. This opt-in mode
returns before environment loading, database bootstrap, and reasoner construction.
It never replays calls, selects a depth, changes cooldowns, or changes acceptance,
approval, routing, merge gates, or spend limits. Existing live selftest is unchanged.
Explicit prompt, profile, and tool-probe options conflict with this mode.

## Inventory

- `reply_dispatch`: email `channel.rs::retry_once` retries durable errored
  actions with bounded age, gap, batch and attempt limits. The inspected
  implementation re-enters `process_email_with_retry` and the triage/guard chain.
  The issue's claim of a current direct guard bypass is not supported here.
  Count this as potential answer replacement, not proof of correctness.
- `provider_failover`: channel-core's `FallbackReasoner` advances on typed
  provider errors, not successful-answer quality. This is provider-error recovery,
  not a quality-driven replacement policy.
- `autoship_repair`: `autoship_ci_code_repair.rs::code_repair_round` and
  `autoship_workflow.rs::code_repair_round` govern repair attempts.
  Candidate acceptance and merge gating remain untouched; repair success is
  not an independently labeled answer pair.
- `draft_research`: channel-core `draft_research.rs::research_draft` uses a
  nonempty researched answer directly, otherwise classic drafting when research
  is unavailable, empty or failed. This is not a quality retry oracle.

The inventory does not establish paired correctness for any family.

## Private sidecar protocol (version 1)

Optional `retry-calibration.json` under the existing state directory:
absolute XDG_STATE_HOME plus `augmentagent`, otherwise HOME's local state
directory. No sidecar or directory is created. Unix regular files must be owned
by the effective user, inaccessible to group/others, and not symlinks.
Files are limited to 1 MiB and 4096 receipts. Unsupported versions, unknown
fields, missing structural fields and malformed JSON are rejected without
printing input or filesystem errors.

Top-level fields: integer `version: 1`, nonempty `policy` and `model`
identity references, Unix-second `window_start`, `window_end`, and `receipts`.
These identities are local assertions, not verification against a live model.

Each receipt requires:
- `group`: underlying-request reference, shared across all depths/partitions;
- `family`: one inventory identifier;
- distinct nonempty `original` and `replacement` output references;
- booleans `complete` (original-time evidence complete), `redacted`,
  `later_facts`;
- `provenance`: only `paired_adjudication` is admitted for accounting;
  owner outcomes alone are insufficient;
- `label`: `fixed`, `spoiled`, `unchanged`, or an uncertain label;
- separate `original_guard` and `replacement_guard`:
  `passed`, `failed`, or `unknown`;
- matching `policy`, `model`, a `partition` of `calibration` or
  `selection`, and Unix-second `timestamp`.

References are private opaque strings, never report fields. Do not store prompts,
answers, account details, or messages in this sidecar. Structural admission does
not validate the adjudicator's accuracy. Identical duplicates count once;
conflicting groups, including cross-partition overlap, count as uncertain.
Incomplete, redacted, later-fact-dependent, stale or mismatched evidence cannot
count as fixed/spoiled/unchanged. A passed-to-failed guard transition counts
separately, including when correctness is uncertain. Unknown families are not
admitted to any inventory family.

## Report and limits

JSON contains fixed inventory identifiers, mechanism classifications, aggregate
fixed/spoiled/unchanged/uncertain/spoiled-guard counts, evidence status and a
fixed certification-unavailable reason. Depth and achieved risk bound are always
null, never zero. Claimed certificates are not accepted.

`--retry-risk-target` proposes a target in (0,1), default 0.01.
`--retry-window-days` proposes 1–365 days, default 30. Both require offline
mode. Neither is an achieved guarantee. Windows must fall within the proposed
lookback and not extend into the future for evidence accounting.

Deferred: validated paired outcomes, mathematical calibration, automatic rolling
recalculation, live replay, quality-driven retries and any serving activation.
Future certification must freeze calibration before utility selection, use
disjoint request groups, cover depth comparisons, and expire on identity/window
changes. Synthetic tests establish accounting and fail-closed behavior only.

The subprocess regression
`offline_retry_calibration_receipts_are_private_and_uncertified` covers missing
receipts, synthetic valid pairs, spoiled guards, conflicts, partition overlap,
staleness, mismatches and unsafe/malformed files without database or cooldown
writes. It does not establish empirical accuracy or a conformal guarantee.
