// #1389 — the page reader is the Meetup source for the agent, so it must honour
// what the caller asked for and never invent a total.
const { test, afterEach } = require("node:test");
const assert = require("node:assert/strict");
const { getGroupEvents } = require("../dist/meetupService");

const realFetch = globalThis.fetch;
afterEach(() => {
  globalThis.fetch = realFetch;
  delete process.env.AUGMENTAGENT_MEETUP_GRAPHQL;
});

const event = (id, dateTime, status = "ACTIVE") => ({
  id, title: `Event ${id}`, eventUrl: `https://www.meetup.com/g/events/${id}/`, status, dateTime,
});

/** Serve `events` as a group page; records the URLs asked for. */
function page(events) {
  const state = Object.fromEntries(events.map((e) => [`Event:${e.id}`, e]));
  const data = JSON.stringify({ props: { pageProps: { __APOLLO_STATE__: state } } });
  const seen = [];
  globalThis.fetch = async (url) => {
    seen.push(String(url));
    return { ok: true, status: 200, text: async () => `<script id="__NEXT_DATA__" type="application/json">${data}</script>` };
  };
  return seen;
}

const ids = (result) => result.events.map((e) => e.id);
const EVENTS = [
  event("late", "2099-03-01T18:00:00Z"),
  event("soon", "2099-01-01T18:00:00Z"),
  event("off", "2099-01-02T18:00:00Z", "CANCELLED"),
  event("old", "2020-01-01T18:00:00Z", "PAST"),
  event("older", "2019-01-01T18:00:00Z", "PAST"),
];

test("upcoming events come from the page, in order, without a made-up total", async () => {
  const seen = page(EVENTS);
  const result = await getGroupEvents("g");
  assert.deepEqual(ids(result), ["soon", "late"]);
  assert.equal(result.totalCount, null);
  assert.deepEqual(seen, ["https://www.meetup.com/g/events/"]);
  assert.deepEqual(ids(await getGroupEvents("g", { limit: 1 })), ["soon"]);
});

test("kind and cutoff are honoured", async () => {
  const seen = page(EVENTS);
  assert.deepEqual(ids(await getGroupEvents("g", { kind: "past" })), ["old", "older"]);
  assert.deepEqual(seen, ["https://www.meetup.com/g/events/?type=past"]);
  assert.deepEqual(ids(await getGroupEvents("g", { cutoff: "2099-02-01T00:00:00Z" })), ["late"]);
  assert.deepEqual(ids(await getGroupEvents("g", { kind: "past", cutoff: "2019-06-01T00:00:00Z" })), ["older"]);
  await assert.rejects(getGroupEvents("g", { cutoff: "next week" }), /cutoff is not a date/);
});

test("the GraphQL client runs only when it is switched on", async () => {
  const seen = page([]);
  await getGroupEvents("g");
  assert.ok(!seen.some((url) => url.includes("gql")));
  process.env.AUGMENTAGENT_MEETUP_GRAPHQL = "1";
  await getGroupEvents("g").catch(() => {});
  assert.ok(seen.some((url) => url.includes("gql")), String(seen));
});
