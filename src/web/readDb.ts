// Read-only view of the daemon-owned web chat tables (spec D3, §5.1, §5.3).
// Node never writes these tables; every write is a daemon socket op. A missing
// web_* table reads as empty, because the dashboard may start before the
// daemon has migrated.

import { INBOX_THREAD_ID } from "./inboxPush";
import type { PendingApprovalRow } from "./approvalPush";
import Database from "better-sqlite3";
import type { OwnerAlertRow } from "./alerts.logic";
import type { TurnStatus, WebThread } from "./daemonClient";
import type { IndexRow, StrengthRow } from "./people.logic";

export const DEFAULT_MESSAGE_LIMIT = 100;
export const MAX_MESSAGE_LIMIT = 200;

export interface WebMessage {
  seq: number;
  turn_id: string;
  role: "owner" | "jarvis";
  text: string;
  created_at: number;
}

export interface WebTurn {
  turn_id: string;
  status: TurnStatus;
  error_code: string | null;
  error: string | null;
  created_at: number;
  finished_at: number | null;
}

/** A nag reminder's Acknowledge / Dismiss state on a loop post (#2817). */
export interface LoopControl {
  turn_id: string;
  resolution: "acknowledged" | "dismissed" | "expired" | null;
}

export interface ThreadLog {
  messages: WebMessage[];
  turns: WebTurn[];
}

export const DEFAULT_NOTIFICATION_LIMIT = 50;
export const MAX_NOTIFICATION_LIMIT = 100;

/** A notification button; the control it runs stays in the daemon. */
export interface WebNotificationAction {
  verb: string;
  label: string;
}

/** One row of the daemon-owned inbox (#2873). */
export interface WebNotification {
  id: number;
  kind: string;
  title: string;
  body: string;
  actions: WebNotificationAction[];
  link: string | null;
  created_at: number;
  updated_at: number;
  read_at: number | null;
  acted_verb: string | null;
  acted_summary: string | null;
  acted_at: number | null;
}

const NOTIFICATION_COLUMNS =
  "id, kind, title, body, actions, link, created_at, updated_at, read_at, acted_verb, acted_summary, acted_at";

function toNotification(row: Omit<WebNotification, "actions"> & { actions: string }): WebNotification {
  let actions: WebNotificationAction[] = [];
  try {
    const parsed = JSON.parse(row.actions);
    if (Array.isArray(parsed)) {
      actions = parsed
        .filter((a) => a && typeof a.verb === "string" && typeof a.label === "string")
        .map((a) => ({ verb: a.verb, label: a.label }));
    }
  } catch {
    // A malformed row shows without buttons.
  }
  return { ...row, actions };
}

/** A `wiki_touches` row: the agent or owner read, wrote or hit a wiki page. */
export interface WikiTouch {
  id: number;
  path: string;
  kind: "read" | "write" | "search_hit";
  actor: string;
  at_ms: number;
}

/** A wiki page an answer touched, and how. */
export interface TurnPage {
  path: string;
  kinds: WikiTouch["kind"][];
}

/** A message a wiki page cites: where it lives and when it was first seen, never its text. */
export interface CitedMessage {
  platform: string;
  threadId: string | null;
  firstSeenAt: number;
  /** The mailbox it arrived in, when known. */
  account: string | null;
}

interface ThreadRow extends Omit<WebThread, "pinned" | "archived"> {
  pinned: number;
  archived: number;
}

const THREAD_COLUMNS = "id, title, created_at, updated_at, changed_at, pinned, archived";
const TURN_COLUMNS = "turn_id, status, error_code, error, created_at, finished_at";

function toThread(row: ThreadRow): WebThread {
  return { ...row, pinned: row.pinned !== 0, archived: row.archived !== 0 };
}

function isMissingTable(err: unknown): boolean {
  return err instanceof Error && /no such table: (web_|crm_strength|message_index|wiki_touches|wiki_claim_reviews|owner_alerts|actions|emails)/.test(err.message);
}

export class ReadDb {
  private readonly db: Database.Database;

  constructor(dbPath: string) {
    this.db = new Database(dbPath, { readonly: true, fileMustExist: true });
  }

  close(): void {
    this.db.close();
  }

  /** Runs a read; a missing web_* table yields `empty`. */
  private read<T>(empty: T, fn: () => T): T {
    try {
      return fn();
    } catch (err) {
      if (isMissingTable(err)) return empty;
      throw err;
    }
  }

  /** Increments whenever another connection commits to the database file. */
  dataVersion(): number {
    return this.db.pragma("data_version", { simple: true }) as number;
  }

