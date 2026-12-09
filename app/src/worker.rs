//! Background worker. All network, SQLite, indicator and LOD-pyramid work runs on a
//! tokio runtime; the UI thread only sends [`Request`]s and drains [`Response`]s, so it
//! never blocks.
//!
//! In the browser (`wasm32`) the same requests run as tasks on the page's event loop
//! ([`tr_data::rt`]). There is no bar cache ingest there, and CPU work such as
//! indicators runs inline.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use tr_chart::gpu::{LineKind, LineRef};
use tr_chart::scene::{Overlay, SeriesGpu, line_ref, marker_ref};
use tr_core::indicators::registry::{Input, Plot, Tone};
use tr_core::{Bar, Series, Timeframe};
#[cfg(not(target_arch = "wasm32"))]
use tr_data::BarCache;
use tr_data::{Provider, Quote, SearchHit, YieldCurves, rt};

use crate::command::IndicatorSpec;
use crate::theme;

pub type PaneId = u64;

/// The least time between a chart's reloads after its provider ended the live feed.
const RELOAD_AFTER_FEED_ENDS: Duration = Duration::from_secs(5);

/// How often a chart retries a HIP-3 perp's history while the Terminal server can't serve it.
const PERP_RETRY: Duration = if cfg!(test) { Duration::from_millis(100) } else { Duration::from_secs(10) };

pub enum Request {
    /// Load the brokerage portfolio (`None` = the simulated sample).
    Portfolio(Option<tr_broker::Credentials>),
    /// Register a broker user under the credentials.
    #[allow(dead_code)]
    BrokerRegister {
        creds: tr_broker::Credentials,
        user_id: String,
    },
    /// Generate a read-only Connection Portal link (optionally to reconnect a connection).
    BrokerPortal {
        creds: tr_broker::Credentials,
        dark: bool,
        reconnect: Option<String>,
    },
    /// Remove a brokerage connection at the user's explicit request.
    #[allow(dead_code)]
    BrokerDisconnect {
        creds: tr_broker::Credentials,
        id: String,
    },
    /// Option chain for one expiration (`None` = nearest).
    Options {
        pane: PaneId,
        symbol: String,
        expiration: Option<i64>,
    },
    /// Headlines for a market key (`None` = general market news).
    News {
        pane: PaneId,
        symbol: Option<String>,
    },
    OrderBook {
        pane: PaneId,
        symbol: String,
        depth: usize,
        /// Echoed in the response, so the pane knows which of its asks was answered.
        ask: u64,
    },
    /// The latest trades, for markets the Terminal server serves.
    Trades {
        pane: PaneId,
        symbol: String,
    },
    History {
        pane: PaneId,
        generation: u64,
        symbol: String,
        tf: Timeframe,
        limit: usize,
        /// Backtest charts are immutable snapshots between research promotions.
        live_updates: bool,
    },
    /// Prepend older history to `existing`.
    MoreHistory {
        pane: PaneId,
        generation: u64,
        symbol: String,
        tf: Timeframe,
        existing: Arc<Vec<Bar>>,
        limit: usize,
    },
    Indicators {
        pane: PaneId,
        generation: u64,
        indicator_gen: u64,
        bars: Arc<Vec<Bar>>,
        tf: Timeframe,
        specs: Vec<IndicatorSpec>,
        /// Colours are baked into overlays, so the UI passes its current palette.
        palette: theme::Palette,
    },
    Compare {
        pane: PaneId,
        generation: u64,
        symbol: String,
        tf: Timeframe,
        base: Arc<Vec<Bar>>,
    },
    Quotes(Vec<String>),
    Latest,
    Alerts,
    /// A pane closed or changed: stop its live feed and drop its series.
    Forget(PaneId),
    YieldCurves,
    Search(String),
    /// The HIP-3 perps the Terminal server lists as live.
    PerpMarkets,
    /// Order entry (see `app::trading`); only sent once trading is enabled.
    Trade(TradeRequest),
    /// Sync live paper trading balance and positions.
    SyncPaperTrading,
    /// Read-only actual Bybit BTCUSDT executions for the live-fill tracker.
    LiveFills,
}

/// A trading call through the broker gateway. Previews never place anything; placing takes a preview
/// the user confirmed.
pub enum TradeRequest {
    Preview {
        creds: tr_broker::Credentials,
        req: tr_broker::trading::OrderRequest,
        ticket: u64,
    },
    Place {
        creds: tr_broker::Credentials,
        preview: Box<tr_broker::trading::OrderPreview>,
        ticket: u64,
    },
    Cancel {
        creds: tr_broker::Credentials,
        account: String,
        order: String,
    },
    /// Connection Portal link requesting trading access.
    Portal {
        creds: tr_broker::Credentials,
        dark: bool,
    },
    /// Which brokerage connections can trade (brokerage support and connection access): one
    /// `/authorizations` request, however many accounts there are.
    Capabilities {
        creds: tr_broker::Credentials,
    },
}

pub enum TradeResponse {
    Preview {
        ticket: u64,
        result: Result<Box<tr_broker::trading::OrderPreview>, String>,
    },
    Placed {
        ticket: u64,
        preview: Box<tr_broker::trading::OrderPreview>,
        result: Result<Option<Box<tr_broker::Order>>, tr_broker::trading::PlaceError>,
    },
    Cancelled {
        account: String,
        order: String,
        result: Result<(), String>,
    },
    Portal(Result<String, String>),
    /// Capabilities by connection authorization id.
    Capabilities(Result<std::collections::HashMap<String, tr_broker::trading::Capability>, CapsError>),
}

/// Why trading access could not be read. A rate limit is reported apart from real errors so
/// the app can back off quietly instead of showing an error.
#[derive(Debug, Clone, PartialEq)]
pub struct CapsError {
    pub message: String,
    pub throttled: bool,
    pub retry_after: Option<Duration>,
}

pub struct BuiltIndicator {
    pub spec: IndicatorSpec,
    pub overlays: Vec<(String, Overlay)>,
}

pub enum Response {
    Portfolio(Result<Box<tr_broker::Portfolio>, String>),
    /// `(userId, userSecret)` for a newly registered broker user.
    BrokerRegistered(Result<(String, String), String>),
    BrokerPortal(Result<String, String>),
    /// The connection id removed, or why not.
    BrokerDisconnected(Result<String, String>),
    Options {
        pane: PaneId,
        symbol: String,
        chain: Result<Box<tr_data::OptionChain>, String>,
    },
    News {
        pane: PaneId,
        symbol: Option<String>,
        items: Result<Vec<tr_data::NewsItem>, String>,
    },
    OrderBook {
        pane: PaneId,
        symbol: String,
        ask: u64,
        book: Result<tr_data::OrderBook, String>,
    },
    Trades {
        pane: PaneId,
        symbol: String,
        trades: Result<Vec<tr_data::TradePrint>, String>,
    },
    History {
        pane: PaneId,
        generation: u64,
        symbol: String,
        tf: Timeframe,
        bars: Arc<Vec<Bar>>,
        gpu: Option<SeriesGpu>,
        /// Number of bars prepended (paging), 0 otherwise.
        prepended: usize,
        from_cache: bool,
        exhausted: bool,
        /// A full load from the provider. Its `exhausted` replaces the chart's, which may have
        /// come from the source the chart showed before.
        full: bool,
        /// A live-feed update of the latest bar.
        live: bool,
    },
    HistoryError {
        pane: PaneId,
        generation: u64,
        error: String,
    },
    Indicators {
        pane: PaneId,
        generation: u64,
        indicator_gen: u64,
        built: Vec<BuiltIndicator>,
    },
    Compare {
        pane: PaneId,
        generation: u64,
        symbol: String,
        line: LineRef,
    },
    Quotes {
        asked: Vec<String>,
        quotes: Vec<Quote>,
    },
    Status(String),
    Curves(Box<YieldCurves>),
    SearchHits {
        query: String,
        hits: Vec<SearchHit>,
    },
    /// Live HIP-3 perps (`xyz:AAPL`), or why the server couldn't say.
    PerpMarkets(Result<Vec<String>, String>),
    Trade(Box<TradeResponse>),
    PaperTradingSynced(Result<(tr_data::PaperFunds, Vec<tr_data::PaperPosition>, Vec<tr_data::PaperOrder>), String>),
    LiveFills(Result<Vec<tr_strategy::LiveExecutionFill>, String>),
}

