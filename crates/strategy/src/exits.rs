use crate::jepa::JepaForecast;
use crate::model::{GridLevels, StrategyParams, TradeDirection};

/// One causal decision from the shared adaptive exit engine. Hard risk and
/// direction reversal decisions are always full exits; profit-taking decisions
/// may reduce the position while keeping one position open.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AdaptiveExitAction {
    Hold,
    Partial { fraction: f64, reason: &'static str },
    Full { reason: &'static str },
}

#[derive(Debug, Clone, Copy)]
pub struct AdaptiveExitInput<'a> {
    pub direction: TradeDirection,
    pub entry_price: f64,
    pub current_price: f64,
    pub qty: f64,
    pub initial_qty: f64,
    pub exit_stage: u8,
    pub bar_time: i64,
    pub last_exit_bar_time: Option<i64>,
    pub risk_reason: Option<&'a str>,
    pub strategy_exit: bool,
    pub reversal: bool,
    pub grid: Option<&'a GridLevels>,
    pub jepa: Option<&'a JepaForecast>,
}

fn stable_reason(reason: Option<&str>) -> &'static str {
    match reason {
        Some("TAKE_PROFIT") => "TAKE_PROFIT",
        Some("PROFIT_LOCK") => "PROFIT_LOCK",
        Some("TRAILING_STOP") => "TRAILING_STOP",
        Some("OPEN_CROSSED_GRID_DOWN") => "OPEN_CROSSED_GRID_DOWN",
        Some("OPEN_CROSSED_GRID_UP") => "OPEN_CROSSED_GRID_UP",
        Some("STOP_LOSS") => "STOP_LOSS",
        _ => "GRID_EXIT",
    }
}

fn dynamic_partial_fraction(input: &AdaptiveExitInput<'_>, adverse_jepa: f64) -> f64 {
    let continuation = 0.0;
    let progress = if input.entry_price > 0.0 {
        match input.direction {
            TradeDirection::Long => ((input.current_price / input.entry_price) - 1.0).max(0.0),
            TradeDirection::Short => ((input.entry_price / input.current_price.max(1e-9)) - 1.0).max(0.0),
            TradeDirection::Unified => ((input.current_price / input.entry_price) - 1.0).max(0.0),
        }
    } else {
        0.0
    };
    let grid_spacing = input
        .grid
        .and_then(|grid| {
            let mut levels = grid.levels.iter().copied().filter(|level| match input.direction {
                TradeDirection::Long => *level > input.entry_price,
                TradeDirection::Short => *level < input.entry_price,
                TradeDirection::Unified => *level > input.entry_price,
            });
            let target = match input.direction {
                TradeDirection::Long => levels.next(),
                TradeDirection::Short => levels.next_back(),
                TradeDirection::Unified => levels.next(),
            }?;
            Some((target - input.entry_price).abs() / input.entry_price.max(1e-9))
        })
        .unwrap_or(0.0);
    // Continuation confidence keeps a larger runner; adverse JEPA confidence
    // scales out faster. Progress and grid spacing make the tranche respond to
    // the current move rather than using a fixed percentage of the position.
    let base = 0.28 + (1.0 - continuation) * 0.22 + adverse_jepa * 0.28;
    let progress_adjustment = (progress / grid_spacing.max(0.004)).clamp(0.0, 1.0) * 0.12;
    (base + progress_adjustment).clamp(0.20, 0.78)
}

