//! Equation-rewrite optimization and promotion lifecycle.
//!
//! This module is deliberately separate from the bot.  JEPA can submit a
//! bounded [`EquationSearchSpace`], but only this lifecycle may rank a replay,
//! compare it with the active baseline, and persist a promotion.  The input
//! candles supplied to `optimize_select_and_promote` must be the untouched OOS
//! window; no in-sample result is accepted as promotion evidence.

use crate::agents::EquationRewrite;
use crate::equation_backtest::{EquationSearchSpace, equation_parameter_paths, evaluate_equation_rewrites};
use crate::model::{BacktestResult, PromotionGate};
use std::collections::BTreeSet;
use std::path::Path;
use tr_core::Bar;

/// Weak samples are not sufficient evidence for an equation rewrite.  This is
/// intentionally stronger than the legacy one-trade compatibility gate.
pub const MIN_EQUATION_OOS_TRADES: usize = 20;
/// Maximum accepted OOS drawdown, expressed in the same percentage units as
/// [`BacktestResult::max_drawdown`].
pub const MAX_EQUATION_OOS_DRAWDOWN_PCT: f64 = 20.0;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EquationSearchEvidence {
    pub candidate_count: usize,
    pub evaluated_count: usize,
    pub required_parameter_count: usize,
    pub supplied_parameter_bounds: usize,
    pub oos_start_ts: Option<i64>,
    pub oos_end_ts: Option<i64>,
}

impl EquationSearchEvidence {
    pub fn from_search(
        search: &EquationSearchSpace,
        evaluated_count: usize,
        oos_start_ts: Option<i64>,
        oos_end_ts: Option<i64>,
    ) -> Result<Self, String> {
        search.validate()?;
        let mut required = BTreeSet::new();
        for rewrite in &search.candidates {
            required.extend(equation_parameter_paths(rewrite));
        }
        let supplied = search.bounds.iter().map(|bound| bound.path.as_str()).collect::<BTreeSet<_>>().len();
        Ok(Self {
            candidate_count: search.candidates.len(),
            evaluated_count,
            required_parameter_count: required.len(),
            supplied_parameter_bounds: supplied,
            oos_start_ts,
            oos_end_ts,
        })
    }

    pub fn is_complete(&self) -> bool {
        self.candidate_count > 0
            && self.evaluated_count == self.candidate_count
            && self.required_parameter_count == self.supplied_parameter_bounds
            && self.oos_start_ts.zip(self.oos_end_ts).is_some_and(|(start, end)| start < end)
    }

    fn contains_oos_ledger(&self, result: &BacktestResult) -> bool {
        let Some((start, end)) = self.oos_start_ts.zip(self.oos_end_ts) else {
            return false;
        };
        !result.trades.is_empty()
            && result.trades.iter().all(|trade| {
                let entry = trade.entry_time.parse::<i64>().ok();
                let exit = trade.exit_time.parse::<i64>().ok();
                entry.zip(exit).is_some_and(|(entry, exit)| entry >= start && exit <= end && entry <= exit)
            })
    }
}

#[derive(Debug, Clone)]
pub struct EquationCandidateEvaluation {
    pub rewrite: EquationRewrite,
    pub result: BacktestResult,
    pub gate: PromotionGate,
    pub oos_trade_count: usize,
    pub rank_score: f64,
}

#[derive(Debug, Clone)]
pub struct EquationOptimizationResult {
    pub evidence: EquationSearchEvidence,
    pub ranked: Vec<EquationCandidateEvaluation>,
    pub selected: Option<EquationCandidateEvaluation>,
}

