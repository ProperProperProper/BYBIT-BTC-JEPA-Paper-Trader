#!/usr/bin/env bash
set -euo pipefail

APP="/Applications/Bybit BTC JEPA Paper Trader.app"
BIN="$APP/Contents/MacOS/bybit-btc-trader"

while true; do
    if ! pgrep -f "$BIN" >/dev/null 2>&1; then
        "$(cd "$(dirname "$0")" && pwd)/launch_app_background.sh" 2>/dev/null || true
    fi
    sleep 30
done
