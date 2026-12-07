use crate::backtest::{
    run_backtest_range_with_jepa_and_ai_mask, run_backtest_with_jepa_and_ai_mask, run_backtest_with_jepa_mask,
    run_combined_backtest_range_with_jepa_and_ai_masks, stitch_walk_forward_results,
};
use crate::exits::RiskTracker;
use crate::grid::{evaluate_signals, get_market_session_phase, utc_to_us_eastern};
use crate::model::{
    BacktestResult, DEFAULT_TESTING_BALANCE, GridLevels, MarketSessionPhase, PaperPosition, SignalAlert,
    SignalAlertType, StrategyParams, SymbolPaperConfig, Trade, TradeStrategySnapshot,
};
use crate::optimizer::{
    MIN_PROMOTION_TRADES, STRATEGY_INTERVALS, aggregate_bars, format_interval_label, generate_jepa_informed_candidates,
    is_promotion_eligible, merge_bar_series, normalize_strategy_interval, resolve_interval_bars, strategy_timeframe,
};
use crate::storage::{
    load_latest_unified_promoted, load_symbol_strategy, load_trading_system, save_symbol_strategy, save_trading_system,
};
use anyhow::{Result, bail};
use rusqlite::params;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use tr_core::{Bar, Timeframe};

#[derive(Debug, Default)]
struct OptimizationRuntime {
    inflight: AtomicBool,
    completed: AtomicU64,
    /// Unix timestamp of the last completed cycle, shared with the worker clone.
    completed_at_ts: AtomicU64,
    /// Unix timestamp of the last attempted cycle, including a pending AI bootstrap.
    attempted_at_ts: AtomicU64,
    /// Human-readable state from the detached research worker, surfaced by the UI bot.
    status: Mutex<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalDecision {
    None,
    Long,
    Short,
}

/// Selects one directional decision for a completed candle. If both sides
/// trigger on the same candle, the currently preferred direction is the
/// deterministic tie-breaker; callers must execute this decision at most once
/// for that candle.
fn select_signal_decision(
    prefer_short: bool,
    long_signal: Option<&crate::model::StrategySignal>,
    short_signal: Option<&crate::model::StrategySignal>,
) -> SignalDecision {
    select_signal_decision_from_flags(
        prefer_short,
        long_signal.is_some_and(|signal| signal.long_signal),
        short_signal.is_some_and(|signal| signal.long_signal),
    )
}

fn select_signal_decision_from_flags(prefer_short: bool, long: bool, short: bool) -> SignalDecision {
    match (prefer_short, long, short) {
        (true, _, true) => SignalDecision::Short,
        (false, true, _) => SignalDecision::Long,
        (true, true, false) => SignalDecision::Long,
        (false, false, true) => SignalDecision::Short,
        _ => SignalDecision::None,
    }
}

fn best_in_sample_candidate(
    symbol: &str,
    interval: usize,
    train_bars: &[Bar],
    train_mask: &[bool],
    train_ai_mask: &[bool],
    capital: f64,
    candidates: Vec<StrategyParams>,
) -> Option<(StrategyParams, bool, f64)> {
    let mut best: Option<(StrategyParams, bool, f64)> = None;
    for cand in candidates {
        let tr_res = run_backtest_with_jepa_and_ai_mask(
            symbol,
            interval,
            train_bars,
            &cand,
            capital,
            0.95,
            2.0,
            0.0,
            train_mask,
            train_ai_mask,
        );
        if tr_res.total_trades < MIN_PROMOTION_TRADES {
            continue;
        }
        let qualified = is_promotion_eligible(&tr_res);
        let score = tr_res.total_return_pct - tr_res.max_drawdown * 1e-6;
        if best
            .as_ref()
            .is_none_or(|(_, old_q, old_score)| (qualified && !*old_q) || (qualified == *old_q && score > *old_score))
        {
            best = Some((cand, qualified, score));
        }
    }
    best
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PersistedPaperState {
    #[serde(default = "default_state_version")]
    version: u32,
    active_symbol: String,
    active_interval: usize,
    active_params: StrategyParams,
    running: bool,
    positions: HashMap<String, PaperPosition>,
    total_super_balance: f64,
    paper_balance: f64,
    last_trade: Option<Trade>,
    trade_history: Vec<Trade>,
    last_alert: Option<SignalAlert>,
    recent_alerts: Vec<SignalAlert>,
    last_traded_bar_time: HashMap<String, i64>,
    last_alerted_bar_time: HashMap<String, i64>,
    #[serde(default)]
    last_backtest_completed_ts: Option<i64>,
    #[serde(default)]
    last_session_open: Option<bool>,
    #[serde(default)]
    strategy_lock_until_ts: Option<i64>,
    #[serde(default)]
    last_strategy_promotion_ts: Option<i64>,
    status_message: String,
}

#[derive(Debug, Clone)]
pub struct PaperAccountSnapshot {
    pub paper_balance: f64,
    pub positions: HashMap<String, PaperPosition>,
    pub trade_history: Vec<Trade>,
}

impl Default for PaperAccountSnapshot {
    fn default() -> Self {
        Self { paper_balance: DEFAULT_TESTING_BALANCE, positions: HashMap::new(), trade_history: Vec::new() }
    }
}

/// Reads the persisted paper account balance and positions without constructing a `PaperTradingBot`.
pub fn load_paper_account_snapshot(root: &std::path::Path) -> Result<PaperAccountSnapshot> {
    let state = load_persisted_state(root)?;
    let Some(state) = state else { return Ok(PaperAccountSnapshot::default()) };
    if state.version != 1 {
        bail!("unsupported paper state version {}", state.version);
    }
    Ok(PaperAccountSnapshot {
        paper_balance: state.paper_balance,
        positions: sanitize_btc_positions(state.positions),
        trade_history: state.trade_history,
    })
}

#[derive(Debug, Clone, Default)]
pub struct PaperChartState {
    pub positions: HashMap<String, PaperPosition>,
    pub alerts: Vec<SignalAlert>,
}

/// Reads the durable autonomous-paper fills used by standard watchlist charts.
pub fn load_paper_chart_state(root: &std::path::Path) -> Result<PaperChartState> {
    let Some(state) = load_persisted_state(root)? else { return Ok(PaperChartState::default()) };
    Ok(PaperChartState { positions: sanitize_btc_positions(state.positions), alerts: state.recent_alerts })
}

fn sanitize_btc_positions(positions: HashMap<String, PaperPosition>) -> HashMap<String, PaperPosition> {
    positions
        .into_iter()
        .filter_map(|(key, mut position)| {
            let canonical = tr_data::BYBIT_SYMBOL;
            if !key.eq_ignore_ascii_case(canonical)
                || !position.symbol.eq_ignore_ascii_case(canonical)
                || !position.qty.is_finite()
                || position.qty <= 0.0
            {
                return None;
            }
            position.symbol = canonical.to_string();
            Some((canonical.to_string(), position))
        })
        .take(1)
        .collect()
}

fn runtime_dir(root: &std::path::Path) -> PathBuf {
    if root.file_name().is_some_and(|name| name == "bybit-btc-trader") {
        root.to_path_buf()
    } else {
        root.join("bybit-btc-trader")
    }
}

fn load_persisted_state(root: &std::path::Path) -> Result<Option<PersistedPaperState>> {
    let path = runtime_dir(root).join("state.sqlite3");
    if !path.exists() {
        return Ok(None);
    }
    let conn = rusqlite::Connection::open(path)?;
    conn.execute_batch("CREATE TABLE IF NOT EXISTS paper_state (id INTEGER PRIMARY KEY CHECK(id=1), payload TEXT NOT NULL, updated_at INTEGER NOT NULL);")?;
    let payload = conn.query_row("SELECT payload FROM paper_state WHERE id=1", [], |row| row.get::<_, String>(0));
    match payload {
        Ok(raw) => Ok(Some(serde_json::from_str(&raw)?)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn default_state_version() -> u32 {
    1
}

/// Summary report produced when scanning and culling candidate instruments against Alpha Strategy rules.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PortfolioCullReport {
    pub qualified: Vec<BacktestResult>,
    pub culled: Vec<(String, String, BacktestResult)>,
}

/// Local paper-trading autonomous bot engine managing 24x7 Bybit BTCUSDT perpetuals.
/// Hard rule: live paper trading can only have at most ONE position open globally.
#[derive(Debug, Clone)]
pub struct PaperTradingBot {
    pub bybit: tr_data::BybitClient,
    pub config_root: PathBuf,
    pub active_symbol: String,
    pub active_interval: usize,
    pub active_params: StrategyParams,
    pub session_phase: MarketSessionPhase,
    pub running: bool,
    /// Active positions tracked by symbol. Invariant: at most ONE BTCUSDT position globally.
    pub positions: HashMap<String, PaperPosition>,
    /// Total Starting / Reference Account Balance (USD).
    pub total_super_balance: f64,
    /// Available Cash Balance (USD).
    pub paper_balance: f64,
    pub live_bybit_balance: Option<f64>,
    pub last_trade: Option<Trade>,
    pub trade_history: Vec<Trade>,
    pub last_alert: Option<SignalAlert>,
    pub recent_alerts: Vec<SignalAlert>,
    /// Tracks the bar timestamp for which an entry trade/alert has already executed.
    /// Strictly enforces: ONLY ONE alert and ONE trade per new signal/bar. Never re-flags old bars.
    pub last_traded_bar_time: HashMap<String, i64>,
    pub last_alerted_bar_time: HashMap<String, i64>,
    /// Accumulated 1-minute candle history per symbol (seeded with 1,000 candles, appending new ones).
    pub candle_history: HashMap<String, Vec<Bar>>,
    last_saved_1m_sig: HashMap<String, (i64, u64, u64, u64, u64, u64)>,
    /// In-memory throttle so persistent JEPA training runs once per new closed candle.
    last_jepa_bar_ts: HashMap<String, i64>,
    /// Latest JEPA forecast for each symbol. The forecast is refreshed only when
    /// a new completed strategy candle arrives, then remains available for the
    /// intrabar exit path between candles.
    last_jepa_forecast: HashMap<String, crate::jepa::JepaForecast>,
    optimization_runtime: Arc<OptimizationRuntime>,
    last_seen_optimization: u64,
    /// Unix timestamp (seconds) when the last backtest/optimization completed (re-runs every 60 min after completion).
    pub last_backtest_completed_ts: Option<i64>,
    pub last_session_open: Option<bool>,
    /// Unix timestamp through which the active paper strategy is immutable.
    pub strategy_lock_until_ts: Option<i64>,
    /// Unix timestamp of the most recent active-strategy promotion.
    pub last_strategy_promotion_ts: Option<i64>,
    pub last_discovery_ts: Option<i64>,
    pub pending_full_universe_test: bool,
    pub ingestion_cursor: usize,
    pub fetch_status: String,
    pub active_universe_count: usize,
    pub candle_ingestion_progress: String,
    pub backtest_cycle_status: String,
    pub top_six_candidates: Vec<BacktestResult>,
    pub status_message: String,
    // Active symbol convenience projections for UI:
    pub position_qty: f64,
    pub entry_price: f64,
    pub peak_price: f64,
    pub trailing_armed: bool,
}

impl PaperTradingBot {
    const MAX_RECENT_ALERTS: usize = 500;
    /// Keep live paper sizing aligned with the 95% allocation used by every
    /// backtest/optimization run, leaving a cash buffer for fees and recovery.
    const PAPER_ALLOCATION: f64 = 0.95;
    pub const MAX_WATCHLIST_SYMBOLS: usize = 40;

    pub fn new(config_root: PathBuf) -> Self {
        let mut bot = Self {
            bybit: tr_data::BybitClient::new(),
            config_root,
            active_symbol: tr_data::BYBIT_SYMBOL.to_string(),
            active_interval: 1,
            active_params: StrategyParams::default(),
            session_phase: MarketSessionPhase::OpenSessionActive,
            running: true,
            positions: HashMap::new(),
            position_qty: 0.0,
            entry_price: 0.0,
            peak_price: 0.0,
            trailing_armed: false,
            total_super_balance: DEFAULT_TESTING_BALANCE,
            paper_balance: DEFAULT_TESTING_BALANCE,
            live_bybit_balance: None,
            last_trade: None,
            trade_history: Vec::new(),
            last_alert: None,
            recent_alerts: Vec::new(),
            last_traded_bar_time: HashMap::new(),
            last_alerted_bar_time: HashMap::new(),
            candle_history: HashMap::new(),
            last_saved_1m_sig: HashMap::new(),
            last_jepa_bar_ts: HashMap::new(),
            last_jepa_forecast: HashMap::new(),
            optimization_runtime: Arc::new(OptimizationRuntime::default()),
            last_seen_optimization: 0,
            last_backtest_completed_ts: None,
            last_session_open: None,
            strategy_lock_until_ts: None,
            last_strategy_promotion_ts: None,
            last_discovery_ts: None,
            pending_full_universe_test: false,
            ingestion_cursor: 0,
            fetch_status: "Idle".to_string(),
            active_universe_count: 0,
            candle_ingestion_progress: "Idle".to_string(),
            backtest_cycle_status: "Pending".to_string(),
            top_six_candidates: Vec::new(),
            status_message: "Initialized".to_string(),
        };
        let _ = bot.reload_config();
        if let Err(e) = bot.restore_state() {
            tracing::warn!("Paper state restore failed; retaining configured defaults: {e:#}");
        } else if let Err(e) = bot.persist_state() {
            tracing::warn!("Canonical BTCUSDT paper state migration could not be saved: {e:#}");
        }
        if !bot.positions.is_empty()
            && let Ok(mut sys) = load_trading_system(&bot.config_root)
        {
            let prev = sys.active_symbols.clone();
            bot.ensure_open_positions_in_list(&mut sys.active_symbols);
            if sys.active_symbols != prev {
                let _ = save_trading_system(&bot.config_root, &sys);
            }
        }
        bot.start_persisted_market_feed();
        bot
    }

    /// Starts the persistent Bybit public feed when a Tokio runtime is
    /// available. The unattended runner constructs the bot before creating
    /// its runtime, so it calls this again from inside that runtime; the
    /// initial call here remains useful for runtime-owned callers and tests.
    pub(crate) fn start_persisted_market_feed(&self) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let bybit = self.bybit.clone();
        let cache_path = runtime_dir(&self.config_root).join("bars.sqlite3");
        tokio::spawn(async move {
            let (tx, mut rx) = tokio::sync::mpsc::channel(256);
            let reader = tokio::spawn(async move { bybit.run_public_websocket_persisted(cache_path, tx).await });
            while rx.recv().await.is_some() {}
            let _ = reader.await;
        });
    }

    /// Reconciles the authenticated exchange position before the first restart
    /// tick. A position found on Bybit is adopted into the local paper state so
    /// the risk loop resumes managing it; a mismatch fails closed rather than
    /// allowing a new entry or an unsafe overwrite.
    pub(crate) async fn reconcile_live_position(&mut self) -> Result<()> {
        if !self.bybit.has_read_credentials() {
            return Ok(());
        }
        let exchange = self.bybit.live_btc_position_details().await?;
        let local = self.positions.get(tr_data::BYBIT_SYMBOL).cloned();
        match (exchange, local) {
            (Some((is_long, qty, entry_price)), None) => {
                let mut params = self.active_params.clone();
                params.direction =
                    if is_long { crate::model::TradeDirection::Long } else { crate::model::TradeDirection::Short };
                self.positions.insert(
                    tr_data::BYBIT_SYMBOL.to_string(),
                    PaperPosition {
                        symbol: tr_data::BYBIT_SYMBOL.to_string(),
                        qty,
                        entry_price,
                        peak_price: entry_price,
                        trailing_armed: false,
                        trailing_stop_price: None,
                        entry_time: chrono::Utc::now().to_rfc3339(),
                        strategy_snapshot: Some(TradeStrategySnapshot {
                            symbol: tr_data::BYBIT_SYMBOL.to_string(),
                            interval: self.active_interval,
                            params,
                            entry_grid: GridLevels {
                                bottom: entry_price,
                                lower_mid: entry_price,
                                upper_mid: entry_price,
                                top: entry_price,
                                levels: vec![entry_price],
                            },
                            exit_grid: None,
                        }),
                    },
                );
                self.sync_active_projections();
                self.status_message = format!(
                    "RESTART RECONCILIATION: adopted open Bybit {} BTCUSDT position ({qty:.3} @ {entry_price:.2})",
                    if is_long { "LONG" } else { "SHORT" }
                );
                self.persist_state()?;
            }
            (Some((is_long, qty, _)), Some(local)) => {
                let local_is_long = !matches!(
                    local.strategy_snapshot.as_ref().map(|s| &s.params.direction),
                    Some(crate::model::TradeDirection::Short)
                );
                if local_is_long != is_long || (local.qty - qty).abs() > 0.0005 {
                    self.running = false;
                    self.status_message = format!(
                        "FAIL-CLOSED RESTART RECONCILIATION: local/exchange BTCUSDT mismatch (local {} {:.3}, exchange {} {:.3})",
                        if local_is_long { "LONG" } else { "SHORT" },
                        local.qty,
                        if is_long { "LONG" } else { "SHORT" },
                        qty
                    );
                    self.persist_state()?;
                }
            }
            (None, Some(_)) => {
                self.running = false;
                self.status_message =
                    "FAIL-CLOSED RESTART RECONCILIATION: local BTCUSDT position has no Bybit counterpart".to_string();
                self.persist_state()?;
            }
            (None, None) => {}
        }
        Ok(())
    }

    async fn fetch_1m_qfex(&self, sym: &str, limit: usize) -> Vec<Bar> {
        if sym.eq_ignore_ascii_case(tr_data::BYBIT_SYMBOL) {
            // The dedicated Bybit WebSocket persists each kline before the paper
            // loop wakes. Prefer that current cache so interval construction is
            // driven by the low-latency stream; use REST only for startup,
            // backfill, or recovery when the stream is stale.
            let cache_path = runtime_dir(&self.config_root).join("bars.sqlite3");
            if let Ok(cache) = tr_data::BarCache::open(&cache_path)
                && let Ok(cached) = cache.load(sym, Timeframe::M1, limit)
                && cached.len() >= limit
                && cached.last().is_some_and(|bar| chrono::Utc::now().timestamp() - bar.ts <= 120)
            {
                return cached;
            }
            return self
                .bybit
                .fetch_recent_1m_candles(limit)
                .await
                .unwrap_or_default()
                .into_iter()
                .rev()
                .take(limit)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
        }
        Vec::new()
    }

    async fn fetch_last_price_qfex(&self, sym: &str) -> Result<f64> {
        if sym.eq_ignore_ascii_case(tr_data::BYBIT_SYMBOL) {
            if let Some((bid, ask)) = self.bybit.best_bid_ask().await {
                return Ok((bid + ask) * 0.5);
            }
            return self.bybit.fetch_last_price().await;
        }
        bail!("symbol {sym} is outside the fixed BTCUSDT universe")
    }

    fn merge_candles_map(map: &mut HashMap<String, Vec<Bar>>, symbol: &str, new_bars: Vec<Bar>) -> Vec<Bar> {
        let merged = {
            let entry = map.entry(symbol.to_string()).or_default();
            merge_bar_series(entry, &new_bars)
        };
        map.insert(symbol.to_string(), merged.clone());
        merged
    }

    /// Merges newly fetched candles into the accumulated `candle_history` for `symbol`,
    /// preserving all historical bars and appending/updating newer ones by timestamp.
    fn merge_candles(&mut self, symbol: &str, new_bars: Vec<Bar>) -> Vec<Bar> {
        Self::merge_candles_map(&mut self.candle_history, symbol, new_bars)
    }

    fn state_db_path(&self) -> PathBuf {
        runtime_dir(&self.config_root).join("state.sqlite3")
    }

    fn record_alert(&mut self, alert: SignalAlert) {
        self.last_alert = Some(alert.clone());
        self.recent_alerts.push(alert);
        let excess = self.recent_alerts.len().saturating_sub(Self::MAX_RECENT_ALERTS);
        if excess > 0 {
            self.recent_alerts.drain(..excess);
        }
    }

    /// Atomically persists the complete local paper account. Remote alerts are deliberately
    /// excluded from this transaction: execution never waits for notification delivery.
    pub fn persist_state(&self) -> Result<()> {
        std::fs::create_dir_all(runtime_dir(&self.config_root))?;
        let state = PersistedPaperState {
            version: 1,
            active_symbol: self.active_symbol.clone(),
            active_interval: self.active_interval,
            active_params: self.active_params.clone(),
            running: self.running,
            positions: self.positions.clone(),
            total_super_balance: self.total_super_balance,
            paper_balance: self.paper_balance,
            last_trade: self.last_trade.clone(),
            trade_history: self.trade_history.clone(),
            last_alert: self.last_alert.clone(),
            recent_alerts: self.recent_alerts.clone(),
            last_traded_bar_time: self.last_traded_bar_time.clone(),
            last_alerted_bar_time: self.last_alerted_bar_time.clone(),
            last_backtest_completed_ts: self.last_backtest_completed_ts,
            last_session_open: self.last_session_open,
            strategy_lock_until_ts: self.strategy_lock_until_ts,
            last_strategy_promotion_ts: self.last_strategy_promotion_ts,
            status_message: self.status_message.clone(),
        };
        let conn = rusqlite::Connection::open(self.state_db_path())?;
        conn.execute_batch("CREATE TABLE IF NOT EXISTS paper_state (id INTEGER PRIMARY KEY CHECK(id=1), payload TEXT NOT NULL, updated_at INTEGER NOT NULL);")?;
        conn.execute("INSERT INTO paper_state(id,payload,updated_at) VALUES (1,?1,unixepoch()) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload, updated_at=excluded.updated_at", params![serde_json::to_string(&state)?])?;
        Ok(())
    }

    fn restore_state(&mut self) -> Result<()> {
        let Some(state) = load_persisted_state(&self.config_root)? else { return Ok(()) };
        if state.version != 1 {
            bail!("unsupported paper state version {}", state.version);
        }
        self.active_symbol = tr_data::BYBIT_SYMBOL.to_string();
        self.active_interval = normalize_strategy_interval(state.active_interval);
        self.active_params = state.active_params;
        // Migrate older persisted BTC paper states that predate mandatory
        // trailing protection. Existing state must not silently disable the
        // new risk layer after a restart.
        let defaults = StrategyParams::default();
        if self.active_params.trailing_activation_pct <= 0.0 {
            self.active_params.trailing_activation_pct = defaults.trailing_activation_pct;
        }
        if self.active_params.trailing_stop_pct <= 0.0 {
            self.active_params.trailing_stop_pct = defaults.trailing_stop_pct;
        }
        self.running = state.running;
        self.positions = sanitize_btc_positions(state.positions);
        self.total_super_balance = state.total_super_balance;
        self.paper_balance = state.paper_balance;
        self.last_trade = state.last_trade;
        self.trade_history = state.trade_history;
        self.last_alert = state.last_alert;
        self.recent_alerts = state.recent_alerts;
        let excess = self.recent_alerts.len().saturating_sub(Self::MAX_RECENT_ALERTS);
        if excess > 0 {
            self.recent_alerts.drain(..excess);
        }
        self.last_traded_bar_time = state.last_traded_bar_time;
        self.last_alerted_bar_time = state.last_alerted_bar_time;
        self.last_backtest_completed_ts = state.last_backtest_completed_ts;
        self.last_session_open = state.last_session_open;
        self.strategy_lock_until_ts = state.strategy_lock_until_ts;
        self.last_strategy_promotion_ts = state.last_strategy_promotion_ts;
        self.status_message = state.status_message;
        self.sync_active_projections();
        Ok(())
    }

    /// Checks if a symbol currently has an active open position.
    /// Strictly enforces: at most ONE position open per symbol.
    pub fn has_open_position(&self, symbol: &str) -> bool {
        self.positions.get(symbol).map(|p| p.qty > 0.0).unwrap_or(false)
    }

    pub fn has_any_open_position(&self) -> bool {
        self.positions.values().any(|p| p.qty > 0.0)
    }

    pub fn strategy_is_locked(&self) -> bool {
        self.strategy_lock_until_ts.is_some_and(|until| chrono::Utc::now().timestamp() < until)
    }

    pub fn strategy_promotion_cooldown_active(&self) -> bool {
        self.last_strategy_promotion_ts.is_some_and(|last| chrono::Utc::now().timestamp() - last < 12 * 3_600)
    }

    /// Returns a reference to the active position for a symbol if one exists.
    pub fn position_for(&self, symbol: &str) -> Option<&PaperPosition> {
        self.positions.get(symbol)
    }

    /// Syncs projection fields for the active symbol so UI metric cards render correctly.
    pub fn sync_active_projections(&mut self) {
        if let Some(pos) = self.positions.get(&self.active_symbol) {
            self.position_qty = pos.qty;
            self.entry_price = pos.entry_price;
            self.peak_price = pos.peak_price;
            self.trailing_armed = pos.trailing_armed;
        } else {
            self.position_qty = 0.0;
            self.entry_price = 0.0;
            self.peak_price = 0.0;
            self.trailing_armed = false;
        }
    }

    async fn mirror_live_order(
        &self,
        is_buy: bool,
        qty: f64,
        price: f64,
        reduce_only: bool,
        emergency: bool,
        link_prefix: &str,
    ) -> Result<()> {
        if cfg!(test) || !tr_data::LIVE_MIRROR_ENABLED {
            return Ok(());
        }
        if !self.bybit.has_read_credentials() {
            anyhow::bail!("live mirror requires Bybit API credentials in the project Keychain");
        }
        let live_position = self.bybit.live_btc_position().await?;
        if reduce_only {
            let Some((live_is_long, live_qty)) = live_position else {
                anyhow::bail!("live exit blocked: Bybit has no BTCUSDT position to reduce");
            };
            let expected_is_long = !is_buy;
            if live_is_long != expected_is_long || live_qty + 1e-9 < qty {
                anyhow::bail!(
                    "live exit blocked: account position mismatch (side={}, qty={:.3}, expected_side={}, qty={:.3})",
                    if live_is_long { "LONG" } else { "SHORT" },
                    live_qty,
                    if expected_is_long { "LONG" } else { "SHORT" },
                    qty
                );
            }
        } else if live_position.is_some() {
            anyhow::bail!("live entry blocked: Bybit already has a BTCUSDT position");
        }
        let order_link_id = format!("BTCMIRROR-{}-{}", link_prefix, chrono::Utc::now().timestamp_millis());
        let response =
            self.bybit.place_live_mirror_order(is_buy, qty, price, reduce_only, emergency, &order_link_id).await?;
        let order_id = response["result"]["orderId"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("Bybit accepted mirror request without an order ID"))?;
        if let Ok(mut cache) = tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3")) {
            let _ = cache.store_market_event(
                "live_order",
                chrono::Utc::now().timestamp(),
                &serde_json::json!({
                    "order_id": order_id,
                    "order_link_id": order_link_id,
                    "side": if is_buy { "Buy" } else { "Sell" },
                    "qty": qty,
                    "price": price,
                    "reduce_only": reduce_only,
                    "emergency": emergency,
                    "ts": chrono::Utc::now().timestamp()
                })
                .to_string(),
            );
        }
        tracing::info!(order_id, order_link_id, "live Bybit order mirrored from paper signal");
        Ok(())
    }

    /// Reloads portfolio and active symbol strategy from disk.
    pub fn reload_config(&mut self) -> Result<()> {
        if self.strategy_is_locked() || self.strategy_promotion_cooldown_active() {
            self.sync_active_projections();
            return Ok(());
        }
        let _sys = load_trading_system(&self.config_root)?;
        self.active_symbol = tr_data::BYBIT_SYMBOL.to_string();
        // A live position owns its entry snapshot, so do not hot-swap the
        // active strategy underneath it during a restart.  Once flat, the
        // newest complete unified winner is authoritative; the compatibility
        // paper config is only a fallback for a fresh/unpromoted install.
        if !self.has_any_open_position()
            && let Some((interval, long_params, _short_params, _result)) =
                load_latest_unified_promoted(&self.config_root, &self.active_symbol)
        {
            self.active_interval = normalize_strategy_interval(interval);
            self.active_params = long_params;
        } else {
            let strat = load_symbol_strategy(&self.config_root, &self.active_symbol)?;
            self.active_interval = normalize_strategy_interval(strat.interval);
            self.active_params = strat.params;
        }
        self.sync_active_projections();
        let pos_str = if self.position_qty > 0.0 {
            format!("Open: {:.3} shs @ ${:.2}", self.position_qty, self.entry_price)
        } else {
            "Flat".to_string()
        };
        let iv_lbl = format_interval_label(self.active_interval);
        self.status_message = format!("Active: {} ({}, {})", self.active_symbol, iv_lbl, pos_str);
        Ok(())
    }

    /// Switches the active trading symbol; each symbol independently maintains its own single position.
    pub fn switch_symbol(&mut self, new_symbol: &str) -> Result<()> {
        tr_data::validate_symbol(new_symbol)?;
        let normalized = tr_data::BYBIT_SYMBOL.to_string();
        self.active_symbol = normalized.clone();

        // Update trading_system.json
        if let Ok(mut sys) = load_trading_system(&self.config_root) {
            sys.active_symbol = normalized.clone();
            if !sys.active_symbols.contains(&normalized) {
                sys.active_symbols.push(normalized.clone());
            }
            sys.active_symbols.retain(|s| {
                let u = s.trim().to_ascii_uppercase();
                !u.starts_with("AU.") && !u.ends_with(".AX") && !u.ends_with(" AU EQUITY")
            });
            let _ = save_trading_system(&self.config_root, &sys);
        }

        // Load the symbol strategy or initialize the first supported aggregate interval.
        let strat = load_symbol_strategy(&self.config_root, &normalized).unwrap_or_else(|_| SymbolPaperConfig {
            symbol: normalized.clone(),
            interval: STRATEGY_INTERVALS[0],
            mode: "PAPER".to_string(),
            params: StrategyParams::default(),
            short_params: None,
            run_id: format!("{}-INIT", normalized.replace('.', "-")),
            updated_at: chrono::Utc::now().to_rfc3339(),
        });
        self.active_interval = normalize_strategy_interval(strat.interval);
        self.active_params = strat.params;

        self.sync_active_projections();
        let pos_str = if self.position_qty > 0.0 {
            format!("Open: {:.3} shs @ ${:.2}", self.position_qty, self.entry_price)
        } else {
            "Flat".to_string()
        };
        let iv_lbl = format_interval_label(self.active_interval);
        self.status_message = format!("Switched to {} ({}, {})", self.active_symbol, iv_lbl, pos_str);
        self.persist_state()?;
        Ok(())
    }

    /// Promotes an optimized winner to active paper strategy; enforces flat check on target symbol.
    pub fn promote_winner(&mut self, symbol: &str, interval: usize, params: StrategyParams) -> Result<()> {
        if self.strategy_is_locked() {
            bail!("HARD RULE: active strategy is locked until {}", self.strategy_lock_until_ts.unwrap_or_default());
        }
        if self.strategy_promotion_cooldown_active() {
            bail!(
                "HARD RULE: strategy promotion cooldown is active until {}",
                self.last_strategy_promotion_ts.unwrap_or_default() + 12 * 3_600
            );
        }
        let qfex_sym = tr_data::to_qfex_symbol(symbol);
        if self.has_open_position(&qfex_sym) || self.has_open_position(symbol) {
            bail!("HARD RULE: Cannot promote strategy for {} while holding an open position in it", symbol);
        }

        let norm_iv = normalize_strategy_interval(interval);
        let short_params =
            load_symbol_strategy(&self.config_root, &qfex_sym).ok().and_then(|config| config.short_params);
        let config = SymbolPaperConfig {
            symbol: qfex_sym.clone(),
            interval: norm_iv,
            mode: "PAPER".to_string(),
            params: params.clone(),
            short_params,
            run_id: format!("{}-SWEEP-{}", qfex_sym.replace('.', "-"), chrono::Utc::now().format("%Y%m%d-%H%M%S")),
            updated_at: chrono::Utc::now().to_rfc3339(),
        };

        save_symbol_strategy(&self.config_root, &config)?;

        if tr_data::to_qfex_symbol(&self.active_symbol) == qfex_sym {
            self.active_interval = config.interval;
            self.active_params = params;
            self.last_strategy_promotion_ts = Some(chrono::Utc::now().timestamp());
            self.sync_active_projections();
            self.status_message =
                format!("Promoted new strategy for {} ({})", qfex_sym, format_interval_label(config.interval));
            self.persist_state()?;
        }
        Ok(())
    }

    /// Executes a causal completed-candle backtest using Bybit isolated 9x sizing & taker fees.
    pub fn run_backtest(&self, symbol: &str, bars: &[Bar], params: &StrategyParams) -> BacktestResult {
        let capital = self.total_super_balance.max(DEFAULT_TESTING_BALANCE);
        let iv = normalize_strategy_interval(self.active_interval);
        let agg = resolve_interval_bars(bars, None, iv);
        let eval_bars = if agg.len() < 10 { bars } else { &agg };
        let ai_mask = vec![true; eval_bars.len()];
        run_backtest_with_jepa_and_ai_mask(
            symbol,
            iv,
            eval_bars,
            params,
            capital,
            0.95,
            2.0,
            0.0,
            &crate::jepa::evaluate_jepa_causal_mask_for_direction(
                eval_bars,
                matches!(params.direction, crate::model::TradeDirection::Short),
            ),
            &ai_mask,
        )
    }

    fn compute_wf_bounds_ts(eval_bars: &[Bar], score_start_ts: Option<i64>) -> Vec<Option<i64>> {
        let fold_fractions = [30usize, 44, 58, 72, 86, 100];
        let raw = if eval_bars.len() >= 75 {
            let idxs: Vec<usize> = fold_fractions.iter().map(|&pct| (eval_bars.len() * pct) / 100).collect();
            idxs.into_iter()
                .enumerate()
                .map(|(i, idx)| if i == fold_fractions.len() - 1 { None } else { Some(eval_bars[idx].ts) })
                .collect()
        } else if eval_bars.len() >= 35 {
            let split = ((eval_bars.len() * 65) / 100).max(20).min(eval_bars.len() - 10);
            vec![Some(eval_bars[split].ts), None]
        } else {
            Vec::new()
        };
        let Some(score_start_ts) = score_start_ts else { return raw };
        if eval_bars.last().is_none_or(|bar| bar.ts < score_start_ts) {
            return Vec::new();
        }
        let mut bounded = vec![Some(score_start_ts)];
        bounded.extend(raw.into_iter().flatten().filter(|ts| *ts > score_start_ts).map(Some));
        bounded.push(None);
        bounded.dedup();
        bounded
    }

    /// Runs autonomous parameter optimization across the configured aggregate intervals.
    pub fn run_optimization(
        &mut self,
        symbol: &str,
        bars: &[Bar],
        candidate_count: usize,
    ) -> Result<(StrategyParams, BacktestResult)> {
        self.run_optimization_with_hourly(symbol, bars, None, candidate_count)
    }

    /// Compatibility entry point; all intervals are derived solely from `bars` (the 1m series).
    pub fn run_optimization_with_hourly(
        &mut self,
        symbol: &str,
        bars: &[Bar],
        _legacy_bars_1h: Option<&[Bar]>,
        candidate_count: usize,
    ) -> Result<(StrategyParams, BacktestResult)> {
        // Hard rule: use the real trailing 12-hour BTCUSDT window plus only
        // preceding real candles needed to warm indicators and JEPA.
        const MAX_OPTIMIZATION_BARS: usize = tr_data::REQUIRED_ONE_MINUTE_BARS;
        let bars = if bars.len() > MAX_OPTIMIZATION_BARS { &bars[bars.len() - MAX_OPTIMIZATION_BARS..] } else { bars };
        let capital = self.total_super_balance.max(DEFAULT_TESTING_BALANCE);
        let score_start_ts = chrono::Utc::now().timestamp() - tr_data::TESTING_WINDOW_SECONDS;
        let mut best_interval = normalize_strategy_interval(self.active_interval);
        let mut best_params = self.active_params.clone();

        let initial_bars = resolve_interval_bars(bars, None, best_interval);
        let baseline_eval_bars = if initial_bars.len() < 10 { bars } else { &initial_bars };
        let baseline_wf_bounds = Self::compute_wf_bounds_ts(baseline_eval_bars, Some(score_start_ts));
        let initial_cutoff_ts = baseline_wf_bounds.first().copied().flatten();
        let baseline_mask = crate::jepa::evaluate_jepa_causal_mask_for_direction(
            baseline_eval_bars,
            matches!(best_params.direction, crate::model::TradeDirection::Short),
        );
        let baseline_ai_mask = vec![true; baseline_eval_bars.len()];
        let baseline_result = run_backtest_range_with_jepa_and_ai_mask(
            symbol,
            best_interval,
            baseline_eval_bars,
            &best_params,
            capital,
            0.95,
            2.0,
            0.0,
            &baseline_mask,
            &baseline_ai_mask,
            initial_cutoff_ts,
            None,
        );
        let mut best_result = baseline_result.clone();
        best_result.total_trades = 0;
        best_result.total_return_pct = 0.0;
        best_result.max_drawdown = f64::INFINITY;
        best_result.ending_equity = capital;
        best_result.trades.clear();
        // The only promotable object is a paired long/short configuration at
        // one interval, replayed as one account. Never retain a standalone
        // directional winner for paper execution.
        let mut best_pair: Option<(StrategyParams, StrategyParams, usize, BacktestResult)> = None;

        let count = candidate_count.clamp(16, 100_000);
        let train_seed_slice = match initial_cutoff_ts {
            Some(cutoff) => {
                let n = baseline_eval_bars.partition_point(|b| b.ts < cutoff);
                if n >= 6 { &baseline_eval_bars[..n] } else { baseline_eval_bars }
            }
            None => baseline_eval_bars,
        };
        // Seed generation only observes the earliest warmup training prefix (never future folds).
        let jepa_opt = crate::jepa::evaluate_jepa(train_seed_slice);
        let persisted_seeds = crate::storage::load_profitable_params(&self.config_root, symbol, 512);
        let warm_seeds: Vec<StrategyParams> = persisted_seeds.iter().map(|s| s.params.clone()).collect();
        let base_candidates =
            generate_jepa_informed_candidates(count, &self.active_params, jepa_opt.as_ref(), &warm_seeds);
        let mut any_interval_evaluated = false;

        let eval_intervals = crate::optimizer::active_intervals_for_ts(chrono::Utc::now().timestamp());
        for &iv in eval_intervals {
            let eval_bars = resolve_interval_bars(bars, None, iv);
            if eval_bars.len() < 10 {
                continue;
            }
            any_interval_evaluated = true;
            let iv_wf_bounds = Self::compute_wf_bounds_ts(&eval_bars, Some(score_start_ts));
            let eval_long_jepa_mask = crate::jepa::evaluate_jepa_causal_mask_for_direction(&eval_bars, false);
            let eval_short_jepa_mask = crate::jepa::evaluate_jepa_causal_mask_for_direction(&eval_bars, true);
            let eval_long_ai_mask = vec![true; eval_bars.len()];
            let eval_short_ai_mask = vec![true; eval_bars.len()];

            // Recompute the longest-interval JEPA forecast so regime bias reflects its structure cleanly.
            let interval_candidates;
            let candidates = if iv == 14 {
                let cut = iv_wf_bounds
                    .first()
                    .copied()
                    .flatten()
                    .map_or(eval_bars.len(), |ts| eval_bars.partition_point(|b| b.ts < ts));
                let warmup = if cut >= 6 { &eval_bars[..cut] } else { &eval_bars };
                let long_interval_jepa = crate::jepa::evaluate_jepa(warmup);
                interval_candidates = generate_jepa_informed_candidates(
                    count,
                    &self.active_params,
                    long_interval_jepa.as_ref(),
                    &warm_seeds,
                );
                &interval_candidates
            } else {
                &base_candidates
            };

            if iv_wf_bounds.len() >= 2 && eval_bars.len() >= 35 {
                let mut fold_results = Vec::with_capacity(iv_wf_bounds.len() - 1);
                let mut long_fold_results = Vec::with_capacity(iv_wf_bounds.len() - 1);
                let mut short_fold_results = Vec::with_capacity(iv_wf_bounds.len() - 1);
                let mut running_cap = capital;
                let mut long_running_cap = capital;
                let mut short_running_cap = capital;
                let mut latest_fold_params = self.active_params.clone();

                for pair in iv_wf_bounds.windows(2) {
                    let Some(start_ts) = pair[0] else { continue };
                    let end_ts = pair[1];
                    let train_count = eval_bars.partition_point(|b| b.ts < start_ts);
                    let end_count = end_ts.map_or(eval_bars.len(), |et| eval_bars.partition_point(|b| b.ts < et));
                    if train_count < 12 || end_count <= train_count {
                        continue;
                    }

                    let train_bars = &eval_bars[..train_count];
                    let train_long_mask = &eval_long_jepa_mask[..train_count];
                    let train_short_mask = &eval_short_jepa_mask[..train_count];
                    // Long and short candidates are independent research jobs. Run both
                    // pools concurrently so a strong long search cannot starve short testing.
                    let long_candidates: Vec<_> = candidates
                        .iter()
                        .filter(|p| matches!(p.direction, crate::model::TradeDirection::Long))
                        .cloned()
                        .collect();
                    let short_candidates: Vec<_> = candidates
                        .iter()
                        .filter(|p| matches!(p.direction, crate::model::TradeDirection::Short))
                        .cloned()
                        .collect();
                    let (long_best, short_best) = std::thread::scope(|scope| {
                        let long = scope.spawn(|| {
                            best_in_sample_candidate(
                                symbol,
                                iv,
                                train_bars,
                                train_long_mask,
                                &eval_long_ai_mask[..train_count],
                                capital,
                                long_candidates,
                            )
                        });
                        let short = scope.spawn(|| {
                            best_in_sample_candidate(
                                symbol,
                                iv,
                                train_bars,
                                train_short_mask,
                                &eval_short_ai_mask[..train_count],
                                capital,
                                short_candidates,
                            )
                        });
                        (long.join().ok().flatten(), short.join().ok().flatten())
                    });
                    let _ = crate::storage::record_optimizer_direction_run(
                        &self.config_root,
                        symbol,
                        iv,
                        "Long",
                        candidates.iter().filter(|p| matches!(p.direction, crate::model::TradeDirection::Long)).count(),
                    );
                    let _ = crate::storage::record_optimizer_direction_run(
                        &self.config_root,
                        symbol,
                        iv,
                        "Short",
                        candidates
                            .iter()
                            .filter(|p| matches!(p.direction, crate::model::TradeDirection::Short))
                            .count(),
                    );
                    let fold_oos = match (long_best.as_ref(), short_best.as_ref()) {
                        (Some((long_params, _, _)), Some((short_params, _, _))) => {
                            // The interval winner is validated as one account with
                            // two directional parameter sets. This includes the
                            // close-then-reverse transition instead of adding
                            // independent long and short returns together.
                            run_combined_backtest_range_with_jepa_and_ai_masks(
                                symbol,
                                iv,
                                &eval_bars,
                                long_params,
                                short_params,
                                running_cap,
                                0.95,
                                2.0,
                                0.0,
                                &eval_long_jepa_mask,
                                &eval_short_jepa_mask,
                                &eval_long_ai_mask,
                                &eval_short_ai_mask,
                                Some(start_ts),
                                end_ts,
                            )
                        }
                        _ => continue,
                    };
                    running_cap = fold_oos.ending_equity.max(0.01);
                    latest_fold_params = long_best
                        .as_ref()
                        .map(|(params, _, _)| params.clone())
                        .unwrap_or_else(|| self.active_params.clone());
                    fold_results.push(fold_oos);

                    // Validate both directions independently on every OOS fold. A long
                    // winner must never stand in for, or suppress, short validation.
                    for (best, direction_cap, direction_results) in [
                        (long_best, &mut long_running_cap, &mut long_fold_results),
                        (short_best, &mut short_running_cap, &mut short_fold_results),
                    ] {
                        if let Some((params, _, _)) = best {
                            let oos = run_backtest_range_with_jepa_and_ai_mask(
                                symbol,
                                iv,
                                &eval_bars,
                                &params,
                                *direction_cap,
                                0.95,
                                2.0,
                                0.0,
                                if matches!(params.direction, crate::model::TradeDirection::Short) {
                                    &eval_short_jepa_mask
                                } else {
                                    &eval_long_jepa_mask
                                },
                                if matches!(params.direction, crate::model::TradeDirection::Short) {
                                    &eval_short_ai_mask
                                } else {
                                    &eval_long_ai_mask
                                },
                                Some(start_ts),
                                end_ts,
                            );
                            *direction_cap = oos.ending_equity.max(0.01);
                            direction_results.push(oos);
                        }
                    }
                }

                if !fold_results.is_empty() {
                    let stitched = stitch_walk_forward_results(symbol, iv, &latest_fold_params, capital, &fold_results);
                    let _ = crate::storage::save_interval_evidence(&self.config_root, symbol, &stitched);
                    if stitched.total_trades >= MIN_PROMOTION_TRADES {
                        let qualifies = is_promotion_eligible(&stitched);
                        let current_qualifies = is_promotion_eligible(&best_result);
                        if (qualifies && !current_qualifies)
                            || (qualifies == current_qualifies
                                && (stitched.total_return_pct > best_result.total_return_pct
                                    || (stitched.total_return_pct == best_result.total_return_pct
                                        && stitched.max_drawdown < best_result.max_drawdown)))
                        {
                            best_interval = iv;
                            let long_params = long_fold_results
                                .last()
                                .map(|result| result.params.clone())
                                .unwrap_or_else(|| self.active_params.clone());
                            let short_params = short_fold_results
                                .last()
                                .map(|result| result.params.clone())
                                .unwrap_or_else(|| self.active_params.clone());
                            best_params = long_params.clone();
                            best_result = stitched;
                            best_pair = Some((long_params, short_params, iv, best_result.clone()));
                        }
                    }
                    continue;
                }
            }

            // Fallback only for very short bar slices. It still selects both
            // directions first, then scores the pair as one account.
            let choose_directional = |direction: crate::model::TradeDirection| {
                candidates
                    .iter()
                    .filter(|candidate| matches!(candidate.direction, d if d == direction))
                    .filter_map(|candidate| {
                        let result = run_backtest_with_jepa_mask(
                            symbol,
                            iv,
                            &eval_bars,
                            candidate,
                            capital,
                            0.95,
                            2.0,
                            0.0,
                            &[],
                        );
                        (result.total_trades >= MIN_PROMOTION_TRADES).then_some((candidate.clone(), result))
                    })
                    .max_by(|(_, a), (_, b)| a.total_return_pct.total_cmp(&b.total_return_pct))
            };
            if let (Some((long_params, _)), Some((short_params, _))) = (
                choose_directional(crate::model::TradeDirection::Long),
                choose_directional(crate::model::TradeDirection::Short),
            ) {
                let combined = run_combined_backtest_range_with_jepa_and_ai_masks(
                    symbol,
                    iv,
                    &eval_bars,
                    &long_params,
                    &short_params,
                    capital,
                    0.95,
                    2.0,
                    0.0,
                    &[],
                    &[],
                    &[],
                    &[],
                    Some(score_start_ts),
                    None,
                );
                let _ = crate::storage::save_interval_evidence(&self.config_root, symbol, &combined);
                let qualifies = is_promotion_eligible(&combined);
                let current_qualifies = is_promotion_eligible(&best_result);
                if qualifies && (!current_qualifies || combined.total_return_pct > best_result.total_return_pct) {
                    best_interval = iv;
                    best_params = long_params.clone();
                    best_result = combined.clone();
                    best_pair = Some((long_params, short_params, iv, combined));
                }
            }
        }

        if !any_interval_evaluated && !bars.is_empty() {
            let long_params = base_candidates
                .iter()
                .find(|candidate| matches!(candidate.direction, crate::model::TradeDirection::Long))
                .cloned();
            let short_params = base_candidates
                .iter()
                .find(|candidate| matches!(candidate.direction, crate::model::TradeDirection::Short))
                .cloned();
            if let (Some(long_params), Some(short_params)) = (long_params, short_params) {
                let combined = run_combined_backtest_range_with_jepa_and_ai_masks(
                    symbol,
                    best_interval,
                    bars,
                    &long_params,
                    &short_params,
                    capital,
                    0.95,
                    2.0,
                    0.0,
                    &[],
                    &[],
                    &[],
                    &[],
                    Some(score_start_ts),
                    None,
                );
                if is_promotion_eligible(&combined) {
                    best_params = long_params.clone();
                    best_result = combined.clone();
                    best_pair = Some((long_params, short_params, best_interval, combined));
                }
            }
        }

        if let Some((long_params, short_params, pair_interval, combined)) = best_pair {
            let _ = crate::storage::save_unified_strategy_pair(
                &self.config_root,
                symbol,
                pair_interval,
                &long_params,
                &short_params,
                &combined,
                0,
                "unified_long_short_winner",
            );
            // Only a persisted, complete pair can become the next active
            // paper strategy.  Never activate the interval-only research
            // result when its matching opposite direction was not saved.
            if tr_data::to_qfex_symbol(symbol) == tr_data::to_qfex_symbol(&self.active_symbol)
                && !self.has_any_open_position()
            {
                self.active_interval = pair_interval;
                self.active_params = long_params;
            }
        }
        if best_result.total_trades > 0 && best_result.total_return_pct > 0.0 {
            let _ = crate::storage::save_profitable_params(
                &self.config_root,
                symbol,
                best_interval,
                &best_params,
                &best_result,
            );
        }
        Ok((best_params, best_result))
    }

    /// Runs backtesting and optimization, evaluating against strict Alpha Strategy qualification requirements.
    /// If the symbol meets >=80% Win Rate, >=3 trades, and >0% net return, it is promoted and saved.
    /// If it fails to meet the qualification requirements, it is flagged as culled in the result while keeping
    /// the symbol in `trading_system.json` so all watchlist symbols continue to be monitored 24x7.
    pub fn auto_optimize_and_promote(&mut self, symbol: &str, bars: &[Bar]) -> Result<BacktestResult> {
        let prev_interval = self.active_interval;
        let candidate_budget = if cfg!(test) { 64 } else { 100_000 };
        let (winning_params, result) = self.run_optimization(symbol, bars, candidate_budget)?;
        if result.total_trades > 0 {
            let _ = crate::storage::save_backtest_stats(&self.config_root, symbol, &result);
        }
        let qual = crate::optimizer::evaluate_alpha_strat_qualification(&result);

        if !qual.qualified {
            self.active_interval = prev_interval;
            self.status_message = format!(
                "❌ Bot CULLED {}: {} (WR: {:.1}%, Return {:+.2}%, PF: {:.2})",
                symbol, qual.reason, result.win_rate, result.total_return_pct, result.profit_factor
            );
            bail!("Symbol {} culled by Alpha Strategy qualification gate: {}", symbol, qual.reason);
        }

        if let Err(e) = self.promote_winner(symbol, result.interval, winning_params.clone()) {
            self.active_interval = prev_interval;
            return Err(e);
        }

        // Add to active symbols in trading_system.json if not present
        if let Ok(mut sys) = load_trading_system(&self.config_root) {
            let norm = tr_data::to_qfex_symbol(symbol);
            if !sys.active_symbols.contains(&norm) {
                sys.active_symbols.push(norm);
                let _ = save_trading_system(&self.config_root, &sys);
            }
        }

        let agg_bars = resolve_interval_bars(bars, None, result.interval);
        let jepa_tag = crate::jepa::evaluate_jepa_with_dir(&agg_bars, Some(&self.config_root), symbol)
            .map(|j| format!(" | JEPA: {} ({:.0}%)", j.direction, j.confidence * 100.0))
            .unwrap_or_default();
        self.status_message = format!(
            "🤖 Bot auto-optimized {} ({}) [QUALIFIED]: Win Rate {:.1}%, Return {:+.2}%, PF {:.2} (TP: {:.1}%, SL: {:.1}%){}",
            symbol,
            format_interval_label(result.interval),
            result.win_rate,
            result.total_return_pct,
            result.profit_factor,
            winning_params.take_profit_pct * 100.0,
            winning_params.stop_loss_pct * 100.0,
            jepa_tag
        );
        Ok(result)
    }

    /// Evaluates the discovered universe; only the top six symbols at >=79% WR
    /// remain in the paper-trading watchlist.
    pub fn sweep_and_cull_portfolio(
        &mut self,
        symbols: &[String],
        history_bars: &HashMap<String, Vec<Bar>>,
    ) -> PortfolioCullReport {
        let mut report = PortfolioCullReport { qualified: Vec::new(), culled: Vec::new() };

        for sym in symbols {
            if let Some(bars) = history_bars.get(sym) {
                if bars.is_empty() {
                    continue;
                }
                match self.run_optimization(sym, bars, 48) {
                    Ok((winning_params, result)) => {
                        if result.total_trades > 0 {
                            let _ = crate::storage::save_backtest_stats(&self.config_root, sym, &result);
                        }
                        let qual = crate::optimizer::evaluate_alpha_strat_qualification(&result);
                        if qual.qualified {
                            let _ = self.promote_winner(sym, result.interval, winning_params);
                            report.qualified.push(result);
                        } else {
                            report.culled.push((sym.clone(), qual.reason, result));
                        }
                    }
                    Err(e) => {
                        let dummy_res = BacktestResult {
                            symbol: sym.clone(),
                            interval: self.active_interval,
                            params: StrategyParams::default(),
                            trades: Vec::new(),
                            total_return_pct: 0.0,
                            win_rate: 0.0,
                            profit_factor: 0.0,
                            max_drawdown: 0.0,
                            total_trades: 0,
                            sharpe: 0.0,
                            ending_equity: 0.0,
                        };
                        report.culled.push((sym.clone(), format!("Optimization failed: {e}"), dummy_res));
                    }
                }
            }
        }

        report.qualified.sort_by(|a, b| {
            b.total_return_pct
                .partial_cmp(&a.total_return_pct)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.max_drawdown.partial_cmp(&b.max_drawdown).unwrap_or(std::cmp::Ordering::Equal))
        });
        report.qualified.truncate(6);
        if let Ok(mut sys) = load_trading_system(&self.config_root) {
            sys.active_symbols = vec![tr_data::BYBIT_SYMBOL.to_string()];
            sys.active_symbol = tr_data::BYBIT_SYMBOL.to_string();
            let _ = save_trading_system(&self.config_root, &sys);
        }

        report
    }

    /// Runs backtesting and optimization across symbols, returning all symbols that passed the qualification gate.
    pub fn run_portfolio_optimization(
        &mut self,
        symbols: &[String],
        history_bars: &HashMap<String, Vec<Bar>>,
    ) -> HashMap<String, BacktestResult> {
        let report = self.sweep_and_cull_portfolio(symbols, history_bars);
        report.qualified.into_iter().map(|r| (r.symbol.clone(), r)).collect()
    }

    fn persist_all_intervals(&mut self, sym: &str, accumulated: &[Bar], tail_limit: Option<usize>) {
        let Some(last) = accumulated.last() else {
            return;
        };
        let sig = (
            last.ts,
            last.open.to_bits(),
            last.high.to_bits(),
            last.low.to_bits(),
            last.close.to_bits(),
            last.volume.to_bits(),
        );
        if tail_limit.is_some() && self.last_saved_1m_sig.get(sym) == Some(&sig) {
            return;
        }
        if let Ok(mut cache) = tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3")) {
            let one_minute_slice = match tail_limit {
                Some(n) => &accumulated[accumulated.len().saturating_sub(n)..],
                None => accumulated,
            };
            let _ = cache.store(sym, Timeframe::M1, one_minute_slice);
            for iv in STRATEGY_INTERVALS {
                let agg = aggregate_bars(accumulated, iv);
                let slice = match tail_limit {
                    Some(n) => &agg[agg.len().saturating_sub(n)..],
                    None => agg.as_slice(),
                };
                let _ = cache.store(sym, strategy_timeframe(iv), slice);
            }
            self.last_saved_1m_sig.insert(sym.to_string(), sig);
        }
    }

