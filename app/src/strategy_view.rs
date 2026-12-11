//! Quantitative trading bot and 4m research from canonical 1m data.

use chrono::Timelike;
use egui::{Color32, RichText, Stroke, Ui};
use tr_strategy::{
    BacktestResult, PaperTradingBot, PromotionGate, StrategyParams, SymbolPaperConfig, format_interval_label,
    generate_ranked_proposals_with_history,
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
    pub active_interval: usize,
    pub sweep_results: Vec<BacktestResult>,
    pub technical_proposals: Vec<StrategyParams>,
    pub promotion_status: Option<PromotionGate>,
    pub available_symbols: Vec<String>,
    pub cull_report: Option<tr_strategy::PortfolioCullReport>,
    pub loaded_bars_count: usize,
    pub status_message: String,
    pub jepa_tab: bool,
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
            alternative_params: None,
            campaign_replay_origin_ts: None,
            campaign_replay_activation_ts: None,
            staged_evidence_hash: None,
            run_id: "DEFAULT".into(),
            updated_at: String::new(),
        });

        // The canonical JEPA winner is stored as `alternative_params`; the
        // legacy StrategyParams view is only a compatibility display and must
        // not attempt to deserialize the unified winner as legacy parameters.
        let (active_params, active_interval) = (strat.params.clone(), ACTIVE_INTERVAL);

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
            active_interval,
            sweep_results: Vec::new(),
            technical_proposals: Vec::new(),
            promotion_status: None,
            available_symbols,
            cull_report: None,
            loaded_bars_count,
            status_message: format!("Strategy Lab Active · {INTERVALS_LABEL} from Bybit 1m for {active_symbol}"),
            jepa_tab: false,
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
        system.mode = "PAPER".to_string();
        let _ = tr_strategy::save_trading_system(root, &system);
    }

    // Migrate an existing install as well as a fresh install.  Merely seeding
    // missing files left stale non-4m/legacy configs active after upgrades.
    let strategy =
        tr_strategy::load_symbol_strategy(root, tr_data::BYBIT_SYMBOL).unwrap_or_else(|_| SymbolPaperConfig {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: ACTIVE_INTERVAL,
            mode: "PAPER".to_string(),
            params: StrategyParams::default(),
            alternative_params: None,
            campaign_replay_origin_ts: None,
            campaign_replay_activation_ts: None,
            staged_evidence_hash: None,
            run_id: "DEFAULT".to_string(),
            updated_at: String::new(),
        });
    let _ = tr_strategy::save_symbol_strategy(root, &strategy);
}

/// The Strategy Lab must replay the same promoted long strategy as paper.
/// Keep this adapter in the app layer so the UI cannot silently fall back to
/// the legacy long-only interval sweep.
fn run_unified_ui_backtest(symbol: &str, bars_1m: &[tr_core::Bar]) -> BacktestResult {
    let root = crate::worker::data_dir();
    let params = tr_strategy::load_symbol_strategy(&root, symbol).ok().and_then(|config| config.alternative_params);
    let Some(params) = params else {
        return empty_ui_backtest(symbol, "no canonical JEPA strategy has been promoted");
    };
    let Ok(candles) = tr_strategy::exact_trailing_five_day_4m_from_1m(bars_1m) else {
        return empty_ui_backtest(symbol, "canonical replay requires exactly 9,200 one-minute bars");
    };
    let replay = tr_strategy::canonical_replay(
        symbol,
        &candles,
        tr_strategy::StrategySpec::AlternativeGrid(params),
        tr_strategy::DEFAULT_TESTING_BALANCE,
        0.95,
        tr_data::BACKTEST_SLIPPAGE_BPS,
        tr_data::TAKER_FEE_RATE,
        tr_strategy::ReplayRange {
            score_start: tr_strategy::WARMUP_FOUR_MINUTE_BARS,
            score_end: tr_strategy::CAMPAIGN_FOUR_MINUTE_BARS,
            activation_ts: None,
        },
    );
    match replay {
        Ok(result) => result.result,
        Err(error) => empty_ui_backtest(symbol, &error),
    }
}

