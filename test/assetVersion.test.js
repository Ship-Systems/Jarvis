// Cloudflare rewrites static assets to `max-age=14400`, so browsers keep an
// old web.js / tailwind.css for up to four hours after a deploy. Pages load
// assets by a content-hashed URL so a deploy changes the URL.
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const ejs = require("ejs");
const { assetUrlFor, installAssetUrls } = require("../dist/web/assetVersion");

test("assetUrlFor adds a content hash that changes when the file changes", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "asset-"));
  fs.writeFileSync(path.join(dir, "web.js"), "one");
  const asset = assetUrlFor(dir);
  const first = asset("/web.js");
  assert.match(first, /^\/web\.js\?v=[0-9a-f]{10}$/);
  assert.equal(asset("/web.js"), first, "stable while the file is unchanged");
  fs.writeFileSync(path.join(dir, "web.js"), "two, longer");
  const future = new Date(Date.now() + 5000);
  fs.utimesSync(path.join(dir, "web.js"), future, future);
  assert.notEqual(asset("/web.js"), first, "a deploy changes the URL");
  assert.equal(asset("/missing.js"), "/missing.js", "an unknown file keeps its plain path");
  assert.equal(asset("../etc/passwd"), "../etc/passwd", "only absolute public paths are versioned");
  fs.rmSync(dir, { recursive: true, force: true });
});

test("installAssetUrls exposes asset() to every view", () => {
  const app = { locals: {} };
  installAssetUrls(app, path.join(__dirname, "..", "public"));
  assert.match(app.locals.asset("/web.js"), /^\/web\.js\?v=/);
});

test("the chat page loads its scripts and styles by versioned URL", () => {
  const root = path.join(__dirname, "..");
  const asset = assetUrlFor(path.join(root, "public"));
  const src = fs.readFileSync(path.join(root, "views/web/app.ejs"), "utf8");
  for (const p of ["/tailwind.css", "/web.js", "/web-live.js", ]) {
    assert.ok(!src.includes(`"${p}"`), `${p} is loaded through asset()`);
  }
  for (const f of ["views/partials/header.ejs", "views/web/people-head.ejs", "views/web/brain.ejs"]) {
    assert.ok(!fs.readFileSync(path.join(root, f), "utf8").includes('href="/tailwind.css"'), `${f} versions tailwind.css`);
  }
  assert.equal(typeof asset, "function");
  void ejs;
});
