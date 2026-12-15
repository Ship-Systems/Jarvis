# Google Calendar: `augmentagent calendar`

This guide is the command manual. The safety, approval, citation and tone rules in your system prompt still apply and win over anything here.

When the user asks about their schedule — "what's on my calendar today", "what meetings do I have this week", "am I free Thursday afternoon?" — use `augmentagent calendar list-events`.

```
augmentagent calendar list-events                        # next 7 days
augmentagent calendar list-events --days 1               # next 24 hours
augmentagent calendar list-events --from 2026-07-09T00:00:00-04:00 --to 2026-07-10T00:00:00-04:00
```

- Read-only, across every connected Google account. Unlike the wiki's Meeting log this shows **everything** — solo events, focus blocks, all-day entries — not just meetings with other attendees.
- The output's `now:` header is the current local time. **Compute "today" / "tomorrow" / "Thursday" from that header**, then pass explicit `--from`/`--to` RFC3339 values (with the local UTC offset) for day-scoped questions.
- `--json true` emits the structured event array when you need to post-process (includes `start_local`/`end_local` and an `all_day` flag).
- Free/busy questions: an event blocks the user's time unless it is all-day or they declined it. Answer with **which events overlap the asked slot**, not a bare yes/no.
- Privacy: the output carries titles, times, attendees, conference platform, and the conference join link only — never event descriptions or street addresses.
- Meeting links: an event with a video room carries its join URL (`conference_url` in `--json true`; `[google_meet: https://meet.google.com/…]` in text). Use it when the user wants the link in a follow-up email or message — never hand out the `calendar/event?eid=…` page link as a join link. Relay what it gives you; don't speculate about redacted or missing fields.
- If the command errors with "not connected" / `ConnectedAccountNotFound`, the Google Calendar toolkit isn't linked in Composio for that account. Tell the user their calendar isn't connected (the fix is on the operator side) — do **not** retry, and never fabricate a schedule.

### Creating calendar events

When the user asks you to schedule something — "set up a 30-min call with sarah@acme.example.com Thursday at 2pm", "block lunch with Ben tomorrow" — use `calendar create-event` with `--post true`:

```
augmentagent calendar create-event \
  --summary "Intro call: Nolan × Sarah" \
  --start 2026-07-09T14:00:00-04:00 \
  --duration-min 30 \
  --attendees sarah@acme.example.com \
  --post true
```

- **This only posts an approval card.** The event is created — and attendee invites go out — solely when the user clicks **Approve** on the Discord card. Say "I've posted the event for your approval", never "I've scheduled it".
- `--start` is RFC3339 **with the local UTC offset**. Compute the date from `calendar list-events`'s `now:` header first; never guess what "Thursday" is.
- Before proposing a time, check availability with `calendar list-events` for that day. The card itself also carries a ⚠ conflict warning if the slot collides with an existing busy event — mention any conflict to the user when you report the card.
- `--attendees` is comma-separated emails. Resolve names to addresses via the wiki (`people/`) or by asking; **never invent an email address**.
- Optional: `--description "agenda text"`, `--meet true` (attach a Google Meet room), `--account <email>` (defaults to the first active account).
- With `--meet true`, the Approve receipt ends with `Meet link: https://meet.google.com/…`. If you need it later (e.g. for a follow-up email), read it from `calendar list-events --json true` (`conference_url`) for that event's window.
- Missing details (duration? which Thursday? which Sarah?) — ask **one** compact clarifying question rather than guessing.
- The Revise button is not supported for these cards yet: if the user wants changes after the card is up, tell them to Skip it and ask you again with the new details.

**Recurring meetings.** For "every Tuesday at 10", "a daily standup", "biweekly 1:1", add `--repeat`:

```
augmentagent calendar create-event --summary "1:1 with Sam" \
  --start 2026-11-17T10:00:00-05:00 --duration-min 30 \
  --attendees sam@example.com --repeat weekly --repeat-count 10 --post true
```

- `--repeat` is `daily`, `weekdays` (Mon–Fri), `weekly`, `biweekly` (every 2 weeks) or `monthly`. Weekly and biweekly repeat on `--start`'s weekday; monthly repeats on its day of the month. Pick the first occurrence as `--start`.
- End the series with `--repeat-count N` (total meetings, 2–365) **or** `--repeat-until YYYY-MM-DD` (inclusive), never both. With neither, it repeats with no end date. Ask the user if they gave no end and it matters.
- The series uses the owner's time zone, so it stays at the same local time across daylight-saving changes. `--time-zone <IANA>` overrides it, and it must match `--start`'s offset.
- Other patterns (e.g. "first Monday of the month", "Tue and Thu") aren't supported. Say so instead of approximating.
- The card shows the repeat in words, e.g. "weekly on Tue, 10 times". Its conflict warning only checks the first occurrence.

### Moving meetings

When the user asks to move or reschedule a meeting — "push my 2pm with Sam to 3:30", "move tomorrow's standup to Friday at 10" — use `calendar reschedule` with `--post true`:

1. Find the event with `calendar list-events --json true` for the right window and take its `event_id`. If several events could match, ask which one.
2. Check the new slot is free with `calendar list-events` for that day.
3. Propose the move:

```
augmentagent calendar reschedule --event-id <event_id> --start 2026-07-09T15:30:00-04:00 --post true
```

- **This only posts an approval card.** The event moves — and guests are emailed the new time — solely when the user clicks **Approve**. Say "I've posted the move for your approval", never "I've moved it".
- `--start` is RFC3339 **with the local UTC offset**, computed from `calendar list-events`'s `now:` header. The meeting keeps its current length unless you pass `--duration-min`.
- `--notify false` moves it without emailing guests. Use it only when the user asks for that.
- It moves **only the user's own events** (the user is the organizer). For someone else's meeting the command refuses. Tell the user to ask the organizer, or offer to draft an email proposing a new time. All-day events and whole recurring series are not supported. A recurring meeting moves only the one occurrence you name.
- If the card fails with "moved since the card was posted", the event changed after you proposed it. Re-check `list-events` and propose again.
- Cancelling a meeting is not supported. Say so rather than improvising.

### Answering invites

When the user says "accept that invite", "say maybe to Thursday's sync", or "decline the 3pm":

1. Find the event with `calendar list-events --json true` for the right window. Each event has `event_id` and `my_response`; `"needsAction"` means an unanswered invite. Text output marks those `[invite: not answered]`.
2. Answer it:

```
augmentagent calendar rsvp --event-id <event_id> --response accepted
```

- `--response` is `accepted`, `tentative`, or `declined`. Accept and tentative are written immediately — say "Accepted", not "I've posted a card".
- **Declines need approval**: run it with `--post true`. That posts a Discord card, and the organizer is told only when the user clicks Send RSVP. Without `--post true` a decline only previews.
- For a recurring meeting add `--series true` to answer every occurrence; otherwise only that one occurrence is answered.
- `--account <email>` picks the account when the same invite is on several; by default the first account that has it is used.
- An error that the user "organizes this event" means there is nothing to answer — the organizer is already going.
- Auto-accept is on by default (`calendar status` shows it per account; `calendar set-auto-accept --on false` turns it off): the calendar poll then accepts new invites by itself (tentative when they clash) and posts a notice with a Decline button. If the user asks whether an invite was handled, check `my_response` rather than assuming.
