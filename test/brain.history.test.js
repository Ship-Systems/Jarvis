// #3646 — a Brain page's history and sources: git log of the wiki, word diffs
// and the messages the page cites. Real git, synthetic pages and messages.

const test = require("node:test");
const assert = require("node:assert/strict");
const { execFileSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const express = require("express");
const Database = require("better-sqlite3");

process.env.AUGMENTAGENT_API_KEY = "synthetic-history-key";
delete process.env.MODE;

const { initDb } = require("../dist/db");
const { ReadDb } = require("../dist/web/readDb");
const { requireAuth } = require("../dist/security");
const { createBrainHistoryRoutes } = require("../dist/web/brainHistory");

const dir = fs.mkdtempSync(path.join(os.tmpdir(), "brain-history-"));
test.after(() => fs.rmSync(dir, { recursive: true, force: true }));
const dbPath = path.join(dir, "data.db");
initDb(dbPath);
{
  const w = new Database(dbPath);
  w.prepare("INSERT INTO gmail_accounts(id, connectionId, email, entityId, active, createdAt) VALUES ('a','c','owner@example.com','ent-1',1,0)").run();
  const add = w.prepare("INSERT INTO emails(messageId,threadId,fromEmail,subject,body,accountEntityId,firstSeenAt,platform,kind) VALUES (?,?,?,?,?,?,?,?,'dm')");
  add.run("19dac0001", "thread-1", "Robin <robin@example.com>", "Secret subject", "Secret body", "ent-1", Date.UTC(2026, 2, 4), "gmail");
  add.run("discord-0002", "chan-1", "robin", "x", "Secret body", null, Date.UTC(2026, 2, 5), "discord");
  w.close();
}

const HOSTILE = '<img src=x onerror="alert(1)">';
let clock = Date.UTC(2026, 0, 1) / 1000;
function git(wiki, ...args) {
  clock += 86_400;
  const env = { ...process.env, GIT_AUTHOR_DATE: `${clock} +0000`, GIT_COMMITTER_DATE: `${clock} +0000`, GIT_CONFIG_GLOBAL: "/dev/null", GIT_CONFIG_SYSTEM: "/dev/null" };
  return execFileSync("git", ["-C", wiki, "-c", "user.name=Test", "-c", "user.email=test@example.com", ...args], { env, encoding: "utf8" }).trim();
}
function write(wiki, id, text) {
  const file = path.join(wiki, id);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, text);
}
function commit(wiki, message) {
  git(wiki, "add", "-A");
  git(wiki, "commit", "-q", "-m", message);
  return git(wiki, "rev-parse", "HEAD");
}
const page = (body, tags = "[friend]") =>
  `---\nkind: person\ntags: ${tags}\nsources:\n  - 19dac0001\n  - id: s2\n    x-jarvis-message-id: discord-0002\n---\n\n# Robin Vale\n\n${body}\n`;

const wiki = path.join(dir, "wiki");
fs.mkdirSync(wiki);
git(wiki, "init", "-q");
write(wiki, "people/rob.md", page("Lives in Oslo and likes climbing on most weekends with old friends."));
write(wiki, "orgs/acme.md", "Acme internal words");
const v1 = commit(wiki, "Add Rob");
git(wiki, "mv", "people/rob.md", "people/robin-vale.md");
const v2 = commit(wiki, "Rename Rob to Robin");
write(wiki, "people/robin-vale.md", page(`Lives in Bergen and likes climbing on most weekends with old friends. ${HOSTILE} (m: 19dac9999)`, "[friend, romantic]"));
const v3 = commit(wiki, `Update ${HOSTILE}`);
write(wiki, "orgs/acme.md", "Acme changed words");
const other = commit(wiki, "Acme only");