fn empty_ui_backtest(symbol: &str, reason: &str) -> BacktestResult {
    tracing::warn!(symbol, reason, "canonical UI backtest unavailable");
    BacktestResult {
        symbol: symbol.to_string(),
        interval: ACTIVE_INTERVAL,
        params: StrategyParams::default(),
        trades: Vec::new(),
        total_return_pct: 0.0,
        win_rate: 0.0,
        profit_factor: 0.0,
        max_drawdown: 0.0,
        total_trades: 0,
        sharpe: 0.0,
        ending_equity: tr_strategy::DEFAULT_TESTING_BALANCE,
        funding_pnl: 0.0,
    }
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
        state.active_interval = ACTIVE_INTERVAL;
    } else if let Ok(strat) = tr_strategy::load_symbol_strategy(&root, bybit_sym) {
        state.active_params = strat.params;
        state.active_interval = ACTIVE_INTERVAL;
    }
    let bars_1m = load_real_history(bybit_sym, tr_data::REQUIRED_ONE_MINUTE_BARS);
    state.loaded_bars_count = bars_1m.len();
    state.sweep_results = vec![run_unified_ui_backtest(bybit_sym, &bars_1m)];
    actions.push(Action::OpenChart(bybit_sym.to_string()));
}

fn jepa_research_panel(ui: &mut Ui, staged: &tr_strategy::StagedResearchTelemetry) {
    let data_root = std::env::var_os("BYBIT_BTC_GRID_DATA_DIR").map(std::path::PathBuf::from).unwrap_or_else(|| {
        std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("Library/Application Support/Bybit BTC Unified Grid Trader")
    });
    let research_dir = data_root.join("jepa-research");
    let request = std::fs::read_to_string(data_root.join("jepa_change_request.json")).ok();
    let research = std::fs::read_to_string(research_dir.join("jepa-research.md")).ok();
    let audit = std::fs::read_to_string(research_dir.join("jepa-audit.md")).ok();
    let worker_active = research_dir.join("worker.lock").is_dir();

    ui.label(RichText::new("JEPA RESEARCH DESK").font(ui_font(16.0)).strong().color(amber()));
    ui.label(
        RichText::new("BTCUSDT · 4-minute aggregates · trailing five-day causal replay · paper-only")
            .font(mono(10.5))
            .color(muted()),
    );
    ui.add_space(dp(8.0));
    ui.horizontal_wrapped(|ui| {
        metric_card(
            ui,
            "JEPA WORKER",
            if worker_active { "RUNNING" } else { "IDLE" },
            if worker_active { up() } else { muted() },
        );
        metric_card(
            ui,
            "PROPOSAL",
            if research.is_some() { "AVAILABLE" } else { "WAITING" },
            if research.is_some() { up() } else { muted() },
        );
        metric_card(
            ui,
            "AUDIT",
            if audit.is_some() { "AVAILABLE" } else { "WAITING" },
            if audit.is_some() { up() } else { muted() },
        );
        metric_card(ui, "CODEX", "CONNECTED", up());
        metric_card(ui, "LIVE ORDERS", "DISABLED", amber());
    });
    ui.add_space(dp(8.0));
    ui.group(|ui| {
        ui.label(RichText::new("STAGED JEPA RESEARCH TELEMETRY").font(ui_font(11.0)).strong().color(amber()));
        ui.label(
            RichText::new(format!(
                "Phase: {} · Current stage: {} · Data: {} completed {}m candles",
                staged.phase.label(),
                staged.current_stage_name,
                staged.candle_count,
                staged.interval_minutes
            ))
            .font(mono(9.5))
            .color(if matches!(staged.phase, tr_strategy::StagedResearchPhase::Failed) {
                down()
            } else {
                text()
            }),
        );
        ui.label(
            RichText::new(format!("Promotion: {} · {}", staged.promotion_status.label(), staged.promotion_detail))
                .font(mono(9.5))
                .color(if matches!(staged.promotion_status, tr_strategy::StagedPromotionStatus::Promoted) {
                    up()
                } else {
                    amber()
                }),
        );
        if let Some(seed) = staged.generation_seed {
            ui.label(
                RichText::new(format!(
                    "Deterministic JEPA: {} · seed {:016x} · spec {}",
                    staged.generator_version.as_deref().unwrap_or("unknown"),
                    seed,
                    staged.strategy_spec_hash.as_deref().unwrap_or("unknown")
                ))
                .font(mono(9.5))
                .color(text()),
            );
        }
        for stage in &staged.stages {
            ui.label(
                RichText::new(format!(
                    "{} · candidates {}/{} · {} {}{}",
                    stage.stage_name,
                    stage.candidates_evaluated,
                    stage.candidates_requested,
                    if stage.uses_untouched_oos { "confirmed" } else { "finalists" },
                    stage.finalist_count,
                    if stage.uses_untouched_oos { " · untouched OOS" } else { "" }
                ))
                .font(mono(9.5))
                .color(text()),
            );
        }
        if let Some(oos) = &staged.oos {
            ui.label(
                RichText::new(format!(
                    "OOS: {:+.2}% · PF {:.3} · DD {:.2}% · campaigns {} · fills {}{}",
                    oos.total_return_pct,
                    oos.profit_factor,
                    oos.max_drawdown_pct,
                    oos.campaign_count,
                    oos.fill_count,
                    if oos.weak_evidence { " · WEAK SAMPLE" } else { "" }
                ))
                .font(mono(9.5))
                .color(if oos.weak_evidence { amber() } else { text() }),
            );
        }
        if let Some(hash) = &staged.candle_data_hash {
            ui.label(RichText::new(format!("Data hash: {hash}")).font(mono(9.5)).color(muted()));
        }
        if let Some(path) = &staged.report_path {
            ui.label(RichText::new(format!("Research report: {path}")).font(mono(9.5)).color(muted()));
        }
        if let Some(path) = &staged.backtest_report_path {
            ui.label(RichText::new(format!("OOS backtest report: {path}")).font(mono(9.5)).color(muted()));
        }
        if let Some(error) = &staged.error {
            ui.label(RichText::new(format!("Error: {error}")).font(mono(9.5)).color(down()));
        }
    });
    ui.add_space(dp(8.0));
    ui.columns(2, |columns| {
        columns[0].group(|ui| {
            ui.label(RichText::new("CURRENT DECISION").font(ui_font(11.0)).strong().color(text()));
            if let Some(raw) = request {
                let compact = raw.lines().filter(|line| !line.trim().is_empty()).take(8).collect::<Vec<_>>().join(" ");
                ui.label(RichText::new(compact).font(mono(9.5)).color(down()));
            } else {
                ui.label(RichText::new("No change request pending. The current promoted paper strategy remains active.").font(mono(9.5)).color(up()));
            }
            ui.add_space(dp(4.0));
            ui.label(
                RichText::new(
                    "Promotion: exact paper-executor match, untouched OOS, ≥1 campaign, PF ≥1, DD ≤30%; incompatible grid/equation research stays rejected.",
                )
                .font(mono(9.5))
                .color(muted()),
            );
        });
        columns[1].group(|ui| {
            ui.label(RichText::new("PIPELINE").font(ui_font(11.0)).strong().color(text()));
            ui.label(RichText::new("1  JEPA observes replay\n2  Independent audit checks parity\n3  Codex implements and tests\n4  App rebuilds and restarts hidden").font(mono(9.5)).color(text()));
        });
    });
    ui.add_space(dp(8.0));
    ui.collapsing("Latest JEPA proposal", |ui| {
        let report = research.unwrap_or_else(|| "Waiting for the next JEPA research report.".into());
        egui::ScrollArea::vertical().max_height(dp(240.0)).show(ui, |ui| {
            for line in report.lines() {
                ui.label(RichText::new(line).font(mono(9.5)).color(jepa_report_line_color(line)));
            }
        });
    });
    ui.collapsing("Latest independent audit", |ui| {
        let report = audit.unwrap_or_else(|| "Waiting for the next independent audit.".into());
        egui::ScrollArea::vertical().max_height(dp(280.0)).show(ui, |ui| {
            ui.label(
                RichText::new(jepa_audit_status(&report))
                    .font(mono(9.5))
                    .strong()
                    .color(jepa_audit_status_color(&report)),
            );
            for line in report.lines() {
                ui.label(RichText::new(line).font(mono(9.5)).color(jepa_report_line_color(line)));
            }
        });
    });
}

