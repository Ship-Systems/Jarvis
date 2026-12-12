#!/usr/bin/env bash
set -euo pipefail

label="com.augmentagent.log-rotate"
plist="$HOME/Library/LaunchAgents/$label.plist"

if [ "$(uname -s)" != Darwin ]; then
  echo "Linux systemd housekeeping timer already runs log rotation" >&2
  exit 0
fi

domain="gui/$(id -u)"
if launchctl print "$domain/$label" >/dev/null 2>&1; then
  launchctl bootout "$domain/$label"
fi
rm -f "$plist"
echo "Removed $label" >&2
