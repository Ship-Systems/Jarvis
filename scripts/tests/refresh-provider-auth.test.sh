#!/usr/bin/env bash
# scripts/refresh-provider-auth.sh — keeps the worker-only host's provider CLI
# credentials fresh. Fake claude/codex CLIs rewrite fake credential files and a
# fake curl records the owner webhook. Asserts:
#   - a credential near expiry runs the CLI once, from an empty temp dir;
#   - a fresh credential skips the CLI; an unconfigured CLI is skipped;
#   - a credential still expired after the run, a failing CLI, a hung CLI
#     (timeout) or a missing file sends ONE owner alert per episode;
#   - the next run does not re-alert, recovery re-arms the alert, and a failed
#     delivery is retried;
#   - no token ever appears in output, logs or the alert.
set -uo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
SCRIPT="$REPO_ROOT/scripts/refresh-provider-auth.sh"
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); printf '  ok   %s\n' "$1"; }
bad() { FAIL=$((FAIL+1)); printf '  FAIL %s\n     %s\n' "$1" "${2:-}"; }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1" "expected '$3', got '$2'"; fi; }

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
BIN="$TMP/bin"; HOME_DIR="$TMP/home"; STATE="$TMP/state"; CALLS="$TMP/calls"; POSTS="$TMP/posts"
mkdir -p "$BIN" "$HOME_DIR/.claude" "$HOME_DIR/.codex"
SECRETS='fake-claude-access-SECRET fake-claude-refresh-SECRET codex-refresh-SECRET codex-id-SECRET'
now_ms() { python3 -c 'import time; print(int(time.time()*1000))'; }
HOUR=3600000

