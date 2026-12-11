//! Staged, leakage-resistant research pipeline for the five-day BTC 4m view.
//!
//! The pipeline deliberately separates the questions being asked:
//!
//! 1. Which entry signal is best with the baseline grid and exit held fixed?
//! 2. Which exit is best with the selected entry and baseline grid held fixed?
//! 3. Which complete combinations are best after those isolated searches?
//! 4. Does the selected combination survive the untouched final OOS segment?
//!
//! All actual execution is delegated to the range form of the alternative-grid
//! replay, which retains indicator warmup while scoring only the requested
//! causal range. This module controls research boundaries, candidate identity,
//! selection, and auditable reporting.

use crate::alternative_grid::{AlternativeEntry, AlternativeGridParams, GridExitFamily};
use crate::ema_grid_optimizer::{FINAL_OOS_CANDLE_COUNT, FIVE_DAY_4M_CANDLE_COUNT};
use crate::model::{BacktestResult, PromotionGate};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tr_core::Bar;

pub const STAGED_INTERVAL_MINUTES: usize = 4;
pub const STAGED_SELECTION_CANDLE_COUNT: usize = FIVE_DAY_4M_CANDLE_COUNT - FINAL_OOS_CANDLE_COUNT;
/// Candles retained for indicator warm-up but excluded from all scored replay.
/// This matches the four-stage JEPA research contract.
pub const STAGED_WARMUP_CANDLE_COUNT: usize = crate::staged_research::STAGED_RESEARCH_WARMUP_START;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StagedSearchStage {
    EntryOnly,
    ExitOnly,
    Combination,
    FinalOos,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StagedBacktestConfig {
    /// The baseline used to hold non-target dimensions constant in the
    /// isolated entry and exit searches.
    pub baseline: AlternativeGridParams,
    pub entry_candidates: Vec<AlternativeEntry>,
    pub exit_candidates: Vec<GridExitFamily>,
    /// Complete combinations are explicit so the caller can reproduce the
    /// exact JEPA/agent proposals being tested.
    pub combination_candidates: Vec<AlternativeGridParams>,
    pub capital: f64,
    pub allocation: f64,
    pub slippage_bps: f64,
    pub commission: f64,
}

impl StagedBacktestConfig {
    pub fn validate(&self) -> Result<(), String> {
        self.baseline.validate()?;
        if self.entry_candidates.is_empty() {
            return Err("entry-only stage is incomplete: no entry candidates".into());
        }
        if self.exit_candidates.is_empty() {
            return Err("exit-only stage is incomplete: no exit candidates".into());
        }
        if self.combination_candidates.is_empty() {
            return Err("combination stage is incomplete: no complete candidates".into());
        }
        if !self.capital.is_finite() || self.capital <= 0.0 {
            return Err("capital must be finite and positive".into());
        }
        if !self.allocation.is_finite() || !(0.0..=1.0).contains(&self.allocation) {
            return Err("allocation must be finite and in [0, 1]".into());
        }
        if !self.slippage_bps.is_finite() || self.slippage_bps < 0.0 {
            return Err("slippage_bps must be finite and non-negative".into());
        }
        if !self.commission.is_finite() || self.commission < 0.0 {
            return Err("commission must be finite and non-negative".into());
        }

        let mut parameter_keys = HashSet::new();
        for (index, entry) in self.entry_candidates.iter().copied().enumerate() {
            let candidate = AlternativeGridParams { entry, ..self.baseline };
            candidate.validate().map_err(|error| format!("entry candidate {index} invalid: {error}"))?;
            if !parameter_keys.insert(params_key(&candidate)) {
                return Err(format!("duplicate entry candidate at index {index}"));
            }
        }
        parameter_keys.clear();
        for (index, exit) in self.exit_candidates.iter().copied().enumerate() {
            let candidate = AlternativeGridParams { exits: exit, ..self.baseline };
            candidate.validate().map_err(|error| format!("exit candidate {index} invalid: {error}"))?;
            if !parameter_keys.insert(params_key(&candidate)) {
                return Err(format!("duplicate exit candidate at index {index}"));
            }
        }
        parameter_keys.clear();
        for (index, candidate) in self.combination_candidates.iter().copied().enumerate() {
            candidate.validate().map_err(|error| format!("combination candidate {index} invalid: {error}"))?;
            if !parameter_keys.insert(params_key(&candidate)) {
                return Err(format!("duplicate combination candidate at index {index}"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StagedMetrics {
    pub total_return_pct: f64,
    pub win_rate_pct: f64,
    pub profit_factor: f64,
    pub max_drawdown_pct: f64,
    pub campaign_count: usize,
    pub fill_count: usize,
    pub ending_equity: f64,
    /// Fewer than 20 campaigns remains weak statistical evidence, but one
    /// completed campaign is sufficient to pass the minimum-count gate.
    pub weak_evidence: bool,
}

impl From<&BacktestResult> for StagedMetrics {
    fn from(result: &BacktestResult) -> Self {
        let (campaign_count, _, campaign_profit_factor) = result.campaign_metrics();
        Self {
            total_return_pct: result.total_return_pct,
            win_rate_pct: result.win_rate,
            profit_factor: campaign_profit_factor,
            max_drawdown_pct: result.max_drawdown,
            campaign_count,
            fill_count: result.exit_fill_count(),
            ending_equity: result.ending_equity,
            weak_evidence: campaign_count < 20,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StagedCandidateResult {
    pub candidate_id: String,
    #[serde(default)]
    pub generation_seed: u64,
    #[serde(default)]
    pub strategy_spec_hash: String,
    pub stage: StagedSearchStage,
    pub params: AlternativeGridParams,
    pub metrics: StagedMetrics,
    pub selected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OosConfirmation {
    pub candidate_id: String,
    pub metrics: StagedMetrics,
    /// The exact untouched-OOS replay that produced `metrics`. Keeping the
    /// complete result is required before any paper promotion can occur.
    pub result: BacktestResult,
    pub selection_source: String,
    pub selection_candle_end_exclusive: usize,
    pub oos_candle_start: usize,
    pub oos_candle_end_exclusive: usize,
    pub untouched: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedBacktestReport {
    pub kind: String,
    pub symbol: String,
    pub interval_minutes: usize,
    pub candle_count: usize,
    pub selection_candle_count: usize,
    pub final_oos_candle_count: usize,
    pub start_ts: i64,
    pub end_ts: i64,
    pub candle_data_hash: String,
    #[serde(default)]
    pub generator_version: String,
    #[serde(default)]
    pub strategy_spec_hash: String,
    #[serde(default)]
    pub generation_seed: u64,
    pub fees_included: bool,
    pub slippage_bps: f64,
    pub commission: f64,
    pub next_candle_execution: bool,
    pub shared_order_engine: bool,
    pub completed_candles_only: bool,
    /// The paper loop executes the persisted AlternativeGridParams winner.
    pub paper_execution_compatible: bool,
    pub entry_search: Vec<StagedCandidateResult>,
    pub exit_search: Vec<StagedCandidateResult>,
    pub combination_search: Vec<StagedCandidateResult>,
    pub selected_entry_id: String,
    pub selected_exit_id: String,
    pub selected_combination_id: String,
    pub final_oos: OosConfirmation,
}

/// Runs the complete staged pipeline on exactly 1,800 completed 4m candles.
///
/// Selection is performed only on candles `[0, 1200)`. The last 600 candles
/// are not replayed until all three search stages have selected their winner;
/// only that final candidate is evaluated on OOS. Thus OOS cannot influence
/// candidate ranking, stage isolation, or candidate IDs.
pub fn run_staged_backtest(
    symbol: &str,
    candles: &[Bar],
    config: &StagedBacktestConfig,
) -> Result<StagedBacktestReport, String> {
    config.validate()?;
    validate_exact_window(candles)?;
    let mut entry_search = Vec::with_capacity(config.entry_candidates.len());
    for (index, entry) in config.entry_candidates.iter().copied().enumerate() {
        let params = AlternativeGridParams { entry, ..config.baseline };
        let result =
            replay(symbol, candles, STAGED_WARMUP_CANDLE_COUNT, STAGED_SELECTION_CANDLE_COUNT, params, config)?;
        entry_search.push(candidate_result(StagedSearchStage::EntryOnly, index, params, &result));
    }
    let selected_entry = select_best(&mut entry_search)?;

    let mut exit_search = Vec::with_capacity(config.exit_candidates.len());
    for (index, exit) in config.exit_candidates.iter().copied().enumerate() {
        let params = AlternativeGridParams { entry: selected_entry.params.entry, exits: exit, ..config.baseline };
        let result =
            replay(symbol, candles, STAGED_WARMUP_CANDLE_COUNT, STAGED_SELECTION_CANDLE_COUNT, params, config)?;
        exit_search.push(candidate_result(StagedSearchStage::ExitOnly, index, params, &result));
    }
    let selected_exit = select_best(&mut exit_search)?;

    let mut combination_search = Vec::with_capacity(config.combination_candidates.len());
    for (index, params) in config.combination_candidates.iter().copied().enumerate() {
        let result =
            replay(symbol, candles, STAGED_WARMUP_CANDLE_COUNT, STAGED_SELECTION_CANDLE_COUNT, params, config)?;
        combination_search.push(candidate_result(StagedSearchStage::Combination, index, params, &result));
    }
    let selected_combination = select_best(&mut combination_search)?;

    // The final OOS is intentionally evaluated once, after validation-only
    // selection. There is no OOS candidate list to rank or search.
    // Retain the complete history for indicator warmup, but score only the
    // untouched final segment. Resetting indicators at the OOS boundary would
    // make the result depend on an artificial restart.
    let oos_result = replay(
        symbol,
        candles,
        STAGED_SELECTION_CANDLE_COUNT,
        FIVE_DAY_4M_CANDLE_COUNT,
        selected_combination.params,
        config,
    )?;
    let final_oos = OosConfirmation {
        candidate_id: selected_combination.candidate_id.clone(),
        metrics: StagedMetrics::from(&oos_result),
        result: oos_result,
        selection_source: "entry_validation_then_exit_validation_then_combination_validation".into(),
        selection_candle_end_exclusive: STAGED_SELECTION_CANDLE_COUNT,
        oos_candle_start: STAGED_SELECTION_CANDLE_COUNT,
        oos_candle_end_exclusive: FIVE_DAY_4M_CANDLE_COUNT,
        untouched: true,
    };

    Ok(StagedBacktestReport {
        kind: "staged_five_day_4m_backtest".into(),
        symbol: symbol.to_string(),
        interval_minutes: STAGED_INTERVAL_MINUTES,
        candle_count: candles.len(),
        selection_candle_count: STAGED_SELECTION_CANDLE_COUNT,
        final_oos_candle_count: FIVE_DAY_4M_CANDLE_COUNT - STAGED_SELECTION_CANDLE_COUNT,
        start_ts: candles[0].ts,
        end_ts: candles[candles.len() - 1].ts,
        candle_data_hash: candle_data_hash(candles),
        generator_version: crate::staged_research::DETERMINISTIC_JEPA_VERSION.into(),
        strategy_spec_hash: staged_spec_hash(symbol, candles, config),
        generation_seed: staged_seed(symbol, candles, config),
        fees_included: true,
        slippage_bps: config.slippage_bps,
        commission: config.commission,
        next_candle_execution: true,
        shared_order_engine: true,
        completed_candles_only: true,
        paper_execution_compatible: true,
        entry_search,
        exit_search,
        combination_search,
        selected_entry_id: selected_entry.candidate_id,
        selected_exit_id: selected_exit.candidate_id,
        selected_combination_id: selected_combination.candidate_id,
        final_oos,
    })
}

/// Builds the evidence gate for a staged winner. The staged report is not
/// promotable merely because it contains a high return: it must include the
/// untouched final OOS replay and satisfy the common result gate plus the
/// stronger staged evidence requirements.
pub fn evaluate_staged_oos_promotion_gate(report: &StagedBacktestReport, baseline: &BacktestResult) -> PromotionGate {
    let candidate = &report.final_oos.result;
    let mut failures = Vec::new();
    if report.candle_count != crate::ema_grid_optimizer::FIVE_DAY_4M_CANDLE_COUNT
        || report.final_oos_candle_count != crate::ema_grid_optimizer::FINAL_OOS_CANDLE_COUNT
        || report.interval_minutes != STAGED_INTERVAL_MINUTES
        || !report.completed_candles_only
        || !report.next_candle_execution
        || !report.shared_order_engine
        || !report.fees_included
        || !report.final_oos.untouched
        || !report.paper_execution_compatible
    {
        failures.push("staged replay is not compatible with the production paper executor".to_string());
    }
    if report.generator_version != crate::staged_research::DETERMINISTIC_JEPA_VERSION
        || report.strategy_spec_hash.is_empty()
        || report.final_oos.candidate_id != report.selected_combination_id
    {
        failures.push("staged evidence has incomplete or inconsistent deterministic identity".to_string());
    }
    let (campaigns, _, profit_factor) = candidate.campaign_metrics();
    if campaigns < 1 {
        failures.push("staged OOS campaign count is below 1".to_string());
    }
    if !candidate.max_drawdown.is_finite() || candidate.max_drawdown > 30.0 {
        failures.push(format!("staged OOS drawdown {:.2}% exceeds 30%", candidate.max_drawdown));
    }
    if !profit_factor.is_finite() || profit_factor < 1.0 {
        failures.push("staged OOS profit factor is below 1.0".to_string());
    }
    let common = crate::optimizer::evaluate_promotion_gate(candidate, baseline, 1);
    if !common.allowed {
        failures.push(common.reason);
    }
    if failures.is_empty() {
        PromotionGate {
            allowed: true,
            reason: "staged untouched-OOS winner passed paper promotion evidence".to_string(),
            beats_baseline: true,
        }
    } else {
        PromotionGate { allowed: false, reason: failures.join("; "), beats_baseline: common.beats_baseline }
    }
}

fn replay(
    symbol: &str,
    candles: &[Bar],
    score_start: usize,
    score_end: usize,
    params: AlternativeGridParams,
    config: &StagedBacktestConfig,
) -> Result<BacktestResult, String> {
    crate::canonical::replay(
        symbol,
        candles,
        crate::canonical::StrategySpec::AlternativeGrid(params),
        config.capital,
        config.allocation,
        config.slippage_bps,
        config.commission,
        crate::canonical::ReplayRange { score_start, score_end, activation_ts: None },
    )
    .map(|result| result.result)
}

fn candidate_result(
    stage: StagedSearchStage,
    index: usize,
    params: AlternativeGridParams,
    result: &BacktestResult,
) -> StagedCandidateResult {
    StagedCandidateResult {
        candidate_id: candidate_key(stage, index, &params),
        generation_seed: fnv1a64(params_key(&params).as_bytes()),
        strategy_spec_hash: format!("fnv1a64:{:016x}", fnv1a64(params_key(&params).as_bytes())),
        stage,
        params,
        metrics: StagedMetrics::from(result),
        selected: false,
    }
}

fn staged_spec_hash(symbol: &str, candles: &[Bar], config: &StagedBacktestConfig) -> String {
    let payload = serde_json::json!({
        "version": crate::staged_research::DETERMINISTIC_JEPA_VERSION,
        "symbol": symbol,
        "candles": candle_data_hash(candles),
        "config": config,
    });
    format!("fnv1a64:{:016x}", fnv1a64(&serde_json::to_vec(&payload).expect("JSON is serializable")))
}

fn staged_seed(symbol: &str, candles: &[Bar], config: &StagedBacktestConfig) -> u64 {
    fnv1a64(staged_spec_hash(symbol, candles, config).as_bytes())
}

fn select_best(results: &mut [StagedCandidateResult]) -> Result<StagedCandidateResult, String> {
    if results.is_empty() || results.iter().any(|result| !finite_metrics(&result.metrics)) {
        return Err("cannot select from an incomplete or non-finite stage".into());
    }
    let best_index = results
        .iter()
        .enumerate()
        .max_by(|(_, left), (_, right)| compare_metrics(&left.metrics, &right.metrics))
        .map(|(index, _)| index)
        .ok_or_else(|| "stage produced no candidate".to_string())?;
    results[best_index].selected = true;
    Ok(results[best_index].clone())
}

fn compare_metrics(left: &StagedMetrics, right: &StagedMetrics) -> std::cmp::Ordering {
    left.total_return_pct
        .total_cmp(&right.total_return_pct)
        .then_with(|| left.profit_factor.total_cmp(&right.profit_factor))
        .then_with(|| right.max_drawdown_pct.total_cmp(&left.max_drawdown_pct))
        .then_with(|| left.campaign_count.cmp(&right.campaign_count))
}

fn finite_metrics(metrics: &StagedMetrics) -> bool {
    [
        metrics.total_return_pct,
        metrics.win_rate_pct,
        metrics.profit_factor,
        metrics.max_drawdown_pct,
        metrics.ending_equity,
    ]
    .into_iter()
    .all(f64::is_finite)
}

fn candidate_key(stage: StagedSearchStage, index: usize, params: &AlternativeGridParams) -> String {
    let stage_name = match stage {
        StagedSearchStage::EntryOnly => "entry",
        StagedSearchStage::ExitOnly => "exit",
        StagedSearchStage::Combination => "combination",
        StagedSearchStage::FinalOos => "oos",
    };
    format!("{stage_name}-{index:04}-{:016x}", fnv1a64(params_key(params).as_bytes()))
}

fn params_key(params: &AlternativeGridParams) -> String {
    serde_json::to_string(params).expect("AlternativeGridParams is serializable")
}

fn validate_exact_window(candles: &[Bar]) -> Result<(), String> {
    if candles.len() != FIVE_DAY_4M_CANDLE_COUNT {
        return Err(format!(
            "staged backtest requires exactly {FIVE_DAY_4M_CANDLE_COUNT} completed 4m candles, got {}",
            candles.len()
        ));
    }
    if candles.windows(2).any(|pair| pair[1].ts - pair[0].ts != 4 * 60) {
        return Err("staged backtest requires a complete 4-minute cadence without gaps or duplicates".into());
    }
    if candles.iter().any(|bar| {
        !bar.open.is_finite()
            || !bar.high.is_finite()
            || !bar.low.is_finite()
            || !bar.close.is_finite()
            || bar.open <= 0.0
            || bar.high < bar.low
            || bar.low <= 0.0
            || bar.high < bar.open
            || bar.high < bar.close
            || bar.low > bar.open
            || bar.low > bar.close
            || !bar.volume.is_finite()
            || bar.volume < 0.0
    }) {
        return Err("staged backtest contains invalid completed candle data".into());
    }
    Ok(())
}

fn candle_data_hash(candles: &[Bar]) -> String {
    let mut hash = 0xcbf29ce484222325_u64;
    for bar in candles {
        for value in [bar.ts as f64, bar.open, bar.high, bar.low, bar.close, bar.volume] {
            for byte in value.to_bits().to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x100000001b3);
            }
        }
    }
    format!("fnv1a64:{hash:016x}")
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325_u64, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alternative_grid::{GridActivation, GridConstruction, TrancheSizing};

    fn bars() -> Vec<Bar> {
        (0..FIVE_DAY_4M_CANDLE_COUNT)
            .map(|index| {
                let base = 100.0 + (index as f64 * 0.001).sin() * 2.0 + index as f64 * 0.002;
                Bar {
                    ts: 1_700_000_000 + index as i64 * 240,
                    open: base,
                    high: base + 1.0,
                    low: base - 1.0,
                    close: base + 0.2,
                    volume: 1000.0,
                }
            })
            .collect()
    }

    fn config() -> StagedBacktestConfig {
        let baseline = AlternativeGridParams {
            entry: AlternativeEntry::EmaCross { fast_period: 4, slow_period: 21 },
            construction: GridConstruction::Percentage { spacing_pct: 0.01 },
            levels: 2,
            sizing: TrancheSizing::EqualQuantity,
            activation: GridActivation::Always,
            exits: GridExitFamily::CrossDownFull { min_profit_pct: 0.0 },
        };
        StagedBacktestConfig {
            baseline,
            entry_candidates: vec![baseline.entry, AlternativeEntry::Breakout { lookback: 24, buffer_pct: 0.001 }],
            exit_candidates: vec![baseline.exits, GridExitFamily::Ladder],
            combination_candidates: vec![baseline],
            capital: 10_000.0,
            allocation: 0.95,
            slippage_bps: 2.0,
            commission: 0.00055,
        }
    }

    #[test]
    fn rejects_incomplete_window_and_cadence() {
        let mut source = bars();
        source.pop();
        assert!(run_staged_backtest("BTCUSDT", &source, &config()).is_err());
        let mut source = bars();
        source[900].ts += 60;
        assert!(run_staged_backtest("BTCUSDT", &source, &config()).is_err());
    }

    #[test]
    fn rejects_invalid_ohlcv_values() {
        for mutate in [
            |bar: &mut Bar| bar.volume = -1.0,
            |bar: &mut Bar| bar.volume = f64::NAN,
            |bar: &mut Bar| bar.high = bar.open - 1.0,
            |bar: &mut Bar| bar.low = bar.close + 1.0,
        ] {
            let mut source = bars();
            mutate(&mut source[300]);
            assert!(run_staged_backtest("BTCUSDT", &source, &config()).is_err());
        }
    }

    #[test]
    fn future_mutation_does_not_change_validation_stage() {
        let source = bars();
        let original = run_staged_backtest("BTCUSDT", &source, &config()).unwrap();
        let mut changed = source.clone();
        changed[1_700].close *= 4.0;
        changed[1_700].high = changed[1_700].close + 1.0;
        let mutated = run_staged_backtest("BTCUSDT", &changed, &config()).unwrap();
        assert_eq!(original.entry_search, mutated.entry_search);
        assert_eq!(original.exit_search, mutated.exit_search);
        assert_eq!(original.combination_search, mutated.combination_search);
        assert_ne!(original.final_oos.metrics, mutated.final_oos.metrics);
    }

    #[test]
    fn isolated_stages_change_only_their_declared_dimension() {
        let cfg = config();
        let entry = AlternativeGridParams { entry: cfg.entry_candidates[1], ..cfg.baseline };
        assert_eq!(entry.construction, cfg.baseline.construction);
        assert_eq!(entry.levels, cfg.baseline.levels);
        assert_eq!(entry.sizing, cfg.baseline.sizing);
        assert_eq!(entry.activation, cfg.baseline.activation);
        assert_eq!(entry.exits, cfg.baseline.exits);
        let exit = AlternativeGridParams { exits: cfg.exit_candidates[1], ..cfg.baseline };
        assert_eq!(exit.entry, cfg.baseline.entry);
        assert_eq!(exit.construction, cfg.baseline.construction);
        assert_eq!(exit.levels, cfg.baseline.levels);
        assert_eq!(exit.sizing, cfg.baseline.sizing);
        assert_eq!(exit.activation, cfg.baseline.activation);
    }

    #[test]
    fn oos_is_reported_only_after_validation_selection() {
        let report = run_staged_backtest("BTCUSDT", &bars(), &config()).unwrap();
        assert_eq!(report.candle_count, FIVE_DAY_4M_CANDLE_COUNT);
        assert_eq!(report.selection_candle_count, 1200);
        assert_eq!(report.final_oos_candle_count, 600);
        assert!(report.final_oos.untouched);
        assert!(report.paper_execution_compatible);
        assert!(STAGED_WARMUP_CANDLE_COUNT < report.selection_candle_count);
        assert!(report.entry_search.iter().all(|candidate| candidate.params.validate().is_ok()));
        assert_eq!(report.final_oos.selection_candle_end_exclusive, 1200);
        assert_eq!(report.final_oos.oos_candle_start, 1200);
        assert_eq!(report.combination_search.iter().filter(|item| item.selected).count(), 1);
        assert_eq!(report.final_oos.candidate_id, report.selected_combination_id);
        let json = serde_json::to_string(&report).unwrap();
        assert!(json.contains("staged_five_day_4m_backtest"));
    }
}
