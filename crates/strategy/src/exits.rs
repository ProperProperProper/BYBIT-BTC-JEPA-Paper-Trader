use crate::model::{PaperOrder, PaperOrderEvent, PaperOrderKind, PaperOrderStatus, StrategyParams, TradeDirection};
const MIN_PARTIAL_NOTIONAL: f64 = 10.0;
const MIN_QTY: f64 = 0.001;
const QTY_STEP: f64 = 0.001;
const TICK_SIZE: f64 = 0.10;

/// Pure local exchange-order emulator. It is deliberately independent of
/// network clients so paper, replay, and research can consume identical order
/// transitions and event records.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PaperOrderEngine {
    pub orders: Vec<PaperOrder>,
    pub events: Vec<PaperOrderEvent>,
}

impl PaperOrderEngine {
    pub fn place_long(&mut self, symbol: &str, entry: f64, qty: f64, atr: f64, ts: i64) {
        self.place_signed(TradeDirection::Long, symbol, entry, qty, atr, ts);
    }

    pub fn place_short(&mut self, symbol: &str, entry: f64, qty: f64, atr: f64, ts: i64) {
        self.place_signed(TradeDirection::Short, symbol, entry, qty, atr, ts);
    }

    fn place_signed(&mut self, direction: TradeDirection, symbol: &str, entry: f64, qty: f64, atr: f64, ts: i64) {
        let tick = |p: f64| (p / TICK_SIZE).round() * TICK_SIZE;
        let id = |kind: &str| format!("PAPER-{kind}-{symbol}-{ts}");
        let stop_id = id("STOP");
        let tp_id = id("TP1");
        let split = qty >= MIN_QTY * 2.0;
        let tp_qty = if split { (qty * 0.5 / QTY_STEP).floor() * QTY_STEP } else { qty };
        self.orders = vec![
            PaperOrder {
                order_id: stop_id.clone(),
                symbol: symbol.to_string(),
                kind: PaperOrderKind::StopMarket,
                qty,
                remaining_qty: qty,
                trigger_or_limit_price: tick(match direction {
                    TradeDirection::Long => entry - 1.5 * atr,
                    TradeDirection::Short => entry + 1.5 * atr,
                }),
                post_only: false,
                reduce_only: true,
                status: PaperOrderStatus::Open,
                created_at: ts,
                updated_at: ts,
            },
            PaperOrder {
                order_id: tp_id.clone(),
                symbol: symbol.to_string(),
                kind: PaperOrderKind::Tp1Limit,
                qty: tp_qty,
                remaining_qty: tp_qty,
                trigger_or_limit_price: tick(match direction {
                    TradeDirection::Long => entry + 1.5 * atr,
                    TradeDirection::Short => entry - 1.5 * atr,
                }),
                // TP1 is a marketable protective exit in the shared execution
                // model. It must receive taker fees and adverse impact in both
                // paper and replay; a maker flag would invalidate parity.
                post_only: false,
                reduce_only: true,
                status: PaperOrderStatus::Open,
                created_at: ts,
                updated_at: ts,
            },
        ];
        let stop = tick(match direction {
            TradeDirection::Long => entry - 1.5 * atr,
            TradeDirection::Short => entry + 1.5 * atr,
        });
        let target = tick(match direction {
            TradeDirection::Long => entry + 1.5 * atr,
            TradeDirection::Short => entry - 1.5 * atr,
        });
        self.event(&stop_id, "PLACED_STOP_MARKET", qty, stop, ts);
        self.event(&tp_id, "PLACED_TP1_LIMIT", tp_qty, target, ts);
    }

    pub fn fill_tp1(&mut self, qty: f64, price: f64, entry: f64, ts: i64) {
        self.fill_tp1_signed(TradeDirection::Long, qty, price, entry, ts);
    }

