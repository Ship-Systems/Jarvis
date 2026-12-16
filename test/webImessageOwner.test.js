// #3238 — the owner's iMessage control surface in the app: the link's state
// (the delivery health Discord gets as a notice) plus Turn off and Discard,
// which run the surface's own store transitions through imessage.control.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const Database = require("better-sqlite3");
const { initDb } = require("../dist/db");
const { ReadDb } = require("../dist/web/readDb");
const { createFragmentRoutes } = require("../dist/web/fragments");
const { imessageHeading, imessageProblems } = require("../dist/web/imessage.logic");

const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const dir = fs.mkdtempSync(path.join(tmpRoot, "iow-"));
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));

const NOW = Date.now();
// The owner-surface tables the daemon migrates (augmentagent-store).
const OWNER_DDL = `
  CREATE TABLE imessage_owner_binding (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1), revision INTEGER NOT NULL,
    chat_guid TEXT NOT NULL, owner_handle TEXT NOT NULL, self_chat INTEGER NOT NULL,
    enabled INTEGER NOT NULL, cursor INTEGER NOT NULL, activated_at_ms INTEGER NOT NULL);
  CREATE TABLE imessage_owner_events (
    revision INTEGER NOT NULL, guid TEXT NOT NULL, kind TEXT NOT NULL,
    rowid_native INTEGER NOT NULL, payload TEXT, state TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
    is_control INTEGER NOT NULL DEFAULT -1, conversation_id TEXT,
    PRIMARY KEY(revision,guid,kind));
  CREATE TABLE imessage_owner_health (
    revision INTEGER PRIMARY KEY, capture_at_ms INTEGER, capture_error TEXT,
    mirror_at_ms INTEGER, mirror_error TEXT, dispatch_error TEXT);
  CREATE TABLE imessage_outbox (id INTEGER PRIMARY KEY, status TEXT NOT NULL);
  CREATE TABLE imessage_owner_deliveries (
    revision INTEGER NOT NULL, origin_key TEXT NOT NULL, part INTEGER NOT NULL,
    outbox_id INTEGER NOT NULL, PRIMARY KEY(revision,origin_key,part));`;

/** `enabled` plus the health row and the held inputs the panel has to show. */
function fixture(name, link = {}) {
  const dbPath = path.join(dir, `${name}.db`);
  initDb(dbPath);
  if (link.bare) return dbPath;
  const w = new Database(dbPath);
  w.exec(OWNER_DDL);
  w.prepare("INSERT INTO imessage_owner_binding VALUES (1,?,?,?,?,?,?,?)").run(
    7, "iMessage;-;owner@example.invalid", "owner@example.invalid", 0, link.enabled ?? 1, 0, NOW - 86_400_000,
  );
  w.prepare("INSERT INTO imessage_owner_health VALUES (?,?,?,?,?,?)").run(
    7, link.capture_at_ms ?? NOW - 1_000, link.capture_error ?? null, NOW, null, link.dispatch_error ?? null,
  );
  const ins = w.prepare(
    "INSERT INTO imessage_owner_events (revision,guid,kind,rowid_native,state,created_at_ms,updated_at_ms) VALUES (?,?,?,?,?,?,?)",
  );
  ins.run(7, "held-1", "text", 11, "uncertain", NOW, NOW);
  ins.run(7, "held-2", "text", 12, "quarantined", NOW, NOW);
  ins.run(7, "done-1", "text", 13, "completed", NOW, NOW);
  ins.run(6, "old-1", "text", 14, "uncertain", NOW, NOW);
  if (link.failed) {
    w.prepare("INSERT INTO imessage_outbox VALUES (1,'failed')").run();
    w.prepare("INSERT INTO imessage_owner_deliveries VALUES (7,'result:7:held-1',1,1)").run();
  }
  w.close();
  return dbPath;
}

async function fakeDaemon(t, reply) {
  const sockDir = fs.mkdtempSync(path.join(tmpRoot, "iod-"));
  const socketPath = path.join(sockDir, "web.sock");
  const requests = [];
  const server = net.createServer((conn) => {
    let buf = "";
    conn.on("data", (chunk) => {
      buf += chunk;
      const nl = buf.indexOf("\n");
      if (nl < 0) return;
      const req = JSON.parse(buf.slice(0, nl));
      requests.push(req);
      conn.end(JSON.stringify(reply(req)) + "\n");
    });
  });
  await new Promise((r) => server.listen(socketPath, r));
  fs.chmodSync(socketPath, 0o600);
  process.env.AUGMENTAGENT_WEB_SOCKET = socketPath;
  t.after(() => {
    delete process.env.AUGMENTAGENT_WEB_SOCKET;
    server.close();
    fs.rmSync(sockDir, { recursive: true, force: true });
  });
  return requests;
}

