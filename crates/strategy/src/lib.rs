//! DRBT-Grid: Dynamic Range-Break Trend Strategy Engine
//!
//! Implements configured multi-timeframe sweeps aggregated from canonical 1m candles, rolling Donchian quartile grid quantization,
//! asymmetric risk-managed exits with dynamic trailing stops, and Apple Silicon E-core thermal governance.

pub mod backtest;
pub mod bot;
pub mod exits;
pub mod governor;
pub mod grid;
pub mod jepa;
pub mod model;
pub mod optimizer;
pub mod runner;
pub mod storage;

pub use backtest::{
    parse_causal_bbo_snapshots, run_backtest, run_backtest_range_with_jepa_and_ai_mask,
    run_backtest_range_with_jepa_mask, run_backtest_windowed_with_jepa_mask, run_backtest_with_jepa_and_ai_mask,
    run_backtest_with_jepa_mask, run_combined_backtest_range_with_intrabar,
    run_combined_backtest_range_with_intrabar_and_bbo, run_combined_backtest_range_with_jepa_and_ai_masks,
    stitch_walk_forward_results, trades_to_markers,
};
pub use bot::{
    PaperAccountSnapshot, PaperChartState, PaperTradingBot, PortfolioCullReport, load_paper_account_snapshot,
    load_paper_chart_state, publish_remote_alert,
};
pub use exits::{
    AdaptiveExitAction, AdaptiveExitInput, RiskTracker, adaptive_exit_decision, exit_fill_accounting,
    rounded_partial_qty,
};
pub use governor::{
    CpuTopology, GovernorState, ThermalStatus, apply_cooling_qos, check_thermal_status, detect_cpu_topology,
    get_governor_state, pace_for_cooling,
};
pub use grid::{
    calculate_grid_levels, evaluate_signals, get_market_session_phase, market_adaptive_target, strategy_signal_latest,
    target_grid, utc_to_us_eastern,
};
pub use model::{
    BacktestResult, DEFAULT_TESTING_BALANCE, EntryMode, ExitMode, GridLevels, MIN_BACKTEST_TRADES, MarketSessionPhase,
    PaperPosition, PromotionGate, SignalAlert, SignalAlertType, StrategyMarker, StrategyParams, StrategySignal,
    SymbolPaperConfig, Trade, TradeDirection, TradingSystemConfig, symbol_promoted_stats,
};
pub use optimizer::optimizer_progress;
pub use optimizer::{
    MAX_PROMOTION_DRAWDOWN_PCT, QualificationResult, STRATEGY_INTERVALS, active_intervals_for_ts, aggregate_bars,
    evaluate_alpha_strat_qualification, evaluate_promotion_gate, format_interval_label, generate_candidates,
    generate_jepa_informed_candidates, generate_ranked_proposals, generate_ranked_proposals_with_dir,
    generate_ranked_proposals_with_history, is_active_promotion_eligible, is_promotion_eligible, merge_bar_series,
    normalize_strategy_interval, resolve_interval_bars, run_interval_sweep, run_interval_sweep_with_hourly,
    strategy_timeframe,
};
pub use runner::{BotCommand, BotSnapshot, PaperTradingRunner};
pub use storage::{
    LiveExecutionFill, LivePositionRisk, load_latest_unified_directional_results, load_latest_unified_promoted,
    load_live_execution_fills, load_live_position_risk, load_profitable_params, load_promoted_params,
    load_promoted_params_for_direction, load_symbol_strategy, load_trading_system, load_unified_promoted_params,
    save_live_execution_fills, save_live_position_risk, save_symbol_strategy, save_trading_system, symbol_slug,
};

#[cfg(test)]
mod tests {
    use super::*;
    use tr_core::Bar;

    fn make_test_bars(n: usize) -> Vec<Bar> {
        let mut bars = Vec::with_capacity(n);
        let base_ts = 1700000000;
        let mut price = 100.0;
        for i in 0..n {
            let change = if i % 2 == 0 { 1.5 } else { -0.8 };
            price += change;
            bars.push(Bar {
                ts: base_ts + (i as i64) * 60,
                open: price - 0.5,
                high: price + 1.0,
                low: price - 1.0,
                close: price + 0.4,
                volume: 1000.0,
            });
        }
        bars
    }

