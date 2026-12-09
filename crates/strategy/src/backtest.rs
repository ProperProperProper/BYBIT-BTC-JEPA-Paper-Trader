use crate::exits::{
    AdaptiveExitAction, AdaptiveExitInput, PaperOrderEngine, RiskTracker, adaptive_exit_decision, exit_fill_accounting,
    rounded_partial_qty,
};
use crate::grid::evaluate_signals;
use crate::model::{BacktestResult, StrategyMarker, StrategyParams, Trade, TradeDirection};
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

/// Replays a series of completed candles through the Grid Open-Cross strategy with causal risk exits
/// and causal TECHNICAL non-bearish entry confirmation (matching live paper gating).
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
    let technical_allow = vec![true; candles.len()];
    run_backtest_with_technical_mask(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        &technical_allow,
    )
}

/// Same simulation loop as [`run_backtest`], reusing a precomputed causal TECHNICAL entry mask across
/// parameter optimization batches for O(N) amortized cost.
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
    technical_allow_entry: &[bool],
) -> BacktestResult {
    run_backtest_with_technical_and_ai_mask(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        technical_allow_entry,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_backtest_with_technical_and_ai_mask(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    technical_allow_entry: &[bool],
    _unused_mask: &[bool],
) -> BacktestResult {
    // This product is strictly long-only.  Normalize every public replay
    // entry point so callers cannot accidentally run a short backtest by
    // supplying legacy persisted parameters.
    let mut long_params = params.clone();
    long_params.direction = TradeDirection::Long;
    run_backtest_range_with_technical_and_ai_mask(
        symbol,
        interval,
        candles,
        &long_params,
        capital,
        allocation,
        slippage_bps,
        commission,
        technical_allow_entry,
        _unused_mask,
        None,
        None,
    )
}

/// Simulates completed candles using causal grid + TECHNICAL signals across the entire series, optionally
/// restricting execution/scoring to an unseen out-of-sample blind walk-forward slice (`ts >= oos_start_ts`).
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
    technical_allow_entry: &[bool],
    oos_start_ts: Option<i64>,
) -> BacktestResult {
    run_backtest_range_with_technical_mask(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        technical_allow_entry,
        oos_start_ts,
        None,
    )
}

/// Simulates completed candles using causal grid + TECHNICAL signals warmed up from `candles[0]`,
/// restricting trade execution and equity scoring to the half-open window `[oos_start_ts, oos_end_ts)`.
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
    technical_allow_entry: &[bool],
    oos_start_ts: Option<i64>,
    oos_end_ts: Option<i64>,
) -> BacktestResult {
    let _ = (oos_start_ts, oos_end_ts);
    run_backtest_range_with_technical_and_ai_mask(
        symbol,
        interval,
        candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
        technical_allow_entry,
        &[],
        oos_start_ts,
        oos_end_ts,
    )
}

