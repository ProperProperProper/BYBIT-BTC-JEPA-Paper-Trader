# BTCUSDT Unified Grid Regime Rules

Status: new authoritative strategy contract for the BTCUSDT project. Paper-only until the shared backtest/paper implementation and validation suite pass. Live order placement remains disabled.

## Causality and execution

- Use real Bybit BTCUSDT data only.
- Aggregate the persisted 1-minute feed into the configured strategy interval.
- Evaluate regime and grid decisions only on completed candles.
- Place or amend orders only after the completed-candle decision; fills occur on the next available market event/candle.
- Maintain at most one net BTCUSDT position and one active mode.
- Never flip or rebuild a mode while a position or pending entry order exists.
- Backtest and paper use the same mode classifier, grid geometry, fees, slippage, sizing, and order state machine.
- Persist mode, grid levels, orders, fills, and position state for restart reconciliation.

## Mode classifier

### Neutral mode

Select Neutral when the market is range-bound:

- ATR is not expanding above its regime average.
- EMA direction is flat within the configured slope tolerance.
- Price remains inside the rolling range and near its midpoint.

While Neutral and flat:

- Place passive long limits below the current price at lower grid levels.
- Place passive short limits above the current price at upper grid levels.
- Cancel and rebuild those orders only at a completed-candle close when the range is still valid.
- Do not place an initial market position.

### Long mode

Select Long when all completed-candle conditions hold:

- EMA direction is positive beyond the slope tolerance.
- Recent structure has a higher high and higher low.
- Price is above the rolling range midpoint.
- ATR and the expected grid move clear fees and slippage.

While Long and flat, enter long on a causal pullback fill at a lower grid level. Once long, only buy permitted pullbacks and sell at the configured upper grid/exit levels. No averaging beyond the configured single-position quantity is allowed.

### Short mode

Select Short when all completed-candle conditions hold:

- EMA direction is negative beyond the slope tolerance.
- Recent structure has a lower high and lower low.
- Price is below the rolling range midpoint.
- ATR and the expected grid move clear fees and slippage.

While Short and flat, enter short on a causal rally fill at an upper grid level. Once short, only sell permitted rallies and cover at the configured lower grid/exit levels. No averaging beyond the configured single-position quantity is allowed.

## Grid construction

- Use only completed candles before the decision candle for the rolling high and low.
- Set `range_high` and `range_low` from the selected lookback.
- Reject zero-width or malformed ranges.
- Set grid width from both the range and current ATR; do not use a fixed absolute BTC price distance.
- Require every planned round trip to exceed taker fees plus modeled slippage on both sides.
- Freeze grid geometry after an order fills; do not redraw levels during that position.
- A regime change is recorded but cannot alter the open position until it is flat.

## Risk and exits

- Every entry has a reduce-only protective stop and take-profit bracket.
- Stops and targets are directionally symmetric and rounded to Bybit tick size.
- If a candle breaches both levels, resolve the stop first.
- A filled exit cancels the opposing order and returns the engine to Flat.
- End-of-data and restart reconciliation are mandatory.

## Promotion

- Test Neutral, Long, and Short candidates separately and as a unified mode policy.
- Use one continuous causal walk-forward replay; no stitched equity curves or future data.
- Require positive after-cost results across chronological validation folds, with trade count and losing folds shown.
- A one-trade outlier cannot qualify a candidate.
- No candidate is promoted to paper until the shared parity tests pass.
