#!/usr/bin/env bash
# #1094 + #1078 — the wiki-ingest guard must (a) hard-block Write/Edit/NotebookEdit
# under journal/ (machine-managed ShadowNote mirror) and (b) deny writes to the
# instruction/config files Claude Code or Codex auto-load (CLAUDE.md, .claude,
# .mcp.json, AGENTS.md), while leaving ordinary people/threads/about pages
# writable. Drives the real scripts/aa-journal-guard.sh with synthetic events.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
GUARD="$REPO_ROOT/scripts/aa-journal-guard.sh"
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf '  FAIL %s\n     %s\n' "$1" "${2:-}"; }

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
WIKI="$TMP/wiki"; mkdir -p "$WIKI/people" "$WIKI/journal"
# A stand-in for the daemon's repo checkout: the cwd the ingest CLI used to
# inherit, holding its own CLAUDE.md (#1078).
REPO="$TMP/repo"; mkdir -p "$REPO"; printf 'repo instructions\n' > "$REPO/CLAUDE.md"
# cwd the guard runs in; relative paths resolve against it like the CLI's do.
GUARD_CWD="$WIKI"

event() {
  jq -cn --arg t "$1" --arg k "$2" --arg p "$3" \
    '{tool_name:$t, tool_input:{($k):$p}}'
}
run_guard() {
  local tool="$1" key="$2" path="$3"; shift 3
  event "$tool" "$key" "$path" | (cd "$GUARD_CWD" && env WIKI_ROOT="$WIKI" "$@" bash "$GUARD")
}
is_block() {
  printf '%s' "$1" | jq -e 'try (.decision == "block") catch false' >/dev/null 2>&1
}
expect_allow() { # <desc> <tool> <key> <path>
  local desc="$1"; shift
  local out; out=$(run_guard "$@"); local rc=$?
  if [ "$rc" -eq 0 ] && ! is_block "$out"; then ok "$desc"; else bad "$desc" "rc=$rc out=$out"; fi
}
expect_block() { # <desc> <tool> <key> <path>
  # A content-based block is the guard's designed path: it prints the deny JSON
  # and exits 0. Requiring the JSON (not merely a nonzero exit) means a guard
  # that crashes to exit 2 with no decision — a fail-open regression Claude Code
  # would no longer surface a reason for — fails the test instead of passing it.
  local desc="$1"; shift
  local out; out=$(run_guard "$@"); local rc=$?
  if [ "$rc" -eq 0 ] && is_block "$out"; then ok "$desc"; else bad "$desc" "expected a deny decision (block JSON, rc=0): rc=$rc out=$out"; fi
}

# #1094 regression — journal/ is machine-managed.
expect_block "Write under journal/ is blocked" \
  Write file_path "$WIKI/journal/2026-09-21.md"
expect_allow "Write an ordinary people page is allowed" \
  Write file_path "$WIKI/people/dana.md"

# Owner profile and rules are only editable by the owner-facing workflow.
expect_block "Edit about/me.md is blocked" \
  Edit file_path "about/me.md"
expect_block "Write absolute about/me.md is blocked" \
  Write file_path "$WIKI/about/me.md"
expect_block "Edit case-varied About/ME.md is blocked" \
  Edit file_path "About/ME.md"
expect_block "NotebookEdit about/me.md is blocked" \
  NotebookEdit notebook_path "about/me.md"
expect_allow "Write another about page is allowed" \
  Write file_path "about/projects.md"

# #1078 — instruction/config files are denied, case-insensitive, any component.
expect_block "Write CLAUDE.md is blocked" \
  Write file_path "$WIKI/CLAUDE.md"
expect_block "Write people/claude.md is blocked (case-insensitive)" \
  Write file_path "$WIKI/people/claude.md"
expect_block "Write .claude/settings.json is blocked" \
  Write file_path "$WIKI/.claude/settings.json"
expect_block "Write .mcp.json is blocked" \
  Write file_path "$WIKI/.mcp.json"
expect_block "Write AGENTS.md is blocked" \
  Write file_path "$WIKI/AGENTS.md"
expect_block "Edit CLAUDE.local.md is blocked" \
  Edit file_path "$WIKI/CLAUDE.local.md"
expect_block "NotebookEdit of CLAUDE.md (notebook_path arg) is blocked" \
  NotebookEdit notebook_path "$WIKI/CLAUDE.md"
expect_allow "Write people/claude-shannon.md is allowed (no false positive)" \
  Write file_path "$WIKI/people/claude-shannon.md"

# #1078 hardening — a symlink whose REQUESTED name is a reserved injection file
# but which resolves to a benign page must still be blocked. `readlink -m`
# follows the link, so a resolved-path-only check would launder the name; the
# guard also checks the pre-resolution requested path.
mkdir -p "$WIKI/sub"
ln -s ../people/dana.md "$WIKI/sub/CLAUDE.md"
expect_block "Write a symlink named CLAUDE.md resolving to a benign page is blocked (requested path)" \
  Write file_path "$WIKI/sub/CLAUDE.md"

# #1078 — writes must stay inside the wiki. The ingest CLI used to inherit the
# daemon's repo cwd, where acceptEdits would let it edit the repo's own
# CLAUDE.md; the guard now denies any write outside WIKI_ROOT, whatever cwd is.
GUARD_CWD="$REPO"
expect_block "Edit <repo>/CLAUDE.md (absolute) from a non-wiki cwd is blocked" \
  Edit file_path "$REPO/CLAUDE.md"
expect_block "Write CLAUDE.md (relative) from a non-wiki cwd is blocked" \
  Write file_path "CLAUDE.md"
expect_block "Write an ordinary file outside the wiki is blocked" \
  Write file_path "$REPO/notes.md"
