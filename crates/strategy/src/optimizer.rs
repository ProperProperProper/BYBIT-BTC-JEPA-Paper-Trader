use crate::backtest::{run_combined_backtest_range_with_intrabar, stitch_walk_forward_results};
use crate::jepa::JepaForecast;
use crate::model::{
    BacktestResult, DEFAULT_TESTING_BALANCE, EntryMode, ExitMode, PromotionGate, StrategyParams, TradeDirection,
};
use rand::Rng;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use tr_core::{Bar, Timeframe};

/// Aggregates canonical 1-minute bars into a higher minute interval.
pub fn aggregate_bars(bars_1m: &[Bar], interval_minutes: usize) -> Vec<Bar> {
    if bars_1m.is_empty() {
        return Vec::new();
    }
    if interval_minutes <= 1 {
        return bars_1m.to_vec();
    }

    let interval_sec = (interval_minutes as i64) * 60;
    let mut aggregated = Vec::new();

    let mut current_bucket: Option<i64> = None;
    let mut o = 0.0;
    let mut h = f64::NEG_INFINITY;
    let mut l = f64::INFINITY;
    let mut c = 0.0;
    let mut v = 0.0;

    for bar in bars_1m {
        let bucket = bar.ts - (bar.ts % interval_sec);

        match current_bucket {
            Some(b) if b == bucket => {
                h = h.max(bar.high);
                l = l.min(bar.low);
                c = bar.close;
                v += bar.volume;
            }
            Some(b) => {
                aggregated.push(Bar { ts: b, open: o, high: h, low: l, close: c, volume: v });
                current_bucket = Some(bucket);
                o = bar.open;
                h = bar.high;
                l = bar.low;
                c = bar.close;
                v = bar.volume;
            }
            None => {
                current_bucket = Some(bucket);
                o = bar.open;
                h = bar.high;
                l = bar.low;
                c = bar.close;
                v = bar.volume;
            }
        }
    }

    if let Some(b) = current_bucket {
        aggregated.push(Bar { ts: b, open: o, high: h, low: l, close: c, volume: v });
    }

    aggregated
}

/// The single BTCUSDT research/live timeframe, aggregated from canonical
/// 1-minute candles. Backtesting, optimization, and paper execution are all
/// deliberately locked to 4 minutes.
pub const STRATEGY_INTERVALS: [usize; 1] = [4];
// Four-minute BTCUSDT research bounds. The lower bound is one candle (the
// grid implementation enforces its two-candle warmup); the upper bounds cover
// the full 12-hour decision window without allowing multi-day stale context.
pub const GRID_LOOKBACK_MIN: usize = 1;
pub const GRID_LOOKBACK_MAX: usize = 180;
pub const GRID_INTERVALS_MIN: usize = 1;
pub const GRID_INTERVALS_MAX: usize = 60;
pub const SMA_PERIOD_MIN: usize = 1;
pub const SMA_PERIOD_MAX: usize = 90;

static OPTIMIZER_COMPLETED: AtomicUsize = AtomicUsize::new(0);
static OPTIMIZER_TOTAL: AtomicUsize = AtomicUsize::new(0);

pub fn reset_optimizer_progress(total: usize) {
    OPTIMIZER_COMPLETED.store(0, Ordering::Relaxed);
    OPTIMIZER_TOTAL.store(total, Ordering::Relaxed);
}

pub fn optimizer_progress() -> (usize, usize) {
    (OPTIMIZER_COMPLETED.load(Ordering::Relaxed), OPTIMIZER_TOTAL.load(Ordering::Relaxed))
}

pub(crate) fn record_optimizer_candidate() {
    OPTIMIZER_COMPLETED.fetch_add(1, Ordering::Relaxed);
}

/// Returns the only allowed optimization/live interval for BTCUSDT.
pub fn active_intervals_for_ts(ts: i64) -> &'static [usize] {
    let _ = ts;
    &STRATEGY_INTERVALS
}

/// Normalizes every legacy or user-provided interval to the single 4-minute strategy interval.
pub fn normalize_strategy_interval(interval: usize) -> usize {
    STRATEGY_INTERVALS
        .iter()
        .copied()
        .min_by_key(|candidate| candidate.abs_diff(interval))
        .unwrap_or(STRATEGY_INTERVALS[0])
}

/// Formats a strategy interval for display (`N` -> `"Nm"`).
pub fn format_interval_label(interval: usize) -> String {
    let iv = normalize_strategy_interval(interval);
    format!("{iv}m")
}

