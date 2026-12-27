// #45 — PWA Web Push subscription endpoint test. Asserts subscribe persists
// to the shared pwa_subscriptions table (same one the Rust store uses) and
// that malformed bodies are rejected. #2706: the push routes need auth, so
// requests carry the dashboard API key.

const test = require("node:test");
const assert = require("node:assert");
const http = require("node:http");
const path = require("node:path");
const os = require("node:os");
const fs = require("node:fs");

const tmpDb = path.join(os.tmpdir(), `aa-push-${process.pid}.db`);
process.env.AUGMENTAGENT_DB = tmpDb;
process.env.MODE = "local";
process.env.AUGMENTAGENT_API_KEY = "synthetic-push-key";

const express = require("express");
const { initDb, listPushSubscriptions } = require(path.join(
  __dirname,
  "..",
  "dist",
  "db.js"
));
const apiV1Router = require(path.join(__dirname, "..", "dist", "apiV1.js"))
  .default;

function start() {
  initDb(tmpDb);
  const app = express();
  app.use(express.json());
  app.use(apiV1Router);
  return new Promise((r) => {
    const s = app.listen(0, () => r(s));
  });
}

function post(port, p, body) {
  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        port,
        path: p,
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: "Bearer synthetic-push-key",
        },
      },
      (res) => {
        let b = "";
        res.on("data", (c) => (b += c));
        res.on("end", () => resolve({ status: res.statusCode, body: b }));
      }
    );
    req.on("error", reject);
    req.write(JSON.stringify(body));
    req.end();
  });
}

test.after(() => {
  for (const ext of ["", "-wal", "-shm"]) {
    try {
      fs.unlinkSync(tmpDb + ext);
    } catch {}
  }
});

test("push subscribe persists, rejects malformed", async () => {
  const s = await start();
  const port = s.address().port;
  try {
    const good = await post(port, "/api/push/subscribe", {
      endpoint: "https://push.example/abc",
      keys: { p256dh: "p", auth: "a" },
    });
    assert.strictEqual(good.status, 201);
    const subs = listPushSubscriptions();
    assert.strictEqual(subs.length, 1);
    assert.strictEqual(subs[0].endpoint, "https://push.example/abc");

    const bad = await post(port, "/api/push/subscribe", { endpoint: "x" });
    assert.strictEqual(bad.status, 400);
  } finally {
    s.close();
  }
});

test("a device chooses what it is told about, and keeps the choice when it subscribes again", async () => {
  const server = await start();
  const port = server.address().port;
  try {
    const sub = { endpoint: "https://push.example/kinds", keys: { p256dh: "p", auth: "a" } };
    const find = () => listPushSubscriptions().find((s) => s.endpoint === sub.endpoint);
    assert.strictEqual((await post(port, "/api/push/subscribe", sub)).status, 201);
    assert.strictEqual(find().kinds, undefined, "everything until the owner chooses");
    const kinds = async (body) => { const r = await post(port, "/api/push/kinds", body); return { status: r.status, json: JSON.parse(r.body) }; };
    assert.deepStrictEqual(await kinds({ endpoint: sub.endpoint }), { status: 200, json: { kinds: ["approvals", "alerts", "notices"] } });
    assert.deepStrictEqual((await kinds({ endpoint: sub.endpoint, kinds: ["alerts"] })).json, { kinds: ["alerts"] });
    assert.deepStrictEqual(find().kinds, ["alerts"]);
    await post(port, "/api/push/subscribe", sub);
    assert.deepStrictEqual(find().kinds, ["alerts"]);
    assert.deepStrictEqual((await kinds({ endpoint: sub.endpoint, kinds: [] })).json, { kinds: [] }, "nothing is a choice too");
    // Unknown kinds, wrong shapes and unknown devices change nothing.
    for (const bad of [["alerts", "spam"], "alerts", [1]]) assert.strictEqual((await kinds({ endpoint: sub.endpoint, kinds: bad })).status, 400);
    assert.strictEqual((await kinds({ endpoint: "https://push.example/other", kinds: ["alerts"] })).status, 404);
    assert.strictEqual((await kinds({})).status, 400);
    assert.deepStrictEqual(find().kinds, []);
  } finally {
    server.close();
  }
});
