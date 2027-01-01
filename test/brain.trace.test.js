// #3647 — which wiki pages an answer opened: the trace route behind the chat's
// own sign-in, the "Show in Brain" link and the page helpers. Synthetic data.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const vm = require("node:vm");
const express = require("express");
const ejs = require("ejs");
const Database = require("better-sqlite3");

process.env.AUGMENTAGENT_API_KEY = "synthetic-trace-key";
delete process.env.MODE;
const { initDb } = require("../dist/db");
const { ReadDb } = require("../dist/web/readDb");
const { requireAuth } = require("../dist/security");
const { createBrainRoutes, brainPageConfig } = require("../dist/web/brainPage");

const root = path.join(__dirname, "..");
const DAY = 86_400_000;
const id = (n) => `01990000-0000-7000-8000-00000000000${n}`;
const [FIRST, SECOND, EMPTY, OLD, ORPHAN, RUNNING] = [1, 2, 3, 4, 5, 6].map(id);

const dir = fs.mkdtempSync(path.join(os.tmpdir(), "brain-trace-"));
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));
function database(name, { turnColumn = true } = {}) {
  const file = path.join(dir, name);
  initDb(file);
  const w = new Database(file);
  w.exec(`CREATE TABLE web_threads(id TEXT PRIMARY KEY, title TEXT NOT NULL, title_set INTEGER NOT NULL DEFAULT 0,
      created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, changed_at INTEGER NOT NULL,
      pinned INTEGER NOT NULL DEFAULT 0, archived INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE web_turns(turn_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, status TEXT NOT NULL, error_code TEXT,
      error TEXT, created_at INTEGER NOT NULL, finished_at INTEGER, updated_at INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE wiki_touches(id INTEGER PRIMARY KEY, path TEXT NOT NULL, kind TEXT NOT NULL, actor TEXT NOT NULL,
      at_ms INTEGER NOT NULL${turnColumn ? ", turn_id TEXT" : ""});`);
  const now = Date.now();
  w.prepare("INSERT INTO web_threads(id,title,created_at,updated_at,changed_at) VALUES ('t1','Chat',?,?,?)").run(now, now, now);
  const turn = w.prepare("INSERT INTO web_turns(turn_id,thread_id,status,created_at,finished_at) VALUES (?,?,?,?,?)");
  turn.run(FIRST, "t1", "done", now - 60_000, now);
  turn.run(SECOND, "t1", "done", now - 60_000, now);
  turn.run(EMPTY, "t1", "done", now - 60_000, now);
  turn.run(OLD, "t1", "done", now - 8 * DAY, now - 8 * DAY);
  turn.run(ORPHAN, "deleted-thread", "done", now, now);
  turn.run(RUNNING, "t1", "running", now, null);
  if (turnColumn) {
    const touch = w.prepare("INSERT INTO wiki_touches(path,kind,actor,at_ms,turn_id) VALUES (?,?,?,?,?)");
    // Two answers at once: their touches interleave.
    touch.run("people/robin.md", "search_hit", "wiki_ask", now - 50, FIRST);
    touch.run("orgs/acme.md", "read", "wiki_ask", now - 45, SECOND);
    touch.run("people/robin.md", "read", "wiki_ask", now - 40, FIRST);
    touch.run("projects/harbor.md", "read", "wiki_ask", now - 30, FIRST);
    touch.run("people/robin.md", "write", "wiki_ask", now - 20, FIRST);
    touch.run("people/other.md", "read", "ingest", now - 10, null);
  }
  w.close();
  return file;
}
const dbPath = database("data.db");

async function app(t, file = dbPath) {
  const readDb = new ReadDb(file);
  const a = express();
  a.set("view engine", "ejs");
  a.set("views", path.join(root, "views"));
  a.use(requireAuth);
  a.use(createBrainRoutes({ readDb: () => readDb }));
  const server = a.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => {
    server.close();
    readDb.close();
  });
  return async (url, headers = { authorization: "Bearer synthetic-trace-key" }) => {
    const res = await fetch(`http://127.0.0.1:${server.address().port}${url}`, { headers });
    const text = await res.text();
    let json;
    try { json = JSON.parse(text); } catch { /* a page */ }
    return { status: res.status, text, json };
  };
}

test("each answer lists its own pages in order, with every way it used them", async (t) => {
  const get = await app(t);
  const first = await get(`/api/web/brain/turns/${FIRST}`);
  assert.equal(first.status, 200);
  assert.equal(first.json.state, "ok");
  assert.deepEqual(first.json.pages, [
    { path: "people/robin.md", kinds: ["search_hit", "read", "write"] },
    { path: "projects/harbor.md", kinds: ["read"] },
  ]);
  assert.deepEqual((await get(`/api/web/brain/turns/${SECOND}`)).json.pages, [{ path: "orgs/acme.md", kinds: ["read"] }]);
});

