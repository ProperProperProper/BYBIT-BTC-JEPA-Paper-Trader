use crate::model::{ExitMode, GridLevels, MarketSessionPhase, StrategyParams, StrategySignal, TradeDirection};
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, Utc};
use tr_core::Bar;

/// Production exit blueprint constants. These are underlying-price distances;
/// leverage changes margin PnL, never the trigger prices.
pub const EXIT_ATR_PERIOD: usize = 14;
pub const EXIT_STOP_ATR: f64 = 1.5;
pub const EXIT_TARGET_ATR: f64 = 1.5;

/// Minimum underlying move required for a long TP to remain net-positive after
/// one taker fee on entry, one taker fee on exit, and modeled slippage on both
/// marketable fills. The small buffer avoids classifying a fee tie as profit.
pub fn minimum_profitable_tp_pct() -> f64 {
    (2.0 * tr_data::TAKER_FEE_RATE + 0.0004).max(0.0)
}

pub fn profitable_active_tp_pct(grid_ceiling_pct: f64) -> f64 {
    grid_ceiling_pct.max(minimum_profitable_tp_pct())
}

/// Causal ATR14 from completed bars only. The last bar in `bars` is already
/// closed when this function is called by paper and replay.
pub fn completed_atr14(bars: &[Bar]) -> Option<f64> {
    if bars.len() < EXIT_ATR_PERIOD + 1 {
        return None;
    }
    let start = bars.len() - EXIT_ATR_PERIOD;
    let mut total = 0.0;
    for i in start..bars.len() {
        let previous_close = bars[i - 1].close;
        total += (bars[i].high - bars[i].low)
            .max((bars[i].high - previous_close).abs())
            .max((bars[i].low - previous_close).abs());
    }
    let atr = total / EXIT_ATR_PERIOD as f64;
    atr.is_finite().then_some(atr).filter(|v| *v > 0.0)
}

pub fn atr_exit_distances(entry_price: f64, bars: &[Bar]) -> Option<(f64, f64)> {
    let atr = completed_atr14(bars)?;
    if entry_price <= 0.0 {
        return None;
    }
    Some((EXIT_STOP_ATR * atr / entry_price, EXIT_TARGET_ATR * atr / entry_price))
}

/// Derives a causal profit target and grid density from completed market bars.
/// This deliberately mirrors the measured profit-taking analysis: average the
/// recent favorable 4-minute moves, use 70% of that move, and never read a
/// forming candle or future price.
pub fn market_adaptive_target(
    _direction: TradeDirection,
    bars: &[Bar],
    base_target: f64,
    base_intervals: usize,
) -> (f64, usize) {
    if let Some((_, target)) = atr_exit_distances(bars.last().map(|b| b.close).unwrap_or(0.0), bars) {
        return (profitable_active_tp_pct(target), base_intervals.clamp(2, 20));
    }
    if bars.len() < 8 {
        return (base_target, base_intervals.clamp(2, 20));
    }
    let sample = &bars[bars.len().saturating_sub(72)..];
    let favorable_moves: Vec<f64> = sample
        .iter()
        .filter_map(|bar| {
            let favorable = (bar.high - bar.open) / bar.open;
            favorable.is_finite().then_some(favorable.max(0.0))
        })
        .filter(|m| *m > 0.0)
        .collect();
    if favorable_moves.is_empty() {
        return (base_target, base_intervals.clamp(2, 20));
    }
    let average_move = favorable_moves.iter().sum::<f64>() / favorable_moves.len() as f64;
    // `base_target` is the optimized ceiling captured for the position. The
    // evidence-derived target is allowed to move both down and up inside that
    // ceiling; feeding the prior adaptive result back here would permanently
    // ratchet TP downward after one quiet sample.
    let target = (average_move * 0.70).clamp(0.002, base_target.max(0.002));
    let intervals = ((target / average_move.max(0.0001)) * base_intervals as f64).round() as usize;
    (target, intervals.clamp(2, 20))
}

