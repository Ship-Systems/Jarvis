// #3668 — the relationship signal list lives at /people/signals. The old
// address, /relationships, is the owner's bookmark for the stats page and used
// to shadow the list. Runs the real dashboard router; all data is synthetic.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const Database = require("better-sqlite3");

process.env.AUGMENTAGENT_API_KEY = "synthetic-signals-key";
process.env.MODE = "local";
const root = path.join(__dirname, "..");
const dir = fs.mkdtempSync(path.join(os.tmpdir(), "signals-"));
process.env.AUGMENTAGENT_WIKI_DIR = path.join(dir, "wiki");
fs.mkdirSync(path.join(dir, "wiki", "people"), { recursive: true });
process.env.AUGMENTAGENT_DB = path.join(dir, "data.db");

require("../dist/db").initDb(process.env.AUGMENTAGENT_DB);
const router = require("../dist/dashboard").default;

let server;
let raw;
test.before(async () => {
  const app = express();
  app.use(express.json());
  app.use(express.urlencoded({ extended: true }));
  app.set("view engine", "ejs");
  app.set("views", path.join(root, "views"));
  app.use(router);
  server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  // The first read creates the proactive tables.
  assert.equal((await call("GET", "/relationships/nobody")).status, 200);
  raw = new Database(process.env.AUGMENTAGENT_DB);
});
test.after(() => {
  raw?.close();
  server?.closeAllConnections();
  server?.close();
  fs.rmSync(dir, { recursive: true, force: true });
});

async function call(method, url, form) {
  const res = await fetch(`http://127.0.0.1:${server.address().port}${url}`, {
    method,
    redirect: "manual",
    headers: {
      authorization: "Bearer synthetic-signals-key",
      ...(form ? { "content-type": "application/x-www-form-urlencoded" } : {}),
    },
    body: form ? new URLSearchParams(form).toString() : undefined,
  });
  return { status: res.status, location: res.headers.get("location"), text: await res.text() };
}

const addSignal = (id) =>
  raw.prepare(
    `INSERT INTO proactive_signals(id, kind, person_slug, urgency, headline, detail, status, dedup_key, created_at_ms)
     VALUES (?, 'stale_contact', 'robin-vale', 'normal', ?, 'No contact in 45 days.', 'pending', ?, ?)`,
  ).run(id, `Reach out to Robin (${id})`, `stale_contact:${id}`, Date.now());

test("signals page lists a pending signal with its actions", async () => {
  addSignal("sig-list");
  const page = await call("GET", "/people/signals");
  assert.equal(page.status, 200);
  assert.match(page.text, /Reach out to Robin \(sig-list\)/);
  assert.match(page.text, /href="\/relationships\/robin-vale"/);
  for (const action of ["draft", "snooze", "dismiss"]) {
    assert.ok(page.text.includes(`action="/relationships/sig-list/${action}"`), action);
  }
  assert.match(page.text, /<a href="\/people\/signals"[^>]*aria-current="page"[^>]*>Signals<\/a>/, "active tab");
});

test("the Signals tab is on the other people pages", async () => {
  assert.match((await call("GET", "/people/stats")).text, /<a href="\/people\/signals"[^>]*>Signals<\/a>/);
});

test("list actions return to the signals page", async () => {
  addSignal("sig-snooze");
  addSignal("sig-dismiss");
  for (const [url, form] of [
    ["/relationships/sig-snooze/snooze", { days: "7" }],
    ["/relationships/sig-dismiss/dismiss", {}],
    ["/relationships/rule/stale_contact/mute", {}],
  ]) {
    const res = await call("POST", url, form);
    assert.equal(res.status, 302, url);
    assert.equal(res.location, "/people/signals", url);
  }
  const page = (await call("GET", "/people/signals")).text;
  assert.ok(!page.includes("(sig-snooze)") && !page.includes("(sig-dismiss)"));
  assert.match(page, /rule:stale_contact/);
  assert.equal((await call("POST", "/relationships/rule/stale_contact/unmute", {})).location, "/people/signals");
});

test("unmuting a person returns to the page the button was on", async () => {
  const unmute = "/relationships/person/robin-vale/unmute";
  await call("POST", "/relationships/person/robin-vale/mute", {});
  const list = (await call("GET", "/people/signals")).text;
  const form = new RegExp(`action="${unmute}"[\\s\\S]*?</form>`);
  assert.match(form.exec(list)[0], /name="from" value="signals"/);
  assert.doesNotMatch(form.exec((await call("GET", "/relationships/robin-vale")).text)[0], /name="from"/);
  assert.equal((await call("POST", unmute, { from: "signals" })).location, "/people/signals");
  assert.equal((await call("POST", unmute, {})).location, "/relationships/robin-vale");
  // Never an open redirect.
  assert.equal((await call("POST", unmute, { from: "https://example.com" })).location, "/relationships/robin-vale");
});

test("relationships bookmark still opens stats", async () => {
  const res = await call("GET", "/relationships");
  assert.equal(res.status, 302);
  assert.equal(res.location, "/people/stats");
});

test("no view links to the list through /relationships", () => {
  const files = fs
    .readdirSync(path.join(root, "views"), { recursive: true })
    .filter((f) => f.endsWith(".ejs"))
    .map((f) => path.join("views", f));
  files.push("src/dashboard.ts", "src/web/fragments.ts", "schema/digest-prompt.md", "crates/augmentagent-proactive/src/rules/weekly_review.rs");
  // `/relationships` with nothing after it is the list's old address.
  const bad = files.filter((f) => /\/relationships(?![/\w])/.test(fs.readFileSync(path.join(root, f), "utf8")));
  assert.deepEqual(bad, []);
});
