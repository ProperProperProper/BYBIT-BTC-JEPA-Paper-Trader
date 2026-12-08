//! Chart pane: GPU-rendered price/volume/indicator panes with egui-drawn axes, legend,
//! crosshair, drawings, and execution markers.

use std::sync::Arc;

use egui::{
    Align2, Color32, CornerRadius, CursorIcon, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui, UiBuilder, pos2,
    vec2,
};
use tr_chart::drawings::{self, Anchor, Drawing, Shape, Tool};
use tr_chart::gpu::{ChartCallback, Frame, LineKind, LineRef, Reveal, Style};
use tr_chart::scale;
use tr_chart::scene::{self, ChartType, Overlay, PricePane, SeriesGpu};
use tr_chart::viewport::{PriceScale, Viewport};
use tr_core::indicators::registry::{self, Category};
use tr_core::{AssetClass, Bar, Security, Timeframe};

use crate::action::Action;
use crate::command::{IndicatorSpec, Range};
use crate::theme::{self, amber, amber_dim, mono, muted, text, ui_font};
use crate::widgets;
use crate::worker::{BuiltIndicator, PaneId, Request, Worker, initial_limit};

const AXIS_W: f32 = 74.0;
const TIME_H: f32 = 16.0;
/// Fallback header row, used when the pane's tab strip has no room for the controls.
const HEADER_H: f32 = 24.0;
const RANGE_H: f32 = 18.0;
/// Height of the interval / chart-type segmented controls.
pub const CONTROL_H: f32 = 20.0;
const DEFAULT_VISIBLE: usize = 160;
/// Oscillator panes shown under the price pane. GPU frame ids are `id * 8 + 1 + k`, so a
/// chart has room for at most seven.
const MAX_SUB_PANES: usize = 6;

/// Length of the load-in sweep across the visible bars.
const REVEAL_SECS: f32 = 0.7;
/// Length of an eased jump (quick ranges, reset, keyboard zoom and pan).
const GLIDE_SECS: f32 = 0.32;
/// Time constant of the autoscale easing.
const SCALE_TAU: f64 = 0.07;

/// A programmatic viewport change in progress; `start` is set on the first frame shown.
#[derive(Debug, Clone, Copy)]
struct Glide {
    from: Viewport,
    to: Viewport,
    start: Option<f64>,
}

impl Glide {
    /// Pans linearly and zooms geometrically, so a zoom feels even all the way.
    fn at(&self, e: f64) -> Viewport {
        let (a, b) = (self.from.bar_px.ln(), self.to.bar_px.ln());
        Viewport {
            right: self.from.right + (self.to.right - self.from.right) * e,
            bar_px: (a + (b - a) * e).exp(),
            ..self.to
        }
    }
}