  listThreads(archived: boolean): WebThread[] {
    return this.read([], () =>
      (this.db
        .prepare(`SELECT ${THREAD_COLUMNS} FROM web_threads WHERE archived = ? ORDER BY pinned DESC, updated_at DESC`)
        .all(archived ? 1 : 0) as ThreadRow[]).map(toThread),
    );
  }

  getThread(id: string): WebThread | null {
    return this.read(null, () => {
      const row = this.db.prepare(`SELECT ${THREAD_COLUMNS} FROM web_threads WHERE id = ?`).get(id) as ThreadRow | undefined;
      return row ? toThread(row) : null;
    });
  }

  /**
   * The newest `limit` messages with seq < `before` (oldest first), plus every
   * turn they reference and every non-terminal turn of the thread.
   */
  threadLog(threadId: string, opts: { before?: number; limit?: number } = {}): ThreadLog {
    const limit = Math.min(opts.limit ?? DEFAULT_MESSAGE_LIMIT, MAX_MESSAGE_LIMIT);
    return this.read({ messages: [], turns: [] }, () => {
      const messages = (this.db
        .prepare(
          `SELECT seq, turn_id, role, text, created_at FROM web_chat_messages
           WHERE thread_id = ? AND seq < ? ORDER BY seq DESC LIMIT ?`,
        )
        .all(threadId, opts.before ?? Number.MAX_SAFE_INTEGER, limit) as WebMessage[]).reverse();
      const turnIds = [...new Set(messages.map((m) => m.turn_id))];
      const turns = this.db
        .prepare(
          `SELECT ${TURN_COLUMNS} FROM web_turns
           WHERE thread_id = ? AND (status IN ('queued','running') OR turn_id IN (SELECT value FROM json_each(?)))
           ORDER BY created_at, turn_id`,
        )
        .all(threadId, JSON.stringify(turnIds)) as WebTurn[];
      return { messages, turns };
    });
  }

  /** #3232: the newest message seq in the Inbox thread; 0 when it is empty. */
  inboxMaxSeq(): number {
    return this.read(0, () => {
      const row = this.db
        .prepare("SELECT COALESCE(MAX(seq), 0) AS seq FROM web_chat_messages WHERE thread_id = ?")
        .get(INBOX_THREAD_ID) as { seq: number };
      return row.seq;
    });
  }

  /** #3232: how many Jarvis notices in the Inbox thread are past `seenSeq`. */
  inboxUnread(seenSeq: number): number {
    return this.read(0, () => {
      const row = this.db
        .prepare("SELECT COUNT(*) AS n FROM web_chat_messages WHERE thread_id = ? AND role = 'jarvis' AND seq > ?")
        .get(INBOX_THREAD_ID, seenSeq) as { n: number };
      return row.n;
    });
  }

  /** #3232: Jarvis notices in the Inbox thread after `seq`, oldest first. */
  inboxNoticesAfter(seq: number, limit = 50): Array<{ seq: number; text: string }> {
    return this.read([], () =>
      this.db
        .prepare(
          `SELECT seq, text FROM web_chat_messages
           WHERE thread_id = ? AND role = 'jarvis' AND seq > ? ORDER BY seq LIMIT ?`,
        )
        .all(INBOX_THREAD_ID, seq, limit) as Array<{ seq: number; text: string }>,
    );
  }

  /** The inbox, newest update first. */
  listNotifications(opts: { limit?: number; offset?: number } = {}): WebNotification[] {
    const limit = Math.min(opts.limit ?? DEFAULT_NOTIFICATION_LIMIT, MAX_NOTIFICATION_LIMIT);
    return this.read([], () =>
      (this.db
        .prepare(
          `SELECT ${NOTIFICATION_COLUMNS} FROM web_notifications
           ORDER BY updated_at DESC, id DESC LIMIT ? OFFSET ?`,
        )
        .all(limit, opts.offset ?? 0) as Array<Omit<WebNotification, "actions"> & { actions: string }>).map(toNotification),
    );
  }

  unreadNotifications(): number {
    return this.read(0, () =>
      (this.db.prepare("SELECT COUNT(*) AS n FROM web_notifications WHERE read_at IS NULL").get() as { n: number }).n,
    );
  }

  /** Watcher query: every web_notifications row changed at or after `cursor`. */
  notificationsChangedSince(cursor: number): Array<{ id: number; changed_at: number }> {
    return this.read([], () =>
      this.db
        .prepare("SELECT id, changed_at FROM web_notifications WHERE changed_at >= ?")
        .all(cursor) as Array<{ id: number; changed_at: number }>,
    );
  }