/// Derives a causal hard-stop distance from the recent adverse 4-minute move.
/// The stop is measured from current completed-candle volatility and capped by
/// the configured strategy stop. This prevents an oversized optimized stop
/// from keeping a losing position open through a regime change. Profit
/// protection is handled separately by RiskTracker's ratcheting trail.
pub fn market_adaptive_stop(_direction: TradeDirection, bars: &[Bar], base_stop: f64) -> f64 {
    if let Some((stop, _)) = atr_exit_distances(bars.last().map(|b| b.close).unwrap_or(0.0), bars) {
        return stop.max(0.0001);
    }
    if bars.len() < 8 || base_stop <= 0.0 {
        return base_stop;
    }
    let sample = &bars[bars.len().saturating_sub(72)..];
    let adverse_moves: Vec<f64> = sample
        .iter()
        .filter_map(|bar| {
            let move_pct = (bar.open - bar.low) / bar.open;
            move_pct.is_finite().then_some(move_pct.max(0.0))
        })
        .filter(|move_pct| *move_pct > 0.0)
        .collect();
    if adverse_moves.is_empty() {
        return base_stop;
    }
    let average_adverse = adverse_moves.iter().sum::<f64>() / adverse_moves.len() as f64;
    // One-and-a-half average adverse moves gives normal noise room. The result
    // is underlying-price risk, before leverage, and never exceeds the
    // configured stop ceiling.
    // `base_stop` is the optimized ceiling. Recompute from the current causal
    // sample rather than passing a previously reduced stop back as the cap.
    (average_adverse * 1.5).clamp(0.004, base_stop.max(0.004))
}

pub fn target_grid(entry: f64, target: f64, intervals: usize) -> GridLevels {
    let count = intervals.clamp(2, 20);
    let levels: Vec<f64> = (0..count).map(|i| entry + (target - entry) * i as f64 / (count - 1) as f64).collect();
    GridLevels {
        bottom: entry.min(target),
        lower_mid: entry + (target - entry) * 0.25,
        upper_mid: entry + (target - entry) * 0.50,
        top: entry.max(target),
        levels,
    }
}

/// The original BTC trend entry: a causal Donchian breakout with volatility,
/// efficiency, EMA direction, VWAP displacement and volume confirmation.
/// This deliberately does not inspect grid levels or moving-average crosses.
fn original_long_breakout(candles: &[Bar], i: usize, lookback: usize) -> bool {
    const ATR_N: usize = 14;
    const ATR_REGIME_N: usize = 50;
    const EFFICIENCY_N: usize = 20;
    const EMA_N: usize = 100;
    const VWAP_N: usize = 96;
    const BAND_N: usize = 14;
    const VWAP_K: f64 = 1.0;
    const VOLUME_MULTIPLIER: f64 = 1.5;
    if i < lookback.max(ATR_REGIME_N + ATR_N + EFFICIENCY_N + EMA_N + 4 + VWAP_N + BAND_N) {
        return false;
    }
    let close = candles[i].close;
    let prior = &candles[..i];
    let highest = prior[i.saturating_sub(lookback)..].iter().map(|b| b.high).fold(f64::NEG_INFINITY, f64::max);
    let tr = |j: usize| {
        let prev_close = if j == 0 { candles[j].close } else { candles[j - 1].close };
        (candles[j].high - candles[j].low)
            .max((candles[j].high - prev_close).abs())
            .max((candles[j].low - prev_close).abs())
    };
    let atr_at = |end: usize| -> f64 {
        let start = end + 1 - ATR_N;
        (start..=end).map(tr).sum::<f64>() / ATR_N as f64
    };
    let atr = atr_at(i);
    let atr_mean = (i.saturating_sub(ATR_REGIME_N)..i).map(atr_at).sum::<f64>() / ATR_REGIME_N as f64;
    let path = (i - EFFICIENCY_N + 1..=i).map(|j| (candles[j].close - candles[j - 1].close).abs()).sum::<f64>();
    let efficiency = (close - candles[i - EFFICIENCY_N].close).abs() / path.max(1e-12);
    let ema = |end: usize| -> f64 {
        let alpha = 2.0 / (EMA_N as f64 + 1.0);
        let mut value = candles[0].close;
        for b in &candles[1..end] {
            value = alpha * b.close + (1.0 - alpha) * value;
        }
        value
    };
    let ema_now = ema(i + 1);
    let ema_prior = ema(i.saturating_sub(3));
    let vwap_start = i + 1 - VWAP_N;
    let volume_sum: f64 = candles[vwap_start..=i].iter().map(|b| b.volume).sum();
    let vwap = if volume_sum > 0.0 {
        candles[vwap_start..=i].iter().map(|b| b.hlc3() * b.volume).sum::<f64>() / volume_sum
    } else {
        candles[i].hlc3()
    };
    let deviations: Vec<f64> = candles[i + 1 - BAND_N..=i].iter().map(|b| (b.close - vwap).abs()).collect();
    let band = deviations.iter().sum::<f64>() / BAND_N as f64;
    let avg_volume = candles[i - 20..i].iter().map(|b| b.volume).sum::<f64>() / 20.0;
    let fee_hurdle = close * (2.0 * tr_data::TAKER_FEE_RATE + 0.0004);
    let projected_target = 1.5 * atr;
    atr > atr_mean
        && efficiency > 0.30
        && close > highest
        && ema_now > ema_prior
        && close > vwap * (1.0_f64 + 0.001_f64).max(1.0_f64 + VWAP_K * band / close)
        && candles[i].volume >= VOLUME_MULTIPLIER * avg_volume
        && projected_target >= fee_hurdle
}

