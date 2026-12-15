// #3491 — only a dashboard turn from a Cloudflare Access login may run in
// owner full mode (spec D3). The API key and local-browser admission are
// shared or forgeable, so their turns stay on the normal preset.
const test = require("node:test");
const assert = require("node:assert/strict");
process.env.MODE = "local";
process.env.AUGMENTAGENT_API_KEY = "synthetic-dashboard-key";
const { requireAuth, authKindOf, markAuth } = require("../dist/security");
const { turnSubmitArgs, fullModeFor } = require("../dist/web/routes");

function request(overrides = {}) {
  const headers = { host: "localhost:3000", accept: "text/html", "sec-fetch-site": "none",
    "sec-fetch-mode": "navigate", "sec-fetch-dest": "document", ...overrides.headers };
  return { method: "GET", socket: { remoteAddress: "127.0.0.1" }, ...overrides, headers,
    header(name) { return headers[name]; } };
}
function admit(req) {
  let allowed = false;
  const res = { status() { return this; }, type() { return this; }, send() { return this; },
    json() { return this; }, redirect() {} };
  requireAuth(req, res, () => { allowed = true; });
  return allowed;
}

test("requireAuth records how each request was admitted", () => {
  const local = request();
  assert.equal(admit(local), true);
  assert.equal(authKindOf(local), "local");
  const keyed = request({ socket: { remoteAddress: "192.0.2.10" },
    headers: { host: "remote.example", authorization: "Bearer synthetic-dashboard-key" } });
  assert.equal(admit(keyed), true);
  assert.equal(authKindOf(keyed), "api_key");
  const refused = request({ socket: { remoteAddress: "192.0.2.10" }, headers: { host: "remote.example" } });
  assert.equal(admit(refused), false);
  assert.equal(authKindOf(refused), undefined);
});

test("only an Access login asks for full mode", () => {
  for (const kind of ["local", "api_key", undefined]) {
    const req = request();
    if (kind) markAuth(req, kind);
    assert.equal(fullModeFor(req), false, String(kind));
  }
  const access = request();
  markAuth(access, "access");
  assert.equal(fullModeFor(access), true);
});

test("turn.submit carries full_mode only when set, so old daemons keep working", () => {
  assert.deepEqual(turnSubmitArgs("t1", "u1", "hi", [], false), { thread_id: "t1", turn_id: "u1", text: "hi" });
  assert.deepEqual(turnSubmitArgs("t1", "u1", "hi", [], true), { thread_id: "t1", turn_id: "u1", text: "hi", full_mode: true });
  assert.deepEqual(turnSubmitArgs("t1", "u1", "hi", ["a"], true),
    { thread_id: "t1", turn_id: "u1", text: "hi", attachments: ["a"], full_mode: true });
});
