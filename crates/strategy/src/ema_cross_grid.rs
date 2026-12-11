//! Causal EMA-cross entry with equal-size grid exits.
//!
//! A signal is observed only after a completed 4-minute candle.  The fill is
//! queued for the following candle's open.  While long, upward crossings of
//! successive take-profit grid levels close one equal slice.  A bearish EMA
//! cross closes the remaining profitable position as a take profit.  Downward
//! crossings of stop-grid levels close equal slices, beginning with the first
//! stop slice; the final stop slice closes the campaign.

use crate::exits::{PaperOrderEngine, exit_fill_accounting, long_stop_fill_price, long_trigger_fill_price};
use crate::model::{BacktestResult, StrategyParams, Trade};
use tr_core::Bar;

pub const EMA_GRID_FAST_BOUNDS: (usize, usize) = (2, 32);
pub const EMA_GRID_SLOW_BOUNDS: (usize, usize) = (3, 128);
pub const EMA_GRID_LEVEL_BOUNDS: (usize, usize) = (1, 12);
pub const EMA_GRID_STEP_BOUNDS: (f64, f64) = (0.0005, 0.10);
pub const EMA_GRID_CROSS_DOWN_TP_BOUNDS: (f64, f64) = (0.0, 0.10);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EmaCrossGridParams {
    pub fast_period: usize,
    pub slow_period: usize,
    pub grid_levels: usize,
    pub take_profit_step_pct: f64,
    pub stop_loss_step_pct: f64,
    pub cross_down_take_profit_pct: f64,
}

impl Default for EmaCrossGridParams {
    fn default() -> Self {
        Self {
            fast_period: 8,
            slow_period: 34,
            grid_levels: 4,
            take_profit_step_pct: 0.006,
            stop_loss_step_pct: 0.006,
            cross_down_take_profit_pct: 0.0,
        }
    }
}

impl EmaCrossGridParams {
    pub fn validate(self) -> Result<Self, String> {
        if !(EMA_GRID_FAST_BOUNDS.0..=EMA_GRID_FAST_BOUNDS.1).contains(&self.fast_period) {
            return Err(format!("fast_period outside {:?}", EMA_GRID_FAST_BOUNDS));
        }
        if !(EMA_GRID_SLOW_BOUNDS.0..=EMA_GRID_SLOW_BOUNDS.1).contains(&self.slow_period)
            || self.slow_period <= self.fast_period
        {
            return Err(format!("slow_period must be greater than fast_period and inside {:?}", EMA_GRID_SLOW_BOUNDS));
        }
        if !(EMA_GRID_LEVEL_BOUNDS.0..=EMA_GRID_LEVEL_BOUNDS.1).contains(&self.grid_levels) {
            return Err(format!("grid_levels outside {:?}", EMA_GRID_LEVEL_BOUNDS));
        }
        for (name, value) in
            [("take_profit_step_pct", self.take_profit_step_pct), ("stop_loss_step_pct", self.stop_loss_step_pct)]
        {
            if !value.is_finite() || !(EMA_GRID_STEP_BOUNDS.0..=EMA_GRID_STEP_BOUNDS.1).contains(&value) {
                return Err(format!("{name} outside {:?}", EMA_GRID_STEP_BOUNDS));
            }
        }
        if !self.cross_down_take_profit_pct.is_finite()
            || !(EMA_GRID_CROSS_DOWN_TP_BOUNDS.0..=EMA_GRID_CROSS_DOWN_TP_BOUNDS.1)
                .contains(&self.cross_down_take_profit_pct)
        {
            return Err(format!("cross_down_take_profit_pct outside {:?}", EMA_GRID_CROSS_DOWN_TP_BOUNDS));
        }
        Ok(self)
    }

    pub fn take_profit_levels(self, entry: f64) -> Vec<f64> {
        (1..=self.grid_levels).map(|level| entry * (1.0 + self.take_profit_step_pct * level as f64)).collect()
    }

