//! Bounded alternative grid construction, activation, sizing, and exit families.
//!
//! This module is deliberately separate from `ema_grid_optimizer`.  It is a
//! research harness for comparing grid geometry, not a promotion decision.
//! Signals are formed from completed 4-minute candles and are executed at the
//! following candle's open.  Every grid and exit choice is therefore causal
//! and includes the same fee/slippage model used by the paper order engine.

use crate::exits::{PaperOrderEngine, exit_fill_accounting, long_stop_fill_price, long_trigger_fill_price};
use crate::model::{BacktestResult, StrategyParams, Trade};
use serde::{Deserialize, Serialize};
use tr_core::Bar;

pub const ALT_GRID_LEVEL_BOUNDS: (usize, usize) = (1, 12);
pub const ALT_GRID_PERCENT_SPACING_BOUNDS: (f64, f64) = (0.0005, 0.10);
pub const ALT_GRID_ATR_PERIOD_BOUNDS: (usize, usize) = (4, 64);
pub const ALT_GRID_ATR_MULTIPLIER_BOUNDS: (f64, f64) = (0.25, 5.0);
pub const ALT_GRID_VOL_LOOKBACK_BOUNDS: (usize, usize) = (8, 96);
pub const ALT_GRID_VOL_FACTOR_BOUNDS: (f64, f64) = (0.25, 4.0);
pub const ALT_GRID_ENTRY_LOOKBACK_BOUNDS: (usize, usize) = (4, 96);
pub const ALT_GRID_CONFIRMATION_BOUNDS: (usize, usize) = (1, 8);
pub const ALT_GRID_HOLD_BARS_BOUNDS: (usize, usize) = (1, 2_880);

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum AlternativeEntry {
    EmaCross { fast_period: usize, slow_period: usize },
    Breakout { lookback: usize, buffer_pct: f64 },
    EmaSlope { ema_period: usize, slope_bars: usize, min_slope_pct: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum GridConstruction {
    /// Equal percentage distance from the entry price at each level.
    Percentage { spacing_pct: f64 },
    /// Equal absolute distance in ATR units at the signal candle.
    AtrSpaced { atr_period: usize, multiplier: f64 },
    /// Percentage distance expands/contracts with causal ATR percentage
    /// relative to its own prior rolling ATR baseline.
    VolatilityAdaptive {
        atr_period: usize,
        baseline_period: usize,
        base_spacing_pct: f64,
        min_factor: f64,
        max_factor: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrancheSizing {
    EqualQuantity,
    /// Each exit tranche targets the same quote-currency notional.  Quantity
    /// is calculated from that tranche's target price and is capped by the
    /// remaining position.
    EqualDollar,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum GridActivation {
    Always,
    /// Only permit new grids while ATR/close remains inside a causal band.
    AtrBand {
        atr_period: usize,
        min_atr_pct: f64,
        max_atr_pct: f64,
    },
    /// Only permit new grids while the recent range and ATR are compressed.
    RangeCompression {
        lookback: usize,
        max_range_pct: f64,
        max_atr_pct: f64,
        confirmations: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum GridExitFamily {
    /// Take equal tranches at grid targets and reduce equal tranches at stops.
    Ladder,
    /// Grid ladder plus bearish-cross full exit when profitable; a losing
    /// bearish cross consumes the first stop tranche.
    CrossDownFull { min_profit_pct: f64 },
    /// Grid ladder plus a causal ATR trailing stop based on the prior bar.
    AtrTrailing { atr_period: usize, multiplier: f64 },
    /// Grid ladder plus a time-based full exit once the trade is profitable.
    TimedProfit { max_hold_bars: usize, min_profit_pct: f64 },
    /// A causal ratchet that never loosens. The stop activates after the
    /// configured profit threshold, then advances only when the new stop is
    /// at least `step` beyond the prior stop. Percentage mode interprets
    /// `step` and `offset` as fractions of entry price; ATR mode interprets
    /// them as ATR multiples using the prior completed candle's ATR.
    Ratchet {
        activation_pct: f64,
        step: f64,
        offset: f64,
        atr_period: usize,
        mode: RatchetMode,
        cross_down_override: CrossDownOverride,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RatchetMode {
    Percentage,
    Atr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CrossDownOverride {
    None,
    FullTakeProfit,
    FirstStopTranche,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AlternativeGridParams {
    pub entry: AlternativeEntry,
    pub construction: GridConstruction,
    pub levels: usize,
    pub sizing: TrancheSizing,
    pub activation: GridActivation,
    pub exits: GridExitFamily,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlternativeGridCandidateEvaluation {
    pub params: AlternativeGridParams,
    pub result: BacktestResult,
}

/// Returns a deterministic, bounded research set covering each alternative
/// family. It is small enough for a five-day sweep while varying entry,
/// geometry, activation, sizing, and exit independently.
pub fn bounded_alternative_grid_candidates() -> Vec<AlternativeGridParams> {
    let entries = [
        AlternativeEntry::EmaCross { fast_period: 4, slow_period: 21 },
        AlternativeEntry::EmaCross { fast_period: 8, slow_period: 34 },
        AlternativeEntry::Breakout { lookback: 24, buffer_pct: 0.001 },
        AlternativeEntry::EmaSlope { ema_period: 21, slope_bars: 4, min_slope_pct: 0.001 },
    ];
    let constructions = [
        GridConstruction::Percentage { spacing_pct: 0.005 },
        GridConstruction::Percentage { spacing_pct: 0.01 },
        GridConstruction::AtrSpaced { atr_period: 14, multiplier: 1.0 },
        GridConstruction::VolatilityAdaptive {
            atr_period: 14,
            baseline_period: 48,
            base_spacing_pct: 0.0075,
            min_factor: 0.75,
            max_factor: 1.5,
        },
    ];
    let activations = [
        GridActivation::Always,
        GridActivation::RangeCompression { lookback: 48, max_range_pct: 0.08, max_atr_pct: 0.02, confirmations: 2 },
    ];
    let exits = [
        GridExitFamily::Ladder,
        GridExitFamily::CrossDownFull { min_profit_pct: 0.0 },
        GridExitFamily::AtrTrailing { atr_period: 14, multiplier: 1.5 },
        GridExitFamily::TimedProfit { max_hold_bars: 180, min_profit_pct: 0.0 },
    ];
    let mut candidates =
        Vec::with_capacity(entries.len() * constructions.len() * 2 * 2 * activations.len() * exits.len());
    for entry in entries {
        for construction in constructions {
            for levels in [2, 3] {
                for sizing in [TrancheSizing::EqualQuantity, TrancheSizing::EqualDollar] {
                    for activation in activations {
                        for exits in exits {
                            let params =
                                AlternativeGridParams { entry, construction, levels, sizing, activation, exits };
                            debug_assert!(params.validate().is_ok());
                            candidates.push(params);
                        }
                    }
                }
            }
        }
    }
    candidates
}

/// Replays every supplied candidate independently. No candidate is selected
/// or promoted here; callers must rank results on an untouched OOS window and
/// apply their normal trade-count, drawdown, and baseline gates.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_alternative_grid_candidates(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    candidates: &[AlternativeGridParams],
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
) -> Result<Vec<AlternativeGridCandidateEvaluation>, String> {
    let mut evaluations = Vec::with_capacity(candidates.len());
    for &params in candidates {
        let result = run_alternative_grid_backtest(
            symbol,
            interval,
            candles,
            params,
            capital,
            allocation,
            slippage_bps,
            commission,
        )?;
        evaluations.push(AlternativeGridCandidateEvaluation { params, result });
    }
    Ok(evaluations)
}

impl Default for AlternativeGridParams {
    fn default() -> Self {
        Self {
            entry: AlternativeEntry::EmaCross { fast_period: 8, slow_period: 34 },
            construction: GridConstruction::Percentage { spacing_pct: 0.006 },
            levels: 4,
            sizing: TrancheSizing::EqualQuantity,
            activation: GridActivation::Always,
            exits: GridExitFamily::CrossDownFull { min_profit_pct: 0.0 },
        }
    }
}

impl AlternativeGridParams {
    pub fn validate(self) -> Result<Self, String> {
        if !(ALT_GRID_LEVEL_BOUNDS.0..=ALT_GRID_LEVEL_BOUNDS.1).contains(&self.levels) {
            return Err(format!("levels outside {:?}", ALT_GRID_LEVEL_BOUNDS));
        }
        validate_entry(self.entry)?;
        validate_construction(self.construction)?;
        validate_activation(self.activation)?;
        validate_exit(self.exits)?;
        Ok(self)
    }

    fn minimum_history(self) -> usize {
        let entry = match self.entry {
            AlternativeEntry::EmaCross { slow_period, .. } => slow_period + 2,
            AlternativeEntry::Breakout { lookback, .. } => lookback + 1,
            AlternativeEntry::EmaSlope { ema_period, slope_bars, .. } => ema_period + slope_bars + 1,
        };
        let construction = match self.construction {
            GridConstruction::Percentage { .. } => 0,
            GridConstruction::AtrSpaced { atr_period, .. } => atr_period + 1,
            GridConstruction::VolatilityAdaptive { atr_period, baseline_period, .. } => {
                atr_period + baseline_period + 1
            }
        };
        let activation = match self.activation {
            GridActivation::Always => 0,
            GridActivation::AtrBand { atr_period, .. } => atr_period + 1,
            GridActivation::RangeCompression { lookback, confirmations, .. } => lookback + confirmations,
        };
        let exit = match self.exits {
            GridExitFamily::AtrTrailing { atr_period, .. } => atr_period + 1,
            GridExitFamily::Ratchet { atr_period, mode: RatchetMode::Atr, .. } => atr_period + 1,
            _ => 0,
        };
        entry.max(construction).max(activation).max(exit) + 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct SpacingSnapshot {
    absolute: f64,
}

#[derive(Debug, Clone)]
struct OpenPosition {
    entry_ts: i64,
    entry_price: f64,
    initial_qty: f64,
    qty: f64,
    entry_fee: f64,
    tp_levels: Vec<f64>,
    sl_levels: Vec<f64>,
    next_tp: usize,
    next_sl: usize,
    peak_close: f64,
    hold_bars: usize,
    ratchet_stop: Option<f64>,
}

/// A causal fill/state transition emitted by the alternative-grid replay.
///
/// The event stream is produced by the same replay loop as
/// [`run_alternative_grid_backtest_range`]. `position_qty` is the quantity
/// remaining immediately after the event, making the stream suitable for
/// paper-account reconstruction and restart snapshots.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlternativeGridEvent {
    pub timestamp: i64,
    pub kind: AlternativeGridEventKind,
    pub price: f64,
    pub quantity: f64,
    pub fee: f64,
    pub slippage: f64,
    pub position_qty: f64,
    pub position_entry_price: Option<f64>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AlternativeGridEventKind {
    Entry,
    PartialExit,
    FullExit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlternativeGridReplay {
    pub result: BacktestResult,
    pub events: Vec<AlternativeGridEvent>,
    pub open_position: Option<AlternativeGridOpenPosition>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlternativeGridOpenPosition {
    pub entry_timestamp: i64,
    pub entry_price: f64,
    pub initial_quantity: f64,
    pub remaining_quantity: f64,
    pub entry_fee: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PendingAction {
    Entry { spacing: SpacingSnapshot },
    Partial { start: usize, count: usize, stop: bool },
    Full { reason: &'static str },
}

/// Causally replays one alternative grid configuration on completed 4-minute
/// candles.  Activation gates new entries; an already-open grid is left under
/// its original geometry and protective exits rather than being rewritten from
/// future information.
#[allow(clippy::too_many_arguments)]
pub fn run_alternative_grid_backtest(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: AlternativeGridParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
) -> Result<BacktestResult, String> {
    run_alternative_grid_backtest_range(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        1,
        candles.len(),
    )
}

/// Replays a candidate while retaining the complete candle history for
/// indicator warm-up but scoring/executing only in `score_start..score_end`.
/// This is the range primitive used by staged research: earlier candles can
/// warm indicators, but cannot create trades, and candles after `score_end`
/// are never inspected by the execution loop.
#[allow(clippy::too_many_arguments)]
pub fn run_alternative_grid_backtest_range(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: AlternativeGridParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    score_start: usize,
    score_end: usize,
) -> Result<BacktestResult, String> {
    Ok(run_alternative_grid_replay_range(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        score_start,
        score_end,
    )?
    .result)
}

/// Runs the exact same causal replay as `run_alternative_grid_backtest_range`
/// and exposes every account-relevant transition. No second signal or fill
/// implementation exists: the ordinary backtest is a projection of this
/// replay's result.
#[allow(clippy::too_many_arguments)]
pub fn run_alternative_grid_event_stream_range(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: AlternativeGridParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    score_start: usize,
    score_end: usize,
) -> Result<AlternativeGridReplay, String> {
    run_alternative_grid_replay_range(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        score_start,
        score_end,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_alternative_grid_replay_range(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: AlternativeGridParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    score_start: usize,
    score_end: usize,
) -> Result<AlternativeGridReplay, String> {
    let params = params.validate()?;
    if interval != 4 {
        return Err("alternative grids require completed 4-minute candles".into());
    }
    if score_start < 1 || score_start >= score_end || score_end > candles.len() {
        return Err("invalid causal score range".into());
    }
    if candles.len() < params.minimum_history() {
        return Err("insufficient completed 4-minute history for alternative grid".into());
    }
    if !capital.is_finite() || capital <= 0.0 || !allocation.is_finite() || !(0.0..=1.0).contains(&allocation) {
        return Err("capital and allocation must be finite and allocation must be in [0,1]".into());
    }
    if candles.windows(2).any(|pair| pair[1].ts <= pair[0].ts) {
        return Err("candles must be strictly chronological".into());
    }
    // The staged campaign and paper consumer must see the same completed
    // 4-minute timeline.  A missing bar would otherwise silently change EMA,
    // ATR, cross, hold-bar, and ratchet state while still passing the weaker
    // chronological check.
    let interval_seconds = interval as i64 * 60;
    if candles.windows(2).any(|pair| pair[1].ts - pair[0].ts != interval_seconds) {
        return Err("candles contain a missing or non-4-minute bar".into());
    }
    if candles.iter().any(|bar| {
        !bar.open.is_finite()
            || !bar.high.is_finite()
            || !bar.low.is_finite()
            || !bar.close.is_finite()
            || bar.open <= 0.0
            || bar.high <= 0.0
            || bar.low <= 0.0
            || bar.close <= 0.0
            || bar.high < bar.low
            || bar.high < bar.open
            || bar.high < bar.close
            || bar.low > bar.open
            || bar.low > bar.close
            || !bar.volume.is_finite()
            || bar.volume < 0.0
    }) {
        return Err("candles contain invalid OHLCV values".into());
    }

    let closes: Vec<f64> = candles.iter().map(|bar| bar.close).collect();
    let fast_period = entry_fast_period(params.entry);
    let slow_period = entry_slow_period(params.entry);
    let ema_fast = fast_period.map(|period| ema_series(&closes, period));
    let ema_slow = slow_period.map(|period| ema_series(&closes, period));
    let construction_atrs = match params.construction {
        GridConstruction::AtrSpaced { atr_period, .. } | GridConstruction::VolatilityAdaptive { atr_period, .. } => {
            Some(atrs_for(candles, atr_period))
        }
        GridConstruction::Percentage { .. } => None,
    };
    let baseline_atrs = match params.construction {
        GridConstruction::VolatilityAdaptive { atr_period, baseline_period, .. } => {
            Some(rolling_mean_atr_pct(candles, &atrs_for(candles, atr_period), baseline_period))
        }
        _ => None,
    };
    let activation_atrs = activation_atr_series(candles, params.activation);
    let trailing_atrs = match params.exits {
        GridExitFamily::AtrTrailing { atr_period, .. } => Some(atrs_for(candles, atr_period)),
        GridExitFamily::Ratchet { mode: RatchetMode::Atr, atr_period, .. } => Some(atrs_for(candles, atr_period)),
        _ => None,
    };
    let slip = slippage_bps.max(0.0) / 10_000.0;
    let fee_rate = if commission > 0.0 { commission } else { tr_data::TAKER_FEE_RATE };
    let leverage = tr_data::ISOLATED_LEVERAGE as f64;
    let mut cash = capital;
    let mut position: Option<OpenPosition> = None;
    let mut pending = None;
    let mut engine = PaperOrderEngine::default();
    let mut trades = Vec::new();
    let mut events = Vec::new();
    let mut peak_equity = capital;
    let mut max_drawdown = 0.0;

    for i in 0..score_end {
        if let Some(action) = pending.take() {
            execute_pending(
                action,
                candles[i].open,
                candles[i].ts,
                symbol,
                params,
                allocation,
                slip,
                fee_rate,
                leverage,
                &mut cash,
                &mut position,
                &mut engine,
                &mut trades,
                &mut events,
            );
        }
        mark_drawdown(&mut peak_equity, &mut max_drawdown, equity(cash, position.as_ref(), candles[i].close, leverage));

        if let Some(open) = position.as_mut() {
            open.hold_bars += 1;
            let prior_peak = open.peak_close;
            open.peak_close = open.peak_close.max(candles[i].close);
            let stop_hits = open.sl_levels[open.next_sl..].iter().take_while(|level| candles[i].low <= **level).count();
            let tp_hits = open.tp_levels[open.next_tp..].iter().take_while(|level| candles[i].high >= **level).count();
            let cross_down = ema_fast
                .as_ref()
                .zip(ema_slow.as_ref())
                .is_some_and(|(fast, slow)| i > 0 && fast[i] < slow[i] && fast[i - 1] >= slow[i - 1]);
            let profitable = candles[i].close / open.entry_price - 1.0 >= exit_profit_threshold(params.exits);
            let trail_hit = match params.exits {
                GridExitFamily::AtrTrailing { multiplier, .. } if i > 0 => {
                    let prior_atr = trailing_atrs.as_ref().and_then(|values| values.get(i - 1)).copied().unwrap_or(0.0);
                    prior_atr > 0.0
                        && prior_peak > open.entry_price
                        && candles[i].close <= prior_peak - multiplier * prior_atr
                }
                _ => false,
            };
            let timed_hit = matches!(params.exits, GridExitFamily::TimedProfit { max_hold_bars, .. } if open.hold_bars >= max_hold_bars);
            let ratchet_hit = update_ratchet_stop(open, params.exits, i, candles, trailing_atrs.as_deref());

            if pending.is_none() && stop_hits > 0 {
                let start = open.next_sl;
                open.next_sl += stop_hits;
                pending = Some(if open.next_sl >= params.levels {
                    PendingAction::Full { reason: "STOP_LOSS" }
                } else {
                    PendingAction::Partial { start, count: stop_hits, stop: true }
                });
            } else if pending.is_none() && trail_hit {
                pending = Some(PendingAction::Full { reason: "TRAILING_STOP" });
            } else if pending.is_none() && ratchet_hit {
                pending = Some(PendingAction::Full { reason: "RATCHET_STOP" });
            } else if pending.is_none() && cross_down && matches!(params.exits, GridExitFamily::CrossDownFull { .. }) {
                if profitable {
                    pending = Some(PendingAction::Full { reason: "TAKE_PROFIT" });
                } else if open.next_sl == 0 {
                    open.next_sl = 1;
                    pending = Some(PendingAction::Partial { start: 0, count: 1, stop: true });
                }
            } else if pending.is_none()
                && cross_down
                && let GridExitFamily::Ratchet { cross_down_override, .. } = params.exits
            {
                match cross_down_override {
                    CrossDownOverride::FullTakeProfit if profitable => {
                        pending = Some(PendingAction::Full { reason: "TAKE_PROFIT" });
                    }
                    CrossDownOverride::FirstStopTranche if open.next_sl == 0 => {
                        open.next_sl = 1;
                        pending = Some(PendingAction::Partial { start: 0, count: 1, stop: true });
                    }
                    _ => {}
                }
            } else if pending.is_none() && timed_hit && profitable {
                pending = Some(PendingAction::Full { reason: "TIME_PROFIT" });
            } else if pending.is_none() && tp_hits > 0 {
                let start = open.next_tp;
                open.next_tp += tp_hits;
                pending = Some(if open.next_tp >= params.levels {
                    PendingAction::Full { reason: "TAKE_PROFIT" }
                } else {
                    PendingAction::Partial { start, count: tp_hits, stop: false }
                });
            }
        } else if pending.is_none()
            && i >= score_start
            && i + 1 < score_end
            && entry_signal(params.entry, i, candles, ema_fast.as_deref(), ema_slow.as_deref())
            && activation_active(params.activation, i, candles, activation_atrs.as_deref())
            && let Some(spacing) = spacing_at_signal(
                params.construction,
                i,
                candles,
                construction_atrs.as_deref(),
                baseline_atrs.as_deref(),
            )
        {
            pending = Some(PendingAction::Entry { spacing });
        }
    }

    if let Some(mut open) = position.take() {
        let last = candles[score_end - 1];
        let price = last.close * (1.0 - slip);
        engine.end_of_data(open.qty, price, last.ts);
        let qty = open.qty;
        record_exit(
            &mut open,
            qty,
            price,
            last.ts,
            "END_OF_DATA",
            fee_rate,
            leverage,
            &mut cash,
            &mut trades,
            &mut events,
            slip,
        );
    }
    let ending_equity = cash;
    let wins = trades.iter().filter(|trade| trade.net_pnl > 0.0).count();
    let gross_profit: f64 = trades.iter().filter(|trade| trade.net_pnl > 0.0).map(|trade| trade.net_pnl).sum();
    let gross_loss: f64 = trades.iter().filter(|trade| trade.net_pnl < 0.0).map(|trade| -trade.net_pnl).sum();
    let total_trades = trades.len();
    let strategy_params = StrategyParams {
        entry_ema_fast: fast_period.unwrap_or(StrategyParams::default().entry_ema_fast),
        entry_ema_slow: slow_period.unwrap_or(StrategyParams::default().entry_ema_slow),
        ..Default::default()
    };
    let result = BacktestResult {
        symbol: symbol.to_string(),
        interval,
        params: strategy_params,
        trades,
        total_return_pct: (ending_equity / capital - 1.0) * 100.0,
        win_rate: if total_trades == 0 { 0.0 } else { wins as f64 / total_trades as f64 * 100.0 },
        profit_factor: if gross_loss > 0.0 { gross_profit / gross_loss } else { 0.0 },
        max_drawdown,
        total_trades,
        sharpe: 0.0,
        ending_equity,
        funding_pnl: 0.0,
    };
    let open_position = position.map(|open| AlternativeGridOpenPosition {
        entry_timestamp: open.entry_ts,
        entry_price: open.entry_price,
        initial_quantity: open.initial_qty,
        remaining_quantity: open.qty,
        entry_fee: open.entry_fee,
    });
    Ok(AlternativeGridReplay { result, events, open_position })
}

#[allow(clippy::too_many_arguments)]
fn execute_pending(
    action: PendingAction,
    open_price: f64,
    ts: i64,
    symbol: &str,
    params: AlternativeGridParams,
    allocation: f64,
    slip: f64,
    fee_rate: f64,
    leverage: f64,
    cash: &mut f64,
    position: &mut Option<OpenPosition>,
    engine: &mut PaperOrderEngine,
    trades: &mut Vec<Trade>,
    events: &mut Vec<AlternativeGridEvent>,
) {
    match action {
        PendingAction::Entry { spacing } => {
            if position.is_some() {
                return;
            }
            let fill = open_price * (1.0 + slip);
            let unit_margin = fill / leverage + fill * fee_rate;
            let qty = (cash.max(0.0) * allocation / unit_margin / tr_data::EXECUTION_QTY_STEP).floor()
                * tr_data::EXECUTION_QTY_STEP;
            if qty <= 0.0 {
                return;
            }
            let entry_fee = fill * qty * fee_rate;
            *cash -= fill * qty / leverage + entry_fee;
            let tp_levels: Vec<f64> = (1..=params.levels).map(|level| fill + spacing.absolute * level as f64).collect();
            let sl_levels: Vec<f64> = (1..=params.levels).map(|level| fill - spacing.absolute * level as f64).collect();
            engine.place_long_grid(symbol, qty, sl_levels[0], tp_levels[0], ts);
            *position = Some(OpenPosition {
                entry_ts: ts,
                entry_price: fill,
                initial_qty: qty,
                qty,
                entry_fee,
                tp_levels,
                sl_levels,
                next_tp: 0,
                next_sl: 0,
                peak_close: fill,
                hold_bars: 0,
                ratchet_stop: None,
            });
            events.push(AlternativeGridEvent {
                timestamp: ts,
                kind: AlternativeGridEventKind::Entry,
                price: fill,
                quantity: qty,
                fee: entry_fee,
                slippage: fill - open_price,
                position_qty: qty,
                position_entry_price: Some(fill),
                reason: None,
            });
        }
        PendingAction::Partial { start, count, stop } => {
            if let Some(open) = position.as_mut() {
                let qty = (start..start + count)
                    .map(|index| tranche_qty(params.sizing, open, index, stop))
                    .sum::<f64>()
                    .min(open.qty);
                if qty > 0.0 {
                    let exit_price = open_price * (1.0 - slip);
                    engine.fill_grid_partial(qty, exit_price, ts);
                    record_exit(
                        open,
                        qty,
                        exit_price,
                        ts,
                        if stop { "STOP_LOSS" } else { "TAKE_PROFIT" },
                        fee_rate,
                        leverage,
                        cash,
                        trades,
                        events,
                        slip,
                    );
                }
            }
        }
        PendingAction::Full { reason } => {
            if let Some(mut open) = position.take() {
                let exit_price = if reason == "STOP_LOSS" {
                    long_stop_fill_price(open.entry_price, open_price, slip * 10_000.0)
                } else {
                    long_trigger_fill_price(open_price, slip * 10_000.0)
                };
                if reason == "STOP_LOSS" || reason == "TRAILING_STOP" {
                    engine.fill_stop(open.qty, exit_price, ts);
                } else {
                    engine.fill_tp1_signed(
                        crate::model::TradeDirection::Long,
                        open.qty,
                        exit_price,
                        open.entry_price,
                        ts,
                    );
                }
                let qty = open.qty;
                record_exit(&mut open, qty, exit_price, ts, reason, fee_rate, leverage, cash, trades, events, slip);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn record_exit(
    open: &mut OpenPosition,
    qty: f64,
    exit_price: f64,
    ts: i64,
    reason: &str,
    fee_rate: f64,
    leverage: f64,
    cash: &mut f64,
    trades: &mut Vec<Trade>,
    events: &mut Vec<AlternativeGridEvent>,
    slip: f64,
) {
    let exit_fee = exit_price * qty * fee_rate;
    let gross = (exit_price - open.entry_price) * qty;
    let (_, costs, net, released, _) =
        exit_fill_accounting(open.entry_price, exit_price, qty, open.initial_qty, open.entry_fee, exit_fee, leverage);
    *cash += released + gross - exit_fee;
    trades.push(Trade {
        entry_time: open.entry_ts.to_string(),
        exit_time: ts.to_string(),
        entry_price: open.entry_price,
        exit_price,
        qty,
        gross_pnl: gross,
        costs,
        net_pnl: net,
        return_pct: if released > 0.0 { net / released * 100.0 } else { 0.0 },
        reason: reason.to_string(),
        strategy_snapshot: None,
    });
    open.qty = (open.qty - qty).max(0.0);
    events.push(AlternativeGridEvent {
        timestamp: ts,
        kind: if open.qty == 0.0 { AlternativeGridEventKind::FullExit } else { AlternativeGridEventKind::PartialExit },
        price: exit_price,
        quantity: qty,
        fee: exit_fee,
        slippage: exit_price * slip,
        position_qty: open.qty,
        position_entry_price: (open.qty > 0.0).then_some(open.entry_price),
        reason: Some(reason.to_string()),
    });
}

fn tranche_qty(sizing: TrancheSizing, open: &OpenPosition, index: usize, stop: bool) -> f64 {
    match sizing {
        TrancheSizing::EqualQuantity => open.initial_qty / open.tp_levels.len() as f64,
        TrancheSizing::EqualDollar => {
            let target = if stop { open.sl_levels[index] } else { open.tp_levels[index] };
            (open.entry_price * open.initial_qty / open.tp_levels.len() as f64 / target).max(0.0)
        }
    }
}

fn validate_entry(entry: AlternativeEntry) -> Result<(), String> {
    match entry {
        AlternativeEntry::EmaCross { fast_period, slow_period } => {
            if !(2..=64).contains(&fast_period) || !(3..=256).contains(&slow_period) || slow_period <= fast_period {
                return Err("EMA entry periods are outside bounded ranges".into());
            }
        }
        AlternativeEntry::Breakout { lookback, buffer_pct } => {
            if !(ALT_GRID_ENTRY_LOOKBACK_BOUNDS.0..=ALT_GRID_ENTRY_LOOKBACK_BOUNDS.1).contains(&lookback)
                || !buffer_pct.is_finite()
                || !(0.0..=0.05).contains(&buffer_pct)
            {
                return Err("breakout entry parameters are outside bounded ranges".into());
            }
        }
        AlternativeEntry::EmaSlope { ema_period, slope_bars, min_slope_pct } => {
            if !(3..=256).contains(&ema_period)
                || !(ALT_GRID_ENTRY_LOOKBACK_BOUNDS.0..=ALT_GRID_ENTRY_LOOKBACK_BOUNDS.1).contains(&slope_bars)
                || !min_slope_pct.is_finite()
                || !(0.0..=0.05).contains(&min_slope_pct)
            {
                return Err("EMA slope entry parameters are outside bounded ranges".into());
            }
        }
    }
    Ok(())
}

fn validate_construction(construction: GridConstruction) -> Result<(), String> {
    match construction {
        GridConstruction::Percentage { spacing_pct } => {
            validate_range("percentage spacing", spacing_pct, ALT_GRID_PERCENT_SPACING_BOUNDS)
        }
        GridConstruction::AtrSpaced { atr_period, multiplier } => {
            validate_usize("ATR period", atr_period, ALT_GRID_ATR_PERIOD_BOUNDS)?;
            validate_range("ATR multiplier", multiplier, ALT_GRID_ATR_MULTIPLIER_BOUNDS)
        }
        GridConstruction::VolatilityAdaptive {
            atr_period,
            baseline_period,
            base_spacing_pct,
            min_factor,
            max_factor,
        } => {
            validate_usize("ATR period", atr_period, ALT_GRID_ATR_PERIOD_BOUNDS)?;
            validate_usize("baseline period", baseline_period, ALT_GRID_VOL_LOOKBACK_BOUNDS)?;
            validate_range("base spacing", base_spacing_pct, ALT_GRID_PERCENT_SPACING_BOUNDS)?;
            validate_range("minimum volatility factor", min_factor, ALT_GRID_VOL_FACTOR_BOUNDS)?;
            validate_range("maximum volatility factor", max_factor, ALT_GRID_VOL_FACTOR_BOUNDS)?;
            if min_factor > max_factor {
                return Err("minimum volatility factor cannot exceed maximum".into());
            }
            Ok(())
        }
    }
}

fn validate_activation(activation: GridActivation) -> Result<(), String> {
    match activation {
        GridActivation::Always => Ok(()),
        GridActivation::AtrBand { atr_period, min_atr_pct, max_atr_pct } => {
            validate_usize("activation ATR period", atr_period, ALT_GRID_ATR_PERIOD_BOUNDS)?;
            validate_range("minimum activation ATR", min_atr_pct, (0.0, 0.25))?;
            validate_range("maximum activation ATR", max_atr_pct, (0.0001, 0.50))?;
            if min_atr_pct > max_atr_pct {
                return Err("minimum activation ATR cannot exceed maximum".into());
            }
            Ok(())
        }
        GridActivation::RangeCompression { lookback, max_range_pct, max_atr_pct, confirmations } => {
            validate_usize("activation lookback", lookback, ALT_GRID_VOL_LOOKBACK_BOUNDS)?;
            validate_usize("activation confirmations", confirmations, ALT_GRID_CONFIRMATION_BOUNDS)?;
            validate_range("maximum activation range", max_range_pct, (0.0001, 1.0))?;
            validate_range("maximum activation ATR", max_atr_pct, (0.0001, 0.50))
        }
    }
}

fn validate_exit(exit: GridExitFamily) -> Result<(), String> {
    match exit {
        GridExitFamily::Ladder => Ok(()),
        GridExitFamily::CrossDownFull { min_profit_pct } => {
            validate_range("cross-down profit", min_profit_pct, (0.0, 0.50))
        }
        GridExitFamily::AtrTrailing { atr_period, multiplier } => {
            validate_usize("trailing ATR period", atr_period, ALT_GRID_ATR_PERIOD_BOUNDS)?;
            validate_range("trailing ATR multiplier", multiplier, ALT_GRID_ATR_MULTIPLIER_BOUNDS)
        }
        GridExitFamily::TimedProfit { max_hold_bars, min_profit_pct } => {
            validate_usize("maximum hold bars", max_hold_bars, ALT_GRID_HOLD_BARS_BOUNDS)?;
            validate_range("timed profit", min_profit_pct, (0.0, 0.50))
        }
        GridExitFamily::Ratchet { activation_pct, step, offset, atr_period, mode, .. } => {
            validate_range("ratchet activation", activation_pct, (0.0, 0.50))?;
            validate_range("ratchet step", step, (0.0001, 0.50))?;
            validate_range("ratchet offset", offset, (0.0001, 0.50))?;
            if matches!(mode, RatchetMode::Atr) {
                validate_usize("ratchet ATR period", atr_period, ALT_GRID_ATR_PERIOD_BOUNDS)?;
            }
            Ok(())
        }
    }
}

fn update_ratchet_stop(
    open: &mut OpenPosition,
    exit: GridExitFamily,
    index: usize,
    candles: &[Bar],
    atrs: Option<&[f64]>,
) -> bool {
    let GridExitFamily::Ratchet { activation_pct, step, offset, mode, .. } = exit else { return false };
    if open.peak_close / open.entry_price - 1.0 < activation_pct {
        return false;
    }
    let candidate = match mode {
        RatchetMode::Percentage => open.peak_close * (1.0 - offset),
        RatchetMode::Atr => {
            let prior_atr = index
                .checked_sub(1)
                .and_then(|prior| atrs.and_then(|values| values.get(prior)))
                .copied()
                .unwrap_or(0.0);
            if prior_atr <= 0.0 {
                return false;
            }
            open.peak_close - offset * prior_atr
        }
    }
    .max(open.entry_price);
    let minimum_advance = match mode {
        RatchetMode::Percentage => step * open.entry_price,
        RatchetMode::Atr => {
            index.checked_sub(1).and_then(|prior| atrs.and_then(|values| values.get(prior))).copied().unwrap_or(0.0)
                * step
        }
    };
    if minimum_advance <= 0.0 {
        return false;
    }
    if open.ratchet_stop.is_none() || candidate >= open.ratchet_stop.unwrap() + minimum_advance {
        open.ratchet_stop = Some(candidate);
    }
    open.ratchet_stop.is_some_and(|stop| candles[index].low <= stop)
}

fn validate_usize(name: &str, value: usize, bounds: (usize, usize)) -> Result<(), String> {
    if !(bounds.0..=bounds.1).contains(&value) { Err(format!("{name} outside {bounds:?}")) } else { Ok(()) }
}

fn validate_range(name: &str, value: f64, bounds: (f64, f64)) -> Result<(), String> {
    if !value.is_finite() || !(bounds.0..=bounds.1).contains(&value) {
        Err(format!("{name} outside {bounds:?}"))
    } else {
        Ok(())
    }
}

fn entry_fast_period(entry: AlternativeEntry) -> Option<usize> {
    match entry {
        AlternativeEntry::EmaCross { fast_period, .. } => Some(fast_period),
        _ => None,
    }
}

fn entry_slow_period(entry: AlternativeEntry) -> Option<usize> {
    match entry {
        AlternativeEntry::EmaCross { slow_period, .. } => Some(slow_period),
        AlternativeEntry::EmaSlope { ema_period, .. } => Some(ema_period),
        AlternativeEntry::Breakout { .. } => None,
    }
}

fn entry_signal(
    entry: AlternativeEntry,
    i: usize,
    candles: &[Bar],
    fast: Option<&[f64]>,
    slow: Option<&[f64]>,
) -> bool {
    match entry {
        AlternativeEntry::EmaCross { .. } => {
            fast.zip(slow).is_some_and(|(fast, slow)| i > 0 && fast[i] > slow[i] && fast[i - 1] <= slow[i - 1])
        }
        AlternativeEntry::Breakout { lookback, buffer_pct } => {
            i >= lookback
                && candles[i].close
                    > candles[i - lookback..i].iter().map(|bar| bar.high).fold(f64::NEG_INFINITY, f64::max)
                        * (1.0 + buffer_pct)
        }
        AlternativeEntry::EmaSlope { slope_bars, min_slope_pct, .. } => {
            let Some(ema) = slow else { return false };
            i >= slope_bars && candles[i].close > ema[i] && ema[i] / ema[i - slope_bars] - 1.0 >= min_slope_pct
        }
    }
}

/// Causal entry decision shared by the staged replay and paper tick loop.
/// `i` is a completed candle; callers execute on the following candle.
pub fn alternative_entry_signal_at(entry: AlternativeEntry, i: usize, candles: &[Bar]) -> bool {
    let closes: Vec<f64> = candles.iter().map(|bar| bar.close).collect();
    let fast = entry_fast_period(entry).map(|period| ema_series(&closes, period));
    let slow = entry_slow_period(entry).map(|period| ema_series(&closes, period));
    entry_signal(entry, i, candles, fast.as_deref(), slow.as_deref())
}

fn spacing_at_signal(
    construction: GridConstruction,
    i: usize,
    candles: &[Bar],
    construction_atrs: Option<&[f64]>,
    baseline_atrs: Option<&[f64]>,
) -> Option<SpacingSnapshot> {
    let close = candles[i].close;
    let absolute = match construction {
        GridConstruction::Percentage { spacing_pct } => close * spacing_pct,
        GridConstruction::AtrSpaced { multiplier, .. } => {
            construction_atrs?.get(i).copied().unwrap_or(0.0) * multiplier
        }
        GridConstruction::VolatilityAdaptive { base_spacing_pct, min_factor, max_factor, .. } => {
            let atr_pct = construction_atrs?.get(i).copied().unwrap_or(0.0) / close;
            let baseline = baseline_atrs?.get(i).copied().unwrap_or(0.0);
            if baseline <= 0.0 {
                return None;
            }
            close * base_spacing_pct * (atr_pct / baseline).clamp(min_factor, max_factor)
        }
    };
    (absolute.is_finite() && absolute > 0.0).then_some(SpacingSnapshot { absolute })
}

fn activation_active(activation: GridActivation, i: usize, candles: &[Bar], atrs: Option<&[f64]>) -> bool {
    match activation {
        GridActivation::Always => true,
        GridActivation::AtrBand { min_atr_pct, max_atr_pct, .. } => atrs.and_then(|xs| xs.get(i)).is_some_and(|atr| {
            let pct = *atr / candles[i].close;
            pct.is_finite() && (min_atr_pct..=max_atr_pct).contains(&pct)
        }),
        GridActivation::RangeCompression { lookback, max_range_pct, max_atr_pct, confirmations } => {
            if i + 1 < lookback + confirmations {
                return false;
            }
            (0..confirmations).all(|offset| {
                let end = i - offset;
                let start = end + 1 - lookback;
                let range = candles[start..=end].iter().map(|bar| bar.high).fold(f64::NEG_INFINITY, f64::max)
                    - candles[start..=end].iter().map(|bar| bar.low).fold(f64::INFINITY, f64::min);
                let range_pct = range / candles[end].close;
                let atr_pct = atrs.and_then(|xs| xs.get(end)).copied().unwrap_or(f64::INFINITY) / candles[end].close;
                range_pct <= max_range_pct && atr_pct <= max_atr_pct
            })
        }
    }
}

fn exit_profit_threshold(exit: GridExitFamily) -> f64 {
    match exit {
        GridExitFamily::CrossDownFull { min_profit_pct } | GridExitFamily::TimedProfit { min_profit_pct, .. } => {
            min_profit_pct
        }
        GridExitFamily::Ratchet { activation_pct, .. } => activation_pct,
        _ => f64::INFINITY,
    }
}

fn activation_atr_series(candles: &[Bar], activation: GridActivation) -> Option<Vec<f64>> {
    match activation {
        GridActivation::AtrBand { atr_period, .. } => Some(atrs_for(candles, atr_period)),
        GridActivation::RangeCompression { .. } => {
            Some(atrs_for(candles, 14.min(candles.len().saturating_sub(1).max(1))))
        }
        GridActivation::Always => None,
    }
}

fn atrs_for(candles: &[Bar], period: usize) -> Vec<f64> {
    atr_series(candles, period)
}

#[allow(clippy::needless_range_loop)]
fn atr_series(candles: &[Bar], period: usize) -> Vec<f64> {
    let mut values = vec![0.0; candles.len()];
    for i in 1..candles.len() {
        let start = (i + 1).saturating_sub(period).max(1);
        let count = i - start + 1;
        if count < period {
            continue;
        }
        let total: f64 = (start..=i).map(|j| true_range(&candles[j], candles[j - 1].close)).sum();
        values[i] = total / count as f64;
    }
    values
}

#[allow(clippy::needless_range_loop)]
fn rolling_mean_atr_pct(candles: &[Bar], atrs: &[f64], period: usize) -> Vec<f64> {
    let mut out = vec![0.0; candles.len()];
    for i in 0..candles.len() {
        if i + 1 < period {
            continue;
        }
        let start = i + 1 - period;
        let values: Vec<f64> =
            (start..=i).filter_map(|j| (atrs[j] > 0.0).then_some(atrs[j] / candles[j].close)).collect();
        if values.len() == period {
            out[i] = values.iter().sum::<f64>() / period as f64;
        }
    }
    out
}

fn true_range(bar: &Bar, prior_close: f64) -> f64 {
    (bar.high - bar.low).max((bar.high - prior_close).abs()).max((bar.low - prior_close).abs())
}

fn ema_series(values: &[f64], period: usize) -> Vec<f64> {
    let alpha = 2.0 / (period as f64 + 1.0);
    let mut out = Vec::with_capacity(values.len());
    let mut state = values[0];
    for value in values {
        state = alpha * value + (1.0 - alpha) * state;
        out.push(state);
    }
    out
}

fn equity(cash: f64, position: Option<&OpenPosition>, close: f64, leverage: f64) -> f64 {
    position.map_or(cash, |open| cash + open.qty * open.entry_price / leverage + open.qty * (close - open.entry_price))
}

fn mark_drawdown(peak: &mut f64, max_drawdown: &mut f64, current: f64) {
    *peak = peak.max(current);
    if *peak > 0.0 {
        *max_drawdown = (*max_drawdown).max((*peak - current) / *peak * 100.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bars(closes: &[f64]) -> Vec<Bar> {
        closes
            .iter()
            .enumerate()
            .map(|(i, close)| Bar::new(1_700_000_000 + i as i64 * 240, *close, close + 1.0, close - 1.0, *close, 1.0))
            .collect()
    }

    fn base() -> AlternativeGridParams {
        AlternativeGridParams {
            entry: AlternativeEntry::EmaCross { fast_period: 2, slow_period: 4 },
            construction: GridConstruction::Percentage { spacing_pct: 0.01 },
            levels: 3,
            sizing: TrancheSizing::EqualQuantity,
            activation: GridActivation::Always,
            exits: GridExitFamily::CrossDownFull { min_profit_pct: 0.0 },
        }
    }

    #[test]
    fn all_grid_families_validate_with_bounded_parameters() {
        for construction in [
            GridConstruction::Percentage { spacing_pct: 0.01 },
            GridConstruction::AtrSpaced { atr_period: 4, multiplier: 1.0 },
            GridConstruction::VolatilityAdaptive {
                atr_period: 4,
                baseline_period: 8,
                base_spacing_pct: 0.01,
                min_factor: 0.5,
                max_factor: 2.0,
            },
        ] {
            let mut params = base();
            params.construction = construction;
            assert!(params.validate().is_ok());
        }
    }

    #[test]
    fn equal_dollar_tranches_use_different_quantities() {
        let mut position = OpenPosition {
            entry_ts: 0,
            entry_price: 100.0,
            initial_qty: 3.0,
            qty: 3.0,
            entry_fee: 0.0,
            tp_levels: vec![101.0, 102.0, 103.0],
            sl_levels: vec![99.0, 98.0, 97.0],
            next_tp: 0,
            next_sl: 0,
            peak_close: 100.0,
            hold_bars: 0,
            ratchet_stop: None,
        };
        let first = tranche_qty(TrancheSizing::EqualDollar, &position, 0, false);
        let second = tranche_qty(TrancheSizing::EqualDollar, &position, 1, false);
        assert!(first > second);
        position.qty -= first;
        assert!(position.qty > 0.0);
    }

    #[test]
    fn atr_spacing_is_based_only_on_completed_history() {
        let source = bars(&[100.0, 101.0, 100.0, 102.0, 103.0, 104.0, 103.0, 105.0, 106.0, 107.0]);
        let mut changed = source.clone();
        changed[9].high = 1_000.0;
        changed[9].low = 1.0;
        let a_atr = atrs_for(&source, 4);
        let b_atr = atrs_for(&changed, 4);
        let a = spacing_at_signal(
            GridConstruction::AtrSpaced { atr_period: 4, multiplier: 1.0 },
            7,
            &source,
            Some(&a_atr),
            None,
        )
        .unwrap();
        let b = spacing_at_signal(
            GridConstruction::AtrSpaced { atr_period: 4, multiplier: 1.0 },
            7,
            &changed,
            Some(&b_atr),
            None,
        )
        .unwrap();
        assert_eq!(a.absolute.to_bits(), b.absolute.to_bits());
    }

    #[test]
    fn entry_executes_on_following_candle_and_includes_costs() {
        let mut params = base();
        params.construction = GridConstruction::Percentage { spacing_pct: 0.005 };
        let mut source = bars(&[100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0]);
        source[5].open = 77.0;
        source[5].high = 104.0;
        source[5].low = 77.0;
        let result = run_alternative_grid_backtest("BTCUSDT", 4, &source, params, 10_000.0, 0.5, 2.0, 0.00055).unwrap();
        assert!(!result.trades.is_empty());
        assert_eq!(result.trades[0].entry_price, 77.0154);
        assert!(result.trades[0].costs > 0.0);
    }

    #[test]
    fn isolated_leverage_drawdown_math_is_explicit_and_not_spot_sized() {
        // With 95% allocation and 11x isolated leverage, a $100 account has
        // about $1,045 of underlying exposure. An 8% adverse move therefore
        // marks roughly $83.60 against the account, or 83.6% DD.
        // The replay's equity function must add margin back before marking
        // unrealised PnL; otherwise leverage would be applied twice.
        let capital = 100.0;
        let leverage = tr_data::ISOLATED_LEVERAGE as f64;
        let allocation = 0.95;
        let entry = 100.0;
        let qty = capital * allocation * leverage / entry;
        let marked = equity(
            capital - entry * qty / leverage,
            Some(&OpenPosition {
                entry_ts: 0,
                entry_price: entry,
                initial_qty: qty,
                qty,
                entry_fee: 0.0,
                tp_levels: vec![],
                sl_levels: vec![],
                next_tp: 0,
                next_sl: 0,
                peak_close: entry,
                hold_bars: 0,
                ratchet_stop: None,
            }),
            92.0,
            leverage,
        );
        let expected = capital * (1.0 - allocation * leverage * 0.08);
        assert!((marked - expected).abs() < 1e-9, "marked={marked} expected={expected}");
        let dd = (capital - marked) / capital * 100.0;
        assert!((dd - 83.6).abs() < 1e-9, "dd={dd}");
    }

    #[test]
    fn event_stream_reconstructs_trade_results() {
        let mut params = base();
        params.construction = GridConstruction::Percentage { spacing_pct: 0.005 };
        let source = bars(&[100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0]);
        let result = run_alternative_grid_backtest("BTCUSDT", 4, &source, params, 10_000.0, 0.5, 2.0, 0.00055).unwrap();
        let replay = run_alternative_grid_event_stream_range(
            "BTCUSDT",
            4,
            &source,
            params,
            10_000.0,
            0.5,
            2.0,
            0.00055,
            1,
            source.len(),
        )
        .unwrap();
        assert_eq!(result.trades.len(), replay.result.trades.len());
        for (left, right) in result.trades.iter().zip(&replay.result.trades) {
            assert_eq!(left.entry_time, right.entry_time);
            assert_eq!(left.exit_time, right.exit_time);
            assert_eq!(left.entry_price, right.entry_price);
            assert_eq!(left.exit_price, right.exit_price);
            assert_eq!(left.qty, right.qty);
            assert_eq!(left.net_pnl, right.net_pnl);
        }
        let exits: Vec<_> =
            replay.events.iter().filter(|event| !matches!(event.kind, AlternativeGridEventKind::Entry)).collect();
        assert_eq!(exits.len(), result.trades.len());
        for (event, trade) in exits.iter().zip(&result.trades) {
            assert_eq!(event.timestamp.to_string(), trade.exit_time);
            assert_eq!(event.price, trade.exit_price);
            assert_eq!(event.quantity, trade.qty);
            assert_eq!(event.reason.as_deref(), Some(trade.reason.as_str()));
            assert!(event.fee.is_finite() && event.slippage.is_finite());
        }
    }

    #[test]
    fn event_state_is_restart_safe_after_partial_exit() {
        let mut params = base();
        params.levels = 3;
        params.construction = GridConstruction::Percentage { spacing_pct: 0.005 };
        let source = bars(&[100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0]);
        let replay = run_alternative_grid_event_stream_range(
            "BTCUSDT",
            4,
            &source,
            params,
            10_000.0,
            0.5,
            2.0,
            0.00055,
            1,
            source.len(),
        )
        .unwrap();
        let mut restored_qty = 0.0;
        let mut restored_entry = None;
        for event in &replay.events {
            match event.kind {
                AlternativeGridEventKind::Entry => {
                    restored_qty = event.position_qty;
                    restored_entry = event.position_entry_price;
                }
                AlternativeGridEventKind::PartialExit | AlternativeGridEventKind::FullExit => {
                    assert!(event.position_qty <= restored_qty + f64::EPSILON);
                    restored_qty = event.position_qty;
                    if restored_qty > 0.0 {
                        assert_eq!(event.position_entry_price, restored_entry);
                    } else {
                        restored_entry = None;
                    }
                }
            }
        }
        assert_eq!(restored_qty, 0.0);
        assert!(restored_entry.is_none());
        assert!(replay.events.windows(2).all(|pair| pair[0].timestamp <= pair[1].timestamp));
    }

    #[test]
    fn replay_rejects_missing_completed_four_minute_bar() {
        let params = base();
        let mut source = bars(&[100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0]);
        source[6].ts += 240;
        let error = run_alternative_grid_event_stream_range(
            "BTCUSDT",
            4,
            &source,
            params,
            10_000.0,
            0.5,
            2.0,
            0.00055,
            1,
            source.len(),
        )
        .expect_err("gapped campaign history must fail closed");
        assert!(error.contains("missing") || error.contains("4-minute") || error.contains("chronological"));
    }

    #[test]
    fn activation_gate_can_block_entries() {
        let mut params = base();
        params.activation = GridActivation::RangeCompression {
            lookback: 8,
            max_range_pct: 0.001,
            max_atr_pct: 0.001,
            confirmations: 2,
        };
        let result = run_alternative_grid_backtest(
            "BTCUSDT",
            4,
            &bars(&[100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 105.0, 104.0, 103.0, 102.0]),
            params,
            10_000.0,
            0.5,
            2.0,
            0.00055,
        )
        .unwrap();
        assert!(result.trades.is_empty());
    }

    #[test]
    fn malformed_parameters_fail_closed() {
        let mut params = base();
        params.levels = 0;
        assert!(params.validate().is_err());
        params.levels = 3;
        params.construction = GridConstruction::VolatilityAdaptive {
            atr_period: 4,
            baseline_period: 8,
            base_spacing_pct: 0.01,
            min_factor: 2.0,
            max_factor: 1.0,
        };
        assert!(params.validate().is_err());
    }

    #[test]
    fn bounded_candidate_set_covers_all_families() {
        let candidates = bounded_alternative_grid_candidates();
        assert_eq!(candidates.len(), 4 * 4 * 2 * 2 * 2 * 4);
        assert!(candidates.iter().all(|candidate| candidate.validate().is_ok()));
        assert!(
            candidates.iter().any(|candidate| matches!(candidate.construction, GridConstruction::AtrSpaced { .. }))
        );
        assert!(candidates.iter().any(|candidate| matches!(candidate.sizing, TrancheSizing::EqualDollar)));
        assert!(
            candidates.iter().any(|candidate| matches!(candidate.activation, GridActivation::RangeCompression { .. }))
        );
        assert!(candidates.iter().any(|candidate| matches!(candidate.exits, GridExitFamily::AtrTrailing { .. })));
    }
}