async function app(t, wikiDir = wiki) {
  const readDb = new ReadDb(dbPath);
  const a = express();
  a.use(requireAuth);
  a.use(createBrainHistoryRoutes({ wikiDir: () => wikiDir, readDb: () => readDb }));
  const server = a.listen(0, "127.0.0.1");
  await new Promise((r) => server.once("listening", r));
  t.after(() => {
    server.close();
    readDb.close();
  });
  return async (kind, params, headers = { authorization: "Bearer synthetic-history-key" }) => {
    const res = await fetch(`http://127.0.0.1:${server.address().port}/web/brain/page/${kind}?${new URLSearchParams(params)}`, { headers });
    return { status: res.status, html: await res.text(), cache: res.headers.get("cache-control") };
  };
}
const text = (html) => html.replace(/<[^>]*>/g, "").replace(/&#39;/g, "'").replace(/\s+/g, " ").trim();
const ID = "people/robin-vale.md";

test("history lists a renamed page's versions, newest first, without page text", async (t) => {
  const get = await app(t);
  const res = await get("history", { id: ID });
  assert.equal(res.status, 200);
  assert.match(res.cache, /no-store/);
  assert.deepEqual([...res.html.matchAll(/data-version="([0-9a-f]+)"/g)].map((m) => m[1]), [v3, v2, v1]);
  assert.match(text(res.html), /Rename Rob to Robin/);
  assert.match(text(res.html), /renamed from people\/rob\.md/);
  assert.doesNotMatch(res.html, /Bergen|Oslo/);
});

test("a version opens a word diff", async (t) => {
  const get = await app(t);
  const res = await get("diff", { id: ID, version: v3 });
  assert.equal(res.status, 200);
  assert.match(res.html, /<del>Oslo<\/del>/);
  assert.match(res.html, /<ins>Bergen<\/ins>/);
  assert.match(res.html, /climbing/, "unchanged words give context");
  // The first version is all new, and a pure rename has no text change.
  assert.match((await get("diff", { id: ID, version: v1 })).html, /<ins>[^<]*Oslo/);
  assert.match(text((await get("diff", { id: ID, version: v2 })).html), /No text changed/);
});

test("markup in page text and commit messages is escaped", async (t) => {
  const get = await app(t);
  for (const res of [await get("history", { id: ID }), await get("diff", { id: ID, version: v3 })]) {
    assert.doesNotMatch(res.html, /<img/);
    assert.match(res.html, /&lt;img/);
  }
});

test("owner-only tags show as a dot, not the word", async (t) => {
  const get = await app(t);
  const res = await get("diff", { id: ID, version: v3 });
  assert.doesNotMatch(res.html, /romantic/i);
  assert.match(res.html, /●/);
});

test("only versions of this page can be read", async (t) => {
  const get = await app(t);
  for (const version of [other, "HEAD", `${v3}:orgs/acme.md`, "--output=/tmp/x", ""]) {
    const res = await get("diff", { id: ID, version });
    assert.equal(res.status, 404, version);
    assert.doesNotMatch(res.html, /Acme/);
  }
});

test("page ids outside the wiki are refused", async (t) => {
  fs.writeFileSync(path.join(dir, "outside.md"), "outside words");
  fs.symlinkSync(path.join(dir, "outside.md"), path.join(wiki, "people", "link.md"));
  t.after(() => fs.rmSync(path.join(wiki, "people", "link.md")));
  const get = await app(t);
  for (const id of ["../outside.md", "people/../../outside.md", "/etc/passwd", ".git/config", "people/.git/x.md", "people/link.md", "--all", ":(top)people/robin-vale.md", "people/nobody.md", "people/robin-vale.md\0", ""]) {
    for (const kind of ["history", "sources", "diff"]) {
      const res = await get(kind, { id, version: v3 });
      assert.equal(res.status, 404, `${kind} ${JSON.stringify(id)}`);
      assert.doesNotMatch(res.html, /outside words/);
    }
  }
});

test("without a git repo of its own the wiki has no history, but sources still work", async (t) => {
  // A plain folder, and one inside somebody else's repository.
  const plain = path.join(dir, "plain");
  write(plain, ID, page("Hello"));
  const nested = path.join(wiki, "nested");
  write(nested, ID, page("Hello"));
  t.after(() => fs.rmSync(nested, { recursive: true }));
  for (const w of [plain, nested]) {
    const get = await app(t, w);
    const res = await get("history", { id: ID });
    assert.equal(res.status, 200);
    assert.match(text(res.html), /History isn't available/);
    assert.equal((await get("diff", { id: ID, version: v3 })).status, 404);
    assert.match((await get("sources", { id: ID })).html, /19dac0001/);
  }
});

test("a page that was never committed says so", async (t) => {
  write(wiki, "people/new.md", page("New"));
  t.after(() => fs.rmSync(path.join(wiki, "people", "new.md")));
  assert.match(text((await (await app(t))("history", { id: "people/new.md" })).html), /No saved versions yet/);
});

test("sources link to the message where it still exists and mark the ones that are gone", async (t) => {
  const get = await app(t);
  const res = await get("sources", { id: ID });
  assert.equal(res.status, 200);
  const row = (id) => res.html.split("<li").find((li) => li.includes(id)) ?? "";
  assert.match(row("19dac0001"), /href="https:\/\/mail\.google\.com\/mail\/u\/\?authuser=owner%40example\.com#all\/thread-1"/);
  assert.match(text(row("19dac0001")), /Gmail · Mar 4, 2026/);
  assert.match(text(row("discord-0002")), /Discord · Mar 5, 2026/);
  assert.doesNotMatch(row("discord-0002"), /<a /);
  assert.match(text(row("19dac9999")), /no longer stored/);
  // Ids and dates only: message text stays out.
  assert.doesNotMatch(res.html, /Secret/);
});

test("a page without citations says so", async (t) => {
  assert.match(text((await (await app(t))("sources", { id: "orgs/acme.md" })).html), /cites no messages/);
});

test("history needs the same sign-in as the page", async (t) => {
  const get = await app(t);
  for (const kind of ["history", "sources", "diff"]) assert.equal((await get(kind, { id: ID, version: v3 }, {})).status, 401);
});

test("long histories and large diffs are limited", async (t) => {
  const big = path.join(dir, "big");
  fs.mkdirSync(big);
  git(big, "init", "-q");
  let last = "";
  for (let i = 0; i < 34; i++) {
    write(big, ID, `version ${i}\n`);
    last = commit(big, `v${i}`);
  }
  write(big, ID, Array.from({ length: 60_000 }, (_, i) => `word${i}`).join(" "));
  last = commit(big, "huge");
  const get = await app(t, big);
  const list = (await get("history", { id: ID })).html;
  assert.equal(list.match(/data-version=/g).length, 30);
  assert.match(text(list), /Older versions aren't shown/);
  const diff = await get("diff", { id: ID, version: last });
  assert.ok(diff.html.length < 200_000, `${diff.html.length} bytes`);
  assert.match(text(diff.html), /shortened/);
});
