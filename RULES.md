# BYBIT-BTC-Unified-Grid-Trader — Hard Rules & Operating Spec

## 0. Active Project Hard Rule (Bybit BTC Only)
- **This is the only project in scope:** All work in this session—inspection, edits, tests, builds, deployment, runtime checks, and Git operations—must target `BYBIT-BTC-Unified-Grid-Trader` only.
- **No cross-project changes:** Do not modify, build, deploy, or commit changes for YouTube, QFEX, stocks, Moomoo, or any other repository/application unless the user explicitly creates a separate request that changes this scope.
- **No scope switching by inference:** If a path, review, screenshot, or command points to another project, stop and ask for confirmation rather than acting there.

## 1. Instrument Hard Rule (`BTCUSDT` Perpetual Only)
- **Single Instrument Only:** This bot trades **`BTCUSDT` USDT Perpetual Futures** on Bybit **exclusively**.
- Never discover, subscribe to, backtest, promote, or place orders on any other symbol, spot pair, or equity.

## 2. Leverage Hard Rule (`11x` Isolated)
- **Fixed `11x` Isolated Leverage:** `BTCUSDT` Perpetual must always use **Isolated Margin at `11x` leverage** (never Cross Margin, never any other leverage multiplier).
- Ensure `POST /v5/position/switch-isolated` (`tradeMode: 1`, `buyLeverage: "11"`, `sellLeverage: "11"`) and `POST /v5/position/set-leverage` (`buyLeverage: "11"`, `sellLeverage: "11"`) are enforced before placing orders.

## 3. Implementation Language Hard Rule (Native Rust First, Native Python Fallback)
- **Native Rust First:** All core engine, exchange adapter, strategy, backtesting, execution, and UI code must be written in **native Rust** wherever possible.
- **Native Python Fallback:** Only use **native Python** if a required capability is not feasible in Rust. Never introduce Node.js, shell-script business logic, or third-party runtimes.

## 4. Max Open Positions Hard Rule (`1` Position Maximum)
- **Single Concurrent Position:** Maximum **`1`** open position at any time (`MAX_CONCURRENT_POSITIONS = 1`).
- Never open a new position while any position is already open (or pending fill).

## 5. Execution Hard Rule (Paper-Signal Authority)
- **Paper Signal Is the Sole Decision Source:** The local paper engine is the only execution authority. Entries/exits must pass the core breakout strategy, risk, one-position, sizing, and isolated-11x simulation rules.
- **Current mode:** `PAPER_ONLY=true` and `LIVE_MIRROR_ENABLED=false` until explicitly authorized after the five-day paper validation window. No order path may place or mirror live orders during this validation period.
- **Fail Closed:** Live order placement is disabled during paper validation, regardless of credentials or UI mode. Re-enabling it requires an explicit user instruction after the five-day validation period.
- **No Duplicate Exposure:** The paper engine still enforces one position and reduce-only semantics for exits so its fills remain representative of the future live execution model.

## 6. Market Data Hard Rule (Real Data Only — No Synthetic or Fake Data)
- **Real Bybit Data Only:** All candles (`1m` klines), quotes/BBO, order books, trades, and funding rates for `BTCUSDT` Perpetual must come strictly from **real Bybit market data** (REST/WebSocket + persisted `bars.sqlite3` cache of real bars).
- **No Synthetic/Sample Fallbacks:** Never fall back to `SampleProvider`, synthetic/generated candles, mock prices, or simulated feeds in runtime execution, backtesting, optimization, or TECHNICAL training. If real market data is unavailable, log the error and skip cleanly.

### 6.1 WebSocket-First Market Data
- **WebSockets Wherever Possible:** Use Bybit WebSockets for live klines, BBO/order-book updates, trades, and funding updates wherever the feed is available.
- **REST Is Recovery/Backfill:** Use REST for initial five-day historical backfill plus real indicator warmup candles, snapshots, metadata, reconnect recovery, and authenticated read-only account data only.
- **Feed Integrity:** WebSocket consumers must implement heartbeat handling, reconnect/backoff, stale-feed detection, and sequence/snapshot recovery where applicable. Stale or incomplete data must not drive entries.

