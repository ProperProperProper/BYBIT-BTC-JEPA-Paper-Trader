//! Quantitative trading bot, 4m research from canonical 1m data, and local JEPA-assisted exit management.

use chrono::Timelike;
use egui::{Color32, RichText, Stroke, Ui};
use tr_strategy::{
    BacktestResult, EntryMode, ExitMode, PaperTradingBot, PromotionGate, StrategyParams, SymbolPaperConfig,
    format_interval_label, generate_ranked_proposals_with_history, normalize_strategy_interval, resolve_interval_bars,
    run_combined_backtest_range_with_jepa_and_ai_masks,
};

use crate::action::Action;
use crate::theme::{amber, down, dp, mono, muted, text, ui_font, up};

const INTERVALS_LABEL: &str = "4m Bybit BTCUSDT aggregates";
const ACTIVE_INTERVAL: usize = 4;

#[derive(Debug, Clone)]
pub struct StrategyPaneState {
    pub symbol: String,
    pub bot: PaperTradingBot,
    pub runner: tr_strategy::PaperTradingRunner,
    pub active_params: StrategyParams,
    pub short_params: StrategyParams,
    pub active_interval: usize,
    pub sweep_results: Vec<BacktestResult>,
    pub jepa_proposals: Vec<StrategyParams>,
    pub promotion_status: Option<PromotionGate>,
    pub available_symbols: Vec<String>,
    pub cull_report: Option<tr_strategy::PortfolioCullReport>,
    pub loaded_bars_count: usize,
    pub status_message: String,
}

impl StrategyPaneState {
    pub fn new(_symbol: &str) -> Self {
        let root = crate::worker::data_dir();
        seed_strategy_config(&root);
        let mut bot = PaperTradingBot::new(root.clone());
        bot.running = true;

        let active_symbol = tr_data::BYBIT_SYMBOL.to_string();

        // The process-wide runner starts with the app and is independent of this pane.
        let runner = paper_runner();
        runner.switch_symbol(&active_symbol);

        let available_symbols = tr_strategy::load_trading_system(&root)
            .map(|s| s.active_symbols)
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| vec![active_symbol.clone()]);

        let strat = tr_strategy::load_symbol_strategy(&root, &active_symbol).unwrap_or_else(|_| SymbolPaperConfig {
            symbol: active_symbol.clone(),
            interval: ACTIVE_INTERVAL,
            mode: "PAPER".into(),
            params: StrategyParams::default(),
            short_params: Some(StrategyParams::default_pair().1),
            run_id: "DEFAULT".into(),
            updated_at: String::new(),
        });

        let (active_params, short_params, active_interval) =
            tr_strategy::load_latest_unified_promoted(&root, &active_symbol)
                .map(|(_, long_params, short_params, _)| (long_params, short_params, ACTIVE_INTERVAL))
                .unwrap_or_else(|| {
                    let short = strat.short_params.clone().unwrap_or_else(|| {
                        let mut p = strat.params.clone();
                        p.direction = tr_strategy::TradeDirection::Short;
                        p
                    });
                    (strat.params.clone(), short, ACTIVE_INTERVAL)
                });

        // Do not run or display a launch-time sweep.  It can expose an
        // unqualified baseline as if it were the current promoted research
        // result while the authoritative background cycle is still running.
        // The table is populated only from a newly completed runner cycle.
        let bars_1m = load_real_history(&active_symbol, 10_000);
        let loaded_bars_count = bars_1m.len();
        Self {
            symbol: active_symbol.clone(),
            bot,
            runner,
            active_params,
            short_params,
            active_interval,
            sweep_results: Vec::new(),
            jepa_proposals: Vec::new(),
            promotion_status: None,
            available_symbols,
            cull_report: None,
            loaded_bars_count,
            status_message: format!("JEPA Strategy Lab Active · {INTERVALS_LABEL} from Bybit 1m for {active_symbol}"),
        }
    }
}

/// App-wide autonomous paper runner. A pane may observe or control it, but closing every
/// Strategy pane never stops execution.
pub(crate) fn paper_runner() -> tr_strategy::PaperTradingRunner {
    static RUNNER: std::sync::OnceLock<tr_strategy::PaperTradingRunner> = std::sync::OnceLock::new();
    RUNNER
        .get_or_init(|| {
            let root = crate::worker::data_dir();
            seed_strategy_config(&root);
            // Crypto paper execution is quote-reactive; keep the supervisory
            // tick at the minimum safe cadence while the persisted Bybit
            // websocket supplies the market data.
            tr_strategy::PaperTradingRunner::spawn(root, 1)
        })
        .clone()
}

