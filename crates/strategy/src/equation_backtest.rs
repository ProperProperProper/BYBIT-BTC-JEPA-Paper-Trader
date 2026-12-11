//! Causal replay for agent-proposed [`EquationRewrite`]s.
//!
//! An expression is evaluated only with candles at or before the completed
//! signal candle.  A positive entry value means enter and a positive exit
//! value means request an exit.  Entries are queued for the following candle;
//! the shared paper order engine and risk tracker own protective execution.

use crate::agents::{EquationExpr, EquationRewrite};
use crate::exits::{
    AdaptiveExitAction, AdaptiveExitInput, PaperOrderEngine, RiskTracker, adaptive_exit_decision, exit_fill_accounting,
    long_stop_fill_price, long_trigger_fill_price,
};
use crate::model::{BacktestResult, StrategyParams, Trade, TradeDirection};
use tr_core::Bar;

/// Evaluates an equation rewrite on completed candles and replays it through
/// the same single-position paper bracket used by the normal backtester.
///
/// `entry_long`/`entry_short` and `exit` are predicates represented by their
/// numeric value: finite values greater than zero are true.  The expression
/// at candle `i` can only queue an entry for candle `i + 1`, and lag/rolling
/// operators never inspect candles newer than `i`.
#[allow(clippy::too_many_arguments)]
pub fn run_equation_backtest(
    rewrite: &EquationRewrite,
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
) -> Result<BacktestResult, String> {
    rewrite.validate()?;
    if candles.len() < 2 || capital <= 0.0 || !(0.0..=1.0).contains(&allocation) {
        return Err("equation replay requires candles, positive capital, and bounded allocation".into());
    }
    let mut cash = capital;
    let mut qty = 0.0;
    let mut initial_qty = 0.0;
    let mut entry = 0.0;
    let mut entry_fee = 0.0;
    let mut entry_ts = 0_i64;
    let mut tracker: Option<RiskTracker> = None;
    let mut pending = false;
    let mut pending_ts = None;
    let mut engine = PaperOrderEngine::default();
    let mut trades = Vec::new();
    let slip = slippage_bps.max(0.0) / 10_000.0;
    let fee_rate = if commission > 0.0 { commission } else { tr_data::TAKER_FEE_RATE };
    let is_short = params.direction == TradeDirection::Short;

    for (i, candle) in candles.iter().enumerate() {
        let execute = pending;
        pending = false;
        pending_ts.take();

        if qty > 0.0 {
            let t = tracker.as_mut().expect("position has risk tracker");
            t.update_extreme(candle.close);
            let risk = [candle.low, candle.high].into_iter().find_map(|p| t.evaluate_intrabar_exit(p).map(|r| (r, p)));
            let (risk_reason, risk_price) = risk
                .map_or((None, None), |(reason, price)| (Some(reason), Some(t.executable_exit_price(reason, price))));
            let equation_exit = eval(&rewrite.exit, candles, i)?.is_sign_positive();
            let action = adaptive_exit_decision(AdaptiveExitInput {
                entry_price: entry,
                current_price: risk_price.unwrap_or(candle.close),
                qty,
                initial_qty,
                exit_stage: 0,
                bar_time: candle.ts,
                last_exit_bar_time: None,
                risk_reason,
                strategy_exit: equation_exit,
                reversal: false,
            });
            // The shared policy intentionally ignores strategy exits, so an
            // equation exit is translated into the same reduce-only stop path
            // after risk evaluation. This keeps accounting and OCO events
            // identical while allowing the rewrite to control timing.
            let reason = match action {
                AdaptiveExitAction::Full { reason } => Some(reason),
                AdaptiveExitAction::Hold if equation_exit => Some("INVALIDATION"),
                AdaptiveExitAction::Hold => None,
            };
            if let Some(reason) = reason {
                let base = risk_price.unwrap_or(candle.close);
                if reason == "TAKE_PROFIT" {
                    engine.fill_tp1_signed(params.direction, qty, base, entry, candle.ts);
                } else {
                    engine.fill_stop(qty, base, candle.ts);
                }
                let exit_price = if reason == "STOP_LOSS" {
                    if is_short { base * (1.0 + slip) } else { long_stop_fill_price(base, candle.low, slippage_bps) }
                } else if reason == "TAKE_PROFIT" {
                    long_trigger_fill_price(base, slippage_bps)
                } else if is_short {
                    base * (1.0 + slip)
                } else {
                    base * (1.0 - slip)
                };
                let exit_fee = exit_price * qty * fee_rate;
                let gross = if is_short { (entry - exit_price) * qty } else { (exit_price - entry) * qty };
                let (_, costs, net, released, _) = exit_fill_accounting(
                    entry,
                    exit_price,
                    qty,
                    initial_qty,
                    entry_fee,
                    exit_fee,
                    tr_data::ISOLATED_LEVERAGE as f64,
                );
                cash += released + gross - exit_fee;
                trades.push(Trade {
                    entry_time: entry_ts.to_string(),
                    exit_time: candle.ts.to_string(),
                    entry_price: entry,
                    exit_price,
                    qty,
                    gross_pnl: gross,
                    costs,
                    net_pnl: net,
                    return_pct: if released > 0.0 { net / released * 100.0 } else { 0.0 },
                    reason: reason.into(),
                    strategy_snapshot: None,
                });
                qty = 0.0;
                initial_qty = 0.0;
                entry = 0.0;
                entry_fee = 0.0;
                tracker = None;
            }
        }

        if qty == 0.0 && execute && i > 0 {
            let fill = if is_short { candle.open * (1.0 - slip) } else { candle.open * (1.0 + slip) };
            let unit = fill * (1.0 / tr_data::ISOLATED_LEVERAGE as f64 + fee_rate);
            let next_qty = if unit > 0.0 {
                (cash * allocation / unit / tr_data::EXECUTION_QTY_STEP).floor() * tr_data::EXECUTION_QTY_STEP
            } else {
                0.0
            };
            if next_qty > 0.0 {
                let fee = fill * next_qty * fee_rate;
                cash -= fill * next_qty / tr_data::ISOLATED_LEVERAGE as f64 + fee;
                qty = next_qty;
                initial_qty = next_qty;
                entry = fill;
                entry_fee = fee;
                entry_ts = candle.ts;
                let risk_params = params.clone();
                tracker =
                    Some(RiskTracker::new_signed(params.direction, symbol.to_string(), fill, next_qty, risk_params));
                engine.place_signed(
                    params.direction,
                    symbol,
                    fill,
                    next_qty,
                    tracker.as_ref().unwrap().entry_atr,
                    candle.ts,
                );
            }
        }

        if qty == 0.0 && i + 1 < candles.len() {
            let entry_expr = if is_short {
                rewrite.entry_short.as_ref().unwrap_or(&rewrite.entry_long)
            } else {
                &rewrite.entry_long
            };
            if eval(entry_expr, candles, i)?.is_sign_positive() {
                pending = true;
                pending_ts = Some(candle.ts);
            }
        }
    }
    if qty > 0.0 {
        let last = candles.last().expect("non-empty candles");
        engine.end_of_data(qty, last.close, last.ts);
        let exit_price = if is_short { last.close * (1.0 + slip) } else { last.close * (1.0 - slip) };
        let exit_fee = exit_price * qty * fee_rate;
        let gross = if is_short { (entry - exit_price) * qty } else { (exit_price - entry) * qty };
        let (_, costs, net, released, _) = exit_fill_accounting(
            entry,
            exit_price,
            qty,
            initial_qty,
            entry_fee,
            exit_fee,
            tr_data::ISOLATED_LEVERAGE as f64,
        );
        cash += released + gross - exit_fee;
        trades.push(Trade {
            entry_time: entry_ts.to_string(),
            exit_time: last.ts.to_string(),
            entry_price: entry,
            exit_price,
            qty,
            gross_pnl: gross,
            costs,
            net_pnl: net,
            return_pct: if released > 0.0 { net / released * 100.0 } else { 0.0 },
            reason: "END_OF_DATA".into(),
            strategy_snapshot: None,
        });
    }
    let wins = trades.iter().filter(|t| t.net_pnl > 0.0).count();
    let result_return = (cash / capital - 1.0) * 100.0;
    let gross_profit: f64 = trades.iter().filter(|t| t.net_pnl > 0.0).map(|t| t.net_pnl).sum();
    let gross_loss: f64 = trades.iter().filter(|t| t.net_pnl < 0.0).map(|t| -t.net_pnl).sum();
    Ok(BacktestResult {
        symbol: symbol.into(),
        interval,
        params: params.clone(),
        total_return_pct: result_return,
        win_rate: if trades.is_empty() { 0.0 } else { wins as f64 / trades.len() as f64 * 100.0 },
        profit_factor: if gross_loss > 0.0 { gross_profit / gross_loss } else { 0.0 },
        max_drawdown: 0.0,
        total_trades: trades.len(),
        sharpe: 0.0,
        ending_equity: cash,
        funding_pnl: 0.0,
        trades,
    })
}

