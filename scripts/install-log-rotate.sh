#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
label="com.augmentagent.log-rotate"
plist="$HOME/Library/LaunchAgents/$label.plist"

if [ "$(uname -s)" != Darwin ]; then
  echo "Linux systemd housekeeping timer already runs log rotation" >&2
  exit 0
fi

binary="$repo_root/target/release/augmentagent"
[ -x "$binary" ] || { echo "release binary missing: $binary" >&2; exit 1; }

source "$repo_root/scripts/lib/launchd-install.sh"
launch_path="$(launchd_service_path)" || exit 1
log_dir="$HOME/Library/Logs/augmentagent"
mkdir -p "$(dirname "$plist")" "$log_dir"
candidate="$(launchd_candidate "$plist")" || exit 1

root_xml="$(launchd_xml_escape "$repo_root")"
binary_xml="$(launchd_xml_escape "$binary")"
home_xml="$(launchd_xml_escape "$HOME")"
path_xml="$(launchd_xml_escape "$launch_path")"
log_xml="$(launchd_xml_escape "$log_dir")"

cat > "$candidate" <<PLIST_EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>$label</string>
  <key>WorkingDirectory</key><string>$root_xml</string>
  <key>ProgramArguments</key><array>
    <string>$binary_xml</string><string>log-rotate</string>
  </array>
  <key>EnvironmentVariables</key><dict>
    <key>HOME</key><string>$home_xml</string>
    <key>PATH</key><string>$path_xml</string>
  </dict>
  <key>StartCalendarInterval</key>
  <dict><key>Hour</key><integer>3</integer><key>Minute</key><integer>0</integer></dict>
  <key>StandardOutPath</key><string>$log_xml/log-rotate.log</string>
  <key>StandardErrorPath</key><string>$log_xml/log-rotate.log</string>
</dict>
</plist>
PLIST_EOF

launchd_install "$label" "$plist" "$candidate" false
echo "Installed $label; logs: $log_dir/log-rotate.log" >&2