/// Shared paper/backtest/optimizer exit policy. It is intentionally pure: all
/// inputs are from the entry snapshot, the current quote, a completed-candle
/// grid, and the latest completed-candle JEPA forecast.
pub fn adaptive_exit_decision(input: AdaptiveExitInput<'_>) -> AdaptiveExitAction {
    if input.qty <= 0.0 || input.entry_price <= 0.0 || input.current_price <= 0.0 {
        return AdaptiveExitAction::Hold;
    }
    if matches!(input.risk_reason, Some("STOP_LOSS")) {
        return AdaptiveExitAction::Full { reason: "STOP_LOSS" };
    }
    if input.reversal {
        return AdaptiveExitAction::Full { reason: "DIRECTION_REVERSAL" };
    }
    // JEPA is disabled. Exits are driven only by causal price/risk/grid data.
    let adverse_jepa = 0.0;
    let risk_profit = matches!(input.risk_reason, Some("TAKE_PROFIT" | "PROFIT_LOCK" | "TRAILING_STOP"));
    let new_bar = input.last_exit_bar_time != Some(input.bar_time);
    if adverse_jepa >= 0.78 {
        return AdaptiveExitAction::Full {
            reason: if matches!(input.direction, TradeDirection::Long) {
                "JEPA_BEARISH_EXIT"
            } else {
                "JEPA_BULLISH_EXIT"
            },
        };
    }
    if !new_bar {
        return AdaptiveExitAction::Hold;
    }
    if input.strategy_exit && !risk_profit {
        // A normal grid/SMA invalidation scales out first. The runner remains
        // protected by the ratcheting risk engine, while reversals and hard
        // risk exits still take the full position elsewhere above.
        return AdaptiveExitAction::Partial {
            fraction: dynamic_partial_fraction(&input, adverse_jepa),
            reason: "GRID_EXIT",
        };
    }
    if adverse_jepa >= 0.50 {
        return AdaptiveExitAction::Partial {
            fraction: dynamic_partial_fraction(&input, adverse_jepa),
            reason: if matches!(input.direction, TradeDirection::Long) {
                "JEPA_BEARISH_PARTIAL"
            } else {
                "JEPA_BULLISH_PARTIAL"
            },
        };
    }
    if risk_profit {
        if input.exit_stage >= 2 {
            return AdaptiveExitAction::Full { reason: stable_reason(input.risk_reason) };
        }
        return AdaptiveExitAction::Partial {
            fraction: dynamic_partial_fraction(&input, 0.0),
            reason: if input.risk_reason.is_some() { stable_reason(input.risk_reason) } else { "GRID_PARTIAL_EXIT" },
        };
    }
    AdaptiveExitAction::Hold
}

/// Rounds an adaptive tranche to the Bybit BTCUSDT quantity step. A tranche
/// never consumes the final minimum lot; that remainder is reserved for the
/// full-exit path.
pub fn rounded_partial_qty(qty: f64, fraction: f64) -> f64 {
    const STEP: f64 = 0.001;
    const MIN: f64 = 0.001;
    if qty < MIN * 2.0 {
        return 0.0;
    }
    let max_partial = (qty - MIN).max(0.0);
    let rounded = ((qty * fraction).min(max_partial) / STEP).floor() * STEP;
    if rounded >= MIN { rounded.min(max_partial) } else { 0.0 }
}

/// Allocates the original entry fee across a partial fill and returns the
/// fee-inclusive accounting values used by paper and backtest execution.
#[allow(clippy::too_many_arguments)]
pub fn exit_fill_accounting(
    direction: TradeDirection,
    entry_price: f64,
    exit_price: f64,
    qty: f64,
    initial_qty: f64,
    total_entry_fee: f64,
    exit_fee: f64,
    leverage: f64,
) -> (f64, f64, f64, f64, f64) {
    let entry_fee = if initial_qty > 0.0 { total_entry_fee * (qty / initial_qty).clamp(0.0, 1.0) } else { 0.0 };
    let gross = match direction {
        TradeDirection::Long => (exit_price - entry_price) * qty,
        TradeDirection::Short => (entry_price - exit_price) * qty,
        TradeDirection::Unified => (exit_price - entry_price) * qty,
    };
    let costs = entry_fee + exit_fee;
    let net = gross - costs;
    let released_margin = entry_price * qty / leverage.max(1.0);
    (gross, costs, net, released_margin, entry_fee)
}

/// Evaluates intrabar risk exits and JEPA-compatible dynamic trailing stops.
#[derive(Debug, Clone)]
pub struct RiskTracker {
    pub symbol: String,
    pub entry_price: f64,
    pub qty: f64,
    pub peak_price: f64,
    pub params: StrategyParams,
}

impl RiskTracker {
    /// Approximate round-trip taker fees plus a small execution buffer. This is
    /// deliberately expressed as an underlying-price move, not a leveraged
    /// return, so a protected trade cannot give back its fee budget.
    const PROFIT_LOCK_BUFFER_PCT: f64 = 0.0015;

    pub fn new(symbol: String, entry_price: f64, qty: f64, params: StrategyParams) -> Self {
        Self { symbol, entry_price, qty, peak_price: entry_price, params }
    }

    /// Evaluates executable intrabar risk exits without consuming a signal bar.
    pub fn evaluate_intrabar_exit(&mut self, current_price: f64) -> Option<&'static str> {
        if self.qty <= 0.0 || self.entry_price <= 0.0 || current_price <= 0.0 {
            return None;
        }

        let short = matches!(self.params.direction, crate::model::TradeDirection::Short);
        if short {
            self.peak_price = self.peak_price.min(current_price);
        } else if current_price > self.peak_price {
            self.peak_price = current_price;
        }