#[derive(Default)]
struct DrawState {
    tool: Option<Tool>,
    pending: Option<Anchor>,
    selected: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndicatorGroup {
    Long,
    Short,
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderFillMarker {
    pub ts: i64,
    pub is_buy: bool,
    pub price: f64,
    pub qty: f64,
    pub order_id: String,
    pub label: String,
    pub pnl_usd: Option<f64>,
    pub pnl_pct: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
pub struct PositionRiskOverlay {
    pub entry_ts: i64,
    pub entry: f64,
    pub stop: f64,
    pub target: f64,
    pub grid_bottom: f64,
    pub grid_top: f64,
    pub is_short: bool,
    pub exit_ts: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionChartMode {
    Paper,
    Live,
}

pub struct ChartState {
    pub id: PaneId,
    pub symbol: String,
    pub tf: Timeframe,
    pub chart_type: ChartType,
    pub log: bool,
    pub magnet: bool,
    pub show_volume: bool,
    pub show_strategy_markers: bool,
    pub is_backtest_chart: bool,
    pub execution_chart_mode: ExecutionChartMode,
    pub strategy_markers: Vec<tr_strategy::StrategyMarker>,
    pub order_fill_markers: Vec<OrderFillMarker>,
    pub open_position_qty: f64,
    pub position_risk: Option<PositionRiskOverlay>,
    pub closed_position_risks: Vec<PositionRiskOverlay>,
    pub indicators: Vec<IndicatorSpec>,
    pub drawings: Vec<Drawing>,
    pub compare: Option<String>,

    bars: Arc<Vec<Bar>>,
    gpu: Option<SeriesGpu>,
    generation: u64,
    indicator_gen: u64,
    viewport: Option<Viewport>,
    manual_scale: Option<PriceScale>,
    glide: Option<Glide>,
    /// Shown autoscale bounds (transformed) and whether they are log, easing to the target.
    shown_scale: Option<(f64, f64, bool)>,
    /// Renewed when a load's first bars arrive, which replays the load-in sweep.
    reveal_key: u64,
    /// Backtest markers are a snapshot of one completed persisted result.
    /// They must not be recomputed as bars refresh or paginate.
    backtest_markers_loaded: bool,
    /// Recheck persisted winners so a completed optimizer cycle appears without
    /// requiring an app restart.
    last_backtest_marker_reload: Option<web_time::Instant>,
    loading: bool,
    paging: bool,
    exhausted: bool,
    error: Option<String>,
    /// Why the bars shown, from the disk cache, couldn't be refreshed.
    stale: Option<String>,
    built: Vec<BuiltIndicator>,
    compare_line: Option<LineRef>,
    compare_scale: f64,
    pending_range: Option<Range>,
    draw: DrawState,
    /// Resolved security for `symbol`.
    sec: Security,
    last_live: Option<web_time::Instant>,
    last_indicator_req: Option<web_time::Instant>,
    /// App-level actions requested from this chart (context menu), drained by the app.
    pub actions: Vec<Action>,
    /// False while a pane is being dragged over the workspace: no crosshair or hover cards.
    pub hover_enabled: bool,
    /// The workspace drew this chart's controls in the pane's tab strip, so skip the
    /// header row and give the plot the space.
    pub controls_in_strip: bool,
    /// What `PERP` would switch this chart to (its live HIP-3 perp, or a perp's listed
    /// instrument), set by the app each frame.
    pub switch_to: Option<&'static str>,
    /// Last strategy timeframe adopted automatically for the current symbol, so strategy promotions
    /// update the chart without overriding manual timeframe switches unless the strategy itself changes.
    synced_strategy_tf: Option<Timeframe>,
    indicator_groups: Vec<IndicatorGroup>,
    long_indicators_visible: bool,
    short_indicators_visible: bool,
}

pub fn interval_to_timeframe(interval: usize) -> Timeframe {
    tr_strategy::strategy_timeframe(interval)
}

/// Resolves the active promoted/backtested aggregate timeframe for `symbol` if configured.
pub fn active_strategy_timeframe(symbol: &str) -> Option<Timeframe> {
    let sec = tr_data::security(symbol);
    let root = crate::worker::data_dir();
    // SQLite's unified promotion is authoritative. The legacy paper config
    // can lag one optimization cycle behind it, which previously left the
    // watchlist/backtest charts on (for example) 12m while paper was running
    // the newly promoted 13m pair.
    let (interval, _ret, _wr, _pf, trades, _pnl) = tr_strategy::symbol_promoted_stats(&sec.ticker);
    if trades > 0 {
        return Some(interval_to_timeframe(interval));
    }
    let qfex_sym = tr_data::to_qfex_symbol(&sec.ticker);
    if let Ok(cfg) = tr_strategy::load_symbol_strategy(&root, &qfex_sym)
        .or_else(|_| tr_strategy::load_symbol_strategy(&crate::worker::data_dir(), &qfex_sym))
    {
        return Some(interval_to_timeframe(cfg.interval));
    }
    None
}

impl ChartState {
    fn indicator_visible(&self, index: usize) -> bool {
        match self.indicator_groups.get(index).copied().unwrap_or(IndicatorGroup::Other) {
            IndicatorGroup::Long => self.long_indicators_visible,
            IndicatorGroup::Short => self.short_indicators_visible,
            IndicatorGroup::Other => true,
        }
    }

    fn sync_strategy_sma_indicators(&mut self, w: &Worker) {
        let root = crate::worker::data_dir();
        let pair = tr_strategy::load_latest_unified_promoted(&root, tr_data::BYBIT_SYMBOL)
            .map(|(_, long, short, _)| (long, short))
            .or_else(|| {
                tr_strategy::load_symbol_strategy(&root, tr_data::BYBIT_SYMBOL).ok().map(|cfg| {
                    let mut short = cfg.short_params.unwrap_or_else(|| cfg.params.clone());
                    short.direction = tr_strategy::TradeDirection::Short;
                    (cfg.params, short)
                })
            });
        let Some((long, short)) = pair else { return };
        let mut target = IndicatorSpec::new("PGRID", &[long.grid_lookback as f64]).into_iter().collect::<Vec<_>>();
        let mut groups = vec![IndicatorGroup::Long];
        if short.grid_lookback != long.grid_lookback {
            target.extend(IndicatorSpec::new("PGRID", &[short.grid_lookback as f64]));
            groups.push(IndicatorGroup::Short);
        }
        for (period, group) in [
            (long.fast_sma_period, IndicatorGroup::Long),
            (long.slow_sma_period, IndicatorGroup::Long),
            (short.fast_sma_period, IndicatorGroup::Short),
            (short.slow_sma_period, IndicatorGroup::Short),
        ] {
            if !target.iter().any(|spec| spec.same_kind(&IndicatorSpec::new("SMA", &[period as f64]).unwrap())) {
                target.extend(IndicatorSpec::new("SMA", &[period as f64]));
                groups.push(group);
            }
        }
        self.indicator_groups = groups;
        if self.indicators != target {
            self.indicators = target;
            self.indicator_gen += 1;
            self.request_indicators(w);
        }
    }

    pub fn new(id: PaneId, symbol: &str, tf: Timeframe) -> Self {
        let sec = tr_data::security(symbol);
        let canonical_symbol = if sec.ticker.eq_ignore_ascii_case(tr_data::BYBIT_SYMBOL) {
            tr_data::BYBIT_SYMBOL.to_string()
        } else {
            sec.key()
        };
        Self {
            id,
            symbol: canonical_symbol,
            tf,
            chart_type: if sec.class == AssetClass::Govt { ChartType::Line } else { ChartType::Candles },
            log: false,
            magnet: false,
            show_volume: true,
            show_strategy_markers: false,
            is_backtest_chart: false,
            execution_chart_mode: ExecutionChartMode::Paper,
            strategy_markers: Vec::new(),
            order_fill_markers: Vec::new(),
            open_position_qty: 0.0,
            position_risk: None,
            closed_position_risks: Vec::new(),
            indicators: crate::command::default_indicators(),
            drawings: Vec::new(),
            compare: None,
            bars: Arc::new(Vec::new()),
            gpu: None,
            generation: 0,
            indicator_gen: 0,
            viewport: None,
            manual_scale: None,
            glide: None,
            shown_scale: None,
            reveal_key: 0,
            backtest_markers_loaded: false,
            last_backtest_marker_reload: None,
            loading: false,
            paging: false,
            exhausted: false,
            error: None,
            stale: None,
            built: Vec::new(),
            compare_line: None,
            compare_scale: 1.0,
            pending_range: None,
            draw: DrawState::default(),
            sec: tr_data::security(symbol),
            last_live: None,
            last_indicator_req: None,
            actions: Vec::new(),
            hover_enabled: true,
            controls_in_strip: false,
            switch_to: None,
            synced_strategy_tf: None,
            indicator_groups: Vec::new(),
            long_indicators_visible: true,
            short_indicators_visible: true,
        }
    }

    /// Initializes timeframe to the active promoted strategy's interval before loading initial bars.
    pub fn adopt_strategy_timeframe(&mut self) {
        if !self.is_backtest_chart
            && let Some(strat_tf) = active_strategy_timeframe(&self.sec.ticker)
        {
            self.tf = strat_tf;
            self.synced_strategy_tf = Some(strat_tf);
        }
    }

    /// Updates a watchlist chart's timeframe when its active strategy promotes a new interval,
    /// or when `force` is true (e.g. clicking the symbol in the watchlist).
    pub fn sync_strategy_timeframe(&mut self, w: &Worker, force: bool) {
        if self.is_backtest_chart {
            return;
        }
        if let Some(strat_tf) = active_strategy_timeframe(&self.sec.ticker)
            && (force || self.synced_strategy_tf != Some(strat_tf))
        {
            self.synced_strategy_tf = Some(strat_tf);
            if self.tf != strat_tf {
                self.set_timeframe(strat_tf, w);
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.bars.is_empty()
    }

    /// (Re)load history for the current symbol and timeframe.
    pub fn load(&mut self, w: &Worker) {
        self.generation += 1;
        self.indicator_gen += 1;
        self.loading = true;
        self.paging = false;
        self.exhausted = false;
        self.error = None;
        self.stale = None;
        self.viewport = None;
        self.manual_scale = None;
        self.glide = None;
        self.compare_line = None;
        // Never show the previous symbol's bars under the new title.
        self.bars = Arc::new(Vec::new());
        self.gpu = None;
        self.built.clear();
        // Research may retain real warmup candles for causal indicators and JEPA, but the
        // backtest chart must show only the scored trailing 12-hour window. Warmup remains
        // available to the optimizer and cannot create trades or affect displayed results.
        let history_limit = if self.is_backtest_chart {
            tr_data::TESTING_WINDOW_ONE_MINUTE_BARS.div_ceil(self.tf.minutes() as usize)
        } else {
            initial_limit(self.tf)
        };
        w.send(Request::History {
            pane: self.id,
            generation: self.generation,
            symbol: self.symbol.clone(),
            tf: self.tf,
            limit: history_limit,
            live_updates: !self.is_backtest_chart,
        });
        self.last_live = None;
    }

    pub fn set_symbol(&mut self, symbol: &str, w: &Worker) {
        let sec = tr_data::security(symbol);
        if sec.class == AssetClass::Govt {
            self.chart_type = ChartType::Line;
        } else if self.sec.class == AssetClass::Govt {
            self.chart_type = ChartType::Candles;
        }
        self.symbol = sec.key();
        self.sec = sec;
        self.draw = DrawState::default();
        self.synced_strategy_tf = None;
        self.adopt_strategy_timeframe();
        self.load(w);
    }

    pub fn set_timeframe(&mut self, tf: Timeframe, w: &Worker) {
        if tf != self.tf {
            self.tf = tf;
            if self.is_backtest_chart {
                self.backtest_markers_loaded = false;
                self.strategy_markers.clear();
            }
            self.load(w);
        }
    }

    /// Forces a backtest chart to reload the latest persisted promoted trade snapshot.
    /// The interval can stay unchanged while hourly research replaces its parameters.
    pub fn invalidate_backtest_markers(&mut self) {
        if self.is_backtest_chart {
            self.backtest_markers_loaded = false;
            self.strategy_markers.clear();
        }
    }

    /// Selects the execution ledger for a standard chart. Paper and live fills
    /// are deliberately mutually exclusive; backtest markers remain separate.
    #[allow(dead_code)]
    pub fn set_execution_chart_mode(&mut self, mode: ExecutionChartMode) {
        if self.execution_chart_mode != mode {
            self.execution_chart_mode = mode;
            self.order_fill_markers.clear();
            self.open_position_qty = 0.0;
        }
    }

    pub fn set_range(&mut self, r: Range, _w: &Worker) {
        self.pending_range = Some(r);
        self.glide(Self::apply_range);
    }

    /// Apply `change` to the view (on top of any glide's destination) and ease to it.
    fn glide(&mut self, change: impl FnOnce(&mut Self)) {
        let shown = self.viewport;
        if let Some(g) = self.glide.take() {
            self.viewport = Some(g.to);
        }
        change(self);
        if let (Some(from), Some(to)) = (shown, self.viewport)
            && from != to
            && !crate::anim::reduced()
        {
            self.viewport = Some(from);
            self.glide = Some(Glide { from, to, start: None });
        }
    }

    fn apply_range(&mut self) {
        let Some(r) = self.pending_range.take() else { return };
        let (Some(v), Some(last)) = (self.viewport.as_mut(), self.bars.last()) else { return };
        let count = match r.span_secs(last.ts) {
            Some(span) => self.bars.len() - self.bars.partition_point(|b| b.ts < last.ts - span),
            None => self.bars.len(),
        };
        *v = Viewport::fit_last(self.bars.len(), count.max(2), v.width_px);
        self.manual_scale = None;
    }

    pub fn toggle_indicator(&mut self, spec: IndicatorSpec, w: &Worker) {
        self.indicator_gen += 1;
        if let Some(i) = self.indicators.iter().position(|s| s.same_kind(&spec)) {
            if self.indicators[i] == spec {
                self.indicators.remove(i);
            } else {
                self.indicators[i] = spec;
            }
        } else {
            self.indicators.push(spec);
            self.indicator_groups.push(IndicatorGroup::Other);
        }
        self.request_indicators(w);
    }

    /// Remove every instance of the indicator `code` (all moving averages of one kind).
    fn remove_indicator(&mut self, code: &str, w: &Worker) {
        self.indicator_gen += 1;
        let old_groups = self.indicator_groups.clone();
        let mut groups = Vec::with_capacity(self.indicators.len());
        self.indicators = self
            .indicators
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                let keep = s.code != code;
                if keep {
                    groups.push(old_groups.get(i).copied().unwrap_or(IndicatorGroup::Other));
                }
                keep.then(|| s.clone())
            })
            .collect();
        self.indicator_groups = groups;
        self.built.retain(|b| b.spec.code != code);
        self.request_indicators(w);
    }

    pub fn clear_indicators(&mut self) {
        self.indicator_gen += 1;
        self.indicators.clear();
        self.indicator_groups.clear();
        self.built.clear();
    }

    pub fn set_compare(&mut self, symbol: Option<String>, w: &Worker) {
        self.compare = symbol;
        self.compare_line = None;
        self.request_compare(w);
    }

    pub fn start_tool(&mut self, tool: Tool) {
        self.draw.tool = Some(tool);
        self.draw.pending = None;
    }

    /// Esc: cancel an in-progress drawing, then deselect. Returns whether it consumed the key.
    pub fn cancel(&mut self) -> bool {
        if self.draw.tool.is_some() || self.draw.selected.is_some() {
            self.draw = DrawState::default();
            true
        } else {
            false
        }
    }

    pub fn delete_selected(&mut self) -> bool {
        match self.draw.selected.take() {
            Some(i) if i < self.drawings.len() => {
                self.drawings.remove(i);
                true
            }
            _ => false,
        }
    }

    pub fn reset_view(&mut self) {
        self.glide(|s| {
            if let Some(v) = s.viewport.as_mut() {
                *v = Viewport::fit_last(s.bars.len(), DEFAULT_VISIBLE, v.width_px);
            }
            s.manual_scale = None;
        });
    }

    pub fn pan_bars(&mut self, n: f64) {
        self.glide(|s| {
            if let Some(v) = s.viewport.as_mut() {
                v.pan_bars(n);
                v.clamp(s.bars.len());
            }
        });
    }

    pub fn zoom(&mut self, factor: f64) {
        self.glide(|s| {
            if let Some(v) = s.viewport.as_mut() {
                let anchor = v.width_px * 0.85;
                v.zoom(factor, anchor);
                v.clamp(s.bars.len());
            }
        });
    }

    /// Ease the shown autoscale range toward `target`, so the axis glides as bars scroll
    /// in rather than jumping. Snaps on new data and when switching log scale.
    fn ease_scale(&mut self, ctx: &egui::Context, target: PriceScale) -> PriceScale {
        let (a, b) = target.bounds_t();
        let (lo, hi) = match self.shown_scale {
            Some((lo, hi, log)) if log == target.log && !crate::anim::reduced() => {
                let dt = ctx.input(|i| i.stable_dt).clamp(0.0, 0.1) as f64;
                let k = 1.0 - (-dt / SCALE_TAU).exp();
                let (lo, hi) = (lo + (a - lo) * k, hi + (b - hi) * k);
                if (lo - a).abs() + (hi - b).abs() < (b - a).abs() * 1e-4 {
                    (a, b)
                } else {
                    ctx.request_repaint();
                    (lo, hi)
                }
            }
            _ => (a, b),
        };
        self.shown_scale = Some((lo, hi, target.log));
        let inv = |x: f64| if target.log { x.exp() } else { x };
        PriceScale { lo: inv(lo), hi: inv(hi), ..target }
    }

    fn request_indicators(&self, w: &Worker) {
        if !self.bars.is_empty() {
            w.send(Request::Indicators {
                pane: self.id,
                generation: self.generation,
                indicator_gen: self.indicator_gen,
                bars: self.bars.clone(),
                tf: self.tf,
                specs: self.indicators.clone(),
                palette: theme::palette(),
            });
        }
    }

    fn request_compare(&self, w: &Worker) {
        if let (Some(sym), false) = (&self.compare, self.bars.is_empty()) {
            w.send(Request::Compare {
                pane: self.id,
                generation: self.generation,
                symbol: sym.clone(),
                tf: self.tf,
                base: self.bars.clone(),
            });
        }
    }

    // ---- worker responses -------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn on_history(
        &mut self,
        generation: u64,
        bars: Arc<Vec<Bar>>,
        gpu: Option<SeriesGpu>,
        prepended: usize,
        from_cache: bool,
        exhausted: bool,
        full: bool,
        live: bool,
        w: &Worker,
    ) {
        if generation != self.generation {
            return;
        }
        if live {
            self.last_live = Some(web_time::Instant::now());
        }
        let old_len = self.bars.len();
        let new_len = bars.len();
        if old_len == 0 && new_len > 0 {
            self.reveal_key = crate::anim::fresh_key();
            self.shown_scale = None;
        }
        // Keep a glide in progress on the same bars as the data shifts under it.
        if let Some(g) = self.glide.as_mut() {
            let shift = if prepended > 0 { prepended as f64 } else { new_len as f64 - old_len as f64 };
            g.from.right += shift;
            g.to.right += shift;
        }
        self.bars = bars;
        if let Some(gpu) = gpu {
            self.gpu = Some(gpu);
        } else if live && let (Some(gpu), Some(last)) = (self.gpu.as_mut(), self.bars.last()) {
            gpu.update_last(last);
        }
        self.indicator_gen += 1;
        self.paging = false;
        self.exhausted = end_of_history(self.exhausted, exhausted, prepended, full);
        if !from_cache {
            self.loading = false;
            self.stale = None;
        }
        self.error = None;
        match self.viewport.as_mut() {
            None => {
                self.viewport = Some(Viewport::fit_last(new_len, DEFAULT_VISIBLE, 800.0));
            }
            Some(v) if prepended > 0 => v.right += prepended as f64,
            Some(v) => {
                // A refresh replaced the data: keep the same distance from the latest bar.
                let from_end = old_len as f64 - v.right;
                v.right = new_len as f64 - from_end;
            }
        }
        self.apply_range();
        if self.is_backtest_chart
            && (!self.backtest_markers_loaded
                || self.last_backtest_marker_reload.is_none_or(|t| t.elapsed().as_secs() >= 2))
        {
            self.reload_strategy_markers();
            self.last_backtest_marker_reload = Some(web_time::Instant::now());
        } else {
            self.sync_order_fills(None);
        }
        // Live ticks only move the last bar: refresh indicators at most every 1.5 s and
        // leave the compare series alone. (A live feed filling a gap arrives as a refresh.)
        let due = self.last_indicator_req.is_none_or(|t| t.elapsed().as_millis() >= 1500);
        if !live || due {
            self.request_indicators(w);
            self.last_indicator_req = Some(web_time::Instant::now());
        }
        if !live {
            self.request_compare(w);
        }
    }

    /// The range row's status: errors, loading, or how many bars are shown and from where.
    fn status_text(&self) -> String {
        match (&self.error, self.loading, self.paging) {
            (Some(e), _, _) => format!("ERR {e}"),
            (_, true, _) => "loading…".into(),
            (_, _, true) => "loading history…".into(),
            _ => format!(
                "{} {}bars{}{}{}",
                self.bars.len(),
                if self.stale.is_some() { "cached " } else { "" },
                self.stale.as_deref().map(|e| format!(" · {e}")).unwrap_or_default(),
                if self.log { "  LOG" } else { "" },
                if self.magnet { "  MAGNET" } else { "" }
            ),
        }
    }

    pub fn on_history_error(&mut self, generation: u64, error: String) {
        if generation == self.generation {
            let paging = std::mem::take(&mut self.paging);
            self.loading = false;
            self.exhausted = true;
            if self.bars.is_empty() {
                self.error = Some(error);
            } else if !paging {
                // The refresh after painting from the disk cache failed.
                self.stale = Some(error);
            }
        }
    }

    pub fn on_indicators(&mut self, generation: u64, indicator_gen: u64, built: Vec<BuiltIndicator>) {
        if generation == self.generation && indicator_gen == self.indicator_gen {
            let matching = built.is_empty()
                || built.iter().all(|b| b.overlays.iter().all(|(_, o)| o.line.pyramid.level_len(0) == self.bars.len()));
            if matching {
                self.built = built;
            }
        }
    }

    pub fn on_compare(&mut self, generation: u64, symbol: &str, line: LineRef) {
        if generation == self.generation && self.compare.as_deref() == Some(symbol) {
            self.compare_line = Some(line);
        }
    }

    // ---- coordinate helpers -----------------------------------------------------------

    /// Fractional bar index for a timestamp (extrapolated past either end).
    fn index_of_ts(&self, ts: i64) -> f64 {
        let b = &self.bars;
        let (Some(first), Some(last)) = (b.first(), b.last()) else { return 0.0 };
        let step = self.tf.seconds() as f64;
        if ts > last.ts {
            return (b.len() - 1) as f64 + (ts - last.ts) as f64 / step + 0.5;
        }
        if ts < first.ts {
            return (ts - first.ts) as f64 / step + 0.5;
        }
        b.partition_point(|x| x.ts <= ts).saturating_sub(1) as f64 + 0.5
    }

    fn ts_of_index(&self, idx: f64) -> i64 {
        let b = &self.bars;
        let Some(last) = b.last() else { return 0 };
        let i = idx.floor();
        if i >= b.len() as f64 {
            return last.ts + ((i - (b.len() - 1) as f64) * self.tf.seconds() as f64) as i64;
        }
        if i < 0.0 {
            return b[0].ts + (i * self.tf.seconds() as f64) as i64;
        }
        b[i as usize].ts
    }

    // ---- rendering --------------------------------------------------------------------

    /// Draw the pane into `rect`. Returns true if the pane was clicked (focus request).
    /// Width of [`Self::controls`] (interval and chart-type segmented controls).
    pub fn controls_width(ui: &Ui) -> f32 {
        let tf: Vec<&str> = Timeframe::ALL.iter().map(|t| t.label()).collect();
        let ct: Vec<&str> = ChartType::ALL.iter().map(|c| c.label()).collect();
        widgets::segmented_width(ui, &tf, CONTROL_H) + widgets::segmented_width(ui, &ct, CONTROL_H) + 8.0
    }

    /// Interval and chart-type controls, laid out left to right in `ui`. Returns whether
    /// one was clicked.
    pub fn controls(&mut self, ui: &mut Ui, w: &Worker) -> bool {
        let mut clicked = false;
        let tf_labels: Vec<&str> = Timeframe::ALL.iter().map(|t| t.label()).collect();
        let selected_tf = Timeframe::ALL.iter().position(|t| *t == self.tf);
        if let Some(i) = widgets::segmented(ui, (self.id, "tf"), &tf_labels, selected_tf, CONTROL_H) {
            self.set_timeframe(Timeframe::ALL[i], w);
            clicked = true;
        }
        ui.add_space(8.0);
        let ct_labels: Vec<&str> = ChartType::ALL.iter().map(|c| c.label()).collect();
        let selected_ct = ChartType::ALL.iter().position(|c| *c == self.chart_type);
        if let Some(i) = widgets::segmented(ui, (self.id, "ct"), &ct_labels, selected_ct, CONTROL_H) {
            self.chart_type = ChartType::ALL[i];
            clicked = true;
        }
        clicked
    }

    pub fn show(&mut self, ui: &mut Ui, rect: Rect, focused: bool, w: &Worker) -> bool {
        // Keep every strategy chart tied to the currently promoted unified
        // Long/Short SMA periods rather than stale 5/9 defaults.
        self.sync_strategy_sma_indicators(w);
        let painter = ui.painter_at(rect);
        // Sits under a tab strip inside a card: square top, rounded bottom.
        let r = theme::CARD_RADIUS.saturating_sub(1);
        painter.rect_filled(rect, CornerRadius { nw: 0, ne: 0, sw: r, se: r }, theme::card());
        let mut clicked = false;

        // Controls live in the tab strip when it has room; otherwise a slim header row.
        let header_h = if self.controls_in_strip { 0.0 } else { HEADER_H };
        let header = Rect::from_min_size(rect.min, vec2(rect.width(), header_h));
        if header_h > 0.0 {
            painter.hline(header.x_range(), header.bottom(), Stroke::new(1.0, theme::border()));
            let mut hui = ui.new_child(
                UiBuilder::new()
                    .max_rect(header.shrink2(vec2(8.0, 0.0)))
                    .layout(egui::Layout::left_to_right(egui::Align::Center))
                    .id_salt((self.id, "header")),
            );
            hui.spacing_mut().item_spacing.x = 6.0;
            hui.label(RichText::new(&self.sec.ticker).font(mono(12.0)).color(amber()));
            if self.sec.class == AssetClass::Perp {
                hui.label(RichText::new(tr_core::perps::badge(&self.symbol)).font(ui_font(11.0)).color(theme::perp()));
            }
            if hui.available_width() > Self::controls_width(&hui) {
                clicked |= self.controls(&mut hui, w);
            } else {
                // Narrow pane: the same controls as compact menus.
                hui.menu_button(RichText::new(self.tf.label()).font(ui_font(11.5)), |ui| {
                    for tf in Timeframe::ALL {
                        if ui.radio(self.tf == tf, tf.label()).clicked() {
                            self.set_timeframe(tf, w);
                            clicked = true;
                            ui.close();
                        }
                    }
                });
                hui.menu_button(RichText::new(self.chart_type.label()).font(ui_font(11.5)), |ui| {
                    for ct in ChartType::ALL {
                        if ui.radio(self.chart_type == ct, ct.label()).clicked() {
                            self.chart_type = ct;
                            clicked = true;
                            ui.close();
                        }
                    }
                });
            }
        }
        if self.last_live.is_some_and(|t| t.elapsed().as_secs() < 5) {
            // Live status is event-driven: the worker requests a repaint when
            // new market data arrives, so the indicator must not animate on its
            // own timer and keep WindowServer repainting while the feed is idle.
            let c = pos2(rect.right() - AXIS_W + 12.0, header.bottom() + 10.0);
            painter.circle_filled(c, 3.0, theme::up());
            painter.text(c + vec2(7.0, 0.0), Align2::LEFT_CENTER, "LIVE", ui_font(10.0), theme::up());
        }

        // Bottom quick-range row.
        let range_row = Rect::from_min_max(pos2(rect.left(), rect.bottom() - RANGE_H), rect.max);
        let mut rx = range_row.left() + 6.0;
        for r in Range::ALL {
            let lr = Rect::from_min_size(pos2(rx, range_row.top()), vec2(r.label().len() as f32 * 7.4 + 8.0, RANGE_H));
            let resp = ui.interact(lr, ui.id().with((self.id, "range", r.label())), Sense::click());
            painter.text(
                lr.center(),
                Align2::CENTER_CENTER,
                r.label(),
                mono(11.0),
                if resp.hovered() { amber() } else { muted() },
            );
            if resp.clicked() {
                self.set_range(r, w);
                clicked = true;
            }
            rx = lr.right();
        }
        let status_color = if self.error.is_some() || self.stale.is_some() { theme::down() } else { muted() };
        let status = painter.text(
            pos2(range_row.right() - 6.0, range_row.center().y),
            Align2::RIGHT_CENTER,
            self.status_text(),
            mono(10.5),
            status_color,
        );
        if let Some(target) = self.switch_to {
            let room = status.left() - 12.0 - (rx + 10.0);
            clicked |= self.switch_chip(ui, &painter, pos2(rx + 10.0, range_row.center().y), room, target);
        }

        let body = Rect::from_min_max(pos2(rect.left(), header.bottom()), pos2(rect.right(), range_row.top()));
        let plot_all = Rect::from_min_max(body.min, pos2(body.right() - AXIS_W, body.bottom() - TIME_H));
        if plot_all.width() < 40.0 || plot_all.height() < 40.0 {
            return clicked;
        }

        let Some(gpu) = self.gpu.clone() else {
            let msg = self.error.clone().unwrap_or_else(|| format!("Loading {} {}…", self.symbol, self.tf));
            if self.sec.class == AssetClass::Perp {
                let badge = tr_core::perps::badge(&self.symbol);
                let below = plot_all.center() + vec2(0.0, 20.0);
                painter.text(below, Align2::CENTER_CENTER, badge, ui_font(11.5), theme::perp());
            }
            painter.text(plot_all.center(), Align2::CENTER_CENTER, msg, mono(13.0), amber_dim());
            return clicked;
        };

        // Split plot height between the price pane and oscillator sub-panes.
        let pane_specs: Vec<usize> =
            (0..self.built.len()).filter(|&i| self.built[i].spec.is_pane() && self.indicator_visible(i)).collect();
        let n_sub = pane_specs.len().min(MAX_SUB_PANES);
        // Sub-panes share at most 60% of the plot so prices stay readable.
        let sub_h = if n_sub > 0 {
            (plot_all.height() * 0.2).clamp(50.0, 160.0).min(plot_all.height() * 0.6 / n_sub as f32)
        } else {
            0.0
        };
        let price_rect =
            Rect::from_min_max(plot_all.min, pos2(plot_all.right(), plot_all.bottom() - sub_h * n_sub as f32));

        let len = self.bars.len();
        if let Some(g) = self.glide.as_mut() {
            let now = ui.input(|i| i.time);
            let t = crate::anim::since(ui.ctx(), now - *g.start.get_or_insert(now), GLIDE_SECS);
            self.viewport = Some(g.at(crate::anim::ease_out(t) as f64));
            if t >= 1.0 {
                self.glide = None;
            }
        }
        let v =
            self.viewport.get_or_insert_with(|| Viewport::fit_last(len, DEFAULT_VISIBLE, price_rect.width() as f64));
        v.set_width(price_rect.width() as f64);

        // ---- input ----
        let plot_resp = ui.interact(plot_all, ui.id().with((self.id, "plot")), Sense::click_and_drag());
        let axis_rect =
            Rect::from_min_max(pos2(price_rect.right(), price_rect.top()), pos2(body.right(), price_rect.bottom()));
        let axis_resp = ui.interact(axis_rect, ui.id().with((self.id, "paxis")), Sense::click_and_drag());
        let time_rect =
            Rect::from_min_max(pos2(plot_all.left(), plot_all.bottom()), pos2(plot_all.right(), body.bottom()));
        let time_resp = ui.interact(time_rect, ui.id().with((self.id, "taxis")), Sense::click_and_drag());
        if plot_resp.clicked() || plot_resp.drag_started() || axis_resp.clicked() || time_resp.clicked() {
            clicked = true;
        }
        let hover = plot_resp.hover_pos().filter(|p| self.hover_enabled && plot_all.contains(*p));
        if self.draw.tool.is_none() {
            plot_resp.context_menu(|ui| self.context_menu(ui, w));
        }

        if plot_resp.hovered() || axis_resp.hovered() || time_resp.hovered() {
            let (scroll, zoom_delta) = ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta()));
            if scroll != egui::Vec2::ZERO || zoom_delta != 1.0 {
                self.glide = None;
            }
            let v = self.viewport.as_mut().expect("viewport");
            if let Some(p) = ui.input(|i| i.pointer.hover_pos()) {
                let anchor = (p.x - price_rect.left()).clamp(0.0, price_rect.width()) as f64;
                if scroll.y != 0.0 {
                    v.zoom((scroll.y as f64 * 0.003).exp(), anchor);
                }
                if zoom_delta != 1.0 {
                    v.zoom(zoom_delta as f64, anchor);
                }
            }
            if scroll.x != 0.0 {
                v.pan_px(scroll.x as f64);
            }
        }
        if (self.draw.tool.is_none() && plot_resp.dragged()) || time_resp.dragged() {
            self.glide = None;
        }
        if self.draw.tool.is_none() && plot_resp.dragged() {
            let d = plot_resp.drag_delta();
            self.viewport.as_mut().expect("viewport").pan_px(d.x as f64);
            ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
        }
        if time_resp.dragged() {
            let v = self.viewport.as_mut().expect("viewport");
            let w_px = v.width_px;
            v.zoom((-time_resp.drag_delta().x as f64 * 0.005).exp(), w_px);
            ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        }
        if time_resp.double_clicked() || plot_resp.double_clicked() && self.draw.tool.is_none() {
            self.reset_view();
        }
        let v = *self.viewport.as_ref().expect("viewport");
        let mut v = v;
        v.clamp(len);
        self.viewport = Some(v);

        // Page older history when the left edge approaches loaded data.
        if !self.paging && !self.loading && !self.exhausted && v.left() < v.visible_bars() * 0.3 {
            self.paging = true;
            w.send(Request::MoreHistory {
                pane: self.id,
                generation: self.generation,
                symbol: self.symbol.clone(),
                tf: self.tf,
                existing: self.bars.clone(),
                limit: initial_limit(self.tf),
            });
        }

        // ---- price pane GPU frame ----
        let mut overlays: Vec<Overlay> = self
            .built
            .iter()
            .enumerate()
            .filter(|(i, b)| !b.spec.is_pane() && self.indicator_visible(*i))
            .flat_map(|(_, b)| b.overlays.iter())
            .filter(|(_, o)| o.line.pyramid.level_len(0) == self.bars.len())
            .map(|(_, o)| o.clone())
            .collect();
        if let Some(c) = &self.compare_line {
            let (lo, hi) = self.viewport.as_ref().map(|v| v.visible_range(len)).unwrap_or((0, len));
            let scale = scene::rebase_factor(&gpu.closes, c, lo, hi);
            self.compare_scale = scale;
            overlays.push(Overlay {
                line: c.clone(),
                color: theme::rgba(theme::series(5)),
                kind: LineKind::Line,
                scale,
            });
        }
        let reveal_t =
            crate::anim::progress(ui.ctx(), egui::Id::new(("chart-reveal", self.id)), self.reveal_key, REVEAL_SECS);
        let reveal = Reveal { opacity: ui.opacity(), ..Reveal::sweep(reveal_t, v.left(), v.visible_bars()) };
        let style = Style {
            up: theme::rgba(theme::candle_up()),
            down: theme::rgba(theme::candle_down()),
            color: theme::rgba(amber()),
            pixels_per_point: ui.ctx().pixels_per_point(),
            reveal,
            ..Style::default()
        };
        let mut pane = PricePane {
            series: &gpu,
            chart_type: self.chart_type,
            show_volume: self.show_volume,
            overlays: &overlays,
            viewport: &v,
            height_px: price_rect.height() as f64,
            log: self.log,
            manual_scale: self.manual_scale.map(|mut s| {
                s.height_px = price_rect.height() as f64;
                s
            }),
            style,
        };
        pane.manual_scale = Some(match pane.manual_scale {
            Some(s) => {
                let (a, b) = s.bounds_t();
                self.shown_scale = Some((a, b, s.log));
                s
            }
            None => self.ease_scale(ui.ctx(), scene::autoscale(&pane)),
        });
        let out = scene::price_pane(&pane);
        let mut scale = out.scale;
        scale.height_px = price_rect.height() as f64;
        if axis_resp.dragged() {
            let mut s = self.manual_scale.unwrap_or(scale);
            s.stretch((axis_resp.drag_delta().y as f64 * -0.01).exp());
            self.manual_scale = Some(s);
            ui.ctx().set_cursor_icon(CursorIcon::ResizeVertical);
        }
        if axis_resp.double_clicked() {
            self.manual_scale = None;
        }
        if self.draw.tool.is_none() && plot_resp.dragged() {
            let d = plot_resp.drag_delta();
            let mut s = self.manual_scale.unwrap_or(scale);
            s.pan_px(d.y as f64);
            self.manual_scale = Some(s);
        }

        // Grid first (under the GPU geometry is not possible inside one pass, so draw it
        // faintly; candles are opaque on top visually).
        let price_painter = ui.painter_at(price_rect);
        let ticks = scale::price_ticks(scale.lo, scale.hi, (price_rect.height() / 42.0).max(2.0) as usize);
        let step = if ticks.len() > 1 { ticks[1] - ticks[0] } else { 1.0 };
        let dec = scale::decimals_for(step).max(self.sec.decimals(scale.hi).min(3));
        for t in &ticks {
            let y = price_rect.top() + scale.y_of(*t) as f32;
            price_painter.hline(price_rect.x_range(), y, Stroke::new(1.0, theme::grid()));
        }
        // Closed positions remain pinned to their own entry/exit candles. They
        // are intentionally rendered before the live box so a new position
        // cannot overwrite historical risk information.
        if !self.is_backtest_chart {
            let y = |price: f64| price_rect.top() + scale.y_of(price) as f32;
            for risk in &self.closed_position_risks {
                let Some(exit_ts) = risk.exit_ts else { continue };
                let entry_idx = self.index_of_ts(risk.entry_ts).clamp(0.0, self.bars.len().saturating_sub(1) as f64);
                let exit_idx =
                    self.index_of_ts(exit_ts).clamp(entry_idx + 1.0, self.bars.len().saturating_sub(1) as f64);
                let left = (price_rect.left() + v.x_center(entry_idx as usize) as f32).max(price_rect.left() + 2.0);
                let right = (price_rect.left() + v.x_center(exit_idx as usize) as f32).min(price_rect.right() - 2.0);
                if right <= left {
                    continue;
                }
                let entry_y = y(risk.entry);
                let stop_y = y(risk.stop);
                let target_y = y(risk.target);
                let profit = Rect::from_min_max(pos2(left, target_y.min(entry_y)), pos2(right, target_y.max(entry_y)));
                let loss = Rect::from_min_max(pos2(left, entry_y.min(stop_y)), pos2(right, entry_y.max(stop_y)));
                price_painter.rect_filled(profit, 2.0, theme::up().gamma_multiply(0.08));
                price_painter.rect_filled(loss, 2.0, theme::down().gamma_multiply(0.07));
                let stroke = Stroke::new(1.0, Color32::from_white_alpha(70));
                for line in [target_y, entry_y, stop_y] {
                    price_painter.line_segment([pos2(left, line), pos2(right, line)], stroke);
                }
                price_painter.line_segment([pos2(left, target_y), pos2(left, stop_y)], stroke);
                price_painter.line_segment([pos2(right, target_y), pos2(right, stop_y)], stroke);
            }
        }
        if !self.is_backtest_chart
            && let Some(risk) = self.position_risk
        {
            let y = |price: f64| price_rect.top() + scale.y_of(price) as f32;
            let entry_y = y(risk.entry);
            let stop_y = y(risk.stop);
            let target_y = y(risk.target);
            let grid_lo_y = y(risk.grid_bottom);
            let grid_hi_y = y(risk.grid_top);
            let entry_col = theme::amber();
            let stop_col = theme::down();
            let target_col = theme::up();
            // Professional bounded risk/reward box: the left edge is the
            // position panel anchor and the right edge is the live edge of the
            // chart, so the box never paints as an unbounded full-width band.
            let anchor = if risk.entry_ts > 0 {
                let idx = self.index_of_ts(risk.entry_ts).clamp(0.0, self.bars.len().saturating_sub(1) as f64) as usize;
                price_rect.left() + v.x_center(idx) as f32
            } else {
                price_rect.left() + price_rect.width() * 0.66
            };
            let box_width = price_rect.width() / 3.0;
            let box_left = anchor.clamp(price_rect.left() + 4.0, price_rect.right() - box_width - 4.0);
            let box_right = (box_left + box_width).min(price_rect.right() - 4.0);
            let profit_rect =
                Rect::from_min_max(pos2(box_left, target_y.min(entry_y)), pos2(box_right, target_y.max(entry_y)));
            let loss_rect =
                Rect::from_min_max(pos2(box_left, entry_y.min(stop_y)), pos2(box_right, entry_y.max(stop_y)));
            let profit_alpha = if risk.is_short { 0.14 } else { 0.12 };
            price_painter.rect_filled(profit_rect, 3.0, target_col.gamma_multiply(profit_alpha));
            price_painter.rect_filled(loss_rect, 3.0, stop_col.gamma_multiply(0.12));
            let border = Stroke::new(1.4, Color32::from_white_alpha(115));
            for y_line in [target_y, entry_y, stop_y] {
                price_painter.line_segment([pos2(box_left, y_line), pos2(box_right, y_line)], border);
            }
            price_painter.line_segment([pos2(box_left, target_y), pos2(box_left, stop_y)], border);
            price_painter.line_segment([pos2(box_right, target_y), pos2(box_right, stop_y)], border);
            price_painter.hline(price_rect.x_range(), entry_y, Stroke::new(1.4, entry_col));
            price_painter.hline(price_rect.x_range(), grid_lo_y, Stroke::new(1.0, stop_col.gamma_multiply(0.7)));
            price_painter.hline(price_rect.x_range(), grid_hi_y, Stroke::new(1.0, target_col.gamma_multiply(0.7)));
            let rr = (risk.target - risk.entry).abs() / (risk.entry - risk.stop).abs().max(f64::EPSILON);
            let badge = |text: String, y: f32, color: Color32| {
                let w = (text.len() as f32 * 7.0 + 12.0).max(42.0);
                let r = Rect::from_min_size(pos2(box_right - w, y - 10.0), vec2(w, 18.0));
                price_painter.rect_filled(r, 3.0, Color32::from_black_alpha(190));
                price_painter.text(r.center(), Align2::CENTER_CENTER, text, mono(10.0), color);
            };
            badge(format!("TP  {:.2}", risk.target), target_y, target_col);
            badge(format!("SL  {:.2}", risk.stop), stop_y, stop_col);
            badge(format!("ENTRY  {:.2}  R:R 1:{rr:.2}", risk.entry), entry_y, entry_col);
            price_painter.text(
                pos2(price_rect.left() + 6.0, stop_y - 8.0),
                Align2::LEFT_CENTER,
                "SL",
                mono(10.0),
                stop_col,
            );
            price_painter.text(
                pos2(price_rect.left() + 6.0, target_y - 8.0),
                Align2::LEFT_CENTER,
                "TP",
                mono(10.0),
                target_col,
            );
            price_painter.text(
                pos2(price_rect.left() + 6.0, entry_y - 8.0),
                Align2::LEFT_CENTER,
                "ENTRY",
                mono(10.0),
                entry_col,
            );
            price_painter.text(
                pos2(price_rect.right() - 6.0, grid_lo_y - 8.0),
                Align2::RIGHT_CENTER,
                "GRID LO",
                mono(9.0),
                stop_col,
            );
            price_painter.text(
                pos2(price_rect.right() - 6.0, grid_hi_y - 8.0),
                Align2::RIGHT_CENTER,
                "GRID HI",
                mono(9.0),
                target_col,
            );
        }
        let frame_no = ui.ctx().cumulative_frame_nr();
        let frame = Frame { pane: self.id * 8, frame_no, cmds: out.cmds };
        ui.painter().add(tr_chart::egui_wgpu::Callback::new_paint_callback(price_rect, ChartCallback(Arc::new(frame))));

        // Sub panes.
        let mut sub_rects = Vec::new();
        for (k, &bi) in pane_specs.iter().take(n_sub).enumerate() {
            let b = &self.built[bi];
            let top = price_rect.bottom() + sub_h * k as f32;
            let r = Rect::from_min_max(pos2(plot_all.left(), top), pos2(plot_all.right(), top + sub_h));
            let def = b.spec.def();
            let ovs: Vec<Overlay> = b
                .overlays
                .iter()
                .filter(|(_, o)| o.line.pyramid.level_len(0) == self.bars.len())
                .map(|o| o.1.clone())
                .collect();
            let mut s = style;
            s.thickness_px = 1.3;
            let so = scene::sub_pane(&ovs, &v, r.height() as f64, def.and_then(|d| d.range), s);
            let p = ui.painter_at(r);
            p.hline(r.x_range(), r.top(), Stroke::new(1.0, theme::border()));
            for &lvl in def.map_or(&[][..], |d| d.levels) {
                let y = r.top() + so.scale.y_of(lvl) as f32;
                if r.y_range().contains(y) {
                    p.hline(r.x_range(), y, Stroke::new(1.0, muted().gamma_multiply(0.35)));
                }
            }
            let frame = Frame { pane: self.id * 8 + 1 + k as u64, frame_no, cmds: so.cmds };
            ui.painter().add(tr_chart::egui_wgpu::Callback::new_paint_callback(r, ChartCallback(Arc::new(frame))));
            sub_rects.push((r, bi, so.scale));
        }

        // ---- axes ----
        let axis_painter = ui.painter_at(Rect::from_min_max(pos2(plot_all.right(), body.top()), body.max));
        axis_painter.vline(plot_all.right(), body.y_range(), Stroke::new(1.0, theme::border()));
        let positive_prices = self.bars.last().is_some_and(|b| b.low > 0.0);
        for t in &ticks {
            let y = price_rect.top() + scale.y_of(*t) as f32;
            // The volume headroom can dip below zero; don't label impossible prices.
            if positive_prices && *t < 0.0 {
                continue;
            }
            if y > price_rect.top() + 6.0 && y < price_rect.bottom() - 6.0 {
                axis_painter.text(
                    pos2(plot_all.right() + 6.0, y),
                    Align2::LEFT_CENTER,
                    scale::format_price(*t, dec),
                    mono(11.0),
                    muted(),
                );
            }
        }
        for (r, bi, s) in &sub_rects {
            let label = self.built[*bi].spec.label();
            ui.painter_at(*r).text(r.left_top() + vec2(6.0, 3.0), Align2::LEFT_TOP, label, mono(10.5), muted());
            for t in scale::price_ticks(s.lo, s.hi, 3) {
                let y = r.top() + s.y_of(t) as f32;
                if y > r.top() + 8.0 && y < r.bottom() - 4.0 {
                    axis_painter.text(
                        pos2(plot_all.right() + 6.0, y),
                        Align2::LEFT_CENTER,
                        scale::format_value(t),
                        mono(10.5),
                        muted(),
                    );
                }
            }
        }
        // Time axis labels (sampled so 1M visible bars stays cheap).
        let (lo, hi) = v.visible_range(len);
        let time_painter = ui.painter_at(time_rect);
        time_painter.hline(time_rect.x_range(), time_rect.top(), Stroke::new(1.0, theme::border()));
        if hi > lo {
            let stride = ((hi - lo) / 600).max(1);
            let idxs: Vec<usize> = (lo..hi).step_by(stride).collect();
            let times: Vec<i64> = idxs.iter().map(|&i| self.bars[i].ts).collect();
            let gap = 90.0 / (v.bar_px * stride as f64);
            let mut last_label_right = f32::NEG_INFINITY;
            for (j, label) in scale::time_ticks(&times, 0, times.len(), gap, self.tf) {
                let x = price_rect.left() + v.x_center(idxs[j]) as f32;
                let galley = time_painter.layout_no_wrap(label.clone(), mono(10.5), muted());
                let half_width = galley.size().x * 0.5;
                // Time ticks are selected by bar distance, but labels have
                // different widths (`06 Dec` versus `04:09`). Enforce a
                // pixel-level collision rule as well so labels remain
                // readable at every zoom level and never get clipped by the
                // chart edges.
                if x - half_width < time_rect.left() + 2.0
                    || x + half_width > time_rect.right() - 2.0
                    || x - half_width < last_label_right + 8.0
                {
                    continue;
                }
                ui.painter_at(plot_all).vline(x, plot_all.y_range(), Stroke::new(1.0, theme::grid()));
                time_painter.galley(
                    pos2(x - half_width, time_rect.center().y - galley.size().y * 0.5),
                    galley,
                    muted(),
                );
                last_label_right = x + half_width;
            }
        }

        // Last price line + axis tag, fading in as the sweep reaches the last bar.
        let tag_fade = crate::anim::span(reveal_t, 0.8, 1.0);
        if let Some(last) = self.bars.last()
            && tag_fade > 0.0
        {
            let y = price_rect.top() + scale.y_of(last.close) as f32;
            if price_rect.y_range().contains(y) {
                let col = if last.is_up() { theme::up() } else { theme::down() };
                let mut xx = price_rect.left();
                while xx < price_rect.right() {
                    price_painter.hline(
                        xx..=(xx + 3.0).min(price_rect.right()),
                        y,
                        Stroke::new(1.0, col.gamma_multiply(0.6 * tag_fade)),
                    );
                    xx += 6.0;
                }
                let tag = Rect::from_min_size(pos2(plot_all.right() + 1.0, y - 8.0), vec2(AXIS_W - 2.0, 16.0));
                axis_painter.rect_filled(tag, 0.0, col.gamma_multiply(tag_fade));
                axis_painter.text(
                    tag.left_center() + vec2(5.0, 0.0),
                    Align2::LEFT_CENTER,
                    scale::format_price(last.close, self.sec.decimals(last.close)),
                    mono(11.0),
                    Color32::BLACK.gamma_multiply(tag_fade),
                );
            }
        }

        // ---- drawings ----
        self.paint_drawings(ui, price_rect, &v, &scale, hover, &plot_resp);

        // ---- STRICT CHART SEPARATION ----
        if self.is_backtest_chart {
            // Dedicated Backtest Chart: renders winning backtest parameter markers
            self.paint_strategy_markers(ui, price_rect, &v, &scale, hover);
        } else {
            // Standard Watchlist Chart: ONLY renders real / paper filled buy and sell orders
            self.paint_order_fill_markers(ui, price_rect, &v, &scale, hover);
        }

        // ---- crosshair + legend ----
        let hovered_bar = hover.and_then(|p| v.bar_at((p.x - price_rect.left()) as f64, len));
        if let Some(p) = hover {
            let ch = Stroke::new(1.0, Color32::from_gray(110));
            let plot_painter = ui.painter_at(plot_all);
            let xi = hovered_bar.map(|i| price_rect.left() + v.x_center(i) as f32).unwrap_or(p.x);
            dashed_v(&plot_painter, xi, plot_all.y_range(), ch);
            dashed_h(&plot_painter, plot_all.x_range(), p.y, ch);
            if price_rect.contains(p) {
                let price = scale.price_at((p.y - price_rect.top()) as f64);
                let tag = Rect::from_min_size(pos2(plot_all.right() + 1.0, p.y - 8.0), vec2(AXIS_W - 2.0, 16.0));
                axis_painter.rect_filled(tag, 0.0, Color32::from_gray(70));
                axis_painter.text(
                    tag.left_center() + vec2(5.0, 0.0),
                    Align2::LEFT_CENTER,
                    scale::format_price(price, self.sec.decimals(price)),
                    mono(11.0),
                    Color32::WHITE,
                );
            }
            if let Some(i) = hovered_bar {
                let label = scale::crosshair_label(self.bars[i].ts, self.tf);
                let gw = label.len() as f32 * 7.0 + 10.0;
                let tag_center_x = xi.clamp(time_rect.left() + gw * 0.5, time_rect.right() - gw * 0.5);
                let tag = Rect::from_center_size(pos2(tag_center_x, time_rect.center().y), vec2(gw, TIME_H));
                time_painter.rect_filled(tag, 0.0, Color32::from_gray(70));
                time_painter.text(tag.center(), Align2::CENTER_CENTER, label, mono(10.5), Color32::WHITE);
            }
            if self.draw.tool.is_some() {
                ui.ctx().set_cursor_icon(CursorIcon::Crosshair);
            }
        }
        self.paint_legend(ui, price_rect, hovered_bar.unwrap_or(len.saturating_sub(1)), &sub_rects);
        if !self.is_backtest_chart && matches!(self.sec.class, tr_core::AssetClass::Equity | tr_core::AssetClass::Etf) {
            clicked |= self.trade_buttons(ui, plot_all);
        }

        let _ = focused; // the surrounding card shows focus
        clicked
    }

    /// Sell button in the plot's top-right corner: only appears when there is an open position.
    fn trade_buttons(&mut self, ui: &mut Ui, plot: Rect) -> bool {
        if self.open_position_qty.abs() < 1e-4 {
            return false;
        }

        let h = 20.0;
        let x = plot.right() - 8.0;
        let mut clicked = false;

        let label = "SELL";
        let tip = format!("Close / Sell Open Position ({:.2} shs) (⇧S)", self.open_position_qty);
        let color = theme::down();

        let g = ui.painter().layout_no_wrap(label.into(), mono(11.0), Color32::WHITE);
        let w = g.size().x + 18.0;
        let r = Rect::from_min_size(pos2(x - w, plot.top() + 6.0), vec2(w, h));
        let resp = ui.interact(r, ui.id().with((self.id, "trade", label)), Sense::click()).on_hover_text(tip);
        let fill = if resp.hovered() { color } else { color.gamma_multiply(0.8) };
        let p = ui.painter();
        p.rect_filled(r, h / 2.0, fill);
        p.galley(r.center() - g.size() / 2.0, g, Color32::WHITE);
        if resp.clicked() {
            self.actions.push(Action::Command(format!("SELL {}", self.symbol)));
            clicked = true;
        }

        clicked
    }

    fn context_menu(&mut self, ui: &mut Ui, w: &Worker) {
        ui.set_min_width(190.0);
        if ui.button("Reset View").clicked() {
            self.reset_view();
            ui.close();
        }
        ui.menu_button("Chart Type", |ui| {
            for ct in ChartType::ALL {
                if ui.radio(self.chart_type == ct, ct.label()).clicked() {
                    self.chart_type = ct;
                    ui.close();
                }
            }
        });
        ui.menu_button("Indicators", |ui| {
            ui.set_min_width(220.0);
            if ui.button("Search Indicators…").clicked() {
                self.actions.push(Action::Command("IND".into()));
                ui.close();
            }
            ui.separator();
            ui.label(RichText::new("Strategy indicator groups").small().color(muted()));
            ui.horizontal(|ui| {
                if ui.selectable_label(self.long_indicators_visible, "Long").clicked() {
                    self.long_indicators_visible = !self.long_indicators_visible;
                }
                if ui.selectable_label(self.short_indicators_visible, "Short").clicked() {
                    self.short_indicators_visible = !self.short_indicators_visible;
                }
            });
            if !self.indicators.is_empty() {
                ui.separator();
                ui.label(RichText::new("On this chart").small().color(muted()));
                for spec in self.indicators.clone() {
                    if ui.checkbox(&mut true, spec.label()).on_hover_text(spec.name()).clicked() {
                        self.toggle_indicator(spec, w);
                    }
                }
            }
            ui.separator();
            for cat in Category::ALL {
                ui.menu_button(cat.label(), |ui| {
                    ui.set_min_width(260.0);
                    egui::ScrollArea::vertical().max_height(440.0).show(ui, |ui| {
                        for def in registry::all().iter().filter(|d| d.category == cat) {
                            let on = self.indicators.iter().any(|s| s.code == def.code);
                            let hover = IndicatorSpec::of(def).label();
                            if ui.checkbox(&mut on.clone(), def.name).on_hover_text(hover).clicked() {
                                if on {
                                    self.remove_indicator(def.code, w);
                                } else {
                                    self.toggle_indicator(IndicatorSpec::of(def), w);
                                }
                            }
                        }
                    });
                });
            }
            ui.separator();
            if ui.button("Remove All").clicked() {
                self.clear_indicators();
                ui.close();
            }
        });
        ui.menu_button("Draw", |ui| {
            let alt = if cfg!(target_os = "macos") { "⌥" } else { "Alt+" };
            for (tool, key) in
                [(Tool::Trendline, "T"), (Tool::Horizontal, "H"), (Tool::Vertical, "V"), (Tool::Fib, "F")]
            {
                if ui.add(egui::Button::new(tool.label()).shortcut_text(format!("{alt}{key}"))).clicked() {
                    self.start_tool(tool);
                    ui.close();
                }
            }
            if ui.button("Remove All Drawings").clicked() {
                self.drawings.clear();
                ui.close();
            }
        });
        ui.checkbox(&mut self.log, "Log Scale");
        ui.checkbox(&mut self.magnet, "Magnet");
        ui.checkbox(&mut self.show_volume, "Volume");
        ui.separator();
        if ui.button("Add to Watchlist").clicked() {
            self.actions.push(Action::AddToWatchlist(self.symbol.clone()));
            ui.close();
        }
    }

    /// The range row's link between a security and its HIP-3 perp, drawn when it fits in
    /// `room`. Clicking it (or ⇧P) loads the other one here.
    fn switch_chip(&mut self, ui: &Ui, painter: &egui::Painter, left: Pos2, room: f32, target: &str) -> bool {
        let to_perp = tr_core::perps::is_perp(target);
        let label = if to_perp { format!("⇄ {target} PERP") } else { format!("⇄ {target}") };
        let g = painter.layout_no_wrap(label, mono(11.0), theme::perp());
        if g.size().x + 10.0 > room {
            return false;
        }
        let r = Rect::from_min_size(pos2(left.x, left.y - RANGE_H / 2.0 + 2.0), vec2(g.size().x + 10.0, RANGE_H - 4.0));
        let resp = ui.interact(r, ui.id().with((self.id, "perp-switch")), Sense::click());
        let fill = if resp.hovered() { theme::control_hover() } else { theme::control() };
        painter.rect_filled(r, 3.0, fill);
        painter.galley(pos2(r.left() + 5.0, r.center().y - g.size().y / 2.0), g, theme::perp());
        let tip = match tr_core::perps::link_for(if to_perp { target } else { &self.symbol }) {
            Some(l) if to_perp => format!(
                "Open {target}, the HIP-3 perp on Hyperliquid's {} dex (⇧P). It references {}. A perp's price \
                 can differ from the listed instrument's, and it trades when that market is closed.",
                tr_core::perps::venue(target).unwrap_or("xyz"),
                l.reference
            ),
            _ => format!("Open {target}, the listed instrument this perp references (⇧P)"),
        };
        let resp = resp.on_hover_text(tip);
        if resp.clicked() {
            self.actions.push(Action::OpenChart(target.to_string()));
        }
        resp.clicked()
    }

    fn paint_legend(&mut self, ui: &mut Ui, price_rect: Rect, i: usize, sub_rects: &[(Rect, usize, PriceScale)]) {
        let Some(b) = self.bars.get(i) else { return };
        let p = ui.painter_at(price_rect);
        let prev = if i > 0 { self.bars[i - 1].close } else { b.open };
        let chg = b.close - prev;
        let col = if chg >= 0.0 { theme::up() } else { theme::down() };
        let dec = self.sec.decimals(b.close);
        let mut x = price_rect.left() + 6.0;
        let y = price_rect.top() + 4.0;
        let put = |text: String, color: Color32, x: &mut f32| {
            let g = p.layout_no_wrap(text, mono(11.5), color);
            p.galley(pos2(*x, y), g.clone(), color);
            *x += g.size().x + 8.0;
        };
        put(format!("{} · {}", self.sec.ticker, self.tf), amber(), &mut x);
        if self.sec.class == AssetClass::Perp {
            put(tr_core::perps::badge(&self.symbol), theme::perp(), &mut x);
        }
        for (k, val) in [("O", b.open), ("H", b.high), ("L", b.low), ("C", b.close)] {
            put(format!("{k}{val:.dec$}"), col, &mut x);
        }
        put(format!("{:+.dec$} ({:+.2}%)", chg, if prev != 0.0 { chg / prev * 100.0 } else { 0.0 }), col, &mut x);
        put(format!("Vol {}", scale::format_volume(b.volume)), muted(), &mut x);

        // TradingView-style visibility eyes for the two strategy indicator groups.
        // These are deliberately on-chart controls, not only menu state.
        let eye_y = y + 16.0;
        let eye_w = 76.0;
        let short_rect = Rect::from_min_size(pos2(price_rect.right() - eye_w - 6.0, eye_y), vec2(eye_w, 18.0));
        let long_rect = Rect::from_min_size(pos2(short_rect.left() - eye_w - 4.0, eye_y), vec2(eye_w, 18.0));
        if ui
            .put(
                long_rect,
                egui::Button::new(if self.long_indicators_visible { "◉ Long" } else { "○ Long" })
                    .fill(Color32::TRANSPARENT),
            )
            .clicked()
        {
            self.long_indicators_visible = !self.long_indicators_visible;
        }
        if ui
            .put(
                short_rect,
                egui::Button::new(if self.short_indicators_visible { "◉ Short" } else { "○ Short" })
                    .fill(Color32::TRANSPARENT),
            )
            .clicked()
        {
            self.short_indicators_visible = !self.short_indicators_visible;
        }

        // Overlay indicator values, one per line.
        let mut ly = y + 16.0;
        let value_at = |l: &LineRef| {
            if l.pyramid.level_len(0) == self.bars.len() {
                l.pyramid.data.get(i).map(|p| p[1] as f64).filter(|v| v.is_finite())
            } else {
                None
            }
        };
        for (_i, bi) in self.built.iter().enumerate().filter(|(i, b)| !b.spec.is_pane() && self.indicator_visible(*i)) {
            let vals: Vec<String> = bi
                .overlays
                .iter()
                .filter_map(|(_, o)| value_at(&o.line).map(|v| format!("{v:.prec$}", prec = dec.min(4))))
                .collect();
            if vals.is_empty() {
                continue;
            }
            let c = bi.overlays.get(bi.overlays.len() / 2).map_or(text(), |o| opaque(&o.1));
            p.text(
                pos2(price_rect.left() + 6.0, ly),
                Align2::LEFT_TOP,
                format!("{}  {}", bi.spec.label(), vals.join(" ")),
                mono(11.0),
                c,
            );
            ly += 14.0;
        }
        let hidden = self.built.iter().filter(|b| b.spec.is_pane()).count().saturating_sub(sub_rects.len());
        if hidden > 0 {
            let note =
                format!("+{hidden} more oscillator{} (max {MAX_SUB_PANES} panes)", if hidden == 1 { "" } else { "s" });
            p.text(pos2(price_rect.left() + 6.0, ly), Align2::LEFT_TOP, note, mono(11.0), muted());
            ly += 14.0;
        }
        if let (Some(sym), Some(line)) = (&self.compare, &self.compare_line) {
            // Raw price plus performance relative to the left edge of the view.
            let raw = value_at(line);
            let rel = raw.zip(self.bars.get(i)).map(|(r, b)| (r * self.compare_scale / b.close - 1.0) * 100.0);
            let text = match (raw, rel) {
                (Some(r), Some(rel)) => format!("CMP {sym}  {r:.2}  ({rel:+.2}% vs {})", self.symbol),
                _ => format!("CMP {sym}"),
            };
            p.text(pos2(price_rect.left() + 6.0, ly), Align2::LEFT_TOP, text, mono(11.0), theme::series(5));
            ly += 14.0;
        }
        if let Some(tool) = self.draw.tool {
            let msg = if self.draw.pending.is_some() {
                "click second point (Esc cancels)"
            } else {
                "click to place (Esc cancels)"
            };
            p.text(
                pos2(price_rect.left() + 6.0, ly),
                Align2::LEFT_TOP,
                format!("{}: {msg}", tool.label()),
                mono(11.0),
                amber(),
            );
        }
        for (r, bi, _) in sub_rects {
            let b = &self.built[*bi];
            let painter = ui.painter_at(*r);
            // Values start after the pane's label (drawn with the axes).
            let mut x = r.left() + 18.0 + painter.layout_no_wrap(b.spec.label(), mono(10.5), muted()).size().x;
            for (name, o) in &b.overlays {
                let Some(v) = value_at(&o.line) else { continue };
                let color = if o.kind == LineKind::Hist { text() } else { opaque(o) };
                let g = painter.layout_no_wrap(format!("{name} {}", scale::format_value(v)), mono(10.5), color);
                let w = g.size().x;
                painter.galley(pos2(x, r.top() + 3.0), g, color);
                x += w + 10.0;
            }
        }
    }

    fn drawing_shapes(&self, d: &Drawing, rect: Rect, v: &Viewport, s: &PriceScale) -> Vec<(Shape, Option<String>)> {
        let px =
            |a: &Anchor| [rect.left() as f64 + v.x_of(self.index_of_ts(a.ts)), rect.top() as f64 + s.y_of(a.price)];
        match d.tool {
            Tool::Trendline => vec![(Shape::Segment(px(&d.a), px(&d.b)), None)],
            Tool::Horizontal => vec![(Shape::HLine(px(&d.a)[1]), Some(format!("{:.2}", d.a.price)))],
            Tool::Vertical => vec![(Shape::VLine(px(&d.a)[0]), None)],
            Tool::Fib => {
                let (xa, xb) = (px(&d.a)[0], px(&d.b)[0]);
                let (x0, x1) = (xa.min(xb), xa.max(xb));
                d.fib_levels()
                    .into_iter()
                    .map(|(r, price)| {
                        let y = rect.top() as f64 + s.y_of(price);
                        (Shape::Segment([x0, y], [x1, y]), Some(format!("{r:.3} ({price:.2})")))
                    })
                    .collect()
            }
        }
    }

    fn paint_drawings(
        &mut self,
        ui: &Ui,
        rect: Rect,
        v: &Viewport,
        s: &PriceScale,
        hover: Option<Pos2>,
        resp: &egui::Response,
    ) {
        let p = ui.painter_at(rect);
        let pointer_anchor = |this: &Self, pos: Pos2| -> Anchor {
            let idx = v.index_at((pos.x - rect.left()) as f64);
            let mut price = s.price_at((pos.y - rect.top()) as f64);
            if this.magnet
                && let Some(b) = this.bars.get(idx.floor().max(0.0) as usize)
            {
                price = drawings::magnet(price, [b.open, b.high, b.low, b.close]);
            }
            Anchor { ts: this.ts_of_index(idx), price }
        };

        // Placement.
        if let (Some(tool), true, Some(pos)) = (self.draw.tool, resp.clicked(), resp.interact_pointer_pos()) {
            let a = pointer_anchor(self, pos);
            if tool.points() == 1 {
                self.drawings.push(Drawing::new(tool, a, a));
                self.draw = DrawState::default();
            } else if let Some(first) = self.draw.pending.take() {
                self.drawings.push(Drawing::new(tool, first, a));
                self.draw = DrawState::default();
            } else {
                self.draw.pending = Some(a);
            }
        } else if self.draw.tool.is_none() && resp.clicked() {
            // Selection by proximity.
            self.draw.selected = resp.interact_pointer_pos().and_then(|pos| {
                self.drawings.iter().enumerate().find_map(|(i, d)| {
                    let near = self
                        .drawing_shapes(d, rect, v, s)
                        .iter()
                        .any(|(sh, _)| drawings::distance(sh, [pos.x as f64, pos.y as f64]) < 6.0);
                    near.then_some(i)
                })
            });
        }

        let mut all: Vec<(Drawing, bool)> =
            self.drawings.iter().cloned().enumerate().map(|(i, d)| (d, self.draw.selected == Some(i))).collect();
        if let (Some(tool), Some(first), Some(h)) = (self.draw.tool, self.draw.pending, hover) {
            all.push((Drawing::new(tool, first, pointer_anchor(self, h)), true));
        }
        for (d, selected) in all {
            let color = if selected { amber() } else { theme::cyan() };
            let stroke = Stroke::new(if selected { 2.0 } else { 1.3 }, color);
            for (shape, label) in self.drawing_shapes(&d, rect, v, s) {
                match shape {
                    Shape::Segment(a, b) => {
                        p.line_segment([pos2(a[0] as f32, a[1] as f32), pos2(b[0] as f32, b[1] as f32)], stroke);
                        if let Some(l) = label {
                            p.text(
                                pos2(a[0] as f32 + 3.0, a[1] as f32 - 1.0),
                                Align2::LEFT_BOTTOM,
                                l,
                                mono(10.0),
                                color,
                            );
                        }
                        if selected && d.tool == Tool::Trendline {
                            for q in [a, b] {
                                p.circle_filled(pos2(q[0] as f32, q[1] as f32), 3.5, amber());
                            }
                        }
                    }
                    Shape::HLine(y) => {
                        p.hline(rect.x_range(), y as f32, stroke);
                        if let Some(l) = label {
                            p.text(
                                pos2(rect.right() - 4.0, y as f32 - 1.0),
                                Align2::RIGHT_BOTTOM,
                                l,
                                mono(10.0),
                                color,
                            );
                        }
                    }
                    Shape::VLine(x) => {
                        p.vline(x as f32, rect.y_range(), stroke);
                    }
                }
            }
        }
    }

    /// Loads the exact persisted winning trades used by BT Params for chart markers.
    pub fn reload_strategy_markers(&mut self) {
        if !self.is_backtest_chart || self.bars.is_empty() {
            return;
        }
        let data_root = crate::worker::data_dir();
        // The chart replay must use the exact persisted unified winner that
        // produced the BT Params result, not the chart timeframe or a
        // compatibility paper config.
        let Some((long_result, short_result)) =
            tr_strategy::load_latest_unified_directional_results(&data_root, tr_data::BYBIT_SYMBOL)
        else {
            self.strategy_markers.clear();
            self.backtest_markers_loaded = true;
            return;
        };
        if long_result.total_trades == 0 && short_result.total_trades == 0 {
            self.strategy_markers.clear();
            self.backtest_markers_loaded = true;
            return;
        }

        // Render the exact persisted trades used by BT Params. This keeps
        // chart markers correlated with the displayed result, including its
        // 12-hour scored candle population plus real warmup and walk-forward/OOS boundaries.
        let mut trades = long_result.trades;
        trades.extend(short_result.trades);
        trades.sort_by_key(|trade| trade.entry_time.clone());
        self.strategy_markers = tr_strategy::trades_to_markers(&trades);
        self.backtest_markers_loaded = true;
    }

    /// Paints Buy (B) and Sell (S) markers on candlestick chart for winning promoted strategy parameters.
    fn paint_strategy_markers(&self, ui: &Ui, rect: Rect, v: &Viewport, s: &PriceScale, hover: Option<Pos2>) {
        if self.strategy_markers.is_empty() || self.bars.is_empty() {
            return;
        }
        let p = ui.painter_at(rect);
        let len = self.bars.len();
        let (lo, hi) = v.visible_range(len);
        let full_r = (v.bar_px as f32 * 0.45).clamp(5.0, 9.0);
        let mut best: Option<(f32, usize, Pos2)> = None;
        let mut last_label_x = None;

        for (mi, m) in self.strategy_markers.iter().enumerate() {
            let is_short_trade = m.label.starts_with("SHORT");
            if (is_short_trade && !self.short_indicators_visible) || (!is_short_trade && !self.long_indicators_visible)
            {
                continue;
            }
            let idx = self.index_of_ts(m.ts).floor();
            if idx < lo as f64 || idx >= hi as f64 || idx < 0.0 || idx >= len as f64 {
                continue;
            }
            let i = idx as usize;
            let bar = self.bars[i];
            let x = rect.left() + v.x_center(i) as f32;
            let off = 6.0 + full_r;

            let is_exit = m.pnl_pct.is_some();
            // Marker colours encode both direction and lifecycle.  A buy is a
            // long entry or short exit; a sell is a short entry or long exit.
            // P&L remains in the exit label, while colour makes side/action
            // immediately distinguishable on the chart.
            let marker_col = match (is_exit, m.is_buy) {
                (false, true) => theme::up(),    // long entry
                (true, false) => theme::cyan(),  // long exit
                (false, false) => theme::down(), // short entry
                (true, true) => theme::amber(),  // short exit / cover
            };
            let (y, col, letter) = if m.is_buy {
                (rect.top() + s.y_of(bar.low) as f32 + off, marker_col, if is_exit { "C" } else { "L" })
            } else {
                (rect.top() + s.y_of(bar.high) as f32 - off, marker_col, if is_exit { "X" } else { "S" })
            };

            let c = Pos2::new(x, y);
            p.circle_filled(c, full_r, col);
            p.circle_stroke(c, full_r, Stroke::new(1.0, Color32::WHITE));
            p.text(c, Align2::CENTER_CENTER, letter, mono(full_r * 1.3), Color32::WHITE);

            // Entries show price only; exits show realized PnL.  This must use
            // pnl_pct presence rather than buy/sell side because short entries
            // are sells and short exits are buys.
            let show_label = marker_label_allowed(v.bar_px, x, last_label_x, is_exit);
            if show_label {
                last_label_x = Some(x);
            }
            if show_label && !is_exit {
                let text_label = format!("{} ${:.2}", if m.is_buy { "LONG ENTRY" } else { "SHORT ENTRY" }, m.price);
                let galley = ui.painter().layout_no_wrap(text_label, mono(10.0), Color32::WHITE);
                let badge_center = Pos2::new(x, y + full_r + 3.0 + galley.size().y * 0.5);
                let badge_rect = Rect::from_center_size(badge_center, galley.size() + vec2(8.0, 4.0));
                // Short entries are sells and must remain visually bearish;
                // never paint them with the long-entry green.
                p.rect_filled(badge_rect, 3.0, if m.is_buy { theme::up() } else { theme::amber() });
                p.galley(badge_rect.center() - galley.size() * 0.5, galley, Color32::WHITE);
            } else if show_label {
                let pnl = m.pnl_pct.expect("exit markers carry realized PnL");
                let pnl_col = match m.is_buy {
                    true => theme::amber(), // short exit / cover
                    false => theme::cyan(), // long exit
                };
                let exit_action = if m.is_buy { "SHORT COVER" } else { "LONG CLOSE" };
                let text_label = format!("{exit_action} ${:.2} 11x margin {:+.1}%", m.price, pnl);
                let galley = ui.painter().layout_no_wrap(text_label, mono(10.0), Color32::WHITE);
                let badge_center = Pos2::new(x, y - full_r - 3.0 - galley.size().y * 0.5);
                let badge_rect = Rect::from_center_size(badge_center, galley.size() + vec2(8.0, 4.0));
                p.rect_filled(badge_rect, 3.0, pnl_col);
                p.galley(badge_rect.center() - galley.size() * 0.5, galley, Color32::WHITE);
            }

            if let Some(h) = hover {
                let d = h.distance(c);
                if d <= full_r + 4.0 && best.is_none_or(|b| d < b.0) {
                    best = Some((d, mi, c));
                }
            }
        }

        if let Some((_, mi, c)) = best {
            let m = &self.strategy_markers[mi];
            strat_hover_card(ui, c, m);
        }
    }

    /// Translates an order timestamp (which may be UTC) to the timestamp scale of the bars,
    /// accounting for market-time representations (e.g. US Eastern Time vs UTC).
    pub fn match_bar_ts(&self, ts: i64) -> i64 {
        let b = &self.bars;
        let (Some(first), Some(last)) = (b.first(), b.last()) else { return ts };
        let step = self.tf.seconds().max(60);
        let min_ts = first.ts.saturating_sub(step);
        let max_ts = last.ts.saturating_add(step);

        if ts >= min_ts && ts <= max_ts {
            return ts;
        }
        // US Eastern Standard Time is UTC-5 (18,000s)
        let est = ts - 18_000;
        if est >= min_ts && est <= max_ts {
            return est;
        }
        // US Eastern Daylight Time is UTC-4 (14,400s)
        let edt = ts - 14_400;
        if edt >= min_ts && edt <= max_ts {
            return edt;
        }
        // Opposite direction if bars are UTC and fill was recorded in local
        let plus_est = ts + 18_000;
        if plus_est >= min_ts && plus_est <= max_ts {
            return plus_est;
        }
        let plus_edt = ts + 14_400;
        if plus_edt >= min_ts && plus_edt <= max_ts {
            return plus_edt;
        }
        ts
    }

    /// Syncs real and paper filled orders from the active portfolio onto this chart.
    pub fn sync_order_fills(&mut self, portfolio: Option<&tr_broker::Portfolio>) {
        self.order_fill_markers.clear();
        self.open_position_qty = 0.0;
        let previous_risk = self.position_risk.take();

        // Bybit live mode is backed by authenticated execution history, never
        // by the broker demo book. Anchor at the latest completed 7m candle and
        // retain only the preceding 24 hours of actual executions.
        if self.execution_chart_mode == ExecutionChartMode::Live
            && tr_data::security(&self.symbol).ticker.eq_ignore_ascii_case(tr_data::BYBIT_SYMBOL)
        {
            let anchor_ms = (chrono::Utc::now().timestamp_millis() / (7 * 60 * 1_000)) * (7 * 60 * 1_000) - 1;
            if let Some(risk) = tr_strategy::load_live_position_risk(&crate::worker::data_dir()) {
                self.open_position_qty = risk.size;
                self.position_risk = Some(PositionRiskOverlay {
                    entry_ts: 0,
                    entry: risk.entry_price,
                    stop: risk.stop_loss,
                    target: risk.take_profit,
                    grid_bottom: risk.stop_loss,
                    grid_top: risk.take_profit,
                    is_short: risk.side.eq_ignore_ascii_case("Sell") || risk.side.eq_ignore_ascii_case("Short"),
                    exit_ts: None,
                });
            }
            if let Ok(fills) = tr_strategy::load_live_execution_fills(&crate::worker::data_dir(), anchor_ms) {
                self.order_fill_markers = fills
                    .into_iter()
                    .map(|fill| OrderFillMarker {
                        ts: fill.ts_ms / 1_000,
                        is_buy: fill.side.eq_ignore_ascii_case("Buy"),
                        price: fill.price,
                        qty: fill.qty,
                        order_id: fill.order_id,
                        label: format!("LIVE {}", fill.side.to_uppercase()),
                        pnl_usd: None,
                        pnl_pct: None,
                    })
                    .collect();
            }
            return;
        }

        // 1. Determine which portfolio to read from: passed-in or demo-account fallback
        let fallback_pf;
        let mut pf_to_use = if self.execution_chart_mode == ExecutionChartMode::Live { portfolio } else { None };
        // BTCUSDT has its own durable autonomous paper ledger. Never mix the
        // legacy demo-book fills into the BTC paper chart.
        let is_bybit_paper_chart = tr_data::security(&self.symbol).ticker.eq_ignore_ascii_case(tr_data::BYBIT_SYMBOL);
        if !is_bybit_paper_chart && pf_to_use.is_none_or(|p| p.activities.is_empty() && p.orders.is_empty()) {
            let path = crate::worker::data_dir().join("demo-account.json");
            if let Ok(bytes) = crate::storage::read(&path)
                && let Ok(book) = tr_broker::demo::DemoBook::from_json(&bytes)
            {
                fallback_pf = book.portfolio();
                pf_to_use = Some(&fallback_pf);
            }
        }

        let normalize = |s: &str| -> String {
            let mut s = s.trim();
            if let Some(rest) = s.strip_prefix("US.").or_else(|| s.strip_prefix("AU.")) {
                s = rest;
            }
            if let Some(first) = s.split_whitespace().next() {
                s = first;
            }
            let compact: String = s.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_uppercase();
            if matches!(
                compact.as_str(),
                "BTC" | "BTCUSD" | "BTCUSDT" | "BTCUSDTUSD" | "BTCUSDCURNCY" | "BTCUSDTCURNCY"
            ) {
                return tr_data::BYBIT_SYMBOL.to_string();
            }
            s.strip_suffix("-USD").unwrap_or(s).to_uppercase()
        };

        let norm_ticker = normalize(&self.sec.ticker);
        let norm_sym = normalize(&self.symbol);
        let sec_ticker = self.sec.ticker.clone();
        let chart_symbol = self.symbol.clone();

        let matches_sym = |s: &str| -> bool {
            let ns = normalize(s);
            ns == norm_ticker
                || ns == norm_sym
                || s.eq_ignore_ascii_case(&sec_ticker)
                || s.eq_ignore_ascii_case(&chart_symbol)
        };

        if let Some(pf) = pf_to_use {
            // 2. Track open positions for this security
            for pos in &pf.positions {
                if matches_sym(&pos.symbol) {
                    self.open_position_qty += pos.units;
                }
            }

            // 3. Process activities (executed trades/fills)
            for act in &pf.activities {
                if let Some(act_sym) = &act.symbol
                    && matches_sym(act_sym)
                {
                    let is_buy = act.kind.eq_ignore_ascii_case("BUY");
                    let is_sell = act.kind.eq_ignore_ascii_case("SELL");
                    if is_buy || is_sell {
                        let price = act.price.unwrap_or(0.0);
                        let qty = act.units.unwrap_or(0.0).abs();
                        let ts = act.trade_date.map(|t| t.timestamp()).unwrap_or(0);
                        self.order_fill_markers.push(OrderFillMarker {
                            ts,
                            is_buy,
                            price,
                            qty,
                            order_id: act.id.clone(),
                            label: format!("{} {:.2} @ ${:.2}", act.kind, qty, price),
                            pnl_usd: None,
                            pnl_pct: None,
                        });
                    }
                }
            }

            // 4. Process filled orders (avoiding duplicating activities with same order ID)
            for ord in &pf.orders {
                if matches_sym(&ord.symbol) {
                    let filled_qty = ord.filled.unwrap_or(0.0);
                    let is_filled = ord.status == "EXECUTED"
                        || ord.status == "FILLED"
                        || ord.status == "CLOSED"
                        || filled_qty > 0.0;
                    if is_filled {
                        let is_buy = ord.is_buy();
                        let price = ord.execution_price.or(ord.limit_price).unwrap_or(0.0);
                        let qty = if filled_qty > 0.0 { filled_qty } else { ord.quantity.unwrap_or(0.0) }.abs();
                        let ts = ord.updated.or(ord.placed).map(|t| t.timestamp()).unwrap_or(0);
                        let ord_id_pref = format!("fill-{}", ord.id);
                        if !self.order_fill_markers.iter().any(|m| m.order_id == ord.id || m.order_id == ord_id_pref) {
                            self.order_fill_markers.push(OrderFillMarker {
                                ts,
                                is_buy,
                                price,
                                qty,
                                order_id: ord.id.clone(),
                                label: format!("{} {:.2} @ ${:.2}", ord.action, qty, price),
                                pnl_usd: None,
                                pnl_pct: None,
                            });
                        }
                    }
                }
            }
        }

        // 5. Add autonomous local-paper fills. This is called only for standard watchlist
        // charts; backtest charts use their own isolated simulated markers.
        if self.execution_chart_mode == ExecutionChartMode::Paper {
            self.append_autonomous_paper_fills(&crate::worker::data_dir(), &matches_sym);
        }

        if self.open_position_qty <= 0.0
            && let Some(mut closed) = previous_risk
            && let Some(exit_ts) =
                self.order_fill_markers.iter().filter(|fill| fill.ts > closed.entry_ts).map(|fill| fill.ts).max()
        {
            closed.exit_ts = Some(exit_ts);
            if !self.closed_position_risks.iter().any(|old| old.entry_ts == closed.entry_ts) {
                self.closed_position_risks.push(closed);
                self.closed_position_risks.truncate(100);
            }
        }

        self.order_fill_markers.sort_by_key(|m| m.ts);
    }

    fn append_autonomous_paper_fills(&mut self, root: &std::path::Path, matches_sym: &impl Fn(&str) -> bool) {
        let Ok(state) = tr_strategy::load_paper_chart_state(root) else { return };
        for position in state.positions.values() {
            if matches_sym(&position.symbol) {
                self.open_position_qty += position.qty;
                let Some(snapshot) = position.strategy_snapshot.as_ref() else { continue };
                let short = snapshot.params.direction == tr_strategy::TradeDirection::Short;
                let entry = position.entry_price;
                let stop = if short {
                    entry * (1.0 + snapshot.params.stop_loss_pct)
                } else {
                    entry * (1.0 - snapshot.params.stop_loss_pct)
                };
                let target = if short {
                    entry * (1.0 - snapshot.params.take_profit_pct)
                } else {
                    entry * (1.0 + snapshot.params.take_profit_pct)
                };
                self.position_risk = Some(PositionRiskOverlay {
                    entry_ts: chrono::DateTime::parse_from_rfc3339(&position.entry_time)
                        .map(|t| t.timestamp())
                        .unwrap_or(0),
                    entry,
                    stop,
                    target,
                    grid_bottom: snapshot.entry_grid.bottom,
                    grid_top: snapshot.entry_grid.top,
                    is_short: short,
                    exit_ts: None,
                });
            }
        }
        for alert in state.alerts {
            if !matches_sym(&alert.symbol) || self.order_fill_markers.iter().any(|m| m.order_id == alert.id) {
                continue;
            }
            let is_buy = matches!(alert.alert_type, tr_strategy::SignalAlertType::Buy);
            let is_short = alert.reason.starts_with("SHORT_");
            let price = if is_buy { alert.entry_price } else { alert.exit_price.unwrap_or(alert.entry_price) };
            self.order_fill_markers.push(OrderFillMarker {
                ts: alert.timestamp,
                is_buy,
                price,
                qty: alert.qty,
                order_id: alert.id,
                label: match (alert.pnl_aud, alert.return_pct) {
                    (Some(pnl), Some(return_pct)) => format!(
                        "AUTONOMOUS PAPER {} {} {:.2} @ ${:.2} · PnL ${:+.2} (11x margin {:+.2}%)",
                        if is_short { "SHORT" } else { "LONG" },
                        if is_buy { "COVER/BUY" } else { "SELL/ENTRY" },
                        alert.qty,
                        price,
                        pnl,
                        return_pct
                    ),
                    _ => format!(
                        "AUTONOMOUS PAPER {} {} {:.2} @ ${:.2}",
                        if is_short { "SHORT" } else { "LONG" },
                        if is_buy { "COVER/BUY" } else { "SELL/ENTRY" },
                        alert.qty,
                        price
                    ),
                },
                pnl_usd: alert.pnl_aud,
                pnl_pct: alert.return_pct,
            });
        }
    }

    /// Paints Buy (B) and Sell (S) markers on candlestick chart for real and paper filled orders.
    fn paint_order_fill_markers(&self, ui: &Ui, rect: Rect, v: &Viewport, s: &PriceScale, hover: Option<Pos2>) {
        if self.order_fill_markers.is_empty() || self.bars.is_empty() {
            return;
        }
        let p = ui.painter_at(rect);
        let len = self.bars.len();
        let (lo, hi) = v.visible_range(len);
        let full_r = (v.bar_px as f32 * 0.45).clamp(5.0, 9.0);
        let mut best: Option<(f32, usize, Pos2)> = None;
        let mut stack: std::collections::HashMap<(usize, bool), u32> = std::collections::HashMap::new();
        let mut last_label_x = None;

        for (mi, m) in self.order_fill_markers.iter().enumerate() {
            let effective_ts = self.match_bar_ts(m.ts);
            let idx = self.index_of_ts(effective_ts).floor().clamp(0.0, (len - 1) as f64);
            if idx < lo as f64 || idx >= hi as f64 {
                continue;
            }
            let i = idx as usize;
            let bar = self.bars[i];
            let x = rect.left() + v.x_center(i) as f32;
            let n = stack.entry((i, m.is_buy)).or_insert(0);
            let off = 6.0 + full_r + (*n as f32) * (full_r * 2.2 + 2.0);
            *n += 1;

            let (y, col, letter) = if m.is_buy {
                (rect.top() + s.y_of(bar.low) as f32 + off, theme::up(), "B")
            } else {
                (rect.top() + s.y_of(bar.high) as f32 - off, theme::down(), "S")
            };

            let c = Pos2::new(x, y);
            p.circle_filled(c, full_r, col);
            p.circle_stroke(c, full_r, Stroke::new(1.5, Color32::WHITE));
            p.text(c, Align2::CENTER_CENTER, letter, mono(full_r * 1.3), Color32::WHITE);

            if let (Some(pnl), Some(return_pct)) = (m.pnl_usd, m.pnl_pct)
                && marker_label_allowed(v.bar_px, x, last_label_x, true)
            {
                last_label_x = Some(x);
                let pnl_col = if m.label.contains("SHORT") {
                    theme::amber()
                } else if pnl >= 0.0 {
                    theme::up()
                } else {
                    theme::down()
                };
                let side = if m.label.contains("SHORT") { "SHORT" } else { "LONG" };
                let action = if m.is_buy { "COVER" } else { "ENTRY/SELL" };
                let label = format!("{side} {action} · PnL ${pnl:+.2} (11x margin {return_pct:+.2}%)");
                let galley = p.layout_no_wrap(label.clone(), mono(10.0), pnl_col);
                let y_offset = if m.is_buy { -8.0 } else { 8.0 };
                let right_pos = c + vec2(full_r + 5.0, y_offset);
                let fits_right = right_pos.x + galley.size().x <= rect.right() - 4.0;
                let (label_pos, align) = if fits_right {
                    (right_pos, Align2::LEFT_CENTER)
                } else {
                    (c + vec2(-full_r - 5.0, y_offset), Align2::RIGHT_CENTER)
                };
                p.text(label_pos, align, label, mono(10.0), pnl_col);
            }

            // Subtle execution price line on the candlestick bar
            if m.price > 0.0 {
                let py = rect.top() + s.y_of(m.price) as f32;
                if py >= rect.top() && py <= rect.bottom() {
                    p.hline((x - 4.0)..=(x + 4.0), py, Stroke::new(1.2, col));
                }
            }

            if let Some(h) = hover {
                let d = h.distance(c);
                if d <= full_r + 4.0 && best.is_none_or(|b| d < b.0) {
                    best = Some((d, mi, c));
                }
            }
        }

        if let Some((_, mi, c)) = best {
            let m = &self.order_fill_markers[mi];
            order_fill_hover_card(ui, c, m);
        }
    }
}

/// Keep marker geometry and hover targets complete, but avoid laying out and
/// painting a badge for every event when the viewport is compressed. Exits
/// remain readable; entry labels are sampled by screen distance.
fn marker_label_allowed(bar_px: f64, x: f32, last_label_x: Option<f32>, priority: bool) -> bool {
    priority || (bar_px >= 4.0 && last_label_x.is_none_or(|last| x - last >= 56.0))
}

fn order_fill_hover_card(ui: &Ui, at: Pos2, m: &OrderFillMarker) {
    let action_str = if m.label.contains("SHORT") {
        if m.is_buy { "SHORT COVER: BUY" } else { "SHORT ENTRY: SELL" }
    } else if m.is_buy {
        "LONG ENTRY: BUY"
    } else {
        "LONG EXIT: SELL"
    };
    let action_col = if m.label.contains("SHORT") {
        theme::amber()
    } else if m.is_buy {
        theme::up()
    } else {
        theme::down()
    };
    let dt = tr_strategy::utc_to_us_eastern(m.ts)
        .map(|d| d.format("%Y-%m-%d %H:%M ET").to_string())
        .or_else(|| chrono::DateTime::from_timestamp(m.ts, 0).map(|d| d.format("%Y-%m-%d %H:%M:%S UTC").to_string()))
        .unwrap_or_else(|| format!("{}", m.ts));
    let total = m.price * m.qty;

    let lines = [
        (action_str.to_string(), action_col),
        (m.label.clone(), theme::muted()),
        (format!("Price: ${:.2}", m.price), theme::text()),
        (format!("Qty:   {:.2} shs (${:.2})", m.qty, total), theme::text()),
        (format!("Time:  {dt}"), theme::muted()),
        (format!("ID:    #{}", m.order_id), theme::muted()),
    ];
    let w = lines.iter().map(|(l, _)| l.len()).max().unwrap_or(10) as f32 * 7.2 + 16.0;
    let h = lines.len() as f32 * 15.0 + 10.0;
    let screen = ui.ctx().content_rect();
    let mut min = at + vec2(12.0, 12.0);
    if min.x + w > screen.right() {
        min.x = at.x - w - 12.0;
    }
    if min.y + h > screen.bottom() {
        min.y = at.y - h - 12.0;
    }
    let card = Rect::from_min_size(min, vec2(w, h));
    let layer = egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("order-fill-card"));
    let p = ui.ctx().layer_painter(layer);
    p.rect_filled(card, 3.0, Color32::from_rgb(20, 22, 26));
    p.rect_stroke(card, 3.0, Stroke::new(1.0, action_col), egui::StrokeKind::Inside);
    for (k, (l, c)) in lines.iter().enumerate() {
        p.text(card.left_top() + vec2(8.0, 5.0 + k as f32 * 15.0), Align2::LEFT_TOP, l, mono(11.5), *c);
    }
}

