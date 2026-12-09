use crate::exits::{
    AdaptiveExitAction, AdaptiveExitInput, PaperOrderEngine, RiskTracker, adaptive_exit_decision, exit_fill_accounting,
    rounded_partial_qty,
};
use crate::grid::evaluate_signals;
use crate::model::{BacktestResult, StrategyMarker, StrategyParams, Trade};
use chrono::DateTime;
use serde::Deserialize;
use tr_core::Bar;

fn persisted_funding_events(start_ts: i64, end_ts: i64) -> Vec<tr_data::FundingEvent> {
    tr_data::BarCache::open(tr_data::runtime_dir().join("bars.sqlite3"))
        .ok()
        .and_then(|cache| cache.load_funding_events(start_ts, end_ts).ok())
        .unwrap_or_default()
}

/// A persisted Bybit BBO snapshot used only by historical backtests.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HistoricalBboSnapshot {
    pub ts: i64,
    pub bid: f64,
    pub ask: f64,
}

#[derive(Debug, Deserialize)]
struct RawBboSnapshot {
    bid: f64,
    ask: f64,
    #[serde(default)]
    ts: Option<i64>,
}

/// Parses persisted `BarCache::load_market_events("bbo", ...)` rows.
/// Events are sorted and deduplicated by timestamp; malformed, crossed, or
/// non-positive snapshots are discarded rather than influencing a replay.
pub fn parse_causal_bbo_snapshots(events: &[(i64, String)]) -> Vec<HistoricalBboSnapshot> {
    let mut parsed: Vec<_> = events
        .iter()
        .filter_map(|(event_ts, payload)| {
            let raw = serde_json::from_str::<RawBboSnapshot>(payload).ok()?;
            // Bybit websocket payloads carry milliseconds while BarCache rows
            // are keyed in seconds. Normalize both representations before the
            // causal lookup.
            let ts = raw.ts.unwrap_or(*event_ts);
            let ts = if ts > 100_000_000_000 { ts / 1_000 } else { ts };
            (ts > 0 && raw.bid.is_finite() && raw.ask.is_finite() && raw.bid > 0.0 && raw.ask >= raw.bid)
                .then_some(HistoricalBboSnapshot { ts, bid: raw.bid, ask: raw.ask })
        })
        .collect();
    parsed.sort_by_key(|snapshot| snapshot.ts);
    parsed.dedup_by_key(|snapshot| snapshot.ts);
    parsed
}

fn causal_bbo_fill(
    snapshots: &[HistoricalBboSnapshot],
    ts: i64,
    is_buy: bool,
    fallback: f64,
    fallback_slip: f64,
) -> f64 {
    let bbo =
        snapshots.partition_point(|snapshot| snapshot.ts <= ts).checked_sub(1).and_then(|index| snapshots.get(index));
    match bbo {
        Some(snapshot) if is_buy => snapshot.ask,
        Some(snapshot) => snapshot.bid,
        None if is_buy => fallback * (1.0 + fallback_slip),
        None => fallback * (1.0 - fallback_slip),
    }
}

fn dynamic_entry_params(
    params: &crate::model::StrategyParams,
    completed: &[Bar],
    entry_price: f64,
    target_cap_pct: Option<f64>,
    stop_cap_pct: Option<f64>,
) -> crate::model::StrategyParams {
    let mut adjusted = params.clone();
    if let Some((stop, target)) = crate::grid::atr_exit_distances(entry_price, completed) {
        adjusted.stop_loss_pct = stop;
        adjusted.take_profit_pct = target.max(crate::grid::minimum_profitable_tp_pct());
        adjusted.trailing_activation_pct = adjusted.take_profit_pct;
        adjusted.trailing_stop_pct = stop;
    } else {
        adjusted.take_profit_pct =
            target_cap_pct.unwrap_or(adjusted.take_profit_pct).max(crate::grid::minimum_profitable_tp_pct());
        adjusted.stop_loss_pct = stop_cap_pct.unwrap_or(adjusted.stop_loss_pct);
    }
    adjusted
}

fn parse_trade_timestamp(value: &str) -> i64 {
    value
        .parse::<i64>()
        .ok()
        .or_else(|| DateTime::parse_from_rfc3339(value).ok().map(|timestamp| timestamp.timestamp()))
        .unwrap_or(0)
}