/// Maps a supported strategy interval to its persisted/chart timeframe key.
pub fn strategy_timeframe(interval: usize) -> Timeframe {
    let normalized = normalize_strategy_interval(interval);
    Timeframe::ALL.iter().copied().find(|tf| tf.minutes() as usize == normalized).unwrap_or(Timeframe::M1)
}

/// Merges two OHLCV bar series chronologically by timestamp, letting `overlay` overwrite matching bars.
pub fn merge_bar_series(base: &[Bar], overlay: &[Bar]) -> Vec<Bar> {
    let mut merged = base.to_vec();
    for bar in overlay {
        if let Some(existing) = merged.iter_mut().find(|b| b.ts == bar.ts) {
            *existing = *bar;
        } else {
            merged.push(*bar);
        }
    }
    merged.sort_by_key(|b| b.ts);
    merged
}

/// Resolves bars for `interval` strictly by aggregating the canonical 1-minute series.
pub fn resolve_interval_bars(bars_1m: &[Bar], _legacy_bars_1h: Option<&[Bar]>, interval: usize) -> Vec<Bar> {
    let iv = normalize_strategy_interval(interval);
    let mut bars = aggregate_bars(bars_1m, iv);
    // The newest bucket may still be forming. Paper execution removes it
    // before evaluating signals, so research/chart inputs must use the same
    // closed-candle view. Keeping this boundary here prevents an optimizer
    // from scoring information paper trading could not yet have observed.
    bars.pop();
    bars
}

/// Runs a research interval sweep across [`STRATEGY_INTERVALS`].
/// Distributes execution across multiple Apple Silicon E-cores using scoped parallel workers
/// with Darwin background QoS to prevent single-core hotspots, thermal throttling, and fan spin-up.
pub fn run_interval_sweep(
    symbol: &str,
    bars_1m: &[Bar],
    intervals: &[usize],
    params: &StrategyParams,
    capital: f64,
) -> Vec<BacktestResult> {
    run_interval_sweep_with_hourly(symbol, bars_1m, None, intervals, params, capital)
}

/// Runs a research interval sweep, aggregating every candidate from `bars_1m`.
pub fn run_interval_sweep_with_hourly(
    symbol: &str,
    bars_1m: &[Bar],
    _legacy_bars_1h: Option<&[Bar]>,
    intervals: &[usize],
    params: &StrategyParams,
    capital: f64,
) -> Vec<BacktestResult> {
    if intervals.is_empty() {
        return Vec::new();
    }

    let topo = crate::governor::detect_cpu_topology();
    // Distribute across available E-cores
    let num_workers = topo.e_cores.min(intervals.len()).max(1);
    let (thermal, _) = crate::governor::check_thermal_status();

    // Partition intervals across worker threads
    let chunks: Vec<Vec<usize>> = {
        let mut groups = vec![Vec::new(); num_workers];
        for (i, &intv) in intervals.iter().enumerate() {
            groups[i % num_workers].push(intv);
        }
        groups.into_iter().filter(|g| !g.is_empty()).collect()
    };

    let results = std::thread::scope(|s| {
        let mut handles = Vec::new();
        for group in chunks {
            handles.push(s.spawn(move || {
                // Direct each worker thread to Apple Silicon E-cores under Darwin background QoS
                crate::governor::apply_cooling_qos();

                let mut partial = Vec::new();
                for &raw_interval in &group {
                    let interval = normalize_strategy_interval(raw_interval);
                    let eval_bars = resolve_interval_bars(bars_1m, None, interval);
                    if eval_bars.len() < 120 {
                        continue;
                    }
                    let mask = crate::jepa::evaluate_jepa_causal_mask_for_direction(
                        &eval_bars,
                        matches!(params.direction, TradeDirection::Short),
                    );
                    let disabled = vec![false; eval_bars.len()];
                    let res = run_combined_backtest_range_with_intrabar(
                        symbol,
                        interval,
                        &eval_bars,
                        Some(bars_1m),
                        if matches!(params.direction, TradeDirection::Long) { params } else { params },
                        if matches!(params.direction, TradeDirection::Short) { params } else { params },
                        capital,
                        0.95,
                        tr_data::BACKTEST_SLIPPAGE_BPS,
                        0.0,
                        if matches!(params.direction, TradeDirection::Long) { &mask } else { &disabled },
                        if matches!(params.direction, TradeDirection::Short) { &mask } else { &disabled },
                        &vec![true; eval_bars.len()],
                        &vec![true; eval_bars.len()],
                        None,
                        None,
                        Some(params.direction),
                    );
                    partial.push(res);
                    crate::governor::pace_for_cooling(thermal);
                }
                partial
            }));
        }

        let mut all = Vec::new();
        for handle in handles {
            if let Ok(batch) = handle.join() {
                all.extend(batch);
            }
        }
        all
    });

    let mut sorted = results;
    // Sort descending by total return %
    sorted.sort_by(|a, b| b.total_return_pct.partial_cmp(&a.total_return_pct).unwrap_or(std::cmp::Ordering::Equal));
    sorted
}

