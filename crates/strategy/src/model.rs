use crate::optimizer::STRATEGY_INTERVALS;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EntryMode {
    #[default]
    AnyGridCross,
    TopBreakout,
    UpperHalfCross,
    LowerHalfCross,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExitMode {
    #[default]
    AnyGridCrossDown,
    TopBreakdown,
    BottomBreakdown,
    LowerHalfBreakdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TradeDirection {
    #[default]
    Unified,
    Long,
    Short,
}

/// Cash impact of one Bybit funding settlement. Positive funding is paid by
/// longs and received by shorts; negative funding reverses that flow.
pub fn funding_cashflow(direction: TradeDirection, notional: f64, rate: f64) -> f64 {
    let amount = notional.max(0.0) * rate;
    if matches!(direction, TradeDirection::Short) { amount } else { -amount }
}

/// Market session lifecycle phase:
/// - IdleOffSession: 17:00 ET to 08:30 ET (and weekends) -> Completely idle outside open session.
/// - WakingPreSession: 08:30 ET to 09:30 ET (1 hour before session open) -> Wakes up, pre-market quote/candle prep, flat.
/// - OpenSessionActive: 09:30 ET to 16:00 ET -> Active open session trading (with open delay if configured).
/// - PostSessionWindDown: 16:00 ET to 17:00 ET (1 hour after session close) -> Post-market settlement, closes open positions, idles at 17:00.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MarketSessionPhase {
    #[default]
    IdleOffSession,
    WakingPreSession,
    OpenSessionActive,
    PostSessionWindDown,
}

impl MarketSessionPhase {
    pub fn badge_label(&self) -> &'static str {
        match self {
            Self::IdleOffSession => "🌙 IDLE (OFF-SESSION)",
            Self::WakingPreSession => "🌅 WAKING UP (PRE-SESSION)",
            Self::OpenSessionActive => "⚡ OPEN SESSION (ACTIVE)",
            Self::PostSessionWindDown => "🌆 POST-SESSION (WIND-DOWN)",
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::IdleOffSession => "Off-session idle state.",
            Self::WakingPreSession => "Pre-session warm-up: ingesting quotes & calculating grid levels.",
            Self::OpenSessionActive => {
                "Bybit BTCUSDT linear perpetual session active (11x isolated paper mode; fixed 4m candles)."
            }
            Self::PostSessionWindDown => "Post-session wind-down state.",
        }
    }

    pub fn is_active_trading(&self) -> bool {
        matches!(self, Self::OpenSessionActive)
    }

    pub fn is_idle(&self) -> bool {
        matches!(self, Self::IdleOffSession)
    }
}

