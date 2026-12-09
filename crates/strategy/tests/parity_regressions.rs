//! Read-only parity regressions for the public strategy/backtest contracts.
//!
//! These tests deliberately do not reach into the paper bot's private state or
//! modify production behavior. They document the contracts that callers rely on.

use tr_core::Bar;
use tr_data::LONG_ONLY;
use tr_strategy::{
    STRATEGY_INTERVALS, StrategyParams, TradeDirection, aggregate_bars, generate_jepa_informed_candidates,
    resolve_interval_bars,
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
    assert!(candidates.iter().any(|p| p.direction == TradeDirection::Long));
    assert!(candidates.iter().any(|p| p.direction == TradeDirection::Short));
}
