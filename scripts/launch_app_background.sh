#!/usr/bin/env bash
set -euo pipefail

APP="/Applications/Bybit BTC JEPA Paper Trader.app"
open -gj -a "$APP"

# `open -gj` launches without activating the app. Do not use AppleScript/System
# Events to hide it afterward: that would require macOS Automation permission
# unrelated to paper trading and can produce a user-facing security prompt.
for _ in {1..20}; do
    if pgrep -f "$APP/Contents/MacOS/bybit-btc-trader" >/dev/null 2>&1; then
        exit 0
    fi
    sleep 0.25
done

exit 0