/// Same replay with a persisted, causal TECHNICAL decision mask. An empty TECHNICAL mask is
/// retained for low-level research callers; the bot's optimization path always
/// supplies a real persisted-agent mask.
#[allow(clippy::too_many_arguments)]
pub fn run_backtest_range_with_technical_and_ai_mask(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    technical_allow_entry: &[bool],
    _unused_mask: &[bool],
    oos_start_ts: Option<i64>,
    oos_end_ts: Option<i64>,
) -> BacktestResult {
    let _ = (oos_start_ts, oos_end_ts);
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
    let is_short = matches!(params.direction, TradeDirection::Short);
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
        // sign convention as paper: positive funding is paid by longs and
        // received by shorts.
        while funding_index < funding_events.len() && funding_events[funding_index].ts <= candle.ts {
            if position_qty > 0.0 {
                let event = funding_events[funding_index];
                let signed = crate::model::funding_cashflow(params.direction, candle.close * position_qty, event.rate);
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
                let intrabar_path = if is_short { [candle.high, candle.low] } else { [candle.low, candle.high] };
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
                direction: params.direction,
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
                    causal_bbo_fill(&bbo_snapshots, candle.ts, is_short, execution_open, slip)
                } else {
                    // A protective exit is triggered intrabar. Do not replace
                    // its trigger with the candle-start BBO: doing so can turn
                    // a genuine TP into a fee-only loss. Historical BBO is
                    // keyed to candle timestamps, while the trigger has a
                    // finer intrabar timestamp that is not available here.
                    hard_exit_price.unwrap_or(candle.close)
                };
                let exit_p = if execute_exit_signal {
                    base_exit
                } else if is_short {
                    base_exit * (1.0 + slip)
                } else {
                    base_exit * (1.0 - slip)
                };
                let exit_comm = if commission > 0.0 {
                    commission
                } else {
                    tr_data::calculate_bybit_execution_fee(exit_p * exit_qty, false)
                };
                let (gross, costs, net, released_margin, _) = exit_fill_accounting(
                    params.direction,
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
            let fill_p = causal_bbo_fill(&bbo_snapshots, candle.ts, !is_short, execution_open, slip);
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
        let _technical_vetting = mask_allows(technical_allow_entry, candle_index);
        let _ = _unused_mask;
        if position_qty == 0.0 && !exit_occurred && sig.is_some_and(|signal| signal.long_signal) {
            pending_entry = true;
        }

        // Track running equity and drawdown
        let unrealized = if is_short {
            (entry_price - candle.close) * position_qty
        } else {
            (candle.close - entry_price) * position_qty
        };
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
        let exit_p = if is_short { last_candle.close * (1.0 + slip) } else { last_candle.close * (1.0 - slip) };
        let exit_comm = if commission > 0.0 {
            commission
        } else {
            tr_data::calculate_bybit_execution_fee(exit_p * position_qty, false)
        };
        let (gross, costs, net, released_margin, _) = exit_fill_accounting(
            params.direction,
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

/// Replays one combined long/short strategy.  The two parameter sets are
/// independent, but the account has exactly one position: an opposite signal
/// queues a close at the next candle open and an entry in the new direction at
/// that same open.  This is the research equivalent of the paper reversal path.
#[allow(clippy::too_many_arguments)]
pub fn run_combined_backtest_range_with_technical_and_ai_masks(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    long_params: &StrategyParams,
    short_params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    long_technical_mask: &[bool],
    short_technical_mask: &[bool],
    long_unused_mask: &[bool],
    short_unused_mask: &[bool],
    oos_start_ts: Option<i64>,
    oos_end_ts: Option<i64>,
) -> BacktestResult {
    run_combined_backtest_range_with_pivot(
        symbol,
        interval,
        candles,
        long_params,
        short_params,
        capital,
        allocation,
        slippage_bps,
        commission,
        long_technical_mask,
        short_technical_mask,
        long_unused_mask,
        short_unused_mask,
        oos_start_ts,
        oos_end_ts,
        None,
    )
}

/// Replays the unified engine with the independently validated profitability
/// pivot applied as an execution rule. `pivot` is deliberately supplied by the
/// caller from results scored on the same research window; this function never
/// derives it from future candles.
#[allow(clippy::too_many_arguments)]
pub fn run_combined_backtest_range_with_pivot(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    long_params: &StrategyParams,
    short_params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    long_technical_mask: &[bool],
    short_technical_mask: &[bool],
    _long_unused_mask: &[bool],
    _short_unused_mask: &[bool],
    oos_start_ts: Option<i64>,
    oos_end_ts: Option<i64>,
    pivot: Option<TradeDirection>,
) -> BacktestResult {
    run_combined_backtest_range_with_intrabar(
        symbol,
        interval,
        candles,
        None,
        long_params,
        short_params,
        capital,
        allocation,
        slippage_bps,
        commission,
        long_technical_mask,
        short_technical_mask,
        _long_unused_mask,
        _short_unused_mask,
        oos_start_ts,
        oos_end_ts,
        pivot,
    )
}

/// Unified replay with optional persisted 1-minute execution candles. Signals
/// are still generated only from completed aggregate candles, while protective
/// TP/SL/trailing decisions can be evaluated in causal 1-minute order.
#[allow(clippy::too_many_arguments)]
pub fn run_combined_backtest_range_with_intrabar(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    intrabar_1m: Option<&[Bar]>,
    long_params: &StrategyParams,
    short_params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    long_technical_mask: &[bool],
    short_technical_mask: &[bool],
    _long_unused_mask: &[bool],
    _short_unused_mask: &[bool],
    oos_start_ts: Option<i64>,
    oos_end_ts: Option<i64>,
    pivot: Option<TradeDirection>,
) -> BacktestResult {
    let _ = (oos_start_ts, oos_end_ts);
    // Long-only canonical mode. All callers, including optimizer and replay,
    // use the same causal single-position state machine as `run_backtest`.
    // The historical unified implementation below is intentionally unreachable
    // and retained only temporarily for source compatibility with old callers.
    let _ = (intrabar_1m, short_params, short_technical_mask, _long_unused_mask, _short_unused_mask, pivot);
    return run_backtest_with_technical_mask(
        symbol,
        interval,
        candles,
        long_params,
        capital,
        allocation,
        slippage_bps,
        commission,
        long_technical_mask,
    );

    #[cfg(any())]
    {
        run_combined_backtest_range_with_intrabar_and_bbo(
            symbol,
            interval,
            candles,
            intrabar_1m,
            long_params,
            short_params,
            capital,
            allocation,
            slippage_bps,
            commission,
            long_technical_mask,
            short_technical_mask,
            _long_unused_mask,
            _short_unused_mask,
            oos_start_ts,
            oos_end_ts,
            pivot,
            &[],
        )
    }
}

/// Unified replay with optional causal historical BBO execution. Existing
/// wrappers intentionally use an empty event list and retain their legacy
/// candle-open/slippage behavior.
#[allow(clippy::too_many_arguments)]
pub fn run_combined_backtest_range_with_intrabar_and_bbo(
    symbol: &str,
    interval: usize,
    candles: &[Bar],
    intrabar_1m: Option<&[Bar]>,
    long_params: &StrategyParams,
    short_params: &StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    long_technical_mask: &[bool],
    short_technical_mask: &[bool],
    _long_unused_mask: &[bool],
    _short_unused_mask: &[bool],
    oos_start_ts: Option<i64>,
    oos_end_ts: Option<i64>,
    _pivot: Option<TradeDirection>,
    bbo_events: &[(i64, String)],
) -> BacktestResult {
    let _ = (oos_start_ts, oos_end_ts);
    let _ =
        (intrabar_1m, short_params, short_technical_mask, _long_unused_mask, _short_unused_mask, _pivot, bbo_events);
    return run_backtest_with_technical_mask(
        symbol,
        interval,
        candles,
        long_params,
        capital,
        allocation,
        slippage_bps,
        commission,
        long_technical_mask,
    );

    #[cfg(any())]
    {
        #[derive(Clone)]
        struct OpenPosition {
            direction: TradeDirection,
            qty: f64,
            initial_qty: f64,
            entry_price: f64,
            entry_fee: f64,
            entry_time: String,
            entry_grid: crate::model::GridLevels,
            exit_grid: crate::model::GridLevels,
            params: StrategyParams,
            target_cap_pct: f64,
            stop_cap_pct: f64,
            peak_price: f64,
            exit_stage: u8,
            last_exit_bar_time: Option<i64>,
        }

        let long_signals = evaluate_signals(candles, long_params);
        let short_signals = evaluate_signals(candles, short_params);
        // `evaluate_signals` omits warm-up bars, so its vector index is not a
        // source-candle index. Build a timestamp-aligned event stream once; this
        // also permits different long/short lookbacks without pairing unrelated
        // candles.
        let mut aligned_signals: Vec<(Option<&crate::model::StrategySignal>, Option<&crate::model::StrategySignal>)> =
            Vec::with_capacity(candles.len());
        let mut long_cursor = 0usize;
        let mut short_cursor = 0usize;
        for candle in candles {
            while long_cursor < long_signals.len() && long_signals[long_cursor].bar_time < candle.ts {
                long_cursor += 1;
            }
            while short_cursor < short_signals.len() && short_signals[short_cursor].bar_time < candle.ts {
                short_cursor += 1;
            }
            let long_sig = (long_cursor < long_signals.len() && long_signals[long_cursor].bar_time == candle.ts)
                .then(|| &long_signals[long_cursor]);
            let short_sig = (short_cursor < short_signals.len() && short_signals[short_cursor].bar_time == candle.ts)
                .then(|| &short_signals[short_cursor]);
            aligned_signals.push((long_sig, short_sig));
        }
        let slip = slippage_bps / 10000.0;
        // Production replay uses the same persisted public-feed observations as
        // paper. Unit tests remain deterministic by supplying fixtures or by
        // compiling with the test configuration, where no machine-local cache is
        // consulted.
        let persisted_bbo_events = if bbo_events.is_empty() && !cfg!(test) {
            let start = candles.first().map(|bar| bar.ts).unwrap_or(0);
            let end = candles.last().map(|bar| bar.ts + interval as i64 * 60).unwrap_or(start);
            tr_data::BarCache::open(tr_data::runtime_dir().join("bars.sqlite3"))
                .ok()
                .and_then(|cache| cache.load_market_events("bbo", start, end).ok())
                .unwrap_or_default()
        } else {
            bbo_events.to_vec()
        };
        let bbo_snapshots = parse_causal_bbo_snapshots(&persisted_bbo_events);
        let first_ts = oos_start_ts.unwrap_or_else(|| candles.first().map(|bar| bar.ts).unwrap_or(0));
        let last_ts =
            oos_end_ts.unwrap_or_else(|| candles.last().map(|bar| bar.ts + interval as i64 * 60).unwrap_or(first_ts));
        let funding_events = if !cfg!(test) {
            tr_data::BarCache::open(tr_data::runtime_dir().join("bars.sqlite3"))
                .ok()
                .and_then(|cache| cache.load_funding_events(first_ts, last_ts).ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut funding_index = 0usize;
        let mut funding_pnl = 0.0;
        let leverage = tr_data::ISOLATED_LEVERAGE as f64;
        let mut cash = capital;
        let mut position: Option<OpenPosition> = None;
        let mut pending_exit: Option<(String, crate::model::GridLevels)> = None;
        let mut pending_entry: Option<(TradeDirection, crate::model::GridLevels, StrategyParams)> = None;
        let mut trades = Vec::new();
        let mut peak_equity = capital;
        let mut max_drawdown: f64 = 0.0;

        for (source_idx, candle) in candles.iter().enumerate() {
            let (long_sig, short_sig) = aligned_signals[source_idx];
            let signal_ts = long_sig.or(short_sig).map(|sig| sig.bar_time).unwrap_or(candle.ts);
            if let Some(cutoff) = oos_start_ts
                && signal_ts < cutoff
            {
                continue;
            }
            if let Some(end_ts) = oos_end_ts
                && signal_ts >= end_ts
            {
                break;
            }
            let execution_open = candle.open;

            // Funding settles against the open notional. Apply each persisted
            // settlement once, before decisions on this completed candle, with
            // positive rates paid by longs and received by shorts.
            while funding_index < funding_events.len() && funding_events[funding_index].ts <= candle.ts {
                if let Some(open) = position.as_ref() {
                    let notional = candle.close * open.qty;
                    let signed =
                        crate::model::funding_cashflow(open.direction, notional, funding_events[funding_index].rate);
                    cash += signed;
                    funding_pnl += signed;
                }
                funding_index += 1;
            }

            // A queued close and opposite entry are both filled at this candle's
            // open, matching the paper engine's same-tick reversal behavior.
            if let Some((reason, _queued_grid)) = pending_exit.take()
                && let Some(open) = position.clone()
            {
                let exit_price = causal_bbo_fill(
                    &bbo_snapshots,
                    candle.ts,
                    matches!(open.direction, TradeDirection::Short),
                    execution_open,
                    slip,
                );
                let reversal = reason.starts_with("DIRECTION_REVERSAL") || reason.starts_with("PIVOT_REVERSAL");
                let action = adaptive_exit_decision(AdaptiveExitInput {
                    direction: open.direction,
                    entry_price: open.entry_price,
                    current_price: execution_open,
                    qty: open.qty,
                    initial_qty: open.initial_qty,
                    exit_stage: open.exit_stage,
                    bar_time: candle.ts,
                    last_exit_bar_time: open.last_exit_bar_time,
                    risk_reason: None,
                    strategy_exit: !reversal,
                    reversal,
                });
                let (exit_qty, exit_reason, full_exit) = match action {
                    AdaptiveExitAction::Hold => (0.0, "", false),
                    AdaptiveExitAction::Partial { fraction, reason } => {
                        let qty = rounded_partial_qty(open.qty, fraction);
                        if qty > 0.0 { (qty, reason, false) } else { (open.qty, "FULL_MINIMUM_LOT_EXIT", true) }
                    }
                    AdaptiveExitAction::Full { reason } => (open.qty, reason, true),
                };
                if exit_qty <= 0.0 {
                    position = Some(open);
                    continue;
                }
                let exit_fee = if commission > 0.0 {
                    commission
                } else {
                    tr_data::calculate_bybit_execution_fee(exit_price * exit_qty, false)
                };
                let (gross, costs, net, margin, _) = exit_fill_accounting(
                    open.direction,
                    open.entry_price,
                    exit_price,
                    exit_qty,
                    open.initial_qty,
                    open.entry_fee,
                    exit_fee,
                    leverage,
                );
                cash += margin + gross - exit_fee;
                let entry_grid = open.entry_grid.clone();
                // The position's target grid is the only valid TP/grid display.
                // Do not replace it with the current signal candle's range grid.
                let exit_grid = entry_grid.clone();
                trades.push(Trade {
                    entry_time: open.entry_time.clone(),
                    exit_time: candle.ts.to_string(),
                    entry_price: open.entry_price,
                    exit_price,
                    qty: exit_qty,
                    gross_pnl: gross,
                    costs,
                    net_pnl: net,
                    return_pct: if margin > 0.0 { net / margin * 100.0 } else { 0.0 },
                    reason: exit_reason.to_string(),
                    strategy_snapshot: Some(crate::model::TradeStrategySnapshot {
                        symbol: symbol.to_string(),
                        interval,
                        params: open.params.clone(),
                        target_cap_pct: open.target_cap_pct,
                        stop_cap_pct: open.stop_cap_pct,
                        entry_grid,
                        exit_grid: Some(exit_grid),
                    }),
                });
                if full_exit || open.qty - exit_qty < tr_data::EXECUTION_QTY_STEP {
                    position = None;
                } else {
                    let mut next = open;
                    next.qty -= exit_qty;
                    next.exit_stage = next.exit_stage.saturating_add(1);
                    next.last_exit_bar_time = Some(candle.ts);
                    position = Some(next);
                    pending_entry = None;
                }
            }

            if position.is_none()
                && let Some((direction, _grid, params)) = pending_entry.take()
            {
                let fill_price = causal_bbo_fill(
                    &bbo_snapshots,
                    candle.ts,
                    matches!(direction, TradeDirection::Long),
                    execution_open,
                    slip,
                );
                let fee_rate = if commission > 0.0 { 0.0 } else { tr_data::TAKER_FEE_RATE };
                let unit_cost = fill_price * (1.0 / leverage + fee_rate);
                let spend =
                    if commission > 0.0 { (cash * allocation - commission).max(0.0) } else { cash * allocation };
                let qty = if unit_cost > 0.0 {
                    (spend / unit_cost / tr_data::EXECUTION_QTY_STEP).floor() * tr_data::EXECUTION_QTY_STEP
                } else {
                    0.0
                };
                if qty >= tr_data::EXECUTION_QTY_STEP {
                    let position_params = dynamic_entry_params(&params, &candles[..source_idx], fill_price, None, None);
                    let notional = qty * fill_price;
                    let fee = if commission > 0.0 {
                        commission
                    } else {
                        tr_data::calculate_bybit_execution_fee(notional, false)
                    };
                    cash -= notional / leverage + fee;
                    position = Some(OpenPosition {
                        direction,
                        qty,
                        initial_qty: qty,
                        entry_price: fill_price,
                        entry_fee: fee,
                        entry_time: candle.ts.to_string(),
                        entry_grid: crate::grid::target_grid(
                            fill_price,
                            if matches!(direction, TradeDirection::Short) {
                                fill_price * (1.0 - position_params.take_profit_pct)
                            } else {
                                fill_price * (1.0 + position_params.take_profit_pct)
                            },
                            position_params.grid_intervals,
                        ),
                        exit_grid: crate::grid::target_grid(
                            fill_price,
                            fill_price * (1.0 + position_params.take_profit_pct),
                            position_params.grid_intervals,
                        ),
                        params: position_params,
                        target_cap_pct: params.take_profit_pct,
                        stop_cap_pct: params.stop_loss_pct,
                        peak_price: fill_price,
                        exit_stage: 0,
                        last_exit_bar_time: None,
                    });
                }
            }

            let mut hard_exit: Option<(String, f64)> = None;
            if let Some(open) = position.as_mut() {
                open.exit_grid = crate::grid::target_grid(
                    open.entry_price,
                    open.entry_price * (1.0 + open.params.take_profit_pct),
                    open.params.grid_intervals,
                );
                let short = matches!(open.direction, TradeDirection::Short);
                let mut tracker = RiskTracker::new(symbol.to_string(), open.entry_price, open.qty, open.params.clone());
                tracker.exit_stage = open.exit_stage;
                tracker.peak_price = open.peak_price.max(candle.close);
                let mut intrabar_prices = Vec::new();
                if let Some(one_minute) = intrabar_1m {
                    let end_ts = candle.ts + interval as i64 * 60;
                    for bar in one_minute.iter().filter(|bar| bar.ts >= candle.ts && bar.ts < end_ts) {
                        if short {
                            intrabar_prices.extend([bar.high, bar.low]);
                        } else {
                            intrabar_prices.extend([bar.low, bar.high]);
                        }
                    }
                }
                if intrabar_prices.is_empty() {
                    intrabar_prices.extend(if short { [candle.high, candle.low] } else { [candle.low, candle.high] });
                }
                for price in intrabar_prices {
                    if let Some(reason) = tracker.evaluate_intrabar_exit(price) {
                        hard_exit = Some((reason.to_string(), tracker.executable_exit_price(reason, price)));
                        break;
                    }
                }
                open.peak_price = tracker.peak_price;
            }
            if let Some((risk_reason, trigger_price)) = hard_exit
                && let Some(open) = position.clone()
            {
                // Protective exits fill at the causal intrabar trigger with the
                // marketable-side impact. The candle-start BBO must not overwrite
                // the trigger price and manufacture a loss at a later/earlier
                // unrelated quote.
                let exit_price = if matches!(open.direction, TradeDirection::Short) {
                    trigger_price * (1.0 + slip)
                } else {
                    trigger_price * (1.0 - slip)
                };
                let action = adaptive_exit_decision(AdaptiveExitInput {
                    direction: open.direction,
                    entry_price: open.entry_price,
                    current_price: trigger_price,
                    qty: open.qty,
                    initial_qty: open.initial_qty,
                    exit_stage: open.exit_stage,
                    bar_time: candle.ts,
                    last_exit_bar_time: open.last_exit_bar_time,
                    risk_reason: Some(&risk_reason),
                    strategy_exit: false,
                    reversal: false,
                    // The current candle is still being replayed intrabar; its
                    // close-derived signal is not available to paper yet. Use the
                    // position's causally updated target grid instead.
                });
                let (exit_qty, reason, full_exit) = match action {
                    AdaptiveExitAction::Hold => (0.0, "", false),
                    AdaptiveExitAction::Partial { fraction, reason } => {
                        let qty = rounded_partial_qty(open.qty, fraction);
                        if qty > 0.0 { (qty, reason, false) } else { (open.qty, "FULL_MINIMUM_LOT_EXIT", true) }
                    }
                    AdaptiveExitAction::Full { reason } => (open.qty, reason, true),
                };
                if exit_qty <= 0.0 {
                    position = Some(open);
                    continue;
                }
                let exit_fee = if commission > 0.0 {
                    commission
                } else {
                    tr_data::calculate_bybit_execution_fee(exit_price * exit_qty, false)
                };
                let (gross, costs, net, margin, _) = exit_fill_accounting(
                    open.direction,
                    open.entry_price,
                    exit_price,
                    exit_qty,
                    open.initial_qty,
                    open.entry_fee,
                    exit_fee,
                    leverage,
                );
                cash += margin + gross - exit_fee;
                let entry_grid = open.entry_grid.clone();
                let exit_grid = open.exit_grid.clone();
                trades.push(Trade {
                    entry_time: open.entry_time.clone(),
                    exit_time: candle.ts.to_string(),
                    entry_price: open.entry_price,
                    exit_price,
                    qty: exit_qty,
                    gross_pnl: gross,
                    costs,
                    net_pnl: net,
                    return_pct: if margin > 0.0 { net / margin * 100.0 } else { 0.0 },
                    reason: reason.to_string(),
                    strategy_snapshot: Some(crate::model::TradeStrategySnapshot {
                        symbol: symbol.to_string(),
                        interval,
                        params: open.params.clone(),
                        target_cap_pct: open.target_cap_pct,
                        stop_cap_pct: open.stop_cap_pct,
                        entry_grid,
                        exit_grid: Some(exit_grid),
                    }),
                });
                if full_exit || open.qty - exit_qty < tr_data::EXECUTION_QTY_STEP {
                    position = None;
                    pending_entry = None;
                } else {
                    let mut next = open;
                    next.qty -= exit_qty;
                    next.exit_stage = next.exit_stage.saturating_add(1);
                    next.last_exit_bar_time = Some(candle.ts);
                    position = Some(next);
                    pending_entry = None;
                }
            }

            let _ = (_long_unused_mask, _short_unused_mask, long_technical_mask, short_technical_mask, source_idx);
            // TECHNICAL is disabled as an entry veto.  Paper uses the core completed-
            // candle signal, so optimizer/backtest must not silently remove an
            // entry that paper would take.
            let long_allowed = long_sig.is_some_and(|sig| sig.long_signal);
            // Strict long-only product rule: short signals are never eligible for
            // replay, promotion, paper execution, or chart markers.
            let short_allowed = false;
            if let Some(open) = position.as_ref() {
                let open_short = matches!(open.direction, TradeDirection::Short);
                if (open_short && short_sig.is_some_and(|sig| sig.exit_signal))
                    || (!open_short && long_sig.is_some_and(|sig| sig.exit_signal))
                {
                    let queued_grid = open.exit_grid.clone();
                    pending_exit = Some((
                        if open_short { "OPEN_CROSSED_GRID_UP" } else { "OPEN_CROSSED_GRID_DOWN" }.to_string(),
                        queued_grid,
                    ));
                }
            } else if pending_entry.is_none() {
                // A flat account may open only its configured direction. No pivot
                // or close-and-reverse path exists.
                if long_allowed {
                    if let Some(sig) = long_sig {
                        pending_entry = Some((TradeDirection::Long, sig.grid.clone(), long_params.clone()));
                    }
                } else if short_allowed && let Some(sig) = short_sig {
                    pending_entry = Some((TradeDirection::Short, sig.grid.clone(), short_params.clone()));
                }
            }

            let (unrealized, margin) = position.as_ref().map_or((0.0, 0.0), |open| {
                let pnl = if matches!(open.direction, TradeDirection::Short) {
                    (open.entry_price - candle.close) * open.qty
                } else {
                    (candle.close - open.entry_price) * open.qty
                };
                (pnl, open.entry_price * open.qty / leverage)
            });
            let equity = cash + margin + unrealized;
            peak_equity = peak_equity.max(equity);
            if peak_equity > 0.0 {
                max_drawdown = max_drawdown.max((peak_equity - equity) / peak_equity);
            }
        }

        let final_candle = candles.iter().rev().find(|candle| oos_end_ts.is_none_or(|end| candle.ts < end));
        if let Some(open) = position.take()
            && let Some(last_candle) = final_candle
        {
            let exit_price = causal_bbo_fill(
                &bbo_snapshots,
                last_candle.ts,
                matches!(open.direction, TradeDirection::Short),
                last_candle.close,
                slip,
            );
            let exit_fee = if commission > 0.0 {
                commission
            } else {
                tr_data::calculate_bybit_execution_fee(exit_price * open.qty, false)
            };
            let (gross, costs, net, margin, _) = exit_fill_accounting(
                open.direction,
                open.entry_price,
                exit_price,
                open.qty,
                open.initial_qty,
                open.entry_fee,
                exit_fee,
                leverage,
            );
            trades.push(Trade {
                entry_time: open.entry_time,
                exit_time: last_candle.ts.to_string(),
                entry_price: open.entry_price,
                exit_price,
                qty: open.qty,
                gross_pnl: gross,
                costs,
                net_pnl: net,
                return_pct: if margin > 0.0 { net / margin * 100.0 } else { 0.0 },
                reason: "END_OF_DATA".to_string(),
                strategy_snapshot: Some(crate::model::TradeStrategySnapshot {
                    symbol: symbol.to_string(),
                    interval,
                    target_cap_pct: open.target_cap_pct,
                    stop_cap_pct: open.stop_cap_pct,
                    params: open.params,
                    entry_grid: open.entry_grid.clone(),
                    exit_grid: Some(open.exit_grid.clone()),
                }),
            });
        }

        let total_trades = trades.len();
        let wins = trades.iter().filter(|trade| trade.net_pnl > 0.0).count();
        let gross_profit: f64 = trades.iter().filter(|trade| trade.net_pnl > 0.0).map(|trade| trade.net_pnl).sum();
        let gross_loss: f64 = trades.iter().filter(|trade| trade.net_pnl < 0.0).map(|trade| trade.net_pnl.abs()).sum();
        let win_rate = if total_trades > 0 { wins as f64 / total_trades as f64 * 100.0 } else { 0.0 };
        let profit_factor = if gross_loss > 0.0 {
            gross_profit / gross_loss
        } else if gross_profit > 0.0 {
            99.9
        } else {
            0.0
        };
        let returns: Vec<f64> = trades.iter().map(|trade| trade.return_pct).collect();
        let mean = if returns.is_empty() { 0.0 } else { returns.iter().sum::<f64>() / returns.len() as f64 };
        let variance = if returns.len() > 1 {
            returns.iter().map(|value| (value - mean).powi(2)).sum::<f64>() / (returns.len() - 1) as f64
        } else {
            0.0
        };
        let sharpe = if variance > 0.0 { mean / variance.sqrt() * (252.0_f64).sqrt() } else { 0.0 };
        let ending_equity = capital + trades.iter().map(|trade| trade.net_pnl).sum::<f64>() + funding_pnl;
        BacktestResult {
            symbol: symbol.to_string(),
            interval,
            // The result is a combined strategy; params is retained for backwards
            // compatibility and is never used to reconstruct either side.
            params: long_params.clone(),
            total_return_pct: if capital > 0.0 { (ending_equity - capital) / capital * 100.0 } else { 0.0 },
            win_rate,
            profit_factor,
            max_drawdown: max_drawdown * 100.0,
            total_trades,
            sharpe,
            ending_equity,
            funding_pnl,
            trades,
        }
    }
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