  /** The newest actions rowid; 0 before the table exists. */
  approvalsMaxSeq(): number {
    return this.read(0, () => {
      const row = this.db.prepare("SELECT COALESCE(MAX(rowid), 0) AS seq FROM actions").get() as { seq: number };
      return row.seq;
    });
  }

  /** Cards still pending whose actions rowid is past `seq`, oldest first. */
  pendingApprovalsAfter(seq: number, limit = 50): PendingApprovalRow[] {
    return this.read([], () =>
      this.db
        .prepare(
          `SELECT a.rowid AS seq, a.id, e.platform AS platform, a.subject, a.draftBody
           FROM actions a LEFT JOIN emails e ON a.messageId = e.messageId
           WHERE a.rowid > ? AND a.status = 'pending' ORDER BY a.rowid LIMIT ?`,
        )
        .all(seq, limit) as PendingApprovalRow[],
    );
  }

  /** Reminder controls on the given loop posts; none before the daemon has migrated. */
  loopControls(turnIds: string[]): LoopControl[] {
    return this.read([], () =>
      this.db
        .prepare(
          `SELECT turn_id, resolution FROM web_loop_controls
           WHERE turn_id IN (SELECT value FROM json_each(?))`,
        )
        .all(JSON.stringify(turnIds)) as LoopControl[],
    );
  }

  /** #3233: unresolved, unexpired owner alerts; critical first, then by due time. */
  openOwnerAlerts(now: number): OwnerAlertRow[] {
    return this.read([], () =>
      this.db
        .prepare(
          `SELECT id, source_url, sender, action, reason, urgency, due_at_ms, timezone, state, snoozed_until_ms
           FROM owner_alerts WHERE state != 'resolved' AND expires_at_ms > ?
           ORDER BY urgency = 'critical' DESC, due_at_ms IS NULL, due_at_ms, created_at_ms LIMIT 50`,
        )
        .all(now) as OwnerAlertRow[],
    );
  }

  /** Watcher query: every web_turns row updated at or after `cursor`. */
  turnsUpdatedSince(cursor: number): Array<{ turn_id: string; thread_id: string; updated_at: number }> {
    return this.read([], () =>
      this.db
        .prepare("SELECT turn_id, thread_id, updated_at FROM web_turns WHERE updated_at >= ?")
        .all(cursor) as Array<{ turn_id: string; thread_id: string; updated_at: number }>,
    );
  }

  /** Watcher query: every web_threads row changed at or after `cursor`. */
  threadsChangedSince(cursor: number): Array<{ id: string; changed_at: number }> {
    return this.read([], () =>
      this.db
        .prepare("SELECT id, changed_at FROM web_threads WHERE changed_at >= ?")
        .all(cursor) as Array<{ id: string; changed_at: number }>,
    );
  }

  /** Changes whenever a deleted-source review (#3643) is queued or decided; "" without any. */
  sourceReviewStamp(): string {
    return this.read("", () => {
      const rows = this.db
        .prepare("SELECT status, COUNT(*) AS n, MAX(updated_at_ms) AS at FROM wiki_claim_reviews GROUP BY status ORDER BY status")
        .all() as Array<{ status: string; n: number; at: number }>;
      return rows.map((r) => `${r.status}=${r.n}@${r.at}`).join(",");
    });
  }

  /** Watcher query: wiki_touches rows at or after `cursor`, oldest first (#3095). */
  wikiTouchesSince(cursor: number, limit: number): WikiTouch[] {
    return this.read([], () =>
      this.db
        .prepare("SELECT id, path, kind, actor, at_ms FROM wiki_touches WHERE at_ms >= ? ORDER BY at_ms, id LIMIT ?")
        .all(cursor, limit) as WikiTouch[],
    );
  }

  /** Pages one answer touched (#3647), in order of first touch, each with how it was used. */
  turnWikiPages(turnId: string): TurnPage[] {
    let rows: Array<{ path: string; kind: WikiTouch["kind"] }>;
    try {
      rows = this.read([], () =>
        this.db.prepare("SELECT path, kind FROM wiki_touches WHERE turn_id = ? ORDER BY at_ms, id").all(turnId) as typeof rows,
      );
    } catch (err) {
      // The daemon has not added the column yet.
      if (err instanceof Error && /no such column: turn_id/.test(err.message)) return [];
      throw err;
    }
    const pages = new Map<string, TurnPage>();
    for (const { path, kind } of rows) {
      const page = pages.get(path) ?? { path, kinds: [] };
      if (!page.kinds.includes(kind)) page.kinds.push(kind);
      pages.set(path, page);
    }
    return [...pages.values()];
  }

