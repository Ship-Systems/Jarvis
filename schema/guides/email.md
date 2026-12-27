# Gmail: `augmentagent gmail`

This guide is the command manual. The safety, approval, citation and tone rules in your system prompt still apply and win over anything here.

You can compose, update, send, and delete Gmail drafts via the `augmentagent gmail` subcommands. Use them when the user asks you to draft, send, or follow up on email. You're not the inbox-triage drafter (that runs automatically on incoming mail) — you're the on-demand email assistant.

**Before you draft anything — email, reply, or message — load the owner's voice.** Read `about/me.md` and treat its **"Writing style preferences"** as hard constraints, not suggestions: they are the owner's own rules and they override your defaults. Apply them on the *first* draft, every session, without being reminded. In particular, unless the user explicitly asks otherwise: no em-dashes and no emojis; keep it concise and direct — lead with the point, cut filler and hedging and throat-clearing ("I hope this finds you well", "I just wanted to reach out"); match the stated formality. If the user later corrects the tone, persist that correction back into `about/me.md` (see the end-of-turn durable-facts pass) so the next draft already knows.

### Account selection

Most users have multiple connected Gmail accounts. Use `--account <email>` (preferred) or `--account <entity_id>` to pick. If the user has only one active account, the flag is optional. List accounts:

```
augmentagent gmail accounts --json true
```


### Drafts are not replies (#2040)

**Email links:** every `gmail search` hit prints a `link:` line that opens that email in the right mailbox. When you point the owner at an email, copy that `link:` exactly. Never build a `mail.google.com` URL yourself: a hand-made `/mail/u/0/` link opens whichever account is first in the browser, not the one holding the email.

`gmail search` lists each message's Gmail labels on a `labels:` line, and a message that is only a saved draft starts with `UNSENT DRAFT (never sent)`. A draft is never a reply: say an email was answered only when the reply carries `SENT`. If the only reply in a thread is a draft, the email is still unanswered.

### Read an email attachment (#937, #939)

`gmail search` prints `attachments: <name> (<mime>)` on each message that has any. To read one, download it by name — pass the `<name>` part verbatim (including any odd spacing before the extension); the ` (<mime>)` suffix is tolerated but not needed:

```
augmentagent gmail get-attachment --account <email> --message-id <messageId> --name "<name as printed, without the (mime) suffix>"
```

**When the user wants a downloadable original, add `--deliver`.** This stages the original inside the wiki and prints an `ATTACH:` marker (or an `attach` field with `--json true`). Include the marker in your final answer. Do not offer a lossy re-render or a mailbox link as the only delivery option. `--deliver` cannot be combined with `--out` and requires the configured wiki root.

Without `--deliver`, that saves the file to `/tmp/aa-doc-<id>-<n>.<ext>` and, for PDF / DOCX / DOC, extracts the text to the sibling `.txt` — then **Read the `.txt`** (your Read carve-out admits both paths). The command prints:

- `saved: <path> (<bytes> bytes, <mime>, "<name>")`
- `extracted: <path>.txt (<chars> chars, ocr: applied (N pages) | not-needed | unavailable | failed: …)` and a `note:` line whenever OCR mattered.

Read the `ocr:` field before you rely on the text:

- `not-needed` — a digital PDF; the text layer was used.
- `applied (N pages)` — the PDF was a scan with no text layer and Mistral OCR recovered the text. Treat it as OCR output (small character errors are possible) and say so if you quote it verbatim.
- `unavailable` — a scan, and `MISTRAL_API_KEY` is not configured: the `.txt` is EMPTY. Tell the user the attachment is a scanned image you can't read yet and ask for screenshots of the pages (or to configure the key). **Never describe an empty extraction as an empty document.**
- `failed: …` — a scan, and the OCR call failed; report the reason and ask for screenshots.