/// Applies the stronger equation-specific promotion gate while returning the
/// existing model type so all callers can consume the same `PromotionGate`.
pub fn evaluate_equation_promotion_gate(
    candidate: &BacktestResult,
    baseline: &BacktestResult,
    evidence: &EquationSearchEvidence,
) -> PromotionGate {
    let oos_trades = candidate.entry_campaign_count();
    let beats_baseline = candidate.total_return_pct > baseline.total_return_pct;
    let mut failures = Vec::new();

    if !evidence.is_complete() {
        failures.push("parameter search evidence is incomplete".to_string());
    }
    if !evidence.contains_oos_ledger(candidate) {
        failures.push("candidate ledger is not wholly inside the OOS window".to_string());
    }
    if oos_trades < MIN_EQUATION_OOS_TRADES {
        failures.push(format!("OOS campaign count {oos_trades} is below {MIN_EQUATION_OOS_TRADES}"));
    }
    if !candidate.total_return_pct.is_finite() || candidate.total_return_pct <= 0.0 {
        failures.push("candidate net return is not positive".to_string());
    }
    if !baseline.total_return_pct.is_finite() || !beats_baseline {
        failures.push("candidate does not strictly improve on the active baseline".to_string());
    }
    if !candidate.max_drawdown.is_finite()
        || candidate.max_drawdown < 0.0
        || candidate.max_drawdown > MAX_EQUATION_OOS_DRAWDOWN_PCT
    {
        failures.push(format!(
            "OOS drawdown {:.2}% exceeds the {:.2}% risk limit",
            candidate.max_drawdown, MAX_EQUATION_OOS_DRAWDOWN_PCT
        ));
    }
    if !candidate.profit_factor.is_finite() || candidate.profit_factor < 1.0 {
        failures.push("OOS profit factor is below 1.0".to_string());
    }

    if failures.is_empty() {
        PromotionGate {
            allowed: true,
            reason: format!(
                "equation rewrite passed OOS gate: {oos_trades} campaigns, +{:.2}% vs baseline, DD {:.2}%",
                candidate.total_return_pct - baseline.total_return_pct,
                candidate.max_drawdown
            ),
            beats_baseline: true,
        }
    } else {
        PromotionGate { allowed: false, reason: failures.join("; "), beats_baseline }
    }
}

