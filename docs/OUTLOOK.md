# Outlook

Off by default. New mail in one Outlook mailbox gets the same triage, draft and
approval card as the other channels. Nothing is written to the mailbox until you
press Approve.

1. Register an app in Azure with "Allow public client flows" on and the delegated
   Graph permissions `User.Read`, `Mail.ReadWrite`, `Mail.Send` and
   `offline_access`.
2. Set `AUGMENTAGENT_OUTLOOK_CLIENT_ID` and `AUGMENTAGENT_OUTLOOK_TENANT`, then run
   `augmentagent outlook connect --account you@example.com` and enter the code it
   shows. Signing in as another account saves nothing.
3. Set `AUGMENTAGENT_OUTLOOK_ACCOUNT` to that address on the daemon and restart it.

`augmentagent outlook status` says whether the account is connected, revoked or
missing. When Outlook stays off, the daemon logs `outlook disabled:` with the reason.

Mail that arrived before you connected is not triaged. If Microsoft expires the
saved place, polling restarts from the present and mail in the gap is skipped.
Scheduled sends are not supported on Outlook cards.
