# Adaptive Exit Engine — Completed Design Record

## Scope and invariants

This record describes the implemented BTCUSDT long-only exit path in this
repository. It is not a future multi-direction plan.

- Bybit BTCUSDT linear perpetual only.
- Local paper trading only: `PAPER_ONLY=true` and
  `LIVE_MIRROR_ENABLED=false`.
- One open BTCUSDT position maximum.
- Signals and trailing updates use completed locally aggregated 4m candles;
  forming candles cannot repaint decisions.
- Real persisted Bybit 1m data is used to build the 4m series.
- Backtest and optimization score the trailing five days plus real indicator
  warmup; warmup does not create trades or count in results.
- Paper and backtest use the same causal order/fill model and taker-fee
  assumptions.

## Implemented exit state machine

At entry, causal ATR14 determines a 1.5 ATR hard stop and first target. When
quantity is large enough for the Bybit lot step, the engine can fill a single
guarded 50% TP1 reduction. The remaining quantity then moves to fee-covered
breakeven plus the configured buffer and trails from the highest completed 4m
close by 1.5 ATR. A hard stop, invalidation, end-of-data close, or restart
reconciliation closes the remaining position as required. Low-quantity positions
use the valid whole-position path when a partial quantity cannot meet exchange
constraints.

Target-grid geometry may be persisted for charting and position-state
compatibility, but grid crossings, pivots, SMA crosses, reversal signals, and
mean-reversion logic are not independent exit authorities.

## Parity status

The shared paper-order engine is used by paper execution and causal backtest
paths. Persisted fills include quantity, fees, margin release, and exit reason;
restart reconciliation prevents a completed partial stage from firing again.
The live adapter accepts only a future explicitly enabled mirror mode and is not
called by the current application.

## Validation record

The relevant validation commands are:

```text
cargo fmt --all -- --check
cargo test --workspace --no-fail-fast
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace --release
```

Runtime data-integrity checks still belong to the specific persisted research
run being reviewed: candle completeness, the five-day scored boundary, paper vs
backtest ledger reconciliation, and any weak-sample limitation. Code validation
must not be presented as a profitability guarantee.
