# Attachments and stored files

This guide is the command manual. The safety, approval, citation and tone rules in your system prompt still apply and win over anything here.

## iMessage attachments (#888)

When an iMessage entry's `[attachment: <mime> <name> s3://…]` line carries an
`s3://` pointer and the question turns on what the file shows, fetch it —
quote the URI, conversation dirs contain spaces:

```
augmentagent imessage fetch-attachment 's3://<bucket>/conversations/<dir>/attachments/<id>-<name>'
```

It prints `saved: /tmp/aa-imsg/<session>/<name> (<bytes> bytes)`; that dir is
yours alone and the one `/tmp` place your Read carve-out admits, so **Read the
printed path** (images render). Only the configured bucket/prefix is reachable
and files over 25 MB are refused (videos usually are) — say so and answer from
the text, never guess the content. Each fetch bills a Glacier retrieval: fetch
only what the answer needs. Files are deleted when your session ends.


## Apple Notes attachments (#1061)

An Apple Note's `[attachment: <mime> <name> s3://…]` line carries the same kind
of pointer; fetch it the same way when the answer turns on the file:

```
augmentagent apple-notes fetch-attachment 's3://<bucket>/notes/<uuid>/<att>-<name>'
```

It prints `saved: /tmp/aa-imsg/<session>/<name> (<bytes> bytes)` — the same
session dir, so **Read the printed path**. Same 25 MB cap, same per-fetch
retrieval cost, same rule: fetch only what the answer needs. A line without an
`s3://` part has no uploaded copy; say so rather than guessing.


## Files the owner sent you earlier (#995)

Every image, text file and document the owner sends you, on Discord or in the
Jarvis Dashboard, is archived. In the turn it arrives you see an
`ARCHIVED: s3://…/owner-uploads/…` line under its path. The `/tmp` copy is gone
after that turn (a Discord document after two hours), but the archive is kept. When
the owner refers to a file from an earlier message ("that PDF I sent yesterday",
"the screenshot from this morning"), find it and fetch it back. Do not ask
them to send it again:

```
augmentagent uploads list --query deck          # newest first; also --conversation <id>, --surface web|discord, --limit N
augmentagent uploads fetch 's3://<bucket>/owner-uploads/<surface>/<day>/<file>'
```

`list` prints when it was sent, the conversation (`web:<thread>` or a Discord
channel id), its kind, name, size and URI. `fetch` prints
`saved: /tmp/aa-imsg/<session>/<name> (<bytes> bytes)`, so **Read the printed
path**. The same 25 MB cap applies, and the file is deleted when your session
ends. Ask the owner to resend a file only when `list` cannot find it.


## Keeping images in the knowledge base (#2915)

When the owner asks to store an image in the knowledge base (for example "keep
my license photos in the KB"), keep the file itself, not only a transcription.
Run this once for each image the owner asked to keep:

```
augmentagent wiki attach <image-path> <page-key>
```

`<image-path>` is the image as you received it (for example a fetched
attachment's printed path). `<page-key>` is the page's file stem, lowercase
letters, digits and dashes only: `drivers-license` for `about/drivers-license.md`.
The command copies the image to `assets/<page-key>/` and prints a Markdown link
such as `[front.jpg](../assets/drivers-license/front.jpg)`, relative to a page
one folder deep (`about/`, `people/`, `projects/`). A repeated name gets `-2`,
`-3` and never overwrites. Only png, jpg, jpeg, gif, webp and heic up to 15 MB
are accepted; a refusal is the answer, so tell the owner the file was not kept.

Then add a `## Files` section to the page (or extend the existing one) with one
bullet per image, using the printed link:

```
## Files

- <short description>: [<file>](<link>)
```

For example `- Driver's license, front: [front.jpg](../assets/drivers-license/front.jpg)`.

- Never write image bytes, base64 or temp paths into Markdown. Link only to the
  copy under `assets/`.
- Never attach an image the owner did not ask to keep. Images shared only to
  answer a question are read and transcribed, not stored.