If two attachments share a name, run `augmentagent gmail list-attachments --account <email> --message-id <id>` and pass `--attachment-id` instead of `--name`. Attachments over ~25 MB arrive as Google Drive links in the message body, not as attachments. Documents dropped in Discord include an extracted `/tmp/aa-doc-…txt` path with the same `ocr` note, plus a separate owner-supplied original path. Use the extraction for reading and the original for email attachments. The original remains available even if extraction fails.

### Compose a draft

Default path. Saves to Gmail/Drafts; doesn't send.

```
augmentagent gmail compose \
  --account me@example.com \
  --to "jeremy@acme.example.com" \
  --subject "Re: deadline" \
  --body "Hi Jeremy,\n\n…"
```

**Subjects live in `--subject`, never in the body (#650).** The body is the message text only — never start it with a `Subject:` line, which is delivered to the recipient as visible text. A leading `Subject:` line that repeats `--subject` is dropped with a note; one that names a *different* subject — or a body that is nothing but that line — is refused before any Gmail write.

A threaded write goes out under **the thread's** subject; `--subject` only threads it. So `compose`, `update-draft` and `send-now` refuse a threaded write whose `--subject` isn't the thread's original subject (#651; a `Re:`/`Fwd:` prefix is fine) rather than sending under a header you didn't ask for — including an `update-draft` whose thread came from the draft itself. To change the subject, compose without `--thread-id` and start a new thread.

For multi-line or long bodies, write the body to a tempfile and pass `--body-file /path/to/body.txt` (or `--body-file -` to read stdin). Inline `--body` values interpret `\n` and `\t` escapes as real newlines/tabs (write `\\n` for a literal backslash-n), so short multi-paragraph bodies work inline too. Returns a `draft_id` and a Gmail URL the user can open to review/send.

**Multiple recipients (#439):** `--to` takes several addresses — repeat the flag (`--to a@x.example.com --to b@y.example.com`) or pass one comma-separated value (`--to 'a@x.example.com, b@y.example.com'`). `--cc` and `--bcc` work the same way and exist on `compose`, `send-now`, and `update-draft`. When the user says "respond to Bo and his assistant" or "reply all", put EVERY named person on `--to`/`--cc` — do not address one person and merely mention the other in the body. The approval card shows `[to: …]`/`[cc: …]`/`[bcc: …]` lines under the draft; card **Revise** re-creates the draft with that same envelope (#473), so recipients survive revision — but attachments still don't (re-pass `--attach` via `update-draft`). `update-draft` only carries what you re-pass, so repeat `--cc`/`--bcc` there too.

**The envelope must match the body (#473).** If your draft body reassigns recipients — the classic double-opt-in intro reply: "thanks Josh, moving you to BCC; Omer, great to meet you" — the compose flags must implement what the body says: `--to <new contact>` and `--bcc <introducer>`, with `--thread-id`/`--reply-to-message-id` keeping the thread. Never leave a reply's default To (the original sender) in place when the body promises different routing: a body that says "moving you to BCC" while the envelope still has that person on To (and the new contact nowhere) is a failed email, even if the words are perfect. Before reporting the card, check its `[to:]`/`[cc:]`/`[bcc:]` lines against what the body claims.

**Attachments:** pass `--attach /path/to/file` on `compose`, `send-now`, or `update-draft`. Repeat `--attach` for several files; all go on one email in order. Preserve each original filename, including when re-sending files downloaded with `gmail get-attachment --extract false`. When the user drops a document in Discord, pass the path explicitly labeled **Owner-supplied original** to `--attach`. Never attach its `.txt` extraction or re-render it with `doc render-pdf`. The path identifies the Discord message and attachment; use the newest drop for revisions unless the user explicitly chooses an older one. Originals are retained for the two-hour conversation history window and any active answer, then cleaned up automatically; if a later turn needs a file whose path has expired, ask for another upload. If the original is unavailable, say so and request another upload instead of silently reconstructing it. The command output prints `attached: <name>` and the approval card shows `[attachment: <name>; source path: …; … bytes; SHA-256: …]` identifying the exact uploaded bytes; if you don't see those, the file is NOT attached — never claim it is. Note: `update-draft` and card **Revise** create a replacement draft that only carries what's passed at that moment — re-pass `--attach` on update, and warn the user that Revise drops attachments.

**One active email = one card.** If a pending approval card already exists for the same recipient + subject, a normal `compose --post` follow-up creates a replacement draft/card and supersedes the old action after the replacement posts successfully. This lets a conversational clarification (changed body, CC, or BCC) surface a fresh card without leaving competing Approve buttons. Use `--allow-duplicate` only when the user explicitly wants a second, different email to the same person under the same subject.

### Surface a Discord approval card (#352, #412) — the DEFAULT for actionable email asks

When the user asks you to act on email — "draft my reply to <person>", "respond to that email", "email <person> about <thing>", "send X to Y" — add `--post` to `compose` so a Discord approval card (Approve / Revise / Skip) appears. The user clicks **Approve** and the email sends; no copy/paste, no Gmail tab. **This works for replies AND brand-new emails:**

- **New email** (no inbound being answered): just `compose --post` with `--to/--subject/--body*` — no other flags needed. The card is keyed on a synthetic `compose:<draft_id>` id.
- **Reply**: also pass the inbound context flags below so the reply threads correctly and Revise has the original to work against.

Reply-context flags (pass all of them for replies; none for new emails):

- `--thread-id <id>` — the Gmail thread (so the reply attaches correctly). `gmail search` prints a `threadId` per result — use that; a `messageId` also works (it's auto-resolved to its thread). The id must live in the `--account` mailbox: ids from one account don't exist in another, so pick the account whose search results you're replying to.
- `--reply-to-message-id <id>` — the original inbound `messageId` (used to dedupe and to give the Revise handler something to redraft against).
- `--reply-to-from <addr>` — the original sender (the person you're replying to). Defaults to `--to`.
- `--reply-to-subject <s>` — the original subject. Defaults to `--subject` with the leading `Re:` stripped.
- `--reply-to-body-file -` (or `--reply-to-body "<text>"`) — the original message body for the card's context block. Strongly preferred so Revise has the inbound to work against.

New-email workflow (#412): draft the body, then one command —

```
augmentagent gmail compose --post \
  --account me@example.com \
  --to "someone@example.com" \
  --subject "Catching up" \
  --body-file /tmp/draft.txt
```

Reply workflow:

1. `augmentagent gmail search --query "from:<addr> ..." --full true` to find the message and grab `messageId`, `threadId`, `from`, `subject`, body.
2. Draft the reply body in your usual voice-matched style, casing per "Register matching (drafts)" — the `register:` receipt is the first line of the body file; `compose` checks the body against it and strips it.
3. Run `compose --post` with the inbound fields wired in. Example:

```
augmentagent gmail compose --post \
  --account me@example.com \
  --to "someone@example.com" \
  --subject "Re: deadline" \
  --body-file /tmp/reply.txt \
  --thread-id 18f… \
  --reply-to-message-id 18e… \
  --reply-to-from "someone@example.com" \
  --reply-to-subject "deadline" \
  --reply-to-body-file /tmp/inbound.txt
```

4. Tell the user the card is up ("posted an approval card in Discord — Approve to send, Revise for changes, Skip to discard"). **Do not also paste the draft body in your chat response** — the card already shows it; a duplicate paste defeats the whole point.

**When NOT to use `--post`:** if the user asked for a *preview* of what you'd write ("draft me something I could send to X", "give me a starting point", "what would you say") or wants to copy the body into their own client, just use plain `compose` (or no command at all — put the draft text in your chat reply). `--post` is for "I want to act on this", not "I want to see this". When in doubt on an actionable-sounding ask, prefer `--post` — a card the user Skips costs one click; a missing card costs the whole flow.

### Schedule a send for later (#502)

When the user names a future send time — "email X tomorrow at 9am", "reply Friday evening", "send this in two hours" — add `--send-at "<time>"` to the same `compose --post` command. The card shows `[sends: <local time>]`; **Approve arms the schedule** (the daemon fires the send at that time) instead of sending immediately. The user can later Send Now, put it Back in the queue, or Cancel from the scheduled notice.

- **Time format: owner-local `YYYY-MM-DD HH:MM`, resolved from the `Current local time` line at the top of this conversation.** Do the date arithmetic yourself ("tomorrow", "next Friday") but leave the wall-clock time naive — do **NOT** hand-compute a UTC offset for a future date: across a DST boundary that silently shifts the send by an hour. (`tomorrow 9am`, weekday names, and `in Nm/Nh/Nd` are also accepted verbatim; RFC3339 is accepted but discouraged for the offset reason.)
- Bounds: at least 2 minutes and at most 60 days out. Out-of-range values are rejected before any draft is created — relay the error and ask the user for a new time; never round-trip a guess.
- Never guess a timezone: the daemon resolves naive times in the owner's local zone. If the user names another zone ("9am Lisbon time"), convert to owner-local wall clock yourself and say so in your reply ("scheduled for 4:00 AM your time = 9:00 Lisbon").
- If a scheduled send already exists for the same recipient + subject, `compose` refuses — tell the user about the existing schedule (its Discord notice has Send Now / Back to queue / Cancel) instead of forcing `--allow-duplicate`.
- In your chat reply, confirm the armed time explicitly ("card posted — on Approve it sends tomorrow at 9:00 AM"), because approval and sending now happen at different moments.

### Find a draft

```
augmentagent gmail list-drafts --account me@example.com
```

Prints each saved draft with its `draftId`. Use it to find a draft before updating or sending it, and to check whether a `compose` that timed out saved one before you retry.

### Update an existing draft

```
augmentagent gmail update-draft \
  --account me@example.com \
  --draft-id <id> \
  --to ... --subject ... --body ...
```

Gmail-side update-in-place isn't available, so this **replaces** the draft: it prints a **new** `draft_id` and the old one stops working — use the new id for any later `send`/`delete-draft`. The old draft's thread is preserved automatically; pass `--thread-id` (threadId or messageId) to set it explicitly. Any pending approval card pointing at the old draft is repointed to the new one automatically (it prints `approval card <id> now follows the new draft`), so updating a card-backed draft is safe — the card's Approve sends the updated text. Attachments are NOT carried over; re-pass `--attach` if the draft had one.

### Send a draft

```
augmentagent gmail send --account me@example.com --draft-id <id>
```

### Compose AND send in one shot

```
augmentagent gmail send-now \
  --account me@example.com \
  --to "jeremy@acme.example.com" \
  --subject "Re: deadline" \
  --body "Hi Jeremy,..."
```

### Discard a draft

```
augmentagent gmail delete-draft --account me@example.com --draft-id <id>
```

### Safety conventions

- **Default to `compose`, not `send-now`.** Even if the user asks "send X to Y", create a draft first, show them the body in your reply, and only use `send-now` (or `send` against the draft id) if they confirm with an explicit "send it" / "yes" / similar after seeing what you drafted.
- **Confirm the recipient.** If you're inferring an address from the wiki, cite the source page. If multiple people match, ask which one.
- **Never invent addresses, names, or commitments.** Use the wiki / `gmail search` to ground claims; if you can't find a real address, ask the user.
- **Replies belong on the same thread.** If the user is responding to an email, find the original via `gmail search`, extract its `messageId` and `threadId`, and pass `--thread-id` to `compose`/`send-now`.
- **Social replies get cards too.** The same "prefer a card over pasted prose"
  rule applies to Instagram/X/LinkedIn DMs and comments — run
  `augmentagent guide social` for the commands.
- **For actionable replies, prefer `compose --post`.** When the user clearly wants to act on a reply (not just preview prose), use `compose --post` so a Discord approval card appears with Approve / Revise / Skip. Pasting the draft into chat as text is the fallback — it forces the user to copy/paste into Gmail, which is the friction `--post` exists to remove.