pub struct Worker {
    tx: tokio::sync::mpsc::UnboundedSender<Request>,
    pub rx: mpsc::Receiver<Response>,
    #[cfg(not(target_arch = "wasm32"))]
    _rt: tokio::runtime::Runtime,
}

/// Bars per pane tagged with the load generation they belong to.
type SeriesMap = HashMap<PaneId, (u64, Arc<Vec<Bar>>)>;

struct Shared {
    provider: Provider,
    /// Authoritative bars per chart pane (history, paging and live ticks all merge here),
    /// tagged with the pane's load generation.
    series: std::sync::Mutex<SeriesMap>,
    /// Counts each chart pane's reloads for a changed data source, up once as one starts and again
    /// when it's done (odd while it runs), so a page of older bars that spans one is dropped.
    sources: std::sync::Mutex<HashMap<PaneId, u64>>,
    #[cfg(not(target_arch = "wasm32"))]
    cache: std::sync::Mutex<Option<BarCache>>,
    out: mpsc::Sender<Response>,
    ctx: egui::Context,
}

impl Shared {
    fn send(&self, r: Response) {
        let _ = self.out.send(r);
        self.ctx.request_repaint();
    }
}

/// Where saved files live. In the browser this is the key prefix in `localStorage` (see
/// [`crate::storage`]). The first call moves files saved under the app's old name, terminal-rs,
/// to the new one ([`crate::storage::migrate`]).
pub fn data_dir() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        // Unit tests never read, write or move the real folder.
        if cfg!(test) {
            return std::env::temp_dir().join(format!("tr-test-data-{}", std::process::id()));
        }
        if cfg!(target_arch = "wasm32") {
            PathBuf::new()
        } else {
            // Keep every active BTCUSDT database and log inside this project.
            tr_data::runtime_dir()
        }
    })
    .clone()
}

impl Worker {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn spawn(ctx: egui::Context, provider: Provider) -> anyhow::Result<Self> {
        let dir = data_dir();
        std::fs::create_dir_all(&dir)?;
        let cache =
            BarCache::open(dir.join("bars.sqlite3")).map_err(|e| tracing::warn!("bar cache unavailable: {e:#}")).ok();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .thread_name("tr-worker")
            .build()?;
        let (tx, mut req_rx) = tokio::sync::mpsc::unbounded_channel::<Request>();
        let (out, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            provider,
            series: Default::default(),
            sources: Default::default(),
            cache: std::sync::Mutex::new(cache),
            out,
            ctx,
        });

        // Request dispatcher: every request runs as its own task.
        let s = shared.clone();
        rt.spawn(async move {
            while let Some(req) = req_rx.recv().await {
                let s = s.clone();
                tokio::spawn(async move { handle(&s, req).await });
            }
        });

        Ok(Self { tx, rx, _rt: rt })
    }

    /// The browser worker: tasks on the page's event loop, with no disk cache.
    #[cfg(target_arch = "wasm32")]
    pub fn spawn(ctx: egui::Context, provider: Provider) -> anyhow::Result<Self> {
        let (tx, mut req_rx) = tokio::sync::mpsc::unbounded_channel::<Request>();
        let (out, rx) = mpsc::channel();
        let shared = Arc::new(Shared { provider, series: Default::default(), sources: Default::default(), out, ctx });
        rt::spawn(async move {
            while let Some(req) = req_rx.recv().await {
                let s = shared.clone();
                rt::spawn(async move { handle(&s, req).await });
            }
        });
        Ok(Self { tx, rx })
    }

    pub fn send(&self, req: Request) {
        let _ = self.tx.send(req);
    }
}

#[cfg(not(target_arch = "wasm32"))]
// TODO(web proxy): Senate eFD and the House Clerk don't allow cross-origin requests.
#[cfg(target_arch = "wasm32")]

/// Bars saved by an earlier session, to paint before the network answers.
#[cfg(not(target_arch = "wasm32"))]
fn cached_bars(s: &Shared, symbol: &str, tf: Timeframe, limit: usize) -> Option<Vec<Bar>> {
    let sec = tr_data::security(symbol);
    s.cache.lock().ok().and_then(|c| {
        c.as_ref().and_then(|c| {
            if let Ok(bars) = c.load(&sec.ticker, tf, limit)
                && !bars.is_empty()
            {
                return Some(bars);
            }
            if let Ok(bars) = c.load(symbol, tf, limit)
                && !bars.is_empty()
            {
                return Some(bars);
            }
            let m1_limit = (limit * tf.minutes() as usize).max(limit);
            if let Ok(m1_bars) = c.load(&sec.ticker, Timeframe::M1, m1_limit)
                && !m1_bars.is_empty()
            {
                return Some(tf.resample(&m1_bars));
            }
            if let Ok(m1_bars) = c.load(symbol, Timeframe::M1, m1_limit)
                && !m1_bars.is_empty()
            {
                return Some(tf.resample(&m1_bars));
            }
            c.load(symbol, tf, limit).ok()
        })
    })
}

#[cfg(not(target_arch = "wasm32"))]
fn cache_bars(s: &Shared, symbol: &str, tf: Timeframe, bars: &[Bar]) {
    if let Ok(mut c) = s.cache.lock()
        && let Some(c) = c.as_mut()
    {
        let _ = c.store(symbol, tf, bars);
    }
}

#[cfg(target_arch = "wasm32")]
fn cached_bars(_: &Shared, _: &str, _: Timeframe, _: usize) -> Option<Vec<Bar>> {
    None
}

#[cfg(target_arch = "wasm32")]
fn cache_bars(_: &Shared, _: &str, _: Timeframe, _: &[Bar]) {}

fn overlay(values: &[f64], color: egui::Color32, kind: LineKind) -> Overlay {
    let line = if kind == LineKind::Dots { marker_ref(values) } else { line_ref(values) };
    Overlay { line, color: theme::rgba(color), kind, scale: 1.0 }
}

/// Compute every indicator on `bars`. The `i`-th indicator takes the `i`-th series colour;
/// its signal lines, outer bands and up/down lines take theme roles.
pub fn build_indicators(
    bars: &[Bar],
    tf: Timeframe,
    specs: &[IndicatorSpec],
    palette: &theme::Palette,
) -> Vec<BuiltIndicator> {
    let input = Input::new(bars, tf);
    let colors = palette.series.len();
    specs
        .iter()
        .enumerate()
        .map(|(i, spec)| {
            let main = palette.series[i % colors];
            let mut outputs = spec.compute(&input);
            // Columns first, so lines and markers draw over them.
            outputs.sort_by_key(|o| o.plot != Plot::Hist);
            let overlays = outputs
                .into_iter()
                .map(|o| {
                    let color = match o.tone {
                        Tone::Main => main,
                        Tone::Signal if main == palette.amber => palette.cyan,
                        Tone::Signal => palette.amber,
                        Tone::Dim => main.gamma_multiply(0.6),
                        Tone::Up => palette.up,
                        Tone::Down => palette.down,
                        Tone::Series(k) => palette.series[(i + 1 + k as usize) % colors],
                    };
                    let kind = match o.plot {
                        Plot::Line => LineKind::Line,
                        Plot::Hist => LineKind::Hist,
                        Plot::Dots => LineKind::Dots,
                        Plot::Steps => LineKind::Steps,
                    };
                    (o.name.to_string(), overlay(&o.values, color, kind))
                })
                .collect();
            BuiltIndicator { spec: spec.clone(), overlays }
        })
        .collect()
}