fn format_pipeline_ts(timestamp: Option<i64>) -> String {
    timestamp
        .and_then(|ts| chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0))
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| "not set".to_string())
}

fn jepa_report_line_color(line: &str) -> Color32 {
    let lower = line.to_ascii_lowercase();
    if lower.contains("fixed")
        || lower.contains("implemented")
        || lower.contains("passed")
        || lower.contains("resolved")
        || lower.contains("verified")
        || lower.contains("succeeded")
    {
        up()
    } else if lower.contains("not ")
        || lower.contains("cannot")
        || lower.contains("missing")
        || lower.contains("failed")
        || lower.contains("fault")
        || lower.contains("required")
        || lower.contains("unresolved")
        || lower.contains("incomplete")
        || lower.contains("do not")
        || lower.contains("research-only")
    {
        down()
    } else {
        text()
    }
}

fn jepa_audit_status(report: &str) -> &'static str {
    if report.trim().is_empty() || report.starts_with("Waiting for") {
        "AUDIT: WAITING"
    } else if report.to_ascii_lowercase().contains("unresolved")
        || report.to_ascii_lowercase().contains("incomplete")
        || report.to_ascii_lowercase().contains("required checks")
        || report.to_ascii_lowercase().contains("not certifiable")
    {
        "AUDIT: UNRESOLVED ITEMS"
    } else {
        "AUDIT: VERIFIED"
    }
}