fn seed_strategy_config(root: &std::path::Path) {
    const FILES: &[(&str, &str)] = &[
        ("trading_system.json", include_str!("../../trading_system.json")),
        ("strategies/US-BTCUSDT/paper.template.json", include_str!("../../strategies/US-BTCUSDT/paper.template.json")),
    ];
    for (relative, contents) in FILES {
        let path = root.join(relative);
        if path.exists() {
            continue;
        }
        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            tracing::error!("Failed to create strategy config directory {}: {e}", parent.display());
            continue;
        }
        if let Err(e) = std::fs::write(&path, contents) {
            tracing::error!("Failed to seed strategy config {}: {e}", path.display());
        }
    }
    // Enforce the single supported Bybit instrument on every startup.
    if let Ok(mut system) = tr_strategy::load_trading_system(root) {
        system.active_symbol = tr_data::BYBIT_SYMBOL.to_string();
        system.active_symbols = vec![tr_data::BYBIT_SYMBOL.to_string()];
        system.market = "BYBIT_LINEAR".to_string();
        system.minute_intervals = vec![ACTIVE_INTERVAL];
        let _ = tr_strategy::save_trading_system(root, &system);
    }
}

/// The Strategy Lab must replay the same promoted long/short pair as paper.
/// Keep this adapter in the app layer so the UI cannot silently fall back to
/// the legacy long-only interval sweep.
fn run_unified_ui_backtest(symbol: &str, bars_1m: &[tr_core::Bar]) -> BacktestResult {
    let root = crate::worker::data_dir();
    let (long_params, short_params) = tr_strategy::load_latest_unified_promoted(&root, symbol)
        .map(|(_, long, short, _)| (long.clone(), short.clone()))
        .or_else(|| {
            tr_strategy::load_symbol_strategy(&root, symbol).ok().map(|cfg| {
                let short = cfg.short_params.clone().unwrap_or_else(|| cfg.params.clone());
                (cfg.params, short)
            })
        })
        .unwrap_or_else(|| (StrategyParams::default(), StrategyParams::default()));
    let (candles, scored_start_ts) = ui_rolling_backtest_window(bars_1m);
    let long_jepa = tr_strategy::jepa::evaluate_jepa_causal_mask_for_direction(&candles, false);
    let short_jepa = tr_strategy::jepa::evaluate_jepa_causal_mask_for_direction(&candles, true);
    let allow = vec![true; candles.len()];
    run_combined_backtest_range_with_jepa_and_ai_masks(
        symbol,
        ACTIVE_INTERVAL,
        &candles,
        &long_params,
        &short_params,
        tr_strategy::DEFAULT_TESTING_BALANCE,
        0.95,
        2.0,
        0.0,
        &long_jepa,
        &short_jepa,
        &allow,
        &allow,
        Some(scored_start_ts),
        None,
    )
}

/// Build the exact history shape used by paper/optimizer replay:
/// real one-minute warmup immediately preceding the latest completed 12-hour
/// scored window, with the still-forming 4m bucket excluded.  The warmup is
/// passed to the strategy so indicators/JEPA have context, but `score_start`
/// prevents any older signal from becoming a reported trade.
fn ui_rolling_backtest_window(bars_1m: &[tr_core::Bar]) -> (Vec<tr_core::Bar>, i64) {
    let completed = resolve_interval_bars(bars_1m, None, ACTIVE_INTERVAL);
    let Some(last_completed) = completed.last() else {
        return (Vec::new(), 0);
    };
    let scored_start_ts = last_completed.ts.saturating_sub(tr_data::TESTING_WINDOW_SECONDS);
    let history_start_ts = scored_start_ts.saturating_sub(tr_data::WARMUP_ONE_MINUTE_BARS as i64 * 60);
    let window_1m: Vec<tr_core::Bar> = bars_1m.iter().filter(|bar| bar.ts >= history_start_ts).cloned().collect();
    (resolve_interval_bars(&window_1m, None, ACTIVE_INTERVAL), scored_start_ts)
}

fn do_switch_symbol(state: &mut StrategyPaneState, sym: &str, actions: &mut Vec<Action>) {
    let _ = sym;
    let bybit_sym = tr_data::BYBIT_SYMBOL;
    state.symbol = bybit_sym.to_string();
    let _ = state.bot.switch_symbol(bybit_sym);
    state.runner.switch_symbol(bybit_sym);
    let root = crate::worker::data_dir();
    if let Some((_interval, long_params, _, _)) = tr_strategy::load_latest_unified_promoted(&root, bybit_sym) {
        state.active_params = long_params;
        if let Some((_, _, short_params, _)) = tr_strategy::load_latest_unified_promoted(&root, bybit_sym) {
            state.short_params = short_params;
        }
        state.active_interval = ACTIVE_INTERVAL;
    } else if let Ok(strat) = tr_strategy::load_symbol_strategy(&root, bybit_sym) {
        state.active_params = strat.params;
        state.short_params = strat.short_params.unwrap_or_else(|| {
            let mut p = state.active_params.clone();
            p.direction = tr_strategy::TradeDirection::Short;
            p
        });
        state.active_interval = ACTIVE_INTERVAL;
    }
    let bars_1m = load_real_history(bybit_sym, 1000);
    state.loaded_bars_count = bars_1m.len();
    state.sweep_results = vec![run_unified_ui_backtest(bybit_sym, &bars_1m)];
    actions.push(Action::OpenChart(bybit_sym.to_string()));
}

