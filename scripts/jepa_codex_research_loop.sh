#!/usr/bin/env bash
set -euo pipefail

# Autonomous research worker. It may change strategy/code, but every iteration
# must leave a tested, paper-only build and an auditable git commit.
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MODEL="${CODEX_MODEL:-gpt-5.6}"
ROUNDS="${JEPA_CODEX_ROUNDS:-1}"

cd "$ROOT"

for ((round=1; round<=ROUNDS; round++)); do
  evidence="$(cargo run --quiet --bin bybit-btc-trader -- research-summary 2>/dev/null || true)"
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

  codex exec -C "$ROOT" --model "$MODEL" --sandbox danger-full-access \
    --ask-for-approval never --dangerously-bypass-approvals-and-sandbox \
    --skip-git-repo-check "$prompt"

  cargo fmt --all
  cargo test --workspace
  cargo build --release --bin bybit-btc-trader
  git diff --check
  git status --short
done