fn opaque(o: &Overlay) -> Color32 {
    let [r, g, b, _] = o.color.map(|c| (c.clamp(0.0, 1.0) * 255.0) as u8);
    Color32::from_rgb(r, g, b)
}

fn dashed_h(p: &egui::Painter, x: egui::Rangef, y: f32, s: Stroke) {
    let mut a = x.min;
    while a < x.max {
        p.hline(a..=(a + 4.0).min(x.max), y, s);
        a += 7.0;
    }
}

fn dashed_v(p: &egui::Painter, x: f32, y: egui::Rangef, s: Stroke) {
    let mut a = y.min;
    while a < y.max {
        p.vline(x, a..=(a + 4.0).min(y.max), s);
        a += 7.0;
    }
}

fn strat_hover_card(ui: &Ui, at: Pos2, m: &tr_strategy::StrategyMarker) {
    let dt = tr_strategy::utc_to_us_eastern(m.ts)
        .map(|d| d.format("%Y-%m-%d %H:%M ET").to_string())
        .or_else(|| chrono::DateTime::from_timestamp(m.ts, 0).map(|d| d.format("%Y-%m-%d").to_string()))
        .unwrap_or_else(|| m.ts.to_string());
    let is_exit = m.pnl_pct.is_some();
    let (title, title_col) = match (is_exit, m.is_buy) {
        (false, true) => ("LONG ENTRY (PROMOTED)", theme::up()),
        (true, false) => ("LONG EXIT (PROMOTED)", theme::cyan()),
        (false, false) => ("SHORT ENTRY (PROMOTED)", theme::down()),
        (true, true) => ("SHORT EXIT / COVER (PROMOTED)", theme::amber()),
    };
    let mut lines = vec![
        (title.to_string(), title_col),
        (m.label.clone(), theme::text()),
        (format!("Price: ${:.2}", m.price), theme::text()),
        (format!("Time:  {}", dt), theme::muted()),
    ];
    if let Some(pnl) = m.pnl_pct {
        let pnl_col = if pnl >= 0.0 { theme::up() } else { theme::down() };
        lines.push((format!("Return: {:+.2}%", pnl), pnl_col));
    }
    let w = lines.iter().map(|(l, _)| l.len()).max().unwrap_or(10) as f32 * 7.2 + 14.0;
    let h = lines.len() as f32 * 14.0 + 8.0;
    let screen = ui.ctx().content_rect();
    let mut min = at + vec2(12.0, 12.0);
    if min.x + w > screen.right() {
        min.x = at.x - w - 12.0;
    }
    if min.y + h > screen.bottom() {
        min.y = at.y - h - 12.0;
    }
    let card = Rect::from_min_size(min, vec2(w, h));
    let layer = egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("strat-card"));
    let p = ui.ctx().layer_painter(layer);
    p.rect_filled(card, 0.0, Color32::from_rgb(16, 16, 16));
    p.rect_stroke(card, 0.0, Stroke::new(1.0, amber_dim()), StrokeKind::Inside);
    for (k, (l, c)) in lines.iter().enumerate() {
        p.text(card.left_top() + vec2(7.0, 4.0 + k as f32 * 14.0), Align2::LEFT_TOP, l, mono(11.5), *c);
    }
}