/// Ranks every replayed rewrite.  Rejected candidates remain in the returned
/// audit list, but can never sort ahead of a gate-passing candidate.
pub fn rank_equation_rewrites(
    evaluations: &[(EquationRewrite, BacktestResult)],
    baseline: &BacktestResult,
    evidence: &EquationSearchEvidence,
) -> Vec<EquationCandidateEvaluation> {
    let mut ranked = evaluations
        .iter()
        .map(|(rewrite, result)| {
            let gate = evaluate_equation_promotion_gate(result, baseline, evidence);
            let score = result.total_return_pct - result.max_drawdown * 0.25;
            EquationCandidateEvaluation {
                rewrite: rewrite.clone(),
                result: result.clone(),
                gate,
                oos_trade_count: result.entry_campaign_count(),
                rank_score: score,
            }
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|a, b| {
        b.gate
            .allowed
            .cmp(&a.gate.allowed)
            .then_with(|| b.rank_score.total_cmp(&a.rank_score))
            .then_with(|| a.result.max_drawdown.total_cmp(&b.result.max_drawdown))
            .then_with(|| b.oos_trade_count.cmp(&a.oos_trade_count))
            .then_with(|| a.rewrite.strategy_id.cmp(&b.rewrite.strategy_id))
    });
    ranked
}

pub fn select_equation_rewrite(
    evaluations: &[(EquationRewrite, BacktestResult)],
    baseline: &BacktestResult,
    evidence: &EquationSearchEvidence,
) -> Option<EquationCandidateEvaluation> {
    rank_equation_rewrites(evaluations, baseline, evidence).into_iter().find(|candidate| candidate.gate.allowed)
}

/// Replays, ranks, and selects JEPA rewrites against the untouched OOS
/// candle window.  Every candidate in `search` is evaluated before selection.
#[allow(clippy::too_many_arguments)]
pub fn optimize_select_equation_rewrite(
    search: &EquationSearchSpace,
    symbol: &str,
    interval: usize,
    oos_candles: &[Bar],
    params: &crate::model::StrategyParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    baseline: &BacktestResult,
    oos_start_ts: Option<i64>,
    oos_end_ts: Option<i64>,
) -> Result<EquationOptimizationResult, String> {
    let evaluations = evaluate_equation_rewrites(
        search,
        symbol,
        interval,
        oos_candles,
        params,
        capital,
        allocation,
        slippage_bps,
        commission,
    )?;
    let evidence = EquationSearchEvidence::from_search(search, evaluations.len(), oos_start_ts, oos_end_ts)?;
    let ranked = rank_equation_rewrites(&evaluations, baseline, &evidence);
    let selected = ranked.iter().find(|candidate| candidate.gate.allowed).cloned();
    Ok(EquationOptimizationResult { evidence, ranked, selected })
}

/// Persists only an already gate-approved rewrite using the same append-only
/// winner storage convention as ordinary optimizer winners.
pub fn promote_equation_rewrite(
    root: &Path,
    symbol: &str,
    selected: &EquationCandidateEvaluation,
    evidence: &EquationSearchEvidence,
    rank: usize,
    source: &str,
) -> anyhow::Result<()> {
    if !selected.gate.allowed {
        anyhow::bail!("equation rewrite is not promotion eligible: {}", selected.gate.reason);
    }
    crate::storage::save_equation_winning_strategy(
        root,
        symbol,
        &selected.rewrite,
        &selected.result,
        &serde_json::to_string(evidence)?,
        rank,
        source,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::EquationExpr;
    use crate::model::{StrategyParams, Trade};

    fn rewrite(id: &str) -> EquationRewrite {
        EquationRewrite {
            strategy_id: id.into(),
            entry_long: EquationExpr::Constant(1.0),
            entry_short: None,
            exit: EquationExpr::Constant(-1.0),
            rationale: "bounded test rewrite".into(),
            parent_commit: "test".into(),
            data_manifest: "oos-five-day".into(),
        }
    }

    fn result(return_pct: f64, drawdown: f64, profit_factor: f64) -> BacktestResult {
        let trades = (0..MIN_EQUATION_OOS_TRADES)
            .map(|i| {
                let entry = 1_000 + i as i64 * 10;
                Trade {
                    entry_time: entry.to_string(),
                    exit_time: (entry + 5).to_string(),
                    entry_price: 100.0,
                    exit_price: 101.0,
                    qty: 1.0,
                    gross_pnl: 1.0,
                    costs: 0.0,
                    net_pnl: 1.0,
                    return_pct: 1.0,
                    reason: "TAKE_PROFIT".into(),
                    strategy_snapshot: None,
                }
            })
            .collect::<Vec<_>>();
        BacktestResult {
            symbol: "BTCUSDT".into(),
            interval: 4,
            params: StrategyParams::default(),
            total_return_pct: return_pct,
            win_rate: 100.0,
            profit_factor,
            max_drawdown: drawdown,
            total_trades: trades.len(),
            sharpe: 1.0,
            ending_equity: 100.0 + return_pct,
            funding_pnl: 0.0,
            trades,
        }
    }

    fn evidence(candidate_count: usize, evaluated_count: usize) -> EquationSearchEvidence {
        EquationSearchEvidence {
            candidate_count,
            evaluated_count,
            required_parameter_count: 2,
            supplied_parameter_bounds: 2,
            oos_start_ts: Some(900),
            oos_end_ts: Some(2_000),
        }
    }

    #[test]
    fn losing_rewrite_is_rejected_by_oos_promotion_gate() {
        let candidate = result(-2.0, 5.0, 0.5);
        let baseline = result(1.0, 5.0, 1.2);
        let gate = evaluate_equation_promotion_gate(&candidate, &baseline, &evidence(1, 1));
        assert!(!gate.allowed);
        assert!(gate.reason.contains("not positive") || gate.reason.contains("improve"));
    }

    #[test]
    fn profitable_rewrite_is_selected_and_can_be_promoted() {
        let baseline = result(1.0, 5.0, 1.2);
        let evaluations = vec![(rewrite("loser"), result(0.5, 4.0, 1.1)), (rewrite("winner"), result(4.0, 8.0, 1.8))];
        let selected = select_equation_rewrite(&evaluations, &baseline, &evidence(2, 2)).expect("winner");
        assert_eq!(selected.rewrite.strategy_id, "winner");
        assert!(selected.gate.allowed);
        assert_eq!(selected.oos_trade_count, MIN_EQUATION_OOS_TRADES);

        let root = std::env::temp_dir().join(format!(
            "tr_equation_promotion_test_{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        promote_equation_rewrite(&root, "BTCUSDT", &selected, &evidence(2, 2), 0, "test").unwrap();
        let connection = rusqlite::Connection::open(root.join("bars.sqlite3")).unwrap();
        let persisted: i64 = connection
            .query_row("SELECT COUNT(*) FROM equation_winning_strategies WHERE strategy_id='winner'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(persisted, 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn incomplete_search_or_excessive_risk_cannot_promote() {
        let candidate = result(5.0, 20.01, 2.0);
        let baseline = result(1.0, 5.0, 1.2);
        assert!(!evaluate_equation_promotion_gate(&candidate, &baseline, &evidence(2, 1)).allowed);
        assert!(!evaluate_equation_promotion_gate(&candidate, &baseline, &evidence(1, 1)).allowed);
    }
}
