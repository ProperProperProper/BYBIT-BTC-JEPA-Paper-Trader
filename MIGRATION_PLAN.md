# Documentation of the BTCUSDT strategy migration

This file records the completed migration audit for this repository. It is not
an active deletion checklist.

## Current product boundary

- Project: `BYBIT-BTC-Unified-Grid-Trader` only.
- Instrument: Bybit `BTCUSDT` linear perpetual.
- Direction: the configured BTCUSDT direction; long and short use the same
  causal contract and are never paired or reversed while a position is open.
- Interval: one locally aggregated `4m` strategy series from persisted real
  Bybit `1m` candles.
- Execution: causal completed-candle signals, next-candle paper fills, one
  position, isolated 11x accounting, and shared paper/backtest order semantics.
- Safety: `PAPER_ONLY=true` and `LIVE_MIRROR_ENABLED=false`.

## What the audit established

The active strategy path is the original causal breakout: prior-candle Donchian
breakout, ATR expansion, efficiency ratio, EMA direction, VWAP displacement,
volume confirmation, fee/slippage hurdle, and quantity floor. Grid levels, SMA
crosses, pivots, JEPA/AI masks, prompts, and internet research do not authorize
entries.

The active exit path is the shared ATR14 paper-order state machine: directional
stop/target bracket, conservative collision ordering, cancellation, end-of-data
handling, and restart reconciliation. Grid crossings are not independent signal
or exit triggers.

The canonical optimizer uses the same causal replay contract as paper
execution, searches the fixed 4m interval, scores the trailing five days plus
indicator warmup, and promotes only an exact paper-compatible result that
passes its evidence gate. The BTC staged path additionally requires untouched
OOS evidence with at least 20 campaigns, positive return, PF >= 1, DD <= 20%,
and strict baseline improvement. A cleared or unqualified research store does
not authorize paper entry.

## Intentionally retained compatibility code

The following are retained because the desktop shell and tests still use them:

- `app/src/app/btc_account.rs`: the BTC-specific application boundary over the
  broker model and local paper account types.
- `crates/broker/src/demo.rs`: local paper-account presentation behavior; it is
  not a live execution path.
- `crates/broker/src/sample.rs` and `crates/data/src/sample.rs`: library/UI
  fixtures and generic test support only; they are not used by the BTC
  production market-data or strategy path.
- `tr_broker::BrokerClient`: retained behind the explicitly disabled live
  adapter for optional future reconciliation/order support.

These are compatibility surfaces, not alternate strategy authorities. Removing
them would require a separate type-boundary refactor and is not necessary for
the current BTCUSDT application to run correctly.

## Validation commands

From the repository root:

```text
cargo fmt --all -- --check
cargo test --workspace --no-fail-fast
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace --release
```

For a macOS deployment, close the installed app first, build the release binary,
run `./scripts/bundle-macos.sh`, verify the bundle with
`cargo xtask verify-macos`, copy it to
`/Applications/Bybit BTC Unified Grid Trader.app`, and verify the
installed bundle again.

## Evidence limitation

Build/test validation does not prove profitability or live-trading readiness.
The current application remains paper-only. Historical paper/backtest
reconciliation counts and out-of-sample performance claims must be obtained from
the persisted runtime ledger for a specific research run; this document makes
no unsupported performance claim.