/// Align `other`'s closes to `base` timestamps (last close at or before each bar). The
/// chart rebases the result to the first visible bar every frame.
pub fn align_compare(base: &[Bar], other: &[Bar]) -> Vec<f64> {
    let mut out = vec![f64::NAN; base.len()];
    let mut j = 0;
    for (i, b) in base.iter().enumerate() {
        while j + 1 < other.len() && other[j + 1].ts <= b.ts {
            j += 1;
        }
        if let Some(o) = other.get(j).filter(|o| o.ts <= b.ts) {
            out[i] = o.close;
        }
    }
    out
}

fn default_limit(tf: Timeframe) -> usize {
    match tf {
        Timeframe::CustomDaily => 5_000,
        Timeframe::H1 => 5_000,
        Timeframe::M1 => 5_000,
        Timeframe::M2 | Timeframe::M3 | Timeframe::M4 | Timeframe::M5 => 5_000,
        Timeframe::M6 | Timeframe::M7 | Timeframe::M8 | Timeframe::M9 => 5_000,
        Timeframe::M14
        | Timeframe::M19
        | Timeframe::M29
        | Timeframe::M44
        | Timeframe::M49
        | Timeframe::M59
        | Timeframe::H6 => 5_000,
        _ => 5_000,
    }
}

/// Bars requested on first load; `TR_HISTORY_LIMIT` overrides (e.g. 1000000 with sample data).
pub fn initial_limit(tf: Timeframe) -> usize {
    std::env::var("TR_HISTORY_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| default_limit(tf))
}

async fn handle(s: &Arc<Shared>, req: Request) {
    match req {
        Request::History { pane, generation, symbol, tf, limit, live_updates } => {
            if !claim_series(s, pane, generation) {
                return; // a newer load for this pane is already running
            }
            // Paint from the disk cache immediately, then refresh from the network.
            if let Some(bars) = cached_bars(s, &symbol, tf, limit).filter(|b| !b.is_empty()) {
                let bars = Arc::new(bars);
                let gpu = build_gpu(bars.clone()).await;
                s.send(Response::History {
                    pane,
                    generation,
                    symbol: symbol.clone(),
                    tf,
                    bars,
                    gpu: Some(gpu),
                    prepended: 0,
                    from_cache: true,
                    exhausted: false,
                    full: false,
                    live: false,
                });
            }
            match s.provider.history(&symbol, tf, None, limit).await {
                Ok(bars) if !bars.is_empty() => {
                    loaded(s, pane, generation, symbol, tf, limit, live_updates, bars).await
                }
                Ok(_) => s.send(Response::HistoryError { pane, generation, error: format!("no data for {symbol}") }),
                Err(e) => {
                    s.send(Response::HistoryError { pane, generation, error: format!("{e:#}") });
                    if tr_data::is_perp(&symbol) {
                        retry_perp(s.clone(), pane, generation, symbol, tf, limit, live_updates);
                    }
                }
            }
        }
        Request::MoreHistory { pane, generation, symbol, tf, existing, limit } => {
            // Page from the worker's copy (it may hold newer live bars than the UI's).
            let base = current_series(s, pane, generation).filter(|b| !b.is_empty()).unwrap_or(existing);
            let Some(first) = base.first().copied() else { return };
            // A page that overlaps a reload for another source is dropped. The reload answers the
            // pane, and the chart pages again from the new source.
            let source = source_switches(s, pane);
            if source % 2 == 1 {
                return;
            }
            match s.provider.history(&symbol, tf, Some(first.ts), limit).await {
                Ok(older) => {
                    let older: Vec<Bar> = older.into_iter().filter(|b| b.ts < first.ts).collect();
                    let prepended = older.len();
                    let bars = {
                        let mut map = s.series.lock().expect("series lock");
                        let Some((g, cur)) = map.get_mut(&pane).filter(|(g, _)| *g == generation) else { return };
                        let _ = g;
                        if source_switches(s, pane) != source {
                            return;
                        }
                        let mut merged = older;
                        merged.extend_from_slice(cur);
                        *cur = Arc::new(merged);
                        cur.clone()
                    };
                    let gpu = build_gpu(bars.clone()).await;
                    s.send(Response::History {
                        pane,
                        generation,
                        symbol,
                        tf,
                        bars,
                        gpu: Some(gpu),
                        prepended,
                        from_cache: false,
                        exhausted: prepended == 0,
                        full: false,
                        live: false,
                    });
                }
                Err(e) if source_switches(s, pane) == source => {
                    s.send(Response::HistoryError { pane, generation, error: format!("{e:#}") })
                }
                Err(_) => {}
            }
        }
        Request::Indicators { pane, generation, indicator_gen, bars, tf, specs, palette } => {
            let built = rt::blocking(move || build_indicators(&bars, tf, &specs, &palette)).await.unwrap_or_default();
            s.send(Response::Indicators { pane, generation, indicator_gen, built });
        }
        Request::Compare { pane, generation, symbol, tf, base } => {
            let limit = base.len().max(100);
            match s.provider.history(&symbol, tf, None, limit).await {
                Ok(other) => {
                    let line = rt::blocking(move || line_ref(&align_compare(&base, &other))).await;
                    if let Some(line) = line {
                        s.send(Response::Compare { pane, generation, symbol, line });
                    }
                }
                Err(e) => s.send(Response::Status(format!("compare {symbol}: {e:#}"))),
            }
        }
        Request::Quotes(symbols) => match s.provider.quotes(&symbols).await {
            Ok(quotes) => s.send(Response::Quotes { asked: symbols, quotes }),
            Err(e) => {
                s.send(Response::Status(format!("quotes: {e:#}")));
                s.send(Response::Quotes { asked: symbols, quotes: Vec::new() });
            }
        },
        Request::Latest | Request::Alerts => {}
        Request::LiveFills => {
            let result = async {
                let client = tr_data::BybitClient::new();
                let anchor_ms = (chrono::Utc::now().timestamp_millis() / (4 * 60 * 1_000)) * (4 * 60 * 1_000) - 1;
                let fills = client.fetch_execution_fills(anchor_ms - 24 * 60 * 60 * 1_000, anchor_ms).await?;
                let fills: Vec<tr_strategy::LiveExecutionFill> = fills
                    .into_iter()
                    .map(|f| tr_strategy::LiveExecutionFill {
                        exec_id: f.exec_id,
                        order_id: f.order_id,
                        ts_ms: f.ts_ms,
                        side: f.side,
                        price: f.price,
                        qty: f.qty,
                        fee: f.fee,
                        is_maker: f.is_maker,
                    })
                    .collect();
                tr_strategy::save_live_execution_fills(&data_dir(), &fills)?;
                let risk = client.fetch_position_risk().await?.map(|p| tr_strategy::LivePositionRisk {
                    side: p.side,
                    size: p.size,
                    entry_price: p.entry_price,
                    stop_loss: p.stop_loss,
                    take_profit: p.take_profit,
                });
                tr_strategy::save_live_position_risk(&data_dir(), risk.as_ref())?;
                tr_strategy::load_live_execution_fills(&data_dir(), anchor_ms)
            }
            .await
            .map_err(|e| format!("{e:#}"));
            s.send(Response::LiveFills(result));
        }
        Request::Forget(pane) => {
            s.series.lock().expect("series lock").remove(&pane);
        }
        Request::PerpMarkets => {
            let perps = s.provider.perp_markets().await.map_err(|e| format!("{e:#}"));
            s.send(Response::PerpMarkets(perps));
        }
        Request::YieldCurves => match s.provider.yield_curves().await {
            Ok(c) => s.send(Response::Curves(Box::new(c))),
            Err(e) => s.send(Response::Status(format!("yield curve: {e:#}"))),
        },
        Request::Portfolio(creds) => {
            let result = match creds {
                None => {
                    let snap = tr_strategy::load_paper_account_snapshot(&data_dir()).unwrap_or_else(|e| {
                        tracing::warn!("Paper state restore failed; retaining defaults: {e:#}");
                        tr_strategy::PaperAccountSnapshot::default()
                    });
                    let live_price = s
                        .provider
                        .quotes(&[tr_data::BYBIT_SYMBOL.to_string()])
                        .await
                        .ok()
                        .and_then(|quotes| {
                            quotes.into_iter().find(|q| q.symbol.eq_ignore_ascii_case(tr_data::BYBIT_SYMBOL))
                        })
                        .map(|q| q.last);
                    // Perpetuals are margined futures: account equity is free cash plus
                    // released margin plus unrealised P&L, never the BTC notional.  Reject
                    // an obviously non-BTC fallback quote so stale equity/sample data cannot
                    // manufacture a multi-hundred-dollar loss in the paper account.
                    let live_price = live_price.filter(|p| *p > 1_000.0 && p.is_finite());
                    let position_price = |p: &tr_strategy::model::PaperPosition| live_price.unwrap_or(p.entry_price);
                    let margin: f64 = snap
                        .positions
                        .values()
                        .filter(|p| p.strategy_snapshot.is_some())
                        .map(|p| p.qty * p.entry_price / tr_data::ISOLATED_LEVERAGE as f64)
                        .sum();
                    let unrealised: f64 = snap
                        .positions
                        .values()
                        .map(|p| {
                            let signed = p.strategy_snapshot.as_ref().is_some_and(|s| {
                                matches!(s.params.direction, tr_strategy::model::TradeDirection::Short)
                            });
                            let delta = position_price(p) - p.entry_price;
                            if signed { -p.qty * delta } else { p.qty * delta }
                        })
                        .sum();
                    let has_perp_position = snap.positions.values().any(|p| p.strategy_snapshot.is_some());
                    let pos_val: f64 = snap.positions.values().map(|p| p.qty * position_price(p)).sum();
                    let cash = if has_perp_position { snap.paper_balance + margin } else { snap.paper_balance };
                    let mut pf = tr_broker::Portfolio {
                        fetched: Some(chrono::Utc::now()),
                        demo: true,
                        simulated: true,
                        ..Default::default()
                    };
                    let live_cash = cash;
                    let acct = tr_broker::Account {
                        id: "bybit-btc-paper-01".into(),
                        name: "Bybit BTCUSDT Paper".into(),
                        number: "bybit-btc-paper-01".into(),
                        institution: "Bybit UTA".into(),
                        currency: "USD".into(),
                        total: Some(if has_perp_position { live_cash + unrealised } else { live_cash + pos_val }),
                        cash: Some(live_cash),
                        buying_power: Some(live_cash * tr_data::ISOLATED_LEVERAGE as f64),
                        kind: "Unified Trading Account".into(),
                        status: "open".into(),
                        is_paper: true,
                        synced: Some(chrono::Utc::now()),
                        connection_id: String::new(),
                    };
                    pf.accounts.push(acct);
                    for p in snap.positions.values() {
                        pf.positions.push(tr_broker::Position {
                            account_id: "bybit-btc-paper-01".into(),
                            symbol: p.symbol.clone(),
                            description: format!("{} Bybit linear perpetual", p.symbol),
                            kind: if p.strategy_snapshot.is_some() {
                                tr_broker::InstrumentKind::Future
                            } else {
                                tr_broker::InstrumentKind::Crypto
                            },
                            units: if p.strategy_snapshot.as_ref().is_some_and(|s| {
                                matches!(s.params.direction, tr_strategy::model::TradeDirection::Short)
                            }) {
                                -p.qty
                            } else {
                                p.qty
                            },
                            price: Some(position_price(p)),
                            cost_basis: Some(p.entry_price),
                            multiplier: 1.0,
                            currency: "USD".into(),
                            cash_equivalent: false,
                            underlying: None,
                            market: None,
                        });
                    }
                    Ok(pf)
                }
                Some(c) => match tr_broker::BrokerClient::new(c) {
                    Ok(client) => client.portfolio().await,
                    Err(e) => Err(e),
                },
            };
            s.send(Response::Portfolio(result.map(Box::new).map_err(|e| format!("{e:#}"))));
        }
        Request::BrokerRegister { creds, user_id } => {
            let result = match tr_broker::BrokerClient::new(creds) {
                Ok(client) => client.register_user(&user_id).await,
                Err(e) => Err(e),
            };
            s.send(Response::BrokerRegistered(result.map_err(|e| format!("{e:#}"))));
        }
        Request::BrokerPortal { creds, dark, reconnect } => {
            let result = match tr_broker::BrokerClient::new(creds) {
                Ok(client) => client.connection_portal_url(dark, reconnect.as_deref()).await,
                Err(e) => Err(e),
            };
            s.send(Response::BrokerPortal(result.map_err(|e| format!("{e:#}"))));
        }
        Request::BrokerDisconnect { creds, id } => {
            let result = match tr_broker::BrokerClient::new(creds) {
                Ok(client) => client.delete_connection(&id).await,
                Err(e) => Err(e),
            };
            s.send(Response::BrokerDisconnected(result.map(|()| id).map_err(|e| format!("{e:#}"))));
        }
        Request::Options { pane, symbol, expiration } => {
            let chain = s.provider.options(&symbol, expiration).await.map(Box::new).map_err(|e| format!("{e:#}"));
            s.send(Response::Options { pane, symbol, chain });
        }
        Request::News { pane, symbol } => {
            let items = s.provider.news(symbol.as_deref()).await.map_err(|e| format!("{e:#}"));
            s.send(Response::News { pane, symbol, items });
        }
        Request::Trades { pane, symbol } => {
            let trades = s.provider.trades(&symbol, 40).await.map_err(|e| format!("{e:#}"));
            s.send(Response::Trades { pane, symbol, trades });
        }
        Request::OrderBook { pane, symbol, depth, ask } => {
            let book = s.provider.order_book(&symbol, depth).await.map_err(|e| format!("{e:#}"));
            s.send(Response::OrderBook { pane, symbol, ask, book });
        }
        Request::Search(query) => {
            let hits = s.provider.search(&query).await.unwrap_or_default();
            s.send(Response::SearchHits { query, hits });
        }
        Request::Trade(t) => s.send(Response::Trade(Box::new(trade(t).await))),
        Request::SyncPaperTrading => {
            let dir = data_dir();
            let state_file = dir.join("state.sqlite3");
            if state_file.exists() {
                match tr_strategy::load_paper_account_snapshot(&dir) {
                    Ok(snap) => {
                        let live_price = s
                            .provider
                            .quotes(&[tr_data::BYBIT_SYMBOL.to_string()])
                            .await
                            .ok()
                            .and_then(|quotes| {
                                quotes.into_iter().find(|q| q.symbol.eq_ignore_ascii_case(tr_data::BYBIT_SYMBOL))
                            })
                            .map(|q| q.last);
                        let position_price =
                            |p: &tr_strategy::model::PaperPosition| live_price.unwrap_or(p.entry_price);
                        let pos_val: f64 = snap.positions.values().map(|p| p.qty * position_price(p)).sum();
                        let margin: f64 = snap
                            .positions
                            .values()
                            .filter(|p| p.strategy_snapshot.is_some())
                            .map(|p| p.qty * p.entry_price / tr_data::ISOLATED_LEVERAGE as f64)
                            .sum();
                        let unrealised: f64 = snap
                            .positions
                            .values()
                            .map(|p| {
                                let delta = position_price(p) - p.entry_price;
                                if p.strategy_snapshot.as_ref().is_some_and(|s| {
                                    matches!(s.params.direction, tr_strategy::model::TradeDirection::Short)
                                }) {
                                    -p.qty * delta
                                } else {
                                    p.qty * delta
                                }
                            })
                            .sum();
                        let has_perp = snap.positions.values().any(|p| p.strategy_snapshot.is_some());
                        let account_cash = if has_perp { snap.paper_balance + margin } else { snap.paper_balance };
                        let funds = tr_data::PaperFunds {
                            acc_id: "bybit-btc-paper-01".to_string(),
                            trd_env: 0,
                            total_assets: if has_perp { account_cash + unrealised } else { account_cash + pos_val },
                            cash: account_cash,
                            power: snap.paper_balance,
                            market_val: pos_val,
                            currency: "USD".to_string(),
                        };
                        let positions: Vec<tr_data::PaperPosition> = snap
                            .positions
                            .values()
                            .map(|p| {
                                let px = position_price(p);
                                tr_data::PaperPosition {
                                    position_id: format!("bybit-paper-pos-{}", p.symbol),
                                    symbol: p.symbol.clone(),
                                    name: p.symbol.clone(),
                                    qty: p.qty,
                                    can_sell_qty: p.qty,
                                    price: px,
                                    cost_price: p.entry_price,
                                    val: p.qty * px,
                                    pl_val: if p.strategy_snapshot.as_ref().is_some_and(|s| {
                                        matches!(s.params.direction, tr_strategy::model::TradeDirection::Short)
                                    }) {
                                        (p.entry_price - px) * p.qty
                                    } else {
                                        (px - p.entry_price) * p.qty
                                    },
                                }
                            })
                            .collect();
                        // The autonomous paper engine persists completed trades in
                        // `paper_state`; expose those fills to the brokerage tabs as
                        // durable paper orders so Orders and Activity are not limited
                        // to the separate demo-book history.
                        let mut orders = Vec::with_capacity(snap.trade_history.len() * 2);
                        for (idx, trade) in snap.trade_history.iter().enumerate() {
                            let short = trade.strategy_snapshot.as_ref().is_some_and(|s| {
                                matches!(s.params.direction, tr_strategy::model::TradeDirection::Short)
                            });
                            let entry_ts = chrono::DateTime::parse_from_rfc3339(&trade.entry_time)
                                .map(|t| t.timestamp())
                                .unwrap_or(0);
                            let exit_ts = chrono::DateTime::parse_from_rfc3339(&trade.exit_time)
                                .map(|t| t.timestamp())
                                .unwrap_or(entry_ts);
                            orders.push(tr_data::PaperOrder {
                                order_id: format!("paper-trade-{idx}-{}", if short { "short" } else { "buy" }),
                                symbol: tr_data::BYBIT_SYMBOL.into(),
                                name: "BTCUSDT Perpetual".into(),
                                side: if short { 2 } else { 1 },
                                order_type: 1,
                                order_status: 11,
                                qty: trade.qty,
                                price: trade.entry_price,
                                fill_qty: trade.qty,
                                fill_avg_price: trade.entry_price,
                                cash_flow: -(trade.entry_price * trade.qty / tr_data::ISOLATED_LEVERAGE as f64
                                    + tr_data::calculate_bybit_execution_fee(trade.entry_price * trade.qty, false)),
                                fee: tr_data::calculate_bybit_execution_fee(trade.entry_price * trade.qty, false),
                                create_timestamp: entry_ts,
                                update_timestamp: entry_ts,
                            });
                            orders.push(tr_data::PaperOrder {
                                order_id: format!("paper-trade-{idx}-{}", if short { "cover" } else { "sell" }),
                                symbol: tr_data::BYBIT_SYMBOL.into(),
                                name: format!("BTCUSDT Perpetual ({})", trade.reason),
                                side: if short { 1 } else { 2 },
                                order_type: 1,
                                order_status: 11,
                                qty: trade.qty,
                                price: trade.exit_price,
                                fill_qty: trade.qty,
                                fill_avg_price: trade.exit_price,
                                cash_flow: trade.entry_price * trade.qty / tr_data::ISOLATED_LEVERAGE as f64
                                    + trade.gross_pnl
                                    - tr_data::calculate_bybit_execution_fee(trade.exit_price * trade.qty, false),
                                fee: tr_data::calculate_bybit_execution_fee(trade.exit_price * trade.qty, false),
                                create_timestamp: exit_ts,
                                update_timestamp: exit_ts,
                            });
                        }
                        s.send(Response::PaperTradingSynced(Ok((funds, positions, orders))));
                    }
                    Err(e) => {
                        s.send(Response::PaperTradingSynced(Err(format!("{e:#}"))));
                    }
                }
            }
        }
    }
}

async fn trade(t: TradeRequest) -> TradeResponse {
    let err = |e: anyhow::Error| format!("{e:#}");
    let client = |creds| tr_broker::BrokerClient::new(creds).map_err(err);
    match t {
        TradeRequest::Preview { creds, req, ticket } => {
            let result = match client(creds) {
                Ok(c) => c.order_impact(&req).await.map(Box::new).map_err(err),
                Err(e) => Err(e),
            };
            TradeResponse::Preview { ticket, result }
        }
        TradeRequest::Place { creds, preview, ticket } => {
            let result = match client(creds) {
                Ok(c) => c.place_previewed(&preview).await.map(|o| o.map(Box::new)),
                Err(e) => Err(tr_broker::trading::PlaceError::NotSent(e)),
            };
            TradeResponse::Placed { ticket, preview, result }
        }
        TradeRequest::Cancel { creds, account, order } => {
            let result = match client(creds) {
                Ok(c) => c.cancel_order(&account, &order).await.map_err(err),
                Err(e) => Err(e),
            };
            TradeResponse::Cancelled { account, order, result }
        }
        TradeRequest::Portal { creds, dark } => TradeResponse::Portal(match client(creds) {
            Ok(c) => c.trading_portal_url(dark).await.map_err(err),
            Err(e) => Err(e),
        }),
        TradeRequest::Capabilities { creds } => TradeResponse::Capabilities(match client(creds) {
            Ok(c) => c.connection_capabilities().await.map_err(|e| {
                let throttle = tr_broker::client::throttle(&e);
                CapsError { message: err(e), throttled: throttle.is_some(), retry_after: throttle.flatten() }
            }),
            Err(message) => Err(CapsError { message, throttled: false, retry_after: None }),
        }),
    }
}

/// Register a load for `generation`; generations only move forward, since request
/// tasks run concurrently and may start out of order.
fn claim_series(s: &Shared, pane: PaneId, generation: u64) -> bool {
    let mut map = s.series.lock().expect("series lock");
    match map.get(&pane) {
        Some((g, _)) if *g > generation => false,
        Some((g, _)) if *g == generation => true,
        _ => {
            map.insert(pane, (generation, Arc::new(Vec::new())));
            true
        }
    }
}

/// Store freshly loaded bars for a pane if `generation` is still the newest.
fn store_series(s: &Shared, pane: PaneId, generation: u64, bars: Arc<Vec<Bar>>) -> bool {
    let mut map = s.series.lock().expect("series lock");
    match map.get(&pane) {
        Some((g, _)) if *g > generation => false,
        _ => {
            map.insert(pane, (generation, bars));
            true
        }
    }
}

fn source_switches(s: &Shared, pane: PaneId) -> u64 {
    s.sources.lock().expect("sources lock").get(&pane).copied().unwrap_or(0)
}

fn current_series(s: &Shared, pane: PaneId, generation: u64) -> Option<Arc<Vec<Bar>>> {
    s.series.lock().expect("series lock").get(&pane).filter(|(g, _)| *g == generation).map(|(_, b)| b.clone())
}

/// Merge the provider's live feed (if any) into the pane's series, publishing at most
/// four updates a second. Stops when the pane reloads, closes or the feed ends.
/// What one live bar did to a series.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Applied {
    changed: bool,
    /// It went in before the latest bar (a feed filling a gap after an outage), so every
    /// series aligned to the bars by index (compare lines) has to be rebuilt.
    inserted: bool,
}

