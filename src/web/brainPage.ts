// The Brain view (#3097, epic #3100): GET /brain renders the page; the browser
// loads the graph from /api/web/brain/graph (#3095) and follows wiki_touch /
// wiki_changed on /api/web/events. Mount behind requireAuth.

import { Router } from "express";
import { EDGE_STYLES, EXTRA_COLORS, NO_DATE_COLOR, RECENCY_BANDS, REVIEW_RING, SECTION_COLORS, STALE_RING, UNKNOWN_FADE } from "./brain.logic";
import { OWNER_ONLY_TAGS } from "./people.logic";
import type { ReadDb, TurnPage } from "./readDb";
import { TURN_ID_RE, webReadDb } from "./routes";

const MAX_FOCUS_CHARS = 300;

/** What public/js/brain-page.js needs to map the graph JSON as toBrainData() does. */
export function brainPageConfig() {
  return {
    sectionColors: SECTION_COLORS,
    extraColors: EXTRA_COLORS,
    edgeStyles: EDGE_STYLES,
    staleRing: STALE_RING,
    reviewRing: REVIEW_RING,
    unknownFade: UNKNOWN_FADE,
    ownerOnlyTags: OWNER_ONLY_TAGS,
    recency: RECENCY_BANDS,
    noDateColor: NO_DATE_COLOR,
  };
}

/** The daemon keeps wiki touches this long (WIKI_TOUCH_RETENTION_MS). */
const TOUCH_RETENTION_MS = 7 * 24 * 60 * 60 * 1000;

export interface TurnTrace {
  turnId: string;
  /** `none`: nothing recorded. `expired`: too old to know. */
  state: "ok" | "none" | "running" | "expired";
  pages: TurnPage[];
}

/** Null unless the turn belongs to a conversation this dashboard still shows. */
export function turnTrace(db: ReadDb, turnId: string, now = Date.now()): TurnTrace | null {
  if (!TURN_ID_RE.test(turnId)) return null;
  const turn = db.getTurn(turnId);
  if (!turn || !db.getThread(turn.thread_id)) return null;
  const pages = db.turnWikiPages(turnId);
  const running = turn.status === "queued" || turn.status === "running";
  const state = pages.length ? "ok" : running ? "running" : now - turn.created_at > TOUCH_RETENTION_MS ? "expired" : "none";
  return { turnId, state, pages };
}

export function createBrainRoutes(opts: { readDb?: () => ReadDb } = {}): Router {
  const db = opts.readDb ?? webReadDb;
  const router = Router();
  // #3647 — the pages one answer opened. Paths only, never page or message text.
  router.get("/api/web/brain/turns/:id", (req, res) => {
    const trace = turnTrace(db(), String(req.params.id));
    if (trace) res.json(trace);
    else res.status(404).json({ code: "turn_not_found", error: "That answer no longer exists." });
  });
  router.get("/brain", (req, res) => {
    const focus = typeof req.query.focus === "string" ? req.query.focus.slice(0, MAX_FOCUS_CHARS) : "";
    const turn = typeof req.query.turn === "string" && TURN_ID_RE.test(req.query.turn) ? req.query.turn : "";
    res.render("web/brain", { focus, turn, config: JSON.stringify(brainPageConfig()), kbUrl: res.locals.kbUrl ?? "" });
  });
  return router;
}
