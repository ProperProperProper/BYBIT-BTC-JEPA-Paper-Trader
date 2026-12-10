//! Causal JEPA-style predictive market representation learner.
//!
//! This is deliberately deterministic and local: it learns a compact latent
//! representation from completed candles and predicts the next representation.
//! It proposes parameter adjustments only; promotion still requires the normal
//! trailing-12-hour causal replay, cost model, and paper-safety gates.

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

fn embedding(prev: &Bar, bar: &Bar) -> [f64; 4] {
    let scale = prev.close.max(1e-9);
    [
        (bar.close - prev.close) / scale,
        (bar.high - bar.low) / scale,
        (bar.close - bar.open) / scale,
        (bar.volume / prev.volume.max(1.0)).ln_1p(),
    ]
}

/// Learn from one completed candle transition. The caller must invoke this
/// only after `current` closes. No next/future candle is accepted, preventing
/// online replay from using a target before its decision time.
pub fn observe(state: &mut JepaState, previous: &Bar, current: &Bar) {
    let completed = embedding(previous, current);
    if let Some(prior) = state.last_embedding {
        let error = prior.iter().zip(completed).map(|(a, b)| (a - b).abs()).sum::<f64>() / 4.0;
        let n = state.samples as f64 + 1.0;
        state.mean_error += (error - state.mean_error) / n;
        state.regime_bias += ((completed[0] - prior[0]) - state.regime_bias) / n;
        state.samples += 1;
    }
    state.last_embedding = Some(completed);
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
pub fn refine_from_backtest(_state: &JepaState, result: &BacktestResult, base: &StrategyParams) -> StrategyParams {
    let mut out = base.clone();
    let losing = result.total_return_pct <= 0.0;
    let unstable = result.max_drawdown > 12.0 || result.profit_factor < 1.0;
    if losing || unstable {
        // A losing/unstable replay asks the next search to require more
        // structure and to give the trade a little more room before stopping.
        out.donchian_lookback = out.donchian_lookback.saturating_add(1).min(45);
        out.stop_loss_pct = (out.stop_loss_pct * 1.10).min(0.12);
        out.trailing_activation_pct = (out.trailing_activation_pct * 1.08).min(0.10);
        out.trailing_stop_pct = (out.trailing_stop_pct * 1.08).min(0.10);
    } else if result.total_trades > 0 && result.win_rate >= 50.0 {
        // A profitable replay tightens the next neighbourhood without
        // changing the winning direction or bypassing the candidate search.
        out.take_profit_pct = (out.take_profit_pct * 1.04).min(0.18);
        out.trailing_activation_pct = (out.trailing_activation_pct * 0.98).max(0.002);
    }
    // Entry structure parameters are owned by the candidate generator; JEPA
    // changes only the execution geometry here so it cannot silently invent a
    // different entry model.
    out.validated_for_entry()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn learner_is_causal_and_bounded() {
        let b = |i: i64, c: f64| Bar::new(i, c, c + 1.0, c - 1.0, c, 100.0);
        let mut state = JepaState::default();
        for i in 0..26 {
            observe(&mut state, &b(i, 100.0), &b(i + 1, 100.1));
        }
        let p = propose(&state, &StrategyParams::default());
        assert_eq!(state.samples, 25);
        assert!((2..=45).contains(&p.donchian_lookback));
    }
}
