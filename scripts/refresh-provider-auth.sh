#!/usr/bin/env bash
# Keep the worker-only host's provider CLI logins fresh, and tell the owner
# once when one cannot be refreshed.
#
#   scripts/refresh-provider-auth.sh
#
# Native VMs are seeded from the host's ~/.claude/.credentials.json and
# ~/.codex/auth.json with refresh_auth false: they never refresh or write
# back. A worker-only host never runs the CLIs itself, so nothing refreshed
# those files and readiness turned into native-provider:*:credential-expired
# (2026-12). This job, run every 2 h by augmentagent-provider-auth-refresh
# (install-autoship-worker-host.sh), does what an interactive user would:
#
#   For each of claude / codex whose CLI is configured (CLAUDE_CLI /
#   CODEX_CLI, from autoship-worker.env):
#     1. read the access-token expiry the way native_readiness.rs does
#        (claude: claudeAiOauth.expiresAt ms; codex: JWT exp of
#        tokens.access_token; an OPENAI_API_KEY login has nothing to refresh);
#     2. look for a login the provider rejected before that expiry: an auth
#        refusal Jarvis recorded in reasoner-cooldowns.json. The latch lasts
#        10 min and this job runs every 2 h, so a lapsed entry counts; it
#        stays in the file until a call succeeds or fails differently;
#     3. if the token expires within the window (default 3 h) or was rejected,
#        run the CLI's minimal prompt once, under a timeout, from an empty
#        temp dir (no repo), which refreshes the file in place while the
#        refresh token is valid;
#     4. re-read it. Still expired or expiring within 30 min, unreadable, or
#        a failed/timed-out CLI is a finding: one owner alert through
#        scripts/lib/notify-owner.sh (DISCORD_WEBHOOK_URL), deduped by a
#        marker in the state dir until the credential is healthy again.
#
# A rejection is settled only by the CLI exiting 0, and is then not probed
# again until Jarvis records a newer one. Until then it is retried every run,
# even if the cooldown entry is gone. A CLI that failed on quota, the network
# or an unsupported model is no login failure (a CLI's default model can be
# unsupported for an account whose login is fine): no alert for that alone,
# retried next run.
#
# The CLIs' output is read once from a private temp file, to classify a
# failure, and removed. Only expiry times and fixed words are logged: no token,
# CLI output or recorded reason reaches the log or the alert. Exit 0: healthy,
# nothing to do, or inconclusive; exit 1: at least one finding (the unit
# treats that as success).
#
# Settings: AUGMENTAGENT_PROVIDER_REFRESH_WINDOW_SECS (10800),
# AUGMENTAGENT_PROVIDER_REFRESH_MIN_SECS (1800),
# AUGMENTAGENT_PROVIDER_REFRESH_TIMEOUT_SECS (180). Credential paths follow
# the CLIs: ${CLAUDE_CONFIG_DIR:-~/.claude}/.credentials.json and
# ${CODEX_HOME:-~/.codex}/auth.json. AUGMENTAGENT_COOLDOWN_FILE overrides the
# cooldown file, as in cooldown.rs.
set -uo pipefail
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"

WINDOW_SECS="${AUGMENTAGENT_PROVIDER_REFRESH_WINDOW_SECS:-10800}"
MIN_SECS="${AUGMENTAGENT_PROVIDER_REFRESH_MIN_SECS:-1800}"
TIMEOUT_SECS="${AUGMENTAGENT_PROVIDER_REFRESH_TIMEOUT_SECS:-180}"
for value in "$WINDOW_SECS" "$MIN_SECS" "$TIMEOUT_SECS"; do
  case "$value" in ''|*[!0-9]*) echo "refresh-provider-auth: invalid numeric setting '$value'" >&2; exit 2 ;; esac
done
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/augmentagent"
mkdir -p "$STATE_DIR"
COOLDOWN_FILE="${AUGMENTAGENT_COOLDOWN_FILE:-$STATE_DIR/reasoner-cooldowns.json}"
WORK=""
trap '[ -z "$WORK" ] || rm -rf "$WORK"' EXIT

