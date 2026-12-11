# BTCUSDT Long Bot — Canonical Causal Entry and Exit

This is the authoritative specification for the BTCUSDT bot. Older entry and
exit behavior is invalid; long and short directions are symmetric where enabled.

## Execution invariants

- Only completed locally aggregated 4-minute candles produce signals or update
  the runner stop.
- A signal on candle `t` executes at the open of candle `t+1`.
- One BTCUSDT long position is permitted; duplicate or pending entries are
  ignored.
- Backtest, optimizer, replay, and paper use the same causal state machine,
  fees, sizing, rounding, and local server-order emulator.
- Paper mode is mandatory. Live-order code remains available but disabled.
- Paper emulates persistent Bybit `STOP_MARKET` and post-only `LIMIT` TP1
  orders, including fills, amend/cancel events, and restart reconciliation.

## Entry — one method only

At completed candle `t`, all six conditions and both execution gates must pass:

1. Close is above the strictly prior Donchian high.
2. ATR14 is above the recent ATR regime average.
3. Kaufman efficiency ratio exceeds its threshold.
4. EMA direction is rising over the slope window.
5. Close is above VWAP by the displacement band.
6. Volume meets the relative-volume threshold.
7. `1.5 * ATR14 >= close * (2*taker_fee + slippage_buffer)`.
8. Floored quantity is at least `0.001 BTC` at `0.001 BTC` steps.

The next-candle market entry captures the actual fill price and freezes
`entry_atr = ATR14[t]`. Grid crossings, grid levels, SMA crosses, pivots,
reversal signals, mean-reversion overrides, and unclosed candle values can
never authorize an entry.

## Exit — canonical ATR14 state machine

At fill, `stop = round_tick(entry - 1.5*entry_atr)` and
`tp1 = round_tick(entry + 1.5*entry_atr)`, using a `0.10` BTCUSDT tick.

- At least `0.002 BTC`: persistent post-only TP1 for the floored 50% tranche.
- `0.001 BTC`: TP1 for 100%; no partial order is created.
- Place the protective reduce-only STOP_MARKET immediately after entry.
- A TP1 fill immediately moves the remaining stop to the greater of its
  current value and `entry * (1 + round_trip_fees + 0.05%)`.
- Only after TP1, update once per completed 4m candle from the highest completed
  close: `max(current_stop, round_tick(close - 1.5*ATR14))`.
- A stop fill cancels TP1 and closes 100%. A single-leg TP1 fill cancels stop.
- End-of-data closes remaining quantity at the final completed close.
- Restart reconciliation restores the persisted position/order state, creates a
  missing protective stop, cancels orphaned reduce-only orders when flat, and
  never creates an entry from stale state.

There are no SMA exits, pivot/reversal exits, dynamic exit-grid orders,
profit-lock layers, or multi-step invalidation exits. Binary invalidation is a
100% close through the protective stop.
