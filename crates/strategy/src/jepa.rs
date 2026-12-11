//! Causal JEPA-style predictive market representation learner.
//!
//! This is deliberately deterministic and local: it learns a compact latent
//! representation from completed candles and predicts the next representation.
//! It proposes parameter adjustments only; promotion still requires the normal
//! trailing-five-day causal replay, cost model, and paper-safety gates.

use crate::model::{BacktestResult, StrategyParams};
use tr_core::Bar;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JepaState {
    pub samples: u64,
    pub mean_error: f64,
    pub regime_bias: f64,
    /// Last completed transition retained for the next causal comparison.
    /// This is deliberately not a future candle or label.
    #[serde(default)]
    last_embedding: Option<[f64; 4]>,
}

impl Default for JepaState {
    fn default() -> Self {
        Self { samples: 0, mean_error: 0.0, regime_bias: 0.0, last_embedding: None }
    }
}

fn embedding(prev: &Bar, bar: &Bar) -> Option<[f64; 4]> {
    // A learner must fail closed before mutating state.  In particular, a bad
    // persisted candle must not become a NaN that poisons every later proposal.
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

/// Learn from one completed candle transition. The caller must invoke this
/// only after `current` closes. No next/future candle is accepted, preventing
/// online replay from using a target before its decision time.
pub fn observe(state: &mut JepaState, previous: &Bar, current: &Bar) -> bool {
    let Some(completed) = embedding(previous, current) else {
        return false;
    };
    if let Some(prior) = state.last_embedding {
        let error = prior.iter().zip(completed).map(|(a, b)| (a - b).abs()).sum::<f64>() / 4.0;
        let n = state.samples as f64 + 1.0;
        state.mean_error += (error - state.mean_error) / n;
        state.regime_bias += ((completed[0] - prior[0]) - state.regime_bias) / n;
        state.samples += 1;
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

/// Convert the completed replay result into the next research proposal.  This
/// is deliberately bounded parameter learning, not source-code generation:
/// every change is validated by another complete causal replay before it can
/// be persisted or used by paper trading.
pub fn refine_from_backtest(_state: &JepaState, _result: &BacktestResult, base: &StrategyParams) -> StrategyParams {
    // Backtest returns are validation labels, not JEPA observations.  Reading
    // them to ratchet parameters repeatedly over the same trailing window is
    // an adaptive optimizer and creates selection leakage.  Keep this API for
    // persistence compatibility, but require the caller to start a fresh,
    // chronologically partitioned proposal search.
    base.validated_for_entry()
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
