// Live view follow-ups (#3491): the chat header always names the model, the
// live browser and replays open full screen, and the newest replay is open.
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const ejs = require("ejs");
const { loadWebJs, makeElement } = require("./helpers/webDom");
const { modelLabel, prettyModel, threadModelInfo } = require("../dist/web/modelLabel");

const root = path.join(__dirname, "..");

test("prettyModel turns a model id into a short name", () => {
  assert.equal(prettyModel("claude-opus-4-5-20251101"), "Opus 4.5");
  assert.equal(prettyModel("claude-sonnet-4-5"), "Sonnet 4.5");
  assert.equal(prettyModel("opus"), "Opus");
  assert.equal(prettyModel(""), "");
});

test("the label names Claude and full mode, or the selected provider", () => {
  const none = { default: null, conversations: {} };
  assert.deepEqual(modelLabel({ selection: none, threadId: "t1", fullMode: true, env: {} }).text, "Claude Opus · full mode");
  assert.equal(modelLabel({ selection: none, threadId: "t1", fullMode: false, env: {} }).text, "Claude Opus");
  const codex = { default: null, conversations: { "web:t1": "codex" } };
  assert.equal(modelLabel({ selection: codex, threadId: "t1", fullMode: true, env: {} }).text, "Codex · limited mode",
    "full mode is Claude-only; another provider runs the normal preset");
  assert.equal(modelLabel({ selection: codex, threadId: "t2", fullMode: true, env: {} }).text, "Claude Opus · full mode",
    "a selection applies to its own thread");
  const byDefault = { default: "gemini", conversations: {} };
  assert.equal(modelLabel({ selection: byDefault, threadId: "t1", fullMode: false, env: {} }).text, "Gemini");
  assert.equal(modelLabel({ selection: none, threadId: "t1", fullMode: true, env: { AUGMENTAGENT_MODEL_CLAUDE_QUALITY: "claude-sonnet-4-5" } }).text,
    "Claude Sonnet 4.5 · full mode");
  assert.equal(modelLabel({ selection: none, threadId: "t1", fullMode: true, env: { AUGMENTAGENT_FULL_MODE: "off" } }).text,
    "Claude Opus", "the kill switch turns full mode off");
});

test("threadModelInfo reads the selection file and survives a missing one", () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "model-"));
  const file = path.join(dir, "model-selection.json");
  fs.writeFileSync(file, JSON.stringify({ version: 1, default: null, conversations: { "web:t9": "qwen" } }));
  assert.equal(threadModelInfo("t9", true, { AUGMENTAGENT_MODEL_SELECTION_CONFIG: file }).text, "Qwen · limited mode");
  assert.equal(threadModelInfo("t9", true, { AUGMENTAGENT_MODEL_SELECTION_CONFIG: path.join(dir, "missing.json") }).text,
    "Claude Opus · full mode");
  fs.rmSync(dir, { recursive: true, force: true });
});

test("the thread header carries a model chip that loads its label", () => {
  const html = ejs.render(fs.readFileSync(path.join(root, "views/web/thread-header.ejs"), "utf8"),
    { thread: { id: "t 1", title: "T", pinned: false, archived: false }, missing: false, oob: false },
    { filename: path.join(root, "views/web/thread-header.ejs") });
  assert.match(html, /id="thread-model"[^>]*data-model="\/api\/web\/threads\/t%201\/model"/);
});

test("web.js fills the model chip and refines it with the model a turn reports", async () => {
  const chip = makeElement("thread-model", { hidden: true });
  chip.dataset.model = "/api/web/threads/t1/model";
  const w = loadWebJs({
    setup: ({ byId }) => { byId["thread-model"] = chip; },
    fetch: async (url) => ({ ok: true, json: async () => ({ text: "Claude Opus · full mode", title: "Model for this thread", fullMode: true }) }),
  });
  await new Promise((r) => setImmediate(r));
  assert.equal(chip.textContent, "Claude Opus · full mode");
  assert.equal(chip.hidden, false);
  assert.equal(typeof w.window.jarvisModel?.noteActual, "function");
  w.window.jarvisModel.noteActual("claude-opus-4-5-20251101");
  assert.equal(chip.textContent, "Claude Opus 4.5 · full mode");
});

