#!/usr/bin/env bash
set -euo pipefail

# Autonomous research worker. It may change strategy/code, but every iteration
# must leave a tested, paper-only build and an auditable git commit.
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MODEL="${CODEX_MODEL:-}"
ROUNDS="${JEPA_CODEX_ROUNDS:-1}"

cd "$ROOT"

for ((round=1; round<=ROUNDS; round++)); do
  evidence="$(git log -8 --oneline; git status --short)"
  prompt=$(cat <<EOF
You are the autonomous quantitative-strategy engineer for this repository.
Work only in $ROOT. This is BTCUSDT paper research; never enable live order
placement, expose credentials, or add Yahoo/internet data dependencies.

Review the current five-day completed-candle backtest evidence below. You may
change the strategy itself: entry indicators, gates, exit logic, and their
parameters. Do not blindly preserve the current strategy. Generate and test
research hypotheses against real cached Bybit candles. Backtest, paper, and
future live execution must share the same causal state machine and cost model.

Required for every hypothesis:
- no lookahead; signal only on completed candles, fill next candle;
- full continuous five-day replay with warmup, fees and slippage;
- compare in-sample, validation, and untouched final results;
- reject weak/unstable candidates (fewer than 20 trades is weak evidence);
- run nearby-parameter and cost-sensitivity checks;
- add or update tests for every changed behavior.

If a different strategy wins, implement it in the shared strategy module,
wire all backtest/paper paths to it, update documentation, run the full test
suite, and commit the change. Do not merely report a suggestion.

Current evidence:
$evidence
EOF
)

  if [[ -n "$MODEL" ]]; then
    codex -C "$ROOT" -m "$MODEL" -s danger-full-access --dangerously-bypass-approvals-and-sandbox \
      exec --skip-git-repo-check "$prompt"
  else
    codex -C "$ROOT" -s danger-full-access --dangerously-bypass-approvals-and-sandbox \
      exec --skip-git-repo-check "$prompt"
  fi

  cargo fmt --all
  cargo test --workspace
  cargo build --release --bin bybit-btc-trader
  git diff --check
  git push origin "$(git branch --show-current)"
  pkill -f '/Applications/Bybit BTC Unified Grid Trader.app/Contents/MacOS/bybit-btc-trader' || true
  ditto 'target/release/Bybit BTC Unified Grid Trader.app' '/Applications/Bybit BTC Unified Grid Trader.app'
  open '/Applications/Bybit BTC Unified Grid Trader.app'
  git status --short
done
