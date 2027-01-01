// #3234 — "Show conversation" on an app approval card, like the Discord card's
// button: the thread the draft answers, read through the daemon's
// conversation.read op, one page at a time.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const { initDb, getDb } = require("../dist/db");
const { ReadDb } = require("../dist/web/readDb");
const { createFragmentRoutes } = require("../dist/web/fragments");

const tmpRoot = os.platform() === "darwin" ? "/tmp" : os.tmpdir();
const dir = fs.mkdtempSync(path.join(tmpRoot, "wc-"));
const dbPath = path.join(dir, "data.db");
initDb(dbPath);
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));
{
  const db = getDb();
  const now = Date.now();
  db.prepare("INSERT INTO emails(messageId,fromEmail,subject,firstSeenAt,platform,kind) VALUES (?,?,?,?,?,?)")
    .run("m1", "Riley <riley@example.com>", "Renewal terms", now, "gmail", "dm");
  db.prepare(`INSERT INTO actions(id,messageId,fromEmail,recipientEmail,subject,draftBody,status,createdAt,updatedAt)
     VALUES (?,?,?,?,?,?,?,?,?)`)
    .run("a-1", "m1", "Riley <riley@example.com>", "riley@vendor.example", "Re: Renewal terms", "Sounds good.", "pending", now, now);
  db.exec("ALTER TABLE actions ADD COLUMN scheduledAtMs INTEGER");
}

async function fakeDaemon(t, reply) {
  const sockDir = fs.mkdtempSync(path.join(tmpRoot, "wcd-"));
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

async function startApp(t) {
  const readDb = new ReadDb(dbPath);
  const app = express();
  app.set("view engine", "ejs");
  app.set("views", path.join(__dirname, "..", "views"));
  app.use(createFragmentRoutes({ readDb: () => readDb }));
  const server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => { server.close(); readDb.close(); });
  const base = `http://127.0.0.1:${server.address().port}`;
  return async (url) => {
    const res = await fetch(base + url);
    return { status: res.status, headers: res.headers, html: await res.text() };
  };
}

const view = (over = {}) => ({
  action_id: "a-1", status: "pending", platform: "gmail", counterpart: "Riley <riley@example.com>",
  subject: "Renewal terms", compose: false,
  messages: [
    { message_id: "x1", sender: "Riley <riley@example.com>", body: "Can you do <b>10%</b> off?", timestamp_ms: Date.UTC(2030, 0, 7, 14, 0), from_me: false, is_trigger: false },
    { message_id: "x2", sender: "me", body: "Let me check.", timestamp_ms: Date.UTC(2030, 0, 7, 15, 0), from_me: true, is_trigger: false },
    { message_id: "x3", sender: "Riley <riley@example.com>", body: "Any update?", timestamp_ms: Date.UTC(2030, 0, 8, 9, 0), from_me: false, is_trigger: true },
  ],
  has_more: true, next_before: 1234, partial: false, reason: null, source: "live",
  open_link: "https://mail.google.com/mail/?authuser=a%40example.com#all/t1", draft_body: "Sounds good.", original_body: null,
  ...over,
});

test("each approval card offers Show conversation, loaded on first open and kept across refreshes", async (t) => {
  const get = await startApp(t);
  const { html } = await get("/web/approvals");
  const start = html.indexOf('data-action-id="a-1"');
  const card = html.slice(start, html.indexOf("</form>", start) + 300);
  assert.match(card, /<details class="j-conv" id="conv-a-1" hx-preserve/);
  assert.match(card, /<summary>Show conversation<\/summary>/);
  assert.match(card, /hx-get="\/web\/approvals\/a-1\/conversation"/);
  assert.match(card, /hx-trigger="toggle from:closest details once"/);
  // The card's form targets the whole rail, and hx-target is inherited: without
  // its own, opening a conversation replaced every card with it.
  assert.match(card, /<div class="j-conv-log"[^>]*hx-target="this"/);
});

