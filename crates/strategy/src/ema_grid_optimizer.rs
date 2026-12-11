//! Isolated five-day EMA-cross/grid research optimizer.
//!
//! This module is deliberately separate from the production bot.  It is a
//! deterministic research harness for the requested setup:
//!
//! * long entry on a completed-candle EMA cross up;
//! * equal-size profit-taking across an upper grid;
//! * EMA cross down closes the remaining position when the configured profit
//!   threshold is met, otherwise it closes one equal tranche as the adverse
//!   cross-down action;
//! * a hard stop closes the remaining position;
//! * every fill is next-candle/marketable and includes fees and slippage.
//!
//! Selection uses only walk-forward validation candles.  The final 600 bars of
//! the exact trailing five-day window are evaluated for reporting, but cannot
//! influence candidate selection.

use crate::backtest::stitch_walk_forward_results;
use crate::exits::PaperOrderEngine;
use crate::model::{BacktestResult, StrategyParams, Trade};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tr_core::Bar;

pub const FIVE_DAY_4M_CANDLE_COUNT: usize = 5 * 24 * 15;
pub const FOUR_MINUTES_SECONDS: i64 = 4 * 60;
pub const FINAL_OOS_CANDLE_COUNT: usize = 600;
pub const DEFAULT_RESEARCH_CAPITAL: f64 = 1_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct EmaGridParams {
    pub ema_fast: usize,
    pub ema_slow: usize,
    pub grid_count: usize,
    pub grid_spacing_pct: f64,
    pub allocation: f64,
    pub stop_loss_pct: f64,
    pub cross_down_take_profit_pct: f64,
}

