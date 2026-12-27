#!/usr/bin/env bash
# Restart the daemon when it is "active" but has stopped making progress.
# 2026-11-30: the daemon sat frozen for 40+ minutes under cgroup memory
# throttling while systemd still reported it active, so Discord dropped it.
# The daemon logs channel polls every minute; a long-silent log while the
# unit has been up longer than the limit means it is wedged.
set -euo pipefail
unit="${AUGMENTAGENT_LIVENESS_UNIT:-augmentagent.service}"
log="${AUGMENTAGENT_LIVENESS_LOG:-${XDG_STATE_HOME:-$HOME/.local/state}/augmentagent/stderr.log}"
limit="${AUGMENTAGENT_LIVENESS_STALE_SECS:-900}"
now="${AUGMENTAGENT_LIVENESS_NOW:-$(date +%s)}"

systemctl --user is-active --quiet "$unit" || exit 0
[ -f "$log" ] || exit 0
started_us="$(systemctl --user show -p ActiveEnterTimestampMonotonic --value "$unit")"
uptime_s="$(cut -d. -f1 /proc/uptime 2>/dev/null || echo 0)"
up_for=$(( uptime_s - ${started_us:-0} / 1000000 ))
[ "$up_for" -ge "$limit" ] || exit 0
mtime="$(stat -c %Y "$log" 2>/dev/null || stat -f %m "$log")"
age=$(( now - mtime ))
[ "$age" -ge "$limit" ] || exit 0
echo "augmentagent-liveness: $unit active ${up_for}s but $log silent ${age}s; restarting" >&2
# The unit's stop timeout is long so a healthy daemon can finish the owner's
# requests. A wedged one finishes nothing: give it 90 s, then kill it.
grace="${AUGMENTAGENT_LIVENESS_STOP_GRACE_SECS:-90}"
main_pid() { systemctl --user show -p MainPID --value "$unit"; }
before="$(main_pid)"
systemctl --user restart --no-block "$unit"
while [ "$grace" -gt 0 ]; do
  [ "$(main_pid)" = "$before" ] || exit 0
  sleep 1
  grace=$(( grace - 1 ))
done
[ "$(main_pid)" = "$before" ] || exit 0
echo "augmentagent-liveness: $unit did not stop; killing it" >&2
systemctl --user kill --kill-whom=main --signal=SIGKILL "$unit"
