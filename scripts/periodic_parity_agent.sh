#!/usr/bin/env bash
set -euo pipefail
umask 077

REPO="/Users/local.local/Projects/BYBIT-BTC-Unified-Grid-Trader"
DATA_ROOT="$HOME/Library/Application Support/Bybit BTC Unified Grid Trader"
LOCK="$DATA_ROOT/periodic-parity-agent.lock"
LOG="$DATA_ROOT/periodic-parity-agent.log"
PROMPT="$REPO/.codex-periodic-parity-prompt.txt"

mkdir -p "$DATA_ROOT"
if ! mkdir "$LOCK" 2>/dev/null; then
    exit 0
fi
trap 'rmdir "$LOCK" 2>/dev/null || true' EXIT

if ! /bin/test -x /Users/local.local/.local/bin/codex; then
    printf '[%s] Codex CLI unavailable; audit skipped\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" >> "$LOG"
    exit 0
fi

{
    printf '\n[%s] periodic parity agent started\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    /Users/local.local/.local/bin/codex exec \
        --cd "$REPO" \
        --approve-for-me \
        --sandbox workspace-write \
        --output-last-message "$DATA_ROOT/periodic-parity-last-result.txt" \
        "$(/bin/cat "$PROMPT")"
    printf '[%s] periodic parity agent finished\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
} >> "$LOG" 2>&1