        // The hard stop always remains active.
        if self.params.stop_loss_pct > 0.0
            && ((short && current_price >= self.entry_price * (1.0 + self.params.stop_loss_pct))
                || (!short && current_price <= self.entry_price * (1.0 - self.params.stop_loss_pct)))
        {
            return Some("STOP_LOSS");
        }

        // A configured take-profit remains an executable win even after the
        // adaptive trail has armed. The trail protects a reversal; it must not
        // suppress a target that has already been reached.
        if self.params.take_profit_pct > 0.0
            && if short {
                current_price <= self.entry_price * (1.0 - self.params.take_profit_pct)
            } else {
                current_price >= self.entry_price * (1.0 + self.params.take_profit_pct)
            }
        {
            return Some("TAKE_PROFIT");
        }

        // Protect a small realized edge before waiting for the much larger
        // configured trailing activation. At 11x isolated leverage, a modest
        // underlying move is already material P&L; waiting for the raw
        // multi-percent activation can turn a winning trade into a loss.
        if self.profit_lock_armed()
            && ((short && current_price >= self.profit_lock_price())
                || (!short && current_price <= self.profit_lock_price()))
        {
            return Some("PROFIT_LOCK");
        }

        // Once activated, the ratchet replaces fixed take-profit and exits only
        // after a pullback from the highest observed price.
        let trailing_armed = self.is_trailing_armed();
        let trailing_stop = self.adaptive_trailing_stop_pct();

        if trailing_armed
            && ((short && current_price >= self.peak_price * (1.0 + trailing_stop))
                || (!short && current_price <= self.peak_price * (1.0 - trailing_stop)))
        {
            return Some("TRAILING_STOP");
        }