### 6.2 Persistent-Data Hard Rule
- **Database Is Authoritative:** All market data and trading state must be persistently stored in SQLite databases under the resolved portable runtime directory.
- **No Memory-Only State:** In-memory values may be used only as short-lived processing buffers or caches. Candles, quotes/BBO, order books, trades, funding, paper orders, fills, positions, balances, strategy state, and logs must survive process restart through database persistence. Runtime state uses `BYBIT_BTC_GRID_DATA_DIR` when set, otherwise the long-only platform application-data directory; no shared or short-project runtime path is used.
- **Write Before Decision:** WebSocket events must be persisted before they are eligible to drive strategy decisions or paper fills. On restart, state must be restored from SQLite; missing or corrupt state must fail closed.

## 7. Backtest & Optimization Window Hard Rule (Past Five Days Only)
- **Five-Day Rolling Window:** Backtesting and optimization must score only real `BTCUSDT` market data from the **past five days** (`now_ts - 5 * 86_400` / trailing `7,200` `1m` bars), preceded only by real warmup candles required by the causal indicators.
- **No Older History in Optimization:** Never score candles older than five days in parameter sweeps, walk-forward folds, or promotion scoring; warmup candles may initialize state but cannot create trades or count toward results.

## 8. Interval & Local Candle Storage Hard Rule (`4m` local aggregate)
- **Single `4m` Interval:** Backtesting, optimization, and paper execution must use only 4-minute candles, aggregated locally from the persisted 1m feed.
- **Local Bybit Candle Cache:** Fetch real `BTCUSDT` Perpetual `1m` candles from Bybit (`GET /v5/market/kline`) for the trailing five days plus indicator warmup and **store them locally** in `bars.sqlite3` so all 4m strategy aggregation, backtesting, and optimization run against locally persisted Bybit data.

## 9. Deterministic Strategy Hard Rule
- JEPA is the sole bounded research proposer. Its observations and proposals are causal and research-only; JEPA, AI, LLM, prompts, agents, or internet research cannot place orders, create/veto signals, or bypass validation.
- The only executable entry is a JEPA-proposed hypothesis that passes the completed-4m causal replay and cost model. Promotion requires at least one completed profitable trade and zero losing trades; drawdown and additional trade count are telemetry, not vetoes. If no proposal passes, no new strategy is promoted.
- The executable entry state machine uses the completed-4m breakout contract: prior Donchian breakout, ATR expansion, efficiency ratio, EMA direction, VWAP displacement, volume, fee/slippage hurdle, and quantity floor.
- The only exit authority is the shared pure `PaperOrderEngine`: STOP_MARKET, TP1 LIMIT, breakeven amend, completed-close trailing amend, cancellation, EOD, and restart reconciliation.

### 9.2 Paper-Execution Rule
- Paper is paper-only and supports one unified BTCUSDT grid position at a time: Neutral, Long, or Short.
- The regime classifier selects a mode only on completed candles. It cannot change mode or direction while a position or pending order exists.
- **Hard Unified Grid Rule:** Neutral mode places passive buy limits below and sell limits above price inside a confirmed range. Long mode may open long and buy dips only in a confirmed higher-high/higher-low regime. Short mode may open short and sell rallies only in a confirmed lower-high/lower-low regime.
- Raw grid touches cannot bypass the regime, causality, fee, slippage, or one-position gates. SMA crosses, pivots, mean-reversion overrides, and after-the-fact signals cannot create a position or change mode.
- **Hard Risk Exits:** ATR14 sets a 1.5 ATR stop and first target. A valid position takes one guarded 50% scale-out, then moves the remainder to fee-covered breakeven plus 0.05% and trails from the highest completed 4m close by 1.5 ATR. Invalidation always closes 100%. Profit-lock and dynamic exit-grid rules do not exist.

## 9.1 Continuous Operation & Adaptive Interval Rule
- **24x7 Operation:** The paper-trading bot runs continuously across the crypto market, with reconnect and restart recovery.
- **Fixed Interval:** The active interval is fixed at 4m and its evidence must be persisted in SQLite.
- **Safe Promotion:** Re-evaluate 4m parameters on the rolling five-day scored window plus warmup, but do not replace an active strategy while a position is open. A failed or incomplete evaluation leaves the last persisted valid 4m strategy active.

## 10. Clean-Slate Hard Rule (BTCUSDT State Only)
- **No legacy trading state:** The active project must not read legacy QFEX, equity, Yahoo, internet-research, Congress, AI, or external-project strategy state. JEPA research state is allowed only from the current BTCUSDT research store and is never an execution authority.
- **Authoritative state:** The current BTCUSDT paper configuration and runtime databases are the only active state. Clear them only when explicitly requested; otherwise preserve persisted market, paper, strategy, and execution evidence for auditability.

