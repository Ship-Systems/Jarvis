# Autoship current-state registry

This is the authoritative current-state description for Autoship. It is checked by
`autoship_registry_contract`; historical design notes do not change this registry.
It is a static contract: it records what a parked or waiting workflow means and
who may resolve it. It does not change controller behavior, and nothing reads it
at runtime.

The registry borrows the controller's vocabulary verbatim. Stage names are the
serialized snake-case `Stage` variants, and `Reason` / `Action` are the
machine-readable `NextAction` fields, never prose from a model transcript.

## Terminology

- **Reason** — the `NextAction.reason` the controller emitted.
- **Action** — the `NextAction.action` paired with that reason.
- **Stage** — the `Stage` the checkpoint sits at while the state is current.
- **Owner** — the single component that may resolve the reason. One reason has
  exactly one owner across the whole registry; a reason two components could
  clear is a reason nobody clears.
- **Automatic exit** — the condition that ends the state without further input.
- **Backoff** — how long the controller waits before re-examining the state.
- **Spend limit** — the budget a single resolution attempt may consume.

## Required fields

Every registry row supplies all seven fields; a blank cell is a malformed row.

| Field | Accepted values |
| --- | --- |
| Reason | a `NextAction.reason`, lowercase snake_case |
| Action | a `NextAction.action`, lowercase snake_case |
| Stage | a stage listed under *Stages and legal transitions* |
| Owner | a single component name |
| Automatic exit | the condition that releases the state |
| Backoff | `none`, `fixed polling`, or `exponential <from>-<to>` with `s`, `m` or `h` units (`exponential 5m-60m`) |
| Spend limit | `none`, or `bounded <count> <unit>` (`bounded 8 attempts`) |

A `Reason` / `Action` pair appears at most once. Two stages that park for the
same cause share one row; if they genuinely differ, the reasons differ too.

## Stages and legal transitions

Every `Stage` variant has exactly one row.

| From | Legal next stages |
| --- | --- |
| intake | scope, held, retired |
| scope | build, held, retired |
| build | verify, held, retired |
| verify | review, reconcile, held, retired |
| review | reconcile, held, retired |
| reconcile | publish, verify, held, retired |
| publish | await_checks, merge, held, retired |
| await_checks | merge, reconcile, held, retired |
| merge | merged, held, retired |
| held | intake, scope, build, verify, review, reconcile, publish, await_checks, merge, retired |
| retired | retired |
| merged | merged |

A transition is performed only by the component named for the resulting reason.
`held`, `retired`, and `merged` do not authorize a resumption: their listed
automatic exit is the only automatic path.

## Reason and action registry

`none` means no retry or no additional spend. `fixed polling` is observation,
not exponential retry. A bounded limit is consumed by the named owner only.

| Reason | Action | Stage | Owner | Automatic exit | Backoff | Spend limit |
| --- | --- | --- | --- | --- | --- | --- |
| acceptance_contract_invalid | await_acceptance_input_change | scope | acceptance-input-controller | owner supplies a revised acceptance input | none | none |
| acceptance_strategy_escalation | escalate_acceptance | scope | acceptance-escalation | bounded strategy completes or exhausts | exponential 5m-60m | bounded 4 strategies |
| acceptance_strategies_exhausted | await_new_execution_inputs | held | acceptance-input-controller | owner supplies new execution inputs | none | none |
| acceptance_verifier_amendment_declined | await_acceptance_input_change | scope | acceptance-input-controller | owner supplies a revised acceptance input | none | none |
| acceptance_verifier_evidence_unknown | await_original_evidence_recovery | held | evidence-recovery | original evidence is recovered and validated | fixed polling | bounded 1 recovery sweep |
| acceptance_verifier_repair_exhausted | await_acceptance_input_change | scope | acceptance-input-controller | owner supplies a revised acceptance input | none | none |
| acceptance_verifier_infrastructure_unavailable | await_verifier_infrastructure_recovery | held | verifier-recovery | verifier infrastructure becomes healthy | exponential 1m-60m | bounded 8 attempts |
| adopted_execution_retry | resume_preserved_pr | held | owner-recovery | preserved PR is eligible for owner-approved resume | fixed polling | bounded 1 resume |
| automatic_pr_routing_held | retry_automatic_pr_routing | held | publication-router | routing succeeds or is retired | exponential 5m-60m | bounded 8 attempts |
| building | build | build | build-controller | build checkpoint is recorded | none | bounded 1 build |
| ci_pending | await_checks | await_checks | checks-observer | required checks reach a terminal result | fixed polling | none |
| draft_parked | resume | held | review-recovery | draft is cleared and review is eligible | fixed polling | bounded 1 resume |
| inputs_changed | rescope_executable_acceptance | scope | scope-controller | revised scope is accepted | none | bounded 1 rescope |
| original_native_custody_recovered | requalify_original | scope | qualification-recovery | original baseline is qualified | none | bounded 1 qualification |
| original_semantic_witness_recovered | requalify_original_measurement | scope | qualification-recovery | retained measurement is qualified | none | bounded 1 qualification |
| publishing_revision | push | publish | publication-controller | publication receipt is recorded | exponential 5m-60m | bounded 8 attempts |
| readiness_assessment_invalid | await_readiness_input_change | held | readiness-controller | owner supplies corrected readiness input | none | none |
| readiness_assessment_retry | retry_scope | scope | readiness-controller | scope retry completes or fences | exponential 5m-60m | bounded 8 attempts |
| resource_capacity | await_capacity | held | capacity-controller | capacity lease is available | fixed polling | none |
| retry_cycle_exhausted | rescope_executable_acceptance | scope | retry-recovery | bounded rescope completes or retires | none | bounded 1 rescope |
| scope_deferred | retry_scope | scope | scope-controller | deferred scope becomes eligible | exponential 5m-60m | bounded 8 attempts |
| scope_policy_changed | rescope_executable_acceptance | scope | scope-policy | policy-compliant scope is recorded | none | bounded 1 rescope |
| verification_infrastructure_retry | retry_verification | verify | verification-retry | verification succeeds or retry budget exhausts | exponential 1m-60m | bounded 8 attempts |
| verification_started | run_verifier | verify | verification-controller | verifier result is recorded | none | bounded 1 verification |

`acceptance_contract_invalid` is a scope-stage park: the issue's acceptance
inputs do not describe a contract the verifier can check. No amount of retrying
changes that, so the state has no backoff and no spend limit, and it exits only
when the acceptance inputs themselves change.

## Bounded declarations

`TERMINAL_PARK_RECOVERY_REASONS` and `INITIAL_INPUT_WAITS` are the bounded
runtime declarations for the recovery holds above. The registry-contract test
parses both declarations, rejects dynamic members, and requires every emitted
literal pair to have exactly one registry row.
