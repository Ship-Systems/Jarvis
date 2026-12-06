// #2824 — who an approval card's draft goes to. Composed drafts carry their
// recipients in the #473 envelope (toEmails/ccEmails/bccEmails) and fromEmail
// is the owner's sending account; reply drafts go to fromEmail, the person
// being replied to, unless the recipientEmail override (#36) is set.

export interface CardRecipientFields {
  fromEmail: string;
  recipientEmail?: string | null;
  toEmails?: string | null;
  ccEmails?: string | null;
  bccEmails?: string | null;
}

const present = (v: string | null | undefined): string => (v ?? "").trim();

/** A sender or recipient as people read it: a SocialAPI address
 * ("juliemauskop <socialapi:instagram:1174…>") shows just its handle. */
export function displayAddress(s: string): string {
  return s.replace(/\s*<socialapi:[^>]*>/g, "").trim() || s;
}

/** "To … · Cc … · Bcc …", with empty parts left out. */
export function cardRecipients(a: CardRecipientFields): string {
  const to = present(a.toEmails) || present(a.recipientEmail) || a.fromEmail;
  const parts = [`To ${displayAddress(to)}`];
  if (present(a.ccEmails)) parts.push(`Cc ${displayAddress(present(a.ccEmails))}`);
  if (present(a.bccEmails)) parts.push(`Bcc ${displayAddress(present(a.bccEmails))}`);
  return parts.join(" · ");
}
