# Autoship current-state registry

This document is the offline canonical registry for controller current-state
reason/action pairs. It documents no loader, persistence, or runtime
enforcement.

## Terminology and schema

The controller's `Stage` names are the stage vocabulary. A registry entry uses
the controller's `NextAction.reason` and `NextAction.action` machine
identifiers exactly. Each entry must provide these required fields: `stage`,
`reason`, `action`, `sole owner`, `automatic exit`, `backoff`, and
`spend limit`.

Stage, reason, action, sole owner, and automatic exit are lowercase
machine identifiers made of ASCII letters, digits, and underscores. A reason
has one sole owner across all entries, and a reason/action pair is unique.
`automatic exit` identifies the event that ends the state without manual
authorization. Backoff is either `event` or an ISO-8601 whole-unit duration
`PT<n>S`, `PT<n>M`, or `PT<n>H`, where `n` is positive. Spend limit is
`0` or a positive decimal integer followed by `_tokens`.

## Legal stage transitions

The destinations below are derived from controller checkpoint transition paths.
`none` denotes a terminal stage.

| stage | legal destinations |
| --- | --- |
| intake | scope, held, retired |
| scope | build, reconcile, held, retired |
| build | verify, reconcile, held, retired |
| verify | review, reconcile, held, retired |
| review | reconcile, held, retired |
| reconcile | build, verify, publish, await_checks, merge, held, retired |
| publish | await_checks, merge, reconcile, held, retired |
| await_checks | merge, reconcile, held, retired |
| merge | merged, reconcile, held, retired |
| held | intake, scope, build, verify, review, reconcile, publish, await_checks, merge, retired, merged |
| retired | intake |
| merged | none |

## Canonical entries

| stage | reason | action | sole owner | automatic exit | backoff | spend limit |
| --- | --- | --- | --- | --- | --- | --- |
| scope | acceptance_contract_invalid | await_acceptance_input_change | controller | on_changed_input | event | 0 |
