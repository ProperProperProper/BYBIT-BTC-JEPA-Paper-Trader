# Backtest / Optimizer / Paper Parity Contracts

This note documents read-only regression contracts. It does not change execution
behavior.

- Signals are generated from completed aggregate candles only.
- A signal on candle `N` may execute no earlier than the open of candle `N+1`.
- The still-forming aggregate bucket is excluded from research and paper signal
  decisions.
- The current production configuration is explicitly long-only (`LONG_ONLY=true`).
  Candidate generation, promotion, paper execution, and chart rendering must all
  remain long-only. Legacy short rows are ignored and must not re-enter the active
  strategy path.
- The canonical strategy interval is 4 minutes, derived from persisted 1-minute
  Bybit candles.
- Replay trigger exits use the same marketable fill-impact and taker-fee model as
  paper execution; TP1 must not be modeled as a maker-like limit fill.
- One-minute evidence is rejected when timestamps are duplicated, missing, off
  the minute grid, or when the scored range is empty/reversed. Legacy rows without
  a persisted completed-candle signal timestamp are not reconstructed for promotion.

The regression tests are in
`crates/strategy/tests/parity_regressions.rs` and cover next-candle timing,
forming-bucket exclusion, and the current long-only optimizer/promotion contract.