        None
    }

    /// Returns whether the trailing stop is currently armed.
    pub fn is_trailing_armed(&self) -> bool {
        let activation = self.adaptive_trailing_activation_pct();
        activation > 0.0
            && self.params.trailing_stop_pct > 0.0
            && if matches!(self.params.direction, crate::model::TradeDirection::Short) {
                self.peak_price <= self.entry_price * (1.0 - activation)
            } else {
                self.peak_price >= self.entry_price * (1.0 + activation)
            }
    }

    /// Returns the current stop level if trailing is armed.
    pub fn trailing_stop_price(&self) -> Option<f64> {
        if self.is_trailing_armed() {
            let trail = self.adaptive_trailing_stop_pct();
            Some(if matches!(self.params.direction, crate::model::TradeDirection::Short) {
                self.peak_price * (1.0 + trail)
            } else {
                self.peak_price * (1.0 - trail)
            })
        } else if self.profit_lock_armed() {
            Some(self.profit_lock_price())
        } else {
            None
        }
    }

    /// Starts protecting profit at the smaller of the configured activation
    /// and a volatility-safe early threshold derived from take-profit. This
    /// keeps old persisted strategies safe while allowing the optimizer to
    /// tighten the threshold further when evidence supports it.
    pub fn adaptive_trailing_activation_pct(&self) -> f64 {
        // Adaptive targets can be much smaller than the legacy 3% default.
        // Arm the rebound ratchet at half of the current target so a move that
        // nearly reaches TP cannot give back its available profit unchecked.
        self.params.trailing_activation_pct.min(self.params.take_profit_pct.max(0.002) * 0.50).max(0.001)
    }

    /// A tighter trail is used after the adaptive activation point. The raw
    /// configured trail remains an upper bound, never a reason to leave a
    /// profitable BTC move unprotected.
    pub fn adaptive_trailing_stop_pct(&self) -> f64 {
        self.params.trailing_stop_pct.min(self.adaptive_trailing_activation_pct() * 0.5).max(0.0008)
    }

    pub fn profit_lock_armed(&self) -> bool {
        let activation =
            (self.params.take_profit_pct * 0.50).clamp(0.001, 0.004).min(self.adaptive_trailing_activation_pct());
        if matches!(self.params.direction, crate::model::TradeDirection::Short) {
            self.peak_price <= self.entry_price * (1.0 - activation)
        } else {
            self.peak_price >= self.entry_price * (1.0 + activation)
        }
    }

    pub fn profit_lock_price(&self) -> f64 {
        let short = matches!(self.params.direction, crate::model::TradeDirection::Short);
        if short {
            self.entry_price * (1.0 - Self::PROFIT_LOCK_BUFFER_PCT)
        } else {
            self.entry_price * (1.0 + Self::PROFIT_LOCK_BUFFER_PCT)
        }
    }

    /// Returns the executable underlying price for an intrabar risk trigger.
    /// The candle may continue past the trigger before it closes; using the
    /// close would introduce a directionally wrong fill, especially for
    /// shorts that touched profit and then rebounded.
    pub fn executable_exit_price(&self, reason: &str, trigger_price: f64) -> f64 {
        match reason {
            "STOP_LOSS" => {
                if matches!(self.params.direction, crate::model::TradeDirection::Short) {
                    self.entry_price * (1.0 + self.params.stop_loss_pct)
                } else {
                    self.entry_price * (1.0 - self.params.stop_loss_pct)
                }
            }
            "TAKE_PROFIT" => {
                if matches!(self.params.direction, crate::model::TradeDirection::Short) {
                    self.entry_price * (1.0 - self.params.take_profit_pct)
                } else {
                    self.entry_price * (1.0 + self.params.take_profit_pct)
                }
            }
            "PROFIT_LOCK" => self.profit_lock_price(),
            "TRAILING_STOP" => self.trailing_stop_price().unwrap_or(trigger_price),
            _ => trigger_price,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AdaptiveExitAction, AdaptiveExitInput, RiskTracker, adaptive_exit_decision, exit_fill_accounting,
        rounded_partial_qty,
    };
    use crate::model::{StrategyParams, TradeDirection};

    #[test]
    fn adverse_first_intrabar_order_hits_stop_for_both_directions() {
        let mut long_params = StrategyParams::default();
        long_params.direction = TradeDirection::Long;
        long_params.stop_loss_pct = 0.01;
        long_params.take_profit_pct = 0.01;
        let mut long = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, long_params.clone());
        assert_eq!(long.evaluate_intrabar_exit(99.0), Some("STOP_LOSS"));

        let mut short_params = long_params;
        short_params.direction = TradeDirection::Short;
        let mut short = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, short_params);
        assert_eq!(short.evaluate_intrabar_exit(101.0), Some("STOP_LOSS"));
    }

    #[test]
    fn partial_exit_rounding_preserves_minimum_lot() {
        assert_eq!(rounded_partial_qty(0.001, 0.5), 0.0);
        assert_eq!(rounded_partial_qty(0.002, 0.5), 0.001);
        assert!(rounded_partial_qty(1.0, 0.5) <= 0.999);
    }

    #[test]
    fn fee_and_leverage_accounting_uses_underlying_pnl_and_margin() {
        let (gross, costs, net, released_margin, entry_fee) =
            exit_fill_accounting(TradeDirection::Long, 100.0, 101.0, 1.0, 1.0, 0.055, 0.055, 11.0);
        assert!((gross - 1.0).abs() < 1e-12);
        assert!((costs - 0.11).abs() < 1e-12);
        assert!((net - 0.89).abs() < 1e-12);
        assert!((released_margin - (100.0 / 11.0)).abs() < 1e-12);
        assert!((entry_fee - 0.055).abs() < 1e-12);
    }

    fn short_params() -> StrategyParams {
        StrategyParams {
            direction: TradeDirection::Short,
            stop_loss_pct: 0.10,
            take_profit_pct: 0.05,
            trailing_activation_pct: 0.03,
            trailing_stop_pct: 0.02,
            ..StrategyParams::default()
        }
    }

    #[test]
    fn short_take_profit_and_stop_are_inverted() {
        let mut tp_params = short_params();
        tp_params.trailing_activation_pct = 0.0;
        let mut tracker = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, tp_params);
        assert_eq!(tracker.evaluate_intrabar_exit(94.0), Some("TAKE_PROFIT"));

        let mut tracker = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, short_params());
        assert_eq!(tracker.evaluate_intrabar_exit(111.0), Some("STOP_LOSS"));
    }

    #[test]
    fn short_trailing_ratchets_down_and_exits_on_rebound() {
        let mut tracker = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, short_params());
        assert_eq!(tracker.evaluate_intrabar_exit(96.0), None);
        assert!(tracker.is_trailing_armed());
        assert_eq!(tracker.peak_price, 96.0);
        // The ratchet is now derived from half of the active 5% TP (2.5%
        // activation, 1.25% trail), not a fixed legacy distance.
        assert!((tracker.trailing_stop_price().unwrap() - 97.2).abs() < 1e-9);
        assert_eq!(tracker.evaluate_intrabar_exit(98.0), Some("TRAILING_STOP"));
    }

    #[test]
    fn early_profit_lock_protects_short_before_large_trailing_activation() {
        let mut tracker = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, short_params());
        assert!(!tracker.is_trailing_armed());
        assert_eq!(tracker.evaluate_intrabar_exit(99.5), None);
        assert!(tracker.profit_lock_armed());
        assert!((tracker.profit_lock_price() - 99.85).abs() < 1e-9);
        assert_eq!(tracker.evaluate_intrabar_exit(99.86), Some("PROFIT_LOCK"));
    }

    #[test]
    fn early_profit_lock_protects_long_before_large_trailing_activation() {
        let mut params = short_params();
        params.direction = crate::model::TradeDirection::Long;
        let mut tracker = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, params);
        assert_eq!(tracker.evaluate_intrabar_exit(100.5), None);
        assert!(tracker.profit_lock_armed());
        assert!((tracker.profit_lock_price() - 100.15).abs() < 1e-9);
        assert_eq!(tracker.evaluate_intrabar_exit(100.15), Some("PROFIT_LOCK"));
    }

    #[test]
    fn intrabar_exit_fill_uses_trigger_not_later_candle_close() {
        let mut tracker = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, short_params());
        assert_eq!(tracker.evaluate_intrabar_exit(94.0), Some("TAKE_PROFIT"));
        assert_eq!(tracker.executable_exit_price("TAKE_PROFIT", 94.0), 95.0);
    }

    #[test]
    fn adaptive_profit_exit_scales_out_and_preserves_a_runner() {
        let grid = crate::model::GridLevels {
            bottom: 95.0,
            lower_mid: 99.0,
            upper_mid: 103.0,
            top: 108.0,
            levels: vec![95.0, 99.0, 103.0, 108.0],
        };
        let action = adaptive_exit_decision(AdaptiveExitInput {
            direction: TradeDirection::Long,
            entry_price: 100.0,
            current_price: 103.0,
            qty: 1.0,
            initial_qty: 1.0,
            exit_stage: 0,
            bar_time: 120,
            last_exit_bar_time: None,
            risk_reason: Some("TAKE_PROFIT"),
            strategy_exit: false,
            reversal: false,
            grid: Some(&grid),
            jepa: None,
        });
        let AdaptiveExitAction::Partial { fraction, reason } = action else { panic!("expected adaptive partial") };
        assert!(fraction > 0.0 && fraction < 1.0);
        assert_eq!(reason, "TAKE_PROFIT");
        let tranche = rounded_partial_qty(1.0, fraction);
        assert!((0.2..1.0).contains(&tranche));
        assert_eq!(rounded_partial_qty(0.001, fraction), 0.0);
    }

    #[test]
    fn disabled_jepa_has_no_exit_influence() {
        let aligned = crate::jepa::JepaForecast {
            direction: "BULLISH",
            predicted_return_score: 0.01,
            regime_surprise: 0.0,
            surprise_p90: 0.0,
            confidence: 0.9,
        };
        let adverse = crate::jepa::JepaForecast {
            direction: "BEARISH",
            predicted_return_score: -0.01,
            regime_surprise: 0.0,
            surprise_p90: 0.0,
            confidence: 0.6,
        };
        fn base(jepa: &crate::jepa::JepaForecast) -> AdaptiveExitInput<'_> {
            AdaptiveExitInput {
                direction: TradeDirection::Long,
                entry_price: 100.0,
                current_price: 103.0,
                qty: 1.0,
                initial_qty: 1.0,
                exit_stage: 0,
                bar_time: 120,
                last_exit_bar_time: None,
                risk_reason: Some("TRAILING_STOP"),
                strategy_exit: false,
                reversal: false,
                grid: None,
                jepa: Some(jepa),
            }
        }
        let AdaptiveExitAction::Partial { fraction: aligned_fraction, .. } = adaptive_exit_decision(base(&aligned))
        else {
            panic!("expected aligned partial")
        };
        let AdaptiveExitAction::Partial { fraction: adverse_fraction, .. } = adaptive_exit_decision(base(&adverse))
        else {
            panic!("expected adverse partial")
        };
        assert!((adverse_fraction - aligned_fraction).abs() < f64::EPSILON);
    }

    #[test]
    fn exit_accounting_allocates_entry_fee_proportionally() {
        let (gross, costs, net, margin, entry_fee) =
            exit_fill_accounting(TradeDirection::Short, 100.0, 95.0, 0.4, 1.0, 1.0, 0.2, 11.0);
        assert!((gross - 2.0).abs() < 1e-9);
        assert!((entry_fee - 0.4).abs() < 1e-9);
        assert!((costs - 0.6).abs() < 1e-9);
        assert!((net - 1.4).abs() < 1e-9);
        assert!((margin - 100.0 * 0.4 / 11.0).abs() < 1e-9);
    }
}