fn apply_live_bar(tf: Timeframe, bars: &mut Vec<Bar>, bar: Bar) -> Applied {
    let (len, last) = (bars.len(), bars.last().map(|b| b.ts));
    let changed = Series::apply_live_for(tf, bars, bar);
    Applied { changed, inserted: bars.len() > len && bars.last().map(|b| b.ts) == last }
}

/// A full load's bars: cache them, show them and start the live feed, unless a newer load for
/// the pane has taken over.
#[allow(clippy::too_many_arguments)]
async fn loaded(
    s: &Arc<Shared>,
    pane: PaneId,
    generation: u64,
    symbol: String,
    tf: Timeframe,
    limit: usize,
    live_updates: bool,
    bars: Vec<Bar>,
) {
    cache_bars(s, &symbol, tf, &bars);
    let exhausted = bars.len() < limit / 2;
    let bars = Arc::new(bars);
    if !store_series(s, pane, generation, bars.clone()) {
        return; // superseded while loading
    }
    let gpu = build_gpu(bars.clone()).await;
    s.send(Response::History {
        pane,
        generation,
        symbol: symbol.clone(),
        tf,
        bars,
        gpu: Some(gpu),
        prepended: 0,
        from_cache: false,
        exhausted,
        full: true,
        live: false,
    });
    if live_updates {
        start_live(s.clone(), pane, generation, symbol, tf, limit);
    }
}

