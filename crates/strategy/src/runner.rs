//! Unattended Autonomous Background Paper Trading Runner
//!
//! Provides a dedicated asynchronous engine that runs continuous 24x7 ticking loops
//! on background threads without blocking user interfaces or synchronous operations.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::agents::AgentOrchestrator;
use crate::bot::PaperTradingBot;
use crate::model::{
    BacktestResult, MarketSessionPhase, PaperPosition, PromotionGate, SignalAlert, StrategyParams, Trade,
};

/// Snapshot of the autonomous bot state for UI rendering and status inspection.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BotSnapshot {
    pub running: bool,
    pub active_symbol: String,
    pub active_interval: usize,
    pub active_params: StrategyParams,
    pub session_phase: MarketSessionPhase,
    pub paper_balance: f64,
    pub live_bybit_balance: Option<f64>,
    pub total_super_balance: f64,
    pub core_super_balance: f64,
    pub position_qty: f64,
    pub entry_price: f64,
    pub peak_price: f64,
    pub trailing_armed: bool,
    pub positions: HashMap<String, PaperPosition>,
    pub trade_history: Vec<Trade>,
    pub last_alert: Option<SignalAlert>,
    pub recent_alerts: Vec<SignalAlert>,
    pub last_backtest_completed_ts: Option<i64>,
    pub fetch_status: String,
    pub active_universe_count: usize,
    pub candle_ingestion_progress: String,
    pub backtest_cycle_status: String,
    pub top_six_candidates: Vec<crate::model::BacktestResult>,
    pub status_message: String,
    pub staged_research: crate::staged_telemetry::StagedResearchTelemetry,
    pub last_tick_ts: i64,
    pub tick_count: u64,
    pub agent_state: crate::agents::SharedAgentState,
}

impl BotSnapshot {
    pub fn from_bot(bot: &PaperTradingBot, tick_count: u64, agent_state: crate::agents::SharedAgentState) -> Self {
        Self {
            running: bot.running,
            active_symbol: bot.active_symbol.clone(),
            active_interval: bot.active_interval,
            active_params: bot.active_params.clone(),
            session_phase: bot.session_phase,
            paper_balance: bot.paper_balance,
            live_bybit_balance: bot.live_bybit_balance,
            total_super_balance: bot.total_super_balance,
            core_super_balance: 0.0,
            position_qty: bot.position_qty,
            entry_price: bot.entry_price,
            peak_price: bot.peak_price,
            trailing_armed: bot.trailing_armed,
            positions: bot.positions.clone(),
            trade_history: bot.trade_history.clone(),
            last_alert: bot.last_alert.clone(),
            recent_alerts: bot.recent_alerts.clone(),
            last_backtest_completed_ts: bot.last_backtest_completed_ts,
            fetch_status: bot.fetch_status.clone(),
            active_universe_count: bot.active_universe_count,
            candle_ingestion_progress: bot.candle_ingestion_progress.clone(),
            backtest_cycle_status: bot.backtest_cycle_status.clone(),
            top_six_candidates: bot.top_six_candidates.clone(),
            status_message: bot.status_message.clone(),
            staged_research: bot.staged_research.clone(),
            last_tick_ts: chrono::Utc::now().timestamp(),
            tick_count,
            agent_state,
        }
    }
}

/// Commands sent to the background unattended bot runner.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum BotCommand {
    Start,
    Stop,
    SwitchSymbol(String),
    PromoteWinner {
        symbol: String,
        interval: usize,
        params: StrategyParams,
        result: BacktestResult,
        gate: PromotionGate,
    },
    SetParams(StrategyParams),
    TriggerBacktest,
    DiscoverUniverse,
    ForceTick,
}

/// Controller handle for the background unattended paper trading engine.
#[derive(Debug, Clone)]
pub struct PaperTradingRunner {
    pub cmd_tx: UnboundedSender<BotCommand>,
    pub snapshot: Arc<RwLock<BotSnapshot>>,
}

