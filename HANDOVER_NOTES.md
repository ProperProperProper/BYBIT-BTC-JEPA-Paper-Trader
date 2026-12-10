# Long bot handover notes

## 2026-12-10: no-promotion audit

- The latest optimizer completed its full 200,000-candidate budget; it did not crash.
- The authoritative local store contained 2,720 BTCUSDT 1-minute candles through 03:20 UTC, enough for the required 12-hour scored window (about 180 completed 4-minute candles) plus warmup.
- Candle integrity checks found no duplicate timestamps, invalid OHLCV rows, or gaps in the current 4-minute series.
- No new strategy was promoted because the full long entry conjunction produced zero usable signals in the latest 12-hour scored window; the prior retained result was one losing trade (-5.4332%).
- Gate diagnostics identified the conjunction of Donchian breakout, ATR regime, efficiency, EMA direction, VWAP displacement, and volume as too selective for that market segment. This is evidence for further research, not permission to remove documented gates.
- The optimizer previously discarded zero-trade results silently. Commit `093f8e7` now preserves the completed audit result and improves randomized candidate mixing, while leaving the entry rules and positive-return promotion gate unchanged.
- No profitable candidate has yet been proven on the current 12-hour data. Do not promote or enable paper trading until a deterministic positive net result is produced with fees and slippage and then reviewed.
- A corrected read-only sensitivity replay tested 20,000 unique candidates across the documented ranges: 915 generated at least one signal, but 0 were positive after fees/slippage. This confirms the current window/strategy combination is unprofitable, rather than being blocked by a hidden drawdown gate.

## Next validation

1. Rebuild/restart the long app from the current commit.
2. Run one fresh 4-minute, 12-hour, 200,000-candidate cycle.
3. Confirm the chart/database records the result even if it has zero trades.
4. Only promote a candidate after the shared backtest/paper parity checks and positive net PnL validation pass.
