//! Causal, local JEPA-style market-state representation and forecast.
//!
//! This module deliberately does not contain a neural-network or an external
//! model. It provides the useful part of JEPA for the strategy engine: encode
//! the state of completed candles into a bounded latent vector, predict future
//! latent states from the observed transition velocity, and expose uncertainty
//! and regime telemetry. The caller must invoke [`observe_completed`] only
//! after the newest candle has closed. No function in this module reads a
//! candle after the supplied observation index.

use crate::model::{BacktestResult, StrategyParams};
use tr_core::Bar;

/// Number of deterministic causal market-state features.
pub const FEATURE_COUNT: usize = 11;
const ATR_WINDOW: usize = 14;
const VOLUME_WINDOW: usize = 20;
const DONCHIAN_WINDOW: usize = 20;
const EFFICIENCY_WINDOW: usize = 10;
const EMA_FAST: usize = 8;
const EMA_SLOW: usize = 21;
const EPSILON: f64 = 1.0e-12;

/// A coarse state classification used for telemetry and bounded forecasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub enum JepaRegime {
    #[default]
    Unknown,
    Trend,
    Expansion,
    Compression,
    Chop,
}

/// A causal representation of the latest completed candle.
///
/// The vector order is stable for persistence and telemetry:
/// return, range/ATR, body/ATR, upper-wick/ATR, lower-wick/ATR,
/// close-location, volume z-score, prior-channel position, EMA spread/ATR,
/// session VWAP displacement/ATR, and Kaufman-style efficiency.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JepaFeatures {
    pub values: [f64; FEATURE_COUNT],
    pub regime: JepaRegime,
}

impl JepaFeatures {
    fn finite(self) -> bool {
        self.values.iter().all(|value| value.is_finite())
    }
}

/// One deterministic latent-state forecast horizon.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JepaHorizonForecast {
    pub horizon: u32,
    pub predicted_return: f64,
    pub probability_up: f64,
    pub probability_down: f64,
    pub expected_favorable_move: f64,
    pub expected_adverse_move: f64,
    pub uncertainty: f64,
}

/// The forecast made using information available at the latest completed bar.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct JepaForecast {
    pub regime: JepaRegime,
    pub uncertainty: f64,
    pub horizons: [JepaHorizonForecast; 3],
}

/// Persisted causal JEPA state.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JepaState {
    pub samples: u64,
    pub mean_error: f64,
    pub regime_bias: f64,
    /// Legacy four-value transition retained for persisted-state compatibility.
    /// It is not used as a source of future information.
    #[serde(default)]
    last_embedding: Option<[f64; 4]>,
    /// Latest causal feature vector, calculated from a completed prefix only.
    #[serde(default)]
    last_features: Option<[f64; FEATURE_COUNT]>,
    /// Exponentially smoothed feature transition velocity.
    #[serde(default)]
    velocity: [f64; FEATURE_COUNT],
    /// Last accepted completed candle timestamp. Duplicate/revised timestamps
    /// are rejected so a forming candle cannot overwrite learned state.
    #[serde(default)]
    last_ts: Option<i64>,
    #[serde(default)]
    last_regime: JepaRegime,
    #[serde(default)]
    last_forecast: Option<JepaForecast>,
    /// Bounded completed-candle context used when legacy callers provide one
    /// transition at a time. This keeps the compatibility API fully wired to
    /// the same prefix-based feature encoder without unbounded persistence.
    #[serde(default)]
    recent_candles: Vec<Bar>,
}

impl Default for JepaState {
    fn default() -> Self {
        Self {
            samples: 0,
            mean_error: 0.0,
            regime_bias: 0.0,
            last_embedding: None,
            last_features: None,
            velocity: [0.0; FEATURE_COUNT],
            last_ts: None,
            last_regime: JepaRegime::Unknown,
            last_forecast: None,
            recent_candles: Vec::new(),
        }
    }
}

