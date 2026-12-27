// Sending from the dashboard must not lose a message. A send that gets no
// answer (a dropped connection, a Cloudflare 5xx, a timeout) retries itself
// with the same turn_id, which the daemon de-duplicates. A sign-in reload
// (Access expired or rotated its key) keeps the draft and resends it once.
const test = require("node:test");
const assert = require("node:assert/strict");
const { loadWebJs, fakeXhr, makeElement } = require("./helpers/webDom");

function memoryStorage(seed = {}) {
  const map = new Map(Object.entries(seed));
  return { map, getItem: (k) => (map.has(k) ? map.get(k) : null), setItem: (k, v) => map.set(k, String(v)), removeItem: (k) => map.delete(k) };
}

function page(storage = memoryStorage(), text = "") {
  let submits = 0;
  const input = makeElement("", { tagName: "TEXTAREA" });
  input.value = text;
  const turnId = makeElement("", { tagName: "INPUT" });
  const send = makeElement("", { tagName: "BUTTON" });
  const errSpan = makeElement("", { tagName: "SPAN" });
  const p = loadWebJs({
    localStorage: storage,
    setup: ({ add }) => {
      const composer = add("composer", { tagName: "FORM", requestSubmit() { submits += 1; } });
      composer.attributes["hx-post"] = "/web/threads/t1/turns";
      composer.query = { textarea: input, "[name=turn_id]": turnId, ".j-send": send };
      const err = add("composer-error");
      err.query = { span: errSpan };
    },
  });
  const composer = p.byId.composer;
  const fireOn = (type, detail) => p.fire(type, { elt: composer, ...detail });
  return { p, composer, input, turnId, storage, submits: () => submits, fireOn, errorText: () => errSpan.textContent };
}

function failSend(c, status, headers = {}) {
  const xhr = fakeXhr(status, headers, status ? "<html>Bad gateway</html>" : "");
  c.fireOn("htmx:beforeRequest", {});
  if (status >= 400) c.fireOn("htmx:beforeSwap", { xhr, target: c.composer, shouldSwap: true, isError: true });
  else c.fireOn("htmx:sendError", { xhr });
  c.fireOn("htmx:afterRequest", { xhr, successful: false, failed: true });
}

test("a send that gets no answer retries itself with the same turn_id and keeps the text", () => {
  const c = page(undefined, "order groceries");
  const id = c.turnId.value;
  failSend(c, 502);
  assert.equal(c.input.value, "order groceries");
  assert.equal(c.turnId.value, id, "the same turn_id, so the daemon de-duplicates a retry");
  assert.doesNotMatch(c.p.byId["j-toast"].innerHTML, /didn.t answer/i, "no toast while retrying");
  assert.match(c.errorText(), /retrying/i);
  const retry = c.p.timers.filter((t) => !t.every && t.ms >= 1000 && t.ms <= 10000).pop();
  assert.ok(retry, "a retry is scheduled");
  retry.fn();
  assert.equal(c.submits(), 1);
});

test("a dropped connection retries too, and three failures stop with the text kept", () => {
  const c = page(undefined, "hello");
  const id = c.turnId.value;
  for (let i = 0; i < 3; i++) {
    failSend(c, 0);
    c.p.timers.filter((t) => !t.every && t.ms >= 1000 && t.ms <= 10000).pop().fn();
  }
  const before = c.p.timers.length;
  failSend(c, 0);
  assert.equal(c.submits(), 3, "three retries, then it stops");
  assert.equal(c.p.timers.filter((t, i) => i >= before && !t.every && t.ms >= 1000 && t.ms <= 10000).length, 0);
  assert.match(c.errorText(), /wasn.t sent/i);
  assert.equal(c.input.value, "hello");
  assert.equal(c.turnId.value, id);
});

test("an error Jarvis rendered (4xx with X-Jarvis-Error) is not retried", () => {
  const c = page(undefined, "hi");
  const before = c.p.timers.length;
  const xhr = fakeXhr(409, { "X-Jarvis-Error": "turn_conflict" }, "<p>conflict</p>");
  c.fireOn("htmx:beforeRequest", {});
  c.fireOn("htmx:afterRequest", { xhr, successful: false, failed: true });
  assert.equal(c.p.timers.slice(before).filter((t) => !t.every && t.ms >= 1000 && t.ms <= 10000).length, 0);
});

test("the draft survives a sign-in reload and is resent once, with the same turn_id", () => {
  const storage = memoryStorage();
  const first = page(storage, "pull my insta dms");
  const id = first.turnId.value;
  first.fireOn("htmx:beforeRequest", {});
  // The 401 reloads the page; the next page finds the draft.
  const second = page(storage, "");
  assert.equal(second.input.value, "pull my insta dms");
  assert.equal(second.turnId.value, id);
  const resend = second.p.timers.find((t) => !t.every && t.ms <= 1000);
  assert.ok(resend, "the draft is resent");
  resend.fn();
  assert.equal(second.submits(), 1);
  // A second reload does not resend it again.
  const third = page(storage, "");
  assert.equal(third.input.value, "pull my insta dms");
  assert.ok(!third.p.timers.some((t) => !t.every && t.ms <= 1000 && (t.fn(), third.submits() > 0)));
});

test("a sent message clears its draft", () => {
  const storage = memoryStorage();
  const c = page(storage, "done soon");
  c.fireOn("htmx:beforeRequest", {});
  assert.ok([...storage.map.keys()].some((k) => k.includes("draft")));
  c.fireOn("htmx:afterRequest", { xhr: fakeXhr(200), successful: true });
  assert.ok(![...storage.map.keys()].some((k) => k.includes("draft")));
  const again = page(storage, "");
  assert.equal(again.input.value, "");
});
