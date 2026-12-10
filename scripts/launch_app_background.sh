#!/usr/bin/env bash
set -euo pipefail

APP="/Applications/Bybit BTC Unified Grid Trader.app"
open -gj -a "$APP"

# macOS can activate an app during a KeepAlive relaunch despite -g/-j. Hide the
# process after its window exists; paper trading continues in the background.
for _ in {1..20}; do
    if pgrep -f "$APP/Contents/MacOS/bybit-btc-trader" >/dev/null 2>&1; then
        /usr/bin/osascript -e 'tell application "System Events" to set visible of process "Bybit BTC Unified Grid Trader" to false' >/dev/null 2>&1 || true
        exit 0
    fi
    sleep 0.25
done

exit 0
