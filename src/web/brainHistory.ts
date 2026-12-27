// A Brain page's history and sources (#3646). Loaded only when the owner opens
// a section, and never part of the graph payload. Mount behind requireAuth.
//
//   GET /web/brain/page/history?id=people/x.md             versions, newest first
//   GET /web/brain/page/diff?id=people/x.md&version=<sha>  word diff of one version
//   GET /web/brain/page/sources?id=people/x.md             messages the page cites
//
// History is the wiki's own git log. A wiki that is not the root of a git repo
// has none: a folder inside another repository would show that project's log.

import { execFile } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { Router, type Request, type Response } from "express";
import { platformLabel } from "./fragments";
import { escapeHtml } from "./markdown.logic";
import { defaultWikiDir } from "./people";
import { OWNER_ONLY_TAGS, parseFrontmatter } from "./people.logic";
import type { CitedMessage, ReadDb } from "./readDb";
import { webReadDb } from "./routes";

const MAX_VERSIONS = 30;
const MAX_SOURCES = 100;
const MAX_DIFF_CHARS = 60_000;
const MAX_GIT_BYTES = 8 * 1024 * 1024;
const GIT_TIMEOUT_MS = 10_000;
const SHA_RE = /^[0-9a-f]{40,64}$/;
const SEGMENT_RE = /^[A-Za-z0-9_][\w.-]*$/;

export interface BrainHistoryOptions {
  wikiDir?: () => string;
  readDb?: () => ReadDb;
}

interface Version {
  sha: string;
  atMs: number;
  subject: string;
  /** The page's path in this version, and in the one before it (null = added here). */
  path: string;
  before: string | null;
}

interface WikiPage {
  root: string;
  id: string;
}

/** Wiki paths and shas reach git as arguments, never through a shell. */
function git(root: string, args: string[]): Promise<string> {
  return new Promise((resolve, reject) => {
    execFile(
      "git",
      ["--literal-pathspecs", "-C", root, ...args],
      { timeout: GIT_TIMEOUT_MS, maxBuffer: MAX_GIT_BYTES, env: { ...process.env, GIT_OPTIONAL_LOCKS: "0" } },
      (err, stdout) => (err ? reject(err) : resolve(stdout)),
    );
  });
}

/** The page `id` names, or null unless it is a regular `.md` file inside the wiki. */
async function resolvePage(wikiDir: string, id: unknown): Promise<WikiPage | null> {
  if (typeof id !== "string" || id.length > 512 || !id.endsWith(".md")) return null;
  if (!id.split("/").every((s) => SEGMENT_RE.test(s))) return null;
  try {
    const root = await fs.promises.realpath(wikiDir);
    const file = path.join(root, id);
    // A symlink anywhere on the way resolves to a different path.
    if ((await fs.promises.realpath(file)) !== file || !(await fs.promises.stat(file)).isFile()) return null;
    return { root, id };
  } catch {
    return null;
  }
}

/** The page's versions, newest first, following renames; null when the wiki has no git log of its own. */
async function versions(page: WikiPage): Promise<Version[] | null> {
  const top = await git(page.root, ["rev-parse", "--show-toplevel"]).then((s) => s.replace(/\n$/, ""), () => "");
  if (!top || (await fs.promises.realpath(top).catch(() => "")) !== page.root) return null;
  const out = await git(page.root, [
    "log", "--follow", "--no-merges", "--name-status", "-z", `--max-count=${MAX_VERSIONS + 1}`, "--format=%x01%H%x02%ct%x02%s", "--", page.id,
  ]).catch(() => ""); // no commits yet
  const list: Version[] = [];
  for (const entry of out.split("\x01").slice(1)) {
    const [head, ...files] = entry.split("\0").map((s) => s.replace(/^\n/, ""));
    const [sha, seconds, subject] = head.split("\x02");
    const [status, first, second] = files.filter(Boolean);
    if (!SHA_RE.test(sha) || !status || !first || status === "D") continue;
    const renamed = second !== undefined;
    list.push({ sha, atMs: Number(seconds) * 1000, subject: subject ?? "", path: renamed ? second : first, before: status === "A" ? null : first });
  }
  return list;
}

type Piece = { kind: "same" | "ins" | "del" | "gap"; text: string };

/** Reads `git diff --word-diff=porcelain`: one run per line, `~` for a line break. */
export function parseWordDiff(out: string): Piece[] {
  const pieces: Piece[] = [];
  let inHunk = false;
  for (const line of out.split("\n")) {
    if (line.startsWith("@@")) {
      if (inHunk) pieces.push({ kind: "gap", text: "" });
      inHunk = true;
    } else if (!inHunk || line === "" || line[0] === "\\") {
      continue;
    } else if (line === "~") {
      pieces.push({ kind: "same", text: "\n" });
    } else {
      pieces.push({ kind: line[0] === "+" ? "ins" : line[0] === "-" ? "del" : "same", text: line.slice(1) });
    }
  }
  return pieces;
}

async function wordDiff(page: WikiPage, v: Version): Promise<Piece[]> {
  if (v.before === null) return [{ kind: "ins", text: await git(page.root, ["show", "--no-textconv", `${v.sha}:${v.path}`]) }];
  return parseWordDiff(await git(page.root, [
    "diff", "--no-ext-diff", "--no-textconv", "--no-color", "--word-diff=porcelain", "--unified=2", `${v.sha}^:${v.before}`, `${v.sha}:${v.path}`,
  ]));
}

// ---------------------------------------------------------------------------
// HTML
// ---------------------------------------------------------------------------

