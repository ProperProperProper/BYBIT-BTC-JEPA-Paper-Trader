# Backtest / Optimizer / Paper Parity Contracts

This note documents read-only regression contracts. It does not change execution
behavior.

- Signals are generated from completed aggregate candles only.
- A signal on candle `N` may execute no earlier than the open of candle `N+1`.
- The still-forming aggregate bucket is excluded from research and paper signal
  decisions.
- The current production configuration is explicitly long-only (`LONG_ONLY=true`).
  Optimizer candidate generation may still produce both long and short candidates,
  but paper promotion/execution must not be described as short-enabled while this
  constant remains true.
- The canonical strategy interval is 4 minutes, derived from persisted 1-minute
  Bybit candles.

The regression tests are in
`crates/strategy/tests/parity_regressions.rs` and cover next-candle timing,
forming-bucket exclusion, and the current long-only optimizer/promotion contract.
