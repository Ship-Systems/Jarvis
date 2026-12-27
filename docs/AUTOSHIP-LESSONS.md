# Autoship: lessons from other issues

Off by default. Set `AUGMENTAGENT_AUTOPR_LESSONS=1` (or `true`) for the daemon to
turn it on. With it off, prompts are byte-identical and no lesson state is
read or written.

## What it adds

The scope and build prompts of the issue lane get two extra sections:

- **Lessons from other merged autoship work**: up to 3 lessons, 2 KB in total,
  whose files match a path named in the issue or the plan.
- **Active repository rules**: a read-only copy of the promoted alignment
  rules, up to 2 KB. The alignment gate still loads and enforces its own copy.

Both are advice. They change no policy, permission, review or merge decision,
and they make no model or GitHub call.

## Where a lesson comes from

At the start of an issue's scope or build, autoship reads new first-parent
merge commits on `origin/main` from its own `agent-fix/issue-N` branches. A
lesson holds the changed paths, line counts, PR, issue and commit, plus the
kinds of failure recorded for that issue before the merge.

Nothing is copied from issue text, comments, commit messages, review notes or
raw gate output. A failure is one of a fixed set of causes. A gate failure may
also name a compiler code, or a failing test whose function exists in the merged
code. Infrastructure, provider and publication failures are left out.

## When a lesson expires

- a commit of its PR is reverted on `main`; or
- at least half its files changed substantially (30% of the file, or 1,000
  lines) since the merge.

A lesson whose merge is newer than the checkout's base is withheld, not deleted.

## Comparing runs

Every enabled prompt logs one line. A run with the flag off logs none.

```text
autoship lessons shown issue=123 stage="scope" lessons="pr#45@0123456789ab" lesson_bytes=812 rule_bytes=0
```

`lessons="none"` means the flag was on and nothing matched.

State is `autopr-lessons.json` in the daemon state directory
(`AUGMENTAGENT_AUTOPR_LESSONS_FILE` overrides it). Deleting it is safe: the last
100 merges are read again.

## Limitations

- Only merge commits count. A squash merge or a hand-made commit teaches nothing.
- A failure is linked to its fix by issue and time: it was recorded before that
  issue's PR merged. The lesson does not claim which line fixed it.
- Failure history keeps 8 attempts per issue and is cleared on re-admission, so
  some lessons show only what merged.
- A path must be named in the issue or plan. Related files are not inferred.
- Revising an open PR does not show lessons.