/// Whether the chart has reached the start of its history after a response. A full load decides
/// it, since it may come from another source than the bars before it. A page decides it too. Live
/// updates and refreshes keep what the chart knew.
fn end_of_history(was: bool, exhausted: bool, prepended: usize, full: bool) -> bool {
    if full { exhausted } else { exhausted || was && prepended == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bars from the disk cache whose refresh failed say so, so a perp whose server is down
    /// never passes for live. A failed page of older bars leaves the shown ones as they are.
    #[test]
    fn cached_bars_that_could_not_refresh_say_why() {
        let down = "the Terminal server is not reachable";
        let mut c = ChartState::new(1, "xyz:AAPL", Timeframe::M1);
        c.on_history_error(c.generation, down.into());
        assert_eq!(c.status_text(), format!("ERR {down}"), "with nothing to show, the error is the message");
        c.error = None;
        c.bars = Arc::new((0..3).map(|i| Bar::new(i * 900, 1.0, 1.0, 1.0, 1.0, 1.0)).collect());
        c.on_history_error(c.generation, down.into());
        assert_eq!(c.status_text(), format!("3 cached bars · {down}"));
        c.on_history_error(c.generation + 1, "another load".into());
        assert_eq!(c.status_text(), format!("3 cached bars · {down}"), "other generations are ignored");
        let mut p = ChartState::new(2, "xyz:AAPL", Timeframe::M1);
        p.bars = c.bars.clone();
        p.paging = true;
        p.on_history_error(p.generation, down.into());
        assert_eq!(p.status_text(), "3 bars", "a failed page doesn't make the shown bars stale");
    }

    #[test]
    fn a_full_load_from_a_new_source_can_page_again() {
        assert!(!end_of_history(true, false, 0, true), "a reload from a source with more history");
        assert!(end_of_history(false, true, 0, true));
        assert!(end_of_history(true, false, 0, false), "a live update keeps the end");
        assert!(!end_of_history(true, false, 5, false), "a page that added bars");
        assert!(end_of_history(false, true, 0, false), "an empty page");
    }

    #[test]
    fn glide_pans_linearly_and_zooms_evenly() {
        let from = Viewport { right: 100.0, bar_px: 2.0, width_px: 800.0 };
        let to = Viewport { right: 200.0, bar_px: 8.0, width_px: 800.0 };
        let g = Glide { from, to, start: None };
        assert_eq!(g.at(0.0), from);
        let end = g.at(1.0);
        assert_eq!(end.right, to.right);
        assert!((end.bar_px - to.bar_px).abs() < 1e-9);
        let mid = g.at(0.5);
        assert_eq!(mid.right, 150.0);
        assert!((mid.bar_px - 4.0).abs() < 1e-9, "geometric midpoint");
    }

    #[test]
    fn view_changes_glide_from_what_is_shown() {
        let mut c = ChartState::new(1, "AAPL", Timeframe::M1);
        c.bars = Arc::new(tr_core::sample::generate("AAPL", Timeframe::M1, 500, 1_790_000_000));
        let shown = Viewport::fit_last(500, 100, 800.0);
        c.viewport = Some(shown);
        c.pan_bars(-20.0);
        assert_eq!(c.viewport, Some(shown), "stays where it is shown until the glide runs");
        assert_eq!(c.glide.map(|g| g.to.right), Some(shown.right - 20.0));
        // A second press adds to the destination and keeps gliding from the shown view.
        c.pan_bars(-20.0);
        let g = c.glide.expect("gliding");
        assert_eq!((g.from, g.to.right), (shown, shown.right - 40.0));
        c.reset_view();
        assert_eq!(c.glide.map(|g| g.to), Some(Viewport::fit_last(500, DEFAULT_VISIBLE, 800.0)));
    }

    #[test]
    fn standard_chart_separates_strategy_markers_and_syncs_order_fills() {
        let mut c = ChartState::new(1, "AAPL", Timeframe::M1);
        assert!(!c.show_strategy_markers, "standard chart starts with strategy markers off");
        assert!(c.order_fill_markers.is_empty());
        c.set_execution_chart_mode(ExecutionChartMode::Live);

        let mut pf = tr_broker::Portfolio::default();
        pf.activities.push(tr_broker::Activity {
            account_id: "ACC1".into(),
            id: "ACT1".into(),
            kind: "BUY".into(),
            symbol: Some("AAPL".into()),
            description: "Bought AAPL".into(),
            units: Some(10.0),
            price: Some(150.0),
            amount: Some(1500.0),
            fee: None,
            currency: "USD".into(),
            trade_date: Some(chrono::Utc::now()),
            settlement_date: None,
            market: None,
        });

        c.sync_order_fills(Some(&pf));
        assert_eq!(c.order_fill_markers.len(), 1);
        assert!(c.order_fill_markers[0].is_buy);
        assert_eq!(c.order_fill_markers[0].qty, 10.0);
        assert_eq!(c.order_fill_markers[0].price, 150.0);
        assert_eq!(c.open_position_qty, 0.0, "no open position initially");

        // When a position exists, open_position_qty tracks it
        pf.positions.push(tr_broker::Position {
            account_id: "ACC1".into(),
            symbol: "AAPL".into(),
            description: "Apple".into(),
            kind: tr_broker::InstrumentKind::Stock,
            units: 25.0,
            price: Some(155.0),
            cost_basis: Some(150.0),
            multiplier: 1.0,
            currency: "USD".into(),
            cash_equivalent: false,
            underlying: None,
            market: None,
        });
        c.sync_order_fills(Some(&pf));
        assert_eq!(c.open_position_qty, 25.0, "tracks open position quantity");

        // Test timezone offset matching (e.g. UTC vs US Eastern time)
        c.tf = Timeframe::H1;
        c.bars = Arc::new(vec![
            Bar::new(1795771860, 220.0, 225.0, 219.0, 224.0, 100.0), // 09:31 EST (naive)
            Bar::new(1795784400, 224.0, 228.0, 223.0, 226.0, 100.0), // 13:00 EST (naive)
        ]);
        let utc_fill_ts = 1795789806; // 14:30 UTC
        let matched = c.match_bar_ts(utc_fill_ts);
        assert_eq!(matched, utc_fill_ts - 18_000, "14:30 UTC correctly shifts -5h to 09:30 EST within bar range");
    }

    #[test]
    fn marker_labels_adapt_to_view_density_without_hiding_priority_events() {
        assert!(marker_label_allowed(8.0, 100.0, None, false));
        assert!(!marker_label_allowed(2.0, 110.0, Some(100.0), false));
        assert!(marker_label_allowed(2.0, 110.0, Some(100.0), true));
        assert!(marker_label_allowed(8.0, 160.0, Some(100.0), false));
    }

    #[test]
    fn interval_to_timeframe_maps_supported_aggregates() {
        assert_eq!(interval_to_timeframe(1), Timeframe::M7);
        assert_eq!(interval_to_timeframe(4), Timeframe::M7);
        assert_eq!(interval_to_timeframe(6), Timeframe::M7);
        assert_eq!(interval_to_timeframe(8), Timeframe::M7);
        assert_eq!(interval_to_timeframe(9), Timeframe::M7);
        assert_eq!(interval_to_timeframe(10), Timeframe::M7);
        assert_eq!(interval_to_timeframe(60), Timeframe::M7);
    }
}