/// Samples a percentage on a 0.2% (`0.002`) step grid within `[min_pct, max_pct]` inclusive.
fn sample_pct_step(rng: &mut impl Rng, min_pct: f64, max_pct: f64) -> f64 {
    let lo = (min_pct / 0.002).round().max(1.0) as usize;
    let hi = ((max_pct / 0.002).round() as usize).max(lo);
    (rng.random_range(lo..=hi) as f64 * 0.002 * 10_000.0).round() / 10_000.0
}

/// Generates randomized candidate parameter sets spanning full strategy bounds.
pub fn generate_candidates(count: usize, base: &StrategyParams) -> Vec<StrategyParams> {
    let mut rng = rand::rng();
    let mut candidates = Vec::with_capacity(count);
    let mut seen = HashSet::with_capacity(count);

    let entry_modes =
        [EntryMode::AnyGridCross, EntryMode::TopBreakout, EntryMode::UpperHalfCross, EntryMode::LowerHalfCross];

    let exit_modes =
        [ExitMode::AnyGridCrossDown, ExitMode::TopBreakdown, ExitMode::BottomBreakdown, ExitMode::LowerHalfBreakdown];

    let mut i = 0usize;
    while candidates.len() < count {
        let lookback = if rng.random_bool(0.40) {
            let offset: i32 = rng.random_range(-25..=25);
            (base.grid_lookback as i32 + offset).clamp(GRID_LOOKBACK_MIN as i32, GRID_LOOKBACK_MAX as i32) as usize
        } else {
            rng.random_range(GRID_LOOKBACK_MIN..=GRID_LOOKBACK_MAX)
        };
        let intervals = rng.random_range(GRID_INTERVALS_MIN..=GRID_INTERVALS_MAX);
        let entry_mode = entry_modes[rng.random_range(0..entry_modes.len())];
        let exit_mode = exit_modes[rng.random_range(0..exit_modes.len())];
        let trailing_act = sample_pct_step(&mut rng, 0.002, 0.100);
        let trailing_stop = sample_pct_step(&mut rng, 0.002, trailing_act.min(0.100));
        let take_profit = sample_pct_step(&mut rng, 0.004, 0.180) * TAKE_PROFIT_EXECUTION_FACTOR;
        let stop_loss = sample_pct_step(&mut rng, 0.004, 0.120);
        let vol_thresholds = [0.15, 0.25, 0.40, 0.60, 0.80, 1.00, 1.25, 1.50, 2.00];
        let min_rel_volume = vol_thresholds[rng.random_range(0..vol_thresholds.len())];
        let fast_sma_period = rng.random_range(SMA_PERIOD_MIN..SMA_PERIOD_MAX);
        let slow_sma_period = rng.random_range((fast_sma_period + 1)..=SMA_PERIOD_MAX);

        let candidate = StrategyParams {
            // Keep the randomized search balanced so every cycle tests both
            // directions instead of relying on a probabilistic split.
            direction: if i.is_multiple_of(2) { TradeDirection::Long } else { TradeDirection::Short },
            grid_lookback: lookback,
            grid_intervals: intervals,
            entry_mode,
            exit_mode,
            stop_loss_pct: stop_loss,
            take_profit_pct: take_profit,
            trailing_activation_pct: trailing_act,
            trailing_stop_pct: trailing_stop,
            min_rel_volume,
            fast_sma_period,
            slow_sma_period,
        };
        let key = serde_json::to_string(&candidate).unwrap_or_default();
        if seen.insert(key) {
            candidates.push(candidate);
        }
        i += 1;
    }

    candidates
}

/// A strategy may only become a paper winner when its measured drawdown is
/// strictly below this limit.
pub const MAX_PROMOTION_DRAWDOWN_PCT: f64 = 15.0;
/// Effective target discount applied before a searched candidate is tested.
pub const TAKE_PROFIT_EXECUTION_FACTOR: f64 = 0.70;

/// Shared winner gate used by optimization, promotion, ranking, and storage.
pub fn is_promotion_eligible(res: &BacktestResult) -> bool {
    res.total_return_pct > 0.0 && res.max_drawdown.is_finite() && res.max_drawdown < MAX_PROMOTION_DRAWDOWN_PCT
}

