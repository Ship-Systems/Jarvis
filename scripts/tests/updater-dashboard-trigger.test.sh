#!/usr/bin/env bash
# The updater rebuilds the dashboard (npm run build: Tailwind, then tsc) only
# when a changed file matches DASHBOARD_REBUILD_PATHS. tailwind.input.css is
# compiled into public/tailwind.css, which is not tracked, so a CSS-only change
# that skips the rebuild ships stale styles (#3534: the replay player stayed
# hidden after merge).
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf '  FAIL %s\n' "$1"; }

line=$(grep -E "^DASHBOARD_REBUILD_PATHS=" "$REPO_ROOT/scripts/check-for-updates.sh" || true)
if [ -z "$line" ]; then
  bad "check-for-updates.sh defines DASHBOARD_REBUILD_PATHS"
  echo "$PASS passed, $FAIL failed"; exit 1
fi
eval "$line"
grep -qE 'grep -qE "\$DASHBOARD_REBUILD_PATHS"' "$REPO_ROOT/scripts/check-for-updates.sh" \
  && ok "the updater gates the dashboard rebuild on DASHBOARD_REBUILD_PATHS" \
  || bad "the updater gates the dashboard rebuild on DASHBOARD_REBUILD_PATHS"

for path in src/web/routes.ts views/web/log.ejs package.json package-lock.json tsconfig.json tailwind.config.js tailwind.input.css; do
  printf '%s\n' "$path" | grep -qE "$DASHBOARD_REBUILD_PATHS" && ok "rebuilds for $path" || bad "rebuilds for $path"
done
for path in public/web.js docs/OWNER-FULL-MODE.md crates/augmentagent-cli/src/main.rs test/webLive.test.js; do
  printf '%s\n' "$path" | grep -qE "$DASHBOARD_REBUILD_PATHS" && bad "no rebuild for $path" || ok "no rebuild for $path"
done

echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
