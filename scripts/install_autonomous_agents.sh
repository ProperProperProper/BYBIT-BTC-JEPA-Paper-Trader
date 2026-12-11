#!/usr/bin/env bash
set -euo pipefail
umask 077
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
AGENTS="$HOME/Library/LaunchAgents"
mkdir -p "$AGENTS"
chmod +x "$ROOT/scripts/launch_app_background.sh"
chmod +x "$ROOT/scripts/app_supervisor.sh"
chmod +x "$ROOT/scripts/half_hour_health_check.sh"
UID_NOW="$(id -u)"

cat > "$AGENTS/com.properproper.bybit-btc-app.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>com.properproper.bybit-btc-app</string>
<key>ProgramArguments</key><array><string>$ROOT/scripts/app_supervisor.sh</string></array>
<key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ProcessType</key><string>Background</string>
<key>ThrottleInterval</key><integer>30</integer>
</dict></plist>
EOF

cat > "$AGENTS/com.properproper.bybit-jepa-worker.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>com.properproper.bybit-jepa-worker</string>
<key>ProgramArguments</key><array><string>$ROOT/scripts/jepa_codex_research_loop.sh</string></array>
<key>EnvironmentVariables</key><dict><key>JEPA_CODEX_ROUNDS</key><string>999999</string><key>PATH</key><string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string></dict>
<key>WorkingDirectory</key><string>$ROOT</string>
<key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ProcessType</key><string>Background</string>
<key>ThrottleInterval</key><integer>30</integer>
<key>StandardOutPath</key><string>$HOME/Library/Application Support/Bybit BTC Unified Grid Trader/jepa-research/launchd.out.log</string>
<key>StandardErrorPath</key><string>$HOME/Library/Application Support/Bybit BTC Unified Grid Trader/jepa-research/launchd.err.log</string>
</dict></plist>
EOF

cat > "$AGENTS/com.properproper.bybit-health-check.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>com.properproper.bybit-health-check</string>
<key>ProgramArguments</key><array><string>$ROOT/scripts/half_hour_health_check.sh</string></array>
<key>StartInterval</key><integer>1800</integer>
<key>RunAtLoad</key><true/><key>ProcessType</key><string>Background</string>
<key>ThrottleInterval</key><integer>30</integer>
</dict></plist>
EOF

launchctl bootout "gui/$UID_NOW/com.properproper.bybit-jepa-worker" 2>/dev/null || true
launchctl bootout "gui/$UID_NOW/com.properproper.bybit-btc-app" 2>/dev/null || true
launchctl bootout "gui/$UID_NOW/com.properproper.bybit-health-check" 2>/dev/null || true
launchctl bootstrap "gui/$UID_NOW" "$AGENTS/com.properproper.bybit-jepa-worker.plist"
launchctl bootstrap "gui/$UID_NOW" "$AGENTS/com.properproper.bybit-health-check.plist"
cat > "$AGENTS/com.properproper.bybit-btc-app.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>com.properproper.bybit-btc-app</string>
<key>ProgramArguments</key><array><string>$ROOT/scripts/app_supervisor.sh</string></array>
<key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ProcessType</key><string>Background</string>
</dict></plist>
EOF
launchctl kickstart -k "gui/$UID_NOW/com.properproper.bybit-jepa-worker"
launchctl kickstart -k "gui/$UID_NOW/com.properproper.bybit-btc-app"
echo "Autonomous app and JEPA/Codex agents installed and started."
