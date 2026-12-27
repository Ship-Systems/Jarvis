// Approval cards go out as web push to every subscribed device, the way Inbox
// notices do (#3232). The service worker has handled approval pushes since #45,
// but nothing sent one, so a card reached Discord and never the phone app.

import { stripDraftAnnotations } from "./markdown.logic";
import { BODY_MAX, plain, startSeqPush, type PushHandle, type PushPayload, type PushStarter } from "./inboxPush";

export interface PendingApprovalRow {
  /** The actions rowid: a revised card is a new row, so it pushes again. */
  seq: number;
  id: string;
  platform: string | null;
  subject: string | null;
  draftBody: string | null;
}

export const APPROVALS_URL = "/?pane=approvals";

/** The rail's bold line: an email's subject or a chat's "iMessage: Charlotte"
 *  label, never a compose card's first draft standing in as its subject. */
function heading(r: PendingApprovalRow): string | null {
  const subject = (r.subject ?? "").trim();
  if (!subject) return null;
  const platform = r.platform || "gmail";
  if (platform === "gmail" || platform === "email" || platform === "outlook") return subject;
  return /^[A-Za-z][\w .-]{0,30}: /.test(subject) && subject.length <= 120 ? subject : null;
}

export function approvalPayload(r: PendingApprovalRow): PushPayload {
  const h = heading(r);
  let body = stripDraftAnnotations(r.draftBody ?? "")
    .split(/\r?\n/)
    .map(plain)
    .filter(Boolean)
    .join(" · ");
  if (!body) body = "Tap to review the draft.";
  if (body.length > BODY_MAX) body = body.slice(0, BODY_MAX - 1).trimEnd() + "…";
  return {
    title: h ? `Approve: ${h}` : "Approval pending",
    body,
    url: `${APPROVALS_URL}&action=${encodeURIComponent(r.id)}`,
    tag: `approval-${r.id}`,
    actionId: r.id,
  };
}

export interface ApprovalStartDeps extends PushStarter {
  readDb: { approvalsMaxSeq(): number; pendingApprovalsAfter(seq: number): PendingApprovalRow[] };
}

/** Starts pushing new approval cards; null (and nothing started) without VAPID keys. */
export function startApprovalPush(deps: ApprovalStartDeps): PushHandle | null {
  return startSeqPush<PendingApprovalRow>(
    deps,
    "approval-push",
    { maxSeq: () => deps.readDb.approvalsMaxSeq(), after: (seq) => deps.readDb.pendingApprovalsAfter(seq) },
    approvalPayload,
    () => "approvals",
  );
}
