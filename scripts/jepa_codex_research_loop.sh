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

  researcher_prompt="Inspect the five-day BTCUSDT backtest evidence and propose materially different entry/exit hypotheses. Do not edit files. Write a concise research report to /tmp/bybit-jepa-research.md. Include causal indicators, expected failure modes, and tests required."
  auditor_prompt="Audit this repository's strategy, backtest/paper parity, fees, slippage, and causality for the current research cycle. Do not edit files. Write concrete findings and required fixes to /tmp/bybit-jepa-audit.md."
  if [[ -n "$MODEL" ]]; then
    codex -C "$ROOT" -m "$MODEL" -s read-only exec --skip-git-repo-check "$researcher_prompt" > /tmp/bybit-jepa-research.md
    codex -C "$ROOT" -m "$MODEL" -s read-only exec --skip-git-repo-check "$auditor_prompt" > /tmp/bybit-jepa-audit.md
  else
    codex -C "$ROOT" -s read-only exec --skip-git-repo-check "$researcher_prompt" > /tmp/bybit-jepa-research.md
    codex -C "$ROOT" -s read-only exec --skip-git-repo-check "$auditor_prompt" > /tmp/bybit-jepa-audit.md
  fi
  prompt="$prompt\n\nIndependent JEPA research report:\n$(cat /tmp/bybit-jepa-research.md 2>/dev/null || true)\n\nIndependent parity audit:\n$(cat /tmp/bybit-jepa-audit.md 2>/dev/null || true)"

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
