//! Read-only parity regressions for the public strategy/backtest contracts.
//!
//! These tests deliberately do not reach into the paper bot's private state or
//! modify production behavior. They document the contracts that callers rely on.

use tr_core::Bar;
use tr_data::LONG_ONLY;
use tr_strategy::{
    BacktestResult, STRATEGY_INTERVALS, StrategyParams, TradeDirection, aggregate_bars,
    generate_jepa_informed_candidates, resolve_interval_bars, run_combined_backtest_range_with_intrabar,
    stitch_walk_forward_results,
};

#[test]
fn forming_aggregate_bucket_is_not_research_input() {
    let bars = (0..8)
        .map(|i| Bar::new(i * 60, 100.0 + i as f64, 101.0 + i as f64, 99.0 + i as f64, 100.5 + i as f64, 1.0))
        .collect::<Vec<_>>();
    let completed = resolve_interval_bars(&bars, None, 4);
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].ts, 0);
    assert_eq!(completed[0].close, 103.5);
    assert_eq!(aggregate_bars(&bars, 4).len(), 2, "raw aggregation may contain the forming bucket");
}

#[test]
fn current_long_only_promotion_contract_is_explicit() {
    assert!(LONG_ONLY, "paper execution is currently hard-configured long-only");
    assert_eq!(&STRATEGY_INTERVALS, &[4]);

    let base = StrategyParams::default();
    let candidates = generate_jepa_informed_candidates(64, &base, None, &[]);
    assert!(candidates.iter().all(|p| p.direction == TradeDirection::Long));
}

#[test]
fn optimizer_replay_does_not_apply_a_jepa_entry_veto() {
    let bars = (0..140)
        .map(|i| {
            let base = 100.0 + (i as f64 * 0.35) + ((i % 9) as f64 * 0.2);
            Bar::new(i * 60, base, base + 1.2, base - 0.4, base + 0.8, 1_000.0)
        })
        .collect::<Vec<_>>();
    let params = StrategyParams { grid_lookback: 10, grid_intervals: 4, ..Default::default() };
    let mask_true = vec![true; bars.len()];
    let mask_false = vec![false; bars.len()];
    let all_true = run_combined_backtest_range_with_intrabar(
        "BTCUSDT",
        4,
        &bars,
        None,
        &params,
        &params,
        100.0,
        0.95,
        0.0,
        0.0,
        &mask_true,
        &mask_true,
        &mask_true,
        &mask_true,
        None,
        None,
        Some(TradeDirection::Long),
    );
    let all_false = run_combined_backtest_range_with_intrabar(
        "BTCUSDT",
        4,
        &bars,
        None,
        &params,
        &params,
        100.0,
        0.95,
        0.0,
        0.0,
        &mask_false,
        &mask_false,
        &mask_false,
        &mask_false,
        None,
        None,
        Some(TradeDirection::Long),
    );
    assert_eq!(all_true.total_trades, all_false.total_trades);
    assert!((all_true.ending_equity - all_false.ending_equity).abs() < 1e-9);
    assert_eq!(all_true.trades.len(), all_false.trades.len());
}

#[test]
fn stitched_walk_forward_result_retains_fold_funding_pnl() {
    let params = StrategyParams::default();
    let fold = BacktestResult {
        symbol: "BTCUSDT".into(),
        interval: 4,
        params: params.clone(),
        trades: Vec::new(),
        total_return_pct: 2.0,
        win_rate: 0.0,
        profit_factor: 0.0,
        max_drawdown: 0.0,
        total_trades: 0,
        sharpe: 0.0,
        ending_equity: 102.0,
        funding_pnl: 2.0,
    };
    let stitched = stitch_walk_forward_results("BTCUSDT", 4, &params, 100.0, &[fold]);
    assert!((stitched.funding_pnl - 2.0).abs() < 1e-9);
    assert!((stitched.ending_equity - 102.0).abs() < 1e-9);
    assert!((stitched.total_return_pct - 2.0).abs() < 1e-9);
}