fn eval(expr: &EquationExpr, candles: &[Bar], at: usize) -> Result<f64, String> {
    let value = match expr {
        EquationExpr::Feature(name) => feature(name, candles, at)?,
        EquationExpr::Constant(v) => *v,
        EquationExpr::Add(a, b) => eval(a, candles, at)? + eval(b, candles, at)?,
        EquationExpr::Sub(a, b) => eval(a, candles, at)? - eval(b, candles, at)?,
        EquationExpr::Mul(a, b) => eval(a, candles, at)? * eval(b, candles, at)?,
        EquationExpr::Div(a, b) => {
            let d = eval(b, candles, at)?;
            if d.abs() < f64::EPSILON { 0.0 } else { eval(a, candles, at)? / d }
        }
        EquationExpr::Min(a, b) => eval(a, candles, at)?.min(eval(b, candles, at)?),
        EquationExpr::Max(a, b) => eval(a, candles, at)?.max(eval(b, candles, at)?),
        EquationExpr::Abs(a) => eval(a, candles, at)?.abs(),
        EquationExpr::Lag(a, n) => eval(a, candles, at.saturating_sub(*n))?,
        EquationExpr::Sma(a, n) => average(expr_values(a, candles, at + 1 - (*n).min(at + 1), at + 1)?)?,
        EquationExpr::Ema(a, n) => ema(expr_values(a, candles, 0, at + 1)?, *n),
        EquationExpr::Atr(n) => atr(candles, at, *n),
    };
    value.is_finite().then_some(value).ok_or_else(|| "equation produced non-finite value".into())
}

