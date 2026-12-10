//! Causal JEPA-style predictive market representation learner.
//!
//! This is deliberately deterministic and local: it learns a compact latent
//! representation from completed candles and predicts the next representation.
//! It proposes parameter adjustments only; promotion still requires the normal
//! five-day causal replay, cost model, and paper-safety gates.

use crate::model::StrategyParams;
use tr_core::Bar;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JepaState {
    pub samples: u64,
    pub mean_error: f64,
    pub regime_bias: f64,
}

impl Default for JepaState {
    fn default() -> Self {
        Self { samples: 0, mean_error: 0.0, regime_bias: 0.0 }
    }
}

fn embedding(prev: &Bar, bar: &Bar) -> [f64; 4] {
    let scale = prev.close.max(1e-9);
    [
        (bar.close - prev.close) / scale,
        (bar.high - bar.low) / scale,
        (bar.close - bar.open) / scale,
        (bar.volume / prev.volume.max(1.0)).ln_1p(),
    ]
}

/// Learn from one completed candle transition. No forming or future candle is read.
pub fn observe(state: &mut JepaState, previous: &Bar, current: &Bar, next: &Bar) {
    let context = embedding(previous, current);
    let target = embedding(current, next);
    let error = context.iter().zip(target).map(|(a, b)| (a - b).abs()).sum::<f64>() / 4.0;
    state.samples += 1;
    let n = state.samples as f64;
    state.mean_error += (error - state.mean_error) / n;
    state.regime_bias += ((target[0] - context[0]) - state.regime_bias) / n;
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn learner_is_causal_and_bounded() {
        let b = |i: i64, c: f64| Bar::new(i, c, c + 1.0, c - 1.0, c, 100.0);
        let mut state = JepaState::default();
        for i in 0..25 {
            observe(&mut state, &b(i, 100.0), &b(i + 1, 100.1), &b(i + 2, 100.2));
        }
        let p = propose(&state, &StrategyParams::default());
        assert_eq!(state.samples, 25);
        assert!((2..=45).contains(&p.donchian_lookback));
    }
}