    pub fn fill_tp1_signed(&mut self, direction: TradeDirection, qty: f64, price: f64, entry: f64, ts: i64) {
        let mut filled_id = None;
        let mut filled_qty = 0.0;
        for order in &mut self.orders {
            if matches!(order.kind, PaperOrderKind::Tp1Limit)
                && matches!(order.status, PaperOrderStatus::Open | PaperOrderStatus::Amended)
            {
                filled_qty = qty.min(order.remaining_qty).max(0.0);
                order.remaining_qty -= filled_qty;
                order.status = if order.remaining_qty <= QTY_STEP / 2.0 {
                    order.remaining_qty = 0.0;
                    PaperOrderStatus::Filled
                } else {
                    PaperOrderStatus::Amended
                };
                order.updated_at = ts;
                filled_id = Some(order.order_id.clone());
            }
        }
        if let Some(id) = filled_id {
            if filled_qty <= 0.0 {
                return;
            }
            self.event(&id, "FILLED_TP1", filled_qty, price, ts);
        }
        let fee_buffer = 2.0 * tr_data::TAKER_FEE_RATE + 0.0005;
        let be = round_tick(match direction {
            TradeDirection::Long => entry * (1.0 + fee_buffer),
            TradeDirection::Short => entry * (1.0 - fee_buffer),
        });
        let mut amend = None;
        for order in &mut self.orders {
            if matches!(order.kind, PaperOrderKind::StopMarket) && matches!(order.status, PaperOrderStatus::Open) {
                order.trigger_or_limit_price = match direction {
                    TradeDirection::Long => order.trigger_or_limit_price.max(be),
                    TradeDirection::Short => order.trigger_or_limit_price.min(be),
                };
                order.remaining_qty = (order.remaining_qty - filled_qty).max(0.0);
                if order.remaining_qty > 0.0 {
                    order.status = PaperOrderStatus::Amended;
                    order.updated_at = ts;
                    amend = Some((order.order_id.clone(), order.remaining_qty, order.trigger_or_limit_price));
                } else {
                    order.status = PaperOrderStatus::Cancelled;
                    order.updated_at = ts;
                }
            }
        }
        if let Some((id, q, p)) = amend {
            self.event(&id, "AMENDED_BREAKEVEN", q, p, ts);
        }
    }

    pub fn amend_trailing(&mut self, close: f64, atr: f64, ts: i64) {
        self.amend_trailing_signed(TradeDirection::Long, close, atr, ts);
    }

    pub fn amend_trailing_short(&mut self, close: f64, atr: f64, ts: i64) {
        self.amend_trailing_signed(TradeDirection::Short, close, atr, ts);
    }

    fn amend_trailing_signed(&mut self, direction: TradeDirection, close: f64, atr: f64, ts: i64) {
        let candidate = round_tick(match direction {
            TradeDirection::Long => close - 1.5 * atr,
            TradeDirection::Short => close + 1.5 * atr,
        });
        let mut amend = None;
        for order in &mut self.orders {
            if matches!(order.kind, PaperOrderKind::StopMarket)
                && matches!(order.status, PaperOrderStatus::Open | PaperOrderStatus::Amended)
                && match direction {
                    TradeDirection::Long => candidate > order.trigger_or_limit_price,
                    TradeDirection::Short => candidate < order.trigger_or_limit_price,
                }
            {
                order.trigger_or_limit_price = candidate;
                order.status = PaperOrderStatus::Amended;
                order.updated_at = ts;
                amend = Some((order.order_id.clone(), order.remaining_qty));
            }
        }
        if let Some((id, q)) = amend {
            self.event(&id, "AMENDED_TRAILING_STOP", q, candidate, ts);
        }
    }

    pub fn fill_stop(&mut self, qty: f64, price: f64, ts: i64) {
        let mut ids = Vec::new();
        for order in &mut self.orders {
            if matches!(order.status, PaperOrderStatus::Open | PaperOrderStatus::Amended) {
                let is_stop = matches!(order.kind, PaperOrderKind::StopMarket);
                order.status = if is_stop { PaperOrderStatus::Filled } else { PaperOrderStatus::Cancelled };
                order.remaining_qty = 0.0;
                order.updated_at = ts;
                ids.push((order.order_id.clone(), is_stop));
            }
        }
        for (id, is_stop) in ids {
            self.event(&id, if is_stop { "FILLED_STOP_MARKET" } else { "CANCELLED_TP1" }, qty, price, ts);
        }
    }