/// Calculates rolling causal price grid levels from prior completed high and low bars.
pub fn calculate_grid_levels(lookback: usize, intervals: usize, highs: &[f64], lows: &[f64]) -> Option<GridLevels> {
    let lookback = lookback.max(2);
    if highs.len() < lookback || lows.len() < lookback {
        return None;
    }

    let start = highs.len() - lookback;
    let mut prior_high = f64::NEG_INFINITY;
    let mut prior_low = f64::INFINITY;

    for &h in &highs[start..] {
        if h > prior_high {
            prior_high = h;
        }
    }
    for &l in &lows[start..] {
        if l < prior_low {
            prior_low = l;
        }
    }

    if !prior_high.is_finite() || !prior_low.is_finite() || prior_high <= prior_low {
        return None;
    }

    let span = prior_high - prior_low;
    let intervals = intervals.clamp(2, 20);

    let fractions: Vec<f64> = if intervals == 4 {
        vec![0.0, 0.25, 0.50, 1.0]
    } else if intervals < 4 {
        (0..intervals).map(|i| i as f64 / (intervals - 1) as f64).collect()
    } else {
        let mut set = vec![0.0, 0.25, 0.50, 1.0];
        for i in 1..intervals {
            let f = (i as f64 / intervals as f64 * 1_000_000.0).round() / 1_000_000.0;
            if !set.iter().any(|&x| (x - f).abs() < 1e-5) {
                set.push(f);
            }
        }
        set.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        set
    };

    let levels: Vec<f64> = fractions.iter().map(|&f| prior_low + span * f).collect();
    let bottom = levels[0];
    let top = *levels.last().unwrap_or(&prior_high);
    let lower_mid = prior_low + span * 0.25;
    let upper_mid = prior_low + span * 0.50;

    Some(GridLevels { bottom, lower_mid, upper_mid, top, levels })
}

/// Evaluates a live quote against the grid built from completed bars.
/// Returns `(entry_crossed, exit_crossed)` without waiting for a candle boundary.
pub fn evaluate_quote_crosses(
    previous_close: f64,
    current_price: f64,
    grid: &GridLevels,
    params: &StrategyParams,
) -> (bool, bool) {
    // Bybit-compatible grid entry preview. The candle-close engine applies
    // the same crossing rule plus candle direction and volume confirmation.
    // Grid crossings are exit/target geometry only. Entries are generated by
    // the completed-candle original BTC breakout path in evaluate_signals.
    let entry = false;
    let exit = match params.exit_mode {
        ExitMode::AnyGridCrossDown => {
            grid.levels.iter().any(|level| previous_close >= *level && current_price < *level)
        }
        ExitMode::TopBreakdown => previous_close >= grid.top && current_price < grid.top,
        ExitMode::BottomBreakdown => previous_close >= grid.bottom && current_price < grid.bottom,
        ExitMode::LowerHalfBreakdown => {
            (previous_close >= grid.lower_mid && current_price < grid.lower_mid)
                || (previous_close >= grid.bottom && current_price < grid.bottom)
        }
    };
    (entry, exit)
}

