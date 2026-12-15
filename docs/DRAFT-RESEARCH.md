# Research drafting

Reply drafts can research before they are written: read the wiki, search
memory, run the read-only lookups (Gmail search, calendar, Meetup, LinkedIn
DMs, repository documents, issues), run small programs in a sandbox, and search
and fetch the web. Spec: `docs/specs/owner-full-mode.md` D5 and R2.
Tracking: #3491.

## The boundary

A drafting call starts from a stranger's message with nobody watching, so it
runs as **bridged Claude** (`draft_research::draft_research_opts`): every file
and command tool is served by Jarvis's tool bridge, as for autoship.

- The wiki is read-only. Write and Edit reach only a fresh per-call workspace,
  `<state dir>/draft-workspaces/<uuid>/` (0700), removed when the call ends.
  Daemon start sweeps any a crash left behind.
- Commands are the shared read-only lookup list, `common` scope (no owner
  finance), and the sandboxed workspace programs (no network).
- Native `WebSearch` and `WebFetch` and the read-only memory server sit beside
  the bridge. There is no host shell and no verb that sends or writes, so an
  approval card stays the only way a reply goes out.
- Claude only. If research cannot run (no wiki root, not Linux, no state
  directory) or the call fails, the classic `draft_opts` path writes the
  draft instead, so drafting is as available as before.

## Which drafts

Switched: the two redraft paths in `draft_workflow.rs`, LinkedIn DM replies,
and SocialAPI DM replies. A SocialAPI DM stays on the classic path when the
read-only SocialAPI MCP is on (the bridge admits no other server) or when the
DM carries an image (outside the bridge's read roots).

Unchanged: the text-only edit pass, `draft_evidence`, LinkedIn feed comments,
own-post replies and invitations, and SocialAPI own-post replies.

## Drafting fetches (spec R2)

A stranger's message can try to steer a draft into fetching a URL that
carries private data. There is no preventive control (owner decision); the
detection is the dashboard page **Drafting fetches** (`/web/drafting-fetches`,
JSON at `/api/web/drafting-fetches`). It lists every web search and fetch a
draft made, newest first, with the inbound message id. Drafting audit rows
carry `session_id = draft_research:<message id>`. The tool-audit log keeps 14
days.
