//! Production paper adapter for staged `AlternativeGridParams` strategies.
//!
//! The adapter deliberately delegates candle interpretation to the exact
//! replay used by JEPA/staged research.  This prevents a second, subtly
//! different signal implementation in the paper loop.  Only completed 4m
//! candles are accepted; a result observed at candle `n` is exposed for the
//! next candle (`n + 1`).  The returned fills are paper fills and must be
//! submitted through the existing paper-only order boundary.

use crate::alternative_grid::{AlternativeGridEvent, AlternativeGridOpenPosition, AlternativeGridParams};
use crate::canonical::{ReplayRange, StrategySpec, replay};
use crate::model::Trade;
use tr_core::Bar;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlternativePaperAction {
    Wait,
    SubmitNextCandle,
}

#[derive(Debug, Clone)]
pub struct AlternativePaperAdapter {
    params: AlternativeGridParams,
    capital: f64,
    allocation: f64,
    slippage_bps: f64,
    commission: f64,
    processed_candles: usize,
    emitted_trades: usize,
    last_completed_ts: Option<i64>,
    last_event_ts: i64,
}

impl AlternativePaperAdapter {
    pub fn new(
        params: AlternativeGridParams,
        capital: f64,
        allocation: f64,
        slippage_bps: f64,
        commission: f64,
    ) -> Result<Self, String> {
        params.validate()?;
        Ok(Self {
            params,
            capital,
            allocation,
            slippage_bps,
            commission,
            processed_candles: 0,
            emitted_trades: 0,
            last_completed_ts: None,
            last_event_ts: i64::MIN,
        })
    }

    pub fn params(&self) -> AlternativeGridParams {
        self.params
    }
    pub fn last_completed_ts(&self) -> Option<i64> {
        self.last_completed_ts
    }
    pub fn emitted_trades(&self) -> usize {
        self.emitted_trades
    }

    /// Public transition API used by the stateful paper loop. It is the same
    /// replay primitive as staged research, including next-candle execution,
    /// fees, slippage, partial exits, and open-position state.
    pub fn on_completed_event_stream(
        &mut self,
        symbol: &str,
        candles: &[Bar],
    ) -> Result<(Vec<AlternativeGridEvent>, Option<AlternativeGridOpenPosition>), String> {
        if candles.len() < 2 || candles.windows(2).any(|w| w[1].ts <= w[0].ts) {
            return Err("alternative paper adapter requires chronological completed 4m candles".into());
        }
        let replay = replay(
            symbol,
            candles,
            StrategySpec::AlternativeGrid(self.params),
            self.capital,
            self.allocation,
            self.slippage_bps,
            self.commission,
            ReplayRange { score_start: 1, score_end: candles.len(), activation_ts: None },
        )?;
        let events: Vec<_> = replay.events.into_iter().filter(|event| event.timestamp > self.last_event_ts).collect();
        if let Some(ts) = events.iter().map(|event| event.timestamp).max() {
            self.last_event_ts = ts;
        }
        self.last_completed_ts = candles.last().map(|bar| bar.ts);
        Ok((
            events,
            replay.final_state.open_position.as_ref().map(|position| AlternativeGridOpenPosition {
                entry_timestamp: position.entry_timestamp,
                entry_price: position.entry_price,
                initial_quantity: position.initial_quantity,
                remaining_quantity: position.remaining_quantity,
                entry_fee: position.entry_fee,
            }),
        ))
    }

