# Long bot handover notes

## 2026-12-10: no-promotion audit

- The latest optimizer completed its full 200,000-candidate budget; it did not crash.
- The authoritative local store must contain five days of BTCUSDT 1-minute candles plus real indicator warmup before a scored cycle is accepted.
- Candle integrity checks found no duplicate timestamps, invalid OHLCV rows, or gaps in the current 4-minute series.
- Canonical paper promotion requires a matching qualified result and evidence gate. The staged BTC path additionally requires untouched OOS evidence with at least 20 campaigns, positive return, PF >= 1, DD <= 20%, and exact paper-executor compatibility.
- Gate diagnostics identified the conjunction of Donchian breakout, ATR regime, efficiency, EMA direction, VWAP displacement, and volume as too selective for that market segment. This is evidence for further research, not permission to remove documented gates.
- The optimizer previously discarded zero-trade results silently. Commit `093f8e7` now preserves the completed audit result and improves randomized candidate mixing. Staged grid and equation results are persisted as research evidence and cannot be projected into canonical paper parameters.
- Do not activate a paper strategy until the exact executor/configuration that produced the deterministic positive result is available in paper mode with five days of data, fees, and slippage.
- A corrected read-only sensitivity replay tested 20,000 unique candidates across the documented ranges: 915 generated at least one signal, but 0 were positive after fees/slippage. This confirms the current window/strategy combination is unprofitable, rather than being blocked by a hidden drawdown gate.

## Next validation

1. Rebuild/restart the long app from the current commit.
2. Run one fresh 4-minute, five-day, 200,000-candidate cycle.
3. Confirm the chart/database records the result even if it has zero trades.
4. Only promote a candidate after the shared backtest/paper parity checks and positive net PnL validation pass.
