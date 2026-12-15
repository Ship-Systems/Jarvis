// #3491 (spec R2) — "Drafting fetches": every web search and fetch a reply
// draft made, newest first, with the inbound message that led to it. A
// stranger's message can steer a drafting call into leaking private data
// through a fetch; this is how the owner spots one. Source: the tool-audit
// log, whose drafting rows carry `session_id = draft_research:<message id>`.

import { promises as fs } from "node:fs";
import os from "node:os";
import path from "node:path";
import { Router, type Request, type Response } from "express";

export interface DraftingFetch {
  ts: string;
  /** The inbound message the draft answered. */
  source: string;
  tool: "WebFetch" | "WebSearch";
  /** The URL fetched or the query searched, trimmed. */
  target: string;
}

const PREFIX = "draft_research:";
const MAX_TARGET = 500;
/** Read at most this much of the end of the log. */
const MAX_BYTES = 8 * 1024 * 1024;

function auditLogPath(): string {
  return (
    process.env.AUGMENTAGENT_TOOL_AUDIT_LOG?.trim() ||
    path.join(os.homedir(), ".local", "state", "augmentagent", "tool-audit.log")
  );
}

/** Parse NDJSON audit text into drafting web calls, newest first. */
export function draftingFetches(ndjson: string, limit = 200): DraftingFetch[] {
  const out: DraftingFetch[] = [];
  for (const line of ndjson.split("\n")) {
    if (!line.includes(PREFIX)) continue;
    let row: Record<string, unknown>;
    try {
      row = JSON.parse(line);
    } catch {
      continue;
    }
    const session = typeof row.session_id === "string" ? row.session_id : "";
    const tool = row.tool;
    if (!session.startsWith(PREFIX) || (tool !== "WebFetch" && tool !== "WebSearch")) continue;
    const args = (row.args && typeof row.args === "object" ? row.args : {}) as Record<string, unknown>;
    const raw = tool === "WebFetch" ? args.url : args.query;
    out.push({
      ts: typeof row.ts === "string" ? row.ts : "",
      source: session.slice(PREFIX.length),
      tool,
      target: (typeof raw === "string" ? raw : "").slice(0, MAX_TARGET),
    });
  }
  return out.reverse().slice(0, limit);
}

async function readTail(file: string): Promise<string> {
  const handle = await fs.open(file, "r");
  try {
    const { size } = await handle.stat();
    const start = Math.max(0, size - MAX_BYTES);
    const buffer = Buffer.alloc(size - start);
    await handle.read(buffer, 0, buffer.length, start);
    return buffer.toString("utf8");
  } finally {
    await handle.close();
  }
}

function escapeHtml(text: string): string {
  return text.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]!);
}

export function renderDraftingFetches(rows: DraftingFetch[]): string {
  const body = rows.length
    ? rows
        .map((r) => `<tr><td>${escapeHtml(r.ts)}</td><td>${escapeHtml(r.source)}</td><td>${r.tool}</td><td>${escapeHtml(r.target)}</td></tr>`)
        .join("")
    : `<tr><td colspan="4">No drafting fetches in the audit log.</td></tr>`;
  return (
    `<!doctype html><meta charset="utf-8"><title>Drafting fetches</title>` +
    `<h1>Drafting fetches</h1><p>Web searches and fetches made while drafting replies to inbound messages. ` +
    `A fetch carrying private data you did not put there means a message steered a draft (spec R2).</p>` +
    `<table><thead><tr><th>When</th><th>Inbound message</th><th>Tool</th><th>URL or query</th></tr></thead><tbody>${body}</tbody></table>`
  );
}

export function createDraftingFetchRoutes(): Router {
  const router = Router();
  const load = async (): Promise<DraftingFetch[]> => {
    try {
      return draftingFetches(await readTail(auditLogPath()));
    } catch {
      return [];
    }
  };
  router.get("/api/web/drafting-fetches", async (_req: Request, res: Response) => {
    res.json({ fetches: await load() });
  });
  router.get("/web/drafting-fetches", async (_req: Request, res: Response) => {
    res.type("html").send(renderDraftingFetches(await load()));
  });
  return router;
}