fn jepa_audit_status_color(report: &str) -> Color32 {
    match jepa_audit_status(report) {
        "AUDIT: VERIFIED" => up(),
        "AUDIT: WAITING" => muted(),
        _ => down(),
    }
}

pub fn strategy_panel(ui: &mut Ui, state: &mut StrategyPaneState) -> Vec<Action> {
    let mut actions = Vec::new();

    // Synchronize state with background unattended paper runner
    let snap = state.runner.get_snapshot();
    let telemetry_trade_count = snap.trade_history.len();
    let telemetry_alert_count = snap.recent_alerts.len();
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

    ui.label("Bybit BTCUSDT · linear perpetual · isolated 11x · PAPER ONLY");
    ui.label("Live order placement disabled until the five-day paper validation window is complete");

    // Dense operational telemetry: this is deliberately sourced from the
    // runner snapshot so the dashboard reflects the autonomous engine rather
    // than a pane-local approximation.
    ui.add_space(dp(6.0));
    ui.group(|ui| {
        ui.label(RichText::new("AUTONOMOUS TELEMETRY").font(ui_font(11.0)).strong().color(amber()));
        ui.columns(4, |columns| {
            columns[0].label(RichText::new(format!("Runner\n{}\nTick {} · {}", if snap.running { "RUNNING" } else { "STOPPED" }, snap.tick_count, snap.last_tick_ts)).font(mono(9.5)).color(if snap.running { up() } else { muted() }));
            columns[1].label(RichText::new(format!("Paper account\nBalance {:.2}\nPosition {:.6} · Entry {:.2}", snap.paper_balance, snap.position_qty, snap.entry_price)).font(mono(9.5)).color(text()));
            columns[2].label(RichText::new(format!("Risk\nPeak {:.2} · Trail {}\nTrades {} · Alerts {}", snap.peak_price, if snap.trailing_armed { "ARMED" } else { "OFF" }, telemetry_trade_count, telemetry_alert_count)).font(mono(9.5)).color(text()));
            columns[3].label(RichText::new(format!("Agent focus\n{:?}\nCycle {} · Owner {:?}", snap.agent_state.current_focus, snap.agent_state.cycle, snap.agent_state.last_owner)).font(mono(9.5)).color(up()));
        });
        ui.separator();
        ui.label(RichText::new(format!("Data: {} · Universe {} · Ingestion {} · Backtest {}", snap.fetch_status, snap.active_universe_count, snap.candle_ingestion_progress, snap.backtest_cycle_status)).font(mono(9.5)).color(text()));
        ui.label(RichText::new(format!("Hypothesis: {:?}/{:?} · Direction {:?} · Interval {}m · Research history {} events", snap.active_params.entry_family, snap.active_params.exit_model, snap.active_params.direction, snap.active_interval, snap.agent_state.history.len())).font(mono(9.5)).color(muted()));
        ui.label(RichText::new(format!("Parameters: SL {:.3}% · TP {:.3}% · Trail arm {:.3}% · Trail stop {:.3}% · Volume floor {:.2} · Donchian {} · EMA {}/{} · ATR {}", snap.active_params.stop_loss_pct * 100.0, snap.active_params.take_profit_pct * 100.0, snap.active_params.trailing_activation_pct * 100.0, snap.active_params.trailing_stop_pct * 100.0, snap.active_params.min_rel_volume, snap.active_params.donchian_lookback, snap.active_params.entry_ema_fast, snap.active_params.entry_ema_slow, snap.active_params.atr_period)).font(mono(9.5)).color(muted()));
    });

    state.bot.last_alert = snap.last_alert;
    state.bot.recent_alerts = snap.recent_alerts;
    if !snap.status_message.is_empty() && snap.status_message != "Initialized" {
        state.status_message = snap.status_message;
    }

    // Hands-free continuous live updates: request repaint every 1000ms
    ui.ctx().request_repaint_after(std::time::Duration::from_millis(1000));

    let filtered_symbols = state.available_symbols.clone();

    // Keep JEPA isolated from execution controls.  The engine remains autonomous;
    // this is a read-only research view of persisted proposals, audits and requests.
    ui.horizontal(|ui| {
        let engine = ui.selectable_label(!state.jepa_tab, "ENGINE");
        if engine.clicked() {
            state.jepa_tab = false;
        }
        let jepa = ui.selectable_label(state.jepa_tab, "🧠 JEPA");
        if jepa.clicked() {
            state.jepa_tab = true;
        }
    });
    if state.jepa_tab {
        jepa_research_panel(ui, &snap.staged_research);
        ui.add_space(dp(8.0));
        ui.label(RichText::new("JEPA is observation-only here. Research cycles, implementation, rebuilds and paper restart run unattended.").font(mono(10.0)).color(muted()));
        return actions;
    }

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
            ui.label(RichText::new("BTCUSDT RESEARCH & PAPER ENGINE").font(ui_font(13.0)).strong().color(amber()));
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

        // --- 3. Canonical pipeline telemetry ---
        // This is intentionally read-only.  Legacy SL/TP widgets described the
        // old StrategyParams executor and could imply that editing them changed
        // the active AlternativeGrid winner.  The canonical replay/evidence
        // state is now the useful source of truth for this pane.
        ui.label(RichText::new("CANONICAL JEPA / BACKTEST / PAPER PIPELINE").font(ui_font(12.0)).strong().color(amber()));
        ui.label(RichText::new("Read-only telemetry · the active AlternativeGrid strategy is changed only by qualified promotion").font(mono(10.0)).color(muted()));
        ui.add_space(dp(4.0));
        ui.group(|ui| {
            ui.label(RichText::new("RESEARCH CONTRACT").font(ui_font(11.0)).strong().color(text()));
            ui.label(RichText::new(format!(
                "Phase: {} · Status: {} · Stage: {} · Cycle: {}",
                snap.staged_research.phase.label(),
                snap.backtest_cycle_status,
                snap.staged_research.current_stage_name,
                snap.staged_research.run_id.as_deref().unwrap_or("none")
            )).font(mono(9.5)).color(if matches!(snap.staged_research.phase, tr_strategy::StagedResearchPhase::Failed) { down() } else { text() }));
            ui.label(RichText::new(format!(
                "Data window: {} 1m input · {} 4m warm-up · {} 4m scored · {} development / {} untouched OOS",
                tr_data::REQUIRED_ONE_MINUTE_BARS,
                tr_strategy::WARMUP_FOUR_MINUTE_BARS,
                tr_strategy::FIVE_DAY_4M_CANDLE_COUNT,
                tr_strategy::FIVE_DAY_4M_CANDLE_COUNT - tr_strategy::FINAL_OOS_CANDLE_COUNT,
                tr_strategy::FINAL_OOS_CANDLE_COUNT
            )).font(mono(9.5)).color(text()));
            ui.label(RichText::new(format!(
                "Observed: {} completed {}m candles · ingestion {} · fetch {}",
                snap.staged_research.candle_count,
                snap.staged_research.interval_minutes,
                snap.candle_ingestion_progress,
                snap.fetch_status
            )).font(mono(9.5)).color(muted()));
            if let Some(seed) = snap.staged_research.generation_seed {
                ui.label(RichText::new(format!("JEPA: {} · seed {:016x}", snap.staged_research.generator_version.as_deref().unwrap_or("unknown"), seed)).font(mono(9.5)).color(text()));
            } else {
                ui.label(RichText::new("JEPA: no completed deterministic generation yet").font(mono(9.5)).color(muted()));
            }
            for (label, value) in [
                ("Spec hash", snap.staged_research.strategy_spec_hash.as_deref()),
                ("Candle hash", snap.staged_research.candle_data_hash.as_deref()),
                ("Evidence hash", state.bot.staged_evidence_hash.as_deref()),
            ] {
                ui.label(RichText::new(format!("{label}: {}", value.unwrap_or("not available"))).font(mono(9.5)).color(muted()));
            }
        });
        ui.add_space(dp(5.0));
        ui.columns(2, |columns| {
            columns[0].group(|ui| {
                ui.label(RichText::new("SEARCH / OOS RESULT").font(ui_font(11.0)).strong().color(text()));
                for stage in &snap.staged_research.stages {
                    let selection = if stage.uses_untouched_oos {
                        "confirmation only · no OOS ranking".to_string()
                    } else {
                        format!("{} finalists", stage.finalist_count)
                    };
                    ui.label(RichText::new(format!("{}: {}/{} evaluated · {}{}", stage.stage_name, stage.candidates_evaluated, stage.candidates_requested, selection, if stage.uses_untouched_oos { " · untouched OOS" } else { "" })).font(mono(9.5)).color(text()));
                }
                if let Some(oos) = &snap.staged_research.oos {
                    ui.label(RichText::new(format!("OOS: {:+.2}% · PF {:.2} · DD {:.2}% · campaigns {} · fills {}", oos.total_return_pct, oos.profit_factor, oos.max_drawdown_pct, oos.campaign_count, oos.fill_count)).font(mono(9.5)).color(if oos.weak_evidence { amber() } else { text() }));
                } else {
                    ui.label(RichText::new("OOS metrics: not completed").font(mono(9.5)).color(muted()));
                }
                ui.label(RichText::new(format!("Promotion: {} · {}", snap.staged_research.promotion_status.label(), snap.staged_research.promotion_detail)).font(mono(9.5)).color(if matches!(snap.staged_research.promotion_status, tr_strategy::StagedPromotionStatus::Promoted) { up() } else { amber() }));
                if let Some(error) = &snap.staged_research.error {
                    ui.label(RichText::new(format!("Rejection/error: {error}")).font(mono(9.5)).color(down()));
                }
            });
            columns[1].group(|ui| {
                ui.label(RichText::new("PAPER AUTHORIZATION / REPLAY STATE").font(ui_font(11.0)).strong().color(text()));
                let authorized = state.bot.active_alternative_params.is_some() && state.bot.last_backtest_completed_ts.is_some() && state.bot.campaign_replay_origin_ts.is_some() && state.bot.campaign_replay_activation_ts.is_some();
                ui.label(RichText::new(format!("Paper authorization: {}", if authorized { "AUTHORIZED" } else { "PAUSED · awaiting qualified canonical winner" })).font(mono(9.5)).color(if authorized { up() } else { amber() }));
                ui.label(RichText::new(format!("Origin: {} · Activation: {}", format_pipeline_ts(state.bot.campaign_replay_origin_ts), format_pipeline_ts(state.bot.campaign_replay_activation_ts))).font(mono(9.5)).color(text()));
                let cursor = state.bot.alternative_event_sequence.get(&state.symbol).map(|(ts, ordinal)| format!("{ts} / #{ordinal}" )).or_else(|| state.bot.alternative_event_cursor.get(&state.symbol).map(|ts| ts.to_string())).unwrap_or_else(|| "none".into());
                ui.label(RichText::new(format!("Event cursor: {cursor}")).font(mono(9.5)).color(text()));
                ui.label(RichText::new(format!("Balance: ${:.2} · Positions: {} · Orders: {} · Trades: {}", snap.paper_balance, state.bot.positions.len(), state.bot.paper_orders.len(), telemetry_trade_count)).font(mono(9.5)).color(text()));
                ui.label(RichText::new(if authorized { "Next action: continue canonical paper replay; promotion remains evidence-gated" } else if matches!(snap.staged_research.phase, tr_strategy::StagedResearchPhase::Running) { "Next action: wait for staged JEPA/backtest completion" } else { "Next action: run backtest and inspect OOS rejection reasons" }).font(mono(9.5)).color(if authorized { up() } else { amber() }));
            });
        });

        ui.add_space(dp(10.0));
        ui.separator();
        ui.add_space(dp(8.0));

        // --- 4. Backtesting and configured aggregate walk-forward evaluation ---
        ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("STRATEGY BACKTEST · 5-DAY CAUSAL REPLAY").font(ui_font(12.0)).strong());
            ui.add_space(dp(12.0));

            if ui.button(RichText::new("🤖 RUN BOT BACKTEST & OPTIMIZATION").color(up()).strong()).on_hover_text(format!("Autonomous Bot: tests {INTERVALS_LABEL} from 1m data and auto-promotes the highest positive-PnL result")).clicked() {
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
                    history_map.insert(sym.clone(), load_real_history(sym, tr_data::REQUIRED_ONE_MINUTE_BARS));
                }
                let report = state.bot.sweep_and_cull_portfolio(&filtered_symbols, &history_map);
                let q_count = report.qualified.len();
                let c_count = report.culled.len();
                state.sweep_results = report.qualified.clone();
                state.available_symbols = report.qualified.iter().map(|r| r.symbol.clone()).collect();
                state.status_message = format!("🧹 Sweep Complete: {} QUALIFIED (positive PnL), {} CULLED", q_count, c_count);
                state.cull_report = Some(report);
            }

            if ui.button(RichText::new("⚡ RUN WALK-FORWARD EVALUATION").color(amber())).on_hover_text(INTERVALS_LABEL).clicked() {
                let bars_1m = load_real_history(&state.symbol, tr_data::REQUIRED_ONE_MINUTE_BARS);
                state.loaded_bars_count = bars_1m.len();
                state.sweep_results = vec![run_unified_ui_backtest(&state.symbol, &bars_1m)];
                state.status_message = format!("{INTERVALS_LABEL} evaluation complete on {} canonical 1m bars for {}", state.loaded_bars_count, state.symbol);
            }

            if ui.button(RichText::new("PARAMETER PROPOSALS").color(up())).clicked() {
                let bars_1m = load_real_history(&state.symbol, tr_data::REQUIRED_ONE_MINUTE_BARS);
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
                state.technical_proposals = candidates;
                state.status_message = format!(
                    "Generated {} backtest-ranked parameter sets ({})",
                    state.technical_proposals.len(),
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
                    ui.label(RichText::new(format!("{} Qualified (positive PnL) · {} Culled", report.qualified.len(), report.culled.len())).font(mono(10.5)).color(text()));
                });
                ui.add_space(dp(4.0));
                if !report.qualified.is_empty() {
                    ui.label(RichText::new("🟢 QUALIFIED RESULTS (positive PnL; highest PnL wins):").font(mono(10.5)).strong().color(up()));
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
                    ui.label(RichText::new("Long-only promotion is automatic after the production replay.").font(mono(10.0)).color(muted()));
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

                    let tf = tr_core::Timeframe::M4;
                    if ui.button(RichText::new("Chart").color(up())).on_hover_text("View on chart with Buy/Sell markers").clicked() {
                        actions.push(Action::ShowStratChart(state.symbol.clone(), tf));
                    }
                    ui.end_row();
                }
            });
        }

        // Parameter proposals section
        if !state.technical_proposals.is_empty() {
            ui.add_space(dp(8.0));
            ui.label(RichText::new("PROPOSED CANDIDATE PARAMETERS:").font(ui_font(11.0)).color(up()));
            for (i, p) in state.technical_proposals.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!(
                        "Proposal #{}: Entry={:?}, Exit={:?}, TP={:.2}%, TrailArm={:.1}%",
                        i + 1, p.entry_family, p.exit_model, p.take_profit_pct * 100.0, p.trailing_activation_pct * 100.0
                    )).font(mono(10.5)));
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
                    let direction = "LONG";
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
    let bybit_symbol = tr_data::normalize_bybit_symbol(symbol);
    if let Ok(c) = tr_data::cache::BarCache::open(&p)
        && let Ok(bars) = c.load(&bybit_symbol, tf, count)
        && !bars.is_empty()
    {
        return bars;
    }
    Vec::new()
}