export NOTIFY_OWNER_PREFIX="🔑"
if [ -f "$REPO_ROOT/scripts/lib/notify-owner.sh" ]; then
  # shellcheck source=lib/notify-owner.sh
  . "$REPO_ROOT/scripts/lib/notify-owner.sh"
else
  notify_owner() { return 2; }
fi

stamp() { date -u +%Y-%m-%dT%H:%M:%SZ; }
log() { printf '%s [provider-auth-refresh] %s\n' "$(stamp)" "$*"; }
now_ms() { echo $(( $(date +%s) * 1000 )); }
# GNU date takes -d @SECS; BSD date (macOS) takes -r SECS.
iso() { date -u -d "@$(( $1 / 1000 ))" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || date -u -r "$(( $1 / 1000 ))" +%Y-%m-%dT%H:%M:%SZ; }

# expiry PROVIDER FILE -> prints the access-token expiry in ms, or one of
# missing | invalid | unknown | apikey. Prints nothing else from the file.
expiry() {
  python3 -I - "$1" "$2" <<'PY' 2>/dev/null || echo invalid
import base64, json, os, sys
provider, path = sys.argv[1], sys.argv[2]
if not os.path.lexists(path):
    print('missing'); sys.exit()
try:
    with open(path, 'rb') as f:
        data = f.read(1024 * 1024 + 1)
    value = json.loads(data) if len(data) <= 1024 * 1024 else None
except Exception:
    value = None
if not isinstance(value, dict):
    print('invalid'); sys.exit()
def text(*keys):
    v = value
    for k in keys:
        v = v.get(k) if isinstance(v, dict) else None
    return v if isinstance(v, str) and v.strip() else None
if provider == 'codex':
    if text('OPENAI_API_KEY'):
        print('apikey'); sys.exit()
    token = text('tokens', 'access_token') or ''
    parts = token.split('.')
    exp = None
    if len(parts) == 3:
        try:
            payload = json.loads(base64.urlsafe_b64decode(parts[1] + '=' * (-len(parts[1]) % 4)))
            exp = payload.get('exp') if isinstance(payload, dict) else None
        except Exception:
            exp = None
    ms = exp * 1000 if isinstance(exp, int) and not isinstance(exp, bool) else None
else:
    oauth = value.get('claudeAiOauth')
    exp = oauth.get('expiresAt') if isinstance(oauth, dict) else None
    ms = exp if isinstance(exp, int) and not isinstance(exp, bool) else None
print(ms if ms is not None else 'unknown')
PY
}

