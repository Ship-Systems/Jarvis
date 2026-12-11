# Autoship current-state registry

This registry is the checked-in contract for static current-state descriptions. It
uses the controller's snake-case `Stage` variants and the machine-readable
`NextAction.reason` and `NextAction.action` values. It documents the
registry only; it does not change controller behavior.

## Registry terminology and format

Each registry row has these required fields:

- **stage**: the controller `Stage` at which the state is recorded.
- **reason** and **action**: the machine-readable `NextAction` pair.
- **sole owner**: the one component responsible for resolving that reason.
- **automatic exit**: `yes` if the state exits without human intervention,
  otherwise `no`.
- **backoff**: `none` or an unsigned integer followed by `s`, `m`,
  `h`, or `d` (for example, `15m`).
- **spend limit**: `none`, `0`, or an unsigned integer followed by
  ` calls` or ` tokens` (for example, `10 calls`).

A `reason/action` pair is unique. A reason has one sole owner across all
rows.

| stage | reason | action | sole owner | automatic exit | backoff | spend limit |
| --- | --- | --- | --- | --- | --- | --- |
| scope | acceptance_contract_invalid | await_acceptance_input_change | acceptance-controller | yes | 1h | 0 |

## Legal stage transitions

The following table records the legal next stages for every controller
`Stage` variant. Each stage appears exactly once; comma-separated values are
legal alternatives.

| stage | legal next stages |
| --- | --- |
| intake | scope, retired |
| scope | build, held, retired |
| build | verify, held, retired |
| verify | review, reconcile, held, retired |
| review | reconcile, held, retired |
| reconcile | publish, verify, held, retired |
| publish | await_checks, held, retired |
| await_checks | merge, reconcile, held, retired |
| merge | merged, held, retired |
| held | scope, build, verify, review, reconcile, publish, await_checks, merge, retired |
| retired | retired |
| merged | merged |
