# Owner full mode

Full mode gives the owner's own Jarvis conversations the same reach as an
interactive Claude Code session on the Legion: shell, the owner's skills,
plugins and MCP servers, and no permission prompts. Spec:
[specs/owner-full-mode.md](specs/owner-full-mode.md). Tracking: #3491.

## Turning it on

Set `AUGMENTAGENT_FULL_MODE=on` in the daemon's environment. Anything else,
including unset, leaves it off, and every turn uses the normal `ask_opts`
preset. Turning it off is the response to anything unexpected (spec R1).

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
  plus Jarvis's read-only memory MCP.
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

## Related

- The auto-updater now tells the owner once when the deployed checkout is
  dirty, because a dirty checkout pauses every deploy (spec R3).
- Replies Jarvis wrote to webhook relays are left out of a full-mode turn's
  history (spec D13).