    #[test]
    fn test_cooling_governor() {
        let topo = detect_cpu_topology();
        assert!(topo.total_cores > 0);
        assert!(topo.e_cores > 0);
        let gov = get_governor_state();
        assert!(gov.qos_active);
        assert!(gov.e_core_pinned);
    }

    #[test]
    fn test_grid_calculation() {
        let highs = vec![100.0, 105.0, 110.0, 108.0, 112.0];
        let lows = vec![95.0, 96.0, 98.0, 97.0, 99.0];
        let grid = calculate_grid_levels(5, 4, &highs, &lows).expect("grid calculated");
        assert_eq!(grid.bottom, 95.0);
        assert_eq!(grid.top, 112.0);
        assert_eq!(grid.lower_mid, 95.0 + 17.0 * 0.25);
        assert_eq!(grid.upper_mid, 95.0 + 17.0 * 0.50);
        assert_eq!(grid.levels.len(), 4);
    }

    #[test]
    fn test_signals_generation() {
        let bars = make_test_bars(60);
        let params = StrategyParams { grid_lookback: 20, grid_intervals: 4, ..Default::default() };
        let signals = evaluate_signals(&bars, &params);
        assert!(!signals.is_empty());
        assert!(signals[0].grid.top > signals[0].grid.bottom);
    }

    #[test]
    fn test_risk_tracker_exits() {
        let mut tracker = RiskTracker::new(
            "US.ANT".to_string(),
            100.0,
            10.0,
            StrategyParams {
                take_profit_pct: 0.05,
                stop_loss_pct: 0.05,
                trailing_activation_pct: 0.02,
                trailing_stop_pct: 0.01,
                ..Default::default()
            },
        );

        // Before triggers
        assert_eq!(tracker.evaluate_intrabar_exit(101.0), None);
        assert!(!tracker.is_trailing_armed());

        // Price rises to 102.5 -> trailing arms!
        assert_eq!(tracker.evaluate_intrabar_exit(102.5), None);
        assert!(tracker.is_trailing_armed());
        assert_eq!(tracker.peak_price, 102.5);

        // Price falls 1% from 102.5 peak to 101.4 -> trailing stop triggers!
        assert_eq!(tracker.evaluate_intrabar_exit(101.4), Some("TRAILING_STOP"));
    }

    #[test]
    fn test_backtest_runner() {
        let bars = make_test_bars(120);
        let params = StrategyParams {
            grid_lookback: 20,
            grid_intervals: 4,
            take_profit_pct: 0.03,
            stop_loss_pct: 0.05,
            ..Default::default()
        };
        let res = run_backtest("US.ANT", 1, &bars, &params, 100_000.0, 0.95, tr_data::BACKTEST_SLIPPAGE_BPS, 0.0);
        assert_eq!(res.symbol, "US.ANT");
        assert!(res.ending_equity > 0.0);
    }

    #[test]
    fn test_backtest_entry_waits_for_next_candle_open() {
        let bars = make_test_bars(120);
        let params = StrategyParams {
            grid_lookback: 20,
            grid_intervals: 4,
            take_profit_pct: 0.03,
            stop_loss_pct: 0.05,
            ..Default::default()
        };
        let signals = evaluate_signals(&bars, &params);
        let res = run_backtest("US.ANT", 1, &bars, &params, 100_000.0, 0.95, 0.0, 0.0);
        if let Some(first_trade) = res.trades.first() {
            let entry_ts = first_trade.entry_time.parse::<i64>().unwrap();
            let entry_idx = bars.iter().position(|b| b.ts == entry_ts).unwrap();
            assert!(entry_idx > 0, "Entry must occur after the signal candle");
            let signal_idx = entry_idx - 1;
            assert!(signals.iter().any(|s| s.bar_time == bars[signal_idx].ts && s.long_signal));
            assert!((first_trade.entry_price - bars[entry_idx].open).abs() < 1e-6);
        }
    }