/// Selects the result that is allowed to qualify the active promotion.
/// Long-only mode deliberately ignores short and combined research outcomes;
/// those rows may still be persisted for audit compatibility.
pub fn is_active_promotion_eligible(
    long_result: &BacktestResult,
    short_result: &BacktestResult,
    combined_result: &BacktestResult,
) -> bool {
    if tr_data::LONG_ONLY {
        long_result.params.direction == TradeDirection::Long && is_promotion_eligible(long_result)
    } else {
        is_promotion_eligible(combined_result)
            && long_result.params.direction == TradeDirection::Long
            && short_result.params.direction == TradeDirection::Short
    }
}

/// Result of evaluating an instrument against Alpha Strategy quantitative requirements.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct QualificationResult {
    pub symbol: String,
    pub qualified: bool,
    pub reason: String,
    pub win_rate: f64,
    pub total_trades: usize,
    pub total_return_pct: f64,
    pub profit_factor: f64,
    pub max_drawdown_pct: f64,
}

/// Evaluates whether a backtest result satisfies the strict Alpha Strategy qualification requirements:
/// 1. Positive Net Return (> 0.0%)
/// 2. Maximum drawdown < 15.0%
///
/// Trade count is descriptive only for the rolling crypto window. It must not
/// delete or hide a profitable causal replay.
pub fn evaluate_alpha_strat_qualification(res: &BacktestResult) -> QualificationResult {
    if res.total_return_pct <= 0.0 {
        return QualificationResult {
            symbol: res.symbol.clone(),
            qualified: false,
            reason: format!("Culled: Net return {:+.2}% <= 0.0%", res.total_return_pct),
            win_rate: res.win_rate,
            total_trades: res.total_trades,
            total_return_pct: res.total_return_pct,
            profit_factor: res.profit_factor,
            max_drawdown_pct: res.max_drawdown,
        };
    }

    if !res.max_drawdown.is_finite() || res.max_drawdown >= MAX_PROMOTION_DRAWDOWN_PCT {
        return QualificationResult {
            symbol: res.symbol.clone(),
            qualified: false,
            reason: format!(
                "Culled: Max drawdown {:.2}% is not below {:.2}%",
                res.max_drawdown, MAX_PROMOTION_DRAWDOWN_PCT
            ),
            win_rate: res.win_rate,
            total_trades: res.total_trades,
            total_return_pct: res.total_return_pct,
            profit_factor: res.profit_factor,
            max_drawdown_pct: res.max_drawdown,
        };
    }

    QualificationResult {
        symbol: res.symbol.clone(),
        qualified: true,
        reason: format!(
            "Qualified: Return {:+.2}%, Max DD {:.2}% < {:.2}%, Trades: {}, Win Rate {:.1}%, PF: {:.2}",
            res.total_return_pct,
            res.max_drawdown,
            MAX_PROMOTION_DRAWDOWN_PCT,
            res.total_trades,
            res.win_rate,
            res.profit_factor
        ),
        win_rate: res.win_rate,
        total_trades: res.total_trades,
        total_return_pct: res.total_return_pct,
        profit_factor: res.profit_factor,
        max_drawdown_pct: res.max_drawdown,
    }
}

/// Evaluates if a backtest result qualifies for paper strategy promotion according to evidence gates.
pub fn evaluate_promotion_gate(
    candidate: &BacktestResult,
    baseline: &BacktestResult,
    completed_sessions: usize,
) -> PromotionGate {
    if candidate.total_return_pct <= 0.0 {
        return PromotionGate {
            allowed: false,
            reason: format!("net return is non-positive ({:.2}%)", candidate.total_return_pct),
            beats_baseline: false,
        };
    }

    if !candidate.max_drawdown.is_finite() || candidate.max_drawdown >= MAX_PROMOTION_DRAWDOWN_PCT {
        return PromotionGate {
            allowed: false,
            reason: format!(
                "max drawdown {:.2}% is not below {:.2}%",
                candidate.max_drawdown, MAX_PROMOTION_DRAWDOWN_PCT
            ),
            beats_baseline: false,
        };
    }

    let beats = candidate.total_return_pct > baseline.total_return_pct;
    if !beats {
        return PromotionGate {
            allowed: false,
            reason: format!(
                "candidate return ({:.2}%) does not beat active baseline ({:.2}%)",
                candidate.total_return_pct, baseline.total_return_pct
            ),
            beats_baseline: false,
        };
    }

    PromotionGate {
        allowed: true,
        reason: format!(
            "meets return/drawdown checks: {} sessions, {} trades, +{:.2}% return (beats baseline {:.2}%)",
            completed_sessions, candidate.total_trades, candidate.total_return_pct, baseline.total_return_pct
        ),
        beats_baseline: true,
    }
}