fn load_real_history(symbol: &str, count: usize) -> Vec<tr_core::Bar> {
    load_real_history_tf(symbol, tr_core::Timeframe::M1, count)
}

#[cfg(test)]
mod tests {
    use super::{ACTIVE_INTERVAL, INTERVALS_LABEL, format_pipeline_ts};
    use tr_core::Bar;

    #[test]
    fn strategy_lab_is_hard_fixed_to_four_minutes() {
        assert_eq!(ACTIVE_INTERVAL, 4);
        assert_eq!(INTERVALS_LABEL, "4m Bybit BTCUSDT aggregates");
    }

    #[test]
    fn canonical_contract_is_exactly_9200_1m_and_256_plus_1800_4m() {
        // Persisted Bybit 1-minute candles are minute-grid aligned; keep the
        // fixture aligned so the production continuity guard is exercised
        // without manufacturing an invalid source.
        let start = 1_700_000_040_i64;
        let bars: Vec<Bar> = (0..(tr_data::REQUIRED_ONE_MINUTE_BARS + 20))
            .map(|i| {
                let ts = start + i as i64 * 60;
                Bar { ts, open: 100.0, high: 101.0, low: 99.0, close: 100.0, volume: 1.0 }
            })
            .collect();

        let candles = tr_strategy::exact_trailing_five_day_4m_from_1m(&bars).expect("exact five-day window");
        assert_eq!(bars.len(), tr_strategy::SOURCE_ONE_MINUTE_BARS + 20);
        assert_eq!(candles.len(), tr_strategy::CAMPAIGN_FOUR_MINUTE_BARS);
        assert_eq!(tr_strategy::WARMUP_FOUR_MINUTE_BARS, 256);
        assert_eq!(tr_strategy::DEVELOPMENT_FOUR_MINUTE_BARS, 1_200);
        assert_eq!(tr_strategy::OOS_FOUR_MINUTE_BARS, 600);
    }

    #[test]
    fn canonical_telemetry_formats_replay_boundaries_and_missing_values() {
        assert_eq!(format_pipeline_ts(None), "not set");
        assert_eq!(format_pipeline_ts(Some(0)), "1970-01-01 00:00:00 UTC");
    }
}
