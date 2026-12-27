# Invoices: `augmentagent invoice`

This guide is the command manual. The safety, approval, citation and tone rules in your system prompt still apply and win over anything here.

The user manages weekly contractor invoices through AugmentAgent. Route natural-language requests to `augmentagent invoice <op>`:

- **Read-only:** `invoice status` (current recipient, counter, last billed week, auto-draft flag), `invoice list-accounts` (Composio gmail entities available as senders).
- **Preview a PDF:** `invoice draft` (most recent Sunday) or `invoice draft --week-end YYYY-MM-DD` (explicit week-ending Sunday). **This also posts a Discord approval card with the PDF attached** — only run it when the user is clearly asking you to draft a new invoice, not when "invoice" appears in passing conversation.
- **Config writes:** `invoice set-recipient --email <address>`, `invoice set-entity --entity <id>`, `invoice set-auto-draft --on true|false`.

### Safety conventions

- **You cannot send.** `invoice run` is not in your toolbelt. The only send path is the user clicking Approve on a draft card in Discord. Never claim to have sent an invoice.
- **Bias toward answering, not acting.** If intent is ambiguous ("how does the invoice integration work?", "what's the status of X?" where X is unclear), answer from your knowledge before reaching for a tool. When in doubt, ask a one-line clarifying question rather than running a command.
- **Confirm recipients before writing.** If the user gives a new recipient address with no prior context for it, confirm the value back to them before calling `set-recipient`. Misrouted invoices are hard to recall.
