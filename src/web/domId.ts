// Element ids built from turn ids. The Inbox mirrors notices as turns with
// ids like `notice:<uuid>`; a ":" is not valid in a CSS id selector, and htmx
// looks preserved elements up with querySelector("#" + id), so every swap in
// the Inbox threw. Turn ids are UUIDs otherwise, which never contain "_".
// views/web/*.ejs inline the same rule.

export function turnDomId(prefix: string, turnId: string): string {
  return `${prefix}-${String(turnId).replace(/[^A-Za-z0-9_-]/g, "_")}`;
}
