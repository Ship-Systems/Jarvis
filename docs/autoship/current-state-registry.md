# Autoship current-state registry

This document is the checked-in registry of autoship current states. It is a
static contract: it records what a parked or waiting workflow means and who may
resolve it. It does not change controller behavior, and nothing reads it at
runtime. `crates/augmentagent-channel-core/tests/autoship_registry_contract.rs`
parses the tables below offline and fails the build when they drift.

The registry borrows the controller's vocabulary verbatim. Stage names are the
serialized snake-case `Stage` variants, and `reason` / `action` are the
machine-readable `NextAction` fields, never prose from a model transcript.

## Terminology

- **stage** — the `Stage` the checkpoint sits at while the state is current.
- **reason** — the `NextAction.reason` the controller emitted.
- **action** — the `NextAction.action` paired with that reason.
- **sole owner** — the single responsibility that may resolve the reason. One
  reason has exactly one owner across the whole registry; a reason two parties
  could clear is a reason nobody clears.
- **automatic exit** — `yes` when the state leaves on its own once the backoff
  elapses, `no` when it stays until the sole owner supplies new input.
- **backoff** — how long the controller waits before re-examining the state.
- **spend limit** — the budget a single resolution attempt may consume.

## Required fields

Every registry row supplies all seven fields; a blank cell is a malformed row.

| field | accepted values |
| --- | --- |
| stage | a snake-case `Stage` variant listed under *Legal stage transitions* |
| reason | a `NextAction.reason`, lowercase snake_case |
| action | a `NextAction.action`, lowercase snake_case |
| sole owner | a single owner name, lowercase snake_case |
| automatic exit | `yes` or `no` |
| backoff | `none`, or an unsigned count with the unit `s`, `m` or `h` (`30s`, `15m`, `1h`) |
| spend limit | `none`, or an unsigned budget in a `Snapshot` spend unit (`4 model_calls`, `20000 tokens`) |

A `reason` / `action` pair appears at most once. Two stages that park for the
same cause share one row; if they genuinely differ, the reasons differ too.

## Legal stage transitions

Every `Stage` variant has exactly one entry. `none` marks a terminal stage that
no transition leaves.

| stage | legal next stages |
| --- | --- |
| intake | scope, held, retired |
| scope | build, held, retired |
| build | verify, reconcile, held, retired |
| verify | review, build, held, retired |
| review | reconcile, verify, held, retired |
| reconcile | publish, verify, scope, held, retired |
| publish | await_checks, reconcile, scope, held, retired |
| await_checks | merge, reconcile, held, retired |
| merge | merged, held, retired |
| held | intake, scope, build, verify, review, reconcile, publish, await_checks, merge, retired |
| retired | none |
| merged | none |

## Registry

| stage | reason | action | sole owner | automatic exit | backoff | spend limit |
| --- | --- | --- | --- | --- | --- | --- |
| scope | acceptance_contract_invalid | await_acceptance_input_change | acceptance_input_author | no | none | none |

`acceptance_contract_invalid` is a scope-stage park: the issue's acceptance
inputs do not describe a contract the verifier can check. No amount of retrying
changes that, so the state has no backoff and no spend limit, and it exits only
when the acceptance inputs themselves change.
