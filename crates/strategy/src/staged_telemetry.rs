//! Read-only status telemetry for the staged JEPA research cycle.
//!
//! This module deliberately does not execute, select, or promote strategies.
//! It records the lifecycle of the existing staged research/backtest call so
//! the runner and UI can expose the same evidence without creating a second
//! safety or promotion path.

use crate::model::BacktestResult;
use crate::staged_research::{ResearchStageKind, StagedResearchReport};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StagedResearchPhase {
    #[default]
    Idle,
    Running,
    Completed,
    Failed,
}

impl StagedResearchPhase {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum StagedPromotionStatus {
    /// Staged telemetry does not create a competing promotion path. The
    /// existing guarded paper promoter remains the sole activation authority.
    #[default]
    NotAttempted,
    Rejected,
    Promoted,
}

impl StagedPromotionStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::NotAttempted => "not_attempted",
            Self::Rejected => "rejected",
            Self::Promoted => "promoted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedStageTelemetry {
    pub stage: ResearchStageKind,
    pub stage_name: String,
    pub candidates_requested: usize,
    pub candidates_evaluated: usize,
    pub finalist_count: usize,
    pub uses_untouched_oos: bool,
}

impl From<&crate::staged_research::ResearchStageReport> for StagedStageTelemetry {
    fn from(stage: &crate::staged_research::ResearchStageReport) -> Self {
        Self {
            stage: stage.stage,
            stage_name: stage.stage.label().to_string(),
            candidates_requested: stage.candidates_requested,
            candidates_evaluated: stage.candidates_evaluated,
            finalist_count: stage.finalist_ids.len(),
            uses_untouched_oos: stage.uses_untouched_oos,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StagedOosTelemetry {
    pub total_return_pct: f64,
    pub profit_factor: f64,
    pub max_drawdown_pct: f64,
    pub campaign_count: usize,
    pub fill_count: usize,
    pub weak_evidence: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StagedResearchTelemetry {
    pub phase: StagedResearchPhase,
    pub current_stage: Option<ResearchStageKind>,
    pub current_stage_name: String,
    pub run_id: Option<String>,
    pub interval_minutes: usize,
    pub candle_count: usize,
    pub candle_data_hash: Option<String>,
    pub generator_version: Option<String>,
    pub generation_seed: Option<u64>,
    pub strategy_spec_hash: Option<String>,
    pub stages: Vec<StagedStageTelemetry>,
    pub oos: Option<StagedOosTelemetry>,
    pub promotion_status: StagedPromotionStatus,
    pub promotion_detail: String,
    pub report_path: Option<String>,
    pub backtest_report_path: Option<String>,
    pub error: Option<String>,
    /// Wall-clock lifecycle markers (Unix seconds), so the UI can expose stale state.
    #[serde(default)]
    pub started_at_ts: Option<i64>,
    #[serde(default)]
    pub updated_at_ts: Option<i64>,
    #[serde(default)]
    pub completed_at_ts: Option<i64>,
    /// Exact five-day replay boundaries used by this run.
    #[serde(default)]
    pub window_start_ts: Option<i64>,
    #[serde(default)]
    pub development_end_ts: Option<i64>,
    #[serde(default)]
    pub oos_start_ts: Option<i64>,
    #[serde(default)]
    pub window_end_ts: Option<i64>,
}

impl Default for StagedResearchTelemetry {
    fn default() -> Self {
        Self {
            phase: StagedResearchPhase::Idle,
            current_stage: None,
            current_stage_name: "idle".to_string(),
            run_id: None,
            interval_minutes: 4,
            candle_count: 0,
            candle_data_hash: None,
            generator_version: None,
            generation_seed: None,
            strategy_spec_hash: None,
            stages: Vec::new(),
            oos: None,
            promotion_status: StagedPromotionStatus::NotAttempted,
            promotion_detail: "No staged research cycle has run".to_string(),
            report_path: None,
            backtest_report_path: None,
            error: None,
            started_at_ts: None,
            updated_at_ts: None,
            completed_at_ts: None,
            window_start_ts: None,
            development_end_ts: None,
            oos_start_ts: None,
            window_end_ts: None,
        }
    }
}

impl StagedResearchTelemetry {
    pub fn begin(&mut self, report_path: impl Into<String>) {
        let now = chrono::Utc::now().timestamp();
        *self = Self {
            phase: StagedResearchPhase::Running,
            current_stage: Some(ResearchStageKind::EntryFinalists),
            current_stage_name: ResearchStageKind::EntryFinalists.label().to_string(),
            interval_minutes: 4,
            report_path: Some(report_path.into()),
            promotion_status: StagedPromotionStatus::NotAttempted,
            promotion_detail: "Telemetry only; guarded paper promotion remains unchanged".to_string(),
            backtest_report_path: None,
            ..Self::default()
        };
        self.started_at_ts = Some(now);
        self.updated_at_ts = Some(now);
    }

    pub fn complete(&mut self, report: &StagedResearchReport) {
        self.phase = StagedResearchPhase::Completed;
        self.current_stage = None;
        self.current_stage_name = "completed".to_string();
        self.run_id = Some(report.run_id.clone());
        self.interval_minutes = report.window.interval_minutes;
        self.candle_count = report.window.candle_count;
        self.candle_data_hash = Some(report.window.candle_data_hash.clone());
        self.generator_version = Some(report.generator_version.clone());
        self.generation_seed = Some(report.seed);
        self.strategy_spec_hash = Some(report.strategy_spec_hash.clone());
        self.stages = report.stages.iter().map(StagedStageTelemetry::from).collect();
        // OOS metrics come only from `update_oos`, after the authoritative
        // staged backtester has frozen development-stage selection. The
        // research report's stage-four audit candidates are intentionally not
        // ranked here, so untouched candles cannot affect telemetry as if
        // they were a selection result.
        self.oos = None;
        self.promotion_status = StagedPromotionStatus::NotAttempted;
        self.promotion_detail =
            "Not attempted by telemetry plumbing; existing guarded paper promotion is the sole activation path"
                .to_string();
        self.error = None;
        self.window_start_ts = Some(report.window.start_ts);
        self.development_end_ts = Some(report.window.development_end_ts);
        self.oos_start_ts = Some(report.window.oos_start_ts);
        self.window_end_ts = Some(report.window.end_ts);
        self.updated_at_ts = Some(chrono::Utc::now().timestamp());
    }

    pub fn enter_stage(&mut self, stage: ResearchStageKind) {
        self.phase = StagedResearchPhase::Running;
        self.current_stage = Some(stage);
        self.current_stage_name = stage.label().to_string();
        self.updated_at_ts = Some(chrono::Utc::now().timestamp());
    }

    pub fn update_oos(&mut self, result: &BacktestResult) {
        let (campaign_count, _, profit_factor) = result.campaign_metrics();
        self.oos = Some(StagedOosTelemetry {
            total_return_pct: result.total_return_pct,
            profit_factor,
            max_drawdown_pct: result.max_drawdown,
            campaign_count,
            fill_count: result.exit_fill_count(),
            weak_evidence: campaign_count < 20,
        });
        self.updated_at_ts = Some(chrono::Utc::now().timestamp());
    }

    pub fn finish(&mut self) {
        self.phase = StagedResearchPhase::Completed;
        self.current_stage = None;
        self.current_stage_name = "completed".to_string();
        let now = chrono::Utc::now().timestamp();
        self.completed_at_ts = Some(now);
        self.updated_at_ts = Some(now);
    }

    pub fn set_promotion(&mut self, status: StagedPromotionStatus, detail: impl Into<String>) {
        self.promotion_status = status;
        self.promotion_detail = detail.into();
    }

    pub fn fail(&mut self, error: impl Into<String>) {
        self.phase = StagedResearchPhase::Failed;
        self.current_stage = None;
        self.current_stage_name = "failed".to_string();
        self.error = Some(error.into());
        self.promotion_status = StagedPromotionStatus::NotAttempted;
        self.promotion_detail = "Not attempted because staged research failed".to_string();
        self.updated_at_ts = Some(chrono::Utc::now().timestamp());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_transitions_are_explicit_and_fail_closed() {
        let mut status = StagedResearchTelemetry::default();
        assert_eq!(status.phase, StagedResearchPhase::Idle);
        assert_eq!(status.promotion_status, StagedPromotionStatus::NotAttempted);

        status.begin("/tmp/staged.json");
        assert_eq!(status.phase, StagedResearchPhase::Running);
        assert_eq!(status.current_stage_name, "entry_finalists");
        assert_eq!(status.report_path.as_deref(), Some("/tmp/staged.json"));
        assert_eq!(status.promotion_status, StagedPromotionStatus::NotAttempted);

        status.fail("insufficient five-day data");
        assert_eq!(status.phase, StagedResearchPhase::Failed);
        assert_eq!(status.current_stage_name, "failed");
        assert!(status.error.is_some());
        assert_eq!(status.promotion_status, StagedPromotionStatus::NotAttempted);
    }
}