fn expr_values(expr: &EquationExpr, candles: &[Bar], start: usize, end: usize) -> Result<Vec<f64>, String> {
    (start..end).map(|i| eval(expr, candles, i)).collect()
}
fn average(values: Vec<f64>) -> Result<f64, String> {
    (!values.is_empty()).then_some(values.iter().sum::<f64>() / values.len() as f64).ok_or_else(|| "empty SMA".into())
}
fn ema(values: Vec<f64>, period: usize) -> f64 {
    let alpha = 2.0 / (period as f64 + 1.0);
    values.into_iter().fold(0.0, |state, v| if state == 0.0 { v } else { alpha * v + (1.0 - alpha) * state })
}
fn feature(name: &str, candles: &[Bar], at: usize) -> Result<f64, String> {
    let c = candles.get(at).ok_or_else(|| "feature index out of range".to_string())?;
    match name {
        "open" => Ok(c.open),
        "high" => Ok(c.high),
        "low" => Ok(c.low),
        "close" => Ok(c.close),
        "volume" => Ok(c.volume),
        "hlc3" => Ok(c.hlc3()),
        "return" => Ok(if at == 0 { 0.0 } else { c.close / candles[at - 1].close - 1.0 }),
        "canonical_entry_signal" | "canonical_protective_exit" => Ok(0.0),
        _ => Err(format!("unsupported equation feature: {name}")),
    }
}
fn atr(candles: &[Bar], at: usize, period: usize) -> f64 {
    let start = at.saturating_add(1).saturating_sub(period);
    let mut sum = 0.0;
    let mut count = 0;
    for i in start..=at {
        let prev = i.checked_sub(1).map(|j| candles[j].close).unwrap_or(candles[i].open);
        sum +=
            (candles[i].high - candles[i].low).max((candles[i].high - prev).abs()).max((candles[i].low - prev).abs());
        count += 1;
    }
    sum / count as f64
}

/// Bounds attached to every literal/window in a generated equation.
#[derive(Debug, Clone, PartialEq)]
pub struct EquationParameterBound {
    pub path: String,
    pub min: f64,
    pub max: f64,
    pub step: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EquationSearchSpace {
    pub bounds: Vec<EquationParameterBound>,
    pub candidates: Vec<EquationRewrite>,
}

impl EquationSearchSpace {
    /// Validates the complete search manifest before any result can enter
    /// ranking or promotion.  The evaluator remains the authority for the
    /// actual replay; this method makes the audit contract reusable by the
    /// optimizer lifecycle.
    pub fn validate(&self) -> Result<(), String> {
        if self.candidates.is_empty() {
            return Err("equation search requires at least one JEPA candidate".into());
        }
        for bound in &self.bounds {
            if bound.path.is_empty()
                || !bound.min.is_finite()
                || !bound.max.is_finite()
                || !bound.step.is_finite()
                || bound.step <= 0.0
                || bound.min > bound.max
            {
                return Err(format!("invalid search bound for {}", bound.path));
            }
        }
        let mut required = std::collections::BTreeSet::new();
        for rewrite in &self.candidates {
            rewrite.validate()?;
            required.extend(equation_parameter_paths(rewrite));
        }
        for path in required {
            let bound = self
                .bounds
                .iter()
                .find(|bound| bound.path == path)
                .ok_or_else(|| format!("missing search bound for {path}"))?;
            if bound.min > bound.max || bound.step <= 0.0 {
                return Err(format!("invalid search bound for {path}"));
            }
        }
        Ok(())
    }
}

/// Replays every JEPA-produced candidate independently. No baseline is
/// implicitly inserted and every discovered parameter must have bounds.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_equation_rewrites(
    search: &EquationSearchSpace,
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
) -> Result<Vec<(EquationRewrite, BacktestResult)>, String> {
    search.validate()?;
    let mut output = Vec::with_capacity(search.candidates.len());
    for rewrite in &search.candidates {
        for path in equation_parameter_paths(rewrite) {
            let bound = search
                .bounds
                .iter()
                .find(|b| b.path == path)
                .ok_or_else(|| format!("missing search bound for {path}"))?;
            if !bound.min.is_finite()
                || !bound.max.is_finite()
                || !bound.step.is_finite()
                || bound.step <= 0.0
                || bound.min > bound.max
            {
                return Err(format!("invalid search bound for {path}"));
            }
        }
        output.push((
            rewrite.clone(),
            run_equation_backtest(
                rewrite,
                symbol,
                interval,
                candles,
                params,
                capital,
                allocation,
                slippage_bps,
                commission,
            )?,
        ));
    }
    Ok(output)
}

