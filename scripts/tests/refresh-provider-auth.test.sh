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
#   - a login the provider rejected (an auth refusal in reasoner-cooldowns.json,
#     lapsed or not) runs the CLI although the local expiry looks fine, and only
#     the CLI exiting 0 settles it, once per recorded refusal;
#   - quota, network and unsupported-model failures are not login failures;
#   - no token or CLI output ever appears in output, logs, state or the alert.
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
# hang when FAKE_<P>_HANG is set. They also print a token, which must not leak,
# and FAKE_<P>_ERR on stderr.
cat > "$BIN/claude" <<EOF
#!/usr/bin/env bash
echo "claude \$* cwd=\$PWD entries=\$(ls -A | wc -l | tr -d ' ')" >> "$CALLS"
echo "debug: fake-claude-access-SECRET"; echo "debug: fake-claude-access-SECRET" >&2
[ -n "\${FAKE_CLAUDE_ERR:-}" ] && printf '%s\n' "\$FAKE_CLAUDE_ERR" >&2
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
[ -n "\${FAKE_CODEX_ERR:-}" ] && printf '%s\n' "\$FAKE_CODEX_ERR" >&2
[ -n "\${FAKE_CODEX_HANG:-}" ] && exec sleep 30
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

# --- the provider rejects a login whose local expiry still looks fine ---
# latch PROVIDER REASON UNTIL_OFFSET_SECS [FILE]: one reasoner-cooldowns.json
# entry, in the shape cooldown.rs writes.
latch() {
  mkdir -p "$STATE/augmentagent"
  python3 - "${4:-$STATE/augmentagent/reasoner-cooldowns.json}" "$1" "$2" "$3" <<'PY'
import datetime, json, sys
path, provider, reason, offset = sys.argv[1:]
until = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=int(offset))
json.dump({provider: {'until': until.isoformat().replace('+00:00', 'Z'), 'reason': reason}}, open(path, 'w'))
PY
}
REJECTED='codex unavailable: unexpected status 401: Provided authentication token is expired. Please try signing in again.'
AUTH_ERR='ERROR: unexpected status 401 Unauthorized: Please try signing in again. OUTPUTSECRET'
fresh_logins() {
  rm -rf "$STATE"
  claude_cred $(( $(now_ms) + 6*HOUR )); codex_cred $(( $(now_ms) + 5*24*HOUR ))
}

echo "a rejected login runs the CLI although the expiry looks fine:"
fresh_logins; latch codex "$REJECTED" 300
run "${BOTH[@]}"; check "rejected, CLI works: exit 0" "$?" 0
check "rejected: codex run once" "$(calls codex)" 1
check "rejected: claude left alone" "$(calls claude)" 0
check "rejected, CLI works: no alert" "$(posts)" 0
run "${BOTH[@]}"
check "the settled refusal is not probed again" "$(calls codex)" 0
latch codex "$REJECTED" 900
run "${BOTH[@]}"
check "a newer refusal is probed" "$(calls codex)" 1

echo "a lapsed latch still counts (it lasts 10 min, the job runs every 2 h):"
fresh_logins; latch codex "$REJECTED" -5400
run "${BOTH[@]}" FAKE_CODEX_EXIT=1 FAKE_CODEX_ERR="$AUTH_ERR"; status=$?
check "rejected and CLI refused: exit 1" "$status" 1
check "rejected and CLI refused: one alert" "$(posts)" 1
grep -q 'codex login' "$POSTS" && ok "alert says how to sign in" || bad "alert says how to sign in" "$(cat "$POSTS")"
grep -q 'rejected' "$POSTS" && ok "alert says the provider rejected it" || bad "alert says the provider rejected it" "$(cat "$POSTS")"
grep -q 'credential-expired' "$POSTS" && bad "alert does not claim the token expired" "$(cat "$POSTS")" || ok "alert does not claim the token expired"
run "${BOTH[@]}" FAKE_CODEX_EXIT=1 FAKE_CODEX_ERR="$AUTH_ERR"
check "still rejected: CLI retried" "$(calls codex)" 1
check "still rejected: no re-alert" "$(posts)" 0

