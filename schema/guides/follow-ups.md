# Follow-up reminders: `augmentagent follow-up`

This guide is the command manual. The safety, approval, citation and tone rules in your system prompt still apply and win over anything here.

A follow-up reminds the owner to chase someone, unless that person replies first. Use it for "remind me about Sam in 3 days if he doesn't reply". Use `loop` for any other schedule. It never writes to the person.

The commands run only in the owner's own conversation. When they are refused elsewhere, say so; don't look for another way.

```
augmentagent follow-up add "<person>" --in 3d [--note "<text>"]
augmentagent follow-up add "<person>" --on YYYY-MM-DD [--note "<text>"]
augmentagent follow-up list
augmentagent follow-up cancel <id>
```

- `<person>` is a name or page slug from the CRM, as `/crm who` takes it. If it matches several people, nothing is saved and the matches are listed: ask the owner which one, never pick. If it matches nobody, say so.
- `--in` takes days or weeks (`3d`, `2w`); `--on` takes a date. Give exactly one. Both mean 09:00 in the owner's time zone, at most a year away. A date that has passed is refused.
- `--note` is shown with the reminder (at most 200 characters), for example what the owner is waiting for.
- `add` prints the resolved name, the due time and the id. Tell the owner the name and time, so a wrong match is noticed at once. When it says replies can't be detected, pass that on: the reminder will come even if the person has answered.
- `list` shows open follow-ups, soonest first, with their ids. Run it before cancelling from a description such as "the one about Sam".
- `cancel` closes an open follow-up; one that is already closed is reported as an error.
