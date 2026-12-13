const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const {
  ModelRouterStore,
  validateConfig,
  publicConfig,
} = require("../dist/modelRouter");
const fixture = () => ({
  version: 1,
  mode: "auto",
  base_url: "http://127.0.0.1:20128/v1",
  api_key: "router-secret", // pii-ok: synthetic test credential
  models: {
    claude: { quality: "cc/claude-opus-4-6", fast: "cc/claude-haiku-4-5" },
    codex: { quality: "cx/gpt-5.4", fast: "cx/gpt-5.4-mini" },
  },
});
test("configuration is atomic, private, and reloaded on each read", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "model-router-"));
  try {
    const store = new ModelRouterStore(path.join(dir, "model-router.json"));
    assert.equal(store.read(), null);
    store.write(fixture());
    assert.equal(fs.statSync(store.file).mode & 0o777, 0o600);
    const second = new ModelRouterStore(store.file);
    const changed = fixture();
    changed.mode = "codex";
    second.write(changed);
    assert.equal(store.read().mode, "codex");
    assert(
      !JSON.stringify(publicConfig(store.read())).includes("router-secret"),
    );
    assert.equal(publicConfig(store.read()).has_key, true);
    assert.throws(() => store.write({ ...changed, mode: "bogus" }));
    assert.equal(store.read().mode, "codex");
    fs.writeFileSync(store.file, "{invalid");
    assert.throws(() => store.read());
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
test("routing cannot send credentials remotely or disguise a different provider", () => {
  for (const base_url of [
    "https://evil.example/v1",
    "http://user:pass@127.0.0.1:20128/v1",
    "http://127.0.0.1:20128/v1?foo=bar",
  ]) {
    assert.throws(() => validateConfig({ ...fixture(), base_url }));
  }
  const value = fixture();
  value.models.claude.quality = "cx/gpt-5.4";
  assert.throws(() => validateConfig(value));
  assert.throws(() => validateConfig({ ...fixture(), api_key: "" }));
});
test("Runpod modes require HTTPS and an exact remote host", () => {
  const previous = process.env.AUGMENTAGENT_MODEL_ROUTER_ALLOWED_HOSTS;
  process.env.AUGMENTAGENT_MODEL_ROUTER_ALLOWED_HOSTS =
    "router.fixture.ts.net:20128";
  try {
    const remote = "https://router.fixture.ts.net:20128/v1";
    for (const mode of ["qwen", "glm"]) {
      assert.equal(validateConfig({ ...fixture(), mode, base_url: remote }).mode, mode);
    }
    for (const base_url of [
      "http://router.fixture.ts.net:20128/v1",
      "https://other.fixture.ts.net:20128/v1",
      "https://router.fixture.ts.net:20129/v1",
      "https://user:pass@router.fixture.ts.net:20128/v1", // pii-ok: synthetic credentials in a rejection fixture
      "https://router.fixture.ts.net:20128/v1?token=secret",
    ]) {
      assert.throws(() => validateConfig({ ...fixture(), mode: "qwen", base_url }));
    }
    process.env.AUGMENTAGENT_MODEL_ROUTER_ALLOWED_HOSTS = "router.fixture.ts.net:443";
    assert.equal(validateConfig({ ...fixture(), mode: "qwen",
      base_url: "https://router.fixture.ts.net/v1" }).mode, "qwen");
    assert.throws(() => validateConfig({ ...fixture(), mode: "qwen",
      base_url: "http://router.fixture.ts.net:443/v1" }));
  } finally {
    if (previous === undefined) delete process.env.AUGMENTAGENT_MODEL_ROUTER_ALLOWED_HOSTS;
    else process.env.AUGMENTAGENT_MODEL_ROUTER_ALLOWED_HOSTS = previous;
  }
});
const { RouterClient, AccountAuth } = require("../dist/modelRouter");

test("management requests use a fresh Bearer token and never authenticate with cookies", async () => {
  const calls = [];
  const client = new RouterClient(fixture(), async (url, init) => { calls.push({ url, init }); return Response.json({ connections: [] }); }, () => "oma_live_synthetic");
  await client.accounts();
  assert.equal(calls.length, 1);
  assert.equal(calls[0].init.headers.Authorization, "Bearer oma_live_synthetic");
  assert.equal(calls[0].init.headers.Cookie, undefined);
  assert(!calls[0].url.includes("/api/auth/login"));
});
test("provider projection is allowlisted and bulk toggles and tests use pinned routes", async () => {
  const calls = [];
  const client = new RouterClient(fixture(), async (url, init) => { calls.push({ url, init }); if (url.endsWith("/api/providers") && init.method === "GET") return Response.json({ connections: [{ id: "one", provider: "claude", name: "One", isActive: true, testStatus: "ok", lastError: "none", expiresAt: "2027-01-01", refreshToken: "secret" }] }); return Response.json({}); }, () => "oma_live_synthetic");
  const accounts = await client.accounts();
  assert.equal(accounts[0].lastError, "none");
  assert(!JSON.stringify(accounts).includes("secret"));
  await client.updateAccount("one", false);
  await client.testAccount("one");
  assert.equal(calls[2].url.endsWith("/api/providers"), true);
  assert.equal(calls[2].init.body, JSON.stringify({ ids: ["one"], isActive: false }));
  assert.equal(calls[3].url.endsWith("/api/providers/one/test"), true);
});
test("Claude exchange and setup token import consume pending sessions", async () => {
  const calls = [];
  const client = { api: async (endpoint, method, body) => { calls.push({ endpoint, method, body }); if (endpoint.endsWith("authorize")) return { authUrl: "https://claude.ai/login", state: "state" }; return {}; } };
  const auth = new AccountAuth(client);
  const pending = await auth.start("claude");
  await auth.finish(pending.id, "code#state");
  await assert.rejects(() => auth.finish(pending.id, "code#state"), /expired/);
  await auth.importClaude("sk-ant-oat-synthetic");
  assert.equal(calls[1].endpoint, "/api/oauth/claude/exchange");
  assert.equal(calls[2].endpoint, "/api/oauth/claude/import-token");
});
test("Codex device authorization never exposes its device token and is single use", async () => {
  const calls = [];
  const auth = new AccountAuth({ api: async (endpoint, method, body) => { calls.push({ endpoint, body }); return endpoint.endsWith("device-code") ? { userCode: "USER-CODE", deviceCode: "device-secret", verificationUri: "https://auth.openai.com/device" } : {}; } });
  const pending = await auth.start("codex");
  assert(!JSON.stringify(pending).includes("device-secret"));
  await auth.finish(pending.id, "device");
  await assert.rejects(() => auth.finish(pending.id, "device"), /expired/);
  assert.equal(calls[1].endpoint, "/api/oauth/codex/device-complete");
});
