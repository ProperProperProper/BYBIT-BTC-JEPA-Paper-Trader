use std::path::PathBuf;
use tr_core::{Bar, Timeframe};
use tr_data::MarketData;
use tr_data::markets::Markets;
use tr_strategy::{
    DEFAULT_TESTING_BALANCE, PaperTradingBot, STRATEGY_INTERVALS, StrategyParams, load_symbol_strategy,
    load_trading_system, run_backtest,
};

const WATCHLIST: &[&str] = &["BTCUSDT"];

fn synthetic_1m_bars(count: usize, start_price: f64, step_drift: f64) -> Vec<Bar> {
    let base_ts: i64 = 1_760_000_000;
    let mut bars = Vec::with_capacity(count);
    let mut price = start_price;
    for i in 0..count {
        let wave =
            ((i as f64) * 0.17).sin() * (start_price * 0.008) + ((i as f64) * 0.43).cos() * (start_price * 0.004);
        let open = price.max(1.0);
        let close = (open + step_drift + wave).max(1.0);
        let high = open.max(close) * 1.003;
        let low = (open.min(close) * 0.997).max(0.5);
        bars.push(Bar {
            ts: base_ts + (i as i64) * 60,
            open,
            high,
            low,
            close,
            volume: 1_500.0 + ((i % 13) as f64) * 250.0,
        });
        price = close;
    }
    bars
}

fn resample_minute_bars(bars: &[Bar], interval_mins: usize) -> Vec<Bar> {
    if interval_mins <= 1 {
        return bars.to_vec();
    }
    let bucket_secs = (interval_mins as i64) * 60;
    let mut out: Vec<Bar> = Vec::new();
    for bar in bars {
        let bucket = (bar.ts / bucket_secs) * bucket_secs;
        match out.last_mut() {
            Some(last) if last.ts == bucket => {
                if bar.high > last.high {
                    last.high = bar.high;
                }
                if bar.low < last.low {
                    last.low = bar.low;
                }
                last.close = bar.close;
                last.volume += bar.volume;
            }
            _ => out.push(Bar {
                ts: bucket,
                open: bar.open,
                high: bar.high,
                low: bar.low,
                close: bar.close,
                volume: bar.volume,
            }),
        }
    }
    out
}

#[test]
fn bybit_catalog_rejects_non_btc_symbols() {
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let markets = Markets::new().expect("Markets::new");
    for bad in ["AU.CSL", "BHP.AX", "CBA AU Equity"] {
        let res = rt.block_on(markets.history(bad, Timeframe::M1, None, 10));
        assert!(res.is_err(), "Non-US security {bad} must be strictly rejected");
    }
}

#[test]
fn btc_paper_backtest_across_intervals() {
    assert!((DEFAULT_TESTING_BALANCE - 100.0).abs() < 1e-9);

    let bars_1m = synthetic_1m_bars(900, 250.0, 0.12);
    let params = StrategyParams::default();

    for interval in STRATEGY_INTERVALS {
        let bars = resample_minute_bars(&bars_1m, interval);
        assert!(!bars.is_empty(), "resampled {interval}m bars should not be empty");
        let result = run_backtest("BTCUSDT", interval, &bars, &params, DEFAULT_TESTING_BALANCE, 0.95, 2.0, 0.0);
        assert!(
            result.ending_equity.is_finite() && result.ending_equity > 0.0,
            "{interval}m backtest equity must stay finite and positive, got {}",
            result.ending_equity
        );
        let mut equity = DEFAULT_TESTING_BALANCE;
        for trade in &result.trades {
            assert!(
                trade.qty > 0.0 && trade.qty.is_finite(),
                "BTC paper lot sizing must stay positive and finite (got qty={})",
                trade.qty
            );
            assert!(
                ((trade.qty * 1000.0).round() - trade.qty * 1000.0).abs() < 1e-6,
                "BTC paper quantity must remain finite (got qty={})",
                trade.qty
            );
            assert!(
                trade.qty * trade.entry_price <= equity * tr_data::ISOLATED_LEVERAGE as f64 + 1e-6,
                "isolated-leverage backtest must not exceed available leveraged buying power (notional={}, equity={})",
                trade.qty * trade.entry_price,
                equity
            );
            equity += trade.net_pnl;
        }
    }
    // The original breakout requires a full causal warm-up and a qualifying
    // volatility/VWAP breakout; this fixture is an accounting smoke test, not
    // a promise that synthetic candles contain a trade.
}

#[test]
fn bybit_btc_paper_bot_loads_strategy_and_runs_optimization() {
    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("workspace root").to_path_buf();
    let strategies_root = workspace_root.join("strategies");

    for symbol in WATCHLIST {
        let loaded = load_symbol_strategy(&strategies_root, symbol)
            .unwrap_or_else(|e| panic!("missing strategy config for {symbol}: {e}"));
        assert!(
            STRATEGY_INTERVALS.contains(&loaded.interval),
            "strategy interval for {symbol} must be supported, got {}",
            loaded.interval
        );
    }

    let sys = load_trading_system(&workspace_root).expect("load trading_system.json");
    assert_eq!(sys.market, "BYBIT_LINEAR");
    assert!(!sys.minute_intervals.is_empty());
    for sym in WATCHLIST {
        assert!(sys.active_symbols.iter().any(|s| s == sym), "missing watchlist symbol {sym} in trading_system.json");
    }

    let tmp = std::env::temp_dir().join(format!(
        "bybit_btc_bot_test_{}",
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(1)
    ));
    let _ = std::fs::create_dir_all(&tmp);

    let mut bot = PaperTradingBot::new(tmp.clone());
    assert!(
        (bot.paper_balance - DEFAULT_TESTING_BALANCE).abs() < 1e-9,
        "paper bot must start with $100 USD balance, got {}",
        bot.paper_balance
    );
    assert!(
        (bot.total_super_balance - DEFAULT_TESTING_BALANCE).abs() < 1e-9,
        "paper bot total_super_balance must start at $100 USD, got {}",
        bot.total_super_balance
    );
    assert!(
        STRATEGY_INTERVALS.contains(&bot.active_interval),
        "bot active_interval must be supported, got {}",
        bot.active_interval
    );

    let bars_1m = synthetic_1m_bars(400, 253.0, 0.08);
    let bt = bot.run_backtest("BTCUSDT", &bars_1m, &StrategyParams::default());
    assert_eq!(bt.symbol, "BTCUSDT");
    assert!(bt.ending_equity.is_finite() && bt.ending_equity > 0.0);

    // Optimization must not manufacture a zero-trade result from synthetic
    // bars when the persistent causal decision history is absent. Real unattended
    // runs bootstrap the agent and retry on the next scheduled cycle.
    match bot.run_optimization("BTCUSDT", &bars_1m, 24) {
        Ok((opt_params, opt_res)) => {
            assert!(STRATEGY_INTERVALS.contains(&opt_res.interval));
            assert_eq!(opt_params.direction, tr_strategy::TradeDirection::Long);
        }
        Err(error) => {
            assert!(error.to_string().contains("decision history pending"), "unexpected optimization error: {error}")
        }
    }

    let _ = std::fs::remove_dir_all(&tmp);
}
