# Read-Only Bybit Fill Tracker

## Scope

Read-only tracking of actual BTCUSDT Bybit perpetual executions. This tracker is
not an order-placement feature. Live order placement remains disabled, and live
fills, paper fills, and backtest markers remain separate.

## Phases

1. **Data contract and time window — implemented**
   - Anchor at the latest completed local 4-minute candle.
   - Load only the preceding 24 hours of Bybit executions.
   - Exclude open, cancelled, and unfilled orders.

2. **Authenticated data and persistence — implemented**
   - Use Bybit `/v5/execution/list` with stored credentials.
   - Persist fills locally in the project runtime database.
   - Deduplicate by Bybit execution ID.

3. **Worker integration — implemented**
   - Add read-only fill requests/responses.
   - Refresh on a bounded schedule and recover from stale data.

4. **Dedicated chart — implemented**
   - Add a separate Live Fills chart pane.
   - Plot actual fills against persisted BTCUSDT candles.
   - Show side, price, quantity, fee, order ID, and timestamp.

5. **UI separation and safety — implemented**
   - Keep live fills, paper fills, and backtest markers in separate charts.
   - Clearly show “READ ONLY — LIVE ORDER PLACEMENT DISABLED”.

6. **Validation and deployment**
   - Fixture tests for filtering, 24-hour cutoff, deduplication, and marker mapping.
   - Full tests, clippy, release rebuild, bundle verification, and controlled restart.

The implementation reads `/v5/execution/list`, filters BTCUSDT executions to the
24-hour window ending at the latest completed 4m bucket, persists/deduplicates
execution IDs, and stores the current Bybit position-risk snapshot separately.
The tracker is observational only; it does not make strategy decisions and does
not convert live fills into paper fills.
