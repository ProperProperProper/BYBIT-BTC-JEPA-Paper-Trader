#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DATA_ROOT="$HOME/Library/Application Support/Bybit BTC Unified Grid Trader"
LOG_DIR="$DATA_ROOT/jepa-research"
mkdir -p "$LOG_DIR"
log() { printf '[%s] %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >> "$LOG_DIR/health-check.log"; }

# Remove only the exact legacy checkout runtime if it ever reappears.
if [[ -d "$ROOT/.runtime" ]]; then
  mv "$ROOT/.runtime" "$HOME/.Trash/BYBIT-BTC-legacy-runtime-health-$(date +%s)"
  log "moved legacy checkout .runtime out of project scope"
fi

if [[ ! -f "$ROOT/Cargo.toml" ]]; then
  log "ERROR: project manifest missing"
  exit 1
fi

if ! launchctl print "gui/$(id -u)/com.properproper.bybit-jepa-worker" >/dev/null 2>&1; then
  log "JEPA worker was not loaded; requesting launchd restart"
  launchctl kickstart -k "gui/$(id -u)/com.properproper.bybit-jepa-worker" 2>/dev/null || true
else
  log "JEPA worker loaded"
fi

APP_BIN="/Applications/Bybit BTC JEPA Paper Trader.app/Contents/MacOS/bybit-btc-trader"
if [[ ! -x "$APP_BIN" ]] || ! pgrep -f "$APP_BIN" >/dev/null 2>&1; then
  log "paper app missing or stopped; requesting app supervisor restart"
  launchctl kickstart -k "gui/$(id -u)/com.properproper.bybit-btc-app" 2>/dev/null || true
else
  log "paper app running"
fi

if rg -q 'PAPER_ONLY: bool = false|LIVE_MIRROR_ENABLED: bool = true' "$ROOT/crates/data/src/bybit.rs"; then
  log "ERROR: live-order safety constants changed"
  exit 1
fi

if [[ -n "$(git -C "$ROOT" status --short)" ]]; then
  log "tracked project changes detected; JEPA/Codex worker will review and sync them"
else
  log "project checkout clean"
fi