/// A HIP-3 perp has no source but the Terminal server, so nothing else picks up its chart when
/// the server is away. Ask again every [`PERP_RETRY`] while the pane still shows this load; the
/// chart keeps showing the first failure (or its cached bars) until one works.
fn retry_perp(
    s: Arc<Shared>,
    pane: PaneId,
    generation: u64,
    symbol: String,
    tf: Timeframe,
    limit: usize,
    live_updates: bool,
) {
    rt::spawn(async move {
        loop {
            rt::sleep(PERP_RETRY).await;
            if current_series(&s, pane, generation).is_none() {
                return;
            }
            match s.provider.history(&symbol, tf, None, limit).await {
                Ok(bars) if !bars.is_empty() => {
                    return loaded(&s, pane, generation, symbol, tf, limit, live_updates, bars).await;
                }
                Ok(_) => {
                    return s.send(Response::HistoryError { pane, generation, error: format!("no data for {symbol}") });
                }
                Err(e) => tracing::debug!("{symbol} history, still failing: {e:#}"),
            }
        }
    });
}

fn start_live(s: Arc<Shared>, pane: PaneId, generation: u64, symbol: String, tf: Timeframe, limit: usize) {
    let Some(mut feed) = s.provider.live(&symbol, tf) else { return };
    rt::spawn(async move {
        let started = web_time::Instant::now();
        let mut tick = rt::interval(Duration::from_millis(250));
        let mut dirty = false;
        let mut inserted = false;
        let mut needs_full_gpu = false;
        let mut ended = false;
        loop {
            tokio::select! {
                bar = feed.recv() => {
                    let Some(bar) = bar else {
                        ended = true;
                        break;
                    };
                    // Persist the exchange event before it can affect chart state.
                    cache_bars(&s, &symbol, tf, std::slice::from_ref(&bar));
                    let mut map = s.series.lock().expect("series lock");
                    match map.get_mut(&pane) {
                        Some((g, bars)) if *g == generation => {
                            let old_len = bars.len();
                            let a = apply_live_bar(tf, Arc::make_mut(bars), bar);
                            dirty |= a.changed;
                            inserted |= a.inserted;
                            needs_full_gpu |= a.inserted || bars.len() != old_len;
                        }
                        _ => break,
                    }
                }
                _ = tick.tick() => {
                    if !dirty {
                        if current_series(&s, pane, generation).is_none() {
                            break;
                        }
                        continue;
                    }
                    dirty = false;
                    let Some(bars) = current_series(&s, pane, generation) else { break };
                    let gpu = if std::mem::take(&mut needs_full_gpu) {
                        Some(build_gpu(bars.clone()).await)
                    } else {
                        None
                    };
                    s.send(Response::History {
                        pane,
                        generation,
                        symbol: symbol.clone(),
                        tf,
                        bars,
                        gpu,
                        prepended: 0,
                        from_cache: false,
                        exhausted: false,
                        full: false,
                        // A bar slotted into a gap shifts everything after it: send it as a
                        // refresh so the chart rebuilds its compare line and indicators.
                        live: !std::mem::take(&mut inserted),
                    });
                }
            }
        }
        tracing::debug!("live feed for pane {pane} ({symbol}) stopped");
        // A provider ends a feed the pane still shows when the chart's source changes (the Terminal
        // server went away or came back): reload the chart from wherever its data comes from now.
        if ended {
            rt::sleep(RELOAD_AFTER_FEED_ENDS.saturating_sub(started.elapsed())).await;
            if current_series(&s, pane, generation).is_some() {
                let switch = || *s.sources.lock().expect("sources lock").entry(pane).or_default() += 1;
                switch();
                handle(&s, Request::History { pane, generation, symbol, tf, limit, live_updates: true }).await;
                switch();
            }
        }
    });
}