fn valid_bar(bar: &Bar) -> bool {
    [bar.open, bar.high, bar.low, bar.close, bar.volume].iter().all(|value| value.is_finite())
        && bar.open > 0.0
        && bar.high > 0.0
        && bar.low > 0.0
        && bar.close > 0.0
        && bar.high >= bar.low
        && bar.volume >= 0.0
}

fn valid_prefix(candles: &[Bar]) -> bool {
    candles.windows(2).all(|window| window[0].ts < window[1].ts) && candles.iter().all(valid_bar)
}

fn true_range(previous: &Bar, current: &Bar) -> f64 {
    (current.high - current.low).max((current.high - previous.close).abs()).max((current.low - previous.close).abs())
}

fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
    let mut count = 0usize;
    let mut total = 0.0;
    for value in values {
        if !value.is_finite() {
            return None;
        }
        total += value;
        count += 1;
    }
    (count > 0).then_some(total / count as f64)
}

fn standard_deviation(values: &[f64], average: f64) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let variance = values.iter().map(|value| (value - average).powi(2)).sum::<f64>() / values.len() as f64;
    variance.max(0.0).sqrt()
}

fn ema(closes: impl Iterator<Item = f64>, period: usize) -> Option<f64> {
    let values: Vec<f64> = closes.collect();
    let first = *values.first()?;
    let alpha = 2.0 / (period.max(1) as f64 + 1.0);
    Some(values.into_iter().skip(1).fold(first, |previous, close| alpha * close + (1.0 - alpha) * previous))
}

fn session_vwap(candles: &[Bar], latest: &Bar) -> Option<f64> {
    let session = latest.ts.div_euclid(86_400);
    let mut weighted = 0.0;
    let mut volume = 0.0;
    for candle in candles.iter().filter(|candle| candle.ts.div_euclid(86_400) == session) {
        let typical = candle.hlc3();
        if !typical.is_finite() || typical <= 0.0 {
            return None;
        }
        weighted += typical * candle.volume;
        volume += candle.volume;
    }
    (volume > EPSILON).then_some(weighted / volume)
}

fn classify(values: &[f64; FEATURE_COUNT]) -> JepaRegime {
    let range = values[1];
    let efficiency = values[10];
    let trend = values[8].abs();
    if range >= 1.5 {
        JepaRegime::Expansion
    } else if range <= 0.65 {
        JepaRegime::Compression
    } else if efficiency >= 0.35 && trend >= 0.15 {
        JepaRegime::Trend
    } else {
        JepaRegime::Chop
    }
}