## 11. Build & Deploy Hard Rule (Always Build & Deploy After Changes)
- **Mandatory Build & Deploy:** After completing any code changes (and passing `cargo test` + `cargo clippy`), always run `cargo build --release`, package the macOS bundle (`./scripts/bundle-macos.sh`), deploy to `/Applications/Bybit BTC Unified Grid Trader.app`, and relaunch the app.
- **Never Overwrite Other Apps:** Always deploy to `/Applications/Bybit BTC Unified Grid Trader.app`; never overwrite another trading application.

## 12. Order Execution Hard Rule (Paper/Backtest Parity)
- **Current paper/backtest fee path (`0.0550%` taker):** Paper and backtest entries and exits model marketable next-candle execution and use the Bybit non-VIP taker rate. This fee and fill model is shared by the causal replay and local paper order engine.
- **No maker assumption in paper:** A local paper fill must not receive a maker fee or a post-only fill advantage unless the execution model is explicitly changed and parity tests are updated.
- **Retained live adapter:** The disabled live adapter may contain exchange order/cancel/amend support for a future explicitly authorized mode, but it is not called while `PAPER_ONLY=true` or `LIVE_MIRROR_ENABLED=false`.

## 13. Official Bybit API Reference Hard Rule (`bybit-exchange/pybit`)
- **Official Reference Repo:** Maintain a local clone of the official Bybit v5 SDK (`https://github.com/bybit-exchange/pybit`) in `reference/pybit/` and adhere strictly to Bybit's official v5 rules (HMAC-SHA256 `X-BAPI-*` signing, `recv_window`, server time sync, `category=linear`, `BTCUSDT` tick/qty precision, rate limits, and isolated leverage/order endpoints).
- **Native Rust First:** Port and implement all Bybit v5 REST/WebSocket logic in **native Rust** wherever possible (falling back to native Python only if a capability is not feasible in Rust).

## 14. Workspace Isolation
- All development, builds, tests, and config changes for this bot live strictly inside `BYBIT-BTC-Unified-Grid-Trader`.
- Never modify another project or application bundle from this project.
- Runtime state, SQLite bar cache, and logs must use `BYBIT_BTC_GRID_DATA_DIR` when set, otherwise `~/Library/Application Support/Bybit BTC Unified Grid Trader` on macOS, so they never collide with the short project.

## 15. Exchange, Market & Fees
- **Exchange:** Bybit v5 Unified Trading Account (`api.bybit.com` / `stream.bybit.com`).
- **Credentials:** Loaded from macOS Keychain (`BYBIT_API_KEY`, `BYBIT_API_SECRET`) or environment variables; never logged or committed.
- **Fees (VIP 0 USDT Perpetual):** `0.0200%` Maker / `0.0550%` Taker, 8h funding rate only (no hourly margin borrow interest).
- **Order Execution:** Paper and backtest use taker-fee parity (`0.0550%`). Live order placement and paper-to-live mirroring are disabled until the five-day paper validation requirement is met and explicit authorization is given. No independent live strategy decision is permitted.

## 16. Capital & Position Rules
- **Minimum Order Cash Gate:** Cancel/skip any new `BUY` order if available wallet balance is `<= $5.00 USD` (`MIN_ORDER_CASH_USD = 5.0`).
- **Open Position Protection:** An open position is always monitored for exit and never dropped or overwritten by optimization/promotion cycles.
- **Hard Risk Exits:** `STOP_LOSS`, `TAKE_PROFIT`, and `TRAILING_STOP` execute through `PaperOrderEngine` and are never overridden.

## 17. Strategy Entry Gates
- **Backtest / Paper Parity:** Breakout signal generation and volume gates must match exactly between backtesting and paper execution.
- **Candle & Volume Filter (`grid.rs` / `optimizer.rs`):**
  - Require strictly bullish candle (`close > open`, `high > low`).
  - Require `volume > 0.0` and `volume >= min_rel_volume * avg_vol`, where `min_rel_volume` (`0.15x–2.00x`) is optimized per backtest sweep to filter out dead/low-volume chop.

## 18. Logging & Quiet Execution
- Persist plain-text `tracing` logs to `.runtime/trader.log` (in addition to `stderr`).
- No macOS desktop notification banners, blocking modal alert dialogs, or audio alarms on trade execution.

## 19. Verification & Git Hygiene
- Every code change must pass `cargo test` and `cargo clippy --workspace --all-targets`.
- Commits must include clear, itemized notes describing exactly what changed.
