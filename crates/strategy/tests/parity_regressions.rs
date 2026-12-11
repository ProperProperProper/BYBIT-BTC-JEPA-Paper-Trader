//! Read-only parity regressions for the public strategy/backtest contracts.
//!
//! These tests deliberately do not reach into the paper bot's private state or
//! modify production behavior. They document the contracts that callers rely on.

use tr_core::Bar;
use tr_data::LONG_ONLY;
use tr_strategy::{
    BacktestResult, STRATEGY_INTERVALS, StrategyParams, TradeDirection, aggregate_bars,
    generate_technical_informed_candidates, resolve_interval_bars, run_backtest, run_backtest_range,
    stitch_walk_forward_results,
};
use tr_strategy::{evaluate_promotion_gate, registered_hypotheses, select_validated_hypothesis};

#[test]
fn execution_ledger_does_not_fabricate_quotes_or_drop_funding() {
    let result = BacktestResult {
        symbol: "BTCUSDT".into(),
        interval: 4,
        params: StrategyParams::default(),
        trades: vec![tr_strategy::Trade {
            entry_time: "1000".into(),
            exit_time: "1240".into(),
            entry_price: 100.0,
            exit_price: 101.0,
            qty: 1.0,
            gross_pnl: 1.0,
            costs: 0.1,
            net_pnl: 0.9,
            return_pct: 0.9,
            reason: "TAKE_PROFIT".into(),
            strategy_snapshot: None,
        }],
        total_return_pct: 0.9,
        win_rate: 1.0,
        profit_factor: 10.0,
        max_drawdown: 0.0,
        total_trades: 1,
        sharpe: 0.0,
        ending_equity: 100.9,
        funding_pnl: -0.25,
    };
    let rows = tr_strategy::execution_ledger(&result, 100.0);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].bid, None);
    assert_eq!(rows[0].ask, None);
    assert_eq!(rows[0].funding, -0.25);
    assert!(rows[0].funding_attributed);
    assert!((rows[0].balance - 100.65).abs() < 1e-9);
    assert!(!rows[0].quote_attributed);
}

#[test]
fn one_minute_integrity_rejects_off_grid_and_empty_scored_ranges() {
    let off_grid = tr_strategy::inspect_one_minute_source(&[60, 121], Some(0), Some(60), Some(180));
    assert!(!off_grid.valid);
    let empty_score = tr_strategy::inspect_one_minute_source(&[0, 60], Some(0), Some(60), Some(60));
    assert!(!empty_score.valid);
    let valid = tr_strategy::inspect_one_minute_source(&[0, 60, 120], Some(0), Some(60), Some(180));
    assert!(valid.valid);
    assert!(valid.timestamps_monotonic);
    assert!(valid.finite_timestamps);
}

#[test]
fn one_minute_integrity_rejects_unsorted_or_negative_timestamps() {
    let unsorted = tr_strategy::inspect_one_minute_source(&[0, 120, 60], Some(0), Some(60), Some(180));
    assert!(!unsorted.valid);
    assert!(!unsorted.timestamps_monotonic);

    let negative = tr_strategy::inspect_one_minute_source(&[-60, 0, 60], Some(-60), Some(0), Some(60));
    assert!(!negative.valid);
    assert!(!negative.finite_timestamps);
}

#[test]
fn validation_requires_the_documented_minimum_trade_sample() {
    assert_eq!(tr_strategy::MIN_BACKTEST_TRADES, 1);
    let candidate = BacktestResult {
        symbol: "BTCUSDT".into(),
        interval: 4,
        params: StrategyParams::default(),
        trades: vec![tr_strategy::Trade {
            entry_time: "1".into(),
            exit_time: "2".into(),
            entry_price: 100.0,
            exit_price: 101.0,
            qty: 1.0,
            gross_pnl: 1.0,
            costs: 0.0,
            net_pnl: 1.0,
            return_pct: 1.0,
            reason: "TAKE_PROFIT".into(),
            strategy_snapshot: None,
        }],
        total_return_pct: 10.0,
        win_rate: 100.0,
        profit_factor: 99.9,
        max_drawdown: 0.0,
        total_trades: 1,
        sharpe: 0.0,
        ending_equity: 110.0,
        funding_pnl: 0.0,
    };
    let baseline = BacktestResult { total_return_pct: 0.0, ..candidate.clone() };
    // The production rule is intentionally the JEPA-approved minimum:
    // one completed profitable trade and no losing trades.
    assert!(evaluate_promotion_gate(&candidate, &baseline, 1).allowed);
}

