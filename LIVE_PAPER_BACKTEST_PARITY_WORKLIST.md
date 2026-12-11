# Paper / Backtest Parity Worklist

This is the current audit record for the BTCUSDT-only, long-only paper engine. It
describes the implementation as it exists in this repository; it is not a
profitability claim or a live-trading approval.

## Current production contract

- Symbol: Bybit `BTCUSDT` linear perpetual only.
- Mode: paper only. `PAPER_ONLY=true` and `LIVE_MIRROR_ENABLED=false`.
- Direction: long-only. No short candidates, positions, reversals, labels, or
  promotion decisions are part of the active product path.
- Interval: one local 4-minute aggregate built from persisted real 1-minute
  Bybit candles.
- Window: the complete trailing five scored days plus real indicator warmup;
  the forming aggregate is excluded. Any report from a shorter window is stale
  and cannot qualify evidence.
- Entry: a completed-candle long signal is persisted and can fill only in the
  next 4-minute bucket using the first valid Bybit ask.
- Management: one position maximum. ATR14 stop/target, one guarded 50% scale-out,
  fee-covered breakeven, completed-close trailing, and binary invalidation are
  the only exit decisions.
- Restart: paper state, pending entry, position snapshot, fills, and last acted
  candle are persisted in SQLite.

## Verified in source and focused tests

1. Paper and replay use the fixed 11x isolated accounting constants and Bybit
   taker-fee model.
2. Signals are causal and execute no earlier than the next aggregate bucket.
3. The forming 4-minute bucket is excluded from decisions and scored results.
4. Intrabar replay preserves the first stop/target trigger price when persisted
   1-minute data is available.
5. Partial-exit rounding, released margin, fee allocation, and remaining
   position state are persisted.
6. Persisted BBO uses ask for long buys and bid for long sells; unavailable real
   data fails closed instead of becoming synthetic BTC data.
7. ATR14 stop/target values are calculated once from completed candles at entry
   and persisted with the position; they never drift during management.
8. Candidate generation and promotion are long-only and interval-locked to 4m.
9. The app enforces canonical `BTCUSDT`/`PAPER`/`4m`/long-only config when an
   older runtime file is loaded.
10. A file lock prevents duplicate paper runners.

## Remaining validation work

- Persist and compare a complete per-candle paper-vs-replay ledger covering
  signal time, fill price, quantity, fees, exit reason, and balance.
- Add an interrupted-versus-uninterrupted restart replay test using the same
  persisted 1-minute sequence.
- Emit a machine-readable data-integrity report with missing minutes, duplicate
  timestamps, repaired gaps, warmup range, and scored range for every research
  cycle.
- Keep historical audit rows, but ensure legacy short rows can never be loaded
  into active config, charts, paper state, or promotion.

## Audit artifact APIs

The shared strategy crate now exposes `ExecutionLedgerRow` and
`execution_ledger()` for deterministic JSON/SQLite export of every canonical
trade fill, including signal/eligible-fill timestamps, quote-side fields,
quantity, fee allocation, funding, exit reason, balance, and remaining
position. It also exposes `DataIntegrityReport` and
`inspect_one_minute_source()`, which fail closed on duplicate or missing
one-minute timestamps and record warmup/scored boundaries and forming-bucket
exclusion. These APIs are intentionally shared by paper and replay callers;
they do not authorize promotion or live execution.

The canonical model default is now 4 minutes. Legacy persisted values are still
normalized and rejected from active production evidence.

## Safety conclusion

The application is paper-only and the live order adapter remains hard-disabled.

JEPA audit safeguard: its online learner is updated only with completed
transitions `(previous, current)`; it receives no next-candle target at signal
time. Promotion requires at least one completed profitable trade and zero
losing trades. This minimum rule is not a robustness claim; five-day replay,
chronological validation, a never-reused final holdout, nearby-parameter checks,
and cost sensitivity remain mandatory.
Backtest results are research evidence until the ledger/restart/data-integrity
checks above are complete. No result is a live-trading authorization.