    #[test]
    fn test_accurate_win_rate_calculation() {
        let mut trades = Vec::new();
        // 7 winning trades (net > 0), 2 losing trades (net < 0), 1 breakeven trade (net == 0)
        for i in 0..7 {
            trades.push(Trade {
                entry_time: format!("{}", 1000 + i * 10),
                exit_time: format!("{}", 1005 + i * 10),
                entry_price: 100.0,
                exit_price: 105.0,
                qty: 10.0,
                gross_pnl: 50.0,
                costs: 10.0,
                net_pnl: 40.0,
                return_pct: 4.0,
                reason: "TAKE_PROFIT".into(),
                strategy_snapshot: None,
            });
        }
        for i in 0..2 {
            trades.push(Trade {
                entry_time: format!("{}", 2000 + i * 10),
                exit_time: format!("{}", 2005 + i * 10),
                entry_price: 100.0,
                exit_price: 95.0,
                qty: 10.0,
                gross_pnl: -50.0,
                costs: 10.0,
                net_pnl: -60.0,
                return_pct: -6.0,
                reason: "STOP_LOSS".into(),
                strategy_snapshot: None,
            });
        }
        trades.push(Trade {
            entry_time: "3000".into(),
            exit_time: "3005".into(),
            entry_price: 100.0,
            exit_price: 101.0,
            qty: 10.0,
            gross_pnl: 10.0,
            costs: 10.0,
            net_pnl: 0.0,
            return_pct: 0.0,
            reason: "BREAKDOWN".into(),
            strategy_snapshot: None,
        });

        let total_trades = trades.len();
        assert_eq!(total_trades, 10);
        let wins = trades.iter().filter(|t| t.net_pnl > 0.0).count();
        assert_eq!(wins, 7);
        let win_rate = (wins as f64 / total_trades as f64) * 100.0;
        assert_eq!(win_rate, 70.0);

        let gross_profit: f64 = trades.iter().filter(|t| t.net_pnl > 0.0).map(|t| t.net_pnl).sum();
        assert_eq!(gross_profit, 280.0);
        let gross_loss: f64 = trades.iter().filter(|t| t.net_pnl < 0.0).map(|t| t.net_pnl.abs()).sum();
        assert_eq!(gross_loss, 120.0);
        let profit_factor = gross_profit / gross_loss;
        assert!((profit_factor - 280.0 / 120.0).abs() < 1e-6);
    }

    #[test]
    fn test_promotion_gate() {
        let base = BacktestResult {
            symbol: "MRNA-USD".into(),
            interval: STRATEGY_INTERVALS[0],
            params: StrategyParams::default(),
            trades: vec![],
            total_return_pct: 1.5,
            win_rate: 60.0,
            profit_factor: 1.5,
            max_drawdown: 2.0,
            total_trades: 5,
            sharpe: 1.2,
            ending_equity: 101.5,
            funding_pnl: 0.0,
        };

        let mut candidate = base.clone();
        candidate.total_return_pct = 3.2;

        // Session and trade counts are informational for the rolling crypto run.
        let gate = evaluate_promotion_gate(&candidate, &base, 1);
        assert!(gate.allowed);

        // A profitable result is not deleted merely because this short window
        // currently contains no completed fill rows.
        let mut low_trades = candidate.clone();
        low_trades.total_trades = 0;
        let gate_low_trades = evaluate_promotion_gate(&low_trades, &base, 5);
        assert!(gate_low_trades.allowed);

        // A one-trade result remains eligible when return/drawdown qualify.
        let mut one_trade = candidate.clone();
        one_trade.total_trades = 1;
        let gate_one = evaluate_promotion_gate(&one_trade, &base, 1);
        assert!(gate_one.allowed);
        assert!(gate_one.beats_baseline);
    }

    #[test]
    fn test_market_session_lifecycle() {
        // Bybit BTCUSDT perpetuals trade 24x7: all timestamps are OpenSessionActive.
        let ts_off_session = 1791910800;
        let ts_mid_day = 1791936900;
        let ts_weekend = 1792198800;
        for ts in [ts_off_session, ts_mid_day, ts_weekend] {
            assert_eq!(get_market_session_phase(ts), MarketSessionPhase::OpenSessionActive);
        }
    }
}