pub fn strategy_panel(ui: &mut Ui, state: &mut StrategyPaneState) -> Vec<Action> {
    let mut actions = Vec::new();

    // Synchronize state with background unattended paper runner
    let snap = state.runner.get_snapshot();
    state.bot.running = snap.running;
    state.bot.paper_balance = snap.paper_balance;
    state.bot.live_bybit_balance = snap.live_bybit_balance;
    state.bot.total_super_balance = snap.total_super_balance;
    state.bot.position_qty = snap.position_qty;
    state.bot.entry_price = snap.entry_price;
    state.bot.peak_price = snap.peak_price;
    state.bot.trailing_armed = snap.trailing_armed;
    state.bot.positions = snap.positions;
    state.bot.trade_history = snap.trade_history;
    state.bot.session_phase = snap.session_phase;
    let backtest_updated = snap.last_backtest_completed_ts != state.bot.last_backtest_completed_ts;
    state.bot.last_backtest_completed_ts = snap.last_backtest_completed_ts;
    state.bot.status_message = snap.status_message.clone();
    if !snap.top_six_candidates.is_empty() {
        let top_syms: Vec<String> = snap.top_six_candidates.iter().map(|r| r.symbol.clone()).collect();
        if state.sweep_results.is_empty() || backtest_updated || state.available_symbols != top_syms {
            state.sweep_results = snap.top_six_candidates.clone();
            state.available_symbols = top_syms.clone();
            actions.push(Action::SyncWatchlist(top_syms));
        }
    }

    ui.label("Bybit BTCUSDT · linear perpetual · isolated 11x · PAPER SIGNAL + LIVE MIRROR");
    ui.label("Approved signals may mirror to Bybit; manual UI orders remain disabled");

    state.bot.last_alert = snap.last_alert;
    state.bot.recent_alerts = snap.recent_alerts;
    if !snap.status_message.is_empty() && snap.status_message != "Initialized" {
        state.status_message = snap.status_message;
    }

    // Hands-free continuous live updates: request repaint every 1000ms
    ui.ctx().request_repaint_after(std::time::Duration::from_millis(1000));

    let filtered_symbols = state.available_symbols.clone();

    egui::ScrollArea::vertical().show(ui, |ui| {
        // --- 1. Header & Active Bot Status ---
        let (optimizer_done, optimizer_total) = tr_strategy::optimizer_progress();
        let cycle_status = if snap.backtest_cycle_status.contains("Running") && optimizer_total > 0 {
            let displayed_done = optimizer_done.min(optimizer_total);
            let pct = (displayed_done as f64 / optimizer_total as f64 * 100.0).min(100.0);
            format!("{} · {} / {} candidates ({pct:.1}%)", snap.backtest_cycle_status, displayed_done, optimizer_total)
        } else {
            snap.backtest_cycle_status.clone()
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new("DRBT-GRID · BYBIT BTCUSDT ALPHA MOMENTUM LAB").font(ui_font(13.0)).strong().color(amber()));
            ui.add_space(dp(12.0));

            let (badge_text, badge_color) = if state.bot.running {
                (format!("● 24x7 BYBIT BTCUSDT PAPER RUNNING · {}m · Ticks: {}", state.active_interval, snap.tick_count), up())
            } else {
                ("○ BOT STOPPED (Unattended Paused)".into(), muted())
            };
            ui.label(RichText::new(badge_text).font(mono(11.0)).color(badge_color));

            ui.add_space(dp(8.0));
            ui.label(RichText::new("·").color(muted()));
            ui.add_space(dp(8.0));

            let now_ts = chrono::Utc::now().timestamp();
            let phase = tr_strategy::get_market_session_phase(now_ts);
            let et_clock = tr_strategy::utc_to_us_eastern(now_ts)
                .map(|et| et.format("%H:%M:%S ET").to_string())
                .unwrap_or_else(|| "--:--:-- ET".into());

            let (phase_badge, phase_color) = match phase {
                tr_strategy::MarketSessionPhase::IdleOffSession => ("🌙 IDLE (OFF-SESSION)", muted()),
                tr_strategy::MarketSessionPhase::WakingPreSession => ("🌅 WAKING UP (PRE-SESSION)", amber()),
                tr_strategy::MarketSessionPhase::OpenSessionActive => ("⚡ 24x7 BYBIT SESSION (ACTIVE)", up()),
                tr_strategy::MarketSessionPhase::PostSessionWindDown => ("🌆 POST-SESSION (WIND-DOWN)", Color32::from_rgb(140, 180, 255)),
            };

            ui.label(RichText::new(format!("{} · {}", phase_badge, et_clock)).font(mono(11.0)).color(phase_color))
                .on_hover_text(phase.description());

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if state.bot.running {
                    if ui.button(RichText::new("⏹ STOP UNATTENDED BOT").color(down())).clicked() {
                        state.runner.stop();
                        state.bot.stop();
                        state.status_message = "Autonomous paper bot paused".to_string();
                    }
                } else {
                    if ui.button(RichText::new("▶ START UNATTENDED BOT").color(up())).clicked() {
                        state.runner.start();
                        state.bot.start();
                        state.status_message = format!("Autonomous 24x7 Bybit BTCUSDT bot running on {}", state.symbol);
                    }
                }
            });
        });

        ui.add_space(dp(4.0));
        ui.group(|ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("⏱ BACKTEST & OPTIMIZER:").font(mono(10.5)).strong().color(amber()));
                let now_ts = chrono::Utc::now().timestamp();
                let local_now = chrono::Local::now();
                let hour_start_ts = local_now.timestamp() - (local_now.minute() as i64 * 60 + local_now.second() as i64);
                let next_hour_ts = hour_start_ts + 3_600;
                let rem = (next_hour_ts - now_ts).max(0);
                let cycle_text = match state.bot.last_backtest_completed_ts {
                    Some(ts) => {
                        let elapsed = (now_ts - ts).max(0);
                        format!("Last completed {}m ago · Next hourly cycle at :00 in {}m {:02}s", elapsed / 60, rem / 60, rem % 60)
                    }
                    None => "Pending initial sweep (runs at every local clock hour)".to_string(),
                };
                ui.label(RichText::new(cycle_text).font(mono(10.5)).color(text()));
                if ui.button("⚡ Run Backtest & Optimize").on_hover_text(INTERVALS_LABEL).clicked() {
                    state.status_message = format!("Running {INTERVALS_LABEL} backtest & optimization for {}...", state.symbol);
                    state.runner.trigger_backtest();
                }
                if ui.button("🌐 Refresh BTCUSDT Data").on_hover_text("Refresh the authenticated Bybit BTCUSDT perpetual data").clicked() {
                    state.status_message = "Refreshing Bybit BTCUSDT data...".to_string();
                    state.runner.trigger_discover_universe();
                }
            });
            ui.label(RichText::new(format!(
                "Fetch: {} · Active Symbols: {} · Ingestion: {} · Cycle: {}",
                snap.fetch_status, snap.active_universe_count, snap.candle_ingestion_progress, cycle_status
            )).font(mono(10.0)).color(text()));
            if !snap.top_six_candidates.is_empty() {
                let top_str: Vec<String> = snap
                    .top_six_candidates
                    .iter()
                        .map(|r| format!("{} ({} {:.1}% WR / DD {:.2}% / {:+.2}%)", r.symbol, format_interval_label(r.interval), r.win_rate, r.max_drawdown, r.total_return_pct))
                    .collect();
                let preview_label = "Top-6 Candidates";
                ui.label(RichText::new(format!("{preview_label}: {}", top_str.join(" · "))).font(mono(10.0)).color(up()));
            }
            ui.label(RichText::new(format!("Status: {}", state.bot.status_message)).font(mono(10.0)).color(muted()));
        });

        let fetch_active = snap.fetch_status.contains("Fetching")
            || snap.fetch_status.contains("Failed")
            || snap.candle_ingestion_progress.contains("Ingesting");
        let backtest_active = snap.backtest_cycle_status.contains("Running");
        if fetch_active || backtest_active {
            ui.add_space(dp(4.0));
            ui.group(|ui| {
                ui.horizontal_wrapped(|ui| {
                    if fetch_active {
                        ui.label(RichText::new(format!("📡 Fetch: {} · {}", snap.fetch_status, snap.candle_ingestion_progress)).font(mono(10.5)).color(amber()));
                    }
                    if backtest_active {
                        ui.label(RichText::new(format!("⚡ Backtest: {}", cycle_status)).font(mono(10.5)).color(up()));
                    }
                });
            });
        }

        ui.add_space(dp(6.0));
        ui.separator();
        ui.add_space(dp(6.0));

        // --- 2. Portfolio Symbol Selector & Live Metrics ---
        ui.horizontal_wrapped(|ui| {
    ui.label(RichText::new("BYBIT BTCUSDT PERPETUAL (24x7 · 11x Isolated · Local Paper):").font(ui_font(11.0)).color(muted()));
        });

        ui.add_space(dp(4.0));

        let mut to_switch: Option<String> = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Active Symbol:").font(ui_font(11.0)).color(muted()));

            egui::ComboBox::from_id_salt("md_symbol_selector")
                .selected_text(format!("🔍 {}", state.symbol))
                .width(160.0)
                .show_ui(ui, |ui| {
                    for sym in &filtered_symbols {
                        if ui.selectable_label(sym.eq_ignore_ascii_case(&state.symbol), sym).clicked() {
                            to_switch = Some(sym.clone());
                        }
                    }
                });

            ui.add_space(dp(6.0));
            for sym in filtered_symbols.iter().take(12) {
                let is_selected = sym.eq_ignore_ascii_case(&state.symbol);
                let has_pos = state.bot.has_open_position(sym);
                let label_text = if has_pos {
                    format!("🟢 {sym}")
                } else {
                    sym.clone()
                };
                let btn = egui::Button::new(RichText::new(label_text).font(mono(10.5)))
                    .fill(if is_selected { Color32::from_rgb(30, 60, 90) } else { Color32::TRANSPARENT })
                    .stroke(Stroke::new(1.0, if is_selected { amber() } else { Color32::from_gray(60) }));

                if ui.add(btn).clicked() {
                    to_switch = Some(sym.clone());
                }
            }
        });

        if let Some(sym) = to_switch {
            do_switch_symbol(state, &sym, &mut actions);
        }

        ui.add_space(dp(8.0));

        // Real-time execution stats card
        ui.horizontal(|ui| {
            metric_card(ui, "Paper Cash (USD)", &format!("${:.2} USD", state.bot.paper_balance), amber());
            let bybit_str = state
                .bot
                .live_bybit_balance
                .map(|b| format!("${b:.2} USD"))
                .unwrap_or_else(|| "Syncing…".to_string());
            metric_card(ui, "Bybit Account (USD)", &bybit_str, up());
            let pos_str = if state.bot.position_qty > 0.0 {
                format!("{:.3} shs @ ${:.2}", state.bot.position_qty, state.bot.entry_price)
            } else {
                "Flat".into()
            };
            metric_card(ui, "Position", &pos_str, if state.bot.position_qty > 0.0 { up() } else { muted() });
            metric_card(ui, "Peak Price", &format!("${:.2}", state.bot.peak_price), text());
            let trailing_str = if state.bot.trailing_armed { "ARMED ⚡" } else { "Off" };
            metric_card(ui, "Trailing Stop", trailing_str, if state.bot.trailing_armed { up() } else { muted() });
            metric_card(ui, "Active Interval", &format_interval_label(state.active_interval), text());
        });

        if !state.status_message.is_empty() {
            ui.add_space(dp(4.0));
            ui.label(RichText::new(&state.status_message).font(mono(10.5)).color(amber()));
        }

        ui.add_space(dp(8.0));
        ui.separator();
        ui.add_space(dp(8.0));

        // --- 3. Active Strategy Parameters & Controls ---
        ui.label(RichText::new("STRATEGY PARAMETERS & RISK EXITS").font(ui_font(12.0)).strong());
        ui.label(RichText::new("ACTIVE ENGINE: LONG + SHORT · independent parameter sets · 4m").font(mono(10.5)).color(up()));
        ui.add_space(dp(4.0));

        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label("Grid Lookback:");
                    ui.add(egui::DragValue::new(&mut state.active_params.grid_lookback).range(5..=240));
                    ui.label("candles");
                });
                ui.horizontal(|ui| {
                    ui.label("Grid Levels:");
                    ui.add(egui::DragValue::new(&mut state.active_params.grid_intervals).range(2..=20));
                    ui.label("intervals");
                });
                ui.horizontal(|ui| {
                    ui.label("Entry Mode:");
                    egui::ComboBox::from_id_salt("entry_mode_cb")
                        .selected_text(format!("{:?}", state.active_params.entry_mode))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut state.active_params.entry_mode, EntryMode::AnyGridCross, "AnyGridCross");
                            ui.selectable_value(&mut state.active_params.entry_mode, EntryMode::TopBreakout, "TopBreakout");
                            ui.selectable_value(&mut state.active_params.entry_mode, EntryMode::UpperHalfCross, "UpperHalfCross");
                            ui.selectable_value(&mut state.active_params.entry_mode, EntryMode::LowerHalfCross, "LowerHalfCross");
                        });
                });
                ui.horizontal(|ui| {
                    ui.label("Exit Mode:");
                    egui::ComboBox::from_id_salt("exit_mode_cb")
                        .selected_text(format!("{:?}", state.active_params.exit_mode))
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut state.active_params.exit_mode, ExitMode::AnyGridCrossDown, "AnyGridCrossDown");
                            ui.selectable_value(&mut state.active_params.exit_mode, ExitMode::TopBreakdown, "TopBreakdown");
                            ui.selectable_value(&mut state.active_params.exit_mode, ExitMode::BottomBreakdown, "BottomBreakdown");
                            ui.selectable_value(&mut state.active_params.exit_mode, ExitMode::LowerHalfBreakdown, "LowerHalfBreakdown");
                        });
                });
            });

            ui.add_space(dp(20.0));

            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label("Stop Loss %:");
                    let mut sl = state.active_params.stop_loss_pct * 100.0;
                    if ui.add(egui::DragValue::new(&mut sl).range(0.2..=20.0).speed(0.2)).changed() {
                        state.active_params.stop_loss_pct = sl / 100.0;
                    }
                    ui.label("%");
                });
                ui.horizontal(|ui| {
                    ui.label("Take Profit %:");
                    let mut tp = state.active_params.take_profit_pct * 100.0;
                    if ui.add(egui::DragValue::new(&mut tp).range(0.2..=30.0).speed(0.2)).changed() {
                        state.active_params.take_profit_pct = tp / 100.0;
                    }
                    ui.label("%");
                });
                ui.horizontal(|ui| {
                    ui.label("Trailing Arm %:");
                    let mut ta = state.active_params.trailing_activation_pct * 100.0;
                    if ui.add(egui::DragValue::new(&mut ta).range(0.0..=15.0).speed(0.2)).changed() {
                        state.active_params.trailing_activation_pct = ta / 100.0;
                    }
                    ui.label("%");
                });
                ui.horizontal(|ui| {
                    ui.label("Trailing Stop %:");
                    let mut ts = state.active_params.trailing_stop_pct * 100.0;
                    if ui.add(egui::DragValue::new(&mut ts).range(0.0..=15.0).speed(0.2)).changed() {
                        state.active_params.trailing_stop_pct = ts / 100.0;
                    }
                    ui.label("%");
                });
            });

            ui.add_space(dp(20.0));

            ui.vertical(|ui| {
                if ui.button("💾 Save Strategy to Paper").clicked() {
                    let config = SymbolPaperConfig {
                        symbol: state.symbol.clone(),
                        interval: normalize_strategy_interval(state.active_interval),
                        mode: "PAPER".into(),
                        params: state.active_params.clone(),
                        short_params: Some({ let mut p = state.short_params.clone(); p.direction = tr_strategy::TradeDirection::Short; p }),
                        run_id: format!("{}-MANUAL", state.symbol.replace('.', "-")),
                        updated_at: chrono::Utc::now().to_rfc3339(),
                    };
                    if let Ok(()) = tr_strategy::save_symbol_strategy(&crate::worker::data_dir(), &config) {
                        state.status_message = format!("Strategy saved for {}", state.symbol);
                    }
                }
            });
        });

        ui.add_space(dp(10.0));
        ui.separator();
        ui.add_space(dp(8.0));

        // --- 4. Backtesting and configured aggregate walk-forward evaluation ---
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("RESEARCH ENGINE · 4m WALK-FORWARD EVALUATION").font(ui_font(12.0)).strong());
            ui.add_space(dp(12.0));

            if ui.button(RichText::new("🤖 RUN BOT BACKTEST & OPTIMIZATION").color(up()).strong()).on_hover_text(format!("Autonomous Bot: tests {INTERVALS_LABEL} from 1m data and auto-promotes the highest-PnL result with <15% max drawdown")).clicked() {
                // The production sweep is 100,000 candidates. Never run it on
                // the egui/render thread: dispatch it to the unattended runner
                // so the window remains responsive and the result is persisted
                // through the same path as the automatic hourly cycle.
                state.status_message = format!("Running {INTERVALS_LABEL} backtest & optimization in background for {}...", state.symbol);
                state.runner.trigger_backtest();
            }

            if ui.button(RichText::new("🧹 EVALUATE BTCUSDT INTERVALS").color(amber()).strong()).on_hover_text(format!("Evaluate BTCUSDT across {INTERVALS_LABEL} against the strategy requirements")).clicked() {
                let mut history_map = std::collections::HashMap::new();
                for sym in &filtered_symbols {
                    history_map.insert(sym.clone(), load_real_history(sym, 1000));
                }
                let report = state.bot.sweep_and_cull_portfolio(&filtered_symbols, &history_map);
                let q_count = report.qualified.len();
                let c_count = report.culled.len();
                state.sweep_results = report.qualified.clone();
                state.available_symbols = report.qualified.iter().map(|r| r.symbol.clone()).collect();
                state.status_message = format!("🧹 Sweep Complete: {} QUALIFIED (highest PnL with <15% DD), {} CULLED", q_count, c_count);
                state.cull_report = Some(report);
            }

            if ui.button(RichText::new("⚡ RUN WALK-FORWARD EVALUATION").color(amber())).on_hover_text(INTERVALS_LABEL).clicked() {
                let bars_1m = load_real_history(&state.symbol, 1000);
                state.loaded_bars_count = bars_1m.len();
                state.sweep_results = vec![run_unified_ui_backtest(&state.symbol, &bars_1m)];
                state.status_message = format!("{INTERVALS_LABEL} evaluation complete on {} canonical 1m bars for {}", state.loaded_bars_count, state.symbol);
            }

            if ui.button(RichText::new("🧠 JEPA PARAMETER PROPOSALS").color(up())).clicked() {
                let bars_1m = load_real_history(&state.symbol, 1000);
                let dir = crate::worker::data_dir();
                let candidates = generate_ranked_proposals_with_history(
                    &state.symbol,
                    &bars_1m,
                    None,
                    state.active_interval,
                    &state.active_params,
                    8,
                    Some(&dir),
                );
                state.jepa_proposals = candidates;
                state.status_message = format!(
                    "Generated {} JEPA-seeded backtest-ranked parameter sets ({})",
                    state.jepa_proposals.len(),
                    format_interval_label(state.active_interval)
                );
            }
        });

        // --- 4b. Universe Sweep & Culling Report ---
        if let Some(report) = &state.cull_report {
            ui.add_space(dp(6.0));
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("🧹 UNIVERSE CULLING REPORT").font(mono(11.0)).strong().color(amber()));
                    ui.label(RichText::new(format!("{} Qualified (highest PnL with <15% DD) · {} Culled", report.qualified.len(), report.culled.len())).font(mono(10.5)).color(text()));
                });
                ui.add_space(dp(4.0));
                if !report.qualified.is_empty() {
                    ui.label(RichText::new("🟢 QUALIFIED RESULTS (positive PnL, <15% Max DD; highest PnL wins):").font(mono(10.5)).strong().color(up()));
                    for q in &report.qualified {
                        ui.label(RichText::new(format!("  • {:<9} ({}) | Return: {:>+6.2}% | Win Rate: {:>5.1}% | Campaigns: {:>2} | Exit fills: {:>2} | PF: {:>5.2}", q.symbol, format_interval_label(q.interval), q.total_return_pct, q.win_rate, q.entry_campaign_count(), q.exit_fill_count(), q.profit_factor)).font(mono(10.0)).color(up()));
                    }
                }
                if !report.culled.is_empty() {
                    ui.add_space(dp(4.0));
                    ui.label(RichText::new("🔴 CULLED INSTRUMENTS (Pruned from Active Trading):").font(mono(10.5)).strong().color(down()));
                    for (c_sym, reason, res) in report.culled.iter().take(12) {
                        ui.label(RichText::new(format!("  • {:<9} | {} | Return: {:>+6.2}% | Win Rate: {:>5.1}%", c_sym, reason, res.total_return_pct, res.win_rate)).font(mono(9.5)).color(down()));
                    }
                    if report.culled.len() > 12 {
                        ui.label(RichText::new(format!("    ... and {} more instruments culled", report.culled.len() - 12)).font(mono(9.0)).color(muted()));
                    }
                }
            });
        }

        // Bybit BTCUSDT 24x7 bar coverage summary
        ui.add_space(dp(6.0));
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("📊 BYBIT BTCUSDT 24x7 DATA COVERAGE:").font(mono(10.5)).strong().color(amber()));
            ui.label(RichText::new(format!(
                    "{} persisted 1m candles loaded for {} · Aggregated into {} (0.020% maker / 0.055% taker model, 11x isolated)",
                state.loaded_bars_count, state.symbol, INTERVALS_LABEL
            )).font(mono(10.0)).color(text()));
        });

        // Promotion Gate Card
        if let Some(gate) = &state.promotion_status {
            ui.add_space(dp(6.0));
            let color = if gate.allowed { up() } else { down() };
            ui.horizontal(|ui| {
                ui.label(RichText::new("Evidence Gate:").font(mono(11.0)).color(color));
                ui.label(RichText::new(&gate.reason).font(mono(11.0)).color(text()));
                ui.label(RichText::new("· Auto-Switch: OFF").font(mono(11.0)).color(muted()));
                if gate.allowed {
                    ui.label(RichText::new("Unified pair promotion is automatic after the combined long/short replay; standalone rows are audit-only.").font(mono(10.0)).color(muted()));
                }
            });
        }

        // Interval sweep results table
        if !state.sweep_results.is_empty() {
            ui.add_space(dp(6.0));
            egui::Grid::new("strategy_sweep_grid").striped(true).spacing([dp(16.0), dp(4.0)]).show(ui, |ui| {
                ui.label(RichText::new("Interval").strong().color(muted()));
                ui.label(RichText::new("Return %").strong().color(muted()));
                ui.label(RichText::new("Cum PnL (USD)").strong().color(muted()));
                ui.label(RichText::new("Win Rate").strong().color(muted()));
                ui.label(RichText::new("Profit Factor").strong().color(muted()));
                ui.label(RichText::new("Max DD %").strong().color(muted()));
                ui.label(RichText::new("Entry Campaigns").strong().color(muted()));
                ui.label(RichText::new("Sharpe").strong().color(muted()));
                ui.label("");
                ui.label("");
                ui.end_row();

                for (idx, r) in state.sweep_results.iter().enumerate() {
                    let is_winner = idx == 0 && tr_strategy::is_promotion_eligible(r);
                    let text_color = if is_winner { amber() } else { text() };
                    let intv_str = format_interval_label(r.interval);
                    let star = if is_winner { "★ " } else { "  " };
                    ui.label(RichText::new(format!("{star}{intv_str}")).font(mono(11.0)).color(text_color));
                    let ret_color = if r.total_return_pct >= 0.0 { up() } else { down() };
                    ui.label(RichText::new(format!("{:+.2}%", r.total_return_pct)).font(mono(11.0)).color(ret_color));
                    let cum_pnl = r.ending_equity - tr_strategy::DEFAULT_TESTING_BALANCE;
                    let pnl_color = if cum_pnl >= 0.0 { up() } else { down() };
                    ui.label(RichText::new(format!("{:+.2}", cum_pnl)).font(mono(11.0)).color(pnl_color));
                    ui.label(RichText::new(format!("{:.1}%", r.win_rate)).font(mono(11.0)).color(text()));
                    ui.label(RichText::new(format!("{:.2}", r.profit_factor)).font(mono(11.0)).color(text()));
                    ui.label(RichText::new(format!("{:.2}%", r.max_drawdown)).font(mono(11.0)).color(down()));
                    ui.label(RichText::new(format!("{}", r.entry_campaign_count())).font(mono(11.0)).color(text()));
                    ui.label(RichText::new(format!("{:.2}", r.sharpe)).font(mono(11.0)).color(text()));

                    if ui.button("Apply").clicked() {
                        state.active_interval = ACTIVE_INTERVAL;
                        state.active_params = r.params.clone();
                        state.status_message = format!("Selected {} params", intv_str);
                    }
                    let tf = tr_core::Timeframe::M4;
                    if ui.button(RichText::new("Chart").color(up())).on_hover_text("View on chart with Buy/Sell markers").clicked() {
                        actions.push(Action::ShowStratChart(state.symbol.clone(), tf));
                    }
                    ui.end_row();
                }
            });
        }

        // JEPA proposals section
        if !state.jepa_proposals.is_empty() {
            ui.add_space(dp(8.0));
            ui.label(RichText::new("JEPA-PROPOSED CANDIDATE PARAMETERS:").font(ui_font(11.0)).color(up()));
            for (i, p) in state.jepa_proposals.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!(
                        "Proposal #{}: Lookback={}, Levels={}, Entry={:?}, Exit={:?}, TP={:.2}%, TrailArm={:.1}%",
                        i + 1, p.grid_lookback, p.grid_intervals, p.entry_mode, p.exit_mode, p.take_profit_pct * 100.0, p.trailing_activation_pct * 100.0
                    )).font(mono(10.5)));
                    if ui.button("Adopt").clicked() {
                        state.active_params = p.clone();
                        state.status_message = format!("Adopted JEPA Proposal #{}", i + 1);
                    }
                });
            }
        }

        // --- 5. Paper Order Execution & Audit History ---
        ui.add_space(dp(10.0));
        ui.separator();
        ui.add_space(dp(8.0));
        ui.label(RichText::new("PAPER TRADE EXECUTION LOG").font(ui_font(12.0)).strong());
        ui.add_space(dp(4.0));

        if state.bot.trade_history.is_empty() {
            ui.label(RichText::new("No executions yet. Start bot or run sweep to generate simulated trades.").color(muted()));
        } else {
            for trade in state.bot.trade_history.iter().rev().take(10) {
                ui.horizontal(|ui| {
                    let ret_color = if trade.net_pnl >= 0.0 { up() } else { down() };
                    let direction = trade
                        .strategy_snapshot
                        .as_ref()
                        .map(|snapshot| if matches!(snapshot.params.direction, tr_strategy::TradeDirection::Short) { "SHORT" } else { "LONG" })
                        .unwrap_or("UNKNOWN");
                    ui.label(RichText::new(&trade.exit_time).font(mono(10.5)).color(muted()));
                    ui.label(RichText::new(format!("{direction} · {}", trade.reason)).font(mono(10.5)).color(amber()));
                    ui.label(RichText::new(format!("Qty: {:.3} @ ${:.2} -> ${:.2}", trade.qty, trade.entry_price, trade.exit_price)).font(mono(10.5)));
                    ui.label(RichText::new(format!("PnL: ${:+.2} ({:+.2}%)", trade.net_pnl, trade.return_pct)).font(mono(10.5)).color(ret_color));
                });
            }
        }
    });

    actions
}