    /// Evaluate exactly the same replay primitive as staged JEPA. `candles`
    /// must contain completed 4m bars only. New exits are returned only after
    /// the next candle is available, matching next-candle fills.
    pub fn on_completed_candles(
        &mut self,
        symbol: &str,
        candles: &[Bar],
    ) -> Result<(AlternativePaperAction, Vec<Trade>), String> {
        if candles.len() < 2 || candles.windows(2).any(|w| w[1].ts <= w[0].ts) {
            return Err("alternative paper adapter requires chronological completed 4m candles".into());
        }
        if candles.last().unwrap().ts % (4 * 60) != 0 {
            return Err("alternative paper adapter rejected non-4m-aligned candle".into());
        }
        if candles.len() <= self.processed_candles {
            return Ok((AlternativePaperAction::Wait, Vec::new()));
        }
        let scored_end = candles.len();
        let result = replay(
            symbol,
            candles,
            StrategySpec::AlternativeGrid(self.params),
            self.capital,
            self.allocation,
            self.slippage_bps,
            self.commission,
            ReplayRange { score_start: 1, score_end: scored_end, activation_ts: None },
        )?
        .result;
        let new_trades = result.trades.into_iter().skip(self.emitted_trades).collect::<Vec<_>>();
        self.processed_candles = candles.len();
        self.last_completed_ts = candles.last().map(|bar| bar.ts);
        self.emitted_trades += new_trades.len();
        Ok((
            if new_trades.is_empty() { AlternativePaperAction::Wait } else { AlternativePaperAction::SubmitNextCandle },
            new_trades,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alternative_grid::run_alternative_grid_backtest;

    fn bars() -> Vec<Bar> {
        (0..80)
            .map(|i| {
                let close = 100.0 + ((i as f64) * 0.07).sin() * 2.0 + i as f64 * 0.03;
                Bar { ts: i * 240, open: close, high: close + 0.4, low: close - 0.4, close, volume: 10.0 }
            })
            .collect()
    }

    #[test]
    fn adapter_uses_same_replay_as_staged_engine() {
        let candles = bars();
        let params = AlternativeGridParams::default();
        let expected =
            run_alternative_grid_backtest("BTCUSDT", 4, &candles, params, 1_000.0, 0.95, 2.0, 0.0006).unwrap();
        let mut adapter = AlternativePaperAdapter::new(params, 1_000.0, 0.95, 2.0, 0.0006).unwrap();
        let (_, trades) = adapter.on_completed_candles("BTCUSDT", &candles).unwrap();
        assert_eq!(trades.len(), expected.trades.len());
        for (actual, reference) in trades.iter().zip(expected.trades.iter()) {
            assert_eq!(serde_json::to_value(actual).unwrap(), serde_json::to_value(reference).unwrap());
        }
        assert_eq!(adapter.last_completed_ts(), candles.last().map(|bar| bar.ts));
    }

    #[test]
    fn adapter_does_not_fill_on_signal_only_candle() {
        let candles = bars();
        let params = AlternativeGridParams::default();
        let mut adapter = AlternativePaperAdapter::new(params, 1_000.0, 0.95, 2.0, 0.0006).unwrap();
        let (_, first) = adapter.on_completed_candles("BTCUSDT", &candles[..candles.len() - 1]).unwrap();
        let (_, second) = adapter.on_completed_candles("BTCUSDT", &candles).unwrap();
        assert!(first.iter().all(|trade| trade.entry_time != candles.last().unwrap().ts.to_string()));
        assert_eq!(
            first.len() + second.len(),
            run_alternative_grid_backtest("BTCUSDT", 4, &candles, params, 1_000.0, 0.95, 2.0, 0.0006)
                .unwrap()
                .trades
                .len()
        );
    }

    #[test]
    fn event_stream_exposes_same_transitions_and_open_state() {
        let candles = bars();
        let params = AlternativeGridParams::default();
        let replay = crate::alternative_grid::run_alternative_grid_event_stream_range(
            "BTCUSDT",
            4,
            &candles,
            params,
            1_000.0,
            0.95,
            2.0,
            0.0006,
            1,
            candles.len(),
        )
        .unwrap();
        let mut adapter = AlternativePaperAdapter::new(params, 1_000.0, 0.95, 2.0, 0.0006).unwrap();
        let (events, open) = adapter.on_completed_event_stream("BTCUSDT", &candles).unwrap();
        assert_eq!(events, replay.events);
        assert_eq!(open, replay.open_position);
        assert!(events.iter().all(|event| event.quantity > 0.0 && event.price > 0.0));
    }
}
