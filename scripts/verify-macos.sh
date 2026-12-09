#!/usr/bin/env bash
# Verify that a macOS app contains the exact release executable used to bundle it.
set -euo pipefail
cd "$(dirname "$0")/.."

app_path="${1:-target/release/Bybit BTC Long Alpha Momentum Trader.app}"
bin_path="${2:-target/release/bybit-btc-trader}"
exec cargo xtask verify-macos --app "$app_path" --bin "$bin_path"