test("the conversation renders oldest first with the trigger marked, escaped, with its source link", async (t) => {
  const requests = await fakeDaemon(t, () => ({ ok: true, conversation: view() }));
  const get = await startApp(t);
  const { status, html } = await get("/web/approvals/a-1/conversation");
  assert.equal(status, 200);
  assert.deepEqual(requests[0], { v: 1, op: "conversation.read", action_id: "a-1" });
  const order = ["Can you do", "Let me check.", "Any update?"].map((s) => html.indexOf(s));
  assert.ok(order.every((i, n) => i >= 0 && (n === 0 || i > order[n - 1])), "oldest first");
  assert.ok(!html.includes("<b>10%</b>"), "bodies are escaped");
  assert.match(html, /class="j-conv-msg is-me"[^]*Let me check\./);
  assert.match(html, /class="j-conv-msg is-trigger"[^]*Any update\?/);
  assert.match(html, /href="https:\/\/mail\.google\.com\/mail\/\?authuser=a%40example\.com#all\/t1"/);
  assert.match(html, /hx-get="\/web\/approvals\/a-1\/conversation\?before=1234"/, "load earlier");
});

test("Load earlier passes the cursor and returns only that page", async (t) => {
  const requests = await fakeDaemon(t, () => ({ ok: true, conversation: view({ has_more: false, next_before: null }) }));
  const get = await startApp(t);
  const { html } = await get("/web/approvals/a-1/conversation?before=1234");
  assert.deepEqual(requests[0], { v: 1, op: "conversation.read", action_id: "a-1", before: 1234 });
  assert.ok(!html.includes("?before="), "no more pages");
  assert.ok(!html.includes("j-conv-head"), "a later page has no header");
});

test("a partial or empty conversation says why", async (t) => {
  await fakeDaemon(t, () => ({ ok: true, conversation: view({ messages: [], has_more: false, partial: true, reason: "Gmail is unreachable", source: "stored", open_link: "javascript:x" }) }));
  const get = await startApp(t);
  const { html } = await get("/web/approvals/a-1/conversation");
  assert.match(html, /Gmail is unreachable/);
  assert.match(html, /No messages/);
  assert.ok(!html.includes("javascript:"), "unsafe links are dropped");
});

test("a bad cursor never reaches the daemon; a missing action says so", async (t) => {
  const requests = await fakeDaemon(t, () => ({ ok: false, code: "action_not_found", error: "no such action" }));
  const get = await startApp(t);
  const bad = await get("/web/approvals/a-1/conversation?before=abc");
  assert.equal(bad.status, 400);
  assert.equal(requests.length, 0);
  const gone = await get("/web/approvals/nope/conversation");
  assert.equal(gone.status, 404);
  assert.match(gone.html, /That action no longer exists/);
});

test("an Instagram conversation names the network and shows handles, not internal ids", async (t) => {
  await fakeDaemon(t, () => ({ ok: true, conversation: view({
    platform: "socialapi", counterpart: "juliemauskop <socialapi:instagram:1174961678327487>", subject: "[Instagram DM from juliemauskop]",
    messages: [{ message_id: "i1", sender: "juliemauskop <socialapi:instagram:1174961678327487>", body: "Back in SF", timestamp_ms: Date.UTC(2030, 0, 7, 14, 0), from_me: false, is_trigger: true }],
    open_link: null,
  }) }));
  const get = await startApp(t);
  const { html } = await get("/web/approvals/a-1/conversation");
  assert.ok(!html.includes("socialapi:"), html);
  assert.match(html, /juliemauskop/);
});

// --- #3107: scheduled cards, and a link that opens one card ---

function schedule(t, id = "a-2") {
  const db = getDb();
  const now = Date.now();
  db.prepare(`INSERT INTO actions(id,messageId,fromEmail,recipientEmail,subject,draftBody,status,createdAt,updatedAt,scheduledAtMs)
     VALUES (?,?,?,?,?,?,?,?,?,?)`)
    .run(id, "m1", "Riley <riley@example.com>", "riley@vendor.example", "Re: Later", "Talk Friday.", "scheduled", now, now, now + 3_600_000);
  t.after(() => db.prepare("DELETE FROM actions WHERE id = ?").run(id));
}

