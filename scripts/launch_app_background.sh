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
    pgrep -f "$EXEC" | head -n 1 > "$PID_FILE"
    exit 0
fi

# Start through LaunchServices so AppKit owns the application lifecycle. A
# detached direct executable can initialize successfully and then disappear
# without leaving a reliable GUI process for the supervisor to monitor.
if [ ! -x "$EXEC" ]; then
    echo "paper app executable is missing: $EXEC" >&2
    exit 1
fi
/usr/bin/open -a "$APP"
for _ in {1..80}; do
    if ps -axo command= | awk -v executable="$EXEC" 'index($0, executable) > 0 { found=1 } END { exit(found ? 0 : 1) }'; then
        pgrep -f "$EXEC" | head -n 1 > "$PID_FILE"
        exit 0
    fi
    sleep 0.25
done
echo "paper app failed to start: $EXEC" >&2
exit 1
