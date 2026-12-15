// The Inbox mirrors notices as turns with ids like `notice:<uuid>`. Element
// ids built from turn ids must be valid CSS identifiers: htmx looks preserved
// elements up with querySelector("#" + id), and a ":" made every swap in the
// Inbox throw, which left the composer stuck sending.
const test = require("node:test");
const assert = require("node:assert/strict");
const path = require("node:path");
const ejs = require("ejs");
const { turnDomId } = require("../dist/web/domId");

const root = path.join(__dirname, "..");
const NOTICE = "notice:01a271c4-9920-7822-a5e5-a12377132253";
const RUNNING = "notice:01a271c4-9920-7822-a5e5-a12377132254";
const CSS_ID = /^-?[A-Za-z_][A-Za-z0-9_-]*$/;

test("turnDomId keeps a turn id usable in a CSS selector", () => {
  assert.equal(turnDomId("trace", NOTICE), "trace-notice_01a271c4-9920-7822-a5e5-a12377132253");
  assert.equal(turnDomId("live", "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c"), "live-0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c");
  assert.match(turnDomId("replay", 'a:b."c'), CSS_ID);
});

test("every element id in an Inbox log is a valid CSS identifier", async () => {
  const now = Date.now();
  const rows = [
    { turnId: NOTICE, owner: { text: "notice", created_at: now }, answerHtml: "<p>ok</p>", answerAt: now,
      turn: { turn_id: NOTICE, status: "done", error_code: null, error: null, created_at: now, finished_at: now }, cancellable: false, resettable: false },
    { turnId: RUNNING, owner: { text: "go", created_at: now }, answerHtml: null, answerAt: null,
      turn: { turn_id: RUNNING, status: "running", error_code: null, error: null, created_at: now, finished_at: null }, cancellable: true, resettable: false },
  ];
  const html = await ejs.renderFile(path.join(root, "views", "web", "log.ejs"),
    { thread: { id: "00000000-0000-7000-8000-000000000001", title: "Inbox" }, rows, clockTime: () => "9:41 AM", inPage: true });
  const ids = [...html.matchAll(/\sid="([^"]+)"/g)].map((m) => m[1]);
  assert.ok(ids.some((id) => id.startsWith("live-notice_")), "the running notice turn has its live panel");
  assert.ok(ids.some((id) => id.startsWith("replay-notice_")), "the finished notice turn has its replay slot");
  for (const id of ids) {
    assert.match(id, CSS_ID, `id ${id} breaks querySelector("#${id}")`);
  }
});

test("the trace block and the replay slot use the same CSS-safe id", async () => {
  const html = await ejs.renderFile(path.join(root, "views", "web", "trace.ejs"), { turnId: NOTICE });
  assert.match(html, new RegExp(`id="${turnDomId("trace", NOTICE)}"`));
  const src = require("node:fs").readFileSync(path.join(root, "src", "web", "replay.ts"), "utf8");
  assert.match(src, /turnDomId\("replay", turnId\)/, "the lazy replay slot replaces the log's slot by the same id");
});