async function startApp(t, dbPath) {
  const readDb = new ReadDb(dbPath);
  const app = express();
  app.use(express.urlencoded({ extended: true }));
  app.set("view engine", "ejs");
  app.set("views", path.join(__dirname, "..", "views"));
  app.use(createFragmentRoutes({ readDb: () => readDb }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => { server.close(); readDb.close(); });
  const base = `http://127.0.0.1:${server.address().port}`;
  return async (method, url, form) => {
    const res = await fetch(base + url, {
      method,
      headers: form ? { "content-type": "application/x-www-form-urlencoded" } : {},
      body: form ? new URLSearchParams(form).toString() : undefined,
    });
    return { status: res.status, headers: res.headers, html: await res.text() };
  };
}

const LINK = {
  revision: 7,
  owner_handle: "owner@example.invalid",
  enabled: 1,
  capture_at_ms: NOW - 1_000,
  capture_error: null,
  mirror_error: null,
  dispatch_error: null,
  failed_deliveries: 0,
  inputs: [],
};

test("the status line names the same delivery trouble the Discord notice does", () => {
  assert.equal(imessageHeading(LINK, NOW), "✅ On — iMessage controls are live");
  assert.equal(imessageHeading({ ...LINK, enabled: 0 }, NOW), "⏸️ Off — iMessage controls are disabled");
  assert.equal(
    imessageHeading({ ...LINK, capture_at_ms: NOW - 120_000 }, NOW),
    "⚠️ Waiting for the Mac — no capture in the last minute",
  );
  assert.equal(imessageHeading({ ...LINK, capture_at_ms: null }, NOW), "⚠️ Waiting for the Mac — no capture in the last minute");
  assert.equal(imessageHeading({ ...LINK, dispatch_error: "database is locked" }, NOW), "⚠️ iMessage delivery needs attention");
  assert.deepEqual(imessageProblems({ ...LINK, dispatch_error: "database is locked" }), ["Dispatch: database is locked"]);
  assert.deepEqual(imessageProblems({ ...LINK, failed_deliveries: 1 }), [
    "1 delivery is unconfirmed or failed. Uncertain deliveries are never resent automatically.",
  ]);
  assert.match(imessageProblems({ ...LINK, failed_deliveries: 2 })[0], /^2 deliveries are/);
});

test("the rail shows the link, its held inputs and the two controls", async (t) => {
  const call = await startApp(t, fixture("render", { failed: true, capture_error: "Mac sender offline" }));
  for (const url of ["/", "/web/imessage"]) {
    const { status, html } = await call("GET", url);
    assert.equal(status, 200);
    assert.ok(html.includes('data-imessage-revision="7"'), `panel on ${url}`);
    assert.match(html, /⚠️ iMessage delivery needs attention/);
    assert.match(html, /Mac capture: Mac sender offline/);
    assert.match(html, /1 delivery is unconfirmed or failed/);
    assert.match(html, /owner@example\.invalid/);
    assert.match(html, /value="disable"/);
    assert.ok(html.includes('data-imessage-input="held-1"'), "an uncertain input offers Discard");
    assert.ok(html.includes('data-imessage-input="held-2"'), "a quarantined input offers Discard");
    assert.ok(!html.includes('data-imessage-input="done-1"'), "settled inputs are gone");
    assert.ok(!html.includes('data-imessage-input="old-1"'), "an earlier binding's inputs are gone");
  }
});

test("a disabled link cannot be turned off again", async (t) => {
  const call = await startApp(t, fixture("off", { enabled: 0 }));
  const { html } = await call("GET", "/web/imessage");
  assert.match(html, /⏸️ Off — iMessage controls are disabled/);
  assert.match(html, /value="disable"[^>]*disabled/);
});

test("a database before the daemon enrolled a link renders nothing and no error", async (t) => {
  const call = await startApp(t, fixture("bare", { bare: true }));
  const { status, html } = await call("GET", "/web/imessage");
  assert.equal(status, 200);
  assert.match(html, /^<div id="imessage"/);
  assert.ok(!html.includes("data-imessage-revision"));
});

test("each control calls imessage.control and re-renders the panel with its message", async (t) => {
  const requests = await fakeDaemon(t, (req) => ({
    ok: true,
    verb: req.verb,
    enabled: req.verb !== "disable",
    message: "Retired 1 input(s). Outbound deliveries are unchanged.",
  }));
  const call = await startApp(t, fixture("control"));
  const discarded = await call("POST", "/web/imessage", { verb: "discard", guid: "held-1" });
  assert.equal(discarded.status, 200);
  assert.match(discarded.html, /^<div id="imessage"/);
  assert.match(discarded.html, /Retired 1 input/);
  assert.deepEqual(requests[0], { v: 1, op: "imessage.control", verb: "discard", guid: "held-1" });

  await call("POST", "/web/imessage", { verb: "disable" });
  assert.deepEqual(requests[1], { v: 1, op: "imessage.control", verb: "disable" });

  const noGuid = await call("POST", "/web/imessage", { verb: "discard" });
  assert.equal(noGuid.status, 400);
  assert.equal(noGuid.headers.get("x-jarvis-error"), "bad_request");
  const bad = await call("POST", "/web/imessage", { verb: "bind" });
  assert.equal(bad.status, 400);
  assert.equal(requests.length, 2, "an unnamed control never reaches the daemon");
});

test("a link the daemon no longer has reports so", async (t) => {
  await fakeDaemon(t, () => ({ ok: false, code: "imessage_not_enrolled", error: "not enrolled" }));
  const call = await startApp(t, fixture("missing"));
  const res = await call("POST", "/web/imessage", { verb: "disable" });
  assert.equal(res.status, 404);
  assert.match(res.html, /No iMessage conversation is linked/);
});