const OWNER_ONLY_RE = new RegExp(`\\b(?:${OWNER_ONLY_TAGS.join("|")})\\b`, "gi");
/** Escaped text with owner-only tags as a dot, as the rest of the dashboard shows them. */
const safe = (s: string) => escapeHtml(s.replace(OWNER_ONLY_RE, "●"));
const note = (s: string) => `<p class="brain-note">${escapeHtml(s)}</p>`;
const day = (ms: number) => new Date(ms).toLocaleDateString("en-US", { month: "short", day: "numeric", year: "numeric", timeZone: "UTC" });

function historyHtml(list: Version[] | null): string {
  if (!list) return note("History isn't available: this wiki is not a git repository.");
  if (!list.length) return note("No saved versions yet.");
  const rows = list.slice(0, MAX_VERSIONS).map((v) => {
    const renamed = v.before !== null && v.before !== v.path ? ` <span class="brain-note">renamed from ${safe(v.before)}</span>` : "";
    return `<li><details data-version="${v.sha}"><summary><time datetime="${new Date(v.atMs).toISOString()}">${day(v.atMs)}</time> ${safe(v.subject)}${renamed}</summary><div class="brain-diff" data-body></div></details></li>`;
  });
  return `<ol class="brain-list">${rows.join("")}</ol>${list.length > MAX_VERSIONS ? note("Older versions aren't shown.") : ""}`;
}

function diffHtml(pieces: Piece[]): string {
  if (!pieces.some((p) => p.kind === "ins" || p.kind === "del")) return note("No text changed.");
  let left = MAX_DIFF_CHARS;
  let html = "";
  for (const p of pieces) {
    if (left <= 0) break;
    const text = safe(p.text.slice(0, left));
    left -= p.text.length;
    html += p.kind === "gap" ? '<span class="brain-gap">⋯</span>\n' : p.kind === "same" ? text : `<${p.kind}>${text}</${p.kind}>`;
  }
  return `<pre>${html}</pre>${left < 0 ? note("This change is large, so it is shortened here.") : ""}`;
}

/** Every message id a page cites: the `sources:` list plus inline `m: <id>` cites
 *  (as `cited_ids` in crates/augmentagent-wiki/src/freshness.rs). */
export function citedIds(raw: string): string[] {
  const fm = parseFrontmatter(raw);
  const ids = new Set<string>();
  const sources = fm?.data.sources;
  for (const s of Array.isArray(sources) ? sources : []) {
    const id = s && typeof s === "object" ? (s as Record<string, unknown>)["x-jarvis-message-id"] : s;
    if (typeof id === "string" || typeof id === "number") ids.add(String(id));
  }
  for (const m of (fm?.body ?? raw).matchAll(/(?<![A-Za-z0-9])m:[ \t]*([A-Za-z0-9._-]{6,})/g)) ids.add(m[1]);
  return [...ids];
}

function messageLink(m: CitedMessage): string {
  if (m.platform !== "gmail" || !m.threadId || !m.account) return "";
  return `https://mail.google.com/mail/u/?authuser=${encodeURIComponent(m.account)}#all/${encodeURIComponent(m.threadId)}`;
}

function sourcesHtml(ids: string[], find: (id: string) => CitedMessage | null): string {
  if (!ids.length) return note("This page cites no messages.");
  const rows = ids.slice(0, MAX_SOURCES).map((id) => {
    const code = `<code>${safe(id)}</code>`;
    // Bank records are cited like messages but are kept elsewhere.
    if (id.startsWith("plaid/")) return `<li>Bank record ${code}</li>`;
    const m = find(id);
    if (!m) return `<li class="is-gone">Message no longer stored ${code}</li>`;
    const label = `${escapeHtml(platformLabel(m.platform))} · ${day(m.firstSeenAt)}`;
    const href = messageLink(m);
    return `<li>${href ? `<a href="${escapeHtml(href)}" rel="noopener noreferrer" target="_blank">${label}</a>` : label} ${code}</li>`;
  });
  return `<ul class="brain-list">${rows.join("")}</ul>${ids.length > MAX_SOURCES ? note(`${ids.length - MAX_SOURCES} more aren't shown.`) : ""}`;
}

export function createBrainHistoryRoutes(opts: BrainHistoryOptions = {}): Router {
  const wikiDir = opts.wikiDir ?? defaultWikiDir;
  const db = opts.readDb ?? webReadDb;
  const router = Router();

  const fragment = (render: (page: WikiPage, req: Request) => Promise<string | null>) =>
    async (req: Request, res: Response) => {
      res.set("Cache-Control", "private, no-store");
      try {
        const page = await resolvePage(wikiDir(), req.query.id);
        const html = page && (await render(page, req));
        if (html) res.type("html").send(html);
        else res.status(404).type("html").send(note("Not found."));
      } catch (err) {
        console.error(`[brain] ${req.path} failed:`, (err as Error).name);
        res.status(500).type("html").send(note("Could not load this."));
      }
    };

  router.get("/web/brain/page/history", fragment(async (page) => historyHtml(await versions(page))));
  // Only a version from this page's own log is readable, so a sha can't reach another page.
  router.get("/web/brain/page/diff", fragment(async (page, req) => {
    const v = (await versions(page))?.slice(0, MAX_VERSIONS).find((x) => x.sha === req.query.version);
    return v ? diffHtml(await wordDiff(page, v)) : null;
  }));
  router.get("/web/brain/page/sources", fragment(async (page) => sourcesHtml(citedIds(await fs.promises.readFile(path.join(page.root, page.id), "utf8")), (id) => db().citedMessage(id))));
  return router;
}