fn cached_bars(s: &Shared, symbol: &str, tf: Timeframe, limit: usize) -> Option<Vec<Bar>> {
    s.cache.lock().ok()?.as_ref()?.load(symbol, tf, limit).ok()
}

async fn build_gpu(bars: Arc<Vec<Bar>>) -> SeriesGpu {
    rt::blocking(move || SeriesGpu::build(&bars)).await.expect("pyramid build task")
}

/// Run futures concurrently, at most 6 in flight (keeps data providers happy).
#[cfg(test)]
async fn futures_join<F, T>(futs: impl Iterator<Item = F>) -> Vec<T>
where
    F: std::future::Future<Output = T>,
{
    use futures::StreamExt;
    futures::stream::iter(futs).buffered(6).collect().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bars_filling_a_gap_are_reported_as_inserted() {
        let b = |ts: i64| Bar::new(ts, 1.0, 1.0, 1.0, 1.0, 1.0);
        let mut bars = vec![b(0), b(60), b(240)];
        assert_eq!(apply_live_bar(Timeframe::M1, &mut bars, b(300)), Applied { changed: true, inserted: false });
        assert_eq!(apply_live_bar(Timeframe::M1, &mut bars, b(300)), Applied { changed: false, inserted: false });
        assert_eq!(apply_live_bar(Timeframe::M1, &mut bars, b(120)), Applied { changed: true, inserted: true });
        assert_eq!(
            apply_live_bar(Timeframe::M1, &mut bars, Bar::new(60, 1.0, 2.0, 1.0, 2.0, 1.0)),
            Applied { changed: true, inserted: false }
        );
        assert_eq!(bars.iter().map(|x| x.ts).collect::<Vec<_>>(), [0, 60, 120, 240, 300]);
    }

    #[test]
    fn compare_alignment_carries_last_close() {
        let base: Vec<Bar> = (0..5).map(|i| Bar::new(i * 10, 100.0, 100.0, 100.0, 100.0 + i as f64, 1.0)).collect();
        let other: Vec<Bar> = vec![Bar::new(5, 0.0, 0.0, 0.0, 50.0, 1.0), Bar::new(25, 0.0, 0.0, 0.0, 55.0, 1.0)];
        let a = align_compare(&base, &other);
        assert!(a[0].is_nan());
        assert_eq!(&a[1..], &[50.0, 50.0, 55.0, 55.0]);
    }

    #[test]
    fn indicators_build_expected_overlays() {
        let bars = tr_core::sample::generate("X", Timeframe::M1, 300, 1_790_000_000);
        let palette = crate::themes::terminal_light().palette(theme::DEFAULT_ACCENT);
        let specs: Vec<IndicatorSpec> =
            ["BB", "MACD", "VWAP", "PSAR", "PIVOT"].iter().map(|c| IndicatorSpec::new(c, &[]).unwrap()).collect();
        let built = build_indicators(&bars, Timeframe::M1, &specs, &palette);
        assert_eq!(built[0].overlays.len(), 3);
        // The histogram draws first, under the MACD and signal lines.
        assert_eq!(built[1].overlays[0].1.kind, LineKind::Hist);
        assert_ne!(built[1].overlays[2].1.color, built[1].overlays[1].1.color, "signal stands out from MACD");
        assert_eq!(built[2].overlays.len(), 1);
        assert!(built[3].overlays.iter().all(|(_, o)| o.kind == LineKind::Dots));
        assert_eq!(built[3].overlays[0].1.color, theme::rgba(palette.up));
        // Every pair of bars holding a marker keeps one when zoomed out.
        let up = &built[3].overlays[0].1.line.pyramid;
        let pairs = up.data[..up.offsets[1]].chunks(2).filter(|c| c.iter().any(|p| p[1].is_finite())).count();
        assert_eq!(up.data[up.offsets[1]..up.offsets[2]].iter().filter(|p| p[1].is_finite()).count(), pairs);
        assert!(built[4].overlays.iter().all(|(_, o)| o.kind == LineKind::Steps));
    }

    #[test]
    fn series_generations_only_move_forward() {
        let (out, _rx) = mpsc::channel();
        let s = Shared {
            provider: std::sync::Arc::new(tr_data::sample::SampleProvider::at(0, 10)),
            series: Default::default(),
            sources: Default::default(),
            cache: std::sync::Mutex::new(None),
            out,
            ctx: egui::Context::default(),
        };
        // The newer load's task starts first; the older one must not take over.
        assert!(claim_series(&s, 1, 2));
        assert!(!claim_series(&s, 1, 1));
        assert!(!store_series(&s, 1, 1, Arc::new(vec![])));
        assert!(store_series(&s, 1, 2, Arc::new(vec![Bar::new(0, 1.0, 1.0, 1.0, 1.0, 1.0)])));
        assert_eq!(current_series(&s, 1, 2).unwrap().len(), 1);
        assert!(current_series(&s, 1, 1).is_none());
    }

    /// Bars whose close counts the loads. Reloads wait for `reload`, and older pages for `page`.
    /// The first chart's live feed ends at once, the way `RemoteMarkets` ends one when the chart's
    /// source changes.
    #[derive(Default)]
    struct SourceChanges {
        loads: std::sync::atomic::AtomicUsize,
        open: std::sync::Mutex<Vec<tokio::sync::mpsc::Sender<Bar>>>,
        reload: tokio::sync::Notify,
        page: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl tr_data::MarketData for SourceChanges {
        fn name(&self) -> &str {
            "test"
        }

        async fn history(&self, _: &str, _: Timeframe, end: Option<i64>, _: usize) -> anyhow::Result<Vec<Bar>> {
            if end.is_some() {
                self.page.notified().await;
                return Ok(vec![Bar::new(-60, 1.0, 1.0, 1.0, 1.0, 1.0)]);
            }
            let n = self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if n > 1 {
                self.reload.notified().await;
            }
            Ok(vec![Bar::new(0, 1.0, 1.0, 1.0, n as f64, 1.0)])
        }

        fn live(&self, _: &str, _: Timeframe) -> Option<tr_data::LiveFeed> {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            if self.loads.load(std::sync::atomic::Ordering::SeqCst) > 1 {
                self.open.lock().unwrap().push(tx);
            }
            Some(rx)
        }
    }

    /// A server that's down for the first `down` history requests.
    struct ServerBack {
        down: usize,
        loads: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl tr_data::MarketData for ServerBack {
        fn name(&self) -> &str {
            "server"
        }

        async fn history(&self, _: &str, _: Timeframe, _: Option<i64>, _: usize) -> anyhow::Result<Vec<Bar>> {
            let n = self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            anyhow::ensure!(n > self.down, "the Terminal server is not reachable");
            Ok(vec![Bar::new(0, 1.0, 1.0, 1.0, 7.0, 1.0)])
        }
    }

    /// A perp has no other source, so a chart whose first load failed keeps asking while it
    /// shows the perp, and loads once the server answers. It stops once the pane moves on.
    fn worker_on(provider: tr_data::Provider) -> (Arc<Shared>, mpsc::Receiver<Response>) {
        let (out, rx) = mpsc::channel();
        let s = Shared {
            provider,
            series: Default::default(),
            sources: Default::default(),
            cache: std::sync::Mutex::new(None),
            out,
            ctx: egui::Context::default(),
        };
        (Arc::new(s), rx)
    }

    #[tokio::test]
    async fn perp_charts_retry_until_the_server_answers() {
        let provider = Arc::new(ServerBack { down: 2, loads: Default::default() });
        let (s, rx) = worker_on(provider.clone());
        let load = |symbol: &str| Request::History {
            pane: 1,
            generation: 1,
            symbol: symbol.into(),
            tf: Timeframe::M1,
            limit: 10,
            live_updates: false,
        };
        handle(&s, load("xyz:AAPL")).await;
        let t0 = std::time::Instant::now();
        let mut errors = 0;
        let bars = loop {
            assert!(t0.elapsed() < Duration::from_secs(10), "no retry after {errors} errors");
            match rx.try_recv() {
                Ok(Response::HistoryError { .. }) => errors += 1,
                Ok(Response::History { bars, full: true, .. }) => break bars,
                Ok(_) => {}
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        assert_eq!((errors, bars.last().map(|b| b.close)), (1, Some(7.0)), "one error shown, then the bars");
        assert_eq!(provider.loads.load(std::sync::atomic::Ordering::SeqCst), 3);
        // A chart the user moved on from isn't retried.
        let provider = Arc::new(ServerBack { down: usize::MAX, loads: Default::default() });
        let (s, _rx) = worker_on(provider.clone());
        handle(&s, load("xyz:AAPL")).await;
        assert!(claim_series(&s, 1, 2), "the pane loads something else");
        tokio::time::sleep(PERP_RETRY * 3).await;
        assert_eq!(provider.loads.load(std::sync::atomic::Ordering::SeqCst), 1, "no retries for an old load");
    }

    /// A worker on `SourceChanges` with pane 1 loading `BTCUSD Curncy`, and its responses.
    async fn switching_chart() -> (Arc<Shared>, mpsc::Receiver<Response>, Arc<SourceChanges>) {
        let (out, rx) = mpsc::channel();
        let provider = Arc::new(SourceChanges::default());
        let s = Arc::new(Shared {
            provider: provider.clone(),
            series: Default::default(),
            sources: Default::default(),
            cache: std::sync::Mutex::new(None),
            out,
            ctx: egui::Context::default(),
        });
        let symbol = "BTCUSD Curncy".to_string();
        handle(
            &s,
            Request::History { pane: 1, generation: 1, symbol, tf: Timeframe::M1, limit: 10, live_updates: true },
        )
        .await;
        (s, rx, provider)
    }

    /// The last close of each chart update, until there are `n`.
    async fn closes(rx: &mpsc::Receiver<Response>, n: usize) -> Vec<f64> {
        let t0 = std::time::Instant::now();
        let mut closes = Vec::new();
        while closes.len() < n {
            assert!(t0.elapsed() < Duration::from_secs(15), "no reload: {closes:?}");
            match rx.try_recv() {
                Ok(Response::History { generation: 1, bars, .. }) => closes.push(bars.last().unwrap().close),
                Ok(_) => {}
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        closes
    }

    #[tokio::test]
    async fn charts_reload_when_the_provider_ends_their_live_feed() {
        let t0 = std::time::Instant::now();
        let (_s, rx, provider) = switching_chart().await;
        provider.reload.notify_one();
        assert_eq!(closes(&rx, 2).await, [1.0, 2.0], "the reload replaced the chart");
        assert!(t0.elapsed() >= RELOAD_AFTER_FEED_ENDS, "not before the pause");
        assert_eq!(provider.loads.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn pages_that_overlap_a_source_switch_are_dropped() {
        let (s, rx, provider) = switching_chart().await;
        let more = || Request::MoreHistory {
            pane: 1,
            generation: 1,
            symbol: "BTCUSD Curncy".into(),
            tf: Timeframe::M1,
            existing: Arc::new(Vec::new()),
            limit: 10,
        };
        // One page starts before the switch, and its bars arrive after it.
        let before = tokio::spawn({
            let (s, req) = (s.clone(), more());
            async move { handle(&s, req).await }
        });
        let t0 = std::time::Instant::now();
        while source_switches(&s, 1) != 1 {
            assert!(t0.elapsed() < Duration::from_secs(15), "no reload");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Another starts while the chart reloads, and gives up at once.
        let during = tokio::time::timeout(Duration::from_secs(1), handle(&s, more())).await;
        assert!(during.is_ok(), "a page started during the reload went ahead");
        provider.reload.notify_one();
        assert_eq!(closes(&rx, 2).await, [1.0, 2.0]);
        provider.page.notify_one();
        before.await.unwrap();
        let ts: Vec<i64> = current_series(&s, 1, 1).unwrap().iter().map(|b| b.ts).collect();
        assert_eq!(ts, [0], "the old source's page joined the new source's bars");
        assert!(rx.try_iter().all(|r| !matches!(r, Response::History { prepended: 1.., .. })));
    }

    #[test]
    fn join_all_runs_everything() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let out = rt.block_on(futures_join((0..20).map(|i| async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            i * 2
        })));
        assert_eq!(out, (0..20).map(|i| i * 2).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn paper_portfolio_and_sync_use_snapshot_without_spawning_mds() {
        let dir = data_dir();
        let _ = std::fs::create_dir_all(&dir);
        let state_file = dir.join("state.sqlite3");
        let _ = std::fs::remove_file(&state_file);

        let (s, rx) = worker_on(Arc::new(tr_data::sample::SampleProvider::at(0, 10)));

        // 1. Missing state file: Portfolio(None) returns $100 default; SyncPaperTrading is a no-op.
        handle(&s, Request::Portfolio(None)).await;
        match rx.try_recv().unwrap() {
            Response::Portfolio(Ok(pf)) => {
                assert_eq!(pf.accounts.len(), 1);
                assert_eq!(pf.accounts[0].cash, Some(tr_strategy::DEFAULT_TESTING_BALANCE));
                assert!(pf.positions.is_empty());
            }
            _ => panic!("unexpected Portfolio response"),
        }
        handle(&s, Request::SyncPaperTrading).await;
        assert!(rx.try_recv().is_err());

        // 2. Valid persisted state file (created outside Tokio runtime so no MDS task is spawned):
        // both Portfolio(None) and SyncPaperTrading return persisted balances/positions.
        let dir_for_seed = dir.clone();
        std::thread::spawn(move || {
            let mut bot = tr_strategy::PaperTradingBot::new(dir_for_seed);
            bot.paper_balance = 63.25;
            bot.positions.insert(
                tr_data::BYBIT_SYMBOL.to_string(),
                tr_strategy::model::PaperPosition {
                    symbol: tr_data::BYBIT_SYMBOL.to_string(),
                    qty: 0.25,
                    entry_price: 120.0,
                    entry_time: "2026-12-01T00:00:00Z".to_string(),
                    peak_price: 124.0,
                    trailing_armed: true,
                    trailing_stop_price: None,
                    strategy_snapshot: None,
                    initial_qty: 0.25,
                    entry_fee: 0.0,
                    exit_stage: 0,
                    last_exit_bar_time: None,
                    realized_gross_pnl: 0.0,
                    realized_costs: 0.0,
                },
            );
            bot.persist_state().unwrap();
        })
        .join()
        .unwrap();

        handle(&s, Request::Portfolio(None)).await;
        match rx.try_recv().unwrap() {
            Response::Portfolio(Ok(pf)) => {
                assert_eq!(pf.accounts[0].cash, Some(63.25));
                assert_eq!(
                    pf.accounts[0].total,
                    Some(
                        pf.accounts[0].cash.unwrap()
                            + pf.positions.iter().map(|p| p.market_value().unwrap()).sum::<f64>()
                    )
                );
                assert_eq!(pf.positions.len(), 1);
                assert_eq!(pf.positions[0].symbol, tr_data::BYBIT_SYMBOL);
                assert_eq!(pf.positions[0].units, 0.25);
            }
            _ => panic!("unexpected Portfolio response"),
        }

        handle(&s, Request::SyncPaperTrading).await;
        match rx.try_recv().unwrap() {
            Response::PaperTradingSynced(Ok((funds, positions, orders))) => {
                assert_eq!(funds.cash, 63.25);
                assert!(funds.market_val > 0.0);
                assert!((funds.total_assets - (funds.cash + funds.market_val)).abs() < 1e-9);
                assert_eq!(positions.len(), 1);
                assert_eq!(positions[0].symbol, tr_data::BYBIT_SYMBOL);
                assert_eq!(positions[0].qty, 0.25);
                assert!(positions[0].price > 0.0);
                assert!(orders.is_empty());
            }
            _ => panic!("unexpected PaperTradingSynced response"),
        }

        // 3. Corrupt state file: Portfolio(None) falls back to defaults; SyncPaperTrading reports Err without clobbering.
        std::fs::write(&state_file, b"{not valid json").unwrap();
        handle(&s, Request::Portfolio(None)).await;
        match rx.try_recv().unwrap() {
            Response::Portfolio(Ok(pf)) => {
                assert_eq!(pf.accounts[0].cash, Some(tr_strategy::DEFAULT_TESTING_BALANCE));
                assert!(pf.positions.is_empty());
            }
            _ => panic!("unexpected Portfolio response"),
        }
        handle(&s, Request::SyncPaperTrading).await;
        match rx.try_recv().unwrap() {
            Response::PaperTradingSynced(Err(msg)) => assert!(!msg.is_empty()),
            _ => panic!("unexpected PaperTradingSynced response"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
