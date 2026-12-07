# Bybit BTC Alpha Momentum Trader

Rust/macOS desktop terminal and research engine for BTCUSDT USDT-margined linear perpetuals on Bybit.

The local paper engine is the sole strategy authority. Approved paper entries/exits may be mirrored to Bybit live orders after authenticated BTCUSDT account reconciliation; manual UI orders remain disabled.

## Operating rules

- BTCUSDT perpetual only; no equities, spot pairs, or legacy QFEX symbols.
- Paper-signal authority with optional live mirroring; maximum one open position.
- Isolated 9x leverage with Bybit fee/slippage modeling.
- Real Bybit data only, WebSocket-first; REST is recovery/backfill.
- SQLite is authoritative for market data, paper state, strategy evidence, learning memory, and restart recovery; model artifacts are persisted alongside it.
- 24x7 crypto operation; equity-market hours never change the active interval.
- Long and short candidates are tested concurrently, each direction receives its own walk-forward out-of-sample validation, and direction-run evidence is persisted independently.
- The latest completed research cycle is the authoritative direction/interval selection; a newly promoted strategy is applied automatically when the paper account is flat.
- Signals use completed candles only; unfinished candles cannot create or repaint signals.
- Optimizer candidates and paper strategies include trailing-stop parameters.
- Short exits use bearish JEPA/SELL confirmation when extending a profitable position; bullish logic is reserved for long exits.
- All development, testing, deployment, and Git operations are restricted to this repository.

## Architecture

    bybit-btc-trader (app)
      tr-data       Bybit REST/WebSocket and SQLite persistence
      tr-strategy   grid signals, JEPA, backtest, optimizer, paper execution
      tr-broker     portfolio/account presentation model
      tr-core       bars, timeframes, symbols
      tr-chart      GPU chart rendering and markers

The unattended paper runner starts with the app and continues independently of the visible UI tabs. Paper fills, positions, alerts, and completed trades are restored after restart.

## Data and persistence

The canonical market series is persisted Bybit 1m BTCUSDT data. Testing and paper execution use only 1m through 9m deterministic local resamples; every strategy interval is derived locally from the persisted 1m source feed.

Live WebSocket events are persisted before they can drive decisions. REST is used for initial history, reconnect recovery, and read-only account snapshots. Sample or synthetic market data is not permitted in the BTC runtime.

Runtime data is stored under:

    ~/Library/Application Support/bybit-btc-trader/

Important stores:

| Store | Purpose |
|---|---|
| bars.sqlite3 | Candles, quotes/BBO, funding/events, optimizer evidence, winning strategies, direction audit rows |
| state.sqlite3 | Paper balance, positions, trades, alerts, active strategy, scheduler state |
| learning.sqlite3 | Persistent incremental JEPA weights and local trading state |
| strategies/US-BTCUSDT/ | Active BTCUSDT paper strategy |
| reference/pybit/ | Local clone of Bybit's official `bybit-exchange/pybit` v5 reference SDK |

## Backtesting and optimization

The DRBT-Grid engine evaluates causal completed 1m–9m locally aggregated candles with long and short entries, volume gates, stop-loss, take-profit, trailing stops, isolated 9x margin, Bybit fees, and walk-forward validation over the trailing 12 hours plus real indicator warmup candles. A promotion must have at least one trade, positive PnL, and strictly less than 15% maximum drawdown; among eligible unified results, the highest PnL wins. Win rate remains visible for analysis but is not a promotion veto. Paper execution activates only a fresh paired long/short winner created within the latest 12 hours, so standalone directional rows and old winners can never be traded.

Risk exits use the same shared `RiskTracker` in backtesting and paper execution. In addition to the selected per-interval stop, target, and trailing parameters, it protects a small net-positive move after fees and applies an adaptive direction-aware trail. Exit values are selected together with each interval's grid and entry parameters from the rolling data, because exit-only results on weak or sparse samples are not promoted.

The optimizer evaluates up to 100,000 randomized, deduplicated parameter combinations per sweep, balanced between long and short directions. Long and short candidate groups run concurrently, then the best same-interval pair is replayed together as one account on each walk-forward OOS fold. The combined replay allows only one position, requires the existing position to close before reversing, and charges both sides' costs. Only that combined pair is persisted and promoted to local paper; individual long/short candidates are audit-only. Causal JEPA masks gate research backtest entries, while paper execution uses the unified technical signal and JEPA only for protective exits. Each interval records durable direction-run evidence, including candidate counts, even when a direction does not qualify for promotion.

Optimization starts automatically with the app and repeats 15 minutes after the previous cycle completes. Open paper positions are never replaced by a newly optimized strategy.

Paper charts and backtest/winning-strategy charts are separate, but an open backtest pane follows the currently promoted interval and reloads combined long/short markers after promotion. Backtest markers remain snapshot-based between promotions and use the same one-position reversal model as the optimizer.

## Local JEPA

JEPA trains incrementally from persisted BTCUSDT bars and supplies causal regime information to optimization. Its learned weights are persisted in learning.sqlite3. The trading engine has no external LLM, provider, NVIDIA NIM, prompt, or agent-decision dependency.

JEPA cannot override hard stop-loss or trailing-stop exits. It may trigger a protective close when its completed-candle forecast confidently opposes an open position. No model can change the BTCUSDT-only instrument rule or create an entry without a matching paper signal.

## Build and run

Requirements: macOS 14+, Apple Silicon recommended, Rust 1.85+.

    cargo run --release --bin bybit-btc-trader

Run tests and checks:

    cargo test --workspace
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings
    git diff --check

The current BTC validation suite covers 103 application tests, 40 passing strategy tests, and 3 ignored legacy multi-symbol compatibility tests, plus the BTC interval/backtest integration tests. Warnings from unused legacy UI compatibility paths do not affect the BTC trading engine.

Build and deploy:

    cargo build --release --bin bybit-btc-trader
    ./scripts/bundle-macos.sh
    ditto 'target/release/Bybit BTC Alpha Momentum Trader.app' '/Applications/Bybit BTC Alpha Momentum Trader.app'
    open '/Applications/Bybit BTC Alpha Momentum Trader.app'

## Diagnostics

    DATA="$HOME/Library/Application Support/bybit-btc-trader"
    ps -axo pid,command | rg 'bybit-btc-trader' | rg -v rg

    sqlite3 "$DATA/state.sqlite3" "select json_extract(payload,'$.paper_balance'), json_array_length(json_extract(payload,'$.positions')), json_array_length(json_extract(payload,'$.trade_history')) from paper_state where id=1;"

    sqlite3 "$DATA/bars.sqlite3" "select direction, count(*), max(completed_at) from optimizer_direction_runs group by direction;"

Reset the local paper account using Settings, Trading, Reset Bybit BTCUSDT Paper Account. This clears local positions, trades, alerts, and paper balance history; it does not affect Bybit and does not place orders.

## Safety

Backtests and paper results are research outputs, not financial advice or a performance guarantee. Live mirroring is hard-disabled (`LIVE_MIRROR_ENABLED = false`) until explicitly authorized by the project owner; the current application places paper orders only.
