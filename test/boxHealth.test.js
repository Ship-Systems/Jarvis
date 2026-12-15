const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { readBoxHealth, statusPath } = require("../dist/boxHealth");

function write(dir, body) {
  const file = path.join(dir, "resource-status.json");
  fs.writeFileSync(file, typeof body === "string" ? body : JSON.stringify(body));
  return file;
}

const NOW = Date.parse("2026-12-14T01:00:00Z");
const status = (ageSeconds, extra = {}) => ({
  schema: 1,
  generated_at: new Date(NOW - ageSeconds * 1000).toISOString(),
  stale_after_s: 900,
  level: "warn",
  volumes: [{ mount: "/mnt/build", mounted: true, free_bytes: 16 * 2 ** 30, total_bytes: 123 * 2 ** 30, governs_level: true, level: "warn" }],
  autoship_intake_paused: false,
  ...extra,
});

test("a fresh status file is shown as is", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "box-"));
  const h = readBoxHealth(write(dir, status(60)), NOW);
  assert.equal(h.state, "fresh");
  assert.equal(h.status.level, "warn");
  assert.equal(h.ageSeconds, 60);
});

test("past its own stale_after_s the file is stale, but its last reading is kept", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "box-"));
  const h = readBoxHealth(write(dir, status(901)), NOW);
  assert.equal(h.state, "stale");
  assert.equal(h.status.level, "warn", "the last level stays visible under the banner");
  const longer = readBoxHealth(write(dir, status(1200, { stale_after_s: 3600 })), NOW);
  assert.equal(longer.state, "fresh", "the file decides its own staleness");
});

test("missing and malformed files are reported, never thrown", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "box-"));
  assert.equal(readBoxHealth(path.join(dir, "nope.json"), NOW).state, "missing");
  assert.equal(readBoxHealth(write(dir, "{not json"), NOW).state, "malformed");
  assert.equal(readBoxHealth(write(dir, { schema: 1 }), NOW).state, "malformed", "no generated_at");
  assert.equal(readBoxHealth(write(dir, { ...status(60), schema: 2 }), NOW).state, "malformed", "unknown schema");
});

test("the path follows the Rust state-dir rule", () => {
  assert.equal(statusPath({ XDG_STATE_HOME: "/x/state" }, "/home/u"), "/x/state/augmentagent/resource-status.json");
  assert.equal(statusPath({ XDG_STATE_HOME: "relative" }, "/home/u"), "/home/u/.local/state/augmentagent/resource-status.json");
  assert.equal(statusPath({}, "/home/u"), "/home/u/.local/state/augmentagent/resource-status.json");
});

test("the dashboard serves the Box health page and its JSON", () => {
  const src = fs.readFileSync(path.join(__dirname, "..", "src", "dashboard.ts"), "utf8");
  assert.match(src, /router\.get\("\/health\/box"/);
  assert.match(src, /router\.get\("\/api\/box-health"/);
  const view = fs.readFileSync(path.join(__dirname, "..", "views", "box-health.ejs"), "utf8");
  assert.match(view, /monitor not reporting/);
  const header = fs.readFileSync(path.join(__dirname, "..", "views", "partials", "header.ejs"), "utf8");
  assert.match(header, /href="\/health\/box"/);
});