test("an answer with no pages, a running one and one past the retention are told apart", async (t) => {
  const get = await app(t);
  for (const [turn, state] of [[EMPTY, "none"], [RUNNING, "running"], [OLD, "expired"]]) {
    assert.deepEqual((await get(`/api/web/brain/turns/${turn}`)).json, { turnId: turn, state, pages: [] }, state);
  }
  // A database the daemon has not migrated yet.
  const old = await app(t, database("old.db", { turnColumn: false }));
  assert.equal((await old(`/api/web/brain/turns/${FIRST}`)).json.state, "none");
});

test("only a turn of a conversation on this dashboard can be opened, signed in", async (t) => {
  const get = await app(t);
  assert.equal((await get(`/api/web/brain/turns/${FIRST}`, {})).status, 401);
  for (const turn of [ORPHAN, id(9), "nope", "../../x", `${FIRST}'--`]) {
    const res = await get(`/api/web/brain/turns/${encodeURIComponent(turn)}`);
    assert.equal(res.status, 404, turn);
    assert.doesNotMatch(res.text, /robin|harbor/);
  }
});

test("GET /brain?turn= hands a valid turn to the page and drops anything else", async (t) => {
  const get = await app(t);
  assert.match((await get(`/brain?turn=${FIRST}`)).text, new RegExp(`data-turn="${FIRST}"`));
  for (const turn of ["", "nope", '"><img src=x>']) {
    const { text } = await get(`/brain?turn=${encodeURIComponent(turn)}`);
    assert.match(text, /data-turn=""/);
    assert.doesNotMatch(text, /<img src=x>/);
  }
  assert.match((await get("/brain")).text, /<section id="brain-trace"[^>]*hidden/);
});

test("an answer links to its pages; a notice nobody asked for does not", async () => {
  const row = (over) => ({ turnId: FIRST, owner: { text: "Who is Robin?", created_at: 1 }, answerHtml: "<p>A friend.</p>", answerAt: 2, turn: null, cancellable: false, resettable: false, reminder: null, ...over });
  const render = (rows) => ejs.renderFile(path.join(root, "views/web/log.ejs"), { thread: { id: "t1" }, rows, clockTime: () => "9:00 AM", platformLabel: String, approvalStatusLabel: String });
  assert.match(await render([row()]), new RegExp(`<a class="j-chip" href="/brain\\?turn=${FIRST}">Show in Brain</a>`));
  assert.doesNotMatch(await render([row({ owner: null })]), /Show in Brain/);
});

function helpers() {
  const context = { document: { getElementById: () => null }, console };
  context.window = context;
  vm.createContext(context);
  vm.runInContext(fs.readFileSync(path.join(root, "public/js/brain-page.js"), "utf8"), context);
  const plain = (v) => (v === undefined ? v : JSON.parse(JSON.stringify(v)));
  return Object.fromEntries(Object.entries(context.BrainPage).map(([k, fn]) => [k, (...a) => plain(fn(...a))]));
}
const words = (html) => html.replace(/<[^>]*>/g, " ").replace(/&#39;/g, "'").replace(/\s+/g, " ").trim();

test("the trace dims every other page and keeps stale rings", () => {
  const B = helpers();
  const cfg = JSON.parse(JSON.stringify(brainPageConfig()));
  const node = (nid, freshness) => ({ id: nid, title: nid, group: "people", kind: "page", degree: 0, freshness });
  const g = { nodes: [node("people/robin", "stale"), node("people/x.md", "unknown"), node("people/y.md", "fresh")], edges: [], groups: ["people"] };
  const data = B.toRenderer(g, cfg);
  const dimmed = B.dimOthers(data, ["people/robin"]);
  assert.equal(dimmed.notes[0].fade, data.notes[0].fade);
  assert.equal(dimmed.notes[0].ring, cfg.staleRing);
  assert.ok(dimmed.notes[2].fade < 0.3 && dimmed.notes[1].fade < dimmed.notes[2].fade);
  assert.deepEqual(B.dimOthers(data, []).notes, data.notes, "nothing to highlight dims nothing");
});

test("the list labels each page, flags stale ones and never claims a page shaped the answer", () => {
  const B = helpers();
  const nodes = { "people/robin.md": { id: "people/robin.md", title: "Robin <Vale>", freshness: "stale" } };
  const html = B.traceHtml({ state: "ok", pages: [
    { path: "people/robin.md", kinds: ["search_hit", "read", "write"] },
    { path: "people/gone.md", kinds: ["read"] },
  ] }, (p) => nodes[p] ?? null);
  assert.match(words(html), /Pages read for this answer/);
  assert.match(words(html), /Robin &lt;Vale&gt; search hit, read, written stale/);
  assert.match(words(html), /people\/gone read/);
  assert.match(html, /data-id="people\/robin\.md"/);
  assert.match(words(html), /doesn't prove/);
  assert.doesNotMatch(html, /<Vale>/);
  for (const [state, text] of [["none", /No wiki pages were recorded/], ["expired", /7 days/], ["running", /still answering/]]) {
    assert.match(words(B.traceHtml({ state, pages: [] }, () => null)), text, state);
  }
});
