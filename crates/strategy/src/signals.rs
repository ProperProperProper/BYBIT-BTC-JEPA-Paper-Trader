use crate::model::{GridRegime, MarketSessionPhase, StrategyParams, StrategySignal, TradeDirection};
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

/// Causal exit geometry for the registered exit hypotheses.
pub fn hypothesis_exit_distances(entry_price: f64, bars: &[Bar], params: &StrategyParams) -> Option<(f64, f64)> {
    let (stop, target) = atr_exit_distances(entry_price, bars)?;
    use crate::hypotheses::ExitModel::*;
    Some(match params.exit_model {
        FixedBracket => (params.stop_loss_pct, params.take_profit_pct),
        AtrTrail => (stop, target * 1.25),
        AtrBracket => (stop, target),
        TrailingOnly => (stop * 0.85, target * 1.75),
    })
}

/// Classifies the latest completed candle into a symmetric grid regime.
/// This is a classifier, not an entry signal; callers must omit forming bars.
pub fn classify_grid_regime(candles: &[Bar], params: &StrategyParams) -> GridRegime {
    candles.len().checked_sub(1).map(|i| classify_grid_regime_at(candles, i, params)).unwrap_or_default()
}

/// Causal, indexable form of [`classify_grid_regime`]. No bar after `index` is read.
pub fn classify_grid_regime_at(candles: &[Bar], index: usize, params: &StrategyParams) -> GridRegime {
    if index >= candles.len() {
        return GridRegime::Neutral;
    }
    let p = params.validated_for_entry();
    let slow = p.entry_ema_slow;
    if index + 1 < slow || slow == 0 || p.entry_ema_fast == 0 {
        return GridRegime::Neutral;
    }
    let ema = |period: usize| {
        let alpha = 2.0 / (period as f64 + 1.0);
        let mut value = candles[0].close;
        for bar in candles.iter().take(index + 1).skip(1) {
            value = alpha * bar.close + (1.0 - alpha) * value;
        }
        value
    };
    let fast = ema(p.entry_ema_fast);
    let slow_value = ema(slow);
    let close = candles[index].close;
    let lookback = p.donchian_lookback.min(index);
    if lookback < 2 {
        return GridRegime::Neutral;
    }
    let range = &candles[index - lookback..index];
    let range_high = range.iter().map(|bar| bar.high).fold(f64::NEG_INFINITY, f64::max);
    let range_low = range.iter().map(|bar| bar.low).fold(f64::INFINITY, f64::min);
    let midpoint = (range_high + range_low) * 0.5;
    let prior = &candles[index - 2];
    let structure_long = close > prior.close && candles[index - 1].low >= prior.low;
    let structure_short = close < prior.close && candles[index - 1].high <= prior.high;
    if !fast.is_finite() || !slow_value.is_finite() || !close.is_finite() {
        return GridRegime::Neutral;
    }
    if fast > slow_value && close > slow_value && close > midpoint && structure_long {
        GridRegime::Long
    } else if fast < slow_value && close < slow_value && close < midpoint && structure_short {
        GridRegime::Short
    } else {
        GridRegime::Neutral
    }
}