/// Generates candidate parameter sets biased by JEPA's latent regime (`direction`, `regime_surprise`,
/// `surprise_p90`, `confidence`) and seeded by persisted profitable local parameters plus local perturbations.
pub fn generate_jepa_informed_candidates(
    count: usize,
    base: &StrategyParams,
    jepa: Option<&JepaForecast>,
    local_seeds: &[StrategyParams],
) -> Vec<StrategyParams> {
    let mut rng = rand::rng();
    let mut out = Vec::with_capacity(count);
    let mut seen = HashSet::with_capacity(count);
    let target_long = count.div_ceil(2);
    let target_short = count / 2;
    let mut long_count = 0usize;
    let mut short_count = 0usize;

    // Warm starts must not consume the whole pool with one direction. Take
    // each direction independently, then fill any remaining quota randomly.
    for direction in [TradeDirection::Long, TradeDirection::Short] {
        let target = if matches!(direction, TradeDirection::Long) { target_long } else { target_short };
        for seed in local_seeds.iter().filter(|seed| seed.direction == direction).take(target) {
            let key = serde_json::to_string(seed).unwrap_or_default();
            if seen.insert(key) {
                out.push(seed.clone());
                if matches!(direction, TradeDirection::Long) {
                    long_count += 1;
                } else {
                    short_count += 1;
                }
            }
        }
    }
    let high_surprise = jepa.is_some_and(|j| j.regime_surprise > j.surprise_p90.max(0.08));
    let bullish = jepa.is_some_and(|j| j.direction == "BULLISH" && j.confidence >= 0.45);
    let bearish = jepa.is_some_and(|j| j.direction == "BEARISH" && j.confidence >= 0.45);

    let entry_modes = if bullish {
        [EntryMode::TopBreakout, EntryMode::UpperHalfCross, EntryMode::TopBreakout, EntryMode::AnyGridCross]
    } else if bearish {
        [EntryMode::LowerHalfCross, EntryMode::UpperHalfCross, EntryMode::TopBreakout, EntryMode::LowerHalfCross]
    } else {
        [EntryMode::AnyGridCross, EntryMode::TopBreakout, EntryMode::UpperHalfCross, EntryMode::LowerHalfCross]
    };
    let exit_modes =
        [ExitMode::AnyGridCrossDown, ExitMode::TopBreakdown, ExitMode::BottomBreakdown, ExitMode::LowerHalfBreakdown];

    while out.len() < count {
        let use_local_anchor = !local_seeds.is_empty() && rng.random_bool(0.45);
        let grid_lookback = if use_local_anchor {
            let anchor = &local_seeds[rng.random_range(0..local_seeds.len())];
            let offset: i32 = rng.random_range(-20..=20);
            (anchor.grid_lookback as i32 + offset).clamp(GRID_LOOKBACK_MIN as i32, GRID_LOOKBACK_MAX as i32) as usize
        } else if rng.random_bool(0.20) {
            let offset: i32 = rng.random_range(-20..=20);
            (base.grid_lookback as i32 + offset).clamp(GRID_LOOKBACK_MIN as i32, GRID_LOOKBACK_MAX as i32) as usize
        } else if high_surprise && rng.random_bool(0.50) {
            // Bias toward responsive grids under high surprise without censoring 46..=120
            rng.random_range(GRID_LOOKBACK_MIN..=45)
        } else {
            rng.random_range(GRID_LOOKBACK_MIN..=GRID_LOOKBACK_MAX)
        };

        // JEPA-biased risk sub-bands mixed with full legal exploration so no optimal tail is excluded
        let stop_loss_pct = if high_surprise && rng.random_bool(0.55) {
            sample_pct_step(&mut rng, 0.004, 0.040)
        } else {
            sample_pct_step(&mut rng, 0.004, 0.120)
        };
        let searched_take_profit_pct = if bullish && !high_surprise && rng.random_bool(0.55) {
            sample_pct_step(&mut rng, 0.014, 0.180)
        } else if (bearish || high_surprise) && rng.random_bool(0.55) {
            sample_pct_step(&mut rng, 0.004, 0.040)
        } else {
            sample_pct_step(&mut rng, 0.004, 0.180)
        };
        let take_profit_pct = searched_take_profit_pct * TAKE_PROFIT_EXECUTION_FACTOR;
        // Every candidate must have a live trailing stop.  A zero activation
        // candidate is not a valid BTC paper strategy and made optimizer output
        // incomparable with the execution engine.
        let trailing_activation_pct = if high_surprise && rng.random_bool(0.55) {
            sample_pct_step(&mut rng, 0.002, 0.030)
        } else {
            sample_pct_step(&mut rng, 0.002, 0.100)
        };
        let trailing_stop_pct = if high_surprise && rng.random_bool(0.55) {
            sample_pct_step(&mut rng, 0.002, 0.024)
        } else {
            sample_pct_step(&mut rng, 0.002, 0.100)
        };

        let vol_thresholds = [0.15, 0.25, 0.40, 0.60, 0.80, 1.00, 1.25, 1.50, 2.00];
        let min_rel_volume = vol_thresholds[rng.random_range(0..vol_thresholds.len())];
        let fast_sma_period = rng.random_range(SMA_PERIOD_MIN..SMA_PERIOD_MAX);
        let slow_sma_period = rng.random_range((fast_sma_period + 1)..=SMA_PERIOD_MAX);

        let direction = if long_count < target_long {
            TradeDirection::Long
        } else if short_count < target_short {
            TradeDirection::Short
        } else if long_count <= short_count {
            TradeDirection::Long
        } else {
            TradeDirection::Short
        };
        let candidate = StrategyParams {
            direction,
            grid_lookback,
            grid_intervals: rng.random_range(GRID_INTERVALS_MIN..=GRID_INTERVALS_MAX),
            entry_mode: entry_modes[rng.random_range(0..entry_modes.len())],
            exit_mode: exit_modes[rng.random_range(0..exit_modes.len())],
            stop_loss_pct,
            take_profit_pct,
            trailing_activation_pct,
            trailing_stop_pct,
            min_rel_volume,
            fast_sma_period,
            slow_sma_period,
        };
        let key = serde_json::to_string(&candidate).unwrap_or_default();
        if seen.insert(key) {
            out.push(candidate);
            if matches!(direction, TradeDirection::Long) {
                long_count += 1;
            } else {
                short_count += 1;
            }
        }
    }
    out
}