# failure_text rejection PROVIDER FILE -> prints the id (its `until`) of the auth
#   refusal recorded for PROVIDER in the cooldown file, or nothing.
# failure_text cli FILE -> prints why the CLI failed: login | quota | network |
#   model | unknown.
# Prints nothing else from either file. QUOTA, AUTH and TRANSPORT are the rows
# of turn_failure.rs, in its order; the test fails if they drift.
failure_text() {
  python3 -I - "$@" <<'PY' 2>/dev/null
import json, os, re, sys
QUOTA = [
    "usage limit",
    "rate limit",
    "rate_limit",
    "too many requests",
    "insufficient_quota",
    "resource_exhausted",
    "payment required",
    "quota exceeded",
    "quota exhausted",
    "exceeded your current quota",
    "check your plan and billing",
    "usage not included",
    "usage_not_included",
    "upgrade to plus",
    "out of credits",
    "spend cap",
]
AUTH = [
    "unauthorized",
    "forbidden",
    "not logged in",
    "failed to authenticate",
    "could not be refreshed",
    "run /login",
    "oauth",
    "invalid api key",
    "incorrect api key",
    "invalid_api_key",
    "access token",
    "refresh token",
    "authentication token",
    "authentication session",
    "token expired",
    "token has expired",
    "token is expired",
    "token_expired",
    "token data",
    "auth is missing",
    "auth is not configured",
    "sign in again",
    "signing in again",
    "log in again",
    "deactivated",
]
TRANSPORT = [
    "stream disconnected",
    "connection failed",
    "connection refused",
    "connection reset",
    "connection closed",
    "error sending request",
    "error while reading the server response",
    "exceeded retry limit",
    "timed out",
    "dns error",
    "failed to lookup address",
    "network is unreachable",
    "no route to host",
    "upstream connect error",
    "internal server error",
    "bad gateway",
    "service unavailable",
    "gateway timeout",
    "temporarily unavailable",
    "overloaded",
    "at capacity",
    "high demand",
    "access blocked by cloudflare",
]
# The provider answered about the model, so it accepted the login.
MODEL = [
    "model is not supported",
    "model_not_found",
    "issue with the selected model",
    "does not exist or you do not have access",
]
def has(needles, text):
    return any(n in text for n in needles)
def rejected(text):
    return re.search(r'unexpected status 401\b', text) or has(AUTH, text)
LIMIT = 1024 * 1024
if sys.argv[1] == 'rejection':
    provider, path = sys.argv[2:]
    with open(path, 'rb') as f:
        data = f.read(LIMIT + 1)
    entry = json.loads(data).get(provider) if len(data) <= LIMIT else None
    until, reason = entry['until'], entry['reason'].lower()
    # ReasonerError::Unavailable; a quota refusal reads "<provider> rate limit:".
    if (reason.startswith(provider + ' unavailable: ') and not has(QUOTA, reason)
            and rejected(reason) and re.fullmatch(r'[0-9TZ:.+-]{1,64}', until)):
        print(until)
else:
    with open(sys.argv[2], 'rb') as f:
        f.seek(max(0, os.fstat(f.fileno()).st_size - LIMIT))
        text = f.read(LIMIT).decode('utf-8', 'replace').lower()
    if has(MODEL, text): print('model')
    elif has(QUOTA, text): print('quota')
    elif rejected(text): print('login')
    elif has(TRANSPORT, text) or re.search(r'(unexpected|last) status:? 5\d\d\b', text): print('network')
    else: print('unknown')
PY
}

# Run "$@" with a timeout. GNU timeout on Linux; perl's alarm elsewhere
# (macOS has no timeout(1)). Prints nothing; returns the command's status,
# 124 on timeout.
with_timeout() {
  local secs="$1"; shift
  if command -v timeout >/dev/null 2>&1; then
    timeout --kill-after=10 "$secs" "$@"
  else
    perl -e '
      my $secs = shift; my $pid = fork; die unless defined $pid;
      if (!$pid) { setpgrp(0, 0); exec @ARGV or exit 127 }
      local $SIG{ALRM} = sub { kill "KILL", -$pid; waitpid $pid, 0; exit 124 };
      alarm $secs; waitpid $pid, 0; exit($? & 127 ? 128 + ($? & 127) : $? >> 8);
    ' "$secs" "$@"
  fi
}

findings=0

