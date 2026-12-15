# Owner full mode

Full mode gives the owner's own Jarvis conversations the same reach as an
interactive Claude Code session on the Legion: shell, the owner's skills,
plugins and MCP servers, and no permission prompts. Spec:
[specs/owner-full-mode.md](specs/owner-full-mode.md). Tracking: #3491.

## Turning it off

Full mode is on by default. Set `AUGMENTAGENT_FULL_MODE=off` in the daemon's
environment to turn it off; every turn then uses the normal `ask_opts` preset.
That is the response to anything unexpected (spec R1).

## Which turns run in full mode

Only these, and only while the switch is on:

- a Discord message from `allowed_user_id` (not a webhook relay) in a DM, in
  the query channel or an extra query channel, or in a thread under one, that
  is not a yolo thread and was not handled as an owner command;
- a dashboard turn whose request `requireAuth` admitted by a Cloudflare
  Access login. Dashboard API-key and local-browser requests use the normal
  preset.

Slack, the iMessage owner surface, WhatsApp, voice, phone, relays, loops and
`augmentagent wiki ask` never run in full mode. A conversation that selected a
non-Claude provider keeps the normal preset on that provider.

## What a full-mode turn gets

- The `claude` CLI with `--dangerously-skip-permissions`, running as the
  daemon user in `$HOME`, with the daemon's environment (minus `PLAID_*` and
  `ANTHROPIC_API_KEY`).
- The owner's `~/.claude` settings, hooks, plugins, skills and MCP servers,
  plus Jarvis's read-only memory MCP and every per-turn Jarvis tool a normal
  owner turn gets: computer use, model switching, Composio sign-in, compute,
  phone, voice and NewsletterBuddy.
- TabAgent from the owner's own MCP server, with its full tool set. A
  dashboard turn tags its browser session with the turn
  (`TABAGENT_RUN_ID=web:<turn id>`), so the live browser preview and "Show
  work" follow it.
- Jarvis's instructions appended to Claude Code's own system prompt
  (`schema/wiki-owner-full.md`, then `schema/wiki-ask.md` without its
  restricted-mode sections).
- Opus, pinned, and Claude only: no other provider serves a full-mode turn.
- The builder resource tier (4 GiB), not the 1 GiB text tier.
- No approval cards and no high-risk tool pings. Every tool call still goes
  to the tool audit log.

A full-mode turn can do anything the daemon user can, including sending,
paying, deleting and changing Jarvis itself. That is the accepted risk in the
spec (R1): only the owner can start one, but text the turn reads (an email, a
web page) can still try to steer it.

## Controls in a Discord conversation

- `/stop` (or `/cancel`) stops the running turn in this conversation. It ends
  the CLI process tree only: anything the turn started in the background, or
  on other machines, keeps running.
- `/reset` starts a fresh Claude session in a channel that has one. It is
  refused while a turn is running. In a DM it has nothing to reset: DMs send
  their history with each message.
- Neither works in a yolo thread.

## When Claude is unavailable

A full-mode turn needs Claude. When Claude is latched (out of quota or down),
or the conversation selected another provider, the turn runs on the normal
preset and the reply starts with a tag such as
`[limited mode: Claude unavailable until 9:30 AM ET]`. A full-mode turn that
fails after it started is reported as `Full-mode turn failed partway: …` and is
never re-run elsewhere, because it may already have acted.

## Long turns

The timeout is the full-agentic budget (twice `AUGMENTAGENT_REASONER_TIMEOUT_SECS`,
2 hours by default). `AUGMENTAGENT_FULL_MODE_TIMEOUT_SECS` overrides it for full
mode only. From five minutes in, Discord shows one status message
(`Still working · 15m elapsed · /stop to cancel`), edited every five minutes and
deleted when the turn ends.

## Rework in full mode

Pending approval cards have a **Rework in full mode** button (owner only). It
opens a public thread in the query channel, or links to the card's existing
one, and writes `<state dir>/rework/<action id>.md`: the inbound message,
fenced as untrusted data, and the current draft. Every message in that thread
is a full-mode turn that knows which card it is reworking. When a revision is
ready, the turn posts it back with
`augmentagent approvals set-text <action id> --text-file <path>`, which goes
through the running daemon: the draft is replaced exactly and the card is
posted again. Approve on the new card sends it. A card that is no longer
pending refuses set-text with its status.

The thread's instruction not to send directly is a discipline: a full-mode
turn could send. It holds because the owner is in that conversation (spec D6,
R1).

## In the dashboard

- The thread header always shows the model the thread runs on, for example
  `Claude Opus · full mode`, refined to the exact model once a turn reports it.
  A thread that selected another provider shows `Codex · limited mode`.
- The browser panel says `Live` only while frames arrive. TabAgent sends a
  frame only when the page changes, so a still page reads
  `Live · no change for 12s`. The polled picture is labelled `Latest step`.
- The live browser and every browser replay open full screen (the corner
  button). The newest replay in a thread opens by itself; older turns keep
  theirs under "Browser replay".

## Related

- The auto-updater now tells the owner once when the deployed checkout is
  dirty, because a dirty checkout pauses every deploy (spec R3).
- Replies Jarvis wrote to webhook relays are left out of a full-mode turn's
  history (spec D13).
