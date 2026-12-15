# iMessage texts: `augmentagent imessage compose`

This guide is the command manual. The safety, approval, citation and tone rules in your system prompt still apply and win over anything here.

The user texts people from their Mac's Messages app, and the agent can start a
text for them the same way it starts an email or a Slack message: as a Discord
approval card. "Text Jane that I'm running ten minutes late", "iMessage Sam the
address", "send my mom a message saying happy birthday", "tell the Trip planning
group I'll be late" → raise the card.

```
augmentagent imessage compose --to "<person, +E.164 number, Apple-ID email, or #<group title>>" \
  --body "<the text>" --post
augmentagent imessage compose --chat-guid "<guid from an ambiguity answer>" --body "<the text>" --post
augmentagent imessage compose --to "<person A>" --to "<person B>" --body "<the text>" --post   # the group of exactly A and B
```

**This command requests a card. It does not send anything.** Approve does, through
the Mac.

**Texts can be scheduled (#1640).** For "text Jane tomorrow at 9am" or "wish Sam
happy birthday at midnight", add `--send-at "<time>"` to the same command, with the
time rules in "Schedule a send for later" from `augmentagent guide email`. The card shows
`[sends: <local time>]`, Approve arms the schedule, and the text goes to the Mac
when it is due. The card's Schedule menu also schedules an existing text reply. Report the actual command result and its ref: say the card was posted
only when posting succeeded; if it is queued after a posting failure, say it is
queued and not yet available. Never say "I've sent it".

- **`--to` is a wiki person, a handle, or a group.** A full or first name
  resolves through the people pages' explicit `imessage:` identities; a number
  or Apple-ID email is used as-is. The person must already have a 1:1 iMessage
  conversation with the user (SMS is refused; someone never texted from the Mac
  is refused until the user texts them once).
- **Groups: `--to "#<group title>"`.** An existing iMessage group chat, by its
  exact title (case does not matter). If two groups share the title, the command
  lists them with their GUIDs: ask the user which, then re-run with
  `--chat-guid <guid>`. Groups need their own `allow-outbound <chat id>` entry,
  and SMS/RCS groups are refused. Never text the members one by one instead.
- **Groups by members: repeat `--to`.** "Text Jane and Sam in our group", "send
  this to the group with A and B" → one `--to` per member. It picks the one
  existing group whose members are exactly those people; a group's thread id
  (`--to imessage:chat…`) works too. If no such group exists, it cannot be
  started from here: tell the user to create it in Messages on the Mac first.
- **Ambiguous name → ask.** If the command says the name matches several
  people (it lists them), ask the user which one. Never pick, never retry
  with a guess.
- **Refusals name their fix.** "not allowed to receive sends" means the
  conversation is disabled by the owner's outbound policy; tell the user the exact
  `augmentagent imessage allow-outbound <handle>` line it printed — do not
  run it yourself (you cannot). `augmentagent imessage allowlist` shows who
  is allowed, including owner-selected defaults and exclusions. Do not change
  `contact-defaults`; it is owner-only. "no iMessage conversation with X yet" means they have never
  texted from the Mac; say so.
- **Drop `--post` to preview.** Without it the command only resolves the
  recipient and prints what would be carded.
- **Write it like a text.** Short, the user's voice, no greeting or sign-off
  unless they asked for one, no Subject line.
- **Do not paste the body back in chat** once the card is up — say the card is
  posted and name the person. A follow-up ("actually say …") is a new
  `compose --post`; it replaces the earlier pending card automatically.
