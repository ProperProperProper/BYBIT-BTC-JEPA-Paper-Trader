# Bybit BTC Alpha Momentum Trader

Rust/macOS desktop terminal and research engine for BTCUSDT USDT-margined linear perpetuals on Bybit.

The local paper engine is the sole strategy authority. The application is currently paper-only: live order placement and paper-to-live mirroring are disabled until 12 hours of solid, validated paper data are collected.

## Operating rules

- BTCUSDT perpetual only; no equities, spot pairs, or legacy QFEX symbols.
- Paper-signal authority with maximum one open position. Live order placement is hard-disabled during the validation window.
- Isolated 11x leverage with Bybit fee/slippage modeling.
- Real Bybit data only, WebSocket-first; REST is recovery/backfill.
- SQLite is authoritative for market data, paper state, strategy evidence, learning memory, and restart recovery; model artifacts are persisted alongside it.
- 24x7 crypto operation; there is no equity-market session gate.
- Long and short candidates are tested concurrently; every candidate receives one causal in-sample replay, then only the selected best long/short pair receives the single blind out-of-sample replay. Direction-run evidence is persisted independently.
- A single `StrategyParams` is directional for low-level backtest APIs; the production paper configuration is always created and loaded as an independent Long/Short pair (`default_pair()`), never as a Long-only strategy.
- The latest completed research cycle is the authoritative direction/interval selection; a newly promoted strategy is applied automatically when the paper account is flat.
- Signals use completed candles only; unfinished candles cannot create or repaint signals.
- A completed-candle signal is executed on the next available 4m candle, matching the future live-order execution model; no live order is placed during paper validation.
- Optimizer candidates and paper strategies include trailing-stop parameters.
- Short protective exits use a completed-candle bullish/opposing JEPA forecast; bearish logic is reserved for short continuation. Long protective exits use the corresponding bearish/opposing forecast.
- All development, testing, deployment, and Git operations are restricted to this repository.

The BTCUSDT production path does not load or trade QFEX/equity/Yahoo/Congress state. Legacy generic modules and fixtures remain in the workspace only for compatibility and tests; they are excluded from BTC paper, backtest, optimization, JEPA-training, and promotion paths.

## Architecture

    bybit-btc-trader (app)
      tr-data       Bybit REST/WebSocket and SQLite persistence
      tr-strategy   grid signals, JEPA, backtest, optimizer, paper execution
      tr-broker     portfolio/account presentation model
      tr-core       bars, timeframes, symbols
      tr-chart      GPU chart rendering and markers

The unattended paper runner starts with the app and continues independently of the visible UI tabs. Paper fills, positions, alerts, and completed trades are restored after restart.

## Data and persistence

The canonical market series is persisted Bybit 1m BTCUSDT data. Bybit-native feed intervals are only transport/backfill details: testing and paper execution use exactly one strategy interval, a deterministic local 4m resample. Every strategy candle is derived locally from the persisted 1m source feed.

Live WebSocket events are persisted before they can drive decisions. REST is used for initial history, reconnect recovery, and read-only account snapshots. Sample and synthetic providers remain available only for generic UI/unit-test/demo paths; they are forbidden in the BTCUSDT production paper, backtest, optimization, JEPA-training, and promotion paths. Production BTC execution fails closed when real Bybit data is unavailable.

Runtime data is stored under:

    ./.runtime/

Important stores:

| Store | Purpose |
|---|---|
| bars.sqlite3 | Candles, quotes/BBO, funding/events, optimizer evidence, winning strategies, direction audit rows |
| state.sqlite3 | Paper balance, positions, trades, alerts, active strategy, scheduler state |
| learning.sqlite3 | Persistent incremental JEPA weights and local trading state |
| strategies/US-BTCUSDT/ | Bundled default paper-strategy template; active state is generated in the runtime directory |
| reference/pybit/ | Local clone of Bybit's official `bybit-exchange/pybit` v5 reference SDK |

## Backtesting and optimization

### How the backtest and paper results work

The optimizer searches long and short parameter sets independently on the same completed 4-minute candles. It then pairs the best long set with the best short set to form the unified strategy. Standalone long and short results are useful direction audits, but they do not represent the account constraint by themselves.

The backtest banner explicitly labels the independent Long/Short audit figures as `NOT UNIFIED PIVOT RESULTS`: they are not a unified long-to-short/short-to-long pivot replay. The sidebar reports both unified replay and chart-audit counts so the independent markers remain visible without being confused with the paper-account result.

The unified replay and paper engine allow only one BTCUSDT position at a time. When a valid long signal arrives while a short is open, the short is closed first and the long is entered on the next available candle. A short signal does the opposite. The engine never holds long and short exposure simultaneously and never closes and re-enters on the same completed candle. This close-before-reverse behavior is intentional: it makes paper execution representative of the future live order sequence and prevents stale opposite exposure from distorting results.

Signals are generated only on completed 4-minute candles. Execution is modeled on the next candle, with isolated 11x margin, taker fees, slippage, partial exits, trailing/protective exits, and one-position accounting. The backtest chart shows the persisted unified replay trades, while paper charts show the live paper fills. Therefore the unified paper result can be lower than the best standalone long or short result: the unified account must close, pay costs, and reverse using shared capital. That difference is expected and is the result that matters for live-paper parity.

The engine uses the QFEX-compatible grid-cross entry contract for both directions: causal open-to-open grid crossing, configured entry mode, direction-matched candle confirmation, and relative-volume validation. Grid crossings and SMA crosses are also used for exits. The engine evaluates completed 4m locally aggregated candles with stop-loss, take-profit, trailing stops, isolated 11x margin, Bybit taker fees, and blind validation over the trailing 12 hours plus real indicator warmup candles. Positive-return results below the 15% drawdown limit qualify regardless of trade-count or session-count gates; sample size remains visible as an evidence warning. Long and short winners are selected independently and paired directly.