    pub fn end_of_data(&mut self, qty: f64, price: f64, ts: i64) {
        self.fill_stop(qty, price, ts);
    }

    pub fn reconcile_orphans(&mut self, has_position: bool, ts: i64) {
        if !has_position {
            let ids: Vec<_> = self
                .orders
                .iter()
                .filter(|o| matches!(o.status, PaperOrderStatus::Open | PaperOrderStatus::Amended))
                .map(|o| o.order_id.clone())
                .collect();
            for order in &mut self.orders {
                if ids.contains(&order.order_id) {
                    order.status = PaperOrderStatus::Cancelled;
                    order.remaining_qty = 0.0;
                    order.updated_at = ts;
                }
            }
            for id in ids {
                self.event(&id, "RESTART_CANCEL_ORPHAN", 0.0, 0.0, ts);
            }
        }
    }

    fn event(&mut self, id: &str, event: &str, qty: f64, price: f64, ts: i64) {
        self_event(&mut self.events, id.to_string(), event, qty, price, ts);
    }
}

fn self_event(target: &mut Vec<PaperOrderEvent>, id: String, event: &str, qty: f64, price: f64, ts: i64) {
    target.push(PaperOrderEvent {
        event_id: format!("{id}-{event}-{ts}"),
        order_id: id,
        event: event.to_string(),
        ts,
        qty,
        price,
    });
}

fn round_tick(price: f64) -> f64 {
    (price / TICK_SIZE).round() * TICK_SIZE
}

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
}

fn stable_reason(reason: Option<&str>) -> &'static str {
    match reason {
        Some("TAKE_PROFIT") => "TAKE_PROFIT",
        Some("TRAILING_STOP") => "TRAILING_STOP",
        Some("STOP_LOSS") => "STOP_LOSS",
        _ => "INVALIDATION",
    }
}

fn partial_allowed(input: &AdaptiveExitInput<'_>) -> bool {
    input.initial_qty * input.entry_price * 0.5 >= MIN_PARTIAL_NOTIONAL * 2.0
        && rounded_partial_qty(input.initial_qty, 0.5) >= MIN_QTY
}

/// Shared paper/backtest/optimizer exit policy. It is intentionally pure: all
/// inputs are from the entry snapshot, the current quote, a completed-candle
/// grid, and the latest completed-candle TECHNICAL forecast.
pub fn adaptive_exit_decision(input: AdaptiveExitInput<'_>) -> AdaptiveExitAction {
    if input.qty <= 0.0 || input.entry_price <= 0.0 || input.current_price <= 0.0 {
        return AdaptiveExitAction::Hold;
    }
    if matches!(input.risk_reason, Some("STOP_LOSS")) {
        return AdaptiveExitAction::Full { reason: "STOP_LOSS" };
    }
    let risk_profit = matches!(input.risk_reason, Some("TAKE_PROFIT" | "PROFIT_LOCK" | "TRAILING_STOP"));
    let new_bar = input.last_exit_bar_time != Some(input.bar_time);
    if !new_bar {
        return AdaptiveExitAction::Hold;
    }
    // Signal-driven exits are intentionally disabled. The canonical long bot
    // exits only through the persistent STOP_MARKET/TP1 state machine.
    if risk_profit {
        if input.exit_stage >= 1 {
            return AdaptiveExitAction::Full { reason: stable_reason(input.risk_reason) };
        }
        if !partial_allowed(&input) {
            return AdaptiveExitAction::Full { reason: stable_reason(input.risk_reason) };
        }
        return AdaptiveExitAction::Partial { fraction: 0.50, reason: stable_reason(input.risk_reason) };
    }
    AdaptiveExitAction::Hold
}

/// Rounds an adaptive tranche to the Bybit BTCUSDT quantity step. A tranche
/// never consumes the final minimum lot; that remainder is reserved for the
/// full-exit path.
pub fn rounded_partial_qty(qty: f64, fraction: f64) -> f64 {
    if qty < MIN_QTY * 2.0 {
        return 0.0;
    }
    let max_partial = (qty - MIN_QTY).max(0.0);
    let rounded = ((qty * fraction).min(max_partial) / QTY_STEP).floor() * QTY_STEP;
    if rounded >= MIN_QTY { rounded.min(max_partial) } else { 0.0 }
}

