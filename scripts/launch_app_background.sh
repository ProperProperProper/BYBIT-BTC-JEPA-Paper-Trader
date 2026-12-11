#!/usr/bin/env bash
set -euo pipefail

APP="/Applications/Bybit BTC JEPA Paper Trader.app"
EXEC="$APP/Contents/MacOS/bybit-btc-trader"

# Launch Services can retain a stale bundle record after an in-place rebuild
# and report kLSNoExecutableErr even when the bundle executable is present.
# Prefer Launch Services, then use the verified executable as a hidden
# background fallback so paper supervision can recover without UI automation.
open -gj -a "$APP" 2>/dev/null || true

# `open -gj` launches without activating the app. Do not use AppleScript/System
# Events to hide it afterward: that would require macOS Automation permission
# unrelated to paper trading and can produce a user-facing security prompt.
for _ in {1..20}; do
    if pgrep -f "$EXEC" >/dev/null 2>&1; then
        exit 0
    fi
    sleep 0.25
done

if [ -x "$EXEC" ]; then
    nohup "$EXEC" >/dev/null 2>&1 &
else
    echo "paper app executable is missing: $EXEC" >&2
    exit 1
fi

for _ in {1..20}; do
    if pgrep -f "$EXEC" >/dev/null 2>&1; then
        exit 0
    fi
    sleep 0.25
done

echo "paper app failed to start: $EXEC" >&2
exit 1
