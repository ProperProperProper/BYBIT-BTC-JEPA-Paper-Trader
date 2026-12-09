# Bybit BTC Long Alpha Momentum Trader

Rust/macOS desktop terminal and research engine for BTCUSDT USDT-margined linear perpetuals on Bybit.

The local paper engine is the sole strategy authority. The application is currently paper-only: live order placement and paper-to-live mirroring are disabled until 12 hours of solid, validated paper data are collected.

## Operating rules

- BTCUSDT perpetual only; no equities, spot pairs, or legacy QFEX symbols.
- Paper-signal authority with maximum one open position. Live order placement is hard-disabled during the validation window.
- Isolated 11x leverage with Bybit fee/slippage modeling.
- Real Bybit data only, WebSocket-first; REST is recovery/backfill.
- SQLite is authoritative for market data, paper state, strategy evidence, learning memory, and restart recovery; model artifacts are persisted alongside it.
- 24x7 crypto operation; there is no equity-market session gate.
- Long candidates are tested with one causal replay and the selected long result receives the blind out-of-sample replay. This project is strictly long-only: short candidates, short positions, short labels, and long/short pivoting are not production behaviors.
- The latest completed research cycle is the authoritative direction/interval selection; a newly promoted strategy is applied automatically when the paper account is flat.
- Signals use completed candles only; unfinished candles cannot create or repaint signals.
- A completed-candle signal is executed on the next available 4m candle, matching the future live-order execution model; no live order is placed during paper validation.
- Optimizer candidates and paper strategies include trailing-stop parameters.
- Protective exits use completed-candle causal inputs; no learned or external model can create or veto the long entry.
- All development, testing, deployment, and Git operations are restricted to this repository.

The BTCUSDT production path does not load or trade equity, Yahoo, Congress, internet-research, AI, JEPA, or other legacy state. Generic modules and fixtures are outside the production path.

## Architecture

    bybit-btc-trader (app)
      tr-data       Bybit REST/WebSocket and SQLite persistence
      tr-strategy   causal breakout, shared order engine, backtest, optimizer, paper execution
      tr-broker     portfolio/account presentation model
      tr-core       bars, timeframes, symbols
      tr-chart      GPU chart rendering and markers

The unattended paper runner starts with the app and continues independently of the visible UI tabs. Paper fills, positions, alerts, and completed trades are restored after restart.

## Data and persistence

The canonical market series is persisted Bybit 1m BTCUSDT data. Bybit-native feed intervals are only transport/backfill details: testing and paper execution use exactly one strategy interval, a deterministic local 4m resample. Every strategy candle is derived locally from the persisted 1m source feed.

Live WebSocket events are persisted before they can drive decisions. REST is used for initial history, reconnect recovery, and read-only account snapshots. Sample and synthetic providers remain available only for generic UI/unit-test/demo paths; they are forbidden in the BTCUSDT production paper, backtest, and optimization paths. Production BTC execution fails closed when real Bybit data is unavailable.

Runtime data is stored under `BYBIT_BTC_LONG_DATA_DIR` when set. On macOS the
default is:

    ~/Library/Application Support/Bybit BTC Long Alpha Momentum Trader/

Important stores:

| Store | Purpose |
|---|---|
| bars.sqlite3 | Candles, quotes/BBO, funding/events, optimizer evidence, winning strategies, direction audit rows |
| state.sqlite3 | Paper balance, positions, trades, alerts, active strategy, scheduler state |
| bars.sqlite3 / state.sqlite3 | Persistent Bybit market data, paper orders, fills, and promoted long-strategy state |
| strategies/US-BTCUSDT/ | Bundled default paper-strategy template; active state is generated in the runtime directory |
| reference/pybit/ | Local reference copy of Bybit's official `bybit-exchange/pybit` v5 SDK |

## Backtesting and optimization

### How the backtest and paper results work

The optimizer searches long parameters only on completed 4-minute candles and promotes only the long result that passes the active drawdown/return rules.

The backtest banner identifies the result as the long-only causal replay. The sidebar reports the same long-only audit result used by paper trading.

The paper engine allows only one BTCUSDT long position at a time. A valid long signal is entered on the next available candle and never repeats on the same completed candle.

Signals are generated only on completed 4-minute candles. Execution is modeled on the next candle, with isolated 11x margin, taker fees, slippage, partial exits, trailing/protective exits, and one-position accounting. The backtest chart shows the persisted long-only replay trades, while the paper chart shows long-only paper fills.

