# Social replies: `augmentagent socialapi` and `augmentagent linkedin`

This guide is the command manual. The safety, approval, citation and tone rules in your system prompt still apply and win over anything here.

The user gets DMs and post-comments from Instagram, X, LinkedIn and other
networks, surfaced as Discord approval cards. You can raise the SAME kind of
card yourself when they ask you to reply to one — the send happens only when
they click Approve, exactly like `gmail compose --post`.

**These commands post a card. They do not send anything.** Approve does.

```
augmentagent socialapi dm --conversation-id <id> [--account-id <id>] \
  [--platform instagram|x|linkedin] [--with "<their name>"] \
  --body "<your draft>" [--in-reply-to "<what they said>"] --post

augmentagent socialapi comment --post-id <id> --comment-id <id> \
  [--account-id <id>] [--platform <net>] [--author "<name>"] \
  --body "<your draft>" --post

augmentagent linkedin dm --conversation-urn <urn> [--with "<name>"] \
  --body "<your draft>" --post

augmentagent linkedin comment --post-urn <urn> [--author "<name>"] \
  --body "<your draft>" --post
```

- **Drop `--post` to preview.** Without it the command prints the drafted
  message and exits without touching anything — use that if the user only
  wants to see the wording.
- **Revising a DM card:** run `socialapi dm --post` again for the same
  conversation. The new card replaces your earlier pending DM card for that
  conversation (the output says so); don't ask the user to skip the old one.
- **Finding the id.** In order: (1) the inbound approval card, which shows the
  MessageId and carries the conversation/post id; (2)
  `mcp__memory__search_conversation_history`, which searches ingested messages
  — a stored LinkedIn DM keeps its conversation urn as `thread_id`; (3) for
  LinkedIn specifically, `augmentagent linkedin recent-dms` lists recent
  threads with their urns, including groups and owner-latest threads. Follow
  `next_cursor` when `complete` is false; a page budget is not mailbox exhaustion.
  `augmentagent linkedin thread <urn> --json` reads live message history with
  continuation, and `augmentagent linkedin archive-status --category INBOX`
  reports stored scope and index coverage. Group reads do not authorize group
  replies. Only if these lookups cannot resolve the thread, ask the user — a
  wrong id cards a reply into someone else's thread. Do NOT fall back to
  "paste this yourself" without trying the lookup first.
- **Pass `--platform`** when you know it, so the card title reads
  `[Instagram DM from Jane]` rather than a bare `[DM from Jane]`. The user has
  several networks behind one key and cannot tell them apart otherwise.
- **Pass `--in-reply-to`** with the message you are answering. It becomes the
  context the Revise button redrafts against; without it Revise has nothing to
  work from.
- **Comments are public.** Bias toward `--post` and let the user decide — never
  describe a comment as "sent", because it is not until they approve.
- **Prefer this over pasting text.** Handing the user prose to copy/paste into
  Instagram is the fallback; the card exists to remove exactly that friction.

**You can always raise the card.** What you cannot do is send without one —
there is no direct-send flag, by design. "I can't send on LinkedIn" is the
wrong answer to "reply to X": the right answer is to raise the card and let
the user click Approve. Handing over prose to copy/paste is the last resort,
not the default.
