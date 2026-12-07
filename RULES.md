# BYBIT-BTC-Alpha-Momentum-Trader — Hard Rules & Operating Spec

## 0. Active Project Hard Rule (Bybit BTC Only)
- **This is the only project in scope:** All work in this session—inspection, edits, tests, builds, deployment, runtime checks, and Git operations—must target `BYBIT-BTC-Alpha-Momentum-Trader` only.
- **No cross-project changes:** Do not modify, build, deploy, or commit changes for YouTube, QFEX, stocks, Moomoo, or any other repository/application unless the user explicitly creates a separate request that changes this scope.
- **No scope switching by inference:** If a path, review, screenshot, or command points to another project, stop and ask for confirmation rather than acting there.

## 1. Instrument Hard Rule (`BTCUSDT` Perpetual Only)
- **Single Instrument Only:** This bot trades **`BTCUSDT` USDT Perpetual Futures** on Bybit **exclusively**.
- Never discover, subscribe to, backtest, promote, or place orders on any other symbol, spot pair, or equity.

## 2. Leverage Hard Rule (`9x` Isolated)
- **Fixed `9x` Isolated Leverage:** `BTCUSDT` Perpetual must always use **Isolated Margin at `9x` leverage** (never Cross Margin, never any other leverage multiplier).
- Ensure `POST /v5/position/switch-isolated` (`tradeMode: 1`, `buyLeverage: "9"`, `sellLeverage: "9"`) and `POST /v5/position/set-leverage` (`buyLeverage: "9"`, `sellLeverage: "9"`) are enforced before placing orders.

## 3. Implementation Language Hard Rule (Native Rust First, Native Python Fallback)
- **Native Rust First:** All core engine, exchange adapter, strategy, JEPA, backtesting, execution, and UI code must be written in **native Rust** wherever possible.
- **Native Python Fallback:** Only use **native Python** if a required capability is not feasible in Rust. Never introduce Node.js, shell-script business logic, or third-party runtimes.

## 4. Max Open Positions Hard Rule (`1` Position Maximum)
- **Single Concurrent Position:** Maximum **`1`** open position at any time (`MAX_CONCURRENT_POSITIONS = 1`).
- Never open a new position while any position is already open (or pending fill).

## 5. Execution Hard Rule (Paper Authority With Explicit Live Mirror)
- **Paper Signal Is the Sole Decision Source:** The local paper engine is the only execution authority. Entries/exits must pass the core strategy, local JEPA, risk, one-position, sizing, and isolated-9x simulation rules.
- **Explicit authorization policy:** Only a separately authorized live-mode change may mirror an approved paper signal to Bybit. No code, environment variable, UI action, or restart may create an independent live trading decision.
- **Current mode:** Live mirroring is hard-disabled; the application must place paper orders only until the project owner explicitly authorizes a separate live-mode change.
- **Fail Closed:** Live mirroring must be rejected before an authenticated order request is constructed or sent when credentials, BTCUSDT position reconciliation, BBO freshness, or order-fill confirmation is unavailable. Keep paper state authoritative.
- **No Duplicate Exposure:** Reconcile the one-position limit and use `reduceOnly` for exits. Live mirroring remains disabled when credentials are unavailable.

## 6. Market Data Hard Rule (Real Data Only — No Synthetic or Fake Data)
- **Real Bybit Data Only:** All candles (`1m` klines), quotes/BBO, order books, trades, and funding rates for `BTCUSDT` Perpetual must come strictly from **real Bybit market data** (REST/WebSocket + persisted `bars.sqlite3` cache of real bars).
- **No Synthetic/Sample Fallbacks:** Never fall back to `SampleProvider`, synthetic/generated candles, mock prices, or simulated feeds in runtime execution, backtesting, optimization, or JEPA training. If real market data is unavailable, log the error and skip cleanly.

### 6.1 WebSocket-First Market Data
- **WebSockets Wherever Possible:** Use Bybit WebSockets for live klines, BBO/order-book updates, trades, and funding updates wherever the feed is available.
- **REST Is Recovery/Backfill:** Use REST for initial 12-hour historical backfill plus real indicator warmup candles, snapshots, metadata, reconnect recovery, and authenticated read-only account data only.
- **Feed Integrity:** WebSocket consumers must implement heartbeat handling, reconnect/backoff, stale-feed detection, and sequence/snapshot recovery where applicable. Stale or incomplete data must not drive entries.

