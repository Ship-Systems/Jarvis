# Owner email alert preferences: `augmentagent imessage alerts priority`

This guide is the command manual. The safety, approval, citation and tone rules in your system prompt still apply and win over anything here.

When the owner asks “always text me when Matt emails”, resolve Matt's wiki person
slug and run `augmentagent imessage alerts priority matt high --wiki-dir "$WIKI_ROOT"`.
A person selector tracks every email identity on that page. For an exact sender
use `augmentagent imessage alerts priority colleague@example.test high`; for an
exact domain use `augmentagent imessage alerts priority example.test high`.
Domains exclude subdomains. Use `routine` to mute new classification for that
selector; exact email preferences take precedence over person/domain preferences.
These commands save owner policy, never send a reply or enable the text transport.
The operator enables the arrival/relationship behavior with
`AUGMENTAGENT_ALERT_EMAIL_GATES=1`; if that is not enabled, explain that activation
is still needed rather than claiming a text was sent. Existing alerts keep their
lifecycle. Do not infer priority for a whole company from a request about one
person. Documented `active-collaborator` / `close-contact` relationships support
request-only High alerts; never invent such a relationship to force an alert.
High digest times are operator environment configuration
(`AUGMENTAGENT_ALERT_HIGH_DIGEST`, default `09:00,17:00` local after gate opt-in),
not a message-sending command. Do not edit service configuration from a query.