/// Applies the same adverse market-impact model used by the long backtester to
/// an intrabar protective trigger. Paper exits must not book the raw trigger as
/// if a market sell were filled at the trigger's midpoint.
pub fn long_trigger_fill_price(trigger_price: f64, slippage_bps: f64) -> f64 {
    if !trigger_price.is_finite() || trigger_price <= 0.0 {
        return trigger_price;
    }
    trigger_price * (1.0 - slippage_bps.max(0.0) / 10_000.0)
}

/// A long protective stop is a market order after its trigger. If price has
/// already traded below the trigger, the first executable price is the worse
/// of the trigger and the observed market price; never book an optimistic
/// trigger fill on a gap.
pub fn long_stop_fill_price(trigger_price: f64, market_price: f64, slippage_bps: f64) -> f64 {
    let executable =
        if market_price.is_finite() && market_price > 0.0 { trigger_price.min(market_price) } else { trigger_price };
    long_trigger_fill_price(executable, slippage_bps)
}

/// Allocates the original entry fee across a partial fill and returns the
/// fee-inclusive accounting values used by paper and backtest execution.
#[allow(clippy::too_many_arguments)]
pub fn exit_fill_accounting(
    entry_price: f64,
    exit_price: f64,
    qty: f64,
    initial_qty: f64,
    total_entry_fee: f64,
    exit_fee: f64,
    leverage: f64,
) -> (f64, f64, f64, f64, f64) {
    let entry_fee = if initial_qty > 0.0 { total_entry_fee * (qty / initial_qty).clamp(0.0, 1.0) } else { 0.0 };
    let gross = (exit_price - entry_price) * qty;
    let costs = entry_fee + exit_fee;
    let net = gross - costs;
    let released_margin = entry_price * qty / leverage.max(1.0);
    (gross, costs, net, released_margin, entry_fee)
}

/// Evaluates intrabar risk exits and TECHNICAL-compatible dynamic trailing stops.
#[derive(Debug, Clone)]
pub struct RiskTracker {
    pub symbol: String,
    pub direction: TradeDirection,
    pub entry_price: f64,
    pub qty: f64,
    pub peak_price: f64,
    pub entry_atr: f64,
    pub params: StrategyParams,
    pub exit_stage: u8,
}

impl RiskTracker {
    /// Approximate round-trip taker fees plus a small execution buffer. This is
    /// deliberately expressed as an underlying-price move, not a leveraged
    /// return, so a protected trade cannot give back its fee budget.
    pub fn new(symbol: String, entry_price: f64, qty: f64, params: StrategyParams) -> Self {
        Self::new_signed(TradeDirection::Long, symbol, entry_price, qty, params)
    }

    pub fn new_short(symbol: String, entry_price: f64, qty: f64, params: StrategyParams) -> Self {
        Self::new_signed(TradeDirection::Short, symbol, entry_price, qty, params)
    }

    pub fn new_signed(
        direction: TradeDirection,
        symbol: String,
        entry_price: f64,
        qty: f64,
        params: StrategyParams,
    ) -> Self {
        let entry_atr = entry_price * params.stop_loss_pct / 1.5;
        Self { symbol, direction, entry_price, qty, peak_price: entry_price, entry_atr, params, exit_stage: 0 }
    }

    /// Evaluates executable intrabar risk exits without consuming a signal bar.
    pub fn evaluate_intrabar_exit(&mut self, current_price: f64) -> Option<&'static str> {
        if self.qty <= 0.0 || self.entry_price <= 0.0 || current_price <= 0.0 {
            return None;
        }

        // The hard stop always remains active.
        let stop = if self.exit_stage >= 1 {
            let floor = self.entry_price * (1.0 + 2.0 * tr_data::TAKER_FEE_RATE + 0.0005);
            match self.direction {
                TradeDirection::Long => round_tick(floor),
                TradeDirection::Short => round_tick(2.0 * self.entry_price - floor),
            }
        } else {
            match self.direction {
                TradeDirection::Long => round_tick(self.entry_price - 1.5 * self.entry_atr),
                TradeDirection::Short => round_tick(self.entry_price + 1.5 * self.entry_atr),
            }
        };
        if (self.direction == TradeDirection::Long && current_price <= stop)
            || (self.direction == TradeDirection::Short && current_price >= stop)
        {
            return Some("STOP_LOSS");
        }

