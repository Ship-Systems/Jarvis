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
#     2. if it expires within the window (default 3 h), run the CLI's minimal
#        prompt once, under a timeout, from an empty temp dir (no repo), which
#        refreshes the file in place while the refresh token is valid;
#     3. re-read it. Still expired or expiring within 30 min, unreadable, or
#        a failed/timed-out CLI is a finding: one owner alert through
#        scripts/lib/notify-owner.sh (DISCORD_WEBHOOK_URL), deduped by a
#        marker in the state dir until the credential is healthy again.
#
# The CLIs' output is discarded and only expiry times are logged: no token
# ever reaches the log or the alert. Exit 0: healthy or nothing to do;
# exit 1: at least one finding (the unit treats that as success).
#
# Settings: AUGMENTAGENT_PROVIDER_REFRESH_WINDOW_SECS (10800),
# AUGMENTAGENT_PROVIDER_REFRESH_MIN_SECS (1800),
# AUGMENTAGENT_PROVIDER_REFRESH_TIMEOUT_SECS (180). Credential paths follow
# the CLIs: ${CLAUDE_CONFIG_DIR:-~/.claude}/.credentials.json and
# ${CODEX_HOME:-~/.codex}/auth.json.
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
  local before after now cli_status=0 problem="" work

  before=$(expiry "$provider" "$file")
  now=$(now_ms)
  case "$before" in
    apikey) log "$provider: API-key login, nothing to refresh"; rm -f "$marker"; return 0 ;;
    *[!0-9]*) log "$provider: credential $before; running the CLI" ;;
    *)
      if [ "$before" -gt $(( now + WINDOW_SECS * 1000 )) ]; then
        log "$provider: fresh until $(iso "$before")"; rm -f "$marker"; return 0
      fi
      log "$provider: expires $(iso "$before"), within $(( WINDOW_SECS / 60 )) min; running the CLI" ;;
  esac

  work=$(mktemp -d "${TMPDIR:-/tmp}/provider-auth-refresh.XXXXXX") || { log "$provider: no temp dir"; return 1; }
  (cd "$work" && with_timeout "$TIMEOUT_SECS" "$cli" "$@" </dev/null >/dev/null 2>&1)
  cli_status=$?
  rm -rf "$work"

  after=$(expiry "$provider" "$file")
  now=$(now_ms)
  if [ "$cli_status" -eq 124 ]; then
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

  if [ -z "$problem" ]; then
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
  notify_owner "Autoship worker host $host ($(id -un 2>/dev/null)): $provider login could not be refreshed — $problem. Autoship native runs fail readiness (native-provider:$provider:credential-expired) until it is. Fix: as that user, run \`$fix\`."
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