test("scheduled cards offer Show conversation too", async (t) => {
  schedule(t);
  const get = await startApp(t);
  const { html } = await get("/web/approvals");
  const start = html.indexOf('data-action-id="a-2"');
  assert.ok(start > 0, "scheduled card is listed");
  const card = html.slice(start, html.indexOf("</form>", start));
  assert.match(card, /<details class="j-conv" id="conv-a-2" hx-preserve/);
  assert.match(card, /hx-get="\/web\/approvals\/a-2\/conversation"/);
});

test("a link to one card hands it to the page; an unknown view is ignored", async (t) => {
  schedule(t);
  const get = await startApp(t);
  for (const id of ["a-1", "a-2"]) {
    const { html } = await get(`/?pane=approvals&action=${id}&view=conversation`);
    assert.match(html, new RegExp(`<body [^>]*data-pane="approvals"[^>]*data-open-action="${id}"[^>]*data-open-view="conversation"`), id);
    assert.doesNotMatch(html, /Already handled/);
  }
  assert.match((await get("/?pane=approvals&action=a-1&view=x")).html, /data-open-action="a-1" data-open-view=""/);
  assert.match((await get("/?action=a-1")).html, /data-pane="approvals"/, "the action alone picks the pane");
  assert.doesNotMatch((await get("/?pane=approvals")).html, /data-open-action/);
});

test("a resolved or unknown id says Already handled", async (t) => {
  const db = getDb();
  schedule(t, "a-sent");
  db.prepare("UPDATE actions SET status = 'sent', scheduledAtMs = NULL WHERE id = 'a-sent'").run();
  const get = await startApp(t);
  for (const id of ["a-sent", "nope", '"><img src=x>']) {
    const { html } = await get(`/?pane=approvals&action=${encodeURIComponent(id)}&view=conversation`);
    const box = html.slice(html.indexOf('id="approval-outcomes"'), html.indexOf('id="approvals"'));
    assert.match(box, /Already handled/, id);
    assert.doesNotMatch(html, /data-open-action|<img src=x>/, id);
  }
});

test("the page opens the linked card, with its conversation only when asked, once", () => {
  const { loadWebJs, makeElement } = require("./helpers/webDom");
  for (const [view, open] of [["conversation", true], ["", false]]) {
    const convo = makeElement("conv-a-1", { tagName: "DETAILS" });
    const card = makeElement("card");
    let scrolled = 0;
    card.scrollIntoView = () => scrolled++;
    card.querySelector = (sel) => (sel === "details.j-conv" ? convo : null);
    const replaced = [];
    const page = loadWebJs({
      setup: ({ body }) => { body.dataset.pane = "approvals"; body.dataset.openAction = "a-1"; body.dataset.openView = view; },
      query: { '.j-card[data-action-id="a-1"]': card },
      window: { CSS: { escape: (s) => s }, history: { replaceState: (_s, _t, url) => replaced.push(url) } },
    });
    assert.equal(scrolled, 1, "shown at once");
    assert.equal(convo.open, false, "the event stream refreshes the rail right after load");
    page.fire("htmx:afterSettle", { elt: { id: "threads" }, target: { id: "threads" } });
    assert.equal(convo.open, false);
    // The rail's first refresh, or a timer when the stream never opens.
    if (view) page.fire("htmx:afterSettle", { elt: { id: "approvals" }, target: { id: "approvals" } });
    else page.timers.filter((x) => x.ms === 2000).forEach((x) => x.fn());
    assert.equal(scrolled, 2);
    page.timers.filter((x) => x.ms === 2000).forEach((x) => x.fn());
    page.fire("htmx:afterSettle", { elt: { id: "approvals" }, target: { id: "approvals" } });
    assert.equal(scrolled, 2, "only once");
    assert.equal(convo.open, open, `view=${view}`);
    assert.ok(card.classList.contains("is-focus"));
    // A reload after the card is handled must not come back to it.
    assert.deepEqual(replaced, ["/?pane=approvals"]);
  }
});
