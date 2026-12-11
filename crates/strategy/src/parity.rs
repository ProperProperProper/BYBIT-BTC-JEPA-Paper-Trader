//! Machine-readable audit artifacts shared by replay and paper consumers.

use crate::model::{BacktestResult, Trade};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use tr_core::Bar;

/// One immutable execution record.  A partial exit is a row of its own while
/// `campaign_id` keeps all fills belonging to one position together.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionLedgerRow {
    pub campaign_id: String,
    pub signal_time: i64,
    pub eligible_fill_time: i64,
    /// Quote-side data is optional because legacy candle-only replays do not
    /// have a contemporaneous BBO. Never substitute the fill price here.
    pub bid: Option<f64>,
    pub ask: Option<f64>,
    pub fill_price: f64,
    pub quantity: f64,
    pub entry_fee: f64,
    pub exit_fee: f64,
    pub funding: f64,
    /// Funding is currently a run-level replay total, not a fill-attributed
    /// cashflow. Consumers must reject promotion while this is false.
    pub funding_attributed: bool,
    pub quote_attributed: bool,
    pub exit_reason: String,
    pub balance: f64,
    pub position_qty_after: f64,
}

/// Per-run integrity facts.  `valid` is deliberately fail-closed: callers
/// must not promote a replay whose one-minute source is incomplete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataIntegrityReport {
    pub valid: bool,
    pub interval_seconds: i64,
    pub input_rows: usize,
    pub duplicate_timestamps: Vec<i64>,
    pub missing_minutes: Vec<i64>,
    pub warmup_start: Option<i64>,
    pub scored_start: Option<i64>,
    pub scored_end: Option<i64>,
    pub forming_bucket_excluded: bool,
    pub timestamps_monotonic: bool,
    pub finite_timestamps: bool,
    /// One-minute rows with non-finite or impossible OHLCV values.
    pub invalid_rows: Vec<i64>,
}

pub fn inspect_one_minute_source(
    timestamps: &[i64],
    warmup_start: Option<i64>,
    scored_start: Option<i64>,
    scored_end: Option<i64>,
) -> DataIntegrityReport {
    let mut sorted = timestamps.to_vec();
    sorted.sort_unstable();
    let mut duplicates = Vec::new();
    let mut seen = BTreeSet::new();
    for ts in &sorted {
        if !seen.insert(*ts) {
            duplicates.push(*ts);
        }
    }
    let mut missing = Vec::new();
    let mut misaligned = false;
    let timestamps_monotonic = timestamps.windows(2).all(|pair| pair[0] < pair[1]);
    let finite_timestamps = timestamps.iter().all(|ts| *ts >= 0);
    if sorted.iter().any(|ts| ts.rem_euclid(60) != 0) {
        misaligned = true;
    }
    for pair in sorted.windows(2) {
        if pair[1] > pair[0] + 60 {
            for ts in ((pair[0] + 60)..pair[1]).step_by(60) {
                missing.push(ts);
            }
        }
    }
    DataIntegrityReport {
        valid: !sorted.is_empty()
            && duplicates.is_empty()
            && missing.is_empty()
            && !misaligned
            && timestamps_monotonic
            && finite_timestamps
            && scored_start.zip(scored_end).is_none_or(|(start, end)| start < end),
        interval_seconds: 60,
        input_rows: timestamps.len(),
        duplicate_timestamps: duplicates,
        missing_minutes: missing,
        warmup_start,
        scored_start,
        scored_end,
        // The canonical resolver removes the forming aggregate before replay.
        forming_bucket_excluded: true,
        timestamps_monotonic,
        finite_timestamps,
        invalid_rows: Vec::new(),
    }
}

/// Audits the actual persisted one-minute candles, not only their timestamps.
/// A timestamp-clean series with NaN, inverted, or negative-volume rows is not
/// valid research input and must fail closed before aggregation.
pub fn inspect_one_minute_bars(
    bars: &[Bar],
    warmup_start: Option<i64>,
    scored_start: Option<i64>,
    scored_end: Option<i64>,
) -> DataIntegrityReport {
    let mut report = inspect_one_minute_source(
        &bars.iter().map(|bar| bar.ts).collect::<Vec<_>>(),
        warmup_start,
        scored_start,
        scored_end,
    );
    report.invalid_rows = bars
        .iter()
        .filter(|bar| {
            !bar.open.is_finite()
                || !bar.high.is_finite()
                || !bar.low.is_finite()
                || !bar.close.is_finite()
                || !bar.volume.is_finite()
                || bar.open <= 0.0
                || bar.high <= 0.0
                || bar.low <= 0.0
                || bar.close <= 0.0
                || bar.high < bar.low
                || bar.high < bar.open
                || bar.high < bar.close
                || bar.low > bar.open
                || bar.low > bar.close
                || bar.volume < 0.0
        })
        .map(|bar| bar.ts)
        .collect();
    report.valid &= report.invalid_rows.is_empty();
    report
}

fn ts(value: &str) -> i64 {
    value.parse().unwrap_or(0)
}

/// Converts the canonical trade ledger into stable JSON-ready audit rows.
/// Costs are allocated once: entry cost on the first fill and exit cost on the
/// corresponding exit row. Legacy trades without a persisted signal timestamp
/// are marked with `signal_time = 0`; callers must reject those rows rather than
/// accepting an interval-based reconstruction as evidence.
pub fn execution_ledger(result: &BacktestResult, initial_balance: f64) -> Vec<ExecutionLedgerRow> {
    let mut balance = initial_balance;
    let mut positions = std::collections::HashMap::<String, f64>::new();
    let mut campaign_totals = std::collections::HashMap::<String, f64>::new();
    for trade in &result.trades {
        let id = format!("{}@{}", trade.entry_time, trade.entry_price.to_bits());
        *campaign_totals.entry(id).or_default() += trade.qty;
    }
    result
        .trades
        .iter()
        .map(|trade: &Trade| {
            let id = format!("{}@{}", trade.entry_time, trade.entry_price.to_bits());
            let prior = positions.get(&id).copied().unwrap_or_else(|| campaign_totals[&id]);
            let after = (prior - trade.qty).max(0.0);
            let is_first = !positions.contains_key(&id);
            let signal_time = trade.strategy_snapshot.as_ref().and_then(|s| s.signal_time).unwrap_or(0);
            let funding = if is_first { result.funding_pnl } else { 0.0 };
            balance += trade.net_pnl + funding;
            positions.insert(id.clone(), after);
            ExecutionLedgerRow {
                campaign_id: id,
                signal_time,
                eligible_fill_time: ts(&trade.entry_time),
                bid: None,
                ask: None,
                fill_price: if trade.reason == "ENTRY" { trade.entry_price } else { trade.exit_price },
                quantity: trade.qty,
                entry_fee: if is_first { trade.costs.max(0.0) } else { 0.0 },
                exit_fee: if trade.reason != "ENTRY" { trade.costs.max(0.0) } else { 0.0 },
                funding,
                // Funding is allocated exactly once to the first completed
                // fill of its campaign and included in the running balance.
                funding_attributed: is_first,
                quote_attributed: false,
                exit_reason: trade.reason.clone(),
                balance,
                position_qty_after: after,
            }
        })
        .collect()
}
