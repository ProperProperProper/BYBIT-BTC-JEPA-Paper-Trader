# BTCUSDT Long Bot — Entry and Exit Rules

## Entry: Original Breakout Method Only

The long bot may enter only when all of these causal conditions are true on a completed 4-minute candle:

1. The close breaks above the prior Donchian high over the configured breakout lookback.
2. Current ATR is above its recent ATR regime average, confirming expansion.
3. Kaufman efficiency ratio is above the configured trend threshold.
4. The EMA direction is rising over the comparison window.
5. The close is above VWAP by the required displacement band.
6. Volume meets the required relative-volume threshold.

The order is filled on the next candle, so the signal cannot use future data or repaint.

Grid crossings, grid levels, SMA crosses, pivots, and any alternative entry mode do not authorize long entries.

## Exits: Four-Rule ATR Engine

The long bot uses one four-rule ATR14 exit blueprint. It has no pivot, reversal,
SMA, profit-lock, or dynamic exit-grid decision path.

1. A hard stop is set at 1.5 x causal ATR14 below entry.
2. The first target is 1.5 x ATR14 above entry and must clear the round-trip
   fee and slippage hurdle.
3. If the Bybit minimum-notional guard permits it, exactly 50% is exited at the
   first target. Otherwise the position is all-in/all-out.
4. After the partial fill, the remaining stop moves to entry plus round-trip
   fees plus a 0.05% buffer. A trailing stop then activates only for the
   remaining quantity and follows the highest completed 4-minute close by 1.5
   x ATR14. An invalidation exit closes 100%.

Grids remain visual target geometry only; they cannot authorize or stage an
exit. End-of-data and restart reconciliation remain enabled.

All exits are evaluated causally and use the same execution model in backtest and paper trading.
