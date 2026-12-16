// #3238 — the owner's iMessage control surface in the app. The heading mirrors
// the delivery-health notice Discord gets
// (crates/augmentagent-approval-discord/src/imessage_owner.rs::health_description);
// the controls are the surface's own
// (crates/augmentagent-approval-discord/src/imessage_owner.rs::surface_control).

/** An owner input the dispatcher left held: it needs a Discard decision. */
export interface ImessageInputRow {
  guid: string;
  kind: string;
  state: "quarantined" | "uncertain";
  rowid: number;
}

export interface ImessageLinkRow {
  revision: number;
  owner_handle: string;
  enabled: number;
  capture_at_ms: number | null;
  capture_error: string | null;
  mirror_error: string | null;
  dispatch_error: string | null;
  failed_deliveries: number;
  inputs: ImessageInputRow[];
}

/** How recently the Mac must have reported capture (store: `capture_fresh`). */
export const CAPTURE_FRESH_MS = 60_000;

/** Every reason the link needs attention, owner-readable, newest concern first. */
export function imessageProblems(link: ImessageLinkRow): string[] {
  const problems: string[] = [];
  if (link.capture_error) problems.push(`Mac capture: ${link.capture_error}`);
  if (link.mirror_error) problems.push(`Mirror: ${link.mirror_error}`);
  if (link.dispatch_error) problems.push(`Dispatch: ${link.dispatch_error}`);
  if (link.failed_deliveries > 0) {
    const n = link.failed_deliveries;
    problems.push(
      `${n} ${n === 1 ? "delivery is" : "deliveries are"} unconfirmed or failed. Uncertain deliveries are never resent automatically.`,
    );
  }
  return problems;
}

/** The link's status line: off, needs attention, waiting on the Mac, or live. */
export function imessageHeading(link: ImessageLinkRow, now: number): string {
  if (!link.enabled) return "⏸️ Off — iMessage controls are disabled";
  if (imessageProblems(link).length) return "⚠️ iMessage delivery needs attention";
  if (link.capture_at_ms === null || now - link.capture_at_ms >= CAPTURE_FRESH_MS) {
    return "⚠️ Waiting for the Mac — no capture in the last minute";
  }
  return "✅ On — iMessage controls are live";
}