    #[allow(dead_code)]
    fn process_sweep_symbol(&mut self, sym: &str, active_norm: &str, bars_1m: Vec<Bar>) {
        // Load canonical 1m DB candles first so optimization always tests full DB + fresh pulls.
        if let Ok(cache) = tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
            && let Ok(db_bars) = cache.load(sym, Timeframe::M1, 5000)
            && !db_bars.is_empty()
        {
            self.merge_candles(sym, db_bars);
        }
        let accumulated = self.merge_candles(sym, bars_1m);
        if accumulated.is_empty() {
            return;
        }
        self.persist_all_intervals(sym, &accumulated, None);
        if !self.has_open_position(sym) {
            let prev_interval = self.active_interval;
            let prev_params = self.active_params.clone();
            let res = self.auto_optimize_and_promote(sym, &accumulated);
            if sym != active_norm || res.is_err() {
                self.active_interval = prev_interval;
                self.active_params = prev_params;
            }
        }
    }

    /// Scheduler 1: Daily/manual BTCUSDT data refresh, persisted to SQLite `active_universe`.
    pub async fn run_discovery_scheduler(&mut self, force: bool) -> Result<Vec<String>> {
        let now_ts = chrono::Utc::now().timestamp();
        let cached_universe = tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
            .and_then(|c| c.load_active_universe())
            .unwrap_or_default();
        self.active_universe_count = cached_universe.len();

        let due = force || cached_universe.is_empty() || self.last_discovery_ts.is_none_or(|ts| now_ts - ts >= 86_400);
        if !due {
            return Ok(cached_universe);
        }

        self.fetch_status = "Using fixed Bybit BTCUSDT universe".to_string();
        {
            let filtered = vec![tr_data::BYBIT_SYMBOL.to_string()];
            if let Ok(mut cache) = tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3")) {
                let _ = cache.save_active_universe(&filtered);
            }
            self.active_universe_count = filtered.len();
            self.last_discovery_ts = Some(now_ts);
            self.ingestion_cursor = 0;
            let backtest_interval_secs = 900;
            if self.last_backtest_completed_ts.is_none_or(|ts| now_ts - ts >= backtest_interval_secs) {
                self.pending_full_universe_test = true;
            }
            self.fetch_status = "Bybit BTCUSDT universe ready".to_string();
            Ok(filtered)
        }
    }

    /// Scheduler 2: Incremental, rate-limited 1-minute candle delta ingestion for persisted universe symbols.
    /// Fetches only missing bars since `latest_bar_ts` (no full 1,000-bar re-downloads, no duplicates).
    pub async fn run_candle_ingestion_scheduler(&mut self) -> Result<()> {
        let universe = tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
            .and_then(|c| c.load_active_universe())
            .unwrap_or_default();
        self.active_universe_count = universe.len();
        if universe.is_empty() {
            self.candle_ingestion_progress = "Idle (no universe)".to_string();
            return Ok(());
        }

        let now_ts = chrono::Utc::now().timestamp();
        let cache_opt = tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3")).ok();
        type IngestionTarget = (usize, String, Option<i64>, Option<i64>, usize);
        let mut target: Option<IngestionTarget> = None;
        for _ in 0..universe.len() {
            let idx = self.ingestion_cursor % universe.len();
            self.ingestion_cursor = self.ingestion_cursor.wrapping_add(1);
            let sym = universe[idx].clone();
            let latest_ts = cache_opt.as_ref().and_then(|c| c.latest_bar_ts(&sym, Timeframe::M1));
            let earliest_ts = cache_opt.as_ref().and_then(|c| c.earliest_bar_ts(&sym, Timeframe::M1));
            let count = cache_opt.as_ref().map_or(0, |c| c.bar_count(&sym, Timeframe::M1));
            let needs_backfill = count < tr_data::REQUIRED_ONE_MINUTE_BARS && earliest_ts.is_some();
            if !needs_backfill && latest_ts.is_some_and(|ts| now_ts - ts < 3600) {
                continue;
            }
            target = Some((idx, sym, latest_ts, earliest_ts, count));
            break;
        }
        let Some((idx, sym, latest_ts, _earliest_ts, count)) = target else {
            self.candle_ingestion_progress = format!("Up-to-date ({}/{})", universe.len(), universe.len());
            return Ok(());
        };

        if count < tr_data::REQUIRED_ONE_MINUTE_BARS {
            self.candle_ingestion_progress = format!(
                "Backfilling {}/{} ({}, {}/{})",
                idx + 1,
                universe.len(),
                sym,
                count,
                tr_data::REQUIRED_ONE_MINUTE_BARS
            );
            if sym == tr_data::BYBIT_SYMBOL
                && let Ok(bars) = self.bybit.fetch_trailing_1m_candles().await
            {
                if let Ok(mut cache) = tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3")) {
                    cache.store_bybit_btc_1m(&bars)?;
                }
                let accumulated = self.merge_candles(&sym, bars);
                self.persist_all_intervals(&sym, &accumulated, None);
            }
            return Ok(());
        }

        let delta_limit = match latest_ts {
            Some(ts) => (((now_ts - ts) / 60).max(0) as usize + 2).clamp(2, 1000),
            None => 1000,
        };
        self.candle_ingestion_progress =
            format!("Ingesting {}/{} ({}, +{}m)", idx + 1, universe.len(), sym, delta_limit);

        let bars_1m = self.fetch_1m_qfex(&sym, delta_limit).await;
        if !bars_1m.is_empty() {
            if !self.candle_history.contains_key(&sym)
                && let Ok(cache) = tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
                && let Ok(db_bars) = cache.load(&sym, Timeframe::M1, 10_000)
                && !db_bars.is_empty()
            {
                self.merge_candles(&sym, db_bars);
            }
            let accumulated = self.merge_candles(&sym, bars_1m);
            let tail = latest_ts.map(|_| (delta_limit / 2).max(32));
            self.persist_all_intervals(&sym, &accumulated, tail);
        }
        Ok(())
    }

    /// Ranks eligible results by qualification, then PnL, then lower drawdown, keeping the top 6.
    pub fn rank_top_six_candidates(mut results: Vec<BacktestResult>) -> Vec<BacktestResult> {
        // The dashboard's winner list must never present an unqualified result
        // as a candidate winner. Raw results remain in SQLite for audit.
        results.retain(is_promotion_eligible);
        results.sort_by(|a, b| {
            b.total_return_pct
                .partial_cmp(&a.total_return_pct)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.max_drawdown.partial_cmp(&b.max_drawdown).unwrap_or(std::cmp::Ordering::Equal))
                .then_with(|| b.win_rate.partial_cmp(&a.win_rate).unwrap_or(std::cmp::Ordering::Equal))
        });
        results.truncate(6);
        results
    }

    /// Scheduler 3: BTCUSDT backtest/optimization cycle every 15 minutes after completion.
    /// Bybit perpetuals trade continuously, so no NYSE session transition, overnight interval,
    /// or out-of-hours symbol-selection policy is applied.
    pub async fn run_backtest_scheduler(&mut self, force: bool) -> Result<()> {
        let now_ts = chrono::Utc::now().timestamp();
        // BTCUSDT perpetuals are 24/7. Keep this true so legacy equity-session branches
        // cannot change the active universe or strategy cadence for the BTC bot.
        let in_session = true;
        let interval_secs = 900;

        let existing_active: Vec<String> = load_trading_system(&self.config_root)
            .map(|sys| {
                let mut v = Vec::new();
                for s in sys.active_symbols {
                    let norm = tr_data::to_qfex_symbol(&s);
                    if norm != "ANT-USD" && norm != "OMH-USD" && !v.contains(&norm) {
                        v.push(norm);
                    }
                }
                v
            })
            .unwrap_or_default();

        let session_changed = self.last_session_open.is_some_and(|prev| prev != in_session);
        let needs_session_switch = session_changed;

        let due = force
            || needs_session_switch
            || self.pending_full_universe_test
            || self.last_backtest_completed_ts.is_none_or(|ts| now_ts - ts >= interval_secs);
        if !due {
            return Ok(());
        }

        self.backtest_cycle_status = "Running backtest cycle...".to_string();
        let mut universe = tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
            .and_then(|c| c.load_active_universe())
            .unwrap_or_default();
        if universe.is_empty()
            && let Ok(sys) = load_trading_system(&self.config_root)
        {
            universe = sys
                .active_symbols
                .into_iter()
                .map(|s| tr_data::to_qfex_symbol(&s))
                .filter(|s| s != "ANT-USD" && s != "OMH-USD")
                .collect();
        }
        self.active_universe_count = universe.len();

        let mut results = Vec::new();
        let mut best_by_sym: HashMap<String, (StrategyParams, BacktestResult)> = HashMap::new();
        for sym in &universe {
            let mut bars_1m = self.candle_history.get(sym).cloned().unwrap_or_default();
            // SQLite is authoritative for research. The in-memory feed may only
            // contain a short recent slice, which would silently skip the selected
            // interval in the required 4m..14m strategy sweep.
            if let Ok(cache) = tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
                && let Ok(db_bars) = cache.load(sym, Timeframe::M1, 10_000)
                && !db_bars.is_empty()
            {
                bars_1m = db_bars;
            }
            const MAX_OPTIMIZATION_BARS: usize = tr_data::REQUIRED_ONE_MINUTE_BARS;
            if bars_1m.len() > MAX_OPTIMIZATION_BARS {
                let start = bars_1m.len() - MAX_OPTIMIZATION_BARS;
                bars_1m = bars_1m[start..].to_vec();
            }
            if bars_1m.is_empty() {
                continue;
            }
            let prev_interval = self.active_interval;
            let prev_params = self.active_params.clone();
            match self.run_optimization(sym, &bars_1m, if cfg!(test) { 32 } else { 100_000 }) {
                Ok((params, res)) if res.total_trades > 0 => {
                    let _ = crate::storage::save_backtest_stats(&self.config_root, sym, &res);
                    // Update params/interval for symbols already in the list ONLY if they have no open position.
                    let norm_sym = tr_data::to_qfex_symbol(sym);
                    if existing_active.contains(&norm_sym)
                        && !self.has_open_position(&norm_sym)
                        && res.total_return_pct > 0.0
                    {
                        // `run_optimization` may return the best research
                        // result even when no complete unified pair qualified.
                        // Paper must follow the latest persisted pair only.
                        if let Some((winner_interval, winner_long, _winner_short, _winner_result)) =
                            load_latest_unified_promoted(&self.config_root, &norm_sym)
                        {
                            let cfg = SymbolPaperConfig {
                                symbol: norm_sym.clone(),
                                interval: winner_interval,
                                mode: "PAPER".to_string(),
                                params: winner_long.clone(),
                                short_params: Some(_winner_short),
                                run_id: format!(
                                    "{}-SWEEP-{}",
                                    norm_sym.replace('.', "-"),
                                    chrono::Utc::now().format("%Y%m%d-%H%M%S")
                                ),
                                updated_at: chrono::Utc::now().to_rfc3339(),
                            };
                            let _ = save_symbol_strategy(&self.config_root, &cfg);
                            if norm_sym == tr_data::to_qfex_symbol(&self.active_symbol) {
                                self.active_interval = winner_interval;
                                self.active_params = winner_long;
                            }
                        }
                    }
                    best_by_sym.insert(norm_sym, (params, res.clone()));
                    results.push(res);
                }
                Ok(_) => {}
                Err(error) => {
                    self.backtest_cycle_status = format!("Pending: {error}");
                    bail!("BTCUSDT research cycle pending: {error}");
                }
            }
            if sym != &tr_data::to_qfex_symbol(&self.active_symbol) && !self.has_open_position(sym) {
                self.active_interval = prev_interval;
                self.active_params = prev_params;
            }
        }

        let mut ranked = results.clone();
        // Only strategies below the hard 15% drawdown limit, with positive PnL
        // can be winners. Among those eligible results the highest PnL is the
        // winner; drawdown is only a tie-breaker.
        ranked.retain(is_promotion_eligible);
        ranked.sort_by(|a, b| {
            b.total_return_pct
                .partial_cmp(&a.total_return_pct)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.max_drawdown.partial_cmp(&b.max_drawdown).unwrap_or(std::cmp::Ordering::Equal))
        });

        // Update trading_system.json using the BTC-only full-universe path. The old
        // out-of-hours single-symbol branch is intentionally unreachable for this project.
        if let Ok(mut sys) = load_trading_system(&self.config_root) {
            let mut active = if needs_session_switch {
                existing_active.iter().filter(|s| self.has_open_position(s)).cloned().collect()
            } else {
                existing_active.clone()
            };
            let sym_profit = |s: &str| -> f64 {
                if let Some((_, r)) = best_by_sym.get(s) {
                    r.total_return_pct
                } else {
                    crate::model::symbol_promoted_stats(s).1
                }
            };
            let min_existing_profit = if active.is_empty() || needs_session_switch {
                0.0
            } else {
                active.iter().map(|s| sym_profit(s)).fold(f64::INFINITY, f64::min)
            };

            let mut switched_count = 0usize;
            for res in &ranked {
                let norm = tr_data::to_qfex_symbol(&res.symbol);
                let qualifies = is_promotion_eligible(res);
                if !qualifies || active.contains(&norm) {
                    continue;
                }
                if needs_session_switch && switched_count >= 6 && active.len() >= 6 {
                    break;
                }
                let beats_existing =
                    active.is_empty() || needs_session_switch || res.total_return_pct > min_existing_profit;
                if !beats_existing {
                    continue;
                }
                if active.len() < Self::MAX_WATCHLIST_SYMBOLS {
                    active.push(norm.clone());
                    switched_count += 1;
                } else if let Some((weak_idx, _)) = active
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !self.has_open_position(s))
                    .min_by(|(_, a), (_, b)| sym_profit(a).total_cmp(&sym_profit(b)))
                    && sym_profit(&active[weak_idx]) < res.total_return_pct
                {
                    active[weak_idx] = norm.clone();
                    switched_count += 1;
                } else {
                    continue;
                }
                if let Some((params, _)) = best_by_sym.get(&norm) {
                    let cfg = SymbolPaperConfig {
                        symbol: norm.clone(),
                        interval: res.interval,
                        mode: "PAPER".to_string(),
                        params: params.clone(),
                        short_params: None,
                        run_id: format!(
                            "{}-PROMOTE-{}",
                            norm.replace('.', "-"),
                            chrono::Utc::now().format("%Y%m%d-%H%M%S")
                        ),
                        updated_at: chrono::Utc::now().to_rfc3339(),
                    };
                    let _ = save_symbol_strategy(&self.config_root, &cfg);
                }
            }

            if needs_session_switch && active.is_empty() && !existing_active.is_empty() {
                active = existing_active;
            }
            self.ensure_open_positions_in_list(&mut active);
            active.truncate(Self::MAX_WATCHLIST_SYMBOLS);
            sys.active_symbols = active;
            if !sys.active_symbols.contains(&sys.active_symbol)
                && let Some(first) = sys.active_symbols.first()
            {
                sys.active_symbol = first.clone();
                if !self.has_open_position(first)
                    && let Some((params, res)) = best_by_sym.get(first)
                {
                    self.active_symbol = first.clone();
                    self.active_interval = res.interval;
                    self.active_params = params.clone();
                }
            }
            let _ = save_trading_system(&self.config_root, &sys);
        }

        ranked.truncate(Self::MAX_WATCHLIST_SYMBOLS);
        self.top_six_candidates = ranked;
        self.pending_full_universe_test = false;
        self.last_session_open = Some(in_session);
        self.last_backtest_completed_ts = Some(chrono::Utc::now().timestamp());
        self.backtest_cycle_status = format!("Completed ({} watchlist)", self.top_six_candidates.len());
        Ok(())
    }

    fn ensure_open_positions_in_list(&self, list: &mut Vec<String>) {
        let mut open_syms: Vec<String> = self.positions.keys().map(|s| tr_data::to_qfex_symbol(s)).collect();
        open_syms.sort();
        for sym in open_syms.into_iter().rev() {
            if !list.contains(&sym) {
                if list.len() >= Self::MAX_WATCHLIST_SYMBOLS {
                    list.pop();
                }
                list.insert(0, sym);
            }
        }
    }

    /// Runs the expensive 100k-candidate research cycle away from the live
    /// paper tick so quote-driven entries/exits remain responsive.
    pub fn start_backtest_scheduler(&mut self, force: bool) {
        if self.strategy_is_locked() || self.strategy_promotion_cooldown_active() {
            self.backtest_cycle_status = format!(
                "Strategy promotion blocked for {} ({})",
                format_interval_label(self.active_interval),
                if self.strategy_is_locked() {
                    format!("locked until {}", self.strategy_lock_until_ts.unwrap_or_default())
                } else {
                    format!("cooldown until {}", self.last_strategy_promotion_ts.unwrap_or_default() + 12 * 3_600)
                }
            );
            return;
        }
        let now_ts = chrono::Utc::now().timestamp();
        let shared_completed_at = self.optimization_runtime.completed_at_ts.load(Ordering::Acquire);
        let shared_attempted_at = self.optimization_runtime.attempted_at_ts.load(Ordering::Acquire);
        let last_completed_ts = self.last_backtest_completed_ts.unwrap_or_default().max(shared_completed_at as i64);
        let last_attempted_ts = shared_attempted_at.max(last_completed_ts as u64) as i64;
        let due = force
            || self.pending_full_universe_test
            || (self.last_backtest_completed_ts.is_none() && shared_completed_at == 0)
            || now_ts - last_attempted_ts >= 900
            || self.last_session_open.is_some_and(|open| !open);
        if !due
            || self
                .optimization_runtime
                .inflight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return;
        }

        // Do not let any pane present the previous cycle as if it were current.
        // The complete research evidence remains in SQLite; this file is only
        // the current-cycle dashboard summary.
        let _ = crate::storage::clear_backtest_stats(&self.config_root, tr_data::BYBIT_SYMBOL);

        let mut research_bot = self.clone();
        if force {
            research_bot.last_backtest_completed_ts = None;
            research_bot.pending_full_universe_test = true;
        }
        let runtime = Arc::clone(&self.optimization_runtime);
        runtime.attempted_at_ts.store(now_ts as u64, Ordering::Release);
        if let Ok(mut status) = runtime.status.lock() {
            *status = "Running backtest cycle...".to_string();
        }
        self.pending_full_universe_test = false;
        let _ = std::thread::Builder::new().name("bybit-btc-research".into()).spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    tracing::error!("Failed to start BTC research runtime: {e:#}");
                    runtime.inflight.store(false, Ordering::Release);
                    return;
                }
            };
            let cycle_succeeded = match rt.block_on(research_bot.run_backtest_scheduler(force)) {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!("BTC background research cycle failed: {e:#}");
                    false
                }
            };
            if cycle_succeeded {
                runtime.completed_at_ts.store(chrono::Utc::now().timestamp() as u64, Ordering::Release);
                runtime.completed.fetch_add(1, Ordering::AcqRel);
            }
            if let Ok(mut status) = runtime.status.lock() {
                *status = research_bot.backtest_cycle_status.clone();
            }
            runtime.inflight.store(false, Ordering::Release);
        });
    }

    /// Evaluates one step of the paper bot against latest market data and active positions.
    /// Strictly enforces: at most ONE BTCUSDT position, using isolated 9x margin math.
    pub async fn tick(&mut self) -> Result<Option<String>> {
        if !self.running {
            return Ok(None);
        }

        if let Ok(status) = self.optimization_runtime.status.lock()
            && !status.is_empty()
        {
            self.backtest_cycle_status = status.clone();
        }
        let completed = self.optimization_runtime.completed.load(Ordering::Acquire);
        if completed != self.last_seen_optimization {
            self.last_seen_optimization = completed;
            let completed_at = self.optimization_runtime.completed_at_ts.load(Ordering::Acquire);
            if completed_at > 0 {
                self.last_backtest_completed_ts = Some(completed_at as i64);
                let _ = self.persist_state();
            }
            // Research writes promoted strategy config durably. Apply it only
            // while flat so an open paper position keeps its entry snapshot.
            if !self.has_any_open_position() {
                let _ = self.reload_config();
            }
        }
        let _ = self.run_discovery_scheduler(false).await;
        let _ = self.run_candle_ingestion_scheduler().await;
        self.start_backtest_scheduler(false);

        let active_norm = tr_data::BYBIT_SYMBOL.to_string();
        let now_ts = chrono::Utc::now().timestamp();
        let phase = get_market_session_phase(now_ts);
        self.session_phase = phase;

        let et_str =
            utc_to_us_eastern(now_ts).map(|et| et.format("%H:%M:%S ET").to_string()).unwrap_or_else(|| "ET".into());

        // Crypto is continuous: always evaluate the one fixed BTCUSDT instrument.
        let mut symbols_to_check = vec![tr_data::BYBIT_SYMBOL.to_string()];
        for sym in self.positions.keys() {
            if !symbols_to_check.contains(sym) {
                symbols_to_check.push(sym.clone());
            }
        }

        let mut executed_event = None;

        for sym in symbols_to_check {
            let current_price = match self.fetch_last_price_qfex(&sym).await {
                Ok(px) => px,
                Err(e) => {
                    if sym == active_norm {
                        self.status_message = format!("Bybit BTCUSDT quote error for {}: {e}", sym);
                    }
                    continue;
                }
            };
            if current_price <= 0.0 || current_price.is_nan() {
                continue;
            }

            // A fresh winner may be selected frequently, but it becomes the
            // paper entry strategy only while the account is flat.  Existing
            // positions continue to use their immutable entry snapshot.
            let latest_unified = if !self.has_any_open_position() {
                load_latest_unified_promoted(&self.config_root, &sym)
            } else {
                None
            };
            let (raw_interval, strat_params) =
                if let Some((interval, long_params, _short_params, _result)) = latest_unified.as_ref() {
                    (*interval, long_params.clone())
                } else if sym == active_norm {
                    (normalize_strategy_interval(self.active_interval), self.active_params.clone())
                } else if let Ok(s) = load_symbol_strategy(&self.config_root, &sym) {
                    (normalize_strategy_interval(s.interval), s.params)
                } else {
                    (14, StrategyParams::default())
                };
            // BTCUSDT trades continuously. Keep the persisted optimizer-selected interval
            // active across the full 24x7 paper-trading loop; equity-market session clocks
            // must never alter crypto strategy cadence.
            let strat_interval = raw_interval;
            let active_short = matches!(strat_params.direction, crate::model::TradeDirection::Short);
            let (long_params, short_params) = latest_unified
                .as_ref()
                .map(|(_, long, short, _)| (long.clone(), short.clone()))
                .or_else(|| crate::storage::load_unified_promoted_params(&self.config_root, &sym, strat_interval))
                .or_else(|| {
                    load_symbol_strategy(&self.config_root, &sym)
                        .ok()
                        .and_then(|config| config.short_params)
                        .map(|short| (strat_params.clone(), short))
                })
                .unwrap_or_else(|| {
                    let mut long = strat_params.clone();
                    long.direction = crate::model::TradeDirection::Long;
                    let mut short = strat_params.clone();
                    short.direction = crate::model::TradeDirection::Short;
                    (long, short)
                });

            // Live signals must have enough persisted 1m history for the
            // selected aggregate interval and grid lookback. A fresh process
            // otherwise sees only the REST tail and silently cannot produce
            // signals for the selected interval.
            let required_1m_bars = strat_interval
                .saturating_mul(long_params.grid_lookback.max(short_params.grid_lookback).max(2).saturating_add(2))
                .max(1_000);
            // Bybit caps each kline response at 1,000 rows. The client
            // batches this request when the selected strategy needs more.
            let bars_1m = self.fetch_1m_qfex(&sym, required_1m_bars.min(10_000)).await;
            if self.candle_history.get(&sym).is_none_or(|history| history.len() < required_1m_bars)
                && let Ok(cache) = tr_data::BarCache::open(runtime_dir(&self.config_root).join("bars.sqlite3"))
                && let Ok(persisted) = cache.load(&sym, Timeframe::M1, 10_000)
                && !persisted.is_empty()
            {
                self.merge_candles(&sym, persisted);
            }
            let accumulated = self.merge_candles(&sym, bars_1m);
            self.persist_all_intervals(&sym, &accumulated, Some(32));
            let bars = aggregate_bars(&accumulated, strat_interval);
            if bars.is_empty() {
                continue;
            }
            // Use only completed strategy candles. This is the same causal input
            // supplied to the backtester; the still-forming bucket can never create
            // a paper-only signal or repaint an entry/exit.
            // The final aggregate bucket is always treated as still forming.
            // With only one bucket there is therefore no completed candle and
            // no signal, forecast, entry, or candle-based exit is allowed.
            let signal_bars = if bars.len() > 1 { &bars[..bars.len() - 1] } else { &[] };
            if let Some(last_closed) = signal_bars.last()
                && self.last_jepa_bar_ts.get(&sym).copied() != Some(last_closed.ts)
            {
                // Train incrementally from the completed, persisted BTC
                // sequence even when no entry or exit signal is present.
                if let Some(forecast) = crate::jepa::evaluate_jepa_with_dir(signal_bars, Some(&self.config_root), &sym)
                {
                    self.last_jepa_forecast.insert(sym.clone(), forecast);
                }
                self.last_jepa_bar_ts.insert(sym.clone(), last_closed.ts);
            }
            // Both directions are evaluated on the same completed candles. The
            // active promoted direction is preferred when both fire, but an
            // otherwise-flat account can enter the opposite direction too.
            let long_signals = evaluate_signals(signal_bars, &long_params);
            let short_signals = evaluate_signals(signal_bars, &short_params);
            let latest_long_signal = long_signals.last();
            let latest_short_signal = short_signals.last();
            let latest_signal = if active_short { latest_short_signal } else { latest_long_signal };

            // A. Check exit if this symbol currently holds an open position
            if let Some(mut pos) = self.positions.get(&sym).cloned() {
                let position_params =
                    pos.strategy_snapshot.as_ref().map(|s| s.params.clone()).unwrap_or_else(|| strat_params.clone());
                // An open position owns the immutable strategy snapshot from
                // entry.  Do not let a later optimizer promotion change its
                // grid direction or exit mode underneath it.
                let position_signals =
                    (position_params != strat_params).then(|| evaluate_signals(signal_bars, &position_params));
                let position_latest_signal = if position_params == strat_params {
                    latest_signal
                } else {
                    position_signals.as_deref().and_then(|signals| signals.last())
                };
                let mut risk_tracker = RiskTracker::new(sym.clone(), pos.entry_price, pos.qty, position_params.clone());
                let short = matches!(position_params.direction, crate::model::TradeDirection::Short);
                risk_tracker.peak_price =
                    if short { pos.peak_price.min(current_price) } else { pos.peak_price.max(current_price) };
                pos.peak_price = risk_tracker.peak_price;
                pos.trailing_armed = risk_tracker.is_trailing_armed();
                pos.trailing_stop_price = risk_tracker.trailing_stop_price();

                let mut exit_reason = None;
                let mut executable_exit_price = None;

                // Check intrabar risk exits (take profit, stop loss, trailing stop)
                if let Some(r) = risk_tracker.evaluate_intrabar_exit(current_price) {
                    exit_reason = Some(r);
                    // Preserve the first trigger price. The live quote may have
                    // moved substantially by the time this loop submits the
                    // close; using the later quote would make live results
                    // disagree with the backtester and can reverse the intended
                    // direction of a fast take-profit exit.
                    executable_exit_price = Some(risk_tracker.executable_exit_price(r, current_price));
                }
                // Persist the ratchet after evaluating this quote. The live
                // loop recreates the tracker on every tick, so both long and
                // short trailing peaks must be copied back to the position.
                pos.peak_price = risk_tracker.peak_price;
                pos.trailing_armed = risk_tracker.is_trailing_armed();
                pos.trailing_stop_price = risk_tracker.trailing_stop_price();

                // Close an old-direction position before taking a newly
                // selected opposite-direction signal. The entry block below
                // is allowed to run only after this position has been removed;
                // when live mirroring is enabled, mirror_live_order returns
                // only after Bybit confirms the full reduce-only fill.
                let reversal_decision = select_signal_decision(!short, latest_long_signal, latest_short_signal);
                let reversal_bar_time = match reversal_decision {
                    SignalDecision::Long => latest_long_signal.map(|signal| signal.bar_time).unwrap_or(0),
                    SignalDecision::Short => latest_short_signal.map(|signal| signal.bar_time).unwrap_or(0),
                    SignalDecision::None => 0,
                };
                let reversal_already_acted =
                    reversal_bar_time > 0 && self.last_traded_bar_time.get(&sym) == Some(&reversal_bar_time);
                if exit_reason.is_none()
                    && !reversal_already_acted
                    && ((short && reversal_decision == SignalDecision::Long)
                        || (!short && reversal_decision == SignalDecision::Short))
                {
                    exit_reason =
                        Some(if short { "DIRECTION_REVERSAL_TO_LONG" } else { "DIRECTION_REVERSAL_TO_SHORT" });
                }

                // JEPA is an exit input only. It cannot create entries or
                // override the core strategy's entry decision, but a
                // sufficiently confident completed-candle forecast against an
                // open position closes that position promptly.
                if exit_reason.is_none()
                    && let Some(forecast) = self.last_jepa_forecast.get(&sym)
                    && forecast.confidence >= 0.50
                    && ((short && forecast.direction == "BULLISH") || (!short && forecast.direction == "BEARISH"))
                {
                    exit_reason = Some(if short { "JEPA_BULLISH_EXIT" } else { "JEPA_BEARISH_EXIT" });
                }

                // Check candle open cross downward
                if exit_reason.is_none()
                    && let Some(sig) = position_latest_signal
                    && sig.exit_signal
                {
                    exit_reason = Some(if short { "OPEN_CROSSED_GRID_UP" } else { "OPEN_CROSSED_GRID_DOWN" });
                }

                if let Some(reason) = exit_reason {
                    let exit_price = executable_exit_price.unwrap_or({
                        if short { current_price * (1.0 + 0.0002) } else { current_price * (1.0 - 0.0002) }
                    });
                    // Risk and JEPA exits are protective decisions and must not
                    // remain stranded behind a PostOnly order. Reversals and
                    // grid exits retain the maker path.
                    let emergency = matches!(
                        reason,
                        "STOP_LOSS"
                            | "TAKE_PROFIT"
                            | "PROFIT_LOCK"
                            | "TRAILING_STOP"
                            | "JEPA_BULLISH_EXIT"
                            | "JEPA_BEARISH_EXIT"
                    );
                    if let Err(error) =
                        self.mirror_live_order(short, pos.qty, exit_price, true, emergency, "EXIT").await
                    {
                        self.status_message = format!("LIVE EXIT BLOCKED: {error}");
                        tracing::error!(%error, symbol = %sym, "paper exit was not finalized because the live mirror failed");
                        self.positions.insert(sym.clone(), pos);
                        continue;
                    }
                    let entry_notional = pos.entry_price * pos.qty;
                    let exit_notional = exit_price * pos.qty;
                    let entry_comm = tr_data::calculate_bybit_execution_fee(entry_notional, true);
                    let exit_comm = tr_data::calculate_bybit_execution_fee(exit_notional, false);
                    let costs = entry_comm + exit_comm;
                    let gross = if short {
                        (pos.entry_price - exit_price) * pos.qty
                    } else {
                        (exit_price - pos.entry_price) * pos.qty
                    };
                    let net = gross - costs;
                    let leverage = if sym == tr_data::BYBIT_SYMBOL && self.bybit.has_read_credentials() {
                        self.bybit.live_btc_leverage().await.unwrap_or(tr_data::ISOLATED_LEVERAGE as f64)
                    } else {
                        tr_data::ISOLATED_LEVERAGE as f64
                    };
                    let released_margin = entry_notional / leverage;
                    self.paper_balance += released_margin + gross - exit_comm;
                    let return_pct = if released_margin > 0.0 { (net / released_margin) * 100.0 } else { 0.0 };

                    let trade = Trade {
                        entry_time: pos.entry_time.clone(),
                        exit_time: chrono::Utc::now().to_rfc3339(),
                        entry_price: pos.entry_price,
                        exit_price,
                        qty: pos.qty,
                        gross_pnl: gross,
                        costs,
                        net_pnl: net,
                        return_pct,
                        reason: reason.to_string(),
                        strategy_snapshot: pos.strategy_snapshot.clone().map(|mut snapshot| {
                            snapshot.exit_grid = position_latest_signal.map(|signal| signal.grid.clone());
                            snapshot
                        }),
                    };

                    self.positions.remove(&sym);
                    if reason == "LONG_SIGNAL_REVERSAL"
                        || reason == "OPEN_CROSSED_GRID_DOWN"
                        || reason == "OPEN_CROSSED_GRID_UP"
                        || reason.starts_with("DIRECTION_REVERSAL_TO_")
                    {
                        self.last_traded_bar_time.remove(&sym);
                    }
                    self.last_trade = Some(trade.clone());
                    self.trade_history.push(trade);

                    let alert = SignalAlert {
                        id: format!("ALERT-CLOSE-{}-{}", sym, chrono::Utc::now().timestamp_millis()),
                        timestamp: chrono::Utc::now().timestamp(),
                        time_str: et_str.clone(),
                        symbol: sym.clone(),
                        alert_type: if short { SignalAlertType::Buy } else { SignalAlertType::Sell },
                        entry_price: pos.entry_price,
                        exit_price: Some(exit_price),
                        qty: pos.qty,
                        pnl_aud: Some(net),
                        return_pct: Some(return_pct),
                        reason: reason.to_string(),
                    };
                    self.record_alert(alert.clone());

                    if let Err(e) = self.persist_state() {
                        tracing::error!("SELL executed but paper state persistence failed: {e:#}");
                    }
                    publish_remote_alert(&alert);

                    let msg = format!(
                        "PAPER + LIVE MIRROR EXECUTED: {} {} x {:.3} @ ${:.2} (Reason: {}, PnL: ${:+.2} USD, Bybit Fee: ${:.4})",
                        if short { "COVER (SHORT)" } else { "SELL (LONG)" },
                        sym,
                        pos.qty,
                        exit_price,
                        reason,
                        net,
                        costs
                    );
                    tracing::info!("{msg}");
                    self.status_message = msg.clone();
                    executed_event = Some(msg);
                } else {
                    self.positions.insert(sym.clone(), pos);
                }
            }

            // B. Handle Flat Position Entry. This is deliberately a separate
            // check rather than an `else`: a direction reversal can submit the
            // opposite paper order in this same quote tick, but only after the
            // old position has been confirmed closed locally/at Bybit.
            if !self.positions.contains_key(&sym) {
                // HARD RULES:
                // 1. Only ONE position open per symbol.
                // 2. Maximum 1 concurrent symbol position across entire portfolio (98% allocation).
                // 3. Isolated 9x margin with the BTCUSDT 0.001 quantity step.
                const MAX_CONCURRENT_POSITIONS: usize = 1;
                if self.positions.len() >= MAX_CONCURRENT_POSITIONS {
                    continue;
                }

                // Evaluate both directions on every completed candle. If both
                // fire, the promoted active direction is the deterministic
                // tie-break; no AI stance is consulted.
                let decision = select_signal_decision(active_short, latest_long_signal, latest_short_signal);
                let (entry_params, entry_signal) = match decision {
                    SignalDecision::Long => (&long_params, latest_long_signal),
                    SignalDecision::Short => (&short_params, latest_short_signal),
                    SignalDecision::None => (&long_params, None),
                };
                let bar_time = entry_signal.map(|s| s.bar_time).unwrap_or(0);
                let already_traded_bar = bar_time > 0 && self.last_traded_bar_time.get(&sym) == Some(&bar_time);
                let short = matches!(entry_params.direction, crate::model::TradeDirection::Short);
                if !self.has_any_open_position()
                    && !already_traded_bar
                    && let Some(sig) = entry_signal
                    && sig.long_signal
                {
                    if sym == tr_data::BYBIT_SYMBOL && self.bybit.has_read_credentials() {
                        match self.bybit.live_wallet_balance().await {
                            Ok(live_bal) => {
                                self.paper_balance = live_bal;
                                self.live_bybit_balance = Some(live_bal);
                            }
                            Err(error) => {
                                tracing::warn!(%error, symbol = %sym, "failed to sync live Bybit wallet balance; using persisted paper_balance")
                            }
                        }
                    }
                    const MIN_ORDER_CASH_USD: f64 = 5.0;
                    if self.paper_balance <= MIN_ORDER_CASH_USD {
                        tracing::info!(
                            "Paper entry cancelled for {}: insufficient funds (${:.2} <= ${:.2} minimum)",
                            sym,
                            self.paper_balance,
                            MIN_ORDER_CASH_USD
                        );
                        continue;
                    }
                    // Direction comes only from the unified long/short signal.
                    // JEPA and AI telemetry remain persisted for research, but
                    // cannot turn a valid signal into HOLD or directional advice.
                    let entry_price = if sym == tr_data::BYBIT_SYMBOL {
                        let Some((bid, ask)) = self.bybit.best_bid_ask().await else {
                            self.status_message = "ENTRY BLOCKED: Bybit BBO is stale or unavailable".to_string();
                            tracing::warn!(symbol = %sym, "paper entry skipped because live BBO is stale or unavailable");
                            continue;
                        };
                        if short { ask } else { bid }
                    } else {
                        current_price
                    };
                    let available_cash = (self.paper_balance.max(0.0) * Self::PAPER_ALLOCATION).max(0.0);
                    let leverage = if sym == tr_data::BYBIT_SYMBOL && self.bybit.has_read_credentials() {
                        match self.bybit.live_btc_leverage().await {
                            Ok(lev) => lev,
                            Err(error) => {
                                tracing::warn!(%error, symbol = %sym, "failed to sync live Bybit leverage; using default");
                                tr_data::ISOLATED_LEVERAGE as f64
                            }
                        }
                    } else {
                        tr_data::ISOLATED_LEVERAGE as f64
                    };
                    let unit_cost = entry_price / leverage + tr_data::calculate_bybit_execution_fee(entry_price, true);
                    // Bybit BTCUSDT quantity step is 0.001.
                    let mut qty =
                        if unit_cost > 0.0 { ((available_cash / unit_cost) * 1000.0).floor() / 1000.0 } else { 0.0 };
                    while qty >= 0.001 {
                        let notional = qty * entry_price;
                        let fee = tr_data::calculate_bybit_execution_fee(notional, true);
                        if notional / leverage + fee <= available_cash + 1e-6 {
                            break;
                        }
                        qty = ((qty - 0.001) * 1000.0).round() / 1000.0;
                    }

                    if qty >= 0.001 {
                        let notional = qty * entry_price;
                        let fee = tr_data::calculate_bybit_execution_fee(notional, true);
                        if sym == tr_data::BYBIT_SYMBOL {
                            if let Err(error) =
                                self.mirror_live_order(!short, qty, entry_price, false, false, "ENTRY").await
                            {
                                self.status_message = format!("LIVE ENTRY BLOCKED: {error}");
                                tracing::error!(%error, symbol = %sym, "paper entry was not finalized because the live mirror failed");
                                continue;
                            }
                            if tr_data::LIVE_MIRROR_ENABLED
                                && self.bybit.has_read_credentials()
                                && let Err(error) = self
                                    .bybit
                                    .set_live_protective_stops(
                                        entry_price,
                                        entry_params.stop_loss_pct,
                                        entry_params.take_profit_pct,
                                        !short,
                                    )
                                    .await
                            {
                                // The entry is already live, so preserve it in
                                // durable paper state and keep the local risk
                                // loop responsible for protection. Surface the
                                // failure loudly rather than pretending the
                                // exchange-side safety layer exists.
                                self.status_message = format!("LIVE PROTECTION WARNING: {error}");
                                tracing::error!(%error, symbol = %sym, "exchange-side protective stops could not be installed");
                            }
                            self.paper_balance = (self.paper_balance - (notional / leverage + fee)).max(0.0);
                            let new_pos = PaperPosition {
                                symbol: sym.clone(),
                                qty,
                                entry_price,
                                entry_time: chrono::Utc::now().to_rfc3339(),
                                peak_price: entry_price,
                                trailing_armed: false,
                                trailing_stop_price: None,
                                strategy_snapshot: Some(TradeStrategySnapshot {
                                    symbol: sym.clone(),
                                    interval: strat_interval,
                                    params: entry_params.clone(),
                                    entry_grid: sig.grid.clone(),
                                    exit_grid: None,
                                }),
                            };
                            self.positions.insert(sym.clone(), new_pos);

                            self.last_traded_bar_time.insert(sym.clone(), bar_time);
                            self.last_alerted_bar_time.insert(sym.clone(), bar_time);

                            let alert = SignalAlert {
                                id: format!("ALERT-{}-{}-{}", if short { "SHORT" } else { "BUY" }, sym, bar_time),
                                timestamp: chrono::Utc::now().timestamp(),
                                time_str: et_str.clone(),
                                symbol: sym.clone(),
                                alert_type: if short { SignalAlertType::Sell } else { SignalAlertType::Buy },
                                entry_price,
                                exit_price: None,
                                qty,
                                pnl_aud: None,
                                return_pct: None,
                                reason: format!("{}{}", if short { "SHORT_" } else { "" }, sig.entry_mode),
                            };
                            self.record_alert(alert.clone());

                            if let Err(e) = self.persist_state() {
                                tracing::error!("BUY executed but paper state persistence failed: {e:#}");
                            }
                            publish_remote_alert(&alert);

                            let msg = format!(
                                "PAPER + LIVE MIRROR EXECUTED: {} {} x {:.3} @ ${:.2} (Reason: {}, Bybit Fee: ${:.4})",
                                if short { "SHORT" } else { "LONG (BUY)" },
                                sym,
                                qty,
                                entry_price,
                                sig.entry_mode,
                                fee
                            );
                            tracing::info!("{msg}");
                            self.status_message = msg.clone();
                            executed_event = Some(msg);
                        }
                    }
                }
            }
        }

        self.sync_active_projections();
        if let Err(e) = self.persist_state() {
            tracing::error!("Failed to persist paper state after tick: {e:#}");
        }
        Ok(executed_event)
    }

    pub fn start(&mut self) {
        self.running = true;
        self.status_message = format!("Bot running on {}", self.active_symbol);
        if let Err(e) = self.persist_state() {
            tracing::error!("Failed to persist paper bot start: {e:#}");
        }
    }

    pub fn stop(&mut self) {
        self.running = false;
        self.status_message = "Bot stopped".to_string();
        if let Err(e) = self.persist_state() {
            tracing::error!("Failed to persist paper bot stop: {e:#}");
        }
    }
}