/// Empty masks remain compatible with low-level callers; supplied masks fail
/// closed when they do not cover the signal candle.
fn mask_allows(mask: &[bool], candle_index: usize) -> bool {
    mask.is_empty() || mask.get(candle_index).copied().unwrap_or(false)
}

/// Converts simulated trades into visual chart markers for entry and exit points.
pub fn trades_to_markers(trades: &[Trade]) -> Vec<StrategyMarker> {
    let mut markers = Vec::new();
    for t in trades {
        let entry_ts = parse_trade_timestamp(&t.entry_time);
        let exit_ts = parse_trade_timestamp(&t.exit_time);
        if entry_ts > 0 {
            markers.push(StrategyMarker {
                ts: entry_ts,
                price: t.entry_price,
                is_buy: true,
                label: format!("LONG ENTRY @ ${:.2}", t.entry_price),
                pnl_pct: None,
            });
        }
        if exit_ts > 0 {
            let partial = t.reason.contains("PARTIAL");
            markers.push(StrategyMarker {
                ts: exit_ts,
                price: t.exit_price,
                is_buy: false,
                label: format!(
                    "{} {} @ ${:.2}",
                    if partial { "LONG PARTIAL EXIT" } else { "LONG EXIT" },
                    t.reason,
                    t.exit_price
                ),
                pnl_pct: Some(t.return_pct),
            });
        }
    }
    markers.sort_by_key(|m| m.ts);
    markers
}

/// Replays completed candles through the long-only grid-cross strategy with
/// causal risk exits, using the shared `PaperOrderEngine`. Every candle is
/// allowed to enter; see [`run_backtest_range`] for masked/windowed replay.
#[allow(clippy::too_many_arguments)]
pub fn run_backtest(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
) -> BacktestResult {
    let entry_mask = vec![true; candles.len()];
    run_backtest_range(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        &entry_mask,
        None,
        None,
    )
}