#[test]
fn legacy_interval_evidence_is_rejected_at_the_storage_boundary() {
    let mut result = BacktestResult {
        symbol: "BTCUSDT".into(),
        interval: 7,
        params: StrategyParams::default(),
        trades: vec![],
        total_return_pct: 0.0,
        win_rate: 0.0,
        profit_factor: 0.0,
        max_drawdown: 0.0,
        total_trades: 0,
        sharpe: 0.0,
        ending_equity: 100.0,
        funding_pnl: 0.0,
    };
    let root = std::env::temp_dir().join(format!("tr-strategy-legacy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    assert!(tr_strategy::storage::save_interval_evidence(&root, "BTCUSDT", &result).is_err());
    result.interval = 4;
    assert!(tr_strategy::storage::save_interval_evidence(&root, "BTCUSDT", &result).is_ok());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn interval_evidence_preserves_symbol_identity() {
    let result = BacktestResult {
        symbol: "ETHUSDT".into(),
        interval: 4,
        params: StrategyParams::default(),
        trades: vec![],
        total_return_pct: 1.0,
        win_rate: 100.0,
        profit_factor: 1.0,
        max_drawdown: 0.0,
        total_trades: 20,
        sharpe: 1.0,
        ending_equity: 101.0,
        funding_pnl: 0.0,
    };
    let root = std::env::temp_dir().join(format!("tr-strategy-symbol-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    tr_strategy::storage::save_interval_evidence(&root, "ETHUSDT", &result).unwrap();
    let conn = rusqlite::Connection::open(root.join("bars.sqlite3")).unwrap();
    let stored: String =
        conn.query_row("SELECT symbol FROM interval_evidence WHERE interval = 4", [], |row| row.get(0)).unwrap();
    assert_eq!(stored, "ETHUSDT");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn registered_hypotheses_require_out_of_sample_trade_count_and_improvement() {
    let hs = registered_hypotheses();
    assert!(hs.len() >= 6);
    let baseline = BacktestResult {
        symbol: "BTCUSDT".into(),
        interval: 4,
        params: StrategyParams::default(),
        trades: vec![],
        total_return_pct: 1.0,
        win_rate: 50.0,
        profit_factor: 1.2,
        max_drawdown: 5.0,
        total_trades: 20,
        sharpe: 1.0,
        ending_equity: 101.0,
        funding_pnl: 0.0,
    };
    let mut improved = baseline.clone();
    improved.total_return_pct = 2.0;
    assert_eq!(select_validated_hypothesis(&[(hs[0], improved.clone())], &baseline), Some(hs[0]));
    improved.total_trades = 19;
    assert_eq!(select_validated_hypothesis(&[(hs[0], improved)], &baseline), None);
}

#[test]
fn forming_aggregate_bucket_is_not_research_input() {
    let bars = (0..8)
        .map(|i| Bar::new(i * 60, 100.0 + i as f64, 101.0 + i as f64, 99.0 + i as f64, 100.5 + i as f64, 1.0))
        .collect::<Vec<_>>();
    let completed = resolve_interval_bars(&bars, None, 7);
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].ts, 0);
    assert_eq!(completed[0].close, 103.5);
    assert_eq!(aggregate_bars(&bars, 7).len(), 2, "raw aggregation may contain the forming bucket");
    assert_eq!(tr_strategy::normalize_strategy_interval(7), 4, "legacy intervals cannot become production evidence");
}

#[test]
fn interval_resolution_fails_closed_on_non_continuous_one_minute_source() {
    let complete = (0..8).map(|i| Bar::new(i * 60, 100.0, 101.0, 99.0, 100.5, 1.0)).collect::<Vec<_>>();
    assert!(!resolve_interval_bars(&complete, None, 4).is_empty());

    let mut missing = complete.clone();
    missing.remove(3);
    assert!(resolve_interval_bars(&missing, None, 4).is_empty());

    let mut duplicate = complete.clone();
    duplicate[4].ts = duplicate[3].ts;
    assert!(resolve_interval_bars(&duplicate, None, 4).is_empty());

    let mut invalid = complete;
    invalid[2].close = f64::NAN;
    assert!(resolve_interval_bars(&invalid, None, 4).is_empty());
}

#[test]
fn btc_replay_rejects_non_production_intervals() {
    let bars = (0..80).map(|i| Bar::new(i * 60, 100.0, 101.0, 99.0, 100.5, 1_000.0)).collect::<Vec<_>>();
    let result = run_backtest("BTCUSDT", 7, &bars, &StrategyParams::default(), 100.0, 0.95, 0.0, 0.0);
    assert_eq!(result.total_trades, 0);
    assert_eq!(result.ending_equity, 100.0);
}

#[test]
fn completed_signal_is_filled_only_on_the_next_candle() {
    let bars = (0..220)
        .map(|i| {
            let base = 100.0 + i as f64 * 0.3 + (i % 13) as f64 * 0.11;
            Bar::new(i * 240, base, base + 1.5, base - 0.4, base + 1.0, 2_000.0)
        })
        .collect::<Vec<_>>();
    let params = StrategyParams::default();
    let result = run_backtest("BTCUSDT", 4, &bars, &params, 100.0, 0.95, 0.0, 0.0);
    for trade in result.trades {
        let signal_time = trade
            .strategy_snapshot
            .expect("every fill must retain its causal signal")
            .signal_time
            .expect("signal timestamp must be persisted");
        let fill_time: i64 = trade.entry_time.parse().unwrap();
        assert_eq!(fill_time, signal_time + 240);
    }
}

#[test]
fn current_long_only_promotion_contract_is_explicit() {
    const { assert!(LONG_ONLY, "paper execution is currently hard-configured long-only") };
    assert_eq!(&STRATEGY_INTERVALS, &[4]);

    let base = StrategyParams::default();
    let candidates = generate_technical_informed_candidates(64, &base, None, &[]);
    assert!(candidates.iter().all(|p| p.direction == TradeDirection::Long));
}

#[test]
fn long_project_template_and_runtime_contract_are_long_only() {
    let template = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../strategies/US-BTCUSDT/paper.template.json"
    ))
    .expect("long paper template must be present");
    let json: serde_json::Value = serde_json::from_str(&template).expect("template must be valid JSON");
    assert_eq!(json["params"]["direction"], "long");
    assert_eq!(json["params"]["trading_mode"], "long_only");
    const { assert!(LONG_ONLY) };
    assert!(
        generate_technical_informed_candidates(128, &StrategyParams::default(), None, &[])
            .into_iter()
            .all(|params| params.direction == TradeDirection::Long)
    );
}

#[test]
fn optimizer_entry_mask_is_respected_without_changing_core_signal_logic() {
    let bars = (0..140)
        .map(|i| {
            let base = 100.0 + (i as f64 * 0.35) + ((i % 9) as f64 * 0.2);
            Bar::new(i * 60, base, base + 1.2, base - 0.4, base + 0.8, 1_000.0)
        })
        .collect::<Vec<_>>();
    let params = StrategyParams::default();
    let mask_true = vec![true; bars.len()];
    let mask_false = vec![false; bars.len()];
    let all_true = run_backtest_range("BTCUSDT", 4, &bars, &params, 100.0, 0.95, 0.0, 0.0, &mask_true, None, None);
    let all_false = run_backtest_range("BTCUSDT", 4, &bars, &params, 100.0, 0.95, 0.0, 0.0, &mask_false, None, None);
    assert!(all_true.total_trades > all_false.total_trades);
    assert!(all_true.ending_equity >= all_false.ending_equity);
    assert!(all_true.trades.len() > all_false.trades.len());
}

#[test]
fn zero_commission_uses_vip0_taker_fee_in_production_replay() {
    let bars = (0..180)
        .map(|i| {
            let base = 100.0 + i as f64 * 0.12 + (i % 11) as f64 * 0.17;
            Bar::new(i * 240, base, base + 1.4, base - 0.6, base + 0.9, 2_000.0)
        })
        .collect::<Vec<_>>();
    let params = StrategyParams::default();
    let implicit = run_backtest("BTCUSDT", 4, &bars, &params, 100.0, 0.95, 0.0, 0.0);
    let explicit = run_backtest("BTCUSDT", 4, &bars, &params, 100.0, 0.95, 0.0, tr_data::TAKER_FEE_RATE);
    assert_eq!(implicit.trades.len(), explicit.trades.len());
    assert!((implicit.ending_equity - explicit.ending_equity).abs() < 1e-9);
    assert!((implicit.total_return_pct - explicit.total_return_pct).abs() < 1e-9);
}

#[test]
fn canonical_replay_delegates_exactly_to_long_state_machine() {
    let bars = (0..180)
        .map(|i| {
            let base = 100.0 + i as f64 * 0.12 + (i % 11) as f64 * 0.17;
            Bar::new(i * 240, base, base + 1.4, base - 0.6, base + 0.9, 2_000.0)
        })
        .collect::<Vec<_>>();
    let params = StrategyParams::default();
    let mask = vec![true; bars.len()];
    let direct = run_backtest("BTCUSDT", 4, &bars, &params, 100.0, 0.95, 0.0, 0.0);
    let replay = run_backtest_range("BTCUSDT", 4, &bars, &params, 100.0, 0.95, 0.0, 0.0, &mask, None, None);
    assert_eq!(direct.total_trades, replay.total_trades);
    assert_eq!(direct.trades.len(), replay.trades.len());
    assert!((direct.ending_equity - replay.ending_equity).abs() < 1e-9);
    assert!((direct.total_return_pct - replay.total_return_pct).abs() < 1e-9);
    assert!(
        direct
            .trades
            .iter()
            .all(|trade| { trade.strategy_snapshot.as_ref().and_then(|snapshot| snapshot.signal_time).is_some() })
    );
}

#[test]
fn legacy_trade_signal_time_is_fail_closed_not_reconstructed() {
    let result = BacktestResult {
        symbol: "BTCUSDT".into(),
        interval: 4,
        params: StrategyParams::default(),
        trades: vec![tr_strategy::Trade {
            entry_time: "1240".into(),
            exit_time: "1300".into(),
            entry_price: 100.0,
            exit_price: 101.0,
            qty: 1.0,
            gross_pnl: 1.0,
            costs: 0.1,
            net_pnl: 0.9,
            return_pct: 0.9,
            reason: "TAKE_PROFIT".into(),
            strategy_snapshot: None,
        }],
        total_return_pct: 0.9,
        win_rate: 1.0,
        profit_factor: 10.0,
        max_drawdown: 0.0,
        total_trades: 1,
        sharpe: 0.0,
        ending_equity: 100.9,
        funding_pnl: 0.0,
    };
    let rows = tr_strategy::execution_ledger(&result, 100.0);
    assert_eq!(rows[0].signal_time, 0);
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

#[test]
fn backtest_closes_an_open_position_when_the_tail_has_no_new_signal() {
    let source = (0..100)
        .map(|i| {
            let base = 100.0 + (i as f64 * 0.25) + ((i % 7) as f64 * 0.6);
            Bar::new(i * 60, base, base + 0.9, base - 0.5, base + 0.4, 1_000.0)
        })
        .collect::<Vec<_>>();
    let params = StrategyParams::default();
    let Some(signal) = tr_strategy::evaluate_signals(&source, &params).into_iter().find(|signal| signal.long_signal)
    else {
        return;
    };
    let signal_idx = source.iter().position(|bar| bar.ts == signal.bar_time).unwrap();
    let mut bars = source[..=signal_idx].to_vec();
    let last_close = bars.last().unwrap().close;
    for _ in 0..5 {
        let ts = bars.last().unwrap().ts + 60;
        bars.push(Bar::new(ts, last_close, last_close + 0.05, last_close - 0.05, last_close, 1_000.0));
    }
    let result = run_backtest("BTCUSDT", 4, &bars, &params, 100.0, 0.95, 0.0, 0.0);
    assert_eq!(result.trades.last().map(|trade| trade.reason.as_str()), Some("END_OF_DATA"));
}

#[test]
fn source_integrity_fails_closed_on_duplicates_and_gaps() {
    let report = tr_strategy::inspect_one_minute_source(&[60, 120, 120, 300], Some(0), Some(120), Some(300));
    assert!(!report.valid);
    assert_eq!(report.duplicate_timestamps, vec![120]);
    assert_eq!(report.missing_minutes, vec![180, 240]);
    assert!(report.forming_bucket_excluded);
}

#[test]
fn source_integrity_accepts_continuous_one_minute_data() {
    let report = tr_strategy::inspect_one_minute_source(&[60, 120, 180, 240], None, Some(120), Some(240));
    assert!(report.valid);
    assert_eq!(report.interval_seconds, 60);
}

#[test]
fn source_integrity_rejects_invalid_ohlcv_rows_before_aggregation() {
    let bars = vec![
        Bar::new(0, 100.0, 101.0, 99.0, 100.5, 1_000.0),
        Bar::new(60, 100.0, 99.0, 101.0, 100.5, 1_000.0),
        Bar::new(120, f64::NAN, 101.0, 99.0, 100.5, 1_000.0),
    ];
    let report = tr_strategy::inspect_one_minute_bars(&bars, Some(0), Some(60), Some(180));
    assert!(!report.valid);
    assert_eq!(report.invalid_rows, vec![60, 120]);
}

#[test]
fn source_integrity_rejects_nonpositive_ohlcv_prices() {
    let bars = vec![Bar::new(0, 100.0, 101.0, 99.0, 100.5, 1_000.0), Bar::new(60, 100.0, 101.0, 99.0, -1.0, 1_000.0)];
    let report = tr_strategy::inspect_one_minute_bars(&bars, Some(0), Some(60), Some(120));
    assert!(!report.valid);
    assert_eq!(report.invalid_rows, vec![60]);
}
