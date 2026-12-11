#!/usr/bin/env bash
set -euo pipefail

APP="/Applications/Bybit BTC JEPA Paper Trader.app"
BIN="$APP/Contents/MacOS/bybit-btc-trader"
DATA_ROOT="$HOME/Library/Application Support/Bybit BTC Unified Grid Trader"
mkdir -p "$DATA_ROOT"

while true; do
    if [ ! -x "$BIN" ]; then
        sleep 30
        continue
    fi

    # Own the GUI process directly from launchd. Waiting on the child keeps it
    # attached to this supervisor and prevents detached-shell races, duplicate
    # LaunchServices registrations, and AppKit Abort trap: 6 failures.
    "$BIN" >> "$DATA_ROOT/trader.log" 2>&1 || true
    sleep 2
done
