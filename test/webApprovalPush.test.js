// Approval cards arrive as web push too, not only in Discord. Before this the
// service worker could show an approval push but nothing ever sent one, so a
// card drafted from the dashboard reached Discord and never the phone app.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const push = require("../dist/web/approvalPush");

const row = (over = {}) => ({
  seq: 1,
  id: "a1",
  platform: "imessage",
  subject: "iMessage: Charlotte",
  draftBody: "Yes Axel! Thank you Charlotte.",
  ...over,
});

test("a pending card becomes a notification that opens that card", () => {
  const p = push.approvalPayload(row());
  assert.equal(p.title, "Approve: iMessage: Charlotte");
  assert.equal(p.body, "Yes Axel! Thank you Charlotte.");
  assert.equal(p.url, "/?pane=approvals&action=a1");
  assert.equal(p.tag, "approval-a1");
  assert.equal(p.actionId, "a1");
});

test("email cards lead with their subject; a compose card's draft-as-subject is not repeated", () => {
  assert.equal(push.approvalPayload(row({ platform: "gmail", subject: "Re: Lease renewal" })).title, "Approve: Re: Lease renewal");
  const compose = push.approvalPayload(row({ subject: "Yes Axel! Thank you Charlotte. Still think it's so interesting" }));
  assert.equal(compose.title, "Approval pending");
  assert.equal(push.approvalPayload(row({ subject: "" })).title, "Approval pending");
});

test("the body is the plain draft without Jarvis's internal markers, kept short", () => {
  const p = push.approvalPayload(row({ draftBody: "**Hi** Dana,\nSee you Friday.\n<!--aa:assumes\n- time is ET\n-->" }));
  assert.equal(p.body, "Hi Dana, · See you Friday.");
  assert.ok(push.approvalPayload(row({ draftBody: "x".repeat(500) })).body.length <= 180);
  assert.equal(push.approvalPayload(row({ draftBody: null })).body, "Tap to review the draft.");
});

test("startApprovalPush stays off without keys, skips the backlog and pushes each new card once", async () => {
  const sent = [];
  const webpush = {
    setVapidDetails: () => {},
    sendNotification: async (s, body) => { sent.push([s.endpoint, JSON.parse(body)]); },
  };
  assert.equal(push.startApprovalPush({ env: {}, webpush }), null);

  let rows = [row({ seq: 1, id: "old" })];
  const handle = push.startApprovalPush({
    env: { VAPID_PUBLIC_KEY: "pub", VAPID_PRIVATE_KEY: "priv" },
    webpush,
    readDb: {
      approvalsMaxSeq: () => Math.max(0, ...rows.map((r) => r.seq)),
      pendingApprovalsAfter: (seq) => rows.filter((r) => r.seq > seq),
    },
    subscriptions: () => [{ endpoint: "https://push.example/phone", keys: { p256dh: "p", auth: "a" } }],
    remove: () => {},
    intervalMs: 0,
  });
  await handle.tick();
  rows.push(row({ seq: 2, id: "new" }));
  await handle.tick();
  await handle.tick();
  handle.stop();
  assert.deepEqual(sent.map(([e, p]) => [e, p.tag]), [["https://push.example/phone", "approval-new"]]);
});

test("ReadDb lists only pending cards after a cursor, with their platform", () => {
  const Database = require("better-sqlite3");
  const { ReadDb } = require("../dist/web/readDb");
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "approval-push-"));
  try {
    const dbPath = path.join(dir, "data.db");
    const w = new Database(dbPath);
    const empty = new ReadDb(dbPath);
    assert.equal(empty.approvalsMaxSeq(), 0, "no actions table yet reads as empty");
    assert.deepEqual(empty.pendingApprovalsAfter(0), []);
    empty.close();
    w.exec(`CREATE TABLE emails(messageId TEXT PRIMARY KEY, platform TEXT, kind TEXT);
      CREATE TABLE actions(id TEXT PRIMARY KEY, messageId TEXT NOT NULL, subject TEXT NOT NULL,
        draftBody TEXT, status TEXT NOT NULL);`);
    w.prepare("INSERT INTO emails VALUES (?,?,?)").run("m1", "imessage", "dm");
    const ins = w.prepare("INSERT INTO actions(id,messageId,subject,draftBody,status) VALUES (?,?,?,?,?)");
    ins.run("a1", "m1", "iMessage: Charlotte", "draft one", "pending");
    ins.run("a2", "m1", "iMessage: Charlotte", "draft two", "sent");
    ins.run("a3", "orphan", "Re: hi", "draft three", "pending");
    w.close();
    const r = new ReadDb(dbPath);
    assert.equal(r.approvalsMaxSeq(), 3);
    assert.deepEqual(r.pendingApprovalsAfter(0), [
      { seq: 1, id: "a1", platform: "imessage", subject: "iMessage: Charlotte", draftBody: "draft one" },
      { seq: 3, id: "a3", platform: null, subject: "Re: hi", draftBody: "draft three" },
    ]);
    assert.deepEqual(r.pendingApprovalsAfter(1).map((x) => x.id), ["a3"]);
    r.close();
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

test("the service worker opens the exact card from an approval push", async () => {
  const vm = require("node:vm");
  const listeners = {};
  const shown = [];
  const opened = [];
  const self = {
    addEventListener: (type, fn) => (listeners[type] = fn),
    registration: { showNotification: async (title, opts) => shown.push({ title, ...opts }) },
    clients: { claim: async () => {}, matchAll: async () => [], openWindow: async (u) => opened.push(u) },
  };
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, "..", "public", "sw.js"), "utf8"),
    { self, caches: {}, fetch: async () => ({}), URL, Promise, console });
  const fire = async (type, event) => {
    let wait;
    listeners[type]({ ...event, waitUntil: (p) => (wait = p) });
    await wait;
  };
  await fire("push", { data: { json: () => push.approvalPayload(row()) } });
  assert.equal(shown[0].title, "Approve: iMessage: Charlotte");
  await fire("notificationclick", { notification: { data: shown[0].data, close: () => {} } });
  assert.deepEqual(opened, ["/?pane=approvals&action=a1"]);
});