# refresh PROVIDER CLI CREDENTIAL_FILE PROMPT_ARGS...
refresh() {
  local provider="$1" cli="$2" file="$3"; shift 3
  local marker="$STATE_DIR/provider-auth-refresh-alerted-$provider"
  # An unsettled rejection, and the last recorded refusal a working CLI settled.
  local pending="$STATE_DIR/provider-auth-refresh-rejected-$provider"
  local settled="$STATE_DIR/provider-auth-refresh-settled-$provider"
  local before after now cli_status=0 problem="" cause="" refusal rejected=0

  before=$(expiry "$provider" "$file")
  now=$(now_ms)
  refusal=$(failure_text rejection "$provider" "$COOLDOWN_FILE")
  if [ -n "$refusal" ] && [ "$refusal" != "$(cat "$settled" 2>/dev/null)" ]; then : > "$pending"; fi
  if [ -e "$pending" ]; then
    rejected=1
    log "$provider: the provider rejected this login; running the CLI whatever its expiry"
  else case "$before" in
    apikey) log "$provider: API-key login, nothing to refresh"; rm -f "$marker"; return 0 ;;
    *[!0-9]*) log "$provider: credential $before; running the CLI" ;;
    *)
      if [ "$before" -gt $(( now + WINDOW_SECS * 1000 )) ]; then
        log "$provider: fresh until $(iso "$before")"; rm -f "$marker"; return 0
      fi
      log "$provider: expires $(iso "$before"), within $(( WINDOW_SECS / 60 )) min; running the CLI" ;;
  esac; fi

  if ! { WORK=$(mktemp -d "${TMPDIR:-/tmp}/provider-auth-refresh.XXXXXX") && mkdir "$WORK/cwd"; }; then
    log "$provider: no temp dir"; return 1
  fi
  (cd "$WORK/cwd" && with_timeout "$TIMEOUT_SECS" "$cli" "$@" </dev/null >"$WORK/output" 2>&1)
  cli_status=$?
  [ "$cli_status" -eq 0 ] || cause=$(failure_text cli "$WORK/output")
  rm -rf "$WORK"; WORK=""

  after=$(expiry "$provider" "$file")
  now=$(now_ms)
  case "$cause" in
    quota|network|model) log "$provider: the CLI failed (exit $cli_status) on $cause, not on the login" ;;
    *) cause="" ;;
  esac
  if [ -n "$cause" ]; then
    : # says nothing against the login; the expiry below still can
  elif [ "$cli_status" -eq 124 ]; then
    problem="the $provider CLI timed out after ${TIMEOUT_SECS}s"
  elif [ "$cli_status" -ne 0 ]; then
    problem="the $provider CLI failed (exit $cli_status)"
  fi
  case "$after" in
    apikey) ;;
    *[!0-9]*) problem="${problem:+$problem; }credential $after" ;;
    *)
      if [ "$after" -le "$now" ]; then
        problem="${problem:+$problem; }credential-expired since $(iso "$after")"
      elif [ "$after" -le $(( now + MIN_SECS * 1000 )) ]; then
        problem="${problem:+$problem; }credential still expires $(iso "$after")"
      fi ;;
  esac

  if [ -z "$problem" ] && [ -n "$cause" ]; then
    # Not proof either: a rejection stays pending and an alert stays sent.
    log "$provider: inconclusive; checking again next run"
    return 0
  fi
  if [ -z "$problem" ]; then
    [ -z "$refusal" ] || printf '%s\n' "$refusal" > "$settled"
    rm -f "$pending"
    case "$after" in *[!0-9]*) log "$provider: ok ($after)" ;; *) log "$provider: ok, expires $(iso "$after")" ;; esac
    rm -f "$marker"
    return 0
  fi

  findings=$((findings + 1))
  log "$provider: NOT REFRESHED: $problem"
  if [ -e "$marker" ]; then
    log "$provider: owner already alerted ($(cat "$marker" 2>/dev/null)); not re-alerting"
    return 0
  fi
  local host; host=$(hostname 2>/dev/null || echo worker-host)
  local fix="claude, then /login"; [ "$provider" = codex ] && fix="codex login"
  local effect="Autoship native runs fail readiness (native-provider:$provider:credential-expired) until it is."
  if [ "$rejected" = 1 ]; then
    problem="the provider rejected it, and $problem"
    effect="Autoship calls to $provider keep failing until it is, even if its expiry date looks fine."
  fi
  notify_owner "Autoship worker host $host ($(id -un 2>/dev/null)): $provider login could not be refreshed — $problem. $effect Fix: as that user, run \`$fix\`."
  case $? in
    0) log "$provider: owner alerted"; stamp > "$marker" ;;
    2) log "$provider: no owner notify route configured (DISCORD_WEBHOOK_URL); not retrying"; stamp > "$marker" ;;
    *) log "$provider: owner alert delivery failed; retrying next run" ;;
  esac
}

if [ -n "${CLAUDE_CLI:-}" ]; then
  refresh claude "$CLAUDE_CLI" "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/.credentials.json" \
    -p "Reply with the single word ok" --max-turns 1
else
  log "claude: CLAUDE_CLI not configured; skipped"
fi
if [ -n "${CODEX_CLI:-}" ]; then
  refresh codex "$CODEX_CLI" "${CODEX_HOME:-$HOME/.codex}/auth.json" \
    exec --skip-git-repo-check --sandbox read-only "Reply with the single word ok"
else
  log "codex: CODEX_CLI not configured; skipped"
fi

[ "$findings" -eq 0 ]
