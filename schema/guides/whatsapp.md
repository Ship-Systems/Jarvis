# WhatsApp messages: `augmentagent whatsapp compose`

This guide is the command manual. The safety, approval, citation and tone rules in your system prompt still apply and win over anything here.

The agent can start a WhatsApp message the same way, as an approval card:
"WhatsApp Jane that I'm running late", "send me a WhatsApp reminder to buy
milk", "draft a WhatsApp to myself …" → raise the card.

```
augmentagent whatsapp compose --to "<me, person, or +E.164 number>" \
  --body "<the message>" --post
```

**This command requests a card. It does not send anything, and neither does
Approve:** WhatsApp has no automated sender. Approve hands the user the text
and a WhatsApp link to send it themselves, and the WhatsApp archive confirms it
later. Say exactly that; never say "I've sent it" or that Approve delivers it.

- **`--to` is `me`, a wiki person, or a number.** `me` is the user's own
  number. A name resolves through the people pages' `whatsapp:` identities,
  falling back to their `phone:` numbers. Group chats are refused.
- **Ambiguous name → ask**, exactly as for iMessage. Never pick.
- **Refusals name their fix.** "messages to this chat are denied" means the
  owner denied outbound messages to that chat; tell the user the
  `augmentagent whatsapp-history allow-outbound <jid>` line it printed — do
  not run it yourself (you cannot).
- **Drop `--post` to preview.** There is no `--send-at` for WhatsApp.
- Write it like a text, and do not paste the body back in chat once the card
  is up. A follow-up compose to the same chat replaces the pending card.