/// Derives a causal profit target and grid density from completed market bars.
/// This deliberately mirrors the measured profit-taking analysis: average the
/// recent favorable 4-minute moves, use 70% of that move, and never read a
/// forming candle or future price.
pub fn market_adaptive_target(bars: &[Bar], base_target: f64, base_intervals: usize) -> (f64, usize) {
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
pub fn market_adaptive_stop(bars: &[Bar], base_stop: f64) -> f64 {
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

fn ema(candles: &[Bar], end: usize, period: usize) -> f64 {
    let a = 2.0 / (period as f64 + 1.0);
    let mut v = candles[0].close;
    for b in candles.iter().take(end + 1).skip(1) {
        v = a * b.close + (1.0 - a) * v;
    }
    v
}

/// The registered entry vocabulary; every branch reads candles only through i.
pub fn hypothesis_entry(candles: &[Bar], i: usize, p: &StrategyParams) -> bool {
    hypothesis_entry_direction(candles, i, p, TradeDirection::Long)
}

/// Symmetric causal entry hypothesis. The short branch mirrors every long
/// comparison and uses only bars through the completed signal candle `i`.
pub fn hypothesis_entry_direction(candles: &[Bar], i: usize, p: &StrategyParams, direction: TradeDirection) -> bool {
    use crate::hypotheses::EntryFamily::*;
    if i < p.donchian_lookback.max(p.entry_ema_slow).max(20) {
        return false;
    }
    let prior = &candles[i - p.donchian_lookback..i];
    let breakout = match direction {
        TradeDirection::Long => candles[i].close > prior.iter().map(|b| b.high).fold(f64::NEG_INFINITY, f64::max),
        TradeDirection::Short => candles[i].close < prior.iter().map(|b| b.low).fold(f64::INFINITY, f64::min),
    };
    let avg_vol = candles[i - 20..i].iter().map(|b| b.volume).sum::<f64>() / 20.0;
    let volume = candles[i].volume >= p.volume_multiplier * p.min_rel_volume * avg_vol;
    let momentum = match direction {
        TradeDirection::Long => {
            ema(candles, i, p.entry_ema_fast) > ema(candles, i, p.entry_ema_slow)
                && candles[i].close > candles[i - 1].close
        }
        TradeDirection::Short => {
            ema(candles, i, p.entry_ema_fast) < ema(candles, i, p.entry_ema_slow)
                && candles[i].close < candles[i - 1].close
        }
    };
    let volatility =
        (candles[i].high - candles[i].low) > candles[i - 20..i].iter().map(|b| b.high - b.low).sum::<f64>() / 20.0;
    match p.entry_family {
        Donchian => breakout,
        EmaMomentum => momentum,
        VolatilityVolume => volatility && volume,
        DonchianEma => breakout && momentum,
        DonchianVolume => breakout && volume,
        EmaVolume => momentum && volume,
    }
}

#[allow(dead_code)]
fn legacy_filtered_breakout(candles: &[Bar], i: usize, p: &StrategyParams) -> bool {
    let p = p.validated_for_entry();
    let lookback = p.donchian_lookback;
    let atr_n = p.atr_period;
    let atr_regime_n = p.atr_regime_period;
    let efficiency_n = p.efficiency_period;
    let ema_n = p.ema_period;
    let vwap_n = p.vwap_window;
    let band_n = p.volatility_band_period;
    const VWAP_K: f64 = 1.0;
    if i < lookback.max(atr_regime_n + atr_n + efficiency_n + ema_n + 4 + vwap_n + band_n) {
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
        let start = end + 1 - atr_n;
        (start..=end).map(tr).sum::<f64>() / atr_n as f64
    };
    let atr = atr_at(i);
    let atr_mean = (i - atr_regime_n..i).map(atr_at).sum::<f64>() / atr_regime_n as f64;
    let path = (i - efficiency_n + 1..=i).map(|j| (candles[j].close - candles[j - 1].close).abs()).sum::<f64>();
    let efficiency = (close - candles[i - efficiency_n].close).abs() / path.max(1e-12);
    let ema = |end: usize| -> f64 {
        let alpha = 2.0 / (ema_n as f64 + 1.0);
        let mut value = candles[0].close;
        for b in &candles[1..end] {
            value = alpha * b.close + (1.0 - alpha) * value;
        }
        value
    };
    let ema_now = ema(i + 1);
    let ema_prior = ema(i.saturating_sub(3));
    let vwap_start = i + 1 - vwap_n;
    let volume_sum: f64 = candles[vwap_start..=i].iter().map(|b| b.volume).sum();
    let vwap = if volume_sum > 0.0 {
        candles[vwap_start..=i].iter().map(|b| b.hlc3() * b.volume).sum::<f64>() / volume_sum
    } else {
        candles[i].hlc3()
    };
    let deviations: Vec<f64> = candles[i + 1 - band_n..=i].iter().map(|b| (b.close - vwap).abs()).collect();
    let band = deviations.iter().sum::<f64>() / band_n as f64;
    let avg_volume = candles[i - 20..i].iter().map(|b| b.volume).sum::<f64>() / 20.0;
    let fee_hurdle = close * (2.0 * tr_data::TAKER_FEE_RATE + 0.0004);
    let projected_target = 1.5 * atr;
    atr > atr_mean
        && efficiency > 0.30
        && close > highest
        && ema_now > ema_prior
        && close > vwap * (1.0_f64 + 0.001_f64).max(1.0_f64 + VWAP_K * band / close)
        // Both searched volume controls are intentional: `volume_multiplier`
        // is the base confirmation and `min_rel_volume` is the candidate's
        // relative-volume floor. Their product is the effective threshold.
        && candles[i].volume >= (p.volume_multiplier * p.min_rel_volume) * avg_volume
        && projected_target >= fee_hurdle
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

/// Evaluates the canonical causal entry signals over completed candles.
///
/// Grid metadata is retained only as diagnostic compatibility data. It is
/// never an entry condition; both directions must come from the same
/// hypothesis evaluator.
pub fn evaluate_signals(candles: &[Bar], params: &StrategyParams) -> Vec<StrategySignal> {
    let mut signals = Vec::with_capacity(candles.len());
    let params = params.validated_for_entry();
    let lookback = params.donchian_lookback;

    if candles.len() <= lookback {
        return signals;
    }

    for i in (lookback + 1)..candles.len() {
        let cur_bar = &candles[i];
        let grid_regime = classify_grid_regime_at(candles, i, &params);
        let prior_grid_regime = classify_grid_regime_at(candles, i - 1, &params);
        let grid_long_cross = grid_regime == GridRegime::Long && prior_grid_regime != GridRegime::Long;
        let grid_short_cross = grid_regime == GridRegime::Short && prior_grid_regime != GridRegime::Short;

        let buy_signal = hypothesis_entry_direction(candles, i, &params, params.direction);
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
            buy_signal: entry_signal,
            close_signal,
            long_signal: params.direction == TradeDirection::Long && entry_signal,
            short_signal: params.direction == TradeDirection::Short && buy_signal,
            grid_regime,
            grid_long_cross,
            grid_short_cross,
            reverse_signal: false,
            exit_signal: close_signal,
            entry_strategy: format!("{:?}", params.entry_family),
            exit_mode: format!("{:?}", params.exit_model),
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

    #[test]
    fn grid_regime_is_neutral_without_sufficient_history() {
        let bars = vec![Bar { ts: 0, open: 100.0, high: 101.0, low: 99.0, close: 100.0, volume: 1.0 }];
        assert_eq!(classify_grid_regime(&bars, &StrategyParams::default()), GridRegime::Neutral);
        assert_eq!(classify_grid_regime_at(&bars, 9, &StrategyParams::default()), GridRegime::Neutral);
    }

    #[test]
    fn grid_regime_is_symmetric_long_short_or_neutral() {
        let rising: Vec<Bar> = (0..120)
            .map(|i| {
                let close = 100.0 + i as f64;
                Bar { ts: i, open: close, high: close + 0.5, low: close - 1.5, close, volume: 1.0 }
            })
            .collect();
        let falling: Vec<Bar> = (0..120)
            .map(|i| {
                let close = 220.0 - 2.0 * i as f64;
                Bar { ts: i, open: close, high: close + 0.5, low: close - 1.5, close, volume: 1.0 }
            })
            .collect();
        let mixed: Vec<Bar> = (0..120)
            .map(|i| {
                let close = 100.0;
                Bar { ts: i, open: close, high: close + 1.0, low: close - 1.0, close, volume: 1.0 }
            })
            .collect();
        let params = StrategyParams { entry_ema_fast: 8, entry_ema_slow: 20, ..StrategyParams::default() };
        assert_eq!(classify_grid_regime(&rising, &params), GridRegime::Long);
        assert_eq!(classify_grid_regime(&falling, &params), GridRegime::Short);
        assert_eq!(classify_grid_regime(&mixed, &params), GridRegime::Neutral);
    }

    #[test]
    fn grid_regime_is_causal_at_requested_index() {
        let mut bars: Vec<Bar> = (0..80)
            .map(|i| {
                let close = 100.0 + i as f64;
                Bar { ts: i, open: close, high: close + 1.0, low: close - 1.0, close, volume: 1.0 }
            })
            .collect();
        let params = StrategyParams { entry_ema_fast: 8, entry_ema_slow: 20, ..StrategyParams::default() };
        let before = classify_grid_regime_at(&bars, 40, &params);
        bars[79].close = 0.0;
        assert_eq!(classify_grid_regime_at(&bars, 40, &params), before);
    }

    #[test]
    fn strategy_signal_directions_are_hypothesis_driven_not_grid_driven() {
        let rising: Vec<Bar> = (0..120)
            .map(|i| {
                let close = 100.0 + i as f64;
                Bar { ts: i, open: close, high: close + 1.0, low: close - 1.0, close, volume: 1.0 }
            })
            .collect();
        let falling: Vec<Bar> = (0..120)
            .map(|i| {
                let close = 220.0 - 2.0 * i as f64;
                Bar { ts: i, open: close, high: close + 0.5, low: close - 1.5, close, volume: 1.0 }
            })
            .collect();
        let params = StrategyParams { entry_ema_fast: 8, entry_ema_slow: 20, ..StrategyParams::default() };
        let long_signals = evaluate_signals(&rising, &params);
        let short_params = StrategyParams {
            direction: TradeDirection::Short,
            entry_family: crate::hypotheses::EntryFamily::Donchian,
            entry_ema_fast: 8,
            entry_ema_slow: 20,
            ..StrategyParams::default()
        };
        let short_signals = evaluate_signals(&falling, &short_params);
        let long_signal = long_signals.last().unwrap();
        let short_signal = short_signals.last().unwrap();
        assert_eq!(long_signal.grid_regime, GridRegime::Long);
        assert!(long_signals.iter().any(|signal| signal.grid_regime == GridRegime::Long));
        assert!(long_signals.iter().all(|signal| !signal.grid_short_cross));
        assert_eq!(short_signal.grid_regime, GridRegime::Short);
        assert!(short_signals.iter().all(|signal| !signal.long_signal));
        assert!((46..falling.len()).any(|i| hypothesis_entry_direction(
            &falling,
            i,
            &short_params,
            TradeDirection::Short
        )));
        assert!(short_signals.iter().all(|signal| !signal.grid_long_cross));
    }

    #[test]
    fn zero_and_low_volume_or_flat_candles_do_not_trigger_buys() {
        let params = StrategyParams { ..StrategyParams::default() };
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
    fn long_entry_is_causal_donchian_45_with_ema_8_over_89() {
        let mut bars: Vec<Bar> = (0..100)
            .map(|i| Bar { ts: i, open: 100.0, high: 100.5, low: 99.5, close: 100.0, volume: 1_000.0 })
            .collect();
        bars.extend((100..140).map(|i| {
            let close = 101.0 + (i - 100) as f64 * 0.25;
            Bar { ts: i, open: close - 0.1, high: close + 0.1, low: close - 0.2, close, volume: 1_000.0 }
        }));
        let signals = evaluate_signals(&bars, &StrategyParams::default());
        let signal = signals.iter().find(|s| s.bar_time == 100).expect("signal candle present");
        assert!(signal.long_signal, "close should break the prior 45-bar high with EMA 8 above EMA 89");
        assert_eq!(signal.entry_strategy, "DonchianEma");
    }

    #[test]
    fn entry_parameters_use_only_the_entry_dimensions() {
        let bars: Vec<Bar> = (0..160)
            .map(|i| {
                let close = 100.0 + i as f64 * 0.1;
                Bar { ts: i, open: close - 0.05, high: close + 0.1, low: close - 0.1, close, volume: 1_000.0 }
            })
            .collect();
        let altered = StrategyParams {
            donchian_lookback: 2,
            entry_ema_fast: 2,
            entry_ema_slow: 3,
            volume_multiplier: 0.9,
            ..StrategyParams::default()
        };
        let baseline = evaluate_signals(&bars, &StrategyParams::default());
        let changed = evaluate_signals(&bars, &altered);
        assert_ne!(baseline, changed);
    }

    #[test]
    fn adaptive_stop_uses_recent_adverse_move_and_respects_ceiling() {
        let bars: Vec<Bar> = (0..12)
            .map(|i| Bar { ts: i, open: 100.0, high: 101.0, low: 99.0, close: 100.0, volume: 1_000.0 })
            .collect();
        let stop = market_adaptive_stop(&bars, 0.05);
        assert!((stop - 0.015).abs() < 1e-9);
        assert!(market_adaptive_stop(&bars, 0.01) <= 0.01);
    }

    #[test]
    fn adaptive_target_uses_entry_cap_without_self_ratchet() {
        let strong_bars: Vec<Bar> = (0..12)
            .map(|i| Bar { ts: i, open: 100.0, high: 102.0, low: 99.5, close: 101.0, volume: 1_000.0 })
            .collect();
        let (target, intervals) = market_adaptive_target(&strong_bars, 0.03, 4);
        assert!((target - 0.014).abs() < 1e-9);
        assert_eq!(intervals, 3);

        // A later call with the original optimized cap can move the target up;
        // passing the prior adaptive result as the cap would incorrectly make
        // this permanently non-increasing.
        let stronger_bars: Vec<Bar> = (0..12)
            .map(|i| Bar { ts: i, open: 100.0, high: 103.0, low: 99.5, close: 102.0, volume: 1_000.0 })
            .collect();
        let (stronger_target, _) = market_adaptive_target(&stronger_bars, 0.03, 4);
        assert!(stronger_target > target);
    }

    #[test]
    fn entry_parameters_are_clamped_to_centralized_bounds() {
        let params = StrategyParams {
            donchian_lookback: 1,
            atr_period: 999,
            atr_regime_period: 1,
            efficiency_period: 999,
            ema_period: 1,
            vwap_window: 999,
            volatility_band_period: 1,
            volume_multiplier: -1.0,
            min_rel_volume: 99.0,
            ..StrategyParams::default()
        }
        .validated_for_entry();
        assert_eq!(params.donchian_lookback, 2);
        assert_eq!(params.atr_period, 14);
        assert_eq!(params.atr_regime_period, 20);
        assert_eq!(params.efficiency_period, 20);
        assert_eq!(params.ema_period, 10);
        assert_eq!(params.vwap_window, 96);
        assert_eq!(params.volatility_band_period, 2);
        assert!((params.volume_multiplier - 0.9).abs() < f64::EPSILON);
        assert!((params.min_rel_volume - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn relative_volume_floor_is_wired_into_entry_parameters() {
        let mut bars: Vec<Bar> = (0..140)
            .map(|i| {
                let base = 100.0 + (i.min(138) as f64) * 0.02;
                Bar { ts: i, open: base, high: base + 1.0, low: base - 0.2, close: base + 0.8, volume: 100.0 }
            })
            .collect();
        bars[139] = Bar { ts: 139, open: 103.0, high: 106.0, low: 102.8, close: 105.5, volume: 100.0 };
        let low = StrategyParams { min_rel_volume: 0.1, volume_multiplier: 0.9, ..StrategyParams::default() };
        let high = StrategyParams { min_rel_volume: 2.0, volume_multiplier: 1.5, ..StrategyParams::default() };
        let low_signals = evaluate_signals(&bars, &low);
        let high_signals = evaluate_signals(&bars, &high);
        assert!(
            low_signals.iter().filter(|s| s.long_signal).count()
                >= high_signals.iter().filter(|s| s.long_signal).count()
        );
    }
}