fn default_grid_lookback() -> usize {
    45
}
fn default_grid_intervals() -> usize {
    4
}
fn default_stop_loss() -> f64 {
    0.1324
}
fn default_take_profit() -> f64 {
    0.0274
}
fn default_active_symbol() -> String {
    "BTCUSDT".to_string()
}
fn default_mode() -> String {
    "PAPER".to_string()
}
fn default_allocation() -> f64 {
    tr_data::EXECUTION_ALLOCATION
}
fn default_workers() -> usize {
    2
}
fn default_max_cpu() -> f64 {
    78.0
}
fn default_interval() -> usize {
    4
}
fn default_min_rel_volume() -> f64 {
    0.25
}
fn default_fast_sma_period() -> usize {
    5
}
fn default_slow_sma_period() -> usize {
    9
}
fn default_initial_qty() -> f64 {
    0.0
}
fn default_trailing_activation() -> f64 {
    0.005
}
fn default_trailing_stop() -> f64 {
    0.003
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StrategyParams {
    #[serde(default)]
    pub direction: TradeDirection,
    #[serde(default = "default_grid_lookback")]
    pub grid_lookback: usize,
    #[serde(default = "default_grid_intervals")]
    pub grid_intervals: usize,
    #[serde(default)]
    pub entry_mode: EntryMode,
    #[serde(default)]
    pub exit_mode: ExitMode,
    #[serde(default = "default_stop_loss")]
    pub stop_loss_pct: f64,
    #[serde(default = "default_take_profit")]
    pub take_profit_pct: f64,
    #[serde(default = "default_trailing_activation")]
    pub trailing_activation_pct: f64,
    #[serde(default = "default_trailing_stop")]
    pub trailing_stop_pct: f64,
    #[serde(default = "default_min_rel_volume")]
    pub min_rel_volume: f64,
    /// Fast/slow SMA periods used by the long-side cross-down exit.
    /// Defaults are deliberately conservative and remain inside the optimizer's legal range.
    #[serde(default = "default_fast_sma_period")]
    pub fast_sma_period: usize,
    #[serde(default = "default_slow_sma_period")]
    pub slow_sma_period: usize,
}

impl Default for StrategyParams {
    fn default() -> Self {
        Self {
            direction: TradeDirection::Long,
            grid_lookback: default_grid_lookback(),
            grid_intervals: default_grid_intervals(),
            entry_mode: EntryMode::AnyGridCross,
            exit_mode: ExitMode::AnyGridCrossDown,
            stop_loss_pct: 0.02,
            take_profit_pct: 0.03,
            trailing_activation_pct: default_trailing_activation(),
            trailing_stop_pct: default_trailing_stop(),
            min_rel_volume: default_min_rel_volume(),
            fast_sma_period: default_fast_sma_period(),
            slow_sma_period: default_slow_sma_period(),
        }
    }
}

impl StrategyParams {
    /// The mandatory unified default: one independent template per direction.
    /// A single StrategyParams remains directional for backtest APIs, while
    /// paper/live configuration must use this pair and never invent a side.
    pub fn default_pair() -> (Self, Self) {
        let long = Self { direction: TradeDirection::Long, ..Self::default() };
        let mut short = long.clone();
        short.direction = TradeDirection::Short;
        (long, short)
    }
}

#[cfg(test)]
mod tests {
    use super::{GridLevels, PendingPaperEntry, StrategyParams, StrategySignal, TradeDirection, funding_cashflow};

    #[test]
    fn default_strategy_is_unified_and_pair_expands_both_directions() {
        assert_eq!(StrategyParams::default().direction, TradeDirection::Long);
        let (long, short) = StrategyParams::default_pair();
        assert_eq!(long.direction, TradeDirection::Long);
        assert_eq!(short.direction, TradeDirection::Short);
    }

    #[test]
    fn funding_cashflow_has_exchange_sign_parity() {
        assert!((funding_cashflow(TradeDirection::Long, 10_000.0, 0.001) + 10.0).abs() < f64::EPSILON);
        assert!((funding_cashflow(TradeDirection::Short, 10_000.0, 0.001) - 10.0).abs() < f64::EPSILON);
        assert!((funding_cashflow(TradeDirection::Long, 10_000.0, -0.001) - 10.0).abs() < f64::EPSILON);
    }

    #[test]
    fn pending_long_entry_round_trips_with_next_bucket_identity() {
        let grid = GridLevels {
            bottom: 99.0,
            lower_mid: 99.5,
            upper_mid: 100.5,
            top: 101.0,
            levels: vec![99.0, 100.0, 101.0],
        };
        let signal = StrategySignal {
            bar_time: 1_700_000_160,
            open: 100.0,
            high: 101.0,
            low: 99.0,
            close: 100.5,
            grid,
            buy_signal: true,
            close_signal: false,
            long_signal: true,
            reverse_signal: false,
            exit_signal: false,
            entry_mode: "AnyGridCross".to_string(),
            exit_mode: "AnyGridCrossDown".to_string(),
        };
        let pending = PendingPaperEntry {
            symbol: "BTCUSDT".to_string(),
            signal_bar_time: signal.bar_time,
            execution_bucket: signal.bar_time + 240,
            params: StrategyParams::default_pair().0,
            signal,
        };
        let restored: PendingPaperEntry = serde_json::from_str(&serde_json::to_string(&pending).unwrap()).unwrap();
        assert_eq!(restored, pending);
        assert!(restored.execution_bucket > restored.signal_bar_time);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TradingSystemConfig {
    #[serde(default = "default_active_symbol")]
    pub active_symbol: String,
    #[serde(default)]
    pub active_symbols: Vec<String>,
    #[serde(default)]
    pub market: String,
    #[serde(default)]
    pub minute_intervals: Vec<usize>,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default = "default_allocation")]
    pub portfolio_allocation: f64,
    #[serde(default = "default_workers")]
    pub research_workers: usize,
    #[serde(default = "default_max_cpu")]
    pub max_cpu_percent: f64,
}

impl Default for TradingSystemConfig {
    fn default() -> Self {
        Self {
            active_symbol: "BTCUSDT".to_string(),
            active_symbols: vec!["BTCUSDT".into()],
            market: "BYBIT_LINEAR".to_string(),
            minute_intervals: STRATEGY_INTERVALS.to_vec(),
            mode: "PAPER".to_string(),
            portfolio_allocation: tr_data::EXECUTION_ALLOCATION,
            research_workers: 2,
            max_cpu_percent: 78.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolPaperConfig {
    pub symbol: String,
    #[serde(default = "default_interval")]
    pub interval: usize,
    #[serde(default = "default_mode")]
    pub mode: String,
    pub params: StrategyParams,
    /// Independent short-side parameters for unified live/paper execution.
    /// Missing on legacy configs; the loader supplies a direction-swapped
    /// compatibility fallback until a pair is promoted or configured.
    #[serde(default)]
    pub short_params: Option<StrategyParams>,
    #[serde(default)]
    pub run_id: String,
    #[serde(default)]
    pub updated_at: String,
}

/// Active paper position for a single symbol.
/// Hard rule: At most one position can exist per symbol at any time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PaperPosition {
    pub symbol: String,
    pub qty: f64,
    #[serde(default = "default_initial_qty")]
    pub initial_qty: f64,
    pub entry_price: f64,
    #[serde(default)]
    pub entry_fee: f64,
    pub peak_price: f64,
    pub trailing_armed: bool,
    #[serde(default)]
    pub trailing_stop_price: Option<f64>,
    pub entry_time: String,
    #[serde(default)]
    pub strategy_snapshot: Option<TradeStrategySnapshot>,
    /// Number of adaptive exit tranches already executed for this position.
    #[serde(default)]
    pub exit_stage: u8,
    /// Prevents repeated adaptive exits on repeated quotes for one completed candle.
    #[serde(default)]
    pub last_exit_bar_time: Option<i64>,
    /// Realized values from prior partial fills, persisted for restart/audit parity.
    #[serde(default)]
    pub realized_gross_pnl: f64,
    #[serde(default)]
    pub realized_costs: f64,
    /// Funding settlements already applied to this position. Persisted so a
    /// restart cannot charge the same Bybit event twice.
    #[serde(default)]
    pub applied_funding_ts: Vec<i64>,
    #[serde(default)]
    pub funding_pnl: f64,
}

/// A completed-candle entry signal waiting for the first quote in the next
/// aggregate bucket. Persisting the complete signal makes restart behavior
/// deterministic and prevents a historical signal from being re-derived at a
/// later price.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PendingPaperEntry {
    pub symbol: String,
    pub signal_bar_time: i64,
    pub execution_bucket: i64,
    pub params: StrategyParams,
    pub signal: StrategySignal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GridLevels {
    pub bottom: f64,
    pub lower_mid: f64,
    pub upper_mid: f64,
    pub top: f64,
    pub levels: Vec<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StrategySignal {
    pub bar_time: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub grid: GridLevels,
    pub buy_signal: bool,
    pub close_signal: bool,
    pub long_signal: bool,
    #[serde(default)]
    pub reverse_signal: bool,
    pub exit_signal: bool,
    pub entry_mode: String,
    pub exit_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Trade {
    pub entry_time: String,
    pub exit_time: String,
    pub entry_price: f64,
    pub exit_price: f64,
    pub qty: f64,
    pub gross_pnl: f64,
    pub costs: f64,
    pub net_pnl: f64,
    pub return_pct: f64,
    pub reason: String,
    #[serde(default)]
    pub strategy_snapshot: Option<TradeStrategySnapshot>,
}

/// Immutable strategy configuration and causal grid inputs used for one trade.
/// This is stored with the trade so chart markers and paper results remain auditable
/// after the active strategy is later changed by optimization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TradeStrategySnapshot {
    pub symbol: String,
    pub interval: usize,
    pub params: StrategyParams,
    pub entry_grid: GridLevels,
    #[serde(default)]
    pub exit_grid: Option<GridLevels>,
}

/// Minimum completed trade sample required before a backtest can be promoted
/// or persisted as a profitable seed.
/// Retained for API compatibility only. Rolling crypto backtests never gate,
/// erase, or hide a result based on campaign count.
pub const MIN_BACKTEST_TRADES: usize = 0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BacktestResult {
    pub symbol: String,
    pub interval: usize,
    pub params: StrategyParams,
    pub trades: Vec<Trade>,
    pub total_return_pct: f64,
    pub win_rate: f64,
    pub profit_factor: f64,
    pub max_drawdown: f64,
    pub total_trades: usize,
    pub sharpe: f64,
    pub ending_equity: f64,
    #[serde(default)]
    pub funding_pnl: f64,
}

impl BacktestResult {
    /// Number of distinct entry campaigns. Partial exits are fills belonging
    /// to the same campaign and must not be reported as separate trades.
    pub fn entry_campaign_count(&self) -> usize {
        // Older persisted summaries may not contain the trade ledger. Preserve
        // their recorded count for compatibility; new backtests always carry
        // the ledger and therefore use distinct entry campaigns below.
        if self.trades.is_empty() {
            return self.total_trades;
        }
        let mut campaigns: Vec<(&str, u64)> = Vec::new();
        for trade in &self.trades {
            let key = (trade.entry_time.as_str(), trade.entry_price.to_bits());
            if !campaigns.contains(&key) {
                campaigns.push(key);
            }
        }
        campaigns.len()
    }

    /// Number of persisted execution fills, including partial exits.
    pub fn exit_fill_count(&self) -> usize {
        self.trades.len()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromotionGate {
    pub allowed: bool,
    pub reason: String,
    pub beats_baseline: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StrategyMarker {
    pub ts: i64,
    pub price: f64,
    pub is_buy: bool,
    pub label: String,
    pub pnl_pct: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum SignalAlertType {
    Buy,
    Sell,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignalAlert {
    pub id: String,
    pub timestamp: i64,
    pub time_str: String,
    pub symbol: String,
    pub alert_type: SignalAlertType,
    pub entry_price: f64,
    pub exit_price: Option<f64>,
    pub qty: f64,
    pub pnl_aud: Option<f64>,
    pub return_pct: Option<f64>,
    pub reason: String,
}

/// Bybit BTCUSDT 24x7 isolated-margin paper portfolio constants ($100.00 USD starting balance).
pub const DEFAULT_MEMBER_DIRECT_BALANCE: f64 = 100.0;
pub const DEFAULT_SUPER_BALANCE: f64 = 100.0;
pub const DEFAULT_CORE_SUPER_BALANCE: f64 = 0.0;
pub const DEFAULT_TESTING_BALANCE: f64 = 100.0;

/// Returns configured interval and persisted BTCUSDT backtest statistics.
/// (interval_min, return_pct, win_rate, profit_factor, total_trades, cumulative_pnl_usd)
pub fn symbol_promoted_stats(_ticker: &str) -> (usize, f64, f64, f64, usize, f64) {
    let root = tr_data::runtime_dir();
    if let Some(stats) = crate::storage::load_promoted_stats(&root, tr_data::BYBIT_SYMBOL) {
        return (
            stats.interval,
            stats.return_pct,
            stats.win_rate,
            stats.profit_factor,
            stats.total_trades,
            stats.cum_pnl_usd,
        );
    }
    (1, 0.0, 0.0, 0.0, 0, 0.0)
}