/// Long-only replay with a precomputed causal entry mask. An empty mask allows
/// every entry; a supplied mask fails closed when it does not cover the signal
/// candle. Execution and scoring are restricted to `[oos_start_ts, oos_end_ts)`.
#[allow(clippy::too_many_arguments)]
pub fn run_backtest_range(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    entry_mask: &[bool],
    oos_start_ts: Option<i64>,
    oos_end_ts: Option<i64>,
) -> BacktestResult {
    let signals = evaluate_signals(candles, params);
    let mut cash = capital;
    let mut position_qty = 0.0;
    let mut initial_qty = 0.0;
    let mut entry_price = 0.0;
    let mut entry_fee_total = 0.0;
    let mut position_params = params.clone();
    let target_cap_pct = params.take_profit_pct;
    let stop_cap_pct = params.stop_loss_pct;
    let mut exit_stage = 0_u8;
    let mut last_exit_bar_time = None;
    let mut entry_time = String::new();
    let mut entry_grid = None;
    let mut exit_grid = None;
    let mut risk_tracker: Option<RiskTracker> = None;
    let mut paper_orders = PaperOrderEngine::default();
    let mut trades = Vec::new();
    let slip = slippage_bps / 10000.0;
    let mut peak_equity = capital;
    let mut max_drawdown: f64 = 0.0;
    let first_ts = oos_start_ts.unwrap_or_else(|| candles.first().map(|bar| bar.ts).unwrap_or(0));
    let last_ts = oos_end_ts.unwrap_or_else(|| candles.last().map(|bar| bar.ts).unwrap_or(first_ts));
    let funding_events = persisted_funding_events(first_ts, last_ts);
    let bbo_events = if !cfg!(test) {
        tr_data::BarCache::open(tr_data::runtime_dir().join("bars.sqlite3"))
            .ok()
            .and_then(|cache| cache.load_market_events("bbo", first_ts, last_ts).ok())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let bbo_snapshots = parse_causal_bbo_snapshots(&bbo_events);
    let mut funding_index = 0usize;
    let mut funding_pnl = 0.0;
    // Signals are known only after their candle closes.  Queue them for the
    // next candle so the simulator matches paper execution on the next live
    // quote/open instead of filling on the signal candle's close.
    let mut pending_exit_signal = false;
    let mut pending_entry = false;
    for (candle_index, candle) in candles.iter().enumerate() {
        let sig = signals.iter().find(|signal| signal.bar_time == candle.ts);
        if let Some(cutoff) = oos_start_ts
            && candle.ts < cutoff
        {
            continue;
        }
        if let Some(end_ts) = oos_end_ts
            && candle.ts >= end_ts
        {
            break;
        }
        let execution_open = candle.open;
        let execute_exit_signal = std::mem::take(&mut pending_exit_signal);
        let execute_entry = std::mem::take(&mut pending_entry);
        // Bybit funding is settled at the persisted event timestamp. Apply it
        // once, before this candle's execution, using the same mark proxy and
        // sign convention as paper: positive funding is paid by longs.
        while funding_index < funding_events.len() && funding_events[funding_index].ts <= candle.ts {
            if position_qty > 0.0 {
                let event = funding_events[funding_index];
                let signed = crate::model::funding_cashflow(candle.close * position_qty, event.rate);
                cash += signed;
                funding_pnl += signed;
            }
            funding_index += 1;
        }
        // 1. If currently in position, evaluate exits on this candle
        let mut exit_occurred = false;
        if position_qty > 0.0 {
            if let Some(tracker) = risk_tracker.as_mut() {
                tracker.exit_stage = exit_stage;
            }
            if let Some(tracker) = risk_tracker.as_mut() {
                tracker.peak_price = tracker.peak_price.max(candle.close);
            }
            if exit_stage >= 1
                && let Some(tracker) = risk_tracker.as_ref()
            {
                paper_orders.amend_trailing(candle.close, tracker.entry_atr, candle.ts);
            }
            exit_grid = Some(crate::grid::target_grid(
                entry_price,
                entry_price * (1.0 + position_params.take_profit_pct),
                position_params.grid_intervals,
            ));
            let mut risk_reason = None;
            let mut hard_exit_price = None;

            // Check the adverse side first when a candle touches both risk
            // levels: long stops are hit on the low before a high target;
            // short stops are hit on the high before a low target.
            if let Some(tracker) = risk_tracker.as_mut() {
                let intrabar_path = [candle.low, candle.high];
                for price in intrabar_path {
                    if let Some(r) = tracker.evaluate_intrabar_exit(price) {
                        risk_reason = Some(r);
                        hard_exit_price = Some(tracker.executable_exit_price(r, price));
                        break;
                    }
                }
            }

            // Note: Positions are NOT closed at end of session (ride overnight/swing trades).
            // `exit_signal` is already direction-aware and mirrors the configured
            // ExitMode for shorts instead of reusing the opposite entry signal.
            let action = adaptive_exit_decision(AdaptiveExitInput {
                entry_price,
                current_price: hard_exit_price.unwrap_or(candle.close),
                qty: position_qty,
                initial_qty,
                exit_stage,
                bar_time: candle.ts,
                last_exit_bar_time,
                risk_reason,
                strategy_exit: execute_exit_signal,
                reversal: false,
            });
            let (exit_qty, reason, full_exit) = match action {
                AdaptiveExitAction::Hold => (0.0, "", false),
                AdaptiveExitAction::Partial { fraction, reason } => {
                    let qty = rounded_partial_qty(position_qty, fraction);
                    if qty > 0.0 { (qty, reason, false) } else { (position_qty, "FULL_MINIMUM_LOT_EXIT", true) }
                }
                AdaptiveExitAction::Full { reason } => (position_qty, reason, true),
            };

            if exit_qty > 0.0 {
                if reason == "TAKE_PROFIT" {
                    paper_orders.fill_tp1(exit_qty, hard_exit_price.unwrap_or(candle.close), entry_price, candle.ts);
                } else if full_exit {
                    paper_orders.fill_stop(exit_qty, hard_exit_price.unwrap_or(candle.close), candle.ts);
                }
                // A queued strategy exit executes at the next candle/open;
                // hard intrabar risk exits fill at their causal trigger level.
                let base_exit = if execute_exit_signal {
                    // Strategy exits are known only after the prior candle closes
                    // and execute at the next candle's available open, matching paper.
                    causal_bbo_fill(&bbo_snapshots, candle.ts, false, execution_open, slip)
                } else {
                    // A protective exit is triggered intrabar. Do not replace
                    // its trigger with the candle-start BBO: doing so can turn
                    // a genuine TP into a fee-only loss. Historical BBO is
                    // keyed to candle timestamps, while the trigger has a
                    // finer intrabar timestamp that is not available here.
                    hard_exit_price.unwrap_or(candle.close)
                };
                let exit_p = if execute_exit_signal { base_exit } else { base_exit * (1.0 - slip) };
                let exit_comm = if commission > 0.0 {
                    commission
                } else {
                    tr_data::calculate_bybit_execution_fee(exit_p * exit_qty, false)
                };
                let (gross, costs, net, released_margin, _) = exit_fill_accounting(
                    entry_price,
                    exit_p,
                    exit_qty,
                    initial_qty,
                    entry_fee_total,
                    exit_comm,
                    tr_data::ISOLATED_LEVERAGE as f64,
                );
                cash += released_margin + gross - exit_comm;
                let ret_pct = if released_margin > 0.0 { (net / released_margin) * 100.0 } else { 0.0 };

                trades.push(Trade {
                    entry_time: entry_time.clone(),
                    exit_time: candle.ts.to_string(),
                    entry_price,
                    exit_price: exit_p,
                    qty: exit_qty,
                    gross_pnl: gross,
                    costs,
                    net_pnl: net,
                    return_pct: ret_pct,
                    reason: reason.to_string(),
                    strategy_snapshot: entry_grid.clone().map(|grid| crate::model::TradeStrategySnapshot {
                        symbol: symbol.to_string(),
                        interval,
                        params: position_params.clone(),
                        target_cap_pct,
                        stop_cap_pct,
                        entry_grid: grid,
                        // The raw signal grid is not the TP grid. Preserve the
                        // causal target grid frozen when the position opened.
                        exit_grid: exit_grid.clone(),
                    }),
                });

                position_qty -= exit_qty;
                exit_stage = exit_stage.saturating_add(1);
                last_exit_bar_time = Some(candle.ts);
                if full_exit || position_qty < tr_data::EXECUTION_QTY_STEP {
                    position_qty = 0.0;
                    initial_qty = 0.0;
                    entry_price = 0.0;
                    entry_fee_total = 0.0;
                    position_params = params.clone();
                    exit_stage = 0;
                    last_exit_bar_time = None;
                    entry_grid = None;
                    exit_grid = None;
                    risk_tracker = None;
                }
                exit_occurred = true;
            }
        }

        // 2. Execute only a queued signal from the prior completed candle.
        if position_qty == 0.0 && !exit_occurred && execute_entry {
            // Match paper's marketable execution side: long buys pay the ask
            // and short sells hit the bid. The fixed impact is the fallback
            // when historical BBO snapshots are unavailable.
            let fill_p = causal_bbo_fill(&bbo_snapshots, candle.ts, true, execution_open, slip);
            let fee_rate = if commission > 0.0 { 0.0 } else { tr_data::TAKER_FEE_RATE };
            let leverage = tr_data::ISOLATED_LEVERAGE as f64;
            let unit_cost = fill_p * (1.0 / leverage + fee_rate);
            let spend = if commission > 0.0 { (cash * allocation - commission).max(0.0) } else { cash * allocation };
            // Bybit BTCUSDT perpetual lot size is 0.001 with isolated 11x sizing.
            let qty = if unit_cost > 0.0 {
                (spend / unit_cost / tr_data::EXECUTION_QTY_STEP).floor() * tr_data::EXECUTION_QTY_STEP
            } else {
                0.0
            };
            if qty > 0.0 {
                // The signal was generated by the preceding completed candle.
                // The execution candle is not observable at entry and must not
                // influence the position-specific TP/SL/grid adaptation.
                let effective_params = dynamic_entry_params(params, &candles[..candle_index], fill_p, None, None);
                position_params = effective_params.clone();
                let notional = qty * fill_p;
                let entry_comm =
                    if commission > 0.0 { commission } else { tr_data::calculate_bybit_execution_fee(notional, false) };
                cash -= notional / leverage + entry_comm;
                position_qty = qty;
                initial_qty = qty;
                entry_price = fill_p;
                entry_fee_total = entry_comm;
                exit_stage = 0;
                last_exit_bar_time = None;
                entry_time = candle.ts.to_string();
                let target = fill_p * (1.0 + effective_params.take_profit_pct);
                entry_grid = Some(crate::grid::target_grid(fill_p, target, effective_params.grid_intervals));
                exit_grid = entry_grid.clone();
                risk_tracker = Some(RiskTracker::new(symbol.to_string(), fill_p, qty, effective_params));
                paper_orders.place_long(symbol, fill_p, qty, fill_p * position_params.stop_loss_pct / 1.5, candle.ts);
            }
        }

        // The current signal is only eligible for the next candle.  Do not
        // queue an entry after a same-pass risk/strategy exit.
        // TECHNICAL is predictive/vetting telemetry and a protective-exit input. It
        // is not an unconditional entry veto; paper and backtest must share the
        // same core-signal entry contract.
        let _technical_vetting = mask_allows(entry_mask, candle_index);
        if position_qty == 0.0 && !exit_occurred && sig.is_some_and(|signal| signal.long_signal) {
            pending_entry = true;
        }

        // Track running equity and drawdown
        let unrealized = (candle.close - entry_price) * position_qty;
        let current_equity = cash + (entry_price * position_qty / tr_data::ISOLATED_LEVERAGE as f64) + unrealized;
        if current_equity > peak_equity {
            peak_equity = current_equity;
        }
        let dd = if peak_equity > 0.0 { (peak_equity - current_equity) / peak_equity } else { 0.0 };
        if dd > max_drawdown {
            max_drawdown = dd;
        }
    }

    // Close any trailing position at the final available candle (never past
    // oos_end_ts), not at the last candle that happened to emit a signal.
    // Otherwise a quiet tail after the last signal is silently omitted from
    // the reported P&L and diverges from the paper account's mark-to-market.
    let final_candle = candles.iter().rev().find(|candle| oos_end_ts.is_none_or(|end| candle.ts < end));
    if position_qty > 0.0
        && let Some(last_candle) = final_candle
    {
        paper_orders.end_of_data(position_qty, last_candle.close, last_candle.ts);
        let exit_p = last_candle.close * (1.0 - slip);
        let exit_comm = if commission > 0.0 {
            commission
        } else {
            tr_data::calculate_bybit_execution_fee(exit_p * position_qty, false)
        };
        let (gross, costs, net, released_margin, _) = exit_fill_accounting(
            entry_price,
            exit_p,
            position_qty,
            initial_qty,
            entry_fee_total,
            exit_comm,
            tr_data::ISOLATED_LEVERAGE as f64,
        );
        let ret_pct = if released_margin > 0.0 { (net / released_margin) * 100.0 } else { 0.0 };

        trades.push(Trade {
            entry_time,
            exit_time: last_candle.ts.to_string(),
            entry_price,
            exit_price: exit_p,
            qty: position_qty,
            gross_pnl: gross,
            costs,
            net_pnl: net,
            return_pct: ret_pct,
            reason: "END_OF_DATA".to_string(),
            strategy_snapshot: entry_grid.map(|grid| {
                let fallback_grid = grid.clone();
                crate::model::TradeStrategySnapshot {
                    symbol: symbol.to_string(),
                    interval,
                    params: position_params.clone(),
                    target_cap_pct,
                    stop_cap_pct,
                    entry_grid: grid,
                    exit_grid: exit_grid.clone().or(Some(fallback_grid)),
                }
            }),
        });
    }

    // A trade is an execution record, not a chart marker. Guard against exact
    // duplicates introduced by replay/stitching while preserving real partial
    // exits (different quantity or exit price).
    let mut unique_trades = Vec::with_capacity(trades.len());
    for trade in trades {
        let duplicate = unique_trades.iter().any(|existing: &Trade| {
            existing.entry_time == trade.entry_time
                && existing.exit_time == trade.exit_time
                && (existing.entry_price - trade.entry_price).abs() < f64::EPSILON
                && (existing.exit_price - trade.exit_price).abs() < f64::EPSILON
                && (existing.qty - trade.qty).abs() < f64::EPSILON
                && (existing.net_pnl - trade.net_pnl).abs() < f64::EPSILON
                && existing.reason == trade.reason
        });
        if !duplicate {
            unique_trades.push(trade);
        }
    }
    trades = unique_trades;
    let ending_equity = capital + trades.iter().map(|trade| trade.net_pnl).sum::<f64>() + funding_pnl;
    let total_return_pct = if capital > 0.0 { ((ending_equity - capital) / capital) * 100.0 } else { 0.0 };
    let total_trades = trades.len();
    let wins = trades.iter().filter(|t| t.net_pnl > 0.0).count();
    let win_rate = if total_trades > 0 { (wins as f64 / total_trades as f64) * 100.0 } else { 0.0 };

    let gross_profit: f64 = trades.iter().filter(|t| t.net_pnl > 0.0).map(|t| t.net_pnl).sum();
    let gross_loss: f64 = trades.iter().filter(|t| t.net_pnl < 0.0).map(|t| t.net_pnl.abs()).sum();
    let profit_factor = if gross_loss > 0.0 {
        gross_profit / gross_loss
    } else if gross_profit > 0.0 {
        99.9
    } else {
        0.0
    };

    // Sharpe approximation
    let returns: Vec<f64> = trades.iter().map(|t| t.return_pct).collect();
    let mean_ret = if !returns.is_empty() { returns.iter().sum::<f64>() / returns.len() as f64 } else { 0.0 };
    let var = if returns.len() > 1 {
        returns.iter().map(|r| (r - mean_ret).powi(2)).sum::<f64>() / (returns.len() - 1) as f64
    } else {
        0.0
    };
    let std_dev = var.sqrt();
    let sharpe = if std_dev > 0.0 { (mean_ret / std_dev) * (252.0_f64).sqrt() } else { 0.0 };

    BacktestResult {
        symbol: symbol.to_string(),
        interval,
        params: params.clone(),
        trades,
        total_return_pct,
        win_rate,
        profit_factor,
        max_drawdown: max_drawdown * 100.0,
        total_trades,
        sharpe,
        ending_equity,
        funding_pnl,
    }
}

/// Compatibility-free technical-mask adapter used by the existing regression
/// suite. The canonical engine has no external AI/JEPA veto; the supplied mask
/// is the sole causal entry mask.
#[allow(clippy::too_many_arguments)]
pub fn run_backtest_with_technical_mask(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    technical_mask: &[bool],
) -> BacktestResult {
    run_backtest_range(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        technical_mask,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_backtest_windowed_with_technical_mask(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    technical_mask: &[bool],
    oos_start_ts: Option<i64>,
) -> BacktestResult {
    run_backtest_range(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        technical_mask,
        oos_start_ts,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_backtest_range_with_technical_mask(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    technical_mask: &[bool],
    oos_start_ts: Option<i64>,
    oos_end_ts: Option<i64>,
) -> BacktestResult {
    run_backtest_range(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        technical_mask,
        oos_start_ts,
        oos_end_ts,
    )
}

/// Stitches chronological out-of-sample fold results into one end-to-end walk-forward [`BacktestResult`].
pub fn stitch_walk_forward_results(
    symbol: &str,
    interval: usize,
    latest_params: &StrategyParams,
    initial_capital: f64,
    folds: &[BacktestResult],
) -> BacktestResult {
    let mut all_trades = Vec::new();
    let mut max_dd_pct = 0.0_f64;
    let mut running_equity = initial_capital;
    let mut peak_equity = initial_capital;

    for fold in folds {
        all_trades.extend(fold.trades.iter().cloned());
        max_dd_pct = max_dd_pct.max(fold.max_drawdown);
    }

    for tr in &all_trades {
        running_equity += tr.net_pnl;
        if running_equity > peak_equity {
            peak_equity = running_equity;
        }
        if peak_equity > 0.0 {
            let dd = ((peak_equity - running_equity) / peak_equity) * 100.0;
            if dd > max_dd_pct {
                max_dd_pct = dd;
            }
        }
    }

    // Reconcile stitched equity from the stitched execution ledger rather than
    // copying a fold's independently seeded ending balance.
    let funding_pnl = folds.iter().map(|fold| fold.funding_pnl).sum::<f64>();
    let ending_equity = initial_capital + all_trades.iter().map(|trade| trade.net_pnl).sum::<f64>() + funding_pnl;
    let total_return_pct =
        if initial_capital > 0.0 { ((ending_equity - initial_capital) / initial_capital) * 100.0 } else { 0.0 };
    let total_trades = all_trades.len();
    let wins = all_trades.iter().filter(|t| t.net_pnl > 0.0).count();
    let win_rate = if total_trades > 0 { (wins as f64 / total_trades as f64) * 100.0 } else { 0.0 };
    let gross_profit: f64 = all_trades.iter().filter(|t| t.net_pnl > 0.0).map(|t| t.net_pnl).sum();
    let gross_loss: f64 = all_trades.iter().filter(|t| t.net_pnl < 0.0).map(|t| t.net_pnl.abs()).sum();
    let profit_factor = if gross_loss > 0.0 {
        gross_profit / gross_loss
    } else if gross_profit > 0.0 {
        99.9
    } else {
        0.0
    };
    let returns: Vec<f64> = all_trades.iter().map(|t| t.return_pct).collect();
    let mean_ret = if !returns.is_empty() { returns.iter().sum::<f64>() / returns.len() as f64 } else { 0.0 };
    let var = if returns.len() > 1 {
        returns.iter().map(|r| (r - mean_ret).powi(2)).sum::<f64>() / (returns.len() - 1) as f64
    } else {
        0.0
    };
    let sharpe = if var.sqrt() > 0.0 { (mean_ret / var.sqrt()) * (252.0_f64).sqrt() } else { 0.0 };

    BacktestResult {
        symbol: symbol.to_string(),
        interval,
        params: latest_params.clone(),
        trades: all_trades,
        total_return_pct,
        win_rate,
        profit_factor,
        max_drawdown: max_dd_pct,
        total_trades,
        sharpe,
        ending_equity,
        funding_pnl,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_bars(n: usize) -> Vec<Bar> {
        let mut bars = Vec::with_capacity(n);
        let base_ts = 1_796_000_000_i64;
        for i in 0..n {
            let px = 100.0 + (i as f64) * 0.25 + ((i % 7) as f64) * 0.6;
            bars.push(Bar::new(base_ts + (i as i64) * 60, px, px + 0.9, px - 0.5, px + 0.4, 1_000.0));
        }
        bars
    }

    #[test]
    fn trade_marker_timestamps_accept_numeric_and_rfc3339_values() {
        assert_eq!(parse_trade_timestamp("1796000000"), 1_796_000_000);
        let expected = chrono::DateTime::parse_from_rfc3339("2026-12-05T03:00:00Z").unwrap().timestamp();
        assert_eq!(parse_trade_timestamp("2026-12-05T03:00:00Z"), expected);
    }

    #[test]
    fn persisted_bbo_parser_is_causal_and_rejects_bad_snapshots() {
        let events = vec![
            (120, r#"{"bid":99.0,"ask":100.0}"#.to_string()),
            (60, r#"{"bid":98.0,"ask":97.0}"#.to_string()),
            (180, r#"not-json"#.to_string()),
            (120, r#"{"bid":100.0,"ask":101.0}"#.to_string()),
        ];
        let parsed = parse_causal_bbo_snapshots(&events);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0], HistoricalBboSnapshot { ts: 120, bid: 99.0, ask: 100.0 });
    }

    #[test]
    fn bbo_fill_uses_last_snapshot_at_or_before_execution_time() {
        let snapshots = vec![HistoricalBboSnapshot { ts: 100, bid: 99.0, ask: 101.0 }];
        assert_eq!(causal_bbo_fill(&snapshots, 100, true, 110.0, 0.01), 101.0);
        assert_eq!(causal_bbo_fill(&snapshots, 100, false, 110.0, 0.01), 99.0);
        assert_eq!(causal_bbo_fill(&snapshots, 99, true, 110.0, 0.01), 111.1);
    }

    #[test]
    fn technical_mask_aligns_by_bar_time_not_signal_offset() {
        let bars = mk_bars(80);
        let params = StrategyParams { grid_lookback: 10, grid_intervals: 4, ..Default::default() };
        let signals = evaluate_signals(&bars, &params);
        let Some(first_buy) = signals.iter().find(|s| s.long_signal) else { return };
        let first_buy_candle_idx = bars.iter().position(|b| b.ts == first_buy.bar_time).unwrap();
        assert!(first_buy_candle_idx >= 11, "Signal must occur after lookback + 1");

        // Blocking index 0 (prior to warmup) must NOT block later aligned buys
        let mut unrelated_mask = vec![true; bars.len()];
        unrelated_mask[0] = false;
        let res_unrelated =
            run_backtest_with_technical_mask("MRNA-USD", 1, &bars, &params, 100.0, 0.95, 0.0, 0.0, &unrelated_mask);
        let res_open = run_backtest_with_technical_mask(
            "MRNA-USD",
            1,
            &bars,
            &params,
            100.0,
            0.95,
            0.0,
            0.0,
            &vec![true; bars.len()],
        );
        assert_eq!(res_unrelated.trades.first().map(|t| &t.entry_time), res_open.trades.first().map(|t| &t.entry_time));

        // Blocking exact candle index of first_buy must skip that entry
        let mut exact_mask = vec![true; bars.len()];
        exact_mask[first_buy_candle_idx] = false;
        let res_blocked =
            run_backtest_with_technical_mask("MRNA-USD", 1, &bars, &params, 100.0, 0.95, 0.0, 0.0, &exact_mask);
        if let Some(first_trade) = res_blocked.trades.first() {
            assert_ne!(first_trade.entry_time, first_buy.bar_time.to_string());
        }
    }

    #[test]
    fn strategy_signal_is_filled_only_on_a_later_candle() {
        let bars = mk_bars(120);
        let params = StrategyParams { grid_lookback: 10, grid_intervals: 4, ..Default::default() };
        let signals = evaluate_signals(&bars, &params);
        let Some(first_signal) = signals.iter().find(|signal| signal.long_signal) else { return };
        let result = run_backtest_with_technical_mask(
            "BTCUSDT",
            4,
            &bars,
            &params,
            100.0,
            0.95,
            0.0,
            0.0,
            &vec![true; bars.len()],
        );
        let Some(first_trade) = result.trades.first() else { return };
        let first_entry: i64 = first_trade.entry_time.parse().unwrap();
        assert!(first_entry > first_signal.bar_time, "entry must occur after the signal candle closes");
    }

    #[test]
    fn oos_cutoff_ts_excludes_all_in_sample_trades() {
        let bars = mk_bars(120);
        let params = StrategyParams { grid_lookback: 10, grid_intervals: 4, ..Default::default() };
        let cutoff = bars[75].ts;
        let mask = vec![true; bars.len()];
        let oos_res = run_backtest_windowed_with_technical_mask(
            "NVDA-USD",
            1,
            &bars,
            &params,
            100.0,
            0.95,
            0.0,
            0.0,
            &mask,
            Some(cutoff),
        );
        for tr in &oos_res.trades {
            let entry_ts: i64 = tr.entry_time.parse().unwrap();
            assert!(entry_ts >= cutoff, "OOS trade entered before blind cutoff: {entry_ts} < {cutoff}");
        }
    }

    #[test]
    fn multi_fold_walk_forward_stitches_equity_and_respects_end_ts() {
        let bars = mk_bars(150);
        let params = StrategyParams { grid_lookback: 10, grid_intervals: 4, ..Default::default() };
        let mask = vec![true; bars.len()];
        let boundaries = [45usize, 80, 115, 150];
        let mut capital = 100.0;
        let mut folds = Vec::new();
        for w in boundaries.windows(2) {
            let start_ts = bars[w[0]].ts;
            let end_ts = (w[1] < bars.len()).then(|| bars[w[1]].ts);
            let res = run_backtest_range_with_technical_mask(
                "ANT-USD",
                1,
                &bars,
                &params,
                capital,
                0.95,
                0.0,
                0.0,
                &mask,
                Some(start_ts),
                end_ts,
            );
            for tr in &res.trades {
                let entry_ts: i64 = tr.entry_time.parse().unwrap();
                let exit_ts: i64 = tr.exit_time.parse().unwrap();
                assert!(entry_ts >= start_ts, "Entry before fold start: {entry_ts} < {start_ts}");
                if let Some(et) = end_ts {
                    assert!(exit_ts < et, "Exit leaked past fold end: {exit_ts} >= {et}");
                }
            }
            capital = res.ending_equity;
            folds.push(res);
        }
        let stitched = stitch_walk_forward_results("ANT-USD", 1, &params, 100.0, &folds);
        let ledger_equity = 100.0 + stitched.trades.iter().map(|trade| trade.net_pnl).sum::<f64>();
        assert!((stitched.ending_equity - ledger_equity).abs() < 1e-9);
        let expected_ret = ((stitched.ending_equity - 100.0) / 100.0) * 100.0;
        assert!((stitched.total_return_pct - expected_ret).abs() < 1e-6);
    }
}
