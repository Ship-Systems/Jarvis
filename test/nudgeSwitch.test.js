// #3672 — the relationship-nudge switch on the settings page. Runs the real
// dashboard router against a temporary database.

const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const express = require("express");

process.env.AUGMENTAGENT_API_KEY = "synthetic-switch-key";
process.env.MODE = "local";
delete process.env.COMPOSIO_API_KEY;
const dir = fs.mkdtempSync(path.join(os.tmpdir(), "nudge-switch-"));
process.env.AUGMENTAGENT_DB = path.join(dir, "data.db");
const db = require("../dist/db");
db.initDb(process.env.AUGMENTAGENT_DB);

let server;
test.before(async () => {
  const app = express();
  app.use(express.json());
  app.use(express.urlencoded({ extended: true }));
  app.set("view engine", "ejs");
  app.set("views", path.join(__dirname, "..", "views"));
  app.use(require("../dist/dashboard").default);
  server = app.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
});
test.after(() => {
  server.closeAllConnections();
  server.close();
  fs.rmSync(dir, { recursive: true, force: true });
});

async function call(method, url, form, auth = true) {
  const res = await fetch(`http://127.0.0.1:${server.address().port}${url}`, {
    method,
    headers: { ...(auth ? { authorization: "Bearer synthetic-switch-key" } : {}), ...(form ? { "content-type": "application/x-www-form-urlencoded" } : {}) },
    body: form ? new URLSearchParams(form).toString() : undefined,
  });
  return { status: res.status, html: await res.text() };
}
const KEY = "proactive_enabled";
const save = (value) => call("POST", "/api/config", { key: KEY, value });
/** The switch as the settings page shows it: its state and the value its button sends. */
const shown = (html) => {
  const box = /<div id="nudge-switch"[\s\S]*?<\/form>/.exec(html)?.[0] ?? html;
  return [/Relationship nudges are (on|off)/.exec(box)?.[1], /name="value" value="([^"]*)"/.exec(box)?.[1]];
};

test("default is off", async () => {
  const { status, html } = await call("GET", "/settings");
  assert.equal(status, 200);
  assert.deepEqual(shown(html), ["off", "1"]);
  assert.match(html, /up to 5 cards a day/);
  assert.equal(db.getConfig(KEY), null);
});

test("nudge switch saves and shows its state", async () => {
  const on = await save("1");
  assert.equal(on.status, 200);
  assert.deepEqual(shown(on.html), ["on", "0"], "the answer is the switch itself");
  assert.equal(db.getConfig(KEY), "1");
  assert.deepEqual(shown((await call("GET", "/settings")).html), ["on", "0"]);
  assert.deepEqual(shown((await save("0")).html), ["off", "1"]);
  assert.equal(db.getConfig(KEY), "0");
  assert.deepEqual(shown((await call("GET", "/settings")).html), ["off", "1"]);
});

test("other values are rejected", async () => {
  await save("1");
  for (const value of ["true", "2", "", "on", "1 "]) {
    assert.equal((await save(value)).status, 400, JSON.stringify(value));
    assert.equal(db.getConfig(KEY), "1", "unchanged");
  }
  assert.equal((await call("POST", "/api/config", { key: KEY })).status, 400);
  assert.equal((await call("POST", "/api/config", { key: "not_a_key", value: "1" })).status, 400);
  await save("0");
});

test("the switch needs the owner's sign-in", async () => {
  assert.equal((await call("POST", "/api/config", { key: KEY, value: "1" }, false)).status, 401);
  assert.equal(db.getConfig(KEY), "0");
});

test("the README says where to turn it on", () => {
  const readme = fs.readFileSync(path.join(__dirname, "..", "README.md"), "utf8").replace(/\s+/g, " ");
  const entry = readme.slice(readme.indexOf("**Proactive CRM.**"), readme.indexOf("**Owner alerts.**"));
  assert.match(entry, /[Oo]ff by default/);
  assert.match(entry, /Settings/);
});