The engine has one entry contract: `OriginalBreakout` — causal Donchian breakout with ATR expansion, efficiency-ratio confirmation, EMA direction, VWAP displacement, and volume confirmation. Grid levels are used only for exits and take-profit geometry. The engine evaluates completed 4m locally aggregated candles with stop-loss, take-profit, trailing stops, isolated 11x margin, Bybit taker fees, and blind validation over the trailing 12 hours plus real indicator warmup candles. Positive-return results below the 15% drawdown limit qualify; sample size remains visible as an evidence warning.

Risk exits use the shared `PaperOrderEngine` in backtesting and paper execution. At entry, ATR14 on completed 4m candles sets a 1.5 ATR hard stop and first target, subject to the fee/slippage hurdle. A guarded 50% scale-out occurs at that target; after it fills, the remainder moves to fee-covered breakeven plus 0.05% and trails only from the highest completed 4m close by 1.5 ATR. Dynamic exit grids and profit locks are not execution rules.

The optimizer evaluates up to 200,000 randomized, deduplicated long parameter combinations per production sweep. Each candidate receives one causal replay and the selected long result is validated on the same completed-candle window through the shared order engine.

One research cycle is requested at startup and repeats at the start of every local clock hour (`:00`). If a cycle is already running, the request is skipped rather than queued or restarted. Open paper positions are never replaced by a newly optimized strategy.

Paper charts and backtest charts are separate. The backtest pane follows the currently promoted 4m long strategy. No grid or SMA signal overlay is used.

## Deterministic execution

The project uses no AI, JEPA, LLM, learned mask, prompt, or internet-research
decision path. Entry and exit decisions are the canonical
causal breakout and shared `PaperOrderEngine` state machine only.

## Build and run

Requirements: macOS 11+, Apple Silicon recommended, Rust 1.85+.

    cargo run --release --bin bybit-btc-trader

Run tests and checks:

    cargo test --workspace
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings
    git diff --check

Run the workspace test and check commands above for the current validation counts; counts change as tests are added. The BTC engine tests cover fixed-4m interval behavior, causal completed-candle execution, long-only evaluation, persistence/restart recovery, and paper-only order safety.

Build and deploy:

    pkill -f '/Applications/Bybit BTC Long Alpha Momentum Trader.app/Contents/MacOS/bybit-btc-trader' || true
    cargo build --release --bin bybit-btc-trader
    ./scripts/bundle-macos.sh
    cargo xtask verify-macos --app 'target/release/Bybit BTC Long Alpha Momentum Trader.app' --bin target/release/bybit-btc-trader
    ditto 'target/release/Bybit BTC Long Alpha Momentum Trader.app' '/Applications/Bybit BTC Long Alpha Momentum Trader.app'
    cargo xtask verify-macos --app '/Applications/Bybit BTC Long Alpha Momentum Trader.app' --bin target/release/bybit-btc-trader
    open '/Applications/Bybit BTC Long Alpha Momentum Trader.app'

Every bundle contains `Contents/Resources/build-id.txt`. It records the exact SHA-256
of the unsigned release executable, the workspace version, the Git commit, and whether
the worktree was clean or dirty at bundle time. macOS code signing can change the raw
executable hash, so verification compares that recorded identity with the release
binary supplied through `--bin`; the signed resource itself is protected by the app
signature. A bundle must not be deployed if this verification fails.

## Diagnostics

    DATA="${BYBIT_BTC_LONG_DATA_DIR:-$HOME/Library/Application Support/Bybit BTC Long Alpha Momentum Trader}"
    ps -axo pid,command | rg 'bybit-btc-trader' | rg -v rg

    sqlite3 "$DATA/state.sqlite3" "select json_extract(payload,'$.paper_balance'), json_array_length(json_extract(payload,'$.positions')), json_array_length(json_extract(payload,'$.trade_history')) from paper_state where id=1;"

    sqlite3 "$DATA/bars.sqlite3" "select direction, count(*), max(completed_at) from optimizer_direction_runs group by direction;"

Reset the local paper account using Settings, Trading, Reset Bybit BTCUSDT Paper Account. This clears local positions, trades, alerts, and paper balance history; it does not affect Bybit and does not place orders.

## Safety

Backtests and paper results are research outputs, not financial advice or a performance guarantee. Live mirroring is hard-disabled (`PAPER_ONLY = true`, `LIVE_MIRROR_ENABLED = false`); the current application places paper orders only. Runtime state, bars, learning data, strategies, and logs use `BYBIT_BTC_LONG_DATA_DIR` when set, otherwise macOS Application Support (`~/Library/Application Support/Bybit BTC Long Alpha Momentum Trader`). The desktop production provider fails closed on Bybit outages and does not substitute synthetic BTC data.