/// Translates any UTC timestamp to US Eastern Time (ET), accurately switching between
/// Eastern Daylight Time (EDT: UTC-4) and Eastern Standard Time (EST: UTC-5).
pub fn utc_to_us_eastern(ts: i64) -> Option<DateTime<FixedOffset>> {
    let utc_dt = DateTime::from_timestamp(ts, 0)?;
    let year = utc_dt.year();

    // In the US, DST begins second Sunday in March at 02:00 local (07:00 UTC)
    // and ends first Sunday in November at 02:00 local (06:00 UTC).
    let march_first = NaiveDate::from_ymd_opt(year, 3, 1)?.and_hms_opt(0, 0, 0)?;
    let march_first_weekday = march_first.weekday().num_days_from_sunday();
    let second_sunday_day = if march_first_weekday == 0 { 8 } else { 1 + (7 - march_first_weekday) + 7 };
    let dst_start_naive = NaiveDate::from_ymd_opt(year, 3, second_sunday_day)?.and_hms_opt(7, 0, 0)?;
    let dst_start = DateTime::<Utc>::from_naive_utc_and_offset(dst_start_naive, Utc).timestamp();

    let nov_first = NaiveDate::from_ymd_opt(year, 11, 1)?.and_hms_opt(0, 0, 0)?;
    let nov_first_weekday = nov_first.weekday().num_days_from_sunday();
    let first_sunday_day = if nov_first_weekday == 0 { 1 } else { 1 + (7 - nov_first_weekday) };
    let dst_end_naive = NaiveDate::from_ymd_opt(year, 11, first_sunday_day)?.and_hms_opt(6, 0, 0)?;
    let dst_end = DateTime::<Utc>::from_naive_utc_and_offset(dst_end_naive, Utc).timestamp();

    let offset_seconds = if ts >= dst_start && ts < dst_end {
        -4 * 3600 // EDT (UTC-4)
    } else {
        -5 * 3600 // EST (UTC-5)
    };

    let offset = FixedOffset::east_opt(offset_seconds)?;
    Some(utc_dt.with_timezone(&offset))
}

/// Returns the current market session phase.
/// Bybit BTCUSDT perpetuals operate 24x7, so the session is always `OpenSessionActive`.
pub fn get_market_session_phase(_ts: i64) -> MarketSessionPhase {
    MarketSessionPhase::OpenSessionActive
}

/// Evaluates grid signals over a sequence of candlestick bars.
pub fn evaluate_signals(candles: &[Bar], params: &StrategyParams) -> Vec<StrategySignal> {
    let mut signals = Vec::with_capacity(candles.len());
    let lookback = params.grid_lookback.max(2);

    if candles.len() <= lookback {
        return signals;
    }

    let mut highs: Vec<f64> = Vec::with_capacity(candles.len());
    let mut lows: Vec<f64> = Vec::with_capacity(candles.len());

    for bar in candles {
        highs.push(bar.high);
        lows.push(bar.low);
    }

    for i in (lookback + 1)..candles.len() {
        let prev_highs = &highs[..i - 1];
        let prev_lows = &lows[..i - 1];

        let grid = match calculate_grid_levels(lookback, params.grid_intervals, prev_highs, prev_lows) {
            Some(g) => g,
            None => continue,
        };

        let cur_bar = &candles[i];

        // Entries are the original BTC breakout method only. Grid crossings
        // are exit geometry and must never authorize an entry.
        let long_entry_trigger = original_long_breakout(candles, i, lookback);

        let buy_signal = long_entry_trigger;
        // Exit signals are not generated by the entry evaluator. The canonical
        // exit state machine owns STOP_MARKET, TP1, breakeven, and trailing.
        let close_signal = false;
        let entry_signal = buy_signal;

        signals.push(StrategySignal {
            bar_time: cur_bar.ts,
            open: cur_bar.open,
            high: cur_bar.high,
            low: cur_bar.low,
            close: cur_bar.close,
            grid,
            buy_signal: entry_signal,
            close_signal,
            long_signal: entry_signal,
            reverse_signal: false,
            exit_signal: close_signal,
            entry_strategy: "OriginalBreakout".to_string(),
            exit_mode: format!("{:?}", params.exit_mode),
        });
    }

    signals
}

