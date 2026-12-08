# Live Bybit Fill Tracker

## Scope

Read-only tracking of actual BTCUSDT Bybit perpetual executions. Live order placement remains disabled and paper/backtest charts remain separate.

## Phases

1. **Data contract and time window**
   - Anchor at the latest completed local 7-minute candle.
   - Load only the preceding 24 hours of Bybit executions.
   - Exclude open, cancelled, and unfilled orders.

2. **Authenticated data and persistence**
   - Use Bybit `/v5/execution/list` with stored credentials.
   - Persist fills locally in the project runtime database.
   - Deduplicate by Bybit execution ID.

3. **Worker integration**
   - Add read-only fill requests/responses.
   - Refresh on a bounded schedule and recover from stale data.

4. **Dedicated chart**
   - Add a separate Live Fills chart pane.
   - Plot actual fills against persisted BTCUSDT candles.
   - Show side, price, quantity, fee, order ID, and timestamp.

5. **UI separation and safety**
   - Keep live fills, paper fills, and backtest markers in separate charts.
   - Clearly show “READ ONLY — LIVE ORDER PLACEMENT DISABLED”.

6. **Validation and deployment**
   - Fixture tests for filtering, 24-hour cutoff, deduplication, and marker mapping.
   - Full tests, clippy, release rebuild, bundle verification, and controlled restart.
