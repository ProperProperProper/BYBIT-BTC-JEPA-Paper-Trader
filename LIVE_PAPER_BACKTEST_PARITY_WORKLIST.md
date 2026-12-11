# BTCUSDT paper/backtest parity contract

This is the current audit contract for the single BTCUSDT project. It is not a
profitability claim or live-trading approval.

## Fixed production scope

- Symbol: Bybit `BTCUSDT` linear perpetual only.
- Execution: local paper trading only; live order placement and mirroring are disabled.
- Interval: exactly `4m`, aggregated locally from persisted real Bybit `1m` candles.
- Data window: the trailing five completed days plus real indicator warmup. The
  forming aggregate is excluded from signals and scoring.
- Position: at most one open long or short position; no same-candle re-entry.
- Data transport: WebSocket-first, REST only for backfill and recovery; events are
  persisted before they can drive decisions.

## Shared causal strategy

Backtest and paper call the same signal and execution modules. Signals are
evaluated only at a completed 4m close and, when valid, fill at the next candle
open/first valid execution quote with the same fees, slippage, quantity rounding,
and tick rounding.

Entries are causal breakout hypotheses: prior Donchian breakout, ATR expansion,
efficiency, EMA direction, VWAP displacement, volume confirmation, and a
fee/slippage hurdle. Grid crossings, grid levels, SMA crosses, pivots, reversal
overrides, and after-the-fact signals cannot create an entry.

Exits use the shared order state machine and are directionally symmetric. The
active bracket is fixed from the completed signal candle and actual fill. Stop
and target collisions resolve conservatively, the opposing order is cancelled
after a fill, and end-of-data/restart reconciliation is recorded.

## JEPA behaviour

JEPA is local, deterministic, causal research telemetry. It observes completed
candle transitions, builds bounded market-state features, and reports 1/3/6
candle latent forecasts, regime, and uncertainty. It cannot place orders, call
external research, bypass the shared strategy, or use future candles at signal
time. Any research proposal must be replayed through the same causal engine
before it can become the paper configuration.

## Evidence requirements

Every run must retain its run id, exact scored start/end, warmup boundary,
source row counts, forming-bucket exclusion, fee/slippage settings, candidate
count, parameters, ledger, and completion status. A selected candidate receives
one continuous chronological replay over the full five-day scored window; fold
curves must not be presented as a substitute for that replay.

Canonical promotion requires a matching paper executor/configuration and its
evidence gate. The BTC staged path additionally requires at least 20 untouched
OOS campaigns, positive return, profit factor >= 1, drawdown <= 20%, and strict
baseline improvement. Structurally different grid/equation research remains
research-only until the paper adapter is exact. Trade count, drawdown, holdout
and cost-sensitivity metrics remain visible telemetry and are not silently
omitted.

## Safety status

The project remains paper-only. Missing, stale, duplicated, gapped, or
non-finite source data fails closed. Runtime state and research evidence remain
persistent under the configured BTC project data directory.
