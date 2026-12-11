# BYBIT-BTC-Unified-Grid-Trader — hard rules

## Scope

- This repository is the only project in scope.
- The instrument is exclusively Bybit `BTCUSDT` USDT perpetual.
- No external-market or external-project state is part of the active product.

## Execution safety

- Paper-only is mandatory: `PAPER_ONLY=true` and `LIVE_MIRROR_ENABLED=false`.
- Live order placement is disabled until explicitly authorized by the user.
- At most one BTCUSDT position or pending entry exists at a time.
- Canonical paper and backtest share signal, order-state, sizing, fee,
  slippage, and restart-reconciliation logic. Research-only grid/equation
  replays cannot activate through the canonical paper configuration.
- Real Bybit data only. WebSocket is preferred; REST is for backfill/recovery.
- Events are persisted before they can drive a decision. Missing or stale data
  fails closed.

## Data and time

- The strategy interval is exactly `4m`, locally aggregated from persisted real
  Bybit `1m` candles.
- Backtest and optimization score only the trailing five completed days, with
  real warmup candles before the scored boundary.
- The forming 4m bucket is never used for a signal or scored result.
- Signals are evaluated only at completed-candle close and execute no earlier
  than the next candle.

## Entry contract

The only entry is the shared causal breakout contract: prior Donchian breakout,
ATR expansion, efficiency, EMA direction, VWAP displacement, volume
confirmation, fee/slippage hurdle, and quantity floor. Long and short conditions
are symmetric where enabled by the current configuration.

The production paper entry is the shared causal breakout contract. Grid entries,
grid crossings, grid regimes, SMA crosses, pivots, reversals, mean-reversion
overrides, and after-the-fact signals are not production entry mechanisms. They
may be evaluated by the isolated staged research runner, but that result must
not be projected into an ordinary `StrategyParams` paper config.

## Exit and state contract

The shared paper order engine is the only exit authority. It creates a
directionally symmetric protective stop/target bracket from completed-candle
ATR and the actual fill, applies tick/quantity rounding and costs, resolves an
intrabar stop/target collision conservatively, cancels the opposing order after
an exit, persists every fill, and reconciles state after restart.

## JEPA

JEPA is local and deterministic. It observes completed candle transitions,
maintains bounded market-state features and 1/3/6-candle forecasts, and reports
regime and uncertainty for research. It cannot place orders, call internet
research, create an independent execution path, or use future data at signal
time. Proposals must pass the shared causal replay before paper use.

Canonical paper promotion requires a matching qualified result and evidence
gate. BTC staged OOS additionally requires at least 20 campaigns, positive
return, profit factor at least 1, drawdown at most 20%, baseline improvement,
and exact paper-executor compatibility. A structurally different research
winner is retained as evidence and rejected at the paper boundary.

## Build and hygiene

- Keep all project code, tests, workflows, docs, and scripts in this repository.
- Never commit API keys, secrets, account identifiers, or runtime databases.
- Run `cargo fmt --all -- --check`, `cargo test --workspace`,
  `cargo clippy --workspace --all-targets -- -D warnings`, and `git diff --check`
  before a release build.
- Do not deploy or restart an app unless the bundle records the exact release
  binary identity and only one supervised app instance is running.
