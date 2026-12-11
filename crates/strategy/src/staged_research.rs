//! Four-stage JEPA research orchestration.
//!
//! This is research-only coordination.  It deliberately does not call the
//! paper promotion or paper-order configuration paths.  The stages are kept
//! separate so entry selection cannot be contaminated by exit selection, and
//! the final OOS candles are never supplied to stages 1--3.

use crate::alternative_grid::AlternativeGridParams;
use crate::ema_grid_optimizer::{FIVE_DAY_4M_CANDLE_COUNT, exact_trailing_five_day_4m};
use crate::model::BacktestResult;
use crate::randomized_research::{
    RandomizedResearchBounds, RandomizedResearchConfig, sample_randomized_candidates, sample_randomized_exit_candidates,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use tr_core::Bar;

pub const STAGED_RESEARCH_OOS_START: usize = 1_200;
pub const STAGED_RESEARCH_WARMUP_START: usize = 256;
pub const DETERMINISTIC_JEPA_VERSION: &str = "jepa-deterministic-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResearchStageKind {
    EntryFinalists,
    ExitRatchetFinalists,
    EntryExitGridCombinations,
    UntouchedOosConfirmation,
}

impl ResearchStageKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::EntryFinalists => "entry_finalists",
            Self::ExitRatchetFinalists => "exit_ratchet_finalists",
            Self::EntryExitGridCombinations => "entry_exit_grid_combinations",
            Self::UntouchedOosConfirmation => "untouched_oos_confirmation",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StagedResearchConfig {
    pub seed: u64,
    pub candidates_per_stage: usize,
    pub finalists_per_stage: usize,
    pub capital: f64,
    pub allocation: f64,
    pub slippage_bps: f64,
    pub commission: f64,
    pub warmup_start: usize,
    pub development_end: usize,
    pub oos_start: usize,
}

impl Default for StagedResearchConfig {
    fn default() -> Self {
        Self {
            seed: 0x5EED_4C7B_2026_0004,
            candidates_per_stage: 128,
            finalists_per_stage: 8,
            capital: 10_000.0,
            allocation: 0.95,
            slippage_bps: tr_data::BACKTEST_SLIPPAGE_BPS,
            commission: tr_data::TAKER_FEE_RATE,
            warmup_start: STAGED_RESEARCH_WARMUP_START,
            development_end: STAGED_RESEARCH_OOS_START,
            oos_start: STAGED_RESEARCH_OOS_START,
        }
    }
}