test("clicking full screen expands the frame it belongs to, and again leaves full screen", () => {
  const calls = [];
  const frame = makeElement("", { requestFullscreen: () => { calls.push("enter"); return Promise.resolve(); } });
  const button = makeElement("", { closest: (s) => (s === "[data-action], [data-pane-target]" ? button : s.includes(".j-live-frame") ? frame : null) });
  button.dataset.action = "fullscreen";
  const w = loadWebJs();
  w.document.exitFullscreen = () => { calls.push("exit"); return Promise.resolve(); };
  w.docFire("click", { target: button });
  assert.deepEqual(calls, ["enter"]);
  w.document.fullscreenElement = frame;
  w.docFire("click", { target: button });
  assert.deepEqual(calls, ["enter", "exit"]);
});

test("the newest browser replay in a thread opens by itself, once", () => {
  const older = makeElement("", { open: false });
  const newest = makeElement("", { open: false });
  const w = loadWebJs({ queryAll: { "#log details.j-replay": [older, newest] } });
  w.fire("htmx:afterSettle", { target: makeElement("log") });
  assert.equal(newest.open, true);
  assert.equal(older.open, false);
  newest.open = false;
  newest.dataset.autoOpened = newest.dataset.autoOpened || "1";
  w.fire("htmx:afterSettle", { target: makeElement("log") });
  assert.equal(newest.open, false, "once closed by the owner it stays closed");
});

test("the live panel labels the polled frame honestly and offers full screen", () => {
  const log = fs.readFileSync(path.join(root, "views/web/log.ejs"), "utf8");
  assert.match(log, /alt="Jarvis's browser, latest step"[^>]*><span class="j-live-badge">Latest step</,
    "the polled frame is the latest step, not live");
  assert.ok((log.match(/data-action="fullscreen"/g) || []).length >= 2, "both browser frames can go full screen");
  const replay = fs.readFileSync(path.join(root, "views/web/replay.ejs"), "utf8");
  assert.match(replay, /data-action="fullscreen"/);
});

test("a sidebar refresh that re-sends the header keeps the model chip filled, without refetching", async () => {
  const first = makeElement("thread-model", { hidden: true });
  first.dataset.model = "/api/web/threads/t1/model";
  let byIdRef;
  let calls = 0;
  const w = loadWebJs({
    setup: ({ byId }) => { byId["thread-model"] = first; byIdRef = byId; },
    fetch: async () => { calls++; return { ok: true, json: async () => ({ text: "Claude Opus · full mode", title: "t", fullMode: true }) }; },
  });
  await new Promise((r) => setImmediate(r));
  assert.equal(first.textContent, "Claude Opus · full mode");
  // The SSE sidebar refresh swaps #threads and re-sends a fresh, empty header out of band.
  const fresh = makeElement("thread-model", { hidden: true });
  fresh.dataset.model = "/api/web/threads/t1/model";
  byIdRef["thread-model"] = fresh;
  w.fire("htmx:afterSettle", { target: makeElement("threads") });
  await new Promise((r) => setImmediate(r));
  assert.equal(fresh.textContent, "Claude Opus · full mode");
  assert.equal(fresh.hidden, false);
  assert.equal(calls, 1, "the same thread reuses the answer it already has");
  // Switching threads fetches the new thread's model.
  const other = makeElement("thread-model", { hidden: true });
  other.dataset.model = "/api/web/threads/t2/model";
  byIdRef["thread-model"] = other;
  w.fire("htmx:afterSettle", { target: makeElement("threads") });
  await new Promise((r) => setImmediate(r));
  assert.equal(calls, 2);
  assert.equal(other.hidden, false);
});

test("the replay player shows once mounted: its shadow root never counts as content for :empty", async () => {
  const css = fs.readFileSync(path.join(root, "tailwind.input.css"), "utf8");
  assert.ok(!/\.j-replay-player:empty\s*\{\s*display:\s*none/.test(css),
    "the player renders in a shadow root, so :empty would hide it forever");
  assert.match(css, /\.j-replay-player:not\(\[data-mounted\]\)\s*\{\s*display:\s*none/);
  const player = makeElement("");
  const details = makeElement("", { open: true });
  details.dataset.replay = JSON.stringify({ manifest: { recordingId: "r" }, steps: "" });
  details.dataset.replayBase = "/web/turns/t/replay/";
  details.query = { "[data-replay-player]": player };
  const w = loadWebJs({ queryAll: { "#log details.j-replay": [details] }, window: { TabAgentReplay: { mount: async () => ({}) } } });
  w.fire("htmx:afterSettle", { target: makeElement("log") });
  await details.replayPlayer;
  assert.equal(player.dataset.mounted, "1");
});
