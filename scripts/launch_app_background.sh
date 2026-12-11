#!/usr/bin/env bash
set -euo pipefail

APP="/Applications/Bybit BTC JEPA Paper Trader.app"
EXEC="$APP/Contents/MacOS/bybit-btc-trader"
DATA_ROOT="$HOME/Library/Application Support/Bybit BTC Unified Grid Trader"
LAUNCH_LOCK="$DATA_ROOT/app-launch.lock"
PID_FILE="$DATA_ROOT/app.pid"

mkdir -p "$DATA_ROOT"
if [[ -d "$LAUNCH_LOCK" ]]; then
    owner="$(cat "$LAUNCH_LOCK/pid" 2>/dev/null || true)"
    if [[ ! "$owner" =~ ^[0-9]+$ ]] || ! kill -0 "$owner" 2>/dev/null; then
        rm -rf "$LAUNCH_LOCK"
    fi
fi
if ! mkdir "$LAUNCH_LOCK" 2>/dev/null; then
    # Another supervisor/manual launch is already starting the app. Returning
    # here prevents concurrent AppKit registrations from racing.
    exit 0
fi
trap 'rmdir "$LAUNCH_LOCK" 2>/dev/null || true' EXIT

if ps -axo command= | awk -v executable="$EXEC" 'index($0, executable) > 0 { found=1 } END { exit(found ? 0 : 1) }'; then
    exit 0
fi

# Start the verified executable directly in the background. This avoids a
# LaunchServices/AppKit registration race and does not activate the window or
# require System Events automation permission.
if [ ! -x "$EXEC" ]; then
    echo "paper app executable is missing: $EXEC" >&2
    exit 1
fi
nohup "$EXEC" >> "$DATA_ROOT/trader.log" 2>&1 &
printf '%s\n' "$!" > "$PID_FILE"
for _ in {1..80}; do
    if ps -axo command= | awk -v executable="$EXEC" 'index($0, executable) > 0 { found=1 } END { exit(found ? 0 : 1) }'; then
        exit 0
    fi
    sleep 0.25
done
echo "paper app failed to start: $EXEC" >&2
exit 1