expect_allow "Write an absolute wiki page from a non-wiki cwd is still allowed" \
  Write file_path "$WIKI/people/dana.md"
GUARD_CWD="$WIKI"
expect_allow "Write a wiki-relative page from the wiki cwd is allowed (no false positive)" \
  Write file_path "people/dana.md"
expect_block "Write a wiki-relative CLAUDE.md from the wiki cwd is blocked" \
  Write file_path "CLAUDE.md"
expect_block "Write ../CLAUDE.md escaping the wiki is blocked" \
  Write file_path "../CLAUDE.md"

# macOS readlink lacks GNU -m. Exercise that branch on every host.
REAL_READLINK=$(command -v readlink)
export REAL_READLINK
mkdir "$TMP/portable-bin"
cat > "$TMP/portable-bin/readlink" <<'SHIM'
#!/usr/bin/env bash
if [[ "${1:-}" == -m ]]; then exit 1; fi
exec "$REAL_READLINK" "$@"
SHIM
chmod +x "$TMP/portable-bin/readlink"
PORTABLE_PATH="$TMP/portable-bin:$PATH"
ln -s "$REPO" "$WIKI/outside-link"
ln -s journal "$WIKI/journal-link"
expect_allow "Without readlink -m ordinary new pages remain writable" \
  Write file_path "$WIKI/people/new-page.md" PATH="$PORTABLE_PATH"
expect_block "Without readlink -m an outside symlink remains blocked" \
  Write file_path "$WIKI/outside-link/notes.md" PATH="$PORTABLE_PATH"
expect_block "Without readlink -m a journal symlink remains blocked" \
  Write file_path "$WIKI/journal-link/new-page.md" PATH="$PORTABLE_PATH"
expect_block "Without readlink -m a protected symlink name remains blocked" \
  Write file_path "$WIKI/sub/CLAUDE.md" PATH="$PORTABLE_PATH"

# #3673 — mail from someone the owner never wrote to may update a person page
# but not create one; bulk mail may do neither.
printf 'Dana\n' > "$WIKI/people/dana.md"
UPDATE_ONLY="AUGMENTAGENT_INGEST_UPDATE_ONLY=1"
expect_block "Update-only mail cannot create a person page" \
  Write file_path "$WIKI/people/stranger.md" "$UPDATE_ONLY"
expect_block "Update-only mail cannot create one through a relative path" \
  Write file_path "orgs/../people/stranger.md" "$UPDATE_ONLY"
expect_block "Update-only mail cannot create one in a subfolder" \
  Write file_path "$WIKI/people/new/stranger.md" "$UPDATE_ONLY"
expect_block "Update-only mail cannot create one by spelling the folder differently" \
  Write file_path "$WIKI/People/stranger.md" "$UPDATE_ONLY"
expect_block "Without readlink -m update-only mail still cannot create one" \
  Write file_path "$WIKI/people/stranger.md" "$UPDATE_ONLY" PATH="$PORTABLE_PATH"
expect_allow "Update-only mail can edit an existing person page" \
  Edit file_path "$WIKI/people/dana.md" "$UPDATE_ONLY"
expect_allow "Update-only mail can rewrite an existing person page" \
  Write file_path "people/dana.md" "$UPDATE_ONLY"
expect_allow "Update-only mail can create an organization page" \
  Write file_path "$WIKI/orgs/acme.md" "$UPDATE_ONLY"
expect_allow "Other mail can still create a person page" \
  Write file_path "$WIKI/people/stranger.md"
expect_block "Bulk mail cannot edit a person page" \
  Edit file_path "$WIKI/people/dana.md" AUGMENTAGENT_INGEST_BULK_MAIL=1
expect_block "Bulk mail cannot by spelling the folder differently" \
  Edit file_path "$WIKI/People/dana.md" AUGMENTAGENT_INGEST_BULK_MAIL=1

# #3418 — with an envelope, the daemon's binary judges every person page edit.
# A stub here; crates/augmentagent-cli/tests/ingest_identity_cli.rs runs the
# real one through this script.
cat > "$TMP/identity-check" <<'STUB'
#!/usr/bin/env bash
[[ "$1 $2" == "ingest-identity-check --page" ]] || exit 1
[[ "$(jq -r .tool_name)" == Write ]] || exit 1
case "$3" in *claimed.md) echo 'claimed in the text';; *failing.md) exit 1;; esac
STUB
chmod +x "$TMP/identity-check"
ENVELOPE=('AUGMENTAGENT_INGEST_ENVELOPE={"sender":[],"others":[]}' "AUGMENTAGENT_INGEST_IDENTITY_CHECK=$TMP/identity-check")
expect_block "An identity claimed in the message is blocked" \
  Write file_path "$WIKI/people/claimed.md" "${ENVELOPE[@]}"
expect_allow "A person page edit the check accepts is allowed" \
  Write file_path "$WIKI/people/dana.md" "${ENVELOPE[@]}"
expect_allow "The check is only asked about person pages" \
  Write file_path "$WIKI/orgs/claimed.md" "${ENVELOPE[@]}"
expect_allow "The owner's own words are not checked" \
  Write file_path "$WIKI/people/claimed.md"
expect_block "The check does not lift the update-only limit" \
  Write file_path "$WIKI/people/new.md" "$UPDATE_ONLY" "${ENVELOPE[@]}"
run_guard Write file_path "$WIKI/people/failing.md" "${ENVELOPE[@]}" >/dev/null 2>&1; RC=$?
if [ "$RC" -eq 2 ]; then ok "A check that cannot run refuses the edit"; else bad "A check that cannot run refuses the edit" "rc=$RC"; fi

printf '\n%d ok, %d failed\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