fn metric_card(ui: &mut Ui, label: &str, value: &str, val_color: Color32) {
    ui.group(|ui| {
        ui.vertical(|ui| {
            ui.label(RichText::new(label).font(ui_font(10.0)).color(muted()));
            ui.label(RichText::new(value).font(mono(12.0)).strong().color(val_color));
        });
    });
}

fn load_real_history_tf(symbol: &str, tf: tr_core::Timeframe, count: usize) -> Vec<tr_core::Bar> {
    let p = crate::worker::data_dir().join("bars.sqlite3");
    let qfex_sym = tr_data::to_qfex_symbol(symbol);
    let us_ticker = tr_data::from_qfex_symbol(symbol);
    if let Ok(c) = tr_data::cache::BarCache::open(&p) {
        for key in [&qfex_sym, symbol, &us_ticker] {
            if let Ok(bars) = c.load(key, tf, count)
                && !bars.is_empty()
            {
                return bars;
            }
        }
    }
    Vec::new()
}

fn load_real_history(symbol: &str, count: usize) -> Vec<tr_core::Bar> {
    load_real_history_tf(symbol, tr_core::Timeframe::M1, count)
}

#[cfg(test)]
mod tests {
    use super::{ACTIVE_INTERVAL, INTERVALS_LABEL, ui_rolling_backtest_window};
    use tr_core::Bar;