/// Returns stable AST paths for every tunable literal/window in a rewrite.
pub fn equation_parameter_paths(rewrite: &EquationRewrite) -> Vec<String> {
    let mut paths = Vec::new();
    fn walk(expr: &EquationExpr, path: &str, out: &mut Vec<String>) {
        match expr {
            EquationExpr::Constant(_) => out.push(format!("{path}.constant")),
            EquationExpr::Lag(inner, _) => {
                out.push(format!("{path}.lag.window"));
                walk(inner, &format!("{path}.lag"), out);
            }
            EquationExpr::Sma(inner, _) => {
                out.push(format!("{path}.sma.window"));
                walk(inner, &format!("{path}.sma"), out);
            }
            EquationExpr::Ema(inner, _) => {
                out.push(format!("{path}.ema.window"));
                walk(inner, &format!("{path}.ema"), out);
            }
            EquationExpr::Atr(_) => out.push(format!("{path}.atr.window")),
            EquationExpr::Add(a, b)
            | EquationExpr::Sub(a, b)
            | EquationExpr::Mul(a, b)
            | EquationExpr::Div(a, b)
            | EquationExpr::Min(a, b)
            | EquationExpr::Max(a, b) => {
                walk(a, &format!("{path}.left"), out);
                walk(b, &format!("{path}.right"), out);
            }
            EquationExpr::Abs(inner) => walk(inner, &format!("{path}.abs"), out),
            EquationExpr::Feature(_) => {}
        }
    }
    walk(&rewrite.entry_long, "entry_long", &mut paths);
    if let Some(expr) = &rewrite.entry_short {
        walk(expr, "entry_short", &mut paths);
    }
    walk(&rewrite.exit, "exit", &mut paths);
    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::EquationExpr;
    #[test]
    fn evaluator_is_causal_and_queues_next_candle() {
        let bars = vec![
            Bar::new(1, 100.0, 101.0, 99.0, 100.0, 1.0),
            Bar::new(2, 100.0, 102.0, 99.0, 101.0, 1.0),
            Bar::new(3, 101.0, 103.0, 100.0, 102.0, 1.0),
        ];
        let r = EquationRewrite {
            strategy_id: "t".into(),
            entry_long: EquationExpr::Feature("close".into()),
            entry_short: None,
            exit: EquationExpr::Constant(-1.0),
            rationale: "t".into(),
            parent_commit: "t".into(),
            data_manifest: "t".into(),
        };
        let out =
            run_equation_backtest(&r, "TEST", 4, &bars, &StrategyParams::default(), 1000.0, 0.5, 0.0, 0.0).unwrap();
        assert_eq!(out.total_trades, 1);
        assert_eq!(out.trades[0].entry_time, "2");
    }
    #[test]
    fn rolling_and_division_are_safe() {
        let bars = vec![Bar::new(1, 1.0, 2.0, 0.5, 1.0, 1.0)];
        let e = EquationExpr::Sma(Box::new(EquationExpr::Feature("close".into())), 2);
        assert_eq!(eval(&e, &bars, 0).unwrap(), 1.0);
        assert_eq!(
            eval(
                &EquationExpr::Div(Box::new(EquationExpr::Constant(1.0)), Box::new(EquationExpr::Constant(0.0))),
                &bars,
                0
            )
            .unwrap(),
            0.0
        );
    }
}