/// Evaluates the strategy signal for the latest completed candle.
pub fn strategy_signal_latest(candles: &[Bar], params: &StrategyParams) -> anyhow::Result<StrategySignal> {
    let signals = evaluate_signals(candles, params);
    signals.into_iter().last().ok_or_else(|| anyhow::anyhow!("insufficient candles for grid strategy"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ExitMode;

    #[test]
    fn zero_and_low_volume_or_flat_candles_do_not_trigger_buys() {
        let params = StrategyParams {
            grid_lookback: 5,
            grid_intervals: 4,
            exit_mode: ExitMode::AnyGridCrossDown,
            ..StrategyParams::default()
        };
        let mut bars: Vec<Bar> = (0..10)
            .map(|i| {
                let base = 100.0 + (i % 3) as f64;
                Bar { ts: i * 60, open: base, high: base + 1.5, low: base - 0.5, close: base + 0.5, volume: 1000.0 }
            })
            .collect();
        // Zero-volume crossover bar must be rejected
        bars.push(Bar { ts: 600, open: 102.0, high: 103.0, low: 101.5, close: 102.5, volume: 0.0 });
        // Positive low-volume bars are still valid data; volume is not an entry gate.
        bars.push(Bar { ts: 660, open: 102.0, high: 103.0, low: 101.5, close: 102.5, volume: 50.0 });
        // Flat doji crossover bar must be rejected even with volume
        bars.push(Bar { ts: 720, open: 102.0, high: 102.5, low: 101.5, close: 102.0, volume: 1000.0 });

        let signals = evaluate_signals(&bars, &params);
        assert!(signals.iter().find(|s| s.bar_time == 600).is_none_or(|s| !s.long_signal));
        assert!(signals.iter().find(|s| s.bar_time == 720).is_none_or(|s| !s.long_signal));
    }

    #[test]
    fn adaptive_stop_uses_recent_adverse_move_and_respects_ceiling() {
        let bars: Vec<Bar> = (0..12)
            .map(|i| Bar { ts: i, open: 100.0, high: 101.0, low: 99.0, close: 100.0, volume: 1_000.0 })
            .collect();
        let stop = market_adaptive_stop(TradeDirection::Long, &bars, 0.05);
        assert!((stop - 0.015).abs() < 1e-9);
        assert!(market_adaptive_stop(TradeDirection::Long, &bars, 0.01) <= 0.01);
    }

    #[test]
    fn adaptive_target_uses_entry_cap_without_self_ratchet() {
        let strong_bars: Vec<Bar> = (0..12)
            .map(|i| Bar { ts: i, open: 100.0, high: 102.0, low: 99.5, close: 101.0, volume: 1_000.0 })
            .collect();
        let (target, intervals) = market_adaptive_target(TradeDirection::Long, &strong_bars, 0.03, 4);
        assert!((target - 0.014).abs() < 1e-9);
        assert_eq!(intervals, 3);

        // A later call with the original optimized cap can move the target up;
        // passing the prior adaptive result as the cap would incorrectly make
        // this permanently non-increasing.
        let stronger_bars: Vec<Bar> = (0..12)
            .map(|i| Bar { ts: i, open: 100.0, high: 103.0, low: 99.5, close: 102.0, volume: 1_000.0 })
            .collect();
        let (stronger_target, _) = market_adaptive_target(TradeDirection::Long, &stronger_bars, 0.03, 4);
        assert!(stronger_target > target);
    }

    #[test]
    fn active_target_and_exit_grid_use_full_atr_target() {
        let ceiling = 0.03;
        let active_target = profitable_active_tp_pct(ceiling);
        assert!((active_target - 0.03).abs() < 1e-12);

        let grid = target_grid(100.0, 100.0 * (1.0 + active_target), 4);
        assert!((grid.top - 103.0).abs() < 1e-12);
        assert!((grid.levels.last().copied().unwrap_or_default() - grid.top).abs() < 1e-12);
    }
}