Risk exits use the same shared `RiskTracker` in backtesting and paper execution. At entry, the target is capped from the largest favorable completed-candle excursion in the current 12-hour window and adjusted by causal JEPA direction/surprise; that target is frozen. Exit-grid levels are aligned between entry and the frozen target. Paper/backtest use taker-fee parity; leverage changes margin PnL, not trigger prices.

The optimizer evaluates up to 200,000 randomized, deduplicated parameter combinations per production sweep, balanced between long and short directions. Long and short candidate groups run concurrently across five workers. Each candidate receives one causal replay; the selected pair is validated on the same completed-candle window and persisted as the unified paper configuration. The combined engine allows only one position, requires the existing position to close before reversing, and charges both sides' costs. JEPA supplies causal regime analysis, the entry-time TP cap, and protective exits; it cannot create or veto the core technical entry signal. Each interval records durable direction-run evidence and candidate counts.

One research cycle is requested at startup and repeats at the start of every local clock hour (`:00`). If a cycle is already running, the request is skipped rather than queued or restarted. Open paper positions are never replaced by a newly optimized strategy.

Paper charts and backtest/winning-strategy charts are separate, but an open backtest pane follows the currently promoted 4m strategy and reloads combined long/short markers after promotion. Backtest markers remain snapshot-based between promotions and use the same one-position reversal model as the optimizer. Chart indicators are grouped by Long and Short; the on-chart `◉ Long` / `○ Long` and `◉ Short` / `○ Short` eye controls show or hide each side's grid and SMA overlays without changing strategy parameters.

## Local JEPA

JEPA trains incrementally from persisted BTCUSDT bars and supplies causal regime information to optimization. Its learned weights are persisted in learning.sqlite3. The trading engine has no external LLM, provider, NVIDIA NIM, prompt, or agent-decision dependency.
JEPA is the only learned component. AI/LLM/provider decision paths and AI-generated trading proposals are prohibited by project hard rule.

JEPA cannot override hard stop-loss or trailing-stop exits. It may trigger a protective close when its completed-candle forecast confidently opposes an open position. No model can change the BTCUSDT-only instrument rule or create an entry without a matching paper signal.

Hard rule: JEPA cannot create, veto, or delay a long/short entry or reversal. It may adjust the frozen TP cap at the instant a valid core signal opens a position and may provide causal protective-exit input. Long and short parameters are optimized independently; the best long and best short are paired directly without a win-rate, trade-count, or JEPA promotion veto.

## Build and run

Requirements: macOS 11+, Apple Silicon recommended, Rust 1.85+.

    cargo run --release --bin bybit-btc-trader

Run tests and checks:

    cargo test --workspace
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings
    git diff --check

Run the workspace test and check commands above for the current validation counts; counts change as tests are added. The BTC engine tests cover fixed-4m interval behavior, causal completed-candle execution, independent long/short evaluation, one-position reversal, persistence/restart recovery, and paper-only order safety.

Build and deploy:

    pkill -f '/Applications/Bybit BTC Alpha Momentum Trader.app/Contents/MacOS/bybit-btc-trader' || true
    cargo build --release --bin bybit-btc-trader
    ./scripts/bundle-macos.sh
    cargo xtask verify-macos --app 'target/release/Bybit BTC Alpha Momentum Trader.app' --bin target/release/bybit-btc-trader
    ditto 'target/release/Bybit BTC Alpha Momentum Trader.app' '/Applications/Bybit BTC Alpha Momentum Trader.app'
    cargo xtask verify-macos --app '/Applications/Bybit BTC Alpha Momentum Trader.app' --bin target/release/bybit-btc-trader
    open '/Applications/Bybit BTC Alpha Momentum Trader.app'

Every bundle contains `Contents/Resources/build-id.txt`. It records the exact SHA-256
of the unsigned release executable, the workspace version, the Git commit, and whether
the worktree was clean or dirty at bundle time. macOS code signing can change the raw
executable hash, so verification compares that recorded identity with the release
binary supplied through `--bin`; the signed resource itself is protected by the app
signature. A bundle must not be deployed if this verification fails.

## Diagnostics

    DATA="${BYBIT_BTC_DATA_DIR:-$HOME/Library/Application Support/Bybit BTC Alpha Momentum Trader}"
    ps -axo pid,command | rg 'bybit-btc-trader' | rg -v rg

    sqlite3 "$DATA/state.sqlite3" "select json_extract(payload,'$.paper_balance'), json_array_length(json_extract(payload,'$.positions')), json_array_length(json_extract(payload,'$.trade_history')) from paper_state where id=1;"

    sqlite3 "$DATA/bars.sqlite3" "select direction, count(*), max(completed_at) from optimizer_direction_runs group by direction;"

Reset the local paper account using Settings, Trading, Reset Bybit BTCUSDT Paper Account. This clears local positions, trades, alerts, and paper balance history; it does not affect Bybit and does not place orders.

## Safety

Backtests and paper results are research outputs, not financial advice or a performance guarantee. Live mirroring is hard-disabled (`PAPER_ONLY = true`, `LIVE_MIRROR_ENABLED = false`); the current application places paper orders only. Runtime state, bars, learning data, strategies, and logs use `BYBIT_BTC_DATA_DIR` when set, otherwise macOS Application Support (`~/Library/Application Support/Bybit BTC Alpha Momentum Trader`), with an executable-adjacent fallback. This removes compile-time source-checkout paths and makes the app portable.