echo "the episode outlives its cooldown entry until the CLI works:"
latch codex 'codex unavailable: connection reset by peer' 60
run "${BOTH[@]}" FAKE_CODEX_EXIT=1 FAKE_CODEX_ERR="$AUTH_ERR"
check "entry overwritten: CLI retried" "$(calls codex)" 1
check "entry overwritten: no re-alert" "$(posts)" 0
rm -f "$STATE/augmentagent/reasoner-cooldowns.json"
run "${BOTH[@]}"; check "signed in again: exit 0" "$?" 0
check "signed in again: proved once" "$(calls codex)" 1
run "${BOTH[@]}"; check "then left alone" "$(calls codex)" 0
latch codex "$REJECTED" 300
run "${BOTH[@]}" FAKE_CODEX_EXIT=1 FAKE_CODEX_ERR="$AUTH_ERR"
check "a new rejection alerts again" "$(posts)" 1

echo "a rejected login whose CLI hangs or fails unexplained is not proven:"
fresh_logins; latch codex "$REJECTED" 300
run "${BOTH[@]}" FAKE_CODEX_EXIT=3; check "unexplained failure: one alert" "$(posts)" 1
fresh_logins; latch codex "$REJECTED" 300
TIMEOUT_SECS=1 run "${BOTH[@]}" FAKE_CODEX_HANG=1; check "timeout: one alert" "$(posts)" 1

echo "claude rejections count too:"
fresh_logins; latch claude 'claude unavailable: Failed to authenticate: OAuth session expired and could not be refreshed' -60
run "${BOTH[@]}" FAKE_CLAUDE_EXIT=1 FAKE_CLAUDE_ERR='Please run /login'
check "claude rejected: run once" "$(calls claude)" 1
check "claude rejected: codex left alone" "$(calls codex)" 0
check "claude rejected: one alert" "$(posts)" 1

echo "a 401 with no other auth wording counts:"
fresh_logins; latch codex 'codex unavailable: unexpected status 401: synthetic' 300
run "${BOTH[@]}"; check "bare 401: codex run" "$(calls codex)" 1

echo "cooldowns that are not login refusals leave a fresh login alone:"
for reason in 'codex rate limit: You have hit your usage limit. Sign in again later.' \
  'codex unavailable: stream disconnected before completion' 'codex timed out after 180s' \
  "codex unavailable: unrecognised: The model is not supported" 'unrecognised failures (not latched)' \
  'codex unavailable: unexpected status 503: request id 401'; do
  fresh_logins; latch codex "$reason" 300
  run "${BOTH[@]}"; check "exit 0, CLI not run, no alert: $reason" "$?/$(calls codex)/$(posts)" 0/0/0
done
for body in 'not json' '[]' '{"codex":1}' '{"codex":{"reason":"codex unavailable: unauthorized"}}'; do
  fresh_logins; mkdir -p "$STATE/augmentagent"; printf '%s' "$body" > "$STATE/augmentagent/reasoner-cooldowns.json"
  run "${BOTH[@]}"; check "unusable cooldown file ignored: $body" "$?/$(calls codex)/$(posts)" 0/0/0
done

echo "AUGMENTAGENT_COOLDOWN_FILE is honoured, as in cooldown.rs:"
fresh_logins; latch codex "$REJECTED" 300 "$TMP/other-cooldowns.json"
run "${BOTH[@]}" AUGMENTAGENT_COOLDOWN_FILE="$TMP/other-cooldowns.json"
check "override read" "$(calls codex)" 1

echo "a CLI failure that is not about the login does not alert, and proves nothing:"
for err in "ERROR: The 'synthetic-model' model is not supported when using Codex with a ChatGPT account." \
  'The model `synthetic` does not exist or you do not have access to it.' \
  "You've hit your usage limit. Try again later." \
  'exceeded retry limit, last status: 429 Too Many Requests' \
  'stream disconnected before completion: error sending request' \
  'unexpected status 503 Service Unavailable'; do
  fresh_logins; latch codex "$REJECTED" 300
  run "${BOTH[@]}" FAKE_CODEX_EXIT=1 FAKE_CODEX_ERR="$err"
  check "rejected earlier, no alert: $err" "$?/$(calls codex)/$(posts)" 0/1/0
  run "${BOTH[@]}" FAKE_CODEX_EXIT=1 FAKE_CODEX_ERR="$AUTH_ERR"
  check "  and the next run still checks" "$(calls codex)/$(posts)" 1/1