/// Compute the latest feature vector using only `candles[..=index]`.
///
/// This index-taking API is intentional: callers processing a replay can make
/// the causal boundary explicit, and later candles cannot accidentally enter a
/// rolling calculation. At least two completed bars are required.
pub fn features_at(candles: &[Bar], index: usize) -> Option<JepaFeatures> {
    let prefix = candles.get(..=index)?;
    if prefix.len() < 2 || !valid_prefix(prefix) {
        return None;
    }
    let current = prefix.last()?;
    let previous = prefix.get(prefix.len() - 2)?;
    let ranges: Vec<f64> =
        prefix.windows(2).rev().take(ATR_WINDOW).map(|window| true_range(&window[0], &window[1])).collect();
    let atr = mean(ranges.iter().copied())?.max(EPSILON);
    let candle_range = (current.high - current.low).max(0.0);
    let body = (current.close - current.open).abs();
    let upper_wick = (current.high - current.open.max(current.close)).max(0.0);
    let lower_wick = (current.open.min(current.close) - current.low).max(0.0);
    let close_location = ((current.close - current.low) / candle_range.max(EPSILON)).clamp(0.0, 1.0);

    let prior_volumes: Vec<f64> = prefix.iter().rev().skip(1).take(VOLUME_WINDOW).map(|bar| bar.volume).collect();
    let volume_average = mean(prior_volumes.iter().copied()).unwrap_or(current.volume);
    let volume_stddev = standard_deviation(&prior_volumes, volume_average);
    let volume_zscore = if volume_stddev > EPSILON {
        (current.volume - volume_average) / volume_stddev
    } else if current.volume > volume_average {
        1.0
    } else if current.volume < volume_average {
        -1.0
    } else {
        0.0
    };

    // The channel explicitly excludes the current candle's high and low.
    let prior_channel =
        prefix.iter().rev().skip(1).take(DONCHIAN_WINDOW).fold(None, |bounds: Option<(f64, f64)>, candle| {
            Some(match bounds {
                Some((high, low)) => (high.max(candle.high), low.min(candle.low)),
                None => (candle.high, candle.low),
            })
        })?;
    let channel_width = (prior_channel.0 - prior_channel.1).max(EPSILON);
    let channel_position = ((current.close - prior_channel.1) / channel_width).clamp(-2.0, 2.0);

    let fast_ema = ema(prefix.iter().map(|bar| bar.close), EMA_FAST)?;
    let slow_ema = ema(prefix.iter().map(|bar| bar.close), EMA_SLOW)?;
    let ema_spread = (fast_ema - slow_ema) / atr;

    let efficiency_values: Vec<f64> = prefix
        .windows(2)
        .rev()
        .take(EFFICIENCY_WINDOW)
        .map(|window| (window[1].close - window[0].close).abs())
        .collect();
    let path = efficiency_values.iter().sum::<f64>();
    let net_move = prefix
        .get(prefix.len().saturating_sub(EFFICIENCY_WINDOW + 1))
        .map(|start| (current.close - start.close).abs())
        .unwrap_or(0.0);
    let efficiency = if path > EPSILON { (net_move / path).clamp(0.0, 1.0) } else { 0.0 };

    let vwap = session_vwap(prefix, current)?;
    let values = [
        (current.close / previous.close.max(EPSILON)).ln().clamp(-1.0, 1.0),
        (candle_range / atr).clamp(0.0, 8.0),
        (body / atr).clamp(0.0, 8.0),
        (upper_wick / atr).clamp(0.0, 8.0),
        (lower_wick / atr).clamp(0.0, 8.0),
        close_location,
        volume_zscore.clamp(-8.0, 8.0),
        channel_position,
        ema_spread.clamp(-8.0, 8.0),
        ((current.close - vwap) / atr).clamp(-8.0, 8.0),
        efficiency,
    ];
    let features = JepaFeatures { values, regime: classify(&values) };
    features.finite().then_some(features)
}

/// Compute features from a slice whose last item is a completed candle.
pub fn completed_features(candles: &[Bar]) -> Option<JepaFeatures> {
    candles.len().checked_sub(1).and_then(|index| features_at(candles, index))
}

fn forecast_for(state: &JepaState) -> Option<JepaForecast> {
    let latest = state.last_features?;
    let uncertainty = (state.mean_error + 0.0001).clamp(0.0001, 8.0);
    let horizons = [1_u32, 3, 6].map(|horizon| {
        let h = horizon as f64;
        let predicted_return = (latest[0] + state.velocity[0] * h).clamp(-1.0, 1.0);
        let score = (predicted_return / uncertainty).clamp(-12.0, 12.0);
        let probability_up = (1.0 / (1.0 + (-score).exp())).clamp(0.0, 1.0);
        let probability_down = 1.0 - probability_up;
        let expected_favorable_move = predicted_return.max(0.0);
        let expected_adverse_move = (-predicted_return).max(0.0);
        JepaHorizonForecast {
            horizon,
            predicted_return,
            probability_up,
            probability_down,
            expected_favorable_move,
            expected_adverse_move,
            uncertainty,
        }
    });
    Some(JepaForecast { regime: state.last_regime, uncertainty, horizons })
}

/// Return the latest forecast without observing another candle.
pub fn forecast(state: &JepaState) -> Option<JepaForecast> {
    state.last_forecast.or_else(|| forecast_for(state))
}