### 6.2 Persistent-Data Hard Rule
- **Database Is Authoritative:** All market data and trading state must be persistently stored in SQLite databases under the isolated `bybit-btc-trader` runtime directory.
- **No Memory-Only State:** In-memory values may be used only as short-lived processing buffers or caches. Candles, quotes/BBO, order books, trades, funding, paper orders, fills, positions, balances, strategy state, JEPA state, AI decisions, and logs must survive process restart through database persistence.
- **Write Before Decision:** WebSocket events must be persisted before they are eligible to drive strategy decisions or paper fills. On restart, state must be restored from SQLite; missing or corrupt state must fail closed.

## 7. Backtest & Optimization Window Hard Rule (Past 48 Hours Only)
- **12-Hour Rolling Window:** Backtesting and optimization must score only real `BTCUSDT` market data from the **past 12 hours** (`now_ts - 12 * 3_600` / trailing `720` `1m` bars), preceded only by real warmup candles required by indicators and JEPA.
- **No Older History in Optimization:** Never score candles older than 12 hours in parameter sweeps, walk-forward folds, or promotion scoring; warmup candles may initialize state but cannot create trades or count toward results.

## 8. Interval & Local Candle Storage Hard Rule (`1m` to `9m` local aggregates)
- **Full `1m..9m` Interval Sweep:** Backtesting, optimization, and paper execution must use every minute interval from `1m` through `9m` only. Every interval is aggregated locally from the persisted 1m feed.
- **Local Bybit Candle Cache:** Fetch real `BTCUSDT` Perpetual `1m` candles from Bybit (`GET /v5/market/kline`) for the trailing 12 hours plus indicator warmup and **store them locally** in `bars.sqlite3` so all `1m..9m` strategy aggregation, backtesting, and optimization run against locally persisted Bybit data.

## 9. Local JEPA Hard Rule (Always On Across All Modes)
- **Always Active & Working:** Self-supervised **JEPA** (`jepa.rs`) must be enabled, wired, and verified across:
  1. **Live Paper Trading**
  2. **Live Bybit Account** (when live execution is enabled)
  3. **Backtesting & Optimization** (causal JEPA mask + local profitable-parameter seeds)
- **No Bypass:** Never disable, mock, or stub out JEPA in these paths.

### 9.2 Paper-Execution Exception (Explicit Operator Rule)
- **No JEPA Entry Gate in Paper:** Local BTCUSDT paper entries and long/short reversals must not be blocked, delayed, or converted to HOLD by JEPA forecasts. The core technical signal remains the entry authority.
- **Paper Decision Source:** Paper entries and reversals use the unified technical strategy signal, risk controls, sizing, one-position rule, fresh Bybit market data, and confirmed close-before-reverse execution path.
- **Protective JEPA Exits:** A completed-candle JEPA forecast may close an open position when it confidently opposes that position; it cannot create an entry.
- **Hard Risk Exits Unchanged:** Stop-loss, take-profit, profit-lock, and trailing-stop exits remain mandatory and cannot be overridden.

## 9.1 Continuous Operation & Adaptive Interval Rule
- **24x7 Operation:** The paper-trading bot runs continuously across the crypto market, with reconnect and restart recovery.
- **Best-Interval Selection:** The active interval must be selected from the configured `1m..=9m` sweep using the combined evidence of the backtester, optimizer, and JEPA. The selected interval and its evidence must be persisted in SQLite.
- **Safe Promotion:** Re-evaluate the best interval on the rolling 12-hour scored window plus warmup, but do not replace an active strategy while a position is open. A failed or incomplete evaluation leaves the last persisted valid interval active.

## 10. Clean-Slate Hard Rule (Purge Legacy QFEX Params & DB Data)
- **Zero Legacy QFEX Carryover:** Remove all legacy QFEX symbols, US-equity watchlists, `strategies/` files, `profitable_strategy_params`, `bars.sqlite3` equity bars, `jepa_weights.json`, `agent_memory.json`, `trading_system.json`, and `paper_trader_state.json` data from QFEX.
- **Fresh Bybit `BTCUSDT` State:** Both the repository (`strategies/`, `trading_system.json`) and the isolated runtime directory (`bybit-btc-trader`) must be initialized cleanly for `BTCUSDT` Perpetual only.

## 11. Build & Deploy Hard Rule (Always Build & Deploy After Changes)
- **Mandatory Build & Deploy:** After completing any code changes (and passing `cargo test` + `cargo clippy`), always run `cargo build --release`, package the macOS bundle (`./scripts/bundle-macos.sh`), deploy to `/Applications/Bybit BTC Alpha Momentum Trader.app`, and relaunch the app.
- **Never Overwrite QFEX App:** Always deploy to `/Applications/Bybit BTC Alpha Momentum Trader.app` — never overwrite `/Applications/US-QFEX Alpha Momentum Trader.app`.

