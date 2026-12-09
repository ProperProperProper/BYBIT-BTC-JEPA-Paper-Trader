//! Dedicated Backtest Chart view for visualising winning quant strategy parameters and backtest trades.
//! Isolated completely from the standard watchlist charts.

use egui::{Rect, RichText, Stroke, Ui, UiBuilder, pos2, vec2};
use tr_core::Timeframe;
use tr_strategy::BacktestResult;

use crate::action::Action;
use crate::chart_view::ChartState;
use crate::dock::PaneId;
use crate::theme::{amber, down, dp, mono, muted, text, ui_font, up};
use crate::worker::Worker;

const BACKTEST_INTERVAL: usize = 4;

pub struct BacktestPaneState {
    pub symbol: String,
    pub interval: usize,
    pub tf: Timeframe,
    #[allow(dead_code)]
    pub result: Option<BacktestResult>,
    pub chart: ChartState,
    pub status: String,
    promoted_signature: Option<(usize, usize, u64, u64)>,
}

impl BacktestPaneState {
    pub fn new(id: PaneId, symbol: &str, _tf: Timeframe) -> Self {
        let sec = tr_data::security(symbol);
        let key = sec.key();
        let (stats_iv, return_pct, _wr, _pf, _trades, _cum_pnl) = tr_strategy::symbol_promoted_stats(&sec.ticker);
        let tf = tr_strategy::strategy_timeframe(BACKTEST_INTERVAL);
        let mut chart = ChartState::new(id, &key, tf);
        chart.is_backtest_chart = true;
        chart.show_strategy_markers = true;

        let interval = BACKTEST_INTERVAL;
        let intv_str = tr_strategy::format_interval_label(interval);
        let promoted_signature = Some((stats_iv, _trades, return_pct.to_bits(), _cum_pnl.to_bits()));
        Self {
            symbol: key,
            interval,
            tf,
            result: None,
            chart,
            status: format!("Backtest loaded for {} (★ {} | {:+.1}%)", sec.ticker, intv_str, return_pct),
            promoted_signature,
        }
    }

    pub fn show(&mut self, ui: &mut Ui, rect: Rect, focused: bool, w: &Worker) -> Vec<Action> {
        let mut actions = Vec::new();
        // Refresh markers when hourly research publishes a new result, even if the
        // winning interval remains unchanged. Otherwise paper executions advance while
        // the backtest pane silently shows the previous research snapshot.
        let (stats_iv, return_pct, _wr, _pf, trades, cum_pnl) = tr_strategy::symbol_promoted_stats(&self.symbol);
        let signature = (stats_iv, trades, return_pct.to_bits(), cum_pnl.to_bits());
        if self.promoted_signature != Some(signature) {
            self.promoted_signature = Some(signature);
            self.chart.invalidate_backtest_markers();
        }
        // Research is hard-fixed to the paper trader's 4m aggregate.
        if self.interval != BACKTEST_INTERVAL {
            self.interval = BACKTEST_INTERVAL;
            self.tf = tr_strategy::strategy_timeframe(BACKTEST_INTERVAL);
            self.chart.set_timeframe(self.tf, w);
        }
        let header_h = dp(48.0);
        let header_rect = Rect::from_min_size(rect.min, vec2(rect.width(), header_h));
        let chart_rect = Rect::from_min_size(
            pos2(rect.left(), rect.top() + header_h),
            vec2(rect.width(), (rect.height() - header_h).max(50.0)),
        );

        // Research Header Banner
        let p = ui.painter_at(header_rect);
        // Keep the banner on the normal application panel background; a
        // hard-coded near-black strip made the research warning visually
        // overpower the chart and become difficult to read.
        p.line_segment(
            [pos2(header_rect.left(), header_rect.bottom()), pos2(header_rect.right(), header_rect.bottom())],
            Stroke::new(1.0, amber()),
        );

        let mut header_ui = ui.new_child(UiBuilder::new().max_rect(header_rect).id_salt("backtest-header"));
        header_ui.vertical(|ui| {
            ui.set_min_height(dp(24.0));
            ui.horizontal_centered(|ui| {
            ui.add_space(dp(8.0));
            ui.label(RichText::new("🔬 BACKTEST RUNNER").font(mono(11.0)).strong().color(amber()));
            ui.label(RichText::new("·").color(muted()));
            let sec = tr_data::security(&self.symbol);
            ui.label(RichText::new(&sec.ticker).font(mono(11.5)).strong().color(text()));
            // The promoted object is one unified pair. The paper config's
            // legacy single-direction field must not make this chart claim
            // that only LONG or only SHORT is active.
            let direction = "UNIFIED LONG/SHORT";
            ui.label(RichText::new(direction).font(mono(11.0)).strong().color(amber()));
            let intv_str = tr_strategy::format_interval_label(self.interval);
            ui.label(RichText::new(format!("★ {}", intv_str)).font(mono(11.0)).color(up()));
            ui.label(RichText::new("·").color(muted()));
            let (_intv, return_pct, _wr, _pf, _trades, cum_pnl) = tr_strategy::symbol_promoted_stats(&sec.ticker);
            let pnl_signed = if cum_pnl >= 0.0 { format!("+${cum_pnl:.2}") } else { format!("-${:.2}", cum_pnl.abs()) };
            let pnl_col = if cum_pnl >= 0.0 { up() } else { down() };
            ui.label(
                RichText::new(format!("Cum PnL: {pnl_signed} ({return_pct:+.1}%)"))
                    .font(mono(11.0))
                    .strong()
                    .color(pnl_col),
            );
            ui.label(RichText::new("·").color(muted()));
            ui.label(
                RichText::new("Simulated PnL · NOT UNIFIED PIVOT RESULTS · entry campaigns, partial exit fills")
                    .font(mono(10.0))
                    .color(down()),
            )
            .on_hover_text(&self.status);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(dp(6.0));
                if ui
                    .button(RichText::new("📊 Lab").font(ui_font(10.5)))
                    .on_hover_text("Open DRBT-Grid (Dynamic Range-Break Trend) Strategy Lab")
                    .clicked()
                {
                    actions.push(Action::Command("STRAT".into()));
                }
                if ui
                    .button(RichText::new("📈 Watchlist Chart").font(ui_font(10.5)).color(up()))
                    .on_hover_text("Open clean standard Watchlist chart")
                    .clicked()
                {
                    actions.push(Action::OpenChart(self.symbol.clone()));
                }
            });
            });
            ui.horizontal(|ui| {
                ui.add_space(dp(8.0));
                ui.label(
                    RichText::new("⚠ Standalone Long/Short results · NOT unified pivot results · not a paired replay")
                        .font(mono(9.0))
                        .color(amber()),
                )
                .on_hover_text("Long and Short results are optimized independently for research display; their pivots and configurations are not mapped between directions.");
            });
        });

        // Dedicated backtest chart
        self.chart.show(ui, chart_rect, focused, w);

        actions
    }
}