done
fresh_logins; claude_cred $(( $(now_ms) + 2*HOUR ))
run "${BOTH[@]}" FAKE_CLAUDE_EXIT=1 FAKE_CLAUDE_ERR="There's an issue with the selected model (synthetic). It may not exist or you may not have access to it."
check "near expiry, unsupported default model: no alert" "$(calls claude)/$(posts)" 1/0
fresh_logins; latch codex "$REJECTED" 300
run "${BOTH[@]}" FAKE_CODEX_EXIT=1 FAKE_CODEX_ERR='stream disconnected before completion: unexpected status 401 Unauthorized'
check "a 401 inside a network error is a login failure" "$(posts)" 1
fresh_logins; claude_cred $(( $(now_ms) - HOUR ))
run "${BOTH[@]}" FAKE_CLAUDE_EXIT=1 FAKE_CLAUDE_ERR='connection refused'
check "an expired token alerts whatever the CLI said" "$(posts)" 1

echo "an API-key login is only checked after a rejection:"
fresh_logins; printf '{"OPENAI_API_KEY":"codex-id-SECRET"}' > "$HOME_DIR/.codex/auth.json"
run "${BOTH[@]}"; check "api key: codex not run" "$(calls codex)" 0
latch codex "$REJECTED" 300
run "${BOTH[@]}" FAKE_CODEX_EXIT=1 FAKE_CODEX_ERR="$AUTH_ERR"
check "api key rejected: one alert" "$(calls codex)/$(posts)" 1/1

echo "the wording lists match turn_failure.rs:"
drift=$(python3 - "$REPO_ROOT/crates/augmentagent-channel-core/src/turn_failure.rs" "$SCRIPT" <<'PY'
import re, sys
rust, script = open(sys.argv[1]).read(), open(sys.argv[2]).read()
def words(text): return set(re.findall(r'"([^"\n]+)"', re.sub(r'(?m)^\s*(//|#).*$', '', text)))
for name in ('Quota', 'Auth', 'Transport'):
    want = re.search(r'\(FailureClass::%s, &\[(.*?)\n    \]\)' % name, rust, re.S)
    have = re.search(r'(?m)^%s = \[(.*?)^\]' % name.upper(), script, re.S)
    if not want or not have: print(name, 'list not found'); continue
    diff = words(want[1]) ^ words(have[1])
    if diff: print(name, sorted(diff))
PY
)
check "no drift" "$drift" ""

echo "tokens never leak:"
claude_cred $(( $(now_ms) - HOUR )); codex_cred $(( $(now_ms) - HOUR ))
rm -rf "$STATE"
latch codex "$REJECTED REASONSECRET" 300; mkdir -p "$TMP/tmp"
run "${BOTH[@]}" TMPDIR="$TMP/tmp" FAKE_CODEX_EXIT=1 FAKE_CODEX_ERR="$AUTH_ERR"
rm -f "$STATE/augmentagent/reasoner-cooldowns.json" # its reason is the fixture's own text
check "captured CLI output is removed" "$(ls -A "$TMP/tmp" | wc -l | tr -d ' ')" 0
leaked=0
for s in $SECRETS SIGSECRET SECRETSUBJECT OUTPUTSECRET REASONSECRET; do
  grep -rqF "$s" "$TMP/out" "$POSTS" "$STATE" 2>/dev/null && { leaked=1; bad "token $s leaked" "$(grep -rlF "$s" "$TMP/out" "$POSTS" "$STATE")"; }
done
[ "$leaked" = 0 ] && ok "no token in output, state or alert"

echo
echo "refresh-provider-auth: $PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
