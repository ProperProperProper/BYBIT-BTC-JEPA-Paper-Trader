#!/usr/bin/env bash
set -euo pipefail
umask 077

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DATA_ROOT="$HOME/Library/Application Support/Bybit BTC Unified Grid Trader"
LOG_DIR="$DATA_ROOT/jepa-research"
mkdir -p "$LOG_DIR"
log() { printf '[%s] %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >> "$LOG_DIR/health-check.log"; }
fail=0

# Do not move/delete anything outside the project or its dedicated runtime
# directory. A legacy checkout runtime is a health fault, not a reason for
# this monitor to write to Trash or any other machine location.
if [[ -d "$ROOT/.runtime" ]]; then
  log "ERROR: unexpected legacy checkout .runtime exists; manual cleanup required"
  fail=1
fi

if [[ ! -f "$ROOT/Cargo.toml" ]]; then
  log "ERROR: project manifest missing"
  exit 1
fi

APP="/Applications/Bybit BTC JEPA Paper Trader.app"
APP_BIN="$APP/Contents/MacOS/bybit-btc-trader"
SOURCE_BIN="$ROOT/target/release/bybit-btc-trader"
if [[ ! -x "$APP_BIN" || ! -f "$APP/Contents/Resources/build-id.txt" || ! -f "$APP/Contents/Resources/BUILD_INFO.txt" ]]; then
  log "ERROR: deployed app or provenance is missing"
  fail=1
elif [[ -x "$SOURCE_BIN" ]]; then
  expected="$(awk -F= '$1=="binary_sha256" {print $2}' "$APP/Contents/Resources/build-id.txt")"
  actual="$(shasum -a 256 "$SOURCE_BIN" | awk '{print $1}')"
  if [[ -z "$expected" || "$expected" != "$actual" ]]; then
    log "ERROR: deployed bundle provenance does not match release binary"
    fail=1
  else
    log "bundle provenance matches release binary"
  fi
fi

if ! launchctl print "gui/$(id -u)/com.properproper.bybit-jepa-worker" >/dev/null 2>&1; then
  # The worker is intentionally not restarted by health checks. Release/build
  # ownership must be explicit so a research process cannot race deployment.
  log "JEPA worker is not loaded; leaving it stopped for release safety"
else
  log "JEPA worker loaded"
fi

APP_BIN="/Applications/Bybit BTC JEPA Paper Trader.app/Contents/MacOS/bybit-btc-trader"
app_count="$(pgrep -f "$APP_BIN" | wc -l | tr -d ' ')"
if [[ "$app_count" -gt 1 ]]; then
  log "ERROR: duplicate paper app processes detected: $app_count"
  fail=1
elif [[ ! -x "$APP_BIN" || "$app_count" != 1 ]]; then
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

if [[ "$fail" -ne 0 ]]; then
  exit 1
fi