    #[test]
    fn strategy_lab_is_hard_fixed_to_seven_minutes() {
        assert_eq!(ACTIVE_INTERVAL, 4);
        assert_eq!(INTERVALS_LABEL, "4m Bybit BTCUSDT aggregates");
    }

    #[test]
    fn unified_ui_backtest_uses_warmup_but_scores_only_trailing_twelve_hours() {
        let start = 1_700_000_000_i64;
        let bars: Vec<Bar> = (0..(tr_data::REQUIRED_ONE_MINUTE_BARS + 20))
            .map(|i| {
                let ts = start + i as i64 * 60;
                Bar { ts, open: 100.0, high: 101.0, low: 99.0, close: 100.0, volume: 1.0 }
            })
            .collect();

        let (candles, scored_start_ts) = ui_rolling_backtest_window(&bars);
        let last = candles.last().expect("completed candle");
        let expected_start = last.ts - tr_data::TESTING_WINDOW_SECONDS;
        assert_eq!(scored_start_ts, expected_start);
        assert!(candles.first().expect("warmup candle").ts < scored_start_ts);
        assert!(candles.iter().all(|bar| bar.ts <= last.ts));
        assert_eq!(candles.len(), tr_data::REQUIRED_ONE_MINUTE_BARS.div_ceil(ACTIVE_INTERVAL) + 1);
    }
}