## 12. Order Execution Hard Rule (Cheapest Maker + Smart Cancel/Adjust)
- **Cheapest Fee Path (`0.0200%` Maker):** Place entries and non-emergency exits as **Post-Only Limit (Maker)** orders at the live Bybit BBO (best bid for `BUY`, best ask for `SELL`) to pay `0.0200%` instead of `0.0550%` taker.
- **Smart & Fast Cancel/Adjust:** If a resting Post-Only order is not filled quickly or the BBO moves away, immediately **cancel/amend** and re-price to the updated best bid/ask (fast chase loop with bounded retries).
- **Emergency Risk Exits:** Hard `STOP_LOSS` and `TRAILING_STOP` exits may cross the spread (`IOC`/Market) immediately so risk is never left exposed.

## 13. Official Bybit API Reference Hard Rule (`bybit-exchange/pybit`)
- **Official Reference Repo:** Maintain a local clone of the official Bybit v5 SDK (`https://github.com/bybit-exchange/pybit`) in `reference/pybit/` and adhere strictly to Bybit's official v5 rules (HMAC-SHA256 `X-BAPI-*` signing, `recv_window`, server time sync, `category=linear`, `BTCUSDT` tick/qty precision, rate limits, and isolated leverage/order endpoints).
- **Native Rust First:** Port and implement all Bybit v5 REST/WebSocket logic in **native Rust** wherever possible (falling back to native Python only if a capability is not feasible in Rust).

## 14. Workspace Isolation
- All development, builds, tests, and config changes for this bot live strictly inside `BYBIT-BTC-Alpha-Momentum-Trader`.
- Never modify `US-QFEX-Alpha-Momentum-Trader` or its `/Applications/US-QFEX Alpha Momentum Trader.app` bundle from this project.
- Runtime state, SQLite bar cache, and logs must use an isolated data directory (`bybit-btc-trader`) so they never collide with `us-qfex-trader`.

## 15. Exchange, Market & Fees
- **Exchange:** Bybit v5 Unified Trading Account (`api.bybit.com` / `stream.bybit.com`).
- **Credentials:** Loaded from macOS Keychain (`BYBIT_API_KEY`, `BYBIT_API_SECRET`) or environment variables; never logged or committed.
- **Fees (VIP 0 USDT Perpetual):** `0.0200%` Maker / `0.0550%` Taker, 8h funding rate only (no hourly margin borrow interest).
- **Order Execution:** Prefer **Post-Only Limit (Maker)** orders (`0.0200%`) where applicable; model taker fees (`0.0550%`) conservatively in backtests unless maker fill is guaranteed.

## 16. Capital & Position Rules
- **Minimum Order Cash Gate:** Cancel/skip any new `BUY` order if available wallet balance is `<= $5.00 USD` (`MIN_ORDER_CASH_USD = 5.0`).
- **Open Position Protection:** An open position is always monitored for exit and never dropped or overwritten by optimization/promotion cycles.
- **Hard Risk Exits:** `STOP_LOSS`, `TAKE_PROFIT`, `PROFIT_LOCK`, and `TRAILING_STOP` execute immediately and are never overridden by JEPA.

## 17. Strategy, Volume & JEPA Entry Gates
- **Backtest / Live Parity:** Signal generation, volume gates, and JEPA causal filtering must match between walk-forward backtesting and live execution.
- **Candle & Volume Filter (`grid.rs` / `optimizer.rs`):**
  - Require strictly bullish candle (`close > open`, `high > low`).
  - Require `volume > 0.0` and `volume >= min_rel_volume * avg_vol`, where `min_rel_volume` (`0.15x–2.00x`) is optimized per backtest sweep to filter out dead/low-volume chop.
- **JEPA Gate (`jepa.rs` / `bot.rs`):**
  - Require direction-matched, non-collapsed JEPA (`BULLISH` for longs, `BEARISH` for shorts; confidence `>= 0.50`). Neutral, opposite, and collapsed forecasts block new entries.
- **Local JEPA Exit Input:** JEPA may provide a completed-candle protective exit against an open position; it cannot create or veto a core-strategy entry, and hard exits are never deferred.

## 18. Logging & Quiet Execution
- Persist plain-text `tracing` logs to `trader.log` in the app's data directory (in addition to `stderr`).
- No macOS desktop notification banners, blocking modal alert dialogs, or audio alarms on trade execution.

## 19. Verification & Git Hygiene
- Every code change must pass `cargo test` and `cargo clippy --workspace --all-targets`.
- Commits must include clear, itemized notes describing exactly what changed.
