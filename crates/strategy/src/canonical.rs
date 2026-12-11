//! Single deterministic replay contract for JEPA, staged backtests and paper.

use crate::alternative_grid::{
    AlternativeGridEvent, AlternativeGridOpenPosition, AlternativeGridParams, run_alternative_grid_event_stream_range,
};
use crate::model::BacktestResult;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tr_core::Bar;

pub const SOURCE_ONE_MINUTE_BARS: usize = 9_200;
pub const WARMUP_FOUR_MINUTE_BARS: usize = 256;
pub const CAMPAIGN_FOUR_MINUTE_BARS: usize = 1_800;
pub const DEVELOPMENT_FOUR_MINUTE_BARS: usize = 1_200;
pub const OOS_FOUR_MINUTE_BARS: usize = 600;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum StrategySpec {
    AlternativeGrid(AlternativeGridParams),
}

impl StrategySpec {
    pub fn params(self) -> AlternativeGridParams {
        match self {
            Self::AlternativeGrid(p) => p,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayRange {
    pub score_start: usize,
    pub score_end: usize,
    pub activation_ts: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenPositionState {
    pub entry_timestamp: i64,
    pub entry_price: f64,
    pub initial_quantity: f64,
    pub remaining_quantity: f64,
    pub entry_fee: f64,
}

impl From<&AlternativeGridOpenPosition> for OpenPositionState {
    fn from(p: &AlternativeGridOpenPosition) -> Self {
        Self {
            entry_timestamp: p.entry_timestamp,
            entry_price: p.entry_price,
            initial_quantity: p.initial_quantity,
            remaining_quantity: p.remaining_quantity,
            entry_fee: p.entry_fee,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FinalState {
    pub open_position: Option<OpenPositionState>,
    pub ending_equity: f64,
    pub realized_pnl: f64,
    pub total_fees: f64,
    pub event_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayResult {
    pub spec: StrategySpec,
    pub range: ReplayRange,
    pub result: BacktestResult,
    pub events: Vec<AlternativeGridEvent>,
    pub final_state: FinalState,
    pub event_hash: String,
    pub final_state_hash: String,
}

fn hash<T: Serialize + ?Sized>(value: &T) -> String {
    let digest = Sha256::digest(serde_json::to_vec(value).expect("canonical values serialize"));
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[allow(clippy::too_many_arguments)]
pub fn replay(
    symbol: &str,
    candles: &[Bar],
    spec: StrategySpec,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    range: ReplayRange,
) -> Result<ReplayResult, String> {
    if range.score_start < 1 || range.score_start >= range.score_end || range.score_end > candles.len() {
        return Err("canonical replay received an invalid score range".into());
    }
    if candles.len() > SOURCE_ONE_MINUTE_BARS * 2 {
        return Err("canonical replay received unbounded history".into());
    }
    let score_start = range.activation_ts.map_or(range.score_start, |activation_ts| {
        range.score_start.max(candles.partition_point(|bar| bar.ts < activation_ts))
    });
    if score_start >= range.score_end {
        return Err("canonical replay activation is outside the scored range".into());
    }
    let raw = run_alternative_grid_event_stream_range(
        symbol,
        4,
        candles,
        spec.params(),
        capital,
        allocation,
        slippage_bps,
        commission,
        score_start,
        range.score_end,
    )?;
    // Activation is applied to the replay range itself, not merely to the
    // returned event vector. This keeps result metrics, cash/equity, open
    // state, and hashes free of historical pre-activation fills.
    let events = raw.events;
    let total_fees = events.iter().map(|event| event.fee).sum::<f64>();
    let realized_pnl = raw.result.ending_equity - capital;
    let final_state = FinalState {
        open_position: raw.open_position.as_ref().map(Into::into),
        ending_equity: raw.result.ending_equity,
        realized_pnl,
        total_fees,
        event_count: events.len(),
    };
    Ok(ReplayResult {
        spec,
        range,
        result: raw.result,
        event_hash: hash(&events),
        final_state_hash: hash(&final_state),
        events,
        final_state,
    })
}

pub fn event_hash(events: &[AlternativeGridEvent]) -> String {
    hash(events)
}
pub fn final_state_hash(state: &FinalState) -> String {
    hash(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn bars() -> Vec<Bar> {
        (0..80)
            .map(|i| {
                let c = 100.0 + (i as f64 * 0.07).sin() * 2.0 + i as f64 * 0.03;
                Bar { ts: i * 240, open: c, high: c + 0.4, low: c - 0.4, close: c, volume: 10.0 }
            })
            .collect()
    }
    #[test]
    fn hashes_are_deterministic_and_self_consistent() {
        let b = bars();
        let r = ReplayRange { score_start: 1, score_end: b.len(), activation_ts: None };
        let a = replay(
            "BTCUSDT",
            &b,
            StrategySpec::AlternativeGrid(AlternativeGridParams::default()),
            1000.0,
            0.95,
            2.0,
            0.0006,
            r,
        )
        .unwrap();
        let z = replay("BTCUSDT", &b, a.spec, 1000.0, 0.95, 2.0, 0.0006, r).unwrap();
        assert_eq!(a.event_hash, z.event_hash);
        assert_eq!(a.final_state_hash, z.final_state_hash);
        assert_eq!(a.event_hash, event_hash(&a.events));
        assert_eq!(a.final_state_hash, final_state_hash(&a.final_state));
    }
    #[test]
    fn activation_removes_historical_events() {
        let b = bars();
        let r = replay(
            "BTCUSDT",
            &b,
            StrategySpec::AlternativeGrid(AlternativeGridParams::default()),
            1000.0,
            0.95,
            2.0,
            0.0006,
            ReplayRange { score_start: 1, score_end: b.len(), activation_ts: Some(b[40].ts) },
        )
        .unwrap();
        assert!(r.events.iter().all(|e| e.timestamp >= b[40].ts));
        let baseline = replay(
            "BTCUSDT",
            &b,
            StrategySpec::AlternativeGrid(AlternativeGridParams::default()),
            1000.0,
            0.95,
            2.0,
            0.0006,
            ReplayRange { score_start: 40, score_end: b.len(), activation_ts: None },
        )
        .unwrap();
        assert_eq!(r.event_hash, baseline.event_hash);
        assert_eq!(r.final_state_hash, baseline.final_state_hash);
    }

    #[test]
    fn paper_adapter_matches_canonical_event_and_final_state_hashes() {
        let b = bars();
        let params = AlternativeGridParams::default();
        let range = ReplayRange { score_start: 1, score_end: b.len(), activation_ts: None };
        let research =
            replay("BTCUSDT", &b, StrategySpec::AlternativeGrid(params), 1_000.0, 0.95, 2.0, 0.0006, range).unwrap();
        let mut paper =
            crate::alternative_paper::AlternativePaperAdapter::new(params, 1_000.0, 0.95, 2.0, 0.0006).unwrap();
        let (paper_events, paper_position) = paper.on_completed_event_stream("BTCUSDT", &b).unwrap();
        assert_eq!(event_hash(&research.events), event_hash(&paper_events));
        let paper_state = FinalState {
            open_position: paper_position.as_ref().map(Into::into),
            ending_equity: research.final_state.ending_equity,
            realized_pnl: research.final_state.realized_pnl,
            total_fees: research.final_state.total_fees,
            event_count: paper_events.len(),
        };
        assert_eq!(final_state_hash(&research.final_state), final_state_hash(&paper_state));
    }
}
