//! The native Bybit BTCUSDT perpetual market-data provider.
//!
//! This is the only desktop market source used by the trading application.
//! REST is limited to recovery/backfill; live klines, BBO, funding, and trade
//! events come from the persisted Bybit WebSocket path.

use anyhow::{Result, bail};
use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::Mutex;
use tr_core::{AssetClass, Bar, Timeframe};

use crate::bybit::{BYBIT_SYMBOL, BybitClient, BybitWsEvent};
use crate::{BarCache, LiveFeed, MarketData, NewsItem, OptionChain, OrderBook, Quote, SearchHit, YieldCurves, clip};

pub const DEFAULT_BTC_WATCHLIST: [&str; 1] = [BYBIT_SYMBOL];

fn project_runtime_dir() -> PathBuf {
    crate::runtime_dir()
}

fn is_bybit_btc_symbol(symbol: &str) -> bool {
    let compact: String = symbol.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_uppercase();
    matches!(compact.as_str(), "BTCUSDT" | "BTCUSDTUSD" | "BTCUSDTCURNCY" | "BTCUSD")
}

pub struct Markets {
    bybit: BybitClient,
    name: String,
    cache_path: PathBuf,
    cache: Mutex<Option<BarCache>>,
}

impl Markets {
    pub fn new() -> Result<Self> {
        let dir = project_runtime_dir();
        std::fs::create_dir_all(&dir)?;
        let cache_path = dir.join("bars.sqlite3");
        let cache = BarCache::open(&cache_path).ok();
        Ok(Self {
            bybit: BybitClient::new(),
            name: "Bybit BTCUSDT Perpetual (paper-signal mirror)".to_string(),
            cache_path,
            cache: Mutex::new(cache),
        })
    }

    fn cache_store(&self, bars: &[Bar]) {
        if bars.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.cache.lock()
            && let Some(cache) = guard.as_mut()
        {
            let _ = cache.store(BYBIT_SYMBOL, Timeframe::M1, bars);
        }
    }
}

#[async_trait]
impl MarketData for Markets {
    fn name(&self) -> &str {
        &self.name
    }

    async fn history(&self, symbol: &str, tf: Timeframe, end: Option<i64>, limit: usize) -> Result<Vec<Bar>> {
        if !is_bybit_btc_symbol(symbol) {
            bail!("only Bybit BTCUSDT perpetual data is enabled")
        }
        let bars_1m = self.bybit.fetch_trailing_1m_candles().await?;
        self.cache_store(&bars_1m);
        let bars_1m = end.map_or(bars_1m.clone(), |end_ts| bars_1m.into_iter().filter(|b| b.ts <= end_ts).collect());
        Ok(clip(tf.resample(&bars_1m), None, limit))
    }

    async fn quotes(&self, symbols: &[String]) -> Result<Vec<Quote>> {
        let now = chrono::Utc::now().timestamp();
        let mut out = Vec::new();
        for symbol in symbols.iter().filter(|s| is_bybit_btc_symbol(s)) {
            let (last, prev_close) = self.bybit.fetch_24h_quote().await?;
            out.push(Quote { symbol: symbol.clone(), last, prev_close, ts: now, spark: vec![prev_close, last] });
        }
        Ok(out)
    }

    fn live(&self, symbol: &str, tf: Timeframe) -> Option<LiveFeed> {
        if !is_bybit_btc_symbol(symbol) {
            return None;
        }
        let client = self.bybit.clone();
        let cache_path = self.cache_path.clone();
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            // Seed the local resampler so a higher-timeframe candle starts with
            // the complete history already available, then keep replacing the
            // forming aggregate as each Bybit 1m event arrives.
            let mut m1_bars = client.fetch_recent_1m_candles(1_440).await.unwrap_or_default();
            let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(128);
            let reader = client.clone();
            tokio::spawn(async move {
                if let Err(error) = reader.run_public_websocket_persisted(cache_path, event_tx).await {
                    tracing::warn!(%error, "Bybit persisted live feed stopped");
                }
            });
            while let Some(event) = event_rx.recv().await {
                if let BybitWsEvent::Kline(bar) = event {
                    match m1_bars.binary_search_by_key(&bar.ts, |b| b.ts) {
                        Ok(index) => m1_bars[index] = bar,
                        Err(index) => m1_bars.insert(index, bar),
                    }
                    if m1_bars.len() > 1_440 {
                        let drop_count = m1_bars.len() - 1_440;
                        m1_bars.drain(..drop_count);
                    }
                    if let Some(aggregate) = tf.resample(&m1_bars).last().cloned()
                        && tx.send(aggregate).await.is_err()
                    {
                        break;
                    }
                }
            }
        });
        Some(rx)
    }

    async fn search(&self, query: &str) -> Result<Vec<SearchHit>> {
        let q = query.trim().to_ascii_uppercase();
        if q.is_empty() || !BYBIT_SYMBOL.contains(&q) && !"BITCOIN".contains(&q) {
            return Ok(Vec::new());
        }
        Ok(vec![SearchHit {
            key: BYBIT_SYMBOL.to_string(),
            name: "BTCUSDT Bybit linear perpetual".to_string(),
            class: AssetClass::Crypto,
            exchange: Some("Bybit".to_string()),
        }])
    }

    async fn news(&self, symbol: Option<&str>) -> Result<Vec<NewsItem>> {
        if symbol.is_some_and(|s| !is_bybit_btc_symbol(s)) {
            bail!("only BTCUSDT news is enabled")
        }
        Ok(Vec::new())
    }

    async fn options(&self, symbol: &str, _expiration: Option<i64>) -> Result<OptionChain> {
        bail!("options are not supported for BTCUSDT perpetuals: {symbol}")
    }

    async fn order_book(&self, symbol: &str, depth: usize) -> Result<OrderBook> {
        if !is_bybit_btc_symbol(symbol) {
            bail!("only Bybit BTCUSDT perpetual data is enabled")
        }
        let (bid, ask) =
            self.bybit.best_bid_ask().await.ok_or_else(|| anyhow::anyhow!("waiting for Bybit BTCUSDT BBO"))?;
        Ok(OrderBook {
            symbol: BYBIT_SYMBOL.to_string(),
            bids: vec![(bid, 0.0)].into_iter().take(depth.max(1)).collect(),
            asks: vec![(ask, 0.0)].into_iter().take(depth.max(1)).collect(),
            source: "Bybit BTCUSDT BBO".to_string(),
            simulated: false,
        })
    }

    async fn yield_curves(&self) -> Result<YieldCurves> {
        bail!("yield curves are not supported by the BTCUSDT-only runtime")
    }
}

#[cfg(test)]
mod tests {
    use super::project_runtime_dir;

    #[test]
    fn runtime_is_portable_and_absolute() {
        let path = project_runtime_dir();
        assert!(path.is_absolute());
        assert!(path.to_string_lossy().contains("Bybit BTC Long Alpha Momentum Trader") || path.ends_with(".runtime"));
    }
}