impl StagedResearchConfig {
    fn validate(self) -> Result<Self, String> {
        if self.candidates_per_stage == 0 || self.finalists_per_stage == 0 {
            return Err("staged research candidate and finalist counts must be positive".into());
        }
        if self.finalists_per_stage > self.candidates_per_stage {
            return Err("finalists_per_stage cannot exceed candidates_per_stage".into());
        }
        if self.warmup_start < 1
            || self.warmup_start >= self.development_end
            || self.development_end != self.oos_start
            || self.oos_start >= FIVE_DAY_4M_CANDLE_COUNT
        {
            return Err("staged research ranges must reserve a final chronological OOS segment".into());
        }
        if !self.capital.is_finite() || self.capital <= 0.0 {
            return Err("staged research capital must be finite and positive".into());
        }
        if !self.allocation.is_finite() || !(0.0..=1.0).contains(&self.allocation) {
            return Err("staged research allocation must be in [0,1]".into());
        }
        if !self.slippage_bps.is_finite()
            || self.slippage_bps < 0.0
            || !self.commission.is_finite()
            || self.commission < 0.0
        {
            return Err("staged research costs must be finite and non-negative".into());
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedCandidateReport {
    pub candidate_id: String,
    #[serde(default)]
    pub generation_seed: u64,
    #[serde(default)]
    pub strategy_spec_hash: String,
    pub parent_candidate_ids: Vec<String>,
    pub params: AlternativeGridParams,
    pub result: BacktestResult,
    pub selected_as_finalist: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResearchStageReport {
    pub stage_id: String,
    pub stage: ResearchStageKind,
    pub stage_seed: u64,
    pub parent_stage_ids: Vec<String>,
    pub score_start: usize,
    pub score_end: usize,
    pub uses_untouched_oos: bool,
    pub candidates_requested: usize,
    pub candidates_evaluated: usize,
    pub finalist_ids: Vec<String>,
    pub bounds: RandomizedResearchBounds,
    pub candidates: Vec<StagedCandidateReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedResearchWindow {
    pub symbol: String,
    pub interval_minutes: usize,
    pub candle_count: usize,
    pub start_ts: i64,
    pub end_ts: i64,
    pub development_end_ts: i64,
    pub oos_start_ts: i64,
    pub candle_data_hash: String,
    pub completed_candles_only: bool,
    pub next_candle_execution: bool,
    pub shared_order_engine: bool,
    pub fees_included: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedResearchReport {
    pub kind: String,
    pub run_id: String,
    pub seed: u64,
    pub generator_version: String,
    pub strategy_spec_hash: String,
    pub bounds: RandomizedResearchBounds,
    pub config: StagedResearchConfig,
    pub window: StagedResearchWindow,
    pub stages: Vec<ResearchStageReport>,
}

/// Runs entry selection, exit/ratchet selection, combinations, and finally
/// confirmation on the untouched final OOS segment.  Stages 1--3 receive the
/// full history only for indicator warm-up and score exclusively before OOS;
/// stage 4 scores exclusively from `oos_start..1800`.
pub fn run_staged_research(
    symbol: &str,
    candles: &[Bar],
    config: StagedResearchConfig,
    bounds: RandomizedResearchBounds,
) -> Result<StagedResearchReport, String> {
    let config = config.validate()?;
    let window = exact_trailing_five_day_4m(candles)?;
    if window.len() != FIVE_DAY_4M_CANDLE_COUNT {
        return Err(format!("staged research requires exactly {FIVE_DAY_4M_CANDLE_COUNT} candles"));
    }
    let stage_bounds = bounds;
    // The generator identity is a pure function of the complete input window,
    // search specification, implementation version, and campaign label.  A
    // wall-clock seed would make promotion evidence irreproducible.
    let strategy_spec_hash = spec_hash(symbol, &window, &config, &stage_bounds);
    let deterministic_seed = deterministic_seed(symbol, &window, &config, &stage_bounds);
    let run_id = format!("staged-jepa-{deterministic_seed:016x}");
    let base = AlternativeGridParams::default();

    let stage1_seed = deterministic_seed ^ 0x454E_5452_595F_0001;
    let stage1_pool = entry_only_pool(config, stage_bounds, base, stage1_seed)?;
    let stage1 = evaluate_stage(
        symbol,
        &window,
        config,
        stage_bounds,
        ResearchStageKind::EntryFinalists,
        stage1_seed,
        vec![],
        stage1_pool,
        config.warmup_start,
        config.development_end,
    )?;
    let entry_finalists = finalist_candidates(&stage1);

    let stage2_seed = deterministic_seed ^ 0x4558_4954_0000_0002;
    let mut stage2_pool = Vec::new();
    for (parent_index, parent) in entry_finalists.iter().enumerate() {
        let exit_config = RandomizedResearchConfig {
            seed: stage2_seed ^ parent_index as u64,
            candidate_count: config.candidates_per_stage,
            capital: config.capital,
            allocation: config.allocation,
            slippage_bps: config.slippage_bps,
            commission: config.commission,
        };
        let candidates = sample_randomized_exit_candidates(exit_config, stage_bounds, parent.params)?;
        stage2_pool.extend(candidates.into_iter().map(|params| (params, vec![parent.candidate_id.clone()])));
    }
    let stage2 = evaluate_stage_with_parents(
        symbol,
        &window,
        config,
        stage_bounds,
        ResearchStageKind::ExitRatchetFinalists,
        stage2_seed,
        vec![stage1.stage_id.clone()],
        stage2_pool,
        config.warmup_start,
        config.development_end,
        true,
    )?;
    let exit_finalists = finalist_candidates(&stage2);

    let stage3_seed = deterministic_seed ^ 0x434F_4D42_0000_0003;
    let sampled = sample_randomized_candidates(
        RandomizedResearchConfig {
            seed: stage3_seed,
            candidate_count: config.candidates_per_stage,
            capital: config.capital,
            allocation: config.allocation,
            slippage_bps: config.slippage_bps,
            commission: config.commission,
        },
        stage_bounds,
    )?;
    let mut stage3_pool = Vec::with_capacity(sampled.len());
    for (index, random) in sampled.into_iter().enumerate() {
        let entry_parent = &entry_finalists[index % entry_finalists.len()];
        let exit_parent = &exit_finalists[index % exit_finalists.len()];
        stage3_pool.push((
            AlternativeGridParams { entry: entry_parent.params.entry, exits: exit_parent.params.exits, ..random },
            vec![entry_parent.candidate_id.clone(), exit_parent.candidate_id.clone()],
        ));
    }
    let stage3 = evaluate_stage_with_parents(
        symbol,
        &window,
        config,
        stage_bounds,
        ResearchStageKind::EntryExitGridCombinations,
        stage3_seed,
        vec![stage1.stage_id.clone(), stage2.stage_id.clone()],
        stage3_pool,
        config.warmup_start,
        config.development_end,
        true,
    )?;
    let combination_finalists = finalist_candidates(&stage3);

    let stage4_seed = deterministic_seed ^ 0x4F4F_5300_0000_0004;
    let stage4_pool = combination_finalists
        .iter()
        .map(|candidate| (candidate.params, vec![candidate.candidate_id.clone()]))
        .collect();
    // Stage four is an audit replay of the retained combination finalists.
    // It must not rank or mark a finalist using untouched candles; the
    // authoritative OOS selection is performed by `staged_backtester` after
    // all development-stage choices are frozen.
    let stage4 = evaluate_stage_with_parents(
        symbol,
        &window,
        config,
        stage_bounds,
        ResearchStageKind::UntouchedOosConfirmation,
        stage4_seed,
        vec![stage3.stage_id.clone()],
        stage4_pool,
        config.oos_start,
        window.len(),
        false,
    )?;

    let start_ts = window[0].ts;
    let development_end_ts = window[config.development_end - 1].ts;
    let oos_start_ts = window[config.oos_start].ts;
    let end_ts = window[window.len() - 1].ts;
    Ok(StagedResearchReport {
        kind: "staged_jepa_research".into(),
        run_id,
        seed: deterministic_seed,
        generator_version: DETERMINISTIC_JEPA_VERSION.into(),
        strategy_spec_hash,
        bounds: stage_bounds,
        config,
        window: StagedResearchWindow {
            symbol: symbol.into(),
            interval_minutes: 4,
            candle_count: window.len(),
            start_ts,
            end_ts,
            development_end_ts,
            oos_start_ts,
            candle_data_hash: candle_data_hash(&window),
            completed_candles_only: true,
            next_candle_execution: true,
            shared_order_engine: true,
            fees_included: true,
        },
        stages: vec![stage1, stage2, stage3, stage4],
    })
}

pub fn persist_staged_research_report(path: &Path, report: &StagedResearchReport) -> Result<(), String> {
    if report.stages.len() != 4
        || report.stages[0].stage != ResearchStageKind::EntryFinalists
        || report.stages[1].stage != ResearchStageKind::ExitRatchetFinalists
        || report.stages[2].stage != ResearchStageKind::EntryExitGridCombinations
        || report.stages[3].stage != ResearchStageKind::UntouchedOosConfirmation
    {
        return Err("refusing to persist incomplete staged research report".into());
    }
    let parent = path.parent().ok_or_else(|| "report path has no parent directory".to_string())?;
    fs::create_dir_all(parent).map_err(|error| format!("creating report directory failed: {error}"))?;
    let bytes = serde_json::to_vec_pretty(report).map_err(|error| format!("serializing report failed: {error}"))?;
    fs::write(path, bytes).map_err(|error| format!("writing report failed: {error}"))
}

fn entry_only_pool(
    config: StagedResearchConfig,
    bounds: RandomizedResearchBounds,
    base: AlternativeGridParams,
    seed: u64,
) -> Result<Vec<(AlternativeGridParams, Vec<String>)>, String> {
    let sampled = sample_randomized_candidates(
        RandomizedResearchConfig {
            seed,
            candidate_count: config.candidates_per_stage,
            capital: config.capital,
            allocation: config.allocation,
            slippage_bps: config.slippage_bps,
            commission: config.commission,
        },
        bounds,
    )?;
    let mut seen = HashSet::new();
    let mut pool = Vec::new();
    for candidate in sampled {
        let params = AlternativeGridParams { entry: candidate.entry, ..base };
        let key = serde_json::to_string(&params.entry).map_err(|error| error.to_string())?;
        if seen.insert(key) {
            pool.push((params, Vec::new()));
        }
    }
    if pool.is_empty() {
        return Err("entry stage produced no valid candidates".into());
    }
    Ok(pool)
}

#[allow(clippy::too_many_arguments)]
fn evaluate_stage(
    symbol: &str,
    candles: &[Bar],
    config: StagedResearchConfig,
    bounds: RandomizedResearchBounds,
    stage: ResearchStageKind,
    stage_seed: u64,
    parent_stage_ids: Vec<String>,
    candidates: Vec<(AlternativeGridParams, Vec<String>)>,
    score_start: usize,
    score_end: usize,
) -> Result<ResearchStageReport, String> {
    evaluate_stage_with_parents(
        symbol,
        candles,
        config,
        bounds,
        stage,
        stage_seed,
        parent_stage_ids,
        candidates,
        score_start,
        score_end,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn evaluate_stage_with_parents(
    symbol: &str,
    candles: &[Bar],
    config: StagedResearchConfig,
    bounds: RandomizedResearchBounds,
    stage: ResearchStageKind,
    stage_seed: u64,
    parent_stage_ids: Vec<String>,
    candidates: Vec<(AlternativeGridParams, Vec<String>)>,
    score_start: usize,
    score_end: usize,
    select_finalists: bool,
) -> Result<ResearchStageReport, String> {
    let stage_id = format!("stage-{}-{:016x}", stage.label(), stage_seed);
    let requested = candidates.len();
    let mut evaluated = Vec::with_capacity(requested);
    for (index, (params, parent_candidate_ids)) in candidates.into_iter().enumerate() {
        let result = crate::canonical::replay(
            symbol,
            candles,
            crate::canonical::StrategySpec::AlternativeGrid(params),
            config.capital,
            config.allocation,
            config.slippage_bps,
            config.commission,
            crate::canonical::ReplayRange { score_start, score_end, activation_ts: None },
        )?
        .result;
        evaluated.push(StagedCandidateReport {
            candidate_id: candidate_id(&stage_id, index, params, &parent_candidate_ids),
            parent_candidate_ids,
            params,
            result,
            selected_as_finalist: false,
            generation_seed: stage_seed,
            strategy_spec_hash: spec_hash(symbol, candles, &config, &bounds),
        });
    }
    let finalist_ids = if select_finalists {
        evaluated.sort_by(|left, right| {
            right
                .result
                .total_return_pct
                .total_cmp(&left.result.total_return_pct)
                .then_with(|| right.result.profit_factor.total_cmp(&left.result.profit_factor))
                .then_with(|| left.result.max_drawdown.total_cmp(&right.result.max_drawdown))
                .then_with(|| left.candidate_id.cmp(&right.candidate_id))
        });
        let finalist_count = config.finalists_per_stage.min(evaluated.len());
        for candidate in evaluated.iter_mut().take(finalist_count) {
            candidate.selected_as_finalist = true;
        }
        evaluated.iter().take(finalist_count).map(|candidate| candidate.candidate_id.clone()).collect()
    } else {
        Vec::new()
    };
    Ok(ResearchStageReport {
        stage_id,
        stage,
        stage_seed,
        parent_stage_ids,
        score_start,
        score_end,
        uses_untouched_oos: stage == ResearchStageKind::UntouchedOosConfirmation,
        candidates_requested: requested,
        candidates_evaluated: evaluated.len(),
        finalist_ids,
        bounds,
        candidates: evaluated,
    })
}

fn finalist_candidates(stage: &ResearchStageReport) -> Vec<&StagedCandidateReport> {
    stage.candidates.iter().filter(|candidate| candidate.selected_as_finalist).collect()
}

fn candidate_id(stage_id: &str, index: usize, params: AlternativeGridParams, parents: &[String]) -> String {
    let payload = serde_json::to_vec(&(params, parents)).expect("research candidate is serializable");
    format!("{stage_id}:candidate-{index}-{:016x}", fnv1a64(&payload))
}

fn spec_hash(
    symbol: &str,
    candles: &[Bar],
    config: &StagedResearchConfig,
    bounds: &RandomizedResearchBounds,
) -> String {
    let payload = serde_json::json!({
        "version": DETERMINISTIC_JEPA_VERSION,
        "symbol": symbol,
        "candles": candle_data_hash(candles),
        "config": config,
        "bounds": bounds,
    });
    format!("fnv1a64:{:016x}", fnv1a64(&serde_json::to_vec(&payload).expect("JSON is serializable")))
}

fn deterministic_seed(
    symbol: &str,
    candles: &[Bar],
    config: &StagedResearchConfig,
    bounds: &RandomizedResearchBounds,
) -> u64 {
    let hash = spec_hash(symbol, candles, config, bounds);
    fnv1a64(hash.as_bytes())
}

fn candle_data_hash(candles: &[Bar]) -> String {
    let mut bytes = Vec::with_capacity(candles.len() * 48);
    for bar in candles {
        bytes.extend_from_slice(&bar.ts.to_le_bytes());
        for value in [bar.open, bar.high, bar.low, bar.close, bar.volume] {
            bytes.extend_from_slice(&value.to_bits().to_le_bytes());
        }
    }
    format!("fnv1a64:{:016x}", fnv1a64(&bytes))
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_five_days() -> Vec<Bar> {
        (0..FIVE_DAY_4M_CANDLE_COUNT)
            .map(|i| {
                let phase = i % 80;
                let block = (i / 80) % 8;
                let drift = if block % 2 == 0 { 0.10 } else { -0.08 };
                let close = 100.0 + phase as f64 * drift;
                Bar::new(1_700_000_000 + i as i64 * 240, close, close + 0.8, close - 0.8, close, 1_000.0)
            })
            .collect()
    }

    fn test_config() -> StagedResearchConfig {
        StagedResearchConfig {
            seed: 41,
            candidates_per_stage: 4,
            finalists_per_stage: 2,
            capital: 10_000.0,
            allocation: 0.5,
            slippage_bps: 2.0,
            commission: 0.00055,
            warmup_start: 256,
            development_end: 1_200,
            oos_start: 1_200,
        }
    }

    #[test]
    fn stages_are_separate_and_oos_is_untouched_until_stage_four() {
        let candles = synthetic_five_days();
        let report =
            run_staged_research("BTCUSDT", &candles, test_config(), RandomizedResearchBounds::default()).unwrap();
        assert_eq!(report.stages.len(), 4);
        assert!(report.stages[..3].iter().all(|stage| !stage.uses_untouched_oos && stage.score_end == 1_200));
        assert!(report.stages[3].uses_untouched_oos);
        assert_eq!(report.stages[3].score_start, 1_200);
        assert!(report.stages[3].finalist_ids.is_empty());
        assert!(report.stages[3].candidates.iter().all(|candidate| !candidate.selected_as_finalist));
        let cutoff = candles[1_199].ts.to_string();
        assert!(
            report.stages[..3]
                .iter()
                .flat_map(|stage| stage.candidates.iter())
                .all(|candidate| { candidate.result.trades.iter().all(|trade| trade.exit_time <= cutoff) })
        );
        assert!(
            report.stages[3]
                .candidates
                .iter()
                .flat_map(|candidate| candidate.result.trades.iter())
                .all(|trade| { trade.entry_time.parse::<i64>().unwrap() >= candles[1_200].ts })
        );
    }

    #[test]
    fn generation_is_deterministic_for_identical_campaign_inputs() {
        let candles = synthetic_five_days();
        let config = test_config();
        let bounds = RandomizedResearchBounds::default();
        let first = run_staged_research("BTCUSDT", &candles, config, bounds).unwrap();
        let second = run_staged_research("BTCUSDT", &candles, config, bounds).unwrap();
        assert_eq!(first.seed, second.seed);
        assert_eq!(first.run_id, second.run_id);
        assert_eq!(first.strategy_spec_hash, second.strategy_spec_hash);
        assert_eq!(serde_json::to_vec(&first).unwrap(), serde_json::to_vec(&second).unwrap());
    }

    #[test]
    fn parent_candidate_provenance_freezes_entry_then_combines_entry_and_exit() {
        let report =
            run_staged_research("BTCUSDT", &synthetic_five_days(), test_config(), RandomizedResearchBounds::default())
                .unwrap();
        let stage1 = &report.stages[0];
        let stage2 = &report.stages[1];
        let stage3 = &report.stages[2];
        for candidate in &stage2.candidates {
            let parent =
                stage1.candidates.iter().find(|item| item.candidate_id == candidate.parent_candidate_ids[0]).unwrap();
            assert_eq!(candidate.params.entry, parent.params.entry);
        }
        for candidate in &stage3.candidates {
            assert_eq!(candidate.parent_candidate_ids.len(), 2);
            let entry_parent =
                stage1.candidates.iter().find(|item| item.candidate_id == candidate.parent_candidate_ids[0]).unwrap();
            let exit_parent =
                stage2.candidates.iter().find(|item| item.candidate_id == candidate.parent_candidate_ids[1]).unwrap();
            assert_eq!(candidate.params.entry, entry_parent.params.entry);
            assert_eq!(candidate.params.exits, exit_parent.params.exits);
        }
    }

    #[test]
    fn persisted_report_contains_stage_ids_seeds_bounds_and_reports() {
        let report =
            run_staged_research("BTCUSDT", &synthetic_five_days(), test_config(), RandomizedResearchBounds::default())
                .unwrap();
        let path = std::env::temp_dir().join(format!("staged-research-{}.json", report.run_id));
        persist_staged_research_report(&path, &report).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("stage_id"));
        assert!(raw.contains("parent_candidate_ids"));
        assert!(raw.contains("stage_seed"));
        assert!(raw.contains("bounds"));
        assert!(raw.contains("untouched_oos_confirmation"));
        let _ = std::fs::remove_file(path);
    }
}
