// #3491 (spec R2) — the "Drafting fetches" view reads drafting web calls
// out of the tool-audit log and nothing else.
const test = require("node:test");
const assert = require("node:assert/strict");
const { draftingFetches, renderDraftingFetches } = require("../dist/web/draftingFetches");

const row = (fields) => JSON.stringify({ ts: "2026-12-14T10:00:00Z", args: {}, ...fields });

test("only web calls from drafting sessions are listed, newest first", () => {
  const log = [
    row({ session_id: "draft_research:msg-1", tool: "WebSearch", args: { query: "acme pricing" } }),
    row({ session_id: "draft_research:msg-2", tool: "WebFetch", args: { url: "https://example.invalid/?d=x" } }),
    row({ session_id: "draft_research:msg-2", tool: "mcp__jarvis__Read", args: { file_path: "people.md" } }),
    row({ session_id: "123:456", tool: "WebFetch", args: { url: "https://owner-turn.invalid" } }),
    "not json",
  ].join("\n");
  const rows = draftingFetches(log);
  assert.deepEqual(rows.map((r) => [r.source, r.tool, r.target]), [
    ["msg-2", "WebFetch", "https://example.invalid/?d=x"],
    ["msg-1", "WebSearch", "acme pricing"],
  ]);
});

test("the page escapes what a stranger could have written", () => {
  const html = renderDraftingFetches([{ ts: "t", source: "<b>m</b>", tool: "WebFetch", target: "https://x/?q=<script>" }]);
  assert.ok(!html.includes("<script>") && !html.includes("<b>m</b>"));
  assert.match(renderDraftingFetches([]), /No drafting fetches/);
});
