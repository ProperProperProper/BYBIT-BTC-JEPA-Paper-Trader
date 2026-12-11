# Bybit BTC JEPA Paper Trader

Repository hygiene: generated runtime state, logs, databases, local credentials,
coverage output, and editor swap files are intentionally ignored. Do not add
those files to commits; use the documented Keychain-backed configuration for
credentials and keep research artifacts outside the source tree.

Rust/macOS desktop terminal and research engine for BTCUSDT USDT-margined linear perpetuals on Bybit.

The local paper engine is the sole execution authority. The application is
paper-only: live order placement and paper-to-live mirroring remain disabled.
The staged JEPA/grid runner is research-only until its `AlternativeGridParams`
execution model is implemented in the production paper loop; a research result
cannot be activated as a different `StrategyParams` strategy.

## Operating rules

- BTCUSDT perpetual only; no equities or spot pairs.
- Paper-signal authority with maximum one open position. Live order placement is hard-disabled during the validation window.
- Isolated 11x leverage with Bybit fee/slippage modeling.
- Real Bybit data only, WebSocket-first; REST is recovery/backfill.
- SQLite is authoritative for market data, paper state, strategy evidence, learning memory, and restart recovery; model artifacts are persisted alongside it.
- 24x7 crypto operation; there is no equity-market session gate.
- Long and short candidates use the same causal replay contract; the active direction is determined by the current promoted BTCUSDT configuration.
- Only a matching, qualified canonical `StrategyParams` result is eligible for paper activation, and it is applied automatically while the paper account is flat. Staged grid and equation reports remain durable research evidence until their exact paper adapters exist.
- Signals use completed candles only; unfinished candles cannot create or repaint signals.
- A completed-candle signal is executed on the next available 4m candle, matching the paper execution model; no live order is placed during validation.
- Optimizer candidates and paper strategies include trailing-stop parameters.
- Protective exits use completed-candle causal inputs; no learned or external model can create or veto the long entry.
- All development, testing, deployment, and Git operations are restricted to this repository.

The BTCUSDT production path does not load external-project or internet-research state. JEPA is local, deterministic, causal research telemetry; it cannot place orders, create an independent execution path, or bypass validation.

## Architecture

    bybit-btc-trader (app)
      tr-data       Bybit REST/WebSocket and SQLite persistence
      tr-strategy   causal breakout, shared order engine, backtest, optimizer, paper execution
      tr-broker     portfolio/account presentation model
      tr-core       bars, timeframes, symbols
      tr-chart      GPU chart rendering and markers

### Agent control loop

The strategy runner exposes a deterministic agent layer around the existing
paper-trading authority. `AgentOrchestrator` reads runner state, selects one
bounded objective, records it in shared state, and publishes it in
`BotSnapshot.agent_state`.

    SHARED AGENT STATE (goals, history, current focus)
                ^                         |
                | read                    | update
    STATUS AGENT <--- SALIENCE LOOP ---> EXECUTION AGENT
                                      |
                                      v
                         existing paper-order engine

These are coordination roles, not independent trading authorities. They cannot
create signals, bypass completed-candle causality, override risk exits, or
place live orders. With an open position, the loop always focuses on paper
execution/risk observation before research.

The unattended paper runner starts with the app and continues independently of the visible UI tabs. Paper fills, positions, alerts, and completed trades are restored after restart.

## Data and persistence

The canonical market series is persisted Bybit 1m BTCUSDT data. Bybit-native feed intervals are only transport/backfill details: testing and paper execution use exactly one strategy interval, a deterministic local 4m resample. Every strategy candle is derived locally from the persisted 1m source feed.

Live WebSocket events are persisted before they can drive decisions. REST is used for initial history, reconnect recovery, and read-only account snapshots. Sample and synthetic providers remain available only for generic UI/unit-test/demo paths; they are forbidden in the BTCUSDT production paper, backtest, and optimization paths. Production BTC execution fails closed when real Bybit data is unavailable.

Runtime data is stored under `BYBIT_BTC_GRID_DATA_DIR` when set. On macOS the
default is:

    ~/Library/Application Support/Bybit BTC Unified Grid Trader/

Important stores:

| Store | Purpose |
|---|---|
| bars.sqlite3 | Candles, quotes/BBO, funding/events, optimizer evidence, winning strategies, direction audit rows |
| state.sqlite3 | Paper balance, positions, trades, alerts, active strategy, scheduler state |
| bars.sqlite3 / state.sqlite3 | Persistent Bybit market data, paper orders, fills, and promoted long-strategy state |
| strategies/US-BTCUSDT/ | Bundled default paper-strategy template; active state is generated in the runtime directory |

## Backtesting and optimization

### How the backtest and paper results work

The BTCUSDT scheduler runs the four-stage JEPA protocol: entry finalists,
exit/ratchet finalists, complete combinations, and untouched OOS confirmation.
The staged grid replay is deliberately kept research-only until its exact
execution model is available to paper. Canonical `StrategyParams` promotion
uses a matching causal result and evidence gate; it cannot be substituted for
an untested grid or equation rewrite.

The backtest banner identifies the result as the causal BTCUSDT replay. The sidebar reports the same audit result used by paper trading.