  /** The stored message a wiki page cites by id, or null when it is gone (#3646). */
  citedMessage(messageId: string): CitedMessage | null {
    return this.read(null, () => {
      const row = this.db
        .prepare(
          `SELECT e.platform, e.threadId, e.firstSeenAt,
                  (SELECT a.email FROM gmail_accounts a WHERE a.entityId = e.accountEntityId LIMIT 1) AS account
           FROM emails e WHERE e.messageId = ?`,
        )
        .get(messageId) as CitedMessage | undefined;
      return row ?? null;
    });
  }

  /** One turn, or null (#activity). */
  /** The stored Jarvis answer for a turn, or null (attachment downloads re-read it). */
  answerText(turnId: string): string | null {
    return this.read(null, () => {
      const row = this.db
        .prepare(`SELECT text FROM web_chat_messages WHERE turn_id = ? AND role = 'jarvis'`)
        .get(turnId) as { text: string } | undefined;
      return row?.text ?? null;
    });
  }

  getTurn(turnId: string): (WebTurn & { thread_id: string }) | null {
    return this.read(null, () => {
      const row = this.db
        .prepare(`SELECT thread_id, ${TURN_COLUMNS} FROM web_turns WHERE turn_id = ?`)
        .get(turnId) as (WebTurn & { thread_id: string }) | undefined;
      return row ?? null;
    });
  }

  /** When the native runner claimed this turn, after any queue wait. */
  nativeTurnStartedAt(threadId: string, turnId: string): number | null {
    try {
      const row = this.db.prepare(
        `SELECT created_at_ms FROM surface_native_turns
         WHERE platform = 'web' AND account_id = 'owner'
           AND conversation_id = ? AND thread_id = '' AND turn_id = ?`,
      ).get(threadId, `web:${turnId}`) as { created_at_ms: number } | undefined;
      return row?.created_at_ms ?? null;
    } catch (err) {
      if (err instanceof Error && err.message === "no such table: surface_native_turns") return null;
      throw err;
    }
  }

  /**
   * The native session a web thread is bound to (`surface_conversations`,
   * platform `web`, account `owner`), or null when unbound or the table is
   * missing. Used to tail the provider's transcript for live activity.
   */
  nativeSession(threadId: string): { provider: string; session_id: string; cwd: string } | null {
    try {
      const row = this.db
        .prepare(
          `SELECT provider, native_session_id AS session_id, cwd FROM surface_conversations
           WHERE platform = 'web' AND account_id = 'owner' AND conversation_id = ?
           ORDER BY created_at_ms DESC LIMIT 1`,
        )
        .get(threadId) as { provider: string; session_id: string; cwd: string } | undefined;
      return row ?? null;
    } catch {
      return null;
    }
  }

  /** Relationship strength by person key, the page's file name (#3667). */
  crmStrength(): Map<string, StrengthRow> {
    return this.read(new Map(), () => {
      const rows = this.db
        .prepare(
          `SELECT person_key AS personKey, score, msgs_365d AS msgs365d, dm, email, group_msgs AS groupMsgs,
                  shared_groups AS sharedGroups, days_since_their_last AS daysSinceTheirLast, responsiveness,
                  unanswered_days AS unansweredDays, channels, computed_ms AS computedMs
           FROM crm_strength`,
        )
        .all() as Array<Omit<StrengthRow, "channels"> & { personKey: string; channels: string }>;
      return new Map(rows.map(({ personKey, channels, ...r }) => [personKey, { ...r, channels: channels.split(",").filter(Boolean) }]));
    });
  }

  /**
   * People view (#2797): message_index counts per (platform, kind, handle,
   * direction, Monday-based week) since `sinceMs`. DMs key on the counterpart;
   * group/channel rows count only messages the other person sent. Counts only,
   * never bodies. A missing table (daemon not migrated) reads as empty.
   */
  messageIndexWeekly(sinceMs: number): IndexRow[] {
    return this.read([], () =>
      this.db
        .prepare(
          `SELECT platform, conv_kind,
                  CASE WHEN conv_kind = 'dm' THEN counterpart_handle ELSE sender_handle END AS handle,
                  from_me, (ts_ms - 345600000) / 604800000 AS wk, count(*) AS n, max(ts_ms) AS last_ms
           FROM message_index
           WHERE ts_ms >= ?
             AND ((conv_kind = 'dm' AND coalesce(counterpart_handle, '') <> '')
                  OR (conv_kind <> 'dm' AND from_me = 0 AND sender_handle <> ''))
           GROUP BY platform, conv_kind, handle, from_me, wk`,
        )
        .all(sinceMs) as IndexRow[],
    );
  }
}