/// Observe one completed-candle prefix and update the causal latent predictor.
///
/// The newest candle is the decision boundary. The function rejects duplicate
/// or out-of-order timestamps, so a forming-bar update cannot silently replace
/// a previously observed completed candle. Forecasts are produced only for
/// future horizons and never use future labels.
pub fn observe_completed(state: &mut JepaState, candles: &[Bar]) -> bool {
    let Some(current) = candles.last() else { return false };
    let Some(features) = completed_features(candles) else { return false };
    if state.last_ts.is_some_and(|last_ts| current.ts <= last_ts) {
        return false;
    }

    if let Some(previous) = state.last_features {
        let predicted: [f64; FEATURE_COUNT] = std::array::from_fn(|index| previous[index] + state.velocity[index]);
        let error =
            predicted.iter().zip(features.values).map(|(prediction, actual)| (prediction - actual).abs()).sum::<f64>()
                / FEATURE_COUNT as f64;
        let delta: [f64; FEATURE_COUNT] = std::array::from_fn(|index| features.values[index] - previous[index]);
        let alpha = 0.20;
        for index in 0..FEATURE_COUNT {
            state.velocity[index] =
                (state.velocity[index] + alpha * (delta[index] - state.velocity[index])).clamp(-4.0, 4.0);
        }
        let n = state.samples as f64 + 1.0;
        state.mean_error += (error - state.mean_error) / n;
        state.regime_bias += ((features.values[0] - previous[0]) - state.regime_bias) / n;
        state.samples += 1;
    }
    state.last_features = Some(features.values);
    state.last_regime = features.regime;
    state.last_ts = Some(current.ts);
    state.last_forecast = forecast_for(state);
    state.recent_candles = candles.iter().rev().take(64).copied().collect();
    state.recent_candles.reverse();
    true
}

fn embedding(prev: &Bar, bar: &Bar) -> Option<[f64; 4]> {
    // Compatibility transition used by the original observer API. It is
    // still causal: only the two supplied completed bars are read.
    if prev.ts >= bar.ts
        || ![
            prev.open,
            prev.high,
            prev.low,
            prev.close,
            prev.volume,
            bar.open,
            bar.high,
            bar.low,
            bar.close,
            bar.volume,
        ]
        .iter()
        .all(|value| value.is_finite())
        || prev.close <= 0.0
        || bar.open <= 0.0
        || bar.high <= 0.0
        || bar.low <= 0.0
        || bar.close <= 0.0
        || prev.volume < 0.0
        || bar.volume < 0.0
        || bar.high < bar.low
        || prev.high < prev.low
    {
        return None;
    }
    let scale = prev.close;
    Some([
        (bar.close - prev.close) / scale,
        (bar.high - bar.low) / scale,
        (bar.close - bar.open) / scale,
        (bar.volume / prev.volume.max(1.0)).ln_1p(),
    ])
}

/// Legacy two-bar observer retained for callers that do not yet have a full
/// history. New replay/paper callers should use [`observe_completed`].
pub fn observe(state: &mut JepaState, previous: &Bar, current: &Bar) -> bool {
    let Some(completed) = embedding(previous, current) else { return false };
    if state.last_ts.is_some_and(|last_ts| current.ts <= last_ts) {
        return false;
    }

    let mut history = state.recent_candles.clone();
    match history.last().map(|bar| bar.ts) {
        None => history.push(*previous),
        Some(last_ts) if last_ts < previous.ts => history.push(*previous),
        Some(last_ts) if last_ts > previous.ts => return false,
        Some(_) => {}
    }
    history.push(*current);
    if !observe_completed(state, &history) {
        return false;
    }
    state.last_embedding = Some(completed);
    true
}

/// Produce a bounded parameter proposal. This never bypasses validation or promotion.
pub fn propose(state: &JepaState, base: &StrategyParams) -> StrategyParams {
    let mut out = base.clone();
    if state.samples >= 20 && state.mean_error.is_finite() {
        let confidence = (1.0 / (1.0 + state.mean_error * 100.0)).clamp(0.0, 1.0);
        let wider = if state.regime_bias.abs() < 0.0005 { 1 } else { 0 };
        out.donchian_lookback = out.donchian_lookback.saturating_add(wider).clamp(2, 45);
        out.trailing_activation_pct = (out.trailing_activation_pct * (0.9 + 0.1 * confidence)).clamp(0.002, 0.10);
        out.trailing_stop_pct = (out.trailing_stop_pct * (0.9 + 0.1 * confidence)).clamp(0.002, 0.10);
    }
    out.validated_for_entry()
}

