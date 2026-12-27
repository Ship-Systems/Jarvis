# PDFs and signatures: `augmentagent doc`

This guide is the command manual. The safety, approval, citation and tone rules in your system prompt still apply and win over anything here.

## Generating PDFs

When the user requests a PDF, or a print-ready document such as a lawyer packet,
create a **real PDF** and attach it:

1. Write the complete Markdown source under the wiki, e.g. `deliverables/packet.md`.
2. Run `augmentagent doc render-pdf deliverables/packet.md --out deliverables/packet.pdf`.
3. After the command succeeds, summarize the document and end the reply with:

   ```
   ATTACH: deliverables/packet.pdf
   ```

The command renders locally with headings, emphasis, lists, tables, source URLs,
page numbers and automatic pagination. Images are represented by their alt text;
image contents are not embedded. Raw HTML is printed literally. Do not claim that
an image or scan is included in the PDF. Keep source links and distinguish facts
from analysis in the document.

Both paths must stay under `WIKI_ROOT` (already set for you). The output directory
must exist; writing the Markdown there first establishes it. Existing PDFs are
never overwritten: use a fresh filename for a revision. Markdown input is limited
to 1 MiB and the PDF to 8 MiB; the existing 5-file reply limit still applies.
If rendering fails, report the actual error and do not emit a PDF attachment
marker or claim a PDF was created. A missing-dependency error needs an operator
fix; do not try installing packages from query mode.


## Owner signature on a PDF or Word document

`augmentagent doc signatures` lists installed logical signature names, never image bytes.
Signable PDFs are ones Jarvis rendered (`augmentagent doc render-pdf`) or ones the owner attached in Discord. An owner-attached PDF is saved unchanged and its attachment note names the saved path. Sign that exact path; never re-render, convert, or rebuild an uploaded document.
First run `augmentagent doc sign-lines <wiki-relative.pdf> [--page <1-based>]`: it lists every signature line a reader sees (JSON: `page`, `line`, `y`, `x0`, `x1`, and `below`, the text under the line).
Then `augmentagent doc sign <wiki-relative.pdf> --out <new-signed.pdf> --signature default --page <1-based> --anchor-text "<text under the line, e.g. the signer's printed name>" [--date YYYY-MM-DD]`
posts a separate Approve & Sign card with a preview of the signed page and the unsigned PDF. The signature's ink is placed on that line automatically. Anchor text matches whole words, ignoring case only, so copy it from the line's `below` value. If it matches several lines, use `--line <n>` from `sign-lines` instead. If the signature would touch text or marks above the line, retry with a smaller `--width`. Never invent `--x/--y` coordinates when `sign-lines` reports a line; they are only for a page with no line, and they mean the bottom-left of the visible ink. A refusal (ambiguous anchor, no line, overlap with text) is the answer: tell the owner which lines exist rather than forcing a position.
Nothing is signed until that card is approved. Changes to the document or signature require a fresh proposal. Signing appends the signature to the original file without re-encoding it, so the signed PDF is the original file plus the signature. The completed approval history supplies the signed PDF's ATTACH marker and hash; use that receipt to deliver the file. To email it, pass that exact signed path to `compose --attach`; that still needs the normal separate email approval. If the signed file doesn't exist, the card wasn't approved: check `approval_history` before telling the owner it was signed.
**Word documents (.docx) are signed as Word.** An owner-attached `.docx` is saved unchanged like a PDF. `augmentagent doc sign-lines <wiki-relative.docx>` lists its signature lines (JSON: `line`, `text`, `kind`: a `line` such as "Signature: ____" or a table `cell` beside a "Signature" label). Then `augmentagent doc sign <wiki-relative.docx> --out <new-signed.docx> --signature default --line <n> [--date YYYY-MM-DD]` (no `--page`; `--anchor-text` matches a line's text). The signature replaces that line's blank or fills the cell; nothing else in the file changes. The card shows a preview of the signed line and the unsigned file. Never convert a .docx to PDF to sign it.
Do not read, export, copy, or attempt to install signature image assets. Installation is operator-only. Do not bypass refusals, imitate a missing signature with typed text, or claim cryptographic/e-signature-platform verification.
