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

    # A supervisor can be bootstrapped while LaunchServices still owns an
    # already-running GUI instance (for example after a manual `open -a`).
    # Never create a second AppKit process; wait for the existing exact binary
    # to exit and then take ownership of the next restart.
    existing_pid="$(ps -axo pid=,command= | awk -v executable="$BIN" '
        index($0, executable) {
            pid=$1
            sub(/^[[:space:]]*[0-9]+[[:space:]]+/, "")
            if ($0 == executable && !found) { print pid; found=1 }
        }
    ')"
    if [[ "$existing_pid" =~ ^[0-9]+$ ]] && [[ "$existing_pid" != "$$" ]]; then
        printf '[%s] supervisor found existing app pid %s; waiting instead of duplicating it\n' \
            "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$existing_pid" >> "$DATA_ROOT/trader.log"
        printf '%s\n' "$existing_pid" > "$PID_FILE"
        while kill -0 "$existing_pid" 2>/dev/null; do
            sleep 2
        done
        continue
    fi

    # The GUI may have been launched manually after a previous supervisor
    # exited. Remove a stale PID before taking ownership of the next process.
    rm -f "$PID_FILE"

    # Own the GUI process directly from launchd. Waiting on the child keeps it
    # attached to this supervisor and prevents detached-shell races, duplicate
    # LaunchServices registrations, and AppKit Abort trap: 6 failures.
    # The supervisor is the only owner of the GUI process. Record the child
    # PID for health checks and remove it only after the child has exited.
    "$BIN" >> "$DATA_ROOT/trader.log" 2>&1 &
    child_pid=$!
    printf '[%s] supervisor started app pid %s\n' \
        "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$child_pid" >> "$DATA_ROOT/trader.log"
    printf '%s\n' "$child_pid" > "$PID_FILE"
    wait "$child_pid" || true
    if [[ "$(cat "$PID_FILE" 2>/dev/null || true)" == "$child_pid" ]]; then
        rm -f "$PID_FILE"
    fi
    printf '[%s] app pid %s exited; supervisor restarting after delay\n' \
        "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$child_pid" >> "$DATA_ROOT/trader.log"
    sleep 2
done