impl PaperTradingRunner {
    /// Spawns the autonomous 24x7 Bybit BTCUSDT paper trading loop on a dedicated OS thread with its own Tokio runtime.
    pub fn spawn(config_root: PathBuf, tick_interval_secs: u64) -> Self {
        let (cmd_tx, mut cmd_rx): (UnboundedSender<BotCommand>, UnboundedReceiver<BotCommand>) = unbounded_channel();

        let mut bot = PaperTradingBot::new(config_root);
        let lock_path = bot.config_root.join("paper_runner.lock");
        let instance_lock =
            match OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lock_path) {
                Ok(file) => {
                    #[cfg(unix)]
                    {
                        use std::os::fd::AsRawFd;
                        let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
                        if !locked {
                            bot.stop();
                            bot.status_message = "Paper runner already active; second instance blocked".into();
                            tracing::error!(path = %lock_path.display(), "Refusing to start a second paper runner");
                            let snapshot = Arc::new(RwLock::new(BotSnapshot::from_bot(&bot, 0, Default::default())));
                            return Self { cmd_tx, snapshot };
                        }
                    }
                    file
                }
                Err(error) => {
                    bot.stop();
                    bot.status_message = format!("Paper runner lock unavailable: {error}");
                    tracing::error!(%error, path = %lock_path.display(), "Refusing to start paper runner");
                    let snapshot = Arc::new(RwLock::new(BotSnapshot::from_bot(&bot, 0, Default::default())));
                    return Self { cmd_tx, snapshot };
                }
            };
        // The BTC paper engine is unattended by design. A prior UI pause must
        // not leave the process silently idle after an application restart.
        bot.start();
        // Always begin a fresh research attempt on app startup. The persisted
        // last-completed timestamp controls the 15-minute cadence after this
        // attempt; it must not suppress the first run after a restart.
        bot.start_backtest_scheduler(true);
        if let Err(e) = bot.persist_state() {
            tracing::error!("Failed to initialize persistent paper state: {e:#}");
        }

        let mut agents = AgentOrchestrator::default();
        agents.step(bot.running, !bot.positions.is_empty(), false);
        let initial_snapshot = BotSnapshot::from_bot(&bot, 0, agents.state.clone());
        let snapshot = Arc::new(RwLock::new(initial_snapshot));
        let snapshot_clone = snapshot.clone();