The paper engine allows only one BTCUSDT position at a time. A valid signal is entered on the next available candle and never repeats on the same completed candle.

Signals are generated only on completed 4-minute candles. Execution is modeled on the next candle, with isolated 11x margin, taker fees, slippage, protective bracket exits, and one-position accounting. The backtest chart shows persisted replay trades, while the paper chart shows paper fills.

The production engine has a closed vocabulary of causal entry/exit hypotheses
using prior Donchian structure, ATR expansion, efficiency, EMA direction, VWAP
displacement, volume, and a fee/slippage hurdle. The research agent can propose
registered hypotheses, complete grid strategies, or bounded equations, but it
cannot generate unchecked trading code. Every proposal is replayed on
completed 4m candles with real warmup, costs, and next-candle execution. Only
an exact executor/configuration match can be promoted; research-only grid and
equation winners are persisted but fail closed at the paper boundary.

Canonical risk exits use the shared `PaperOrderEngine` in backtesting and paper
execution. Staged alternative-grid replays also use the shared order
primitives, but are not described as paper-compatible until the paper loop
executes their full grid state. At entry, ATR14 on completed 4m candles sets
the canonical bracket and all fills include the Bybit fee/slippage model.

The optimizer evaluates up to 200,000 randomized, deduplicated parameter combinations per production sweep. Each candidate receives one causal replay and the selected result is replayed continuously across the full five-day scored window through the shared order engine.

One research cycle is requested at startup and repeats at the start of every local clock hour (`:00`). If a cycle is already running, the request is skipped rather than queued or restarted. Open paper positions are never replaced by a newly optimized strategy.

Paper charts and backtest charts are separate. The backtest pane follows the currently promoted 4m paper strategy. Grid entries, grid regimes, SMA, pivot, and reversal signal overlays are not used.

## Deterministic execution

The trading path uses no external AI, LLM, prompt, or internet-research
decision path. JEPA is a local deterministic causal observer with bounded
market-state features and 1/3/6-candle forecasts. The optional NVIDIA
observer (`scripts/nvidia_jepa_observer.sh`) is a read-only second opinion for
research automation, selected from models available to the configured NVIDIA
account; it cannot edit files, choose trades, or place orders. Entry and exit
decisions are made only by the canonical causal breakout and shared
`PaperOrderEngine` state machine after replay validation.

## Build and run

Requirements: macOS 11+, Apple Silicon recommended, Rust 1.85+.

    cargo run --release --bin bybit-btc-trader

Run tests and checks:

    cargo test --workspace
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings
    git diff --check

Run the workspace test and check commands above for the current validation counts; counts change as tests are added. The BTC engine tests cover fixed-4m interval behavior, causal completed-candle execution, persistence/restart recovery, and paper-only order safety.

Build and deploy:

    pkill -f '/Applications/Bybit BTC JEPA Paper Trader.app/Contents/MacOS/bybit-btc-trader' || true
    cargo build --release --bin bybit-btc-trader
    ./scripts/bundle-macos.sh
    cargo xtask verify-macos --app 'target/release/Bybit BTC JEPA Paper Trader.app' --bin target/release/bybit-btc-trader
    ditto 'target/release/Bybit BTC JEPA Paper Trader.app' '/Applications/Bybit BTC JEPA Paper Trader.app'
    cargo xtask verify-macos --app '/Applications/Bybit BTC JEPA Paper Trader.app' --bin target/release/bybit-btc-trader
    open '/Applications/Bybit BTC JEPA Paper Trader.app'

Every bundle contains `Contents/Resources/build-id.txt`. It records the exact SHA-256
of the unsigned release executable, the workspace version, the Git commit, and whether
the worktree was clean or dirty at bundle time. macOS code signing can change the raw
executable hash, so verification compares that recorded identity with the release
binary supplied through `--bin`; the signed resource itself is protected by the app
signature. A bundle must not be deployed if this verification fails.

## Diagnostics

    DATA="${BYBIT_BTC_GRID_DATA_DIR:-$HOME/Library/Application Support/Bybit BTC Unified Grid Trader}"
    ps -axo pid,command | rg 'bybit-btc-trader' | rg -v rg

    sqlite3 "$DATA/state.sqlite3" "select json_extract(payload,'$.paper_balance'), json_array_length(json_extract(payload,'$.positions')), json_array_length(json_extract(payload,'$.trade_history')) from paper_state where id=1;"

    sqlite3 "$DATA/bars.sqlite3" "select direction, count(*), max(completed_at) from optimizer_direction_runs group by direction;"

Reset the local paper account using Settings, Trading, Reset Bybit BTCUSDT Paper Account. This clears local positions, trades, alerts, and paper balance history; it does not affect Bybit and does not place orders.

## Safety

Backtests and paper results are research outputs, not financial advice or a performance guarantee. Live mirroring is hard-disabled (`PAPER_ONLY = true`, `LIVE_MIRROR_ENABLED = false`); the current application places paper orders only. Runtime state, bars, learning data, strategies, and logs use `BYBIT_BTC_GRID_DATA_DIR` when set, otherwise macOS Application Support (`~/Library/Application Support/Bybit BTC Unified Grid Trader`). The desktop production provider fails closed on Bybit outages and does not substitute synthetic BTC data.