/// Dispatches real-time signal alert to mobile stream via ntfy.sh (best-effort).
pub fn publish_remote_alert(alert: &SignalAlert) {
    let alert_json = match serde_json::to_string(alert) {
        Ok(j) => j,
        Err(e) => {
            tracing::warn!("Failed to serialize SignalAlert for remote mobile dispatch: {e}");
            return;
        }
    };

    let topic = std::env::var("BYBIT_ALERT_TOPIC").unwrap_or_else(|_| "bybit_btc_paper_alerts".to_string());
    let url = format!("https://ntfy.sh/{}", topic.trim());
    let alert_copy = alert.clone();

    std::thread::spawn(move || {
        let client = match reqwest::blocking::Client::builder().timeout(std::time::Duration::from_millis(4000)).build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("Failed to create HTTP client for alert dispatch: {e}");
                return;
            }
        };

        let is_buy = matches!(alert_copy.alert_type, SignalAlertType::Buy);
        let title = if is_buy {
            format!("BUY SIGNAL: {}", alert_copy.symbol)
        } else {
            format!("SELL SIGNAL: {}", alert_copy.symbol)
        };
        let tags = if is_buy { "white_check_mark,bell" } else { "rotating_light,money_with_wings" };

        let res = client
            .post(&url)
            .header("Title", title)
            .header("Priority", "high")
            .header("Tags", tags)
            .header("Content-Type", "text/plain; charset=utf-8")
            .body(alert_json)
            .send();

        match res {
            Ok(resp) => {
                if resp.status().is_success() {
                    tracing::info!("⚡ Remote alert for {} successfully published ({})", alert_copy.symbol, topic);
                } else {
                    tracing::warn!("Remote alert dispatch returned HTTP status {}", resp.status());
                }
            }
            Err(e) => {
                tracing::warn!("Failed to dispatch remote alert to {}: {e}", url);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_signal_decision_selects_one_direction_per_candle() {
        assert_eq!(select_signal_decision_from_flags(false, true, true), SignalDecision::Long);
        assert_eq!(select_signal_decision_from_flags(true, true, true), SignalDecision::Short);
        assert_eq!(select_signal_decision_from_flags(false, true, false), SignalDecision::Long);
        assert_eq!(select_signal_decision_from_flags(true, false, true), SignalDecision::Short);
        assert_eq!(select_signal_decision_from_flags(false, false, false), SignalDecision::None);
    }

    #[test]
    fn test_one_position_per_symbol_constraint() {
        let temp_dir =
            std::env::temp_dir().join(format!("tr_bot_test_{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        let _ = std::fs::create_dir_all(&temp_dir);

        let mut bot = PaperTradingBot::new(temp_dir.clone());
        bot.active_symbol = tr_data::BYBIT_SYMBOL.to_string();

        assert!(!bot.has_open_position(tr_data::BYBIT_SYMBOL));
        assert_eq!(bot.position_qty, 0.0);

        // Open 1 position for MRNA-USD (fractional zero-leverage sizing on $100 USD)
        bot.positions.insert(
            tr_data::BYBIT_SYMBOL.to_string(),
            PaperPosition {
                symbol: tr_data::BYBIT_SYMBOL.to_string(),
                qty: 0.375,
                entry_price: 253.50,
                entry_time: chrono::Utc::now().to_rfc3339(),
                peak_price: 253.50,
                trailing_armed: false,
                trailing_stop_price: None,
                strategy_snapshot: None,
            },
        );
        bot.sync_active_projections();

        assert!(bot.has_open_position(tr_data::BYBIT_SYMBOL));
        assert!(bot.has_any_open_position());
        assert_eq!(bot.position_qty, 0.375);
        assert_eq!(bot.entry_price, 253.50);

        // Cannot promote MRNA-USD while holding open position
        let promote_err = bot.promote_winner(tr_data::BYBIT_SYMBOL, 5, StrategyParams::default());
        assert!(promote_err.is_err());
        assert!(promote_err.unwrap_err().to_string().contains("holding an open position"));

        assert!(bot.switch_symbol("ETHUSDT").is_err());
        assert!(bot.switch_symbol(tr_data::BYBIT_SYMBOL).is_ok());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn restored_positions_are_restricted_to_canonical_btcusdt() {
        let mut positions = HashMap::new();
        positions.insert(
            "MRNA-USD".to_string(),
            PaperPosition {
                symbol: "MRNA-USD".to_string(),
                qty: 1.0,
                entry_price: 1.0,
                entry_time: String::new(),
                peak_price: 1.0,
                trailing_armed: false,
                trailing_stop_price: None,
                strategy_snapshot: None,
            },
        );
        positions.insert(
            tr_data::BYBIT_SYMBOL.to_string(),
            PaperPosition {
                symbol: tr_data::BYBIT_SYMBOL.to_string(),
                qty: 0.001,
                entry_price: 100_000.0,
                entry_time: String::new(),
                peak_price: 100_000.0,
                trailing_armed: false,
                trailing_stop_price: None,
                strategy_snapshot: None,
            },
        );

        let restored = sanitize_btc_positions(positions);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[tr_data::BYBIT_SYMBOL].symbol, tr_data::BYBIT_SYMBOL);
    }

    #[test]
    fn test_paper_account_survives_restart() {
        let temp_dir = std::env::temp_dir()
            .join(format!("tr_bot_persistence_test_{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut first = PaperTradingBot::new(temp_dir.clone());
        first.active_symbol = tr_data::BYBIT_SYMBOL.to_string();
        first.paper_balance = 42.15;
        first.positions.insert(
            tr_data::BYBIT_SYMBOL.to_string(),
            PaperPosition {
                symbol: tr_data::BYBIT_SYMBOL.to_string(),
                qty: 0.375,
                entry_price: 151.25,
                entry_time: "2026-11-30T00:00:00Z".to_string(),
                peak_price: 154.40,
                trailing_armed: true,
                trailing_stop_price: None,
                strategy_snapshot: None,
            },
        );
        first.last_traded_bar_time.insert(tr_data::BYBIT_SYMBOL.to_string(), 1_796_016_600);
        first.last_alerted_bar_time.insert(tr_data::BYBIT_SYMBOL.to_string(), 1_796_016_600);
        first.recent_alerts.push(SignalAlert {
            id: "ALERT-BUY-BTCUSDT-1796016600".to_string(),
            timestamp: 1_796_016_600,
            time_str: "10:10:00 ET".to_string(),
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            alert_type: SignalAlertType::Buy,
            entry_price: 151.25,
            exit_price: None,
            qty: 0.375,
            pnl_aud: None,
            return_pct: None,
            reason: "test fill".to_string(),
        });
        first.stop();
        first.persist_state().unwrap();

        let restored = PaperTradingBot::new(temp_dir.clone());
        assert_eq!(restored.active_symbol, tr_data::BYBIT_SYMBOL);
        assert_eq!(restored.paper_balance, 42.15);
        assert_eq!(restored.positions[tr_data::BYBIT_SYMBOL].qty, 0.375);
        assert_eq!(restored.positions[tr_data::BYBIT_SYMBOL].peak_price, 154.40);
        assert_eq!(restored.last_traded_bar_time[tr_data::BYBIT_SYMBOL], 1_796_016_600);
        assert_eq!(restored.last_alerted_bar_time[tr_data::BYBIT_SYMBOL], 1_796_016_600);
        assert!(!restored.running);
        let chart_state = load_paper_chart_state(&temp_dir).unwrap();
        assert_eq!(chart_state.positions[tr_data::BYBIT_SYMBOL].qty, 0.375);
        assert_eq!(chart_state.alerts.len(), 1);
        assert_eq!(chart_state.alerts[0].symbol, tr_data::BYBIT_SYMBOL);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_persisted_alert_history_is_bounded() {
        let temp_dir = std::env::temp_dir()
            .join(format!("tr_bot_alert_bound_test_{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let mut bot = PaperTradingBot::new(temp_dir.clone());

        for i in 0..(PaperTradingBot::MAX_RECENT_ALERTS + 25) {
            bot.record_alert(SignalAlert {
                id: format!("TEST-{i}"),
                timestamp: i as i64,
                time_str: String::new(),
                symbol: "MRNA-USD".to_string(),
                alert_type: SignalAlertType::Buy,
                entry_price: 250.0,
                exit_price: None,
                qty: 0.25,
                pnl_aud: None,
                return_pct: None,
                reason: "history bound test".to_string(),
            });
        }
        bot.persist_state().unwrap();
        let restored = PaperTradingBot::new(temp_dir.clone());
        assert_eq!(restored.recent_alerts.len(), PaperTradingBot::MAX_RECENT_ALERTS);
        assert_eq!(restored.recent_alerts.first().unwrap().id, "TEST-25");
        assert_eq!(restored.recent_alerts.last().unwrap().id, "TEST-524");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_bot_run_backtest_and_optimization() {
        let temp_dir = std::env::temp_dir()
            .join(format!("tr_bot_opt_test_{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        let _ = std::fs::create_dir_all(&temp_dir);

        let mut bot = PaperTradingBot::new(temp_dir.clone());
        bot.active_symbol = "MRNA-USD".to_string();
        bot.active_interval = 3;

        // Create 1-minute US-QFEX bars priced above $100 USD ($250+) to verify $100 fractional sizing works
        let mut bars = Vec::new();
        let base_ts = 1796000000;
        for i in 0..600 {
            let px = 250.0 + (i as f64) * 0.05 + ((i % 9) as f64) * 0.4;
            bars.push(Bar {
                ts: base_ts + i * 60,
                open: px,
                high: px + 0.6,
                low: px - 0.5,
                close: px + 0.3,
                volume: 5_000.0,
            });
        }

        // 1. Bot runs backtest directly with $100 USD starting balance
        let res = bot.run_backtest("MRNA-USD", &bars, &bot.active_params);
        assert_eq!(res.symbol, "MRNA-USD");
        assert!(res.ending_equity > 0.0);

        // 2. Bot runs the configured aggregate intervals through expanding multi-fold walk-forward optimization.
        let (_winning_params, opt_res) = bot.run_optimization("MRNA-USD", &bars, 16).unwrap();
        assert_eq!(opt_res.symbol, "MRNA-USD");
        // Research for a non-active/legacy symbol must not mutate the active
        // BTC paper strategy, especially when no unified pair was persisted.
        assert_eq!(bot.active_interval, 3);
        let eval_bars = resolve_interval_bars(&bars, None, opt_res.interval);
        if eval_bars.len() >= 35 {
            let oos_cutoff = eval_bars[(eval_bars.len() * 30) / 100].ts;
            let mut prev_entry_ts = 0_i64;
            for tr in &opt_res.trades {
                let entry_ts: i64 = tr.entry_time.parse().unwrap();
                assert!(
                    entry_ts >= oos_cutoff,
                    "Walk-forward winner reported pre-warmup trade: {entry_ts} < {oos_cutoff}"
                );
                assert!(entry_ts >= prev_entry_ts, "Stitched walk-forward trades must be chronological");
                prev_entry_ts = entry_ts;
            }
        }

        // 3. Bot auto-optimizes and promotes (or culls if insufficient trades on synthetic fixture)
        if let Ok(auto_res) = bot.auto_optimize_and_promote("MRNA-USD", &bars) {
            assert_eq!(auto_res.symbol, "MRNA-USD");
            assert!(bot.status_message.contains("Bot auto-optimized MRNA-USD"));
            assert_eq!(bot.active_params, auto_res.params);
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    #[ignore = "legacy multi-symbol culling scenario is outside the BTCUSDT-only runtime"]
    fn test_bot_culls_unqualified_symbol() {
        let temp_dir = std::env::temp_dir()
            .join(format!("tr_bot_cull_test_{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        let _ = std::fs::create_dir_all(&temp_dir);

        let mut bot = PaperTradingBot::new(temp_dir.clone());
        bot.active_symbol = "SNDK-USD".to_string();

        // Create declining / whipsaw 1m bars causing trade losses or win rate < 80%
        let mut bars = Vec::new();
        let base_ts = 1796000000;
        let mut px = 92.0;
        for i in 0..300 {
            px -= 0.05;
            bars.push(Bar {
                ts: base_ts + i * 60,
                open: px,
                high: px + 0.05,
                low: px - 0.15,
                close: px - 0.08,
                volume: 5_000.0,
            });
        }

        // Attempting to auto-optimize and promote should CULL the symbol
        let cull_res = bot.auto_optimize_and_promote("SNDK-USD", &bars);
        assert!(cull_res.is_err(), "Unqualified symbol must be rejected/culled");
        let err_msg = cull_res.unwrap_err().to_string();
        assert!(err_msg.contains("culled by Alpha Strategy"), "Error should explain culling: {err_msg}");
        assert!(bot.status_message.contains("CULLED SNDK-USD"));

        // Sweep and cull portfolio test
        let mut history_map = HashMap::new();
        history_map.insert("SNDK-USD".to_string(), bars);
        let report = bot.sweep_and_cull_portfolio(&["SNDK-USD".to_string()], &history_map);
        assert!(report.qualified.is_empty(), "Unqualified symbol must not qualify");
        assert_eq!(report.culled.len(), 1, "Unqualified symbol must be placed in culled list");
        assert_eq!(report.culled[0].0, "SNDK-USD");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_load_paper_account_snapshot_reads_state_without_bot_init() {
        let temp_dir = std::env::temp_dir()
            .join(format!("tr_bot_snapshot_test_{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let empty = load_paper_account_snapshot(&temp_dir).unwrap();
        assert_eq!(empty.paper_balance, DEFAULT_TESTING_BALANCE);
        assert!(empty.positions.is_empty());

        let mut bot = PaperTradingBot::new(temp_dir.clone());
        bot.paper_balance = 63.25;
        bot.positions.insert(
            tr_data::BYBIT_SYMBOL.to_string(),
            PaperPosition {
                symbol: tr_data::BYBIT_SYMBOL.to_string(),
                qty: 0.25,
                entry_price: 120.0,
                entry_time: "2026-12-01T00:00:00Z".to_string(),
                peak_price: 124.0,
                trailing_armed: true,
                trailing_stop_price: None,
                strategy_snapshot: None,
            },
        );
        bot.persist_state().unwrap();

        let snap = load_paper_account_snapshot(&temp_dir).unwrap();
        assert_eq!(snap.paper_balance, 63.25);
        assert_eq!(snap.positions.len(), 1);
        assert_eq!(snap.positions[tr_data::BYBIT_SYMBOL].qty, 0.25);
        assert_eq!(snap.positions[tr_data::BYBIT_SYMBOL].peak_price, 124.0);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    #[ignore = "legacy multi-symbol state-isolation scenario is outside the BTCUSDT-only runtime"]
    fn test_auto_optimize_keeps_active_symbols_and_other_symbol_does_not_clobber_active_state() {
        let temp_dir = std::env::temp_dir()
            .join(format!("tr_bot_nonactive_test_{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let sys = crate::model::TradingSystemConfig {
            active_symbol: "MRNA-USD".to_string(),
            active_symbols: vec!["MRNA-USD".to_string(), "SNDK-USD".to_string(), "NVDA-USD".to_string()],
            ..Default::default()
        };
        save_trading_system(&temp_dir, &sys).unwrap();

        let mut bot = PaperTradingBot::new(temp_dir.clone());
        bot.active_symbol = "MRNA-USD".to_string();
        bot.active_interval = 4;
        let custom_params = StrategyParams { grid_lookback: 33, ..Default::default() };
        bot.active_params = custom_params.clone();

        // Declining bars for SNDK-USD -> fails qualification, but MUST stay in trading_system.json active_symbols
        let mut bad_bars = Vec::new();
        let base_ts = 1796000000;
        let mut px = 92.0;
        for i in 0..300 {
            px -= 0.05;
            bad_bars.push(Bar {
                ts: base_ts + i * 60,
                open: px,
                high: px + 0.05,
                low: px - 0.15,
                close: px - 0.08,
                volume: 5_000.0,
            });
        }
        assert!(bot.auto_optimize_and_promote("SNDK-USD", &bad_bars).is_err());

        let reloaded_sys = load_trading_system(&temp_dir).unwrap();
        assert_eq!(reloaded_sys.active_symbols, vec![tr_data::BYBIT_SYMBOL.to_string()]);
        assert_eq!(bot.active_interval, 4);
        assert_eq!(bot.active_params, custom_params);

        // Optimizing another symbol (NVDA-USD) must NOT mutate bot.active_interval or bot.active_params
        let mut up_bars = Vec::new();
        for i in 0..400 {
            let p = 100.0 + (i as f64) * 0.1 + ((i % 7) as f64) * 0.5;
            up_bars.push(Bar {
                ts: base_ts + i * 60,
                open: p,
                high: p + 0.7,
                low: p - 0.4,
                close: p + 0.4,
                volume: 5_000.0,
            });
        }
        let _ = bot.run_optimization("NVDA-USD", &up_bars, 16).unwrap();
        assert_eq!(bot.active_interval, 4);
        assert_eq!(bot.active_params, custom_params);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_auto_optimize_active_symbol_failure_preserves_active_interval_and_params() {
        let temp_dir = std::env::temp_dir()
            .join(format!("tr_bot_active_fail_test_{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let mut bot = PaperTradingBot::new(temp_dir.clone());
        bot.active_symbol = "MRNA-USD".to_string();
        bot.active_interval = 4;
        let custom_params = StrategyParams { grid_lookback: 33, ..Default::default() };
        bot.active_params = custom_params.clone();

        // Choppy/declining bars that trigger trades (>= 3 trades) on another interval but fail qualification.
        let base_ts = 1796000000;
        let mut bad_bars = Vec::new();
        let mut px: f64 = 120.0;
        for i in 0..500 {
            let swing = if i % 6 < 3 { 0.8 } else { -1.1 };
            px = (px + swing).max(5.0);
            bad_bars.push(Bar {
                ts: base_ts + i * 60,
                open: px,
                high: px + 0.9,
                low: px - 0.9,
                close: px - 0.2,
                volume: 5_000.0,
            });
        }

        // Calling auto_optimize_and_promote directly on the active symbol when qualification fails
        // must NOT leave bot.active_interval mutated to the rejected candidate's interval.
        if bot.auto_optimize_and_promote("MRNA-USD", &bad_bars).is_err() {
            assert_eq!(bot.active_interval, 4);
            assert_eq!(bot.active_params, custom_params);
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    #[ignore = "legacy multi-symbol sweep scenario is outside the BTCUSDT-only runtime"]
    fn test_process_sweep_symbol_guards_active_state_and_skips_open_positions() {
        let temp_dir = std::env::temp_dir()
            .join(format!("tr_bot_sweep_guard_test_{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        std::fs::create_dir_all(&temp_dir).unwrap();

        let sys = crate::model::TradingSystemConfig {
            active_symbol: "MRNA-USD".to_string(),
            active_symbols: vec!["MRNA-USD".to_string(), "SNDK-USD".to_string(), "NVDA-USD".to_string()],
            ..Default::default()
        };
        save_trading_system(&temp_dir, &sys).unwrap();

        let mut bot = PaperTradingBot::new(temp_dir.clone());
        bot.active_symbol = "MRNA-USD".to_string();
        bot.active_interval = 4;
        let custom_params = StrategyParams { grid_lookback: 33, ..Default::default() };
        bot.active_params = custom_params.clone();

        let base_ts = 1796000000;
        let mut up_bars = Vec::new();
        for i in 0..450 {
            let p = 100.0 + (i as f64) * 0.12 + ((i % 7) as f64) * 0.45;
            up_bars.push(Bar {
                ts: base_ts + i * 60,
                open: p,
                high: p + 0.7,
                low: p - 0.3,
                close: p + 0.4,
                volume: 5_000.0,
            });
        }

        let mut down_bars = Vec::new();
        let mut px = 92.0;
        for i in 0..300 {
            px -= 0.05;
            down_bars.push(Bar {
                ts: base_ts + i * 60,
                open: px,
                high: px + 0.05,
                low: px - 0.15,
                close: px - 0.08,
                volume: 5_000.0,
            });
        }

        // 1. Non-active symbol with strong bars: must NOT clobber active_interval or active_params.
        bot.process_sweep_symbol("NVDA-USD", "MRNA-USD", up_bars.clone());
        assert_eq!(bot.active_interval, 4);
        assert_eq!(bot.active_params, custom_params);

        // 2. Non-active symbol with declining bars: must NOT clobber state or cull active_symbols.
        bot.process_sweep_symbol("SNDK-USD", "MRNA-USD", down_bars.clone());
        assert_eq!(bot.active_interval, 4);
        assert_eq!(bot.active_params, custom_params);
        let reloaded_sys = load_trading_system(&temp_dir).unwrap();
        assert_eq!(reloaded_sys.active_symbols, vec![tr_data::BYBIT_SYMBOL.to_string()]);

        // 3. Active symbol with declining bars: must preserve active_interval & active_params.
        bot.process_sweep_symbol("MRNA-USD", "MRNA-USD", down_bars);
        assert_eq!(bot.active_interval, 4);
        assert_eq!(bot.active_params, custom_params);

        // 4. Open position on active symbol: sweep must skip optimization and preserve active state.
        bot.positions.insert(
            "MRNA-USD".to_string(),
            PaperPosition {
                symbol: "MRNA-USD".to_string(),
                qty: 0.3,
                entry_price: 250.0,
                entry_time: "2026-12-01T00:00:00Z".to_string(),
                peak_price: 252.0,
                trailing_armed: false,
                trailing_stop_price: None,
                strategy_snapshot: None,
            },
        );
        bot.process_sweep_symbol("MRNA-USD", "MRNA-USD", up_bars);
        assert_eq!(bot.active_interval, 4);
        assert_eq!(bot.active_params, custom_params);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn aggregate_candle_cache_updates_current_bucket_and_inserts_next_bucket() {
        let temp_dir = std::env::temp_dir().join(format!(
            "tr_bot_aggregate_cache_test_{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::create_dir_all(&temp_dir);
        let mut bot = PaperTradingBot::new(temp_dir.clone());

        let minute =
            |ts, close| Bar { ts, open: close - 0.5, high: close + 1.0, low: close - 1.0, close, volume: 10.0 };
        let first = vec![minute(0, 100.0), minute(60, 101.0), minute(120, 102.0)];
        let accumulated = bot.merge_candles(tr_data::BYBIT_SYMBOL, first);
        bot.persist_all_intervals(tr_data::BYBIT_SYMBOL, &accumulated, Some(32));

        let cache_path = temp_dir.join("bybit-btc-trader").join("bars.sqlite3");
        let cache = tr_data::BarCache::open(&cache_path).unwrap();
        let initial = cache.load(tr_data::BYBIT_SYMBOL, Timeframe::M14, 10).unwrap();
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].close, 102.0);
        drop(cache);

        let accumulated = bot.merge_candles(tr_data::BYBIT_SYMBOL, vec![minute(180, 103.0)]);
        bot.persist_all_intervals(tr_data::BYBIT_SYMBOL, &accumulated, Some(32));
        let cache = tr_data::BarCache::open(&cache_path).unwrap();
        let updated = cache.load(tr_data::BYBIT_SYMBOL, Timeframe::M14, 10).unwrap();
        assert_eq!(updated.len(), 1, "the forming bucket must update in place");
        assert_eq!(updated[0].close, 103.0);
        drop(cache);

        let accumulated = bot.merge_candles(tr_data::BYBIT_SYMBOL, vec![minute(14 * 60, 104.0)]);
        bot.persist_all_intervals(tr_data::BYBIT_SYMBOL, &accumulated, Some(32));
        let cache = tr_data::BarCache::open(&cache_path).unwrap();
        let advanced = cache.load(tr_data::BYBIT_SYMBOL, Timeframe::M14, 10).unwrap();
        assert_eq!(advanced.len(), 2, "a new aggregate bucket must insert a new row");
        assert_eq!(advanced[1].ts, 14 * 60);
        assert_eq!(advanced[1].close, 104.0);
        for interval in STRATEGY_INTERVALS {
            assert!(!cache.load(tr_data::BYBIT_SYMBOL, strategy_timeframe(interval), 10).unwrap().is_empty());
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn winner_is_highest_pnl_only_inside_strict_drawdown_gate() {
        let result = |pnl, drawdown| BacktestResult {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: 5,
            params: StrategyParams::default(),
            trades: Vec::new(),
            total_return_pct: pnl,
            win_rate: 100.0,
            profit_factor: 10.0,
            max_drawdown: drawdown,
            total_trades: 1,
            sharpe: 1.0,
            ending_equity: 100.0 + pnl,
        };

        let ranked = PaperTradingBot::rank_top_six_candidates(vec![
            result(100.0, 15.01), // Higher PnL, but not a winner.
            result(25.0, 14.99),
            result(10.0, 1.0),
            result(30.0, 15.0), // The boundary is excluded.
        ]);

        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].total_return_pct, 25.0);
        assert!(ranked.iter().all(|candidate| candidate.max_drawdown < 15.0));
    }
}