/// Convert the completed replay result into the next research proposal. This
/// remains intentionally bounded: backtest labels cannot mutate a strategy
/// repeatedly on the same window without a fresh chronological replay.
pub fn refine_from_backtest(_state: &JepaState, _result: &BacktestResult, base: &StrategyParams) -> StrategyParams {
    base.validated_for_entry()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bars(count: usize) -> Vec<Bar> {
        (0..count)
            .map(|index| {
                let close = 100.0 + index as f64 * 0.25 + (index % 3) as f64 * 0.1;
                Bar::new(index as i64 * 240, close - 0.1, close + 0.8, close - 0.7, close, 100.0 + index as f64)
            })
            .collect()
    }

    #[test]
    fn learner_is_causal_and_bounded() {
        let b = |i: i64, c: f64| Bar::new(i, c, c + 1.0, c - 1.0, c, 100.0);
        let mut state = JepaState::default();
        for i in 0..26 {
            assert!(observe(&mut state, &b(i, 100.0), &b(i + 1, 100.1)));
        }
        let p = propose(&state, &StrategyParams::default());
        assert_eq!(state.samples, 25);
        assert!((2..=45).contains(&p.donchian_lookback));
    }

    #[test]
    fn learner_rejects_invalid_or_non_monotonic_bars_without_state_mutation() {
        let valid = |ts: i64| Bar::new(ts, 100.0, 101.0, 99.0, 100.5, 10.0);
        let mut state = JepaState::default();
        assert!(!observe(&mut state, &valid(60), &valid(60)));
        assert_eq!(state.samples, 0);
        let mut invalid = valid(120);
        invalid.close = f64::NAN;
        assert!(!observe(&mut state, &valid(60), &invalid));
        assert_eq!(state.last_embedding, None);
    }

    #[test]
    fn features_at_cannot_read_a_future_candle() {
        let original = bars(40);
        let index = 30;
        let before = features_at(&original, index).expect("enough completed history");
        let mut mutated_future = original.clone();
        mutated_future[index + 1] = Bar::new(mutated_future[index + 1].ts, 1.0, 10_000.0, 0.01, 9_000.0, 9_999_999.0);
        let after = features_at(&mutated_future, index).expect("same completed prefix");
        assert_eq!(before, after);
    }

    #[test]
    fn forecast_is_frozen_at_the_completed_candle_boundary() {
        let original = bars(40);
        let mut state = JepaState::default();
        for index in 1..=30 {
            assert!(observe_completed(&mut state, &original[..=index]));
        }
        let first_forecast = forecast(&state).expect("forecast after completed observations");
        let mut future_mutation = original.clone();
        future_mutation[31] = Bar::new(future_mutation[31].ts, 1.0, 20_000.0, 0.01, 19_000.0, 1_000_000.0);
        let second_forecast = forecast(&state).expect("forecast remains available");
        assert_eq!(first_forecast, second_forecast);
        assert!(observe_completed(&mut state, &future_mutation[..=31]));
        assert_ne!(first_forecast, forecast(&state).expect("new completed observation"));
    }

    #[test]
    fn duplicate_or_out_of_order_completed_candles_are_rejected() {
        let input = bars(24);
        let mut state = JepaState::default();
        assert!(observe_completed(&mut state, &input[..=20]));
        let snapshot = serde_json::to_string(&state).expect("state serializes");
        assert!(!observe_completed(&mut state, &input[..=20]));
        assert_eq!(snapshot, serde_json::to_string(&state).expect("state remains stable"));
        assert!(!observe_completed(&mut state, &input[..=19]));
    }
}