/// Generates and ranks candidate parameter sets by running causal JEPA-filtered backtests
/// over real `bars_1m` history for the target `interval`, using only local JEPA
/// regime information and persisted profitable strategy parameters.
pub fn generate_ranked_proposals(
    symbol: &str,
    bars_1m: &[Bar],
    interval: usize,
    base: &StrategyParams,
    count: usize,
) -> Vec<StrategyParams> {
    generate_ranked_proposals_with_dir(symbol, bars_1m, interval, base, count, None)
}

pub fn generate_ranked_proposals_with_dir(
    symbol: &str,
    bars_1m: &[Bar],
    interval: usize,
    base: &StrategyParams,
    count: usize,
    data_dir: Option<&std::path::Path>,
) -> Vec<StrategyParams> {
    generate_ranked_proposals_with_history(symbol, bars_1m, None, interval, base, count, data_dir)
}

/// Generates and ranks candidate parameter sets for a supported aggregate `interval`,
/// using only the canonical 1m history even when a legacy hourly argument is supplied.
pub fn generate_ranked_proposals_with_history(
    symbol: &str,
    bars_1m: &[Bar],
    bars_1h: Option<&[Bar]>,
    interval: usize,
    base: &StrategyParams,
    count: usize,
    data_dir: Option<&std::path::Path>,
) -> Vec<StrategyParams> {
    let iv = normalize_strategy_interval(interval);
    let eval_bars = resolve_interval_bars(bars_1m, bars_1h, iv);
    let fold_bounds: Vec<(usize, Option<usize>)> = if eval_bars.len() >= 75 {
        let pts = [30usize, 44, 58, 72, 86, 100].into_iter().map(|p| (eval_bars.len() * p) / 100).collect::<Vec<_>>();
        pts.windows(2).map(|w| (w[0], (w[1] < eval_bars.len()).then_some(w[1]))).collect()
    } else if eval_bars.len() >= 35 {
        vec![((eval_bars.len() * 65) / 100, None)]
    } else {
        Vec::new()
    };
    let train_slice = match fold_bounds.first() {
        Some((s, _)) => &eval_bars[..*s],
        None => &eval_bars,
    };
    let jepa = match (data_dir, fold_bounds.is_empty()) {
        (Some(dir), true) => crate::jepa::evaluate_jepa_with_dir(train_slice, Some(dir), symbol),
        _ => crate::jepa::evaluate_jepa(train_slice),
    };
    // `count` is the exact randomized evaluation budget requested by the caller.
    let local_seeds = data_dir
        .map(|d| {
            crate::storage::load_profitable_params(d, symbol, 512).into_iter().map(|s| s.params).collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let pool = generate_jepa_informed_candidates(count.max(32), base, jepa.as_ref(), &local_seeds);
    if eval_bars.len() < 10 {
        return pool.into_iter().take(count).collect();
    }
    let mut scored: Vec<(bool, f64, StrategyParams)> = pool
        .into_iter()
        .map(|cand| {
            let jepa_mask = crate::jepa::evaluate_jepa_causal_mask_for_direction(
                &eval_bars,
                matches!(cand.direction, TradeDirection::Short),
            );
            let ai_mask = vec![true; eval_bars.len()];
            let res = if !fold_bounds.is_empty() {
                let mut running_cap = DEFAULT_TESTING_BALANCE;
                let mut folds = Vec::with_capacity(fold_bounds.len());
                for &(start_idx, end_idx_opt) in &fold_bounds {
                    let start_ts = eval_bars[start_idx].ts;
                    let end_ts = end_idx_opt.map(|ei| eval_bars[ei].ts);
                    let disabled_mask = vec![false; eval_bars.len()];
                    let f = run_combined_backtest_range_with_intrabar(
                        symbol,
                        iv,
                        &eval_bars,
                        Some(bars_1m),
                        &cand,
                        &cand,
                        running_cap,
                        0.95,
                        tr_data::BACKTEST_SLIPPAGE_BPS,
                        0.0,
                        if matches!(cand.direction, TradeDirection::Long) { &jepa_mask } else { &disabled_mask },
                        if matches!(cand.direction, TradeDirection::Short) { &jepa_mask } else { &disabled_mask },
                        &ai_mask,
                        &ai_mask,
                        Some(start_ts),
                        end_ts,
                        Some(cand.direction),
                    );
                    running_cap = f.ending_equity.max(0.01);
                    folds.push(f);
                }
                stitch_walk_forward_results(symbol, iv, &cand, DEFAULT_TESTING_BALANCE, &folds)
            } else {
                let disabled_mask = vec![false; eval_bars.len()];
                run_combined_backtest_range_with_intrabar(
                    symbol,
                    iv,
                    &eval_bars,
                    Some(bars_1m),
                    &cand,
                    &cand,
                    DEFAULT_TESTING_BALANCE,
                    0.95,
                    tr_data::BACKTEST_SLIPPAGE_BPS,
                    0.0,
                    if matches!(cand.direction, TradeDirection::Long) { &jepa_mask } else { &disabled_mask },
                    if matches!(cand.direction, TradeDirection::Short) { &jepa_mask } else { &disabled_mask },
                    &ai_mask,
                    &ai_mask,
                    None,
                    None,
                    Some(cand.direction),
                )
            };
            let qualifies = is_promotion_eligible(&res);
            let score = if qualifies {
                // Highest PnL wins inside the hard drawdown gate. Drawdown is
                // only a deterministic tie-breaker.
                res.total_return_pct - res.max_drawdown * 1e-6
            } else {
                -1000.0
            };
            (qualifies, score, cand)
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)));
    scored.into_iter().take(count).map(|(_, _, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(direction: TradeDirection, return_pct: f64) -> BacktestResult {
        BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 4,
            params: StrategyParams { direction, ..Default::default() },
            trades: Vec::new(),
            total_return_pct: return_pct,
            win_rate: 50.0,
            profit_factor: 1.0,
            max_drawdown: 5.0,
            total_trades: 4,
            sharpe: 0.0,
            ending_equity: 100.0 + return_pct,
            funding_pnl: 0.0,
        }
    }

    #[test]
    fn long_only_active_promotion_ignores_short_and_combined_results() {
        let long = result(TradeDirection::Long, 1.0);
        let short = result(TradeDirection::Short, 100.0);
        let combined = result(TradeDirection::Long, -100.0);
        assert!(is_active_promotion_eligible(&long, &short, &combined));
    }

    #[test]
    fn evaluate_alpha_strat_qualification_preserves_drawdown_percentage() {
        let mut res = BacktestResult {
            symbol: "MRNA-USD".to_string(),
            interval: STRATEGY_INTERVALS[0],
            params: StrategyParams::default(),
            trades: Vec::new(),
            total_return_pct: 4.5,
            win_rate: 85.0,
            profit_factor: 2.2,
            max_drawdown: 1.75,
            total_trades: 6,
            sharpe: 1.8,
            ending_equity: 104.5,
            funding_pnl: 0.0,
        };

        let qualified = evaluate_alpha_strat_qualification(&res);
        assert!(qualified.qualified);
        assert!((qualified.max_drawdown_pct - 1.75).abs() < 1e-9);

        res.win_rate = 50.0;
        let lower_win_rate = evaluate_alpha_strat_qualification(&res);
        assert!(lower_win_rate.qualified, "win rate is informational, not a winner veto");
        assert!((lower_win_rate.max_drawdown_pct - 1.75).abs() < 1e-9);

        res.win_rate = 85.0;
        res.max_drawdown = MAX_PROMOTION_DRAWDOWN_PCT;
        let drawdown_boundary = evaluate_alpha_strat_qualification(&res);
        assert!(!drawdown_boundary.qualified, "15% drawdown is not below the winner limit");
    }

    #[test]
    fn jepa_candidates_cover_full_param_ranges_even_under_high_surprise() {
        let high_surprise_jepa = JepaForecast {
            direction: "BEARISH",
            predicted_return_score: -0.004,
            regime_surprise: 0.25,
            surprise_p90: 0.08,
            confidence: 0.72,
        };
        let base = StrategyParams::default();
        let candidates = generate_jepa_informed_candidates(512, &base, Some(&high_surprise_jepa), &[]);
        assert_eq!(candidates.len(), 512);
        assert!(candidates.iter().any(|c| c.grid_intervals >= 13 && c.grid_intervals <= GRID_INTERVALS_MAX));
        assert!(candidates.iter().any(|c| c.grid_intervals == 7 || c.grid_intervals == 9));
        assert!(candidates.iter().any(|c| c.grid_lookback > 45 && c.grid_lookback <= GRID_LOOKBACK_MAX));
        assert!(candidates.iter().any(|c| c.stop_loss_pct > 0.05 && c.stop_loss_pct <= 0.12));
        assert!(candidates.iter().any(|c| c.take_profit_pct > 0.08 && c.take_profit_pct <= 0.18));
        assert!(candidates.iter().any(|c| c.trailing_stop_pct > 0.0 && c.trailing_stop_pct <= 0.004));
        assert!(candidates.iter().any(|c| c.trailing_stop_pct > 0.04 && c.trailing_stop_pct <= 0.10));
        assert!(candidates.iter().any(|c| c.min_rel_volume <= 0.25));
        assert!(candidates.iter().any(|c| c.min_rel_volume >= 1.25));
        assert!(candidates.iter().all(|c| {
            (SMA_PERIOD_MIN..=SMA_PERIOD_MAX).contains(&c.fast_sma_period)
                && (SMA_PERIOD_MIN..=SMA_PERIOD_MAX).contains(&c.slow_sma_period)
                && c.fast_sma_period < c.slow_sma_period
        }));
    }

    #[test]
    fn randomized_candidates_are_unique_within_each_run() {
        let base = StrategyParams::default();
        let plain = generate_candidates(2_000, &base);
        let plain_keys: HashSet<String> = plain.iter().map(|p| serde_json::to_string(p).unwrap()).collect();
        assert_eq!(plain.len(), plain_keys.len());

        let informed = generate_jepa_informed_candidates(2_000, &base, None, &[]);
        let informed_keys: HashSet<String> = informed.iter().map(|p| serde_json::to_string(p).unwrap()).collect();
        assert_eq!(informed.len(), informed_keys.len());
    }

    #[test]
    fn ai_warm_starts_cannot_starve_short_candidates() {
        let base = StrategyParams::default();
        let long_seeds = (0..16)
            .map(|i| StrategyParams { grid_lookback: 5 + i, direction: TradeDirection::Long, ..base.clone() })
            .collect::<Vec<_>>();
        let candidates = generate_jepa_informed_candidates(16, &base, None, &long_seeds);
        assert_eq!(candidates.iter().filter(|p| p.direction == TradeDirection::Long).count(), 8);
        assert_eq!(candidates.iter().filter(|p| p.direction == TradeDirection::Short).count(), 8);
    }

    #[test]
    fn interval_schedule_is_continuous_for_crypto() {
        assert_eq!(active_intervals_for_ts(0), &STRATEGY_INTERVALS);
        assert_eq!(active_intervals_for_ts(chrono::Utc::now().timestamp()), &STRATEGY_INTERVALS);
    }

    #[test]
    fn research_bars_exclude_the_forming_aggregate_bucket() {
        let bars = (0..8)
            .map(|i| Bar::new(i * 60, 100.0 + i as f64, 101.0 + i as f64, 99.0 + i as f64, 100.5 + i as f64, 1.0))
            .collect::<Vec<_>>();
        let completed = resolve_interval_bars(&bars, None, 4);
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].ts, 0);
        assert_eq!(completed[0].close, 103.5);
    }
}