impl EmaGridParams {
    pub fn validate(&self) -> Result<(), String> {
        if self.ema_fast < 2 || self.ema_slow <= self.ema_fast {
            return Err("EMA slow period must be greater than EMA fast period >= 2".into());
        }
        if !(1..=64).contains(&self.grid_count) {
            return Err("grid count must be between 1 and 64".into());
        }
        if !self.grid_spacing_pct.is_finite() || self.grid_spacing_pct <= 0.0 {
            return Err("grid spacing must be finite and positive".into());
        }
        if !self.stop_loss_pct.is_finite() || self.stop_loss_pct <= 0.0 {
            return Err("stop loss must be finite and positive".into());
        }
        if !self.cross_down_take_profit_pct.is_finite() || self.cross_down_take_profit_pct < 0.0 {
            return Err("cross-down take-profit threshold must be finite and non-negative".into());
        }
        if !self.allocation.is_finite() || !(0.0..=1.0).contains(&self.allocation) || self.allocation == 0.0 {
            return Err("allocation must be in the open interval (0, 1]".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmaGridParameterGrid {
    pub ema_fast: Vec<usize>,
    pub ema_slow: Vec<usize>,
    pub grid_count: Vec<usize>,
    pub grid_spacing_pct: Vec<f64>,
    pub allocation: Vec<f64>,
    pub stop_loss_pct: Vec<f64>,
    pub cross_down_take_profit_pct: Vec<f64>,
}

impl EmaGridParameterGrid {
    /// A bounded research grid. Callers may provide a smaller deterministic
    /// grid for a quick run or a larger one for the full five-day search.
    pub fn default_five_day() -> Self {
        Self {
            ema_fast: vec![2, 4, 8, 13],
            ema_slow: vec![13, 21, 34, 55, 89],
            grid_count: vec![2, 3, 4, 6, 8],
            grid_spacing_pct: vec![0.002, 0.004, 0.006, 0.010],
            allocation: vec![0.25, 0.50, 0.75, 0.95],
            stop_loss_pct: vec![0.004, 0.008, 0.012, 0.020],
            cross_down_take_profit_pct: vec![0.0, 0.002, 0.004, 0.008],
        }
    }

    pub fn candidates(&self) -> Result<Vec<EmaGridParams>, String> {
        let fields = [
            self.ema_fast.len(),
            self.ema_slow.len(),
            self.grid_count.len(),
            self.grid_spacing_pct.len(),
            self.allocation.len(),
            self.stop_loss_pct.len(),
            self.cross_down_take_profit_pct.len(),
        ];
        if fields.contains(&0) {
            return Err("EMA/grid search dimensions cannot be empty".into());
        }

        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for &ema_fast in &self.ema_fast {
            for &ema_slow in &self.ema_slow {
                for &grid_count in &self.grid_count {
                    for &grid_spacing_pct in &self.grid_spacing_pct {
                        for &allocation in &self.allocation {
                            for &stop_loss_pct in &self.stop_loss_pct {
                                for &cross_down_take_profit_pct in &self.cross_down_take_profit_pct {
                                    let candidate = EmaGridParams {
                                        ema_fast,
                                        ema_slow,
                                        grid_count,
                                        grid_spacing_pct,
                                        allocation,
                                        stop_loss_pct,
                                        cross_down_take_profit_pct,
                                    };
                                    if candidate.validate().is_err() {
                                        continue;
                                    }
                                    let key = format!(
                                        "{ema_fast}:{ema_slow}:{grid_count}:{grid_spacing_pct:.12}:{allocation:.12}:{stop_loss_pct:.12}:{cross_down_take_profit_pct:.12}"
                                    );
                                    if seen.insert(key) {
                                        out.push(candidate);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if out.is_empty() {
            return Err("EMA/grid search produced no valid candidates".into());
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkForwardFold {
    pub validation_start: usize,
    pub validation_end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FiveDayWalkForwardPlan {
    pub validation_folds: Vec<WalkForwardFold>,
    pub final_oos_start: usize,
    pub final_oos_end: usize,
}

impl FiveDayWalkForwardPlan {
    pub fn exact_five_days() -> Self {
        let final_oos_start = FIVE_DAY_4M_CANDLE_COUNT - FINAL_OOS_CANDLE_COUNT;
        Self {
            // Each fold has a strictly earlier expanding history available for
            // EMA state; only the stated validation range contributes score.
            validation_folds: vec![
                WalkForwardFold { validation_start: 600, validation_end: 900 },
                WalkForwardFold { validation_start: 900, validation_end: 1_200 },
            ],
            final_oos_start,
            final_oos_end: FIVE_DAY_4M_CANDLE_COUNT,
        }
    }

    fn validate(&self, candle_count: usize) -> Result<(), String> {
        if candle_count != FIVE_DAY_4M_CANDLE_COUNT {
            return Err(format!(
                "EMA/grid research requires exactly {FIVE_DAY_4M_CANDLE_COUNT} trailing 4m candles, got {candle_count}"
            ));
        }
        if self.validation_folds.is_empty()
            || self.final_oos_start != candle_count - FINAL_OOS_CANDLE_COUNT
            || self.final_oos_end != candle_count
        {
            return Err("walk-forward plan must reserve the final 600 candles as OOS".into());
        }
        let mut previous_end = 0;
        for fold in &self.validation_folds {
            if fold.validation_start < 1
                || fold.validation_start >= fold.validation_end
                || fold.validation_end > self.final_oos_start
                || fold.validation_start < previous_end
            {
                return Err("validation folds must be ordered, causal, and before final OOS".into());
            }
            previous_end = fold.validation_end;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct EmaGridCandidateEvaluation {
    pub candidate: EmaGridParams,
    pub validation: BacktestResult,
    pub final_oos: BacktestResult,
    pub selected_by_validation: bool,
}

#[derive(Debug, Clone)]
pub struct EmaGridOptimizationResult {
    pub candidates_evaluated: usize,
    pub selected: EmaGridCandidateEvaluation,
    pub evaluations: Vec<EmaGridCandidateEvaluation>,
}

/// Returns exactly the latest five days of completed 4-minute candles. Input
/// must already be the completed 4m view used by the backtester; no padding,
/// resampling, or older warm-up bars are silently included.
pub fn exact_trailing_five_day_4m(candles: &[Bar]) -> Result<Vec<Bar>, String> {
    if candles.len() < FIVE_DAY_4M_CANDLE_COUNT {
        return Err(format!("need at least {FIVE_DAY_4M_CANDLE_COUNT} completed 4m candles, got {}", candles.len()));
    }
    if candles.windows(2).any(|pair| pair[1].ts - pair[0].ts != FOUR_MINUTES_SECONDS || !valid_completed_bar(&pair[0]))
        || candles.last().is_some_and(|bar| !valid_completed_bar(bar))
    {
        return Err("completed 4m candles must be finite, sorted, and gap-free".into());
    }
    Ok(candles[candles.len() - FIVE_DAY_4M_CANDLE_COUNT..].to_vec())
}

fn valid_completed_bar(bar: &Bar) -> bool {
    bar.open.is_finite()
        && bar.high.is_finite()
        && bar.low.is_finite()
        && bar.close.is_finite()
        && bar.volume.is_finite()
        && bar.open > 0.0
        && bar.high > 0.0
        && bar.low > 0.0
        && bar.close > 0.0
        && bar.volume >= 0.0
        && bar.high >= bar.low
        && bar.high >= bar.open
        && bar.high >= bar.close
        && bar.low <= bar.open
        && bar.low <= bar.close
}

/// Uses the existing canonical 1m resolver, which removes the newest forming
/// bucket, then selects only the exact five-day 4m scoring window.
pub fn exact_trailing_five_day_4m_from_1m(bars_1m: &[Bar]) -> Result<Vec<Bar>, String> {
    if bars_1m.len() < tr_data::REQUIRED_ONE_MINUTE_BARS {
        return Err(format!(
            "staged research requires exactly the available 9,200-bar 1m contract (at least {} complete bars), got {}",
            tr_data::REQUIRED_ONE_MINUTE_BARS,
            bars_1m.len()
        ));
    }
    // The production contract is the exact trailing 9,200 completed 1m bars:
    // 2,000 warm-up bars plus 7,200 bars covering five scored days.  Do not
    // let a larger cache silently change the campaign origin.
    let canonical_1m = &bars_1m[bars_1m.len() - tr_data::REQUIRED_ONE_MINUTE_BARS..];
    let completed_4m = crate::optimizer::resolve_interval_bars(canonical_1m, None, 4);
    exact_trailing_five_day_4m(&completed_4m)
}

/// Evaluates every supplied candidate. Selection is based only on expanding
/// walk-forward validation folds; final OOS is reported for every candidate
/// but never used to choose the winner.
pub fn optimize_ema_grid(
    candles: &[Bar],
    grid: &EmaGridParameterGrid,
    capital: f64,
) -> Result<EmaGridOptimizationResult, String> {
    let five_days = exact_trailing_five_day_4m(candles)?;
    optimize_ema_grid_on_exact_window(&five_days, grid, capital, &FiveDayWalkForwardPlan::exact_five_days())
}

pub fn optimize_ema_grid_on_exact_window(
    candles: &[Bar],
    grid: &EmaGridParameterGrid,
    capital: f64,
    plan: &FiveDayWalkForwardPlan,
) -> Result<EmaGridOptimizationResult, String> {
    plan.validate(candles.len())?;
    if capital <= 0.0 {
        return Err("research capital must be positive".into());
    }
    let candidates = grid.candidates()?;
    let mut evaluations = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let folds = plan
            .validation_folds
            .iter()
            .map(|fold| run_ema_grid_backtest(candles, &candidate, capital, fold.validation_start, fold.validation_end))
            .collect::<Result<Vec<_>, _>>()?;
        let validation = stitch_walk_forward_results("BTCUSDT", 4, &StrategyParams::default(), capital, &folds);
        let final_oos = run_ema_grid_backtest(candles, &candidate, capital, plan.final_oos_start, plan.final_oos_end)?;
        evaluations.push(EmaGridCandidateEvaluation {
            candidate,
            validation,
            final_oos,
            selected_by_validation: false,
        });
    }
    let selected_index = evaluations
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| {
            a.validation
                .total_return_pct
                .total_cmp(&b.validation.total_return_pct)
                .then_with(|| a.validation.profit_factor.total_cmp(&b.validation.profit_factor))
                .then_with(|| b.validation.max_drawdown.total_cmp(&a.validation.max_drawdown))
        })
        .map(|(index, _)| index)
        .ok_or_else(|| "no EMA/grid candidates were evaluated".to_string())?;
    evaluations[selected_index].selected_by_validation = true;
    Ok(EmaGridOptimizationResult {
        candidates_evaluated: evaluations.len(),
        selected: evaluations[selected_index].clone(),
        evaluations,
    })
}

/// Causal replay for one candidate. `score_start..score_end` is the only
/// scored interval; indicator state may read earlier candles, never later.
pub fn run_ema_grid_backtest(
    candles: &[Bar],
    params: &EmaGridParams,
    capital: f64,
    score_start: usize,
    score_end: usize,
) -> Result<BacktestResult, String> {
    params.validate()?;
    if score_start < 1 || score_start >= score_end || score_end > candles.len() {
        return Err("invalid causal score range".into());
    }
    let mut cash = capital;
    let mut qty = 0.0;
    let mut initial_qty = 0.0;
    let mut entry_price = 0.0;
    let mut entry_fee_total = 0.0;
    let mut entry_ts = 0_i64;
    let mut next_grid = 1_usize;
    let mut cross_down_handled = false;
    let mut pending_entry = false;
    let mut paper_orders = PaperOrderEngine::default();
    let mut trades = Vec::new();
    let slip = tr_data::BACKTEST_SLIPPAGE_BPS / 10_000.0;
    let fee_rate = tr_data::TAKER_FEE_RATE;
    let closes: Vec<f64> = candles.iter().map(|candle| candle.close).collect();
    let fast_ema = ema_series(&closes, params.ema_fast);
    let slow_ema = ema_series(&closes, params.ema_slow);

    for (i, candle) in candles.iter().copied().enumerate().take(score_end) {
        let execute_pending = std::mem::take(&mut pending_entry);
        if execute_pending && i >= score_start && qty == 0.0 {
            let fill = candle.open * (1.0 + slip);
            let unit_margin = fill * (1.0 / tr_data::ISOLATED_LEVERAGE as f64 + fee_rate);
            let candidate_qty = (cash * params.allocation / unit_margin / tr_data::EXECUTION_QTY_STEP).floor()
                * tr_data::EXECUTION_QTY_STEP;
            if candidate_qty > 0.0 {
                let entry_fee = fill * candidate_qty * fee_rate;
                cash -= fill * candidate_qty / tr_data::ISOLATED_LEVERAGE as f64 + entry_fee;
                qty = candidate_qty;
                initial_qty = candidate_qty;
                entry_price = fill;
                entry_fee_total = entry_fee;
                entry_ts = candle.ts;
                next_grid = 1;
                cross_down_handled = false;
                paper_orders.place_long("BTCUSDT", fill, candidate_qty, fill * params.stop_loss_pct / 1.5, candle.ts);
            }
        }

        if qty > 0.0 {
            let stop = entry_price * (1.0 - params.stop_loss_pct);
            if candle.low <= stop {
                let requested_qty = qty;
                close_tranche(
                    &mut cash,
                    &mut trades,
                    &mut qty,
                    initial_qty,
                    entry_price,
                    entry_fee_total,
                    entry_ts,
                    candle.ts,
                    stop * (1.0 - slip),
                    requested_qty,
                    "STOP_LOSS",
                    fee_rate,
                );
                paper_orders.fill_stop(initial_qty, stop * (1.0 - slip), candle.ts);
            } else {
                while qty > 0.0 && next_grid <= params.grid_count {
                    let target = entry_price * (1.0 + params.grid_spacing_pct * next_grid as f64);
                    if candle.high < target {
                        break;
                    }
                    let tranche = (initial_qty / params.grid_count as f64 / tr_data::EXECUTION_QTY_STEP).floor()
                        * tr_data::EXECUTION_QTY_STEP;
                    let tranche = tranche.min(qty).max(if qty < tr_data::EXECUTION_QTY_STEP { qty } else { 0.0 });
                    if tranche <= 0.0 {
                        break;
                    }
                    close_tranche(
                        &mut cash,
                        &mut trades,
                        &mut qty,
                        initial_qty,
                        entry_price,
                        entry_fee_total,
                        entry_ts,
                        candle.ts,
                        target * (1.0 - slip),
                        tranche,
                        "GRID_TP",
                        fee_rate,
                    );
                    next_grid += 1;
                }

                let cross_down = ema_cross_down(&fast_ema, &slow_ema, i);
                if qty > 0.0 && cross_down && !cross_down_handled {
                    cross_down_handled = true;
                    let profit_pct = candle.close / entry_price - 1.0;
                    if profit_pct >= params.cross_down_take_profit_pct {
                        let requested_qty = qty;
                        close_tranche(
                            &mut cash,
                            &mut trades,
                            &mut qty,
                            initial_qty,
                            entry_price,
                            entry_fee_total,
                            entry_ts,
                            candle.ts,
                            candle.close * (1.0 - slip),
                            requested_qty,
                            "EMA_CROSS_DOWN_TP",
                            fee_rate,
                        );
                    } else {
                        let tranche = (initial_qty / params.grid_count as f64 / tr_data::EXECUTION_QTY_STEP).floor()
                            * tr_data::EXECUTION_QTY_STEP;
                        let tranche = tranche.min(qty);
                        if tranche > 0.0 {
                            close_tranche(
                                &mut cash,
                                &mut trades,
                                &mut qty,
                                initial_qty,
                                entry_price,
                                entry_fee_total,
                                entry_ts,
                                candle.ts,
                                candle.close * (1.0 - slip),
                                tranche,
                                "EMA_CROSS_DOWN_SL",
                                fee_rate,
                            );
                        }
                    }
                }
            }
        }

        if qty == 0.0 && i + 1 < score_end && i >= score_start && ema_cross_up(&fast_ema, &slow_ema, i) {
            // This signal is observable only after candle i closes. It can fill
            // on i+1, and never on the signal candle itself.
            pending_entry = true;
        }
    }

    if qty > 0.0 {
        let candle = candles[score_end - 1];
        let requested_qty = qty;
        close_tranche(
            &mut cash,
            &mut trades,
            &mut qty,
            initial_qty,
            entry_price,
            entry_fee_total,
            entry_ts,
            candle.ts,
            candle.close * (1.0 - slip),
            requested_qty,
            "END_OF_DATA",
            fee_rate,
        );
        paper_orders.end_of_data(initial_qty, candle.close, candle.ts);
    }

    let wins = trades.iter().filter(|trade: &&Trade| trade.net_pnl > 0.0).count();
    let gross_profit: f64 = trades.iter().filter(|trade| trade.net_pnl > 0.0).map(|trade| trade.net_pnl).sum();
    let gross_loss: f64 = trades.iter().filter(|trade| trade.net_pnl < 0.0).map(|trade| -trade.net_pnl).sum();
    let ending_equity = cash;
    Ok(BacktestResult {
        symbol: "BTCUSDT".into(),
        interval: 4,
        params: StrategyParams::default(),
        total_return_pct: (ending_equity / capital - 1.0) * 100.0,
        win_rate: if trades.is_empty() { 0.0 } else { wins as f64 / trades.len() as f64 * 100.0 },
        profit_factor: if gross_loss > 0.0 { gross_profit / gross_loss } else { 0.0 },
        max_drawdown: 0.0,
        total_trades: trades.len(),
        sharpe: 0.0,
        ending_equity,
        funding_pnl: 0.0,
        trades,
    })
}

fn ema_series(values: &[f64], period: usize) -> Vec<f64> {
    let alpha = 2.0 / (period as f64 + 1.0);
    let mut output = Vec::with_capacity(values.len());
    let mut value = values[0];
    for &current in values {
        value = alpha * current + (1.0 - alpha) * value;
        output.push(value);
    }
    output
}

fn ema_cross_up(fast: &[f64], slow: &[f64], i: usize) -> bool {
    i > 0 && fast[i - 1] <= slow[i - 1] && fast[i] > slow[i]
}

fn ema_cross_down(fast: &[f64], slow: &[f64], i: usize) -> bool {
    i > 0 && fast[i - 1] >= slow[i - 1] && fast[i] < slow[i]
}

#[allow(clippy::too_many_arguments)]
fn close_tranche(
    cash: &mut f64,
    trades: &mut Vec<Trade>,
    qty: &mut f64,
    initial_qty: f64,
    entry_price: f64,
    entry_fee_total: f64,
    entry_ts: i64,
    exit_ts: i64,
    exit_price: f64,
    requested_qty: f64,
    reason: &str,
    fee_rate: f64,
) {
    let actual_qty = requested_qty.min(*qty);
    if actual_qty <= 0.0 {
        return;
    }
    let entry_fee = if initial_qty > 0.0 { entry_fee_total * actual_qty / initial_qty } else { 0.0 };
    let exit_fee = exit_price * actual_qty * fee_rate;
    let gross = (exit_price - entry_price) * actual_qty;
    let costs = entry_fee + exit_fee;
    let net = gross - costs;
    let released = entry_price * actual_qty / tr_data::ISOLATED_LEVERAGE as f64;
    *cash += released + gross - exit_fee;
    *qty -= actual_qty;
    trades.push(Trade {
        entry_time: entry_ts.to_string(),
        exit_time: exit_ts.to_string(),
        entry_price,
        exit_price,
        qty: actual_qty,
        gross_pnl: gross,
        costs,
        net_pnl: net,
        return_pct: if released > 0.0 { net / released * 100.0 } else { 0.0 },
        reason: reason.into(),
        strategy_snapshot: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bars(n: usize) -> Vec<Bar> {
        (0..n)
            .map(|i| {
                let close = 100.0 + (i as f64 * 0.03) + ((i / 30) % 2) as f64 * 2.0;
                Bar::new(1_700_000_000 + i as i64 * FOUR_MINUTES_SECONDS, close, close + 0.2, close - 0.2, close, 1.0)
            })
            .collect()
    }

    #[test]
    fn exact_window_is_1800_completed_bars_and_rejects_gaps() {
        let source = bars(FIVE_DAY_4M_CANDLE_COUNT + 12);
        let window = exact_trailing_five_day_4m(&source).unwrap();
        assert_eq!(window.len(), FIVE_DAY_4M_CANDLE_COUNT);
        assert_eq!(window[0].ts, source[12].ts);

        let mut broken = source;
        broken[100].ts += 4;
        assert!(exact_trailing_five_day_4m(&broken).is_err());
    }

    #[test]
    fn every_candidate_is_evaluated_and_selection_ignores_final_oos() {
        let grid = EmaGridParameterGrid {
            ema_fast: vec![2, 3],
            ema_slow: vec![5, 8],
            grid_count: vec![2],
            grid_spacing_pct: vec![0.002],
            allocation: vec![0.5],
            stop_loss_pct: vec![0.01],
            cross_down_take_profit_pct: vec![0.0, 0.002],
        };
        let result = optimize_ema_grid(&bars(FIVE_DAY_4M_CANDLE_COUNT), &grid, 1_000.0).unwrap();
        assert_eq!(result.candidates_evaluated, grid.candidates().unwrap().len());
        assert_eq!(result.evaluations.len(), result.candidates_evaluated);
        assert_eq!(result.evaluations.iter().filter(|e| e.selected_by_validation).count(), 1);
        assert!(result.selected.selected_by_validation);
    }

    #[test]
    fn replay_does_not_read_future_candles() {
        let mut original = bars(FIVE_DAY_4M_CANDLE_COUNT);
        let mut mutated = original.clone();
        let params = EmaGridParams {
            ema_fast: 2,
            ema_slow: 8,
            grid_count: 2,
            grid_spacing_pct: 0.004,
            allocation: 0.5,
            stop_loss_pct: 0.01,
            cross_down_take_profit_pct: 0.0,
        };
        let end = 900;
        for candle in mutated.iter_mut().skip(end) {
            candle.open = 1_000_000.0;
            candle.high = 1_000_100.0;
            candle.low = 999_900.0;
            candle.close = 1_000_050.0;
        }
        let a = run_ema_grid_backtest(&original, &params, 1_000.0, 600, end).unwrap();
        let b = run_ema_grid_backtest(&mutated, &params, 1_000.0, 600, end).unwrap();
        assert_eq!(a.total_return_pct.to_bits(), b.total_return_pct.to_bits());
        assert_eq!(a.trades.len(), b.trades.len());
        original.truncate(end);
        let c = run_ema_grid_backtest(&original, &params, 1_000.0, 600, end).unwrap();
        assert_eq!(a.ending_equity.to_bits(), c.ending_equity.to_bits());
    }

    #[test]
    fn entry_is_next_candle_after_cross_signal() {
        let source = bars(FIVE_DAY_4M_CANDLE_COUNT);
        let params = EmaGridParams {
            ema_fast: 2,
            ema_slow: 8,
            grid_count: 2,
            grid_spacing_pct: 0.004,
            allocation: 0.5,
            stop_loss_pct: 0.01,
            cross_down_take_profit_pct: 0.0,
        };
        let result = run_ema_grid_backtest(&source, &params, 1_000.0, 600, 900).unwrap();
        let closes: Vec<f64> = source.iter().map(|bar| bar.close).collect();
        let fast = ema_series(&closes, params.ema_fast);
        let slow = ema_series(&closes, params.ema_slow);
        for trade in result.trades {
            let entry = source.iter().position(|bar| bar.ts == trade.entry_time.parse::<i64>().unwrap()).unwrap();
            assert!(entry > 0);
            assert!(!ema_cross_up(&fast, &slow, entry));
        }
    }
}