# Credential writers. Codex's access token is a JWT whose payload carries exp.
claude_cred() { # EXPIRES_AT_MS
  printf '{"claudeAiOauth":{"accessToken":"fake-claude-access-SECRET","refreshToken":"fake-claude-refresh-SECRET","expiresAt":%s}}\n' "$1" \
    > "$HOME_DIR/.claude/.credentials.json"
}
codex_cred() { # EXPIRES_AT_MS
  python3 - "$1" "$HOME_DIR/.codex/auth.json" <<'PY'
import base64, json, sys
b64 = lambda v: base64.urlsafe_b64encode(json.dumps(v).encode()).decode().rstrip('=')
jwt = '.'.join([b64({'alg': 'none'}), b64({'exp': int(sys.argv[1]) // 1000, 'sub': 'SECRETSUBJECT'}), 'SIGSECRET'])
json.dump({'tokens': {'access_token': jwt, 'refresh_token': 'codex-refresh-SECRET', 'id_token': 'codex-id-SECRET'}}, open(sys.argv[2], 'w'))
PY
}

# Fake CLIs: record the call and its working directory, then rewrite their
# credential with FAKE_<P>_NEW_EXP (unset: leave it), exit FAKE_<P>_EXIT, or
# hang when FAKE_<P>_HANG is set. They also print a token, which must not leak.
cat > "$BIN/claude" <<EOF
#!/usr/bin/env bash
echo "claude \$* cwd=\$PWD entries=\$(ls -A | wc -l | tr -d ' ')" >> "$CALLS"
echo "debug: fake-claude-access-SECRET"; echo "debug: fake-claude-access-SECRET" >&2
[ -n "\${FAKE_CLAUDE_HANG:-}" ] && exec sleep 30
if [ -n "\${FAKE_CLAUDE_NEW_EXP:-}" ]; then
  printf '{"claudeAiOauth":{"accessToken":"fake-claude-access-SECRET","refreshToken":"fake-claude-refresh-SECRET","expiresAt":%s}}\n' "\$FAKE_CLAUDE_NEW_EXP" > "\$HOME/.claude/.credentials.json"
fi
echo ok
exit "\${FAKE_CLAUDE_EXIT:-0}"
EOF
cat > "$BIN/codex" <<EOF
#!/usr/bin/env bash
echo "codex \$* cwd=\$PWD entries=\$(ls -A | wc -l | tr -d ' ')" >> "$CALLS"
echo "debug: codex-refresh-SECRET"
[ -n "\${FAKE_CODEX_NEW_EXP:-}" ] && HOME_DIR="\$HOME" codex_new_exp="\$FAKE_CODEX_NEW_EXP" python3 - <<'PY'
import base64, json, os
b64 = lambda v: base64.urlsafe_b64encode(json.dumps(v).encode()).decode().rstrip('=')
jwt = '.'.join([b64({'alg': 'none'}), b64({'exp': int(os.environ['codex_new_exp']) // 1000}), 'SIGSECRET'])
json.dump({'tokens': {'access_token': jwt, 'refresh_token': 'codex-refresh-SECRET', 'id_token': 'codex-id-SECRET'}},
          open(os.path.join(os.environ['HOME_DIR'], '.codex/auth.json'), 'w'))
PY
echo ok
exit "\${FAKE_CODEX_EXIT:-0}"
EOF
# The owner webhook (scripts/lib/notify-owner.sh posts with curl).
cat > "$BIN/curl" <<EOF
#!/usr/bin/env bash
while [ \$# -gt 0 ]; do [ "\$1" = --data ] && { printf '%s\n' "\$2" >> "$POSTS"; }; shift; done
exit "\${FAKE_CURL_EXIT:-0}"
EOF
chmod +x "$BIN/claude" "$BIN/codex" "$BIN/curl"

run() { # run the refresher once; output to $TMP/out
  : > "$CALLS"; : > "$POSTS"
  (cd "$REPO_ROOT" && env PATH="$BIN:$PATH" HOME="$HOME_DIR" XDG_STATE_HOME="$STATE" \
    DISCORD_WEBHOOK_URL=https://discord.invalid/hook \
    AUGMENTAGENT_PROVIDER_REFRESH_TIMEOUT_SECS="${TIMEOUT_SECS:-20}" \
    "$@" bash "$SCRIPT") > "$TMP/out" 2>&1
}
calls() { grep -c "^$1 " "$CALLS" | tr -d ' '; }
posts() { wc -l < "$POSTS" | tr -d ' '; }
BOTH=(CLAUDE_CLI="$BIN/claude" CODEX_CLI="$BIN/codex")

[ -f "$SCRIPT" ] || bad "scripts/refresh-provider-auth.sh exists" "missing"

echo "fresh credentials skip the CLIs:"
claude_cred $(( $(now_ms) + 6*HOUR )); codex_cred $(( $(now_ms) + 5*24*HOUR ))
run "${BOTH[@]}"; check "fresh: exit 0" "$?" 0
check "fresh: claude not run" "$(calls claude)" 0
check "fresh: codex not run" "$(calls codex)" 0
check "fresh: no alert" "$(posts)" 0

echo "near expiry runs the CLI once and refreshes:"
claude_cred $(( $(now_ms) + HOUR )); codex_cred $(( $(now_ms) + 2*HOUR ))
run "${BOTH[@]}" FAKE_CLAUDE_NEW_EXP=$(( $(now_ms) + 8*HOUR )) FAKE_CODEX_NEW_EXP=$(( $(now_ms) + 240*HOUR ))
check "refresh: exit 0" "$?" 0
check "refresh: claude run once" "$(calls claude)" 1
check "refresh: codex run once" "$(calls codex)" 1
grep -q '^claude -p Reply with the single word ok --max-turns 1 ' "$CALLS" && ok "claude: minimal prompt" || bad "claude: minimal prompt" "$(cat "$CALLS")"
grep -q '^codex exec --skip-git-repo-check .*Reply with the single word ok ' "$CALLS" && ok "codex: minimal prompt" || bad "codex: minimal prompt" "$(cat "$CALLS")"
check "CLIs run from an empty dir" "$(grep -c 'entries=0$' "$CALLS")" 2
check "CLIs never run in the repo" "$(grep -c "cwd=$REPO_ROOT" "$CALLS")" 0
check "refresh: no alert" "$(posts)" 0

echo "expired credential is refreshed too:"
claude_cred $(( $(now_ms) - 24*HOUR ))
run CLAUDE_CLI="$BIN/claude" FAKE_CLAUDE_NEW_EXP=$(( $(now_ms) + 8*HOUR ))
check "expired: claude run" "$(calls claude)" 1
check "expired: no alert after a good refresh" "$(posts)" 0

echo "an unconfigured CLI is skipped:"
claude_cred $(( $(now_ms) - HOUR ))
run CODEX_CLI="$BIN/codex"; check "codex only: exit 0" "$?" 0
check "CLAUDE_CLI unset: claude not run" "$(calls claude)" 0
check "CLAUDE_CLI unset: no alert" "$(posts)" 0

echo "still expired after the run alerts once:"
claude_cred $(( $(now_ms) - 24*HOUR )); codex_cred $(( $(now_ms) + 5*24*HOUR ))
run "${BOTH[@]}"; status=$?
check "still expired: finding exits 1" "$status" 1
check "still expired: claude run once" "$(calls claude)" 1
check "still expired: one alert" "$(posts)" 1
grep -qi 'claude' "$POSTS" && ok "alert names the provider" || bad "alert names the provider" "$(cat "$POSTS")"
grep -q 'credential-expired\|expired' "$POSTS" && ok "alert says expired" || bad "alert says expired" "$(cat "$POSTS")"
run "${BOTH[@]}"
check "second run: CLI retried" "$(calls claude)" 1
check "second run: no re-alert" "$(posts)" 0

echo "recovery re-arms the alert:"
run "${BOTH[@]}" FAKE_CLAUDE_NEW_EXP=$(( $(now_ms) + 8*HOUR ))
check "recovered: no alert" "$(posts)" 0
claude_cred $(( $(now_ms) - HOUR ))
run "${BOTH[@]}"
check "new episode: alerts again" "$(posts)" 1

echo "a failing CLI alerts, even if the file is fresh enough:"
rm -rf "$STATE"
claude_cred $(( $(now_ms) + 2*HOUR ))
run "${BOTH[@]}" FAKE_CLAUDE_EXIT=3; status=$?
check "CLI failure: exit 1" "$status" 1
check "CLI failure: one alert" "$(posts)" 1
grep -q 'exit 3' "$POSTS" && ok "alert carries the CLI exit status" || bad "alert carries the CLI exit status" "$(cat "$POSTS")"

echo "a hung CLI is killed by the timeout and alerts:"
rm -rf "$STATE"
claude_cred $(( $(now_ms) - HOUR ))
start=$(date +%s)
TIMEOUT_SECS=1 run "${BOTH[@]}" FAKE_CLAUDE_HANG=1; status=$?
check "timeout: exit 1" "$status" 1
[ $(( $(date +%s) - start )) -lt 15 ] && ok "timeout: did not wait for the CLI" || bad "timeout: did not wait for the CLI" "$(( $(date +%s) - start ))s"
check "timeout: one alert" "$(posts)" 1

echo "codex near expiry and still expiring alerts:"
rm -rf "$STATE"
claude_cred $(( $(now_ms) + 6*HOUR )); codex_cred $(( $(now_ms) + 10*60*1000 ))
run "${BOTH[@]}"; status=$?
check "codex still near expiry: exit 1" "$status" 1
check "codex: run once" "$(calls codex)" 1
check "codex: one alert" "$(posts)" 1
grep -qi 'codex' "$POSTS" && ok "codex alert names codex" || bad "codex alert names codex" "$(cat "$POSTS")"

echo "a missing credential file alerts:"
rm -rf "$STATE"; rm -f "$HOME_DIR/.claude/.credentials.json"
codex_cred $(( $(now_ms) + 5*24*HOUR ))
run "${BOTH[@]}"; status=$?
check "missing: exit 1" "$status" 1
check "missing: one alert" "$(posts)" 1

echo "a failed delivery is retried next run:"
rm -rf "$STATE"
claude_cred $(( $(now_ms) - HOUR ))
run "${BOTH[@]}" FAKE_CURL_EXIT=22
check "delivery failed: attempted" "$(posts)" 1
run "${BOTH[@]}"
check "next run: delivered" "$(posts)" 1
run "${BOTH[@]}"
check "then deduped" "$(posts)" 0

echo "tokens never leak:"
claude_cred $(( $(now_ms) - HOUR )); codex_cred $(( $(now_ms) - HOUR ))
rm -rf "$STATE"
run "${BOTH[@]}"
leaked=0
for s in $SECRETS SIGSECRET SECRETSUBJECT; do
  grep -rqF "$s" "$TMP/out" "$POSTS" "$STATE" 2>/dev/null && { leaked=1; bad "token $s leaked" "$(grep -rlF "$s" "$TMP/out" "$POSTS" "$STATE")"; }
done
[ "$leaked" = 0 ] && ok "no token in output, state or alert"

echo
echo "refresh-provider-auth: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
