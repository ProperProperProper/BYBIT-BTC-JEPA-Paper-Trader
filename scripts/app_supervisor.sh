#!/usr/bin/env bash
set -euo pipefail
umask 077

APP="/Applications/Bybit BTC JEPA Paper Trader.app"
BIN="$APP/Contents/MacOS/bybit-btc-trader"
DATA_ROOT="$HOME/Library/Application Support/Bybit BTC Unified Grid Trader"
PID_FILE="$DATA_ROOT/app.pid"
SUPERVISOR_LOCK="$DATA_ROOT/app-supervisor.lock"
mkdir -p "$DATA_ROOT"

if ! mkdir "$SUPERVISOR_LOCK" 2>/dev/null; then
    owner="$(cat "$SUPERVISOR_LOCK/pid" 2>/dev/null || true)"
    if [[ "$owner" =~ ^[0-9]+$ ]] && kill -0 "$owner" 2>/dev/null; then
        exit 0
    fi
    rm -rf "$SUPERVISOR_LOCK"
    mkdir "$SUPERVISOR_LOCK"
fi
printf '%s\n' "$$" > "$SUPERVISOR_LOCK/pid"
trap 'rm -rf "$SUPERVISOR_LOCK" 2>/dev/null || true' EXIT INT TERM

while true; do
    if [ ! -x "$BIN" ]; then
        sleep 30
        continue
    fi

    # Own the GUI process directly from launchd. Waiting on the child keeps it
    # attached to this supervisor and prevents detached-shell races, duplicate
    # LaunchServices registrations, and AppKit Abort trap: 6 failures.
    # The supervisor is the only owner of the GUI process. Record the child
    # PID for health checks and remove it only after the child has exited.
    "$BIN" >> "$DATA_ROOT/trader.log" 2>&1 &
    child_pid=$!
    printf '%s\n' "$child_pid" > "$PID_FILE"
    wait "$child_pid" || true
    if [[ "$(cat "$PID_FILE" 2>/dev/null || true)" == "$child_pid" ]]; then
        rm -f "$PID_FILE"
    fi
    sleep 2
done