        let _ = std::thread::Builder::new()
            .name("bybit-btc-paper-bot-runner".into())
            .spawn(move || {
                let _instance_lock: File = instance_lock;
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("failed to build tokio runtime for paper runner");

                rt.block_on(async move {
                    // `PaperTradingBot::new` runs before this runtime exists;
                    // start the persistent Bybit websocket only once the
                    // runner's Tokio executor is live.
                    bot.start_persisted_market_feed();
                    if let Err(error) = bot.reconcile_live_position().await {
                        bot.running = false;
                        bot.status_message = format!("FAIL-CLOSED STARTUP RECONCILIATION: {error}");
                        tracing::error!(%error, "Bybit position reconciliation failed; paper engine remains stopped");
                        let _ = bot.persist_state();
                    }
                    let mut tick_timer = tokio::time::interval(Duration::from_secs(tick_interval_secs.max(1)));
                    let mut tick_count: u64 = 0;

                    tracing::info!(
                        "Unattended Bybit BTCUSDT 24x7 Paper Trading Runner active (tick interval: {}s)",
                        tick_interval_secs
                    );

                    loop {
                        tokio::select! {
                            Some(cmd) = cmd_rx.recv() => {
                                match cmd {
                                    BotCommand::Start => {
                                        bot.start();
                                        tracing::info!("Unattended Runner: Bot started on {}", bot.active_symbol);
                                    }
                                    BotCommand::Stop => {
                                        bot.stop();
                                        tracing::info!("Unattended Runner: Bot stopped");
                                    }
                                    BotCommand::SwitchSymbol(sym) => {
                                        if let Err(e) = bot.switch_symbol(&sym) {
                                            tracing::error!("Failed to switch symbol to {}: {}", sym, e);
                                        } else {
                                            tracing::info!("Unattended Runner: Switched symbol to {}", sym);
                                        }
                                    }
                                    BotCommand::PromoteWinner { symbol, interval, params, result, gate } => {
                                        if let Err(e) = bot.promote_winner(&symbol, interval, params, &result, &gate) {
                                            tracing::warn!("Failed to promote winner for {}: {}", symbol, e);
                                        } else {
                                            tracing::info!("Unattended Runner: Promoted winner for {} ({}m)", symbol, interval);
                                        }
                                    }
                                    BotCommand::SetParams(params) => {
                                        bot.active_params = params;
                                        if let Err(e) = bot.persist_state() {
                                            tracing::error!("Failed to persist paper parameters: {e:#}");
                                        }
                                    }
                                    BotCommand::TriggerBacktest => {
                                        bot.start_backtest_scheduler(true);
                                    }
                                    BotCommand::DiscoverUniverse => {
                                        let _ = bot.run_discovery_scheduler(true).await;
                                    }
                                    BotCommand::ForceTick => {
                                        let _ = bot.tick().await;
                                    }
                                }
                                agents.step(bot.running, !bot.positions.is_empty(), false);
                                let snap = BotSnapshot::from_bot(&bot, tick_count, agents.state.clone());
                                if let Ok(mut lock) = snapshot_clone.write() {
                                    *lock = snap;
                                }
                            }
                            _ = tick_timer.tick() => {
                                tick_count += 1;
                                if bot.running
                                    && let Err(e) = bot.tick().await {
                                        tracing::warn!("Bot tick error: {}", e);
                                    }

                                agents.step(bot.running, !bot.positions.is_empty(), false);
                                let snap = BotSnapshot::from_bot(&bot, tick_count, agents.state.clone());
                                if let Ok(mut lock) = snapshot_clone.write() {
                                    *lock = snap;
                                }
                            }
                        }
                    }
                });
            });

        Self { cmd_tx, snapshot }
    }

    /// Reads the latest atomic snapshot of the paper trading engine.
    pub fn get_snapshot(&self) -> BotSnapshot {
        self.snapshot.read().unwrap().clone()
    }

    /// Sends a command to start the unattended bot.
    pub fn start(&self) {
        let _ = self.cmd_tx.send(BotCommand::Start);
    }

    /// Sends a command to pause/stop the bot.
    pub fn stop(&self) {
        let _ = self.cmd_tx.send(BotCommand::Stop);
    }

    /// Switches the active symbol.
    pub fn switch_symbol(&self, symbol: &str) {
        let _ = self.cmd_tx.send(BotCommand::SwitchSymbol(symbol.to_string()));
    }

    /// Requests promotion of a qualified backtest winner into paper trading.
    /// Raw parameters alone cannot be submitted through the runner.
    pub fn promote_winner(
        &self,
        symbol: &str,
        interval: usize,
        params: StrategyParams,
        result: BacktestResult,
        gate: PromotionGate,
    ) {
        let _ =
            self.cmd_tx.send(BotCommand::PromoteWinner { symbol: symbol.to_string(), interval, params, result, gate });
    }

    /// Triggers a manual BTCUSDT data/strategy refresh.
    pub fn trigger_discover_universe(&self) {
        let _ = self.cmd_tx.send(BotCommand::DiscoverUniverse);
    }

    /// Triggers an immediate configured-interval backtest and optimization cycle.
    pub fn trigger_backtest(&self) {
        let _ = self.cmd_tx.send(BotCommand::TriggerBacktest);
    }

    /// Triggers an immediate execution evaluation tick without waiting for the timer.
    pub fn force_tick(&self) {
        let _ = self.cmd_tx.send(BotCommand::ForceTick);
    }
}