    pub fn stop_loss_levels(self, entry: f64) -> Vec<f64> {
        (1..=self.grid_levels).map(|level| entry * (1.0 - self.stop_loss_step_pct * level as f64)).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PendingAction {
    Entry { signal_ts: i64 },
    GridPartial { count: usize, stop: bool },
    Full { reason: &'static str },
}

#[derive(Debug, Clone)]
struct OpenGridPosition {
    entry_ts: i64,
    entry_price: f64,
    initial_qty: f64,
    qty: f64,
    entry_fee: f64,
    tp_levels: Vec<f64>,
    sl_levels: Vec<f64>,
    next_tp: usize,
    next_sl: usize,
}

/// Runs the bounded EMA-cross grid strategy on completed 4-minute candles.
///
/// All fills, including grid reductions and EMA-cross exits, occur at the
/// next candle open.  `candles` must be sorted, duplicate-free, and closed by
/// the caller; the function intentionally does not inspect any candle after a
/// signal candle when making that signal's decision.
#[allow(clippy::too_many_arguments)]
pub fn run_ema_cross_grid_backtest(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    grid: EmaCrossGridParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
) -> Result<BacktestResult, String> {
    let grid = grid.validate()?;
    if interval != 4 || candles.len() < grid.slow_period + 2 {
        return Err("EMA grid replay requires at least slow_period + 2 completed 4-minute candles".into());
    }
    if !capital.is_finite() || capital <= 0.0 || !allocation.is_finite() || !(0.0..=1.0).contains(&allocation) {
        return Err("capital and allocation must be finite and bounded".into());
    }
    if candles.windows(2).any(|pair| pair[1].ts <= pair[0].ts) {
        return Err("candles must be strictly chronological".into());
    }

    let closes: Vec<f64> = candles.iter().map(|bar| bar.close).collect();
    if closes.iter().any(|close| !close.is_finite() || *close <= 0.0) {
        return Err("candles contain an invalid close".into());
    }
    let fast = ema_series(&closes, grid.fast_period);
    let slow = ema_series(&closes, grid.slow_period);
    let slip = slippage_bps.max(0.0) / 10_000.0;
    let fee_rate = if commission > 0.0 { commission } else { tr_data::TAKER_FEE_RATE };
    let leverage = tr_data::ISOLATED_LEVERAGE as f64;
    let mut cash = capital;
    let mut position: Option<OpenGridPosition> = None;
    let mut pending: Option<PendingAction> = None;
    let mut engine = PaperOrderEngine::default();
    let mut trades = Vec::new();
    let mut peak_equity = capital;
    let mut max_drawdown = 0.0_f64;

    for i in 0..candles.len() {
        if let Some(action) = pending.take() {
            execute_pending(
                action,
                candles[i].open,
                candles[i].ts,
                symbol,
                grid,
                allocation,
                slip,
                fee_rate,
                leverage,
                &mut cash,
                &mut position,
                &mut engine,
                &mut trades,
            );
        }

        mark_drawdown(&mut peak_equity, &mut max_drawdown, equity(cash, position.as_ref(), candles[i].close, leverage));

        if let Some(open) = position.as_mut() {
            let stop_hits = open.sl_levels[open.next_sl..].iter().take_while(|level| candles[i].low <= **level).count();
            let cross_down = i > 0 && fast[i] < slow[i] && fast[i - 1] >= slow[i - 1];
            let cross_down_tp =
                cross_down && candles[i].close / open.entry_price - 1.0 >= grid.cross_down_take_profit_pct;
            let tp_hits = open.tp_levels[open.next_tp..].iter().take_while(|level| candles[i].high >= **level).count();

            // Ambiguous OHLC bars resolve the adverse stop side first. A
            // pending action is not overwritten until its next-open fill.
            if pending.is_none() && stop_hits > 0 {
                open.next_sl += stop_hits;
                pending = Some(if open.next_sl >= grid.grid_levels {
                    PendingAction::Full { reason: "STOP_LOSS" }
                } else {
                    PendingAction::GridPartial { count: stop_hits, stop: true }
                });
            } else if pending.is_none() && cross_down_tp {
                pending = Some(PendingAction::Full { reason: "TAKE_PROFIT" });
            } else if pending.is_none() && cross_down {
                // A bearish EMA cross below the profitable threshold starts
                // the SL ladder with exactly one equal tranche.
                open.next_sl = open.next_sl.max(1);
                pending = if open.next_sl >= grid.grid_levels {
                    Some(PendingAction::Full { reason: "STOP_LOSS" })
                } else {
                    Some(PendingAction::GridPartial { count: 1, stop: true })
                };
            } else if pending.is_none() && tp_hits > 0 {
                open.next_tp += tp_hits;
                pending = Some(if open.next_tp >= grid.grid_levels {
                    PendingAction::Full { reason: "TAKE_PROFIT" }
                } else {
                    PendingAction::GridPartial { count: tp_hits, stop: false }
                });
            }
        } else if pending.is_none() && i > 0 && fast[i] > slow[i] && fast[i - 1] <= slow[i - 1] && i + 1 < candles.len()
        {
            pending = Some(PendingAction::Entry { signal_ts: candles[i].ts });
        }
    }

    if let Some(open) = position.take() {
        let last = candles.last().expect("validated non-empty candles");
        close_position(
            open,
            last.close,
            last.ts,
            "END_OF_DATA",
            slip,
            fee_rate,
            leverage,
            &mut cash,
            &mut engine,
            &mut trades,
        );
    }
    let ending_equity = cash;
    let wins = trades.iter().filter(|trade: &&Trade| trade.net_pnl > 0.0).count();
    let trade_count = trades.len();
    let gross_profit: f64 = trades.iter().filter(|trade| trade.net_pnl > 0.0).map(|trade| trade.net_pnl).sum();
    let gross_loss: f64 = trades.iter().filter(|trade| trade.net_pnl < 0.0).map(|trade| -trade.net_pnl).sum();
    let strategy_params = StrategyParams {
        entry_ema_fast: grid.fast_period,
        entry_ema_slow: grid.slow_period,
        take_profit_pct: grid.take_profit_step_pct * grid.grid_levels as f64,
        stop_loss_pct: grid.stop_loss_step_pct * grid.grid_levels as f64,
        ..Default::default()
    };
    Ok(BacktestResult {
        symbol: symbol.to_string(),
        interval,
        params: strategy_params,
        trades,
        total_return_pct: (ending_equity / capital - 1.0) * 100.0,
        win_rate: if wins == 0 { 0.0 } else { wins as f64 / trade_count.max(1) as f64 * 100.0 },
        profit_factor: if gross_loss > 0.0 { gross_profit / gross_loss } else { 0.0 },
        max_drawdown,
        total_trades: trade_count,
        sharpe: 0.0,
        ending_equity,
        funding_pnl: 0.0,
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_pending(
    action: PendingAction,
    open_price: f64,
    ts: i64,
    symbol: &str,
    grid: EmaCrossGridParams,
    allocation: f64,
    slip: f64,
    fee_rate: f64,
    leverage: f64,
    cash: &mut f64,
    position: &mut Option<OpenGridPosition>,
    engine: &mut PaperOrderEngine,
    trades: &mut Vec<Trade>,
) {
    match action {
        PendingAction::Entry { signal_ts: _ } => {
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
            let stop_levels = grid.stop_loss_levels(fill);
            let tp_levels = grid.take_profit_levels(fill);
            engine.place_long_grid(symbol, qty, stop_levels[0], tp_levels[0], ts);
            *position = Some(OpenGridPosition {
                entry_ts: ts,
                entry_price: fill,
                initial_qty: qty,
                qty,
                entry_fee,
                tp_levels,
                sl_levels: stop_levels,
                next_tp: 0,
                next_sl: 0,
            });
        }
        PendingAction::GridPartial { count, stop } => {
            if let Some(open) = position.as_mut() {
                let slice = open.initial_qty / grid.grid_levels as f64;
                let qty = (slice * count as f64).min(open.qty);
                if qty > 0.0 {
                    // Grid triggers are observed on a completed candle but
                    // execute at the next open. Use that open, with adverse
                    // sell impact, rather than the historical trigger.
                    let exit_price = open_price * (1.0 - slip);
                    engine.fill_grid_partial(qty, exit_price, ts);
                    record_partial(
                        open,
                        qty,
                        exit_price,
                        ts,
                        if stop { "STOP_LOSS" } else { "TAKE_PROFIT" },
                        fee_rate,
                        leverage,
                        cash,
                        trades,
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
                if reason == "STOP_LOSS" {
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
                record_partial(&mut open, qty, exit_price, ts, reason, fee_rate, leverage, cash, trades);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn record_partial(
    open: &mut OpenGridPosition,
    qty: f64,
    exit_price: f64,
    ts: i64,
    reason: &str,
    fee_rate: f64,
    leverage: f64,
    cash: &mut f64,
    trades: &mut Vec<Trade>,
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
}

#[allow(clippy::too_many_arguments)]
fn close_position(
    mut open: OpenGridPosition,
    exit_price: f64,
    ts: i64,
    reason: &str,
    slip: f64,
    fee_rate: f64,
    leverage: f64,
    cash: &mut f64,
    engine: &mut PaperOrderEngine,
    trades: &mut Vec<Trade>,
) {
    let price = exit_price * (1.0 - slip);
    engine.end_of_data(open.qty, price, ts);
    let qty = open.qty;
    record_partial(&mut open, qty, price, ts, reason, fee_rate, leverage, cash, trades);
}

fn ema_series(values: &[f64], period: usize) -> Vec<f64> {
    let alpha = 2.0 / (period as f64 + 1.0);
    let mut result = Vec::with_capacity(values.len());
    let mut state = values[0];
    for value in values {
        state = alpha * value + (1.0 - alpha) * state;
        result.push(state);
    }
    result
}

fn equity(cash: f64, position: Option<&OpenGridPosition>, close: f64, leverage: f64) -> f64 {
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
    use super::{EmaCrossGridParams, run_ema_cross_grid_backtest};
    use tr_core::Bar;

    fn bars(closes: &[f64], opens: Option<&[f64]>, highs: Option<&[f64]>, lows: Option<&[f64]>) -> Vec<Bar> {
        closes
            .iter()
            .enumerate()
            .map(|(i, close)| {
                let open = opens.map_or(*close, |values| values[i]);
                let high = highs.map_or(open.max(*close), |values| values[i]);
                let low = lows.map_or(open.min(*close), |values| values[i]);
                Bar::new(1_700_000_000 + i as i64 * 240, open, high, low, *close, 1.0)
            })
            .collect()
    }

    fn params() -> EmaCrossGridParams {
        EmaCrossGridParams {
            fast_period: 2,
            slow_period: 4,
            grid_levels: 3,
            take_profit_step_pct: 0.01,
            stop_loss_step_pct: 0.01,
            cross_down_take_profit_pct: 0.0,
        }
    }

    #[test]
    fn ema_cross_entry_executes_on_next_candle_open() {
        let closes = [100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 105.0, 106.0];
        let opens = [100.0, 99.0, 98.0, 99.0, 103.0, 50.0, 105.0, 106.0];
        let result = run_ema_cross_grid_backtest(
            "BTCUSDT",
            4,
            &bars(&closes, Some(&opens), None, None),
            params(),
            10_000.0,
            0.5,
            0.0,
            0.0,
        )
        .unwrap();
        assert!(!result.trades.is_empty());
        assert_eq!(result.trades[0].entry_price, 50.0);
        assert_eq!(result.trades[0].entry_time, (1_700_000_000 + 5 * 240).to_string());
    }

    #[test]
    fn upward_grid_closes_equal_partial_quantities() {
        let closes = [100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 107.0, 108.0, 109.0];
        let highs = [100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 107.0, 108.0, 109.0];
        let result = run_ema_cross_grid_backtest(
            "BTCUSDT",
            4,
            &bars(&closes, None, Some(&highs), None),
            params(),
            10_000.0,
            0.5,
            0.0,
            0.0,
        )
        .unwrap();
        assert!(result.trades.len() >= 2);
        let first_qty = result.trades[0].qty;
        assert!(result.trades.iter().all(|trade| (trade.qty - first_qty).abs() < 1e-8));
    }

    #[test]
    fn bearish_ema_cross_closes_remaining_profitable_position_as_tp() {
        let closes = [100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 110.0, 105.0, 104.0, 103.0];
        let mut grid = params();
        grid.take_profit_step_pct = 0.10;
        let result =
            run_ema_cross_grid_backtest("BTCUSDT", 4, &bars(&closes, None, None, None), grid, 10_000.0, 0.5, 0.0, 0.0)
                .unwrap();
        let exit = result.trades.iter().find(|trade| trade.reason == "TAKE_PROFIT").expect("cross-down TP fill");
        assert_eq!(exit.exit_time, (1_700_000_000 + 9 * 240).to_string());
    }

    #[test]
    fn first_stop_grid_cross_closes_one_equal_slice() {
        let closes = [100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 105.0, 104.0, 103.0];
        let lows = [100.0, 99.0, 98.0, 99.0, 100.0, 101.0, 102.0, 98.0, 103.0];
        let result = run_ema_cross_grid_backtest(
            "BTCUSDT",
            4,
            &bars(&closes, None, None, Some(&lows)),
            params(),
            10_000.0,
            0.5,
            0.0,
            0.0,
        )
        .unwrap();
        assert!(result.trades.iter().any(|trade| trade.reason == "STOP_LOSS"));
        assert!(
            result.trades.first().is_some_and(|trade| trade.qty < result.trades.iter().map(|x| x.qty).sum::<f64>())
        );
    }

    #[test]
    fn losing_ema_cross_down_starts_the_first_sl_grid_slice() {
        let closes = [100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 103.0, 100.0, 99.0];
        let mut grid = params();
        grid.take_profit_step_pct = 0.10;
        grid.stop_loss_step_pct = 0.10;
        let result =
            run_ema_cross_grid_backtest("BTCUSDT", 4, &bars(&closes, None, None, None), grid, 10_000.0, 0.5, 0.0, 0.0)
                .unwrap();
        let first_sl = result.trades.iter().find(|trade| trade.reason == "STOP_LOSS").expect("cross-down SL slice");
        assert!((first_sl.qty - result.trades[0].qty).abs() < 1e-8);
        assert_eq!(first_sl.exit_time, (1_700_000_000 + 8 * 240).to_string());
    }

    #[test]
    fn future_candle_mutation_cannot_change_an_already_queued_entry() {
        let closes = [100.0, 99.0, 98.0, 99.0, 103.0, 104.0, 106.0, 107.0, 108.0, 109.0];
        let source = bars(&closes, None, None, None);
        let mut mutated = source.clone();
        for bar in mutated.iter_mut().skip(6) {
            bar.open = 10_000.0;
            bar.high = 10_100.0;
            bar.low = 9_900.0;
            bar.close = 10_050.0;
        }
        let original = run_ema_cross_grid_backtest("BTCUSDT", 4, &source, params(), 10_000.0, 0.5, 0.0, 0.0).unwrap();
        let changed = run_ema_cross_grid_backtest("BTCUSDT", 4, &mutated, params(), 10_000.0, 0.5, 0.0, 0.0).unwrap();
        assert_eq!(original.trades[0].entry_time, changed.trades[0].entry_time);
        assert_eq!(original.trades[0].entry_price.to_bits(), changed.trades[0].entry_price.to_bits());
    }
}
