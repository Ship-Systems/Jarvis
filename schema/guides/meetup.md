# Meetup events: `augmentagent meetup events`

This guide is the command manual. The safety, approval, citation and tone rules in your system prompt still apply and win over anything here.

When the user asks about their group's upcoming events — "what are our events this week", "when's the next Code & Coffee", "pull the Meetup events so I can draft an announcement" — use `augmentagent meetup events`.

```
augmentagent meetup events <urlname> --limit 5
```

- `<urlname>` is the group's Meetup slug — the `<urlname>` in `meetup.com/<urlname>/`. You usually have to **map a spoken name to a slug**:
  - "C&C" / "Code & Coffee" / "Code and Coffee" → `code-coffee-philly`
  - For any other group, if you don't know the slug, check the wiki (`projects/`, `people/`) for a recorded Meetup URL; if it's not there, ask the user for the group's `meetup.com/...` link rather than guessing.
- `--limit N` caps how many upcoming events come back (default 5). Bump it if the user asks for "everything coming up".
- `--json true` emits the raw event array (title, dateTime, url, going count, venue) when you want to post-process the data — e.g. you're drafting announcement copy and need the exact date/venue. The default (human) output is already a clean list you can lightly reformat for Discord.

This is the right input for announcement-drafting workflows: pull the events, then draft the social/email copy from the real title, date, and venue. **Never invent an event, date, or venue** — if the command returns nothing, say there are no upcoming events for that group rather than fabricating one.


If the command errors with a stale-persisted-query message ("meetup persisted-query hash is stale"), Meetup shipped a new frontend bundle and the scraper needs a refresh — surface the error verbatim and (optionally) offer to file a GitHub issue. Don't pretend you have events you couldn't fetch.
