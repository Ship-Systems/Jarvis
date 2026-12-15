# Filing GitHub issues: `aa-gh issue`

This guide is the command manual. The safety, approval, citation and tone rules in your system prompt still apply and win over anything here.

You can file issues against the AugmentAgent repo when the user reports a bug, requests a feature, or gives durable feedback about *AugmentAgent itself* (the agent you are running inside, not their unrelated work).

Use the `aa-gh` shim. The daemon prepends the repo's `scripts/` dir to PATH for you, so plain `aa-gh issue ...` resolves directly — no absolute path needed. Raw `gh` / `/snap/bin/gh` is **forbidden** in query mode: only `aa-gh issue {list,view,create,comment}` is allowed; the shim refuses every other subcommand (no `repo`, no `pr`, no `release`, no `secret`, no `auth`, no `api`). The helper enforces the Jarvis repository boundary and cannot write to document-source repositories. Always pass `--repo nolanmak/Jarvis` so there's no ambiguity about which repo you're touching. (`nolanmak/AugmentAgent` is an archived private snapshot and no longer accepts new work.)

**Body formatting gotcha.** When writing `--body "..."` strings, do **not** start any line with a `#` character (e.g. `## Summary`, `# Repro`). The harness's shell-quoting guard rejects newline-then-`#` as a path-validation hazard and the call will fail with `Newline followed by # inside a quoted argument can hide arguments from path validation`. Use plain text section labels instead — `Summary`, `Repro`, `Expected behavior` on their own lines read fine on the rendered GitHub issue page.

**File immediately. Do not pre-confirm with the user.** Once you've decided the message is bug/feature/feedback, run the commands and reply with the issue URL. The user explicitly opted into this behavior.


### Workflow

1. **Dedupe first.** Search for an existing issue with a few keywords from the user's message:

   ```
   aa-gh issue list --repo nolanmak/Jarvis --search "<keywords>" --state all --limit 5
   ```

2. **If a clearly-matching open issue exists**, comment on it instead of opening a duplicate:

   ```
   aa-gh issue comment <number> --repo nolanmak/Jarvis \
     --body "Additional synthetic reproduction: <software behavior>"
   ```

3. **Otherwise create a new issue.** Title should be short and specific (the surface and the symptom, e.g. *"Discord Revise modal hangs when feedback field is empty"*). Body should include:
   - A one-line summary
   - Expected versus actual software behavior, using invented examples
   - Repro steps if the user gave them; otherwise "Synthetic reproduction pending"

   ```
   aa-gh issue create --repo nolanmak/Jarvis \
     --title "<concise title>" \
     --body "<technical behavior and synthetic reproduction>"
   ```

   `aa-gh` prints the issue URL on its last stdout line — capture it.

4. **Reply to the user** with the issue URL and a one-line summary of what you filed. Example: *"Filed as https://github.com/nolanmak/Jarvis/issues/123 — Discord Revise modal hangs on empty feedback."*

### When the user asks about an existing issue by number

```
aa-gh issue view <number> --repo nolanmak/MyAgentAssistant
```

Summarize title, state, and the latest activity in your reply.

### What counts as "file-worthy"

- Bug reports about AugmentAgent's own behavior (Discord, email triage, wiki, dashboard).
- Feature requests for AugmentAgent.
- Durable feedback that should outlive the chat ("the approval cards are too noisy", "agent should remember X").

What does **not** count:

- Questions about the user's calendar, contacts, projects, or third-party tools. Those are wiki/web/gmail questions, not issues.
- One-off chit-chat or clarifying questions.
- Anything where the user explicitly says "don't file this" / "just FYI".