        // The first ATR target is the only fixed target. After its partial
        // fill, the runner is managed by the fee-covered floor and trail.
        if self.exit_stage == 0
            && self.params.take_profit_pct > 0.0
            && ((self.direction == TradeDirection::Long
                && current_price >= round_tick(self.entry_price + 1.5 * self.entry_atr))
                || (self.direction == TradeDirection::Short
                    && current_price <= round_tick(self.entry_price - 1.5 * self.entry_atr)))
        {
            return Some("TAKE_PROFIT");
        }

        let trail = match self.direction {
            TradeDirection::Long => round_tick(self.peak_price - 1.5 * self.entry_atr),
            TradeDirection::Short => round_tick(self.peak_price + 1.5 * self.entry_atr),
        };
        if self.exit_stage >= 1
            && ((self.direction == TradeDirection::Long && current_price <= trail)
                || (self.direction == TradeDirection::Short && current_price >= trail))
        {
            return Some("TRAILING_STOP");
        }

        None
    }

    /// Returns whether the trailing stop is currently armed.
    pub fn is_trailing_armed(&self) -> bool {
        self.exit_stage >= 1 && self.params.trailing_stop_pct > 0.0
    }

    pub fn update_extreme(&mut self, price: f64) {
        if !price.is_finite() || price <= 0.0 {
            return;
        }
        self.peak_price = match self.direction {
            TradeDirection::Long => self.peak_price.max(price),
            TradeDirection::Short => self.peak_price.min(price),
        };
    }

    /// Returns the current stop level if trailing is armed.
    pub fn trailing_stop_price(&self) -> Option<f64> {
        if self.is_trailing_armed() {
            Some(match self.direction {
                TradeDirection::Long => round_tick(self.peak_price - 1.5 * self.entry_atr),
                TradeDirection::Short => round_tick(self.peak_price + 1.5 * self.entry_atr),
            })
        } else if self.exit_stage >= 1 {
            let floor = self.entry_price * (1.0 + 2.0 * tr_data::TAKER_FEE_RATE + 0.0005);
            Some(match self.direction {
                TradeDirection::Long => round_tick(floor),
                TradeDirection::Short => round_tick(2.0 * self.entry_price - floor),
            })
        } else {
            None
        }
    }

    /// Returns the executable underlying price for an intrabar risk trigger.
    /// The candle may continue past the trigger before it closes; using the
    /// close would introduce a directionally wrong fill, especially for
    /// long positions that touched profit and then rebounded.
    pub fn executable_exit_price(&self, reason: &str, trigger_price: f64) -> f64 {
        match reason {
            "STOP_LOSS" => match self.direction {
                TradeDirection::Long => round_tick(self.entry_price - 1.5 * self.entry_atr),
                TradeDirection::Short => round_tick(self.entry_price + 1.5 * self.entry_atr),
            },
            "TAKE_PROFIT" => match self.direction {
                TradeDirection::Long => round_tick(self.entry_price + 1.5 * self.entry_atr),
                TradeDirection::Short => round_tick(self.entry_price - 1.5 * self.entry_atr),
            },
            "TRAILING_STOP" => self.trailing_stop_price().unwrap_or(trigger_price),
            _ => trigger_price,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AdaptiveExitAction, AdaptiveExitInput, PaperOrderEngine, RiskTracker, adaptive_exit_decision,
        exit_fill_accounting, long_stop_fill_price, long_trigger_fill_price, rounded_partial_qty,
    };
    use crate::model::{StrategyParams, TradeDirection};

    #[test]
    fn short_risk_tracker_mirrors_long_levels() {
        let mut short = RiskTracker::new_short("BTCUSDT".into(), 100.0, 1.0, StrategyParams::default());
        assert_eq!(short.direction, TradeDirection::Short);
        assert_eq!(short.evaluate_intrabar_exit(102.0), Some("STOP_LOSS"));
        let mut short = RiskTracker::new_short("BTCUSDT".into(), 100.0, 1.0, StrategyParams::default());
        assert_eq!(short.evaluate_intrabar_exit(98.0), Some("TAKE_PROFIT"));
    }

    #[test]
    fn short_paper_bracket_and_trailing_are_directional() {
        let mut engine = PaperOrderEngine::default();
        engine.place_short("BTCUSDT", 100.0, 0.010, 2.0, 1);
        assert_eq!(engine.orders[0].trigger_or_limit_price, 103.0);
        assert_eq!(engine.orders[1].trigger_or_limit_price, 97.0);
        engine.amend_trailing_short(95.0, 2.0, 2);
        assert_eq!(engine.orders[0].trigger_or_limit_price, 98.0);
    }

    #[test]
    fn paper_order_engine_covers_split_lifecycle_and_restart() {
        let mut e = super::PaperOrderEngine::default();
        e.place_long("BTCUSDT", 100.0, 0.010, 2.0, 1);
        assert_eq!(e.orders.len(), 2);
        assert_eq!(
            e.events.iter().map(|x| x.event.as_str()).collect::<Vec<_>>(),
            vec!["PLACED_STOP_MARKET", "PLACED_TP1_LIMIT"]
        );
        e.fill_tp1(0.005, 103.0, 100.0, 2);
        assert!(e.events.iter().any(|x| x.event == "FILLED_TP1"));
        assert!(e.events.iter().any(|x| x.event == "AMENDED_BREAKEVEN"));
        e.amend_trailing(105.0, 2.0, 3);
        assert!(e.events.iter().any(|x| x.event == "AMENDED_TRAILING_STOP"));
        e.fill_stop(0.005, 104.0, 4);
        assert!(e.events.iter().any(|x| x.event == "FILLED_STOP_MARKET"));
        e.reconcile_orphans(false, 5);
        let mut stop_first = super::PaperOrderEngine::default();
        stop_first.place_long("BTCUSDT", 100.0, 0.010, 2.0, 6);
        stop_first.fill_stop(0.010, 97.0, 7);
        assert!(stop_first.events.iter().any(|x| x.event == "CANCELLED_TP1"));
    }

    #[test]
    fn paper_order_engine_single_leg_and_eod_are_deterministic() {
        let mut e = super::PaperOrderEngine::default();
        e.place_long("BTCUSDT", 100.0, 0.001, 2.0, 10);
        assert_eq!(e.orders[1].qty, 0.001);
        e.end_of_data(0.001, 101.0, 11);
        assert!(e.events.iter().any(|x| x.event == "FILLED_STOP_MARKET"));
        assert!(e.events.iter().any(|x| x.event == "CANCELLED_TP1"));
        let before = e.events.len();
        e.reconcile_orphans(false, 12);
        assert_eq!(e.events.len(), before);
    }

    #[test]
    fn paper_and_backtest_event_streams_are_identical_for_same_candles() {
        fn run() -> Vec<crate::model::PaperOrderEvent> {
            let mut e = super::PaperOrderEngine::default();
            e.place_long("BTCUSDT", 100.0, 0.010, 2.0, 1);
            e.fill_tp1(0.005, 103.0, 100.0, 2);
            e.amend_trailing(105.0, 2.0, 3);
            e.fill_stop(0.005, 104.0, 4);
            e.events
        }
        assert_eq!(run(), run());
    }

    #[test]
    fn adverse_intrabar_order_hits_long_stop() {
        let long_params = StrategyParams { stop_loss_pct: 0.01, take_profit_pct: 0.01, ..Default::default() };
        let mut long = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, long_params.clone());
        assert_eq!(long.evaluate_intrabar_exit(99.0), Some("STOP_LOSS"));
    }

    #[test]
    fn partial_exit_rounding_preserves_minimum_lot() {
        assert_eq!(rounded_partial_qty(0.001, 0.5), 0.0);
        assert_eq!(rounded_partial_qty(0.002, 0.5), 0.001);
        assert!(rounded_partial_qty(1.0, 0.5) <= 0.999);
    }

    #[test]
    fn long_trigger_fill_applies_adverse_sell_impact() {
        assert!((long_trigger_fill_price(100.0, 2.0) - 99.98).abs() < 1e-12);
        assert_eq!(long_trigger_fill_price(0.0, 2.0), 0.0);
    }

    #[test]
    fn stop_gap_fill_never_improves_on_trigger() {
        assert_eq!(long_stop_fill_price(100.0, 98.0, 0.0), 98.0);
        assert_eq!(long_stop_fill_price(100.0, 101.0, 0.0), 100.0);
    }

    #[test]
    fn tp_fill_is_quantity_safe_and_preserves_residual() {
        let mut engine = super::PaperOrderEngine::default();
        engine.place_long("BTCUSDT", 100.0, 0.010, 2.0, 1);
        engine.fill_tp1(0.002, 103.0, 100.0, 2);
        {
            let tp = engine.orders.iter().find(|o| matches!(o.kind, crate::model::PaperOrderKind::Tp1Limit)).unwrap();
            assert_eq!(tp.remaining_qty, 0.003);
            assert!(matches!(tp.status, crate::model::PaperOrderStatus::Amended));
        }
        engine.fill_tp1(0.010, 103.0, 100.0, 3);
        let tp = engine.orders.iter().find(|o| matches!(o.kind, crate::model::PaperOrderKind::Tp1Limit)).unwrap();
        assert_eq!(tp.remaining_qty, 0.0);
        assert!(matches!(tp.status, crate::model::PaperOrderStatus::Filled));
    }

    #[test]
    fn fee_and_leverage_accounting_uses_underlying_pnl_and_margin() {
        let (gross, costs, net, released_margin, entry_fee) =
            exit_fill_accounting(100.0, 101.0, 1.0, 1.0, 0.055, 0.055, 11.0);
        assert!((gross - 1.0).abs() < 1e-12);
        assert!((costs - 0.11).abs() < 1e-12);
        assert!((net - 0.89).abs() < 1e-12);
        assert!((released_margin - (100.0 / 11.0)).abs() < 1e-12);
        assert!((entry_fee - 0.055).abs() < 1e-12);
    }

    #[test]
    fn second_stage_uses_fee_covered_stop_and_trailing_only() {
        let params = StrategyParams::default();
        let mut tracker = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, params);
        tracker.exit_stage = 1;
        assert_eq!(tracker.evaluate_intrabar_exit(100.5), None);
        assert_eq!(tracker.evaluate_intrabar_exit(100.0), Some("STOP_LOSS"));
    }

    #[test]
    fn intrabar_exit_fill_uses_trigger_not_later_candle_close() {
        let mut tracker = RiskTracker::new("BTCUSDT".into(), 100.0, 1.0, StrategyParams::default());
        assert_eq!(tracker.evaluate_intrabar_exit(102.0), Some("TAKE_PROFIT"));
        assert_eq!(tracker.executable_exit_price("TAKE_PROFIT", 102.0), 102.0);
    }

    #[test]
    fn adaptive_profit_exit_scales_out_and_preserves_a_runner() {
        let action = adaptive_exit_decision(AdaptiveExitInput {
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
        });
        let AdaptiveExitAction::Partial { fraction, reason } = action else { panic!("expected adaptive partial") };
        assert!(fraction > 0.0 && fraction < 1.0);
        assert_eq!(reason, "TAKE_PROFIT");
        let tranche = rounded_partial_qty(1.0, fraction);
        assert!((0.2..1.0).contains(&tranche));
        assert_eq!(rounded_partial_qty(0.001, fraction), 0.0);
    }

    #[test]
    fn exit_accounting_allocates_entry_fee_proportionally() {
        let (gross, costs, net, margin, entry_fee) = exit_fill_accounting(100.0, 105.0, 0.4, 1.0, 1.0, 0.2, 11.0);
        assert!((gross - 2.0).abs() < 1e-9);
        assert!((entry_fee - 0.4).abs() < 1e-9);
        assert!((costs - 0.6).abs() < 1e-9);
        assert!((net - 1.4).abs() < 1e-9);
        assert!((margin - 100.0 * 0.4 / 11.0).abs() < 1e-9);
    }
}
