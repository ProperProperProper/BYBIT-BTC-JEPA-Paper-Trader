# BTCUSDT Entry Strategy

The Long project has exactly one entry method: `OriginalBreakout`.

It evaluates completed, causally available candles using:

- Donchian breakout
- ATR expansion
- efficiency ratio
- EMA direction
- VWAP displacement
- relative volume

Paper trading, backtesting, and optimization use this same entry function and next-candle execution model. No grid level, grid cross, SMA cross, candle-direction shortcut, or selectable entry mode can authorize an entry.

Grid levels, take-profit, stop-loss, and trailing logic remain exit and risk-management logic only.

Paper trading remains blocked until a promoted profitable parameter set exists in the Long project database.
