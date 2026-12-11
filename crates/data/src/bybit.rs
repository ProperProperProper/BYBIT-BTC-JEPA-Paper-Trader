//! Bybit v5 client for the single supported BTCUSDT perpetual.
//! Market data is public; authenticated execution mirrors paper signals only.

use crate::BarCache;
pub use crate::cache::FundingEvent;
use anyhow::{Context, Result, bail};
use futures::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use reqwest::Client;
use serde_json::Value;
use sha2::Sha256;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::{Mutex, RwLock};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tr_core::Bar;

pub const BYBIT_SYMBOL: &str = "BTCUSDT";
/// Bybit v5 native linear kline intervals. Non-native strategy intervals are
/// created locally from the persisted 1m feed and are never sent to Bybit.
pub const BYBIT_NATIVE_KLINE_INTERVALS_MINUTES: &[usize] = &[1, 3, 5, 15, 30, 60];
pub const BYBIT_CATEGORY: &str = "linear";
pub const BYBIT_API_BASE: &str = "https://api.bybit.com";
/// The paper engine remains the sole strategy authority; live orders are only
/// submitted as exact mirrors of approved 4m BTCUSDT signals.
pub const PAPER_ONLY: bool = true;
/// Explicitly enabled by the project owner after confirmation. No independent
/// live strategy decision is made outside the paper signal path.
pub const LIVE_MIRROR_ENABLED: bool = false;
/// Current production mode: only the long strategy may open paper positions.
pub const LONG_ONLY: bool = true;
pub const ISOLATED_LEVERAGE: u8 = 11;
/// Baseline historical execution impact used when no timestamp-matched BBO
/// snapshot exists in the persistent market-event cache.
pub const BACKTEST_SLIPPAGE_BPS: f64 = 2.0;
/// Paper and backtest use the same next-candle marketable execution model.
pub const PAPER_SLIPPAGE_BPS: f64 = BACKTEST_SLIPPAGE_BPS;
/// Fraction of available isolated margin committed to one BTCUSDT campaign.
pub const EXECUTION_ALLOCATION: f64 = 0.95;
/// Commission override used by the production replay; zero means use Bybit's
/// configured taker fee for every simulated entry and exit.
pub const EXECUTION_COMMISSION: f64 = 0.0;
/// BTCUSDT perpetual quantity increment used by paper and replay sizing.
pub const EXECUTION_QTY_STEP: f64 = 0.001;
pub const MAX_CONCURRENT_POSITIONS: usize = 1;
pub const MAKER_FEE_RATE: f64 = 0.0002;
pub const TAKER_FEE_RATE: f64 = 0.00055;
pub const BYBIT_PUBLIC_WS: &str = "wss://stream.bybit.com/v5/public/linear";
pub const RECV_WINDOW_MS: u64 = 5_000;
/// Hard research window: the most recent five days of real Bybit BTCUSDT data.
pub const TESTING_WINDOW_SECONDS: i64 = 5 * 24 * 3_600;
pub const TESTING_WINDOW_ONE_MINUTE_BARS: usize = 5 * 24 * 60;
/// Real preceding candles retained only to warm indicators/TECHNICAL before the
/// scored five-day window. Warmup candles are never counted as test results.
pub const WARMUP_ONE_MINUTE_BARS: usize = 2_000;
pub const REQUIRED_ONE_MINUTE_BARS: usize = TESTING_WINDOW_ONE_MINUTE_BARS + WARMUP_ONE_MINUTE_BARS;

pub fn calculate_bybit_execution_fee(notional: f64, is_maker: bool) -> f64 {
    notional.max(0.0) * if is_maker { MAKER_FEE_RATE } else { TAKER_FEE_RATE }
}

/// A real Bybit execution fill returned by the authenticated execution-history
/// endpoint. This is read-only and is deliberately separate from paper fills.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BybitExecutionFill {
    pub exec_id: String,
    pub order_id: String,
    pub ts_ms: i64,
    pub side: String,
    pub price: f64,
    pub qty: f64,
    pub fee: f64,
    pub is_maker: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BybitPositionRisk {
    pub side: String,
    pub size: f64,
    pub entry_price: f64,
    pub stop_loss: f64,
    pub take_profit: f64,
}

#[derive(Clone)]
pub struct BybitCredentials {
    pub api_key: String,
    pub api_secret: String,
}

impl std::fmt::Debug for BybitCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BybitCredentials").field("api_key", &"[REDACTED]").field("api_secret", &"[REDACTED]").finish()
    }
}

impl BybitCredentials {
    pub fn from_keychain_or_env() -> Option<Self> {
        let key = keychain_value("BYBIT_API_KEY")?;
        let secret = keychain_value("BYBIT_API_SECRET")?;
        Some(Self { api_key: key.trim().into(), api_secret: secret.trim().into() })
    }
}

#[cfg(target_os = "macos")]
fn keychain_value(account: &str) -> Option<String> {
    let output = std::process::Command::new("security")
        .args(["find-generic-password", "-a", account, "-s", "Bybit BTC Unified Grid Trader", "-w"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    String::from_utf8(output.stdout).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}
#[cfg(not(target_os = "macos"))]
fn keychain_value(_account: &str) -> Option<String> {
    None
}

pub fn validate_symbol(symbol: &str) -> Result<()> {
    if symbol.eq_ignore_ascii_case(BYBIT_SYMBOL) { Ok(()) } else { bail!("only BTCUSDT linear perpetual is supported") }
}

/// The final guard for every live order-creation attempt. This deliberately
/// takes the policy values as arguments so the safety invariant can be tested
/// even though the production policy is compile-time fixed.
fn validate_live_order_policy(paper_only: bool, live_mirror_enabled: bool) -> Result<()> {
    if paper_only {
        bail!("live order creation blocked: PAPER_ONLY is enabled")
    }
    if !live_mirror_enabled {
        bail!("live paper-signal mirror is disabled")
    }
    Ok(())
}

/// Bybit v5 HMAC authentication, matching the official pybit reference:
/// `timestamp + api_key + recv_window + query_or_body`, hex encoded.
pub fn sign_read_request(credentials: &BybitCredentials, timestamp_ms: u64, payload: &str) -> String {
    let message = format!("{timestamp_ms}{}{RECV_WINDOW_MS}{payload}", credentials.api_key);
    let mut mac =
        Hmac::<Sha256>::new_from_slice(credentials.api_secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(message.as_bytes());
    mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone)]
pub struct BybitClient {
    http: Client,
    base: String,
    creds: Option<BybitCredentials>,
    latest_bbo: Arc<RwLock<Option<(i64, f64, f64)>>>,
    latest_rest_quote: Arc<RwLock<Option<(i64, f64)>>>,
    last_rest_quote_attempt: Arc<RwLock<Option<i64>>>,
    rest_gate: Arc<Mutex<tokio::time::Instant>>,
}

#[derive(Debug, Clone)]
pub enum BybitWsEvent {
    Kline(Bar),
    Bbo { bid: f64, ask: f64, ts: i64, funding: Option<f64> },
    Funding { rate: f64, ts: i64 },
}

impl Default for BybitClient {
    fn default() -> Self {
        Self::new()
    }
}

impl BybitClient {
    pub fn new() -> Self {
        let base = std::env::var("BYBIT_API_BASE").unwrap_or_else(|_| BYBIT_API_BASE.into());
        Self {
            http: Client::builder()
                .timeout(Duration::from_secs(15))
                .user_agent("Bybit-BTC-Alpha-Momentum-Trader/0.1")
                .build()
                .unwrap_or_else(|_| Client::new()),
            base: base.trim_end_matches('/').into(),
            creds: BybitCredentials::from_keychain_or_env(),
            latest_bbo: Arc::new(RwLock::new(None)),
            latest_rest_quote: Arc::new(RwLock::new(None)),
            last_rest_quote_attempt: Arc::new(RwLock::new(None)),
            rest_gate: Arc::new(Mutex::new(tokio::time::Instant::now() - Duration::from_secs(1))),
        }
    }

    /// One shared gate covers every REST request made by this client, including
    /// authenticated reads and order paths. WebSocket market data remains the
    /// primary path; REST is deliberately serialized and paced below 5 req/s.
    async fn rest_slot(&self) {
        let mut last = self.rest_gate.lock().await;
        let now = tokio::time::Instant::now();
        let next = *last + Duration::from_millis(250);
        if next > now {
            tokio::time::sleep_until(next).await;
        }
        *last = tokio::time::Instant::now();
    }

    pub fn has_read_credentials(&self) -> bool {
        self.creds.is_some()
    }

    pub async fn best_bid_ask(&self) -> Option<(f64, f64)> {
        let (ts, bid, ask) = (*self.latest_bbo.read().await)?;
        let age = chrono::Utc::now().timestamp_millis() - ts;
        ((0..=5_000).contains(&age) && bid > 0.0 && ask >= bid).then_some((bid, ask))
    }

    /// Authenticated account read. Credentials are also used by the explicit
    /// paper-signal live mirror below; they are never logged.
    pub async fn fetch_readonly_positions(&self) -> Result<Value> {
        let creds = self
            .creds
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Bybit API credentials are not available in Keychain/environment"))?;
        let query = "category=linear&symbol=BTCUSDT";
        let timestamp = chrono::Utc::now().timestamp_millis() as u64;
        self.rest_slot().await;
        let response = self
            .http
            .get(format!("{}/v5/position/list?{}", self.base, query))
            .header("X-BAPI-API-KEY", &creds.api_key)
            .header("X-BAPI-SIGN", sign_read_request(creds, timestamp, query))
            .header("X-BAPI-SIGN-TYPE", "2")
            .header("X-BAPI-TIMESTAMP", timestamp.to_string())
            .header("X-BAPI-RECV-WINDOW", RECV_WINDOW_MS.to_string())
            .send()
            .await
            .context("Bybit authenticated position read failed")?
            .error_for_status()?
            .json::<Value>()
            .await?;
        if response["retCode"].as_i64() != Some(0) {
            bail!("Bybit position read rejected: {}", response["retMsg"].as_str().unwrap_or("unknown error"));
        }
        Ok(response)
    }

    /// Returns the current authenticated BTCUSDT one-way position as
    /// `(is_long, quantity, average_entry_price)` for restart reconciliation.
    pub async fn live_btc_position_details(&self) -> Result<Option<(bool, f64, f64)>> {
        let response = self.fetch_readonly_positions().await?;
        let Some(rows) = response["result"]["list"].as_array() else {
            bail!("Bybit position response did not contain a linear position list");
        };
        let mut position = None;
        for row in rows {
            if row["symbol"].as_str() != Some(BYBIT_SYMBOL) {
                continue;
            }
            let size = row["size"].as_str().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
            if size > 0.0 {
                let position_idx = row["positionIdx"].as_i64().unwrap_or(0);
                if position_idx != 0 {
                    bail!("Bybit BTCUSDT is not in one-way position mode (positionIdx={position_idx})");
                }
                let is_long = match row["side"].as_str() {
                    Some("Buy") => true,
                    Some("Sell") => false,
                    Some(other) => bail!("unexpected BTCUSDT position side: {other}"),
                    None => bail!("BTCUSDT position side missing"),
                };
                if position.is_some() {
                    bail!("Bybit returned multiple open BTCUSDT positions; refusing to mirror");
                }
                let entry_price = row["avgPrice"].as_str().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
                if entry_price <= 0.0 {
                    bail!("Bybit BTCUSDT average entry price is missing or invalid");
                }
                position = Some((is_long, size, entry_price));
            }
        }
        Ok(position)
    }

    /// Returns the current authenticated BTCUSDT one-way position as
    /// `(is_long, quantity)`. This remains the lightweight safety check used
    /// before mirrored orders.
    pub async fn live_btc_position(&self) -> Result<Option<(bool, f64)>> {
        Ok(self.live_btc_position_details().await?.map(|(is_long, qty, _)| (is_long, qty)))
    }

    async fn authenticated_post(&self, path: &str, body: Value) -> Result<Value> {
        let creds = self
            .creds
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Bybit API credentials are not available in Keychain/environment"))?;
        let payload = serde_json::to_string(&body)?;
        let timestamp = chrono::Utc::now().timestamp_millis() as u64;
        self.rest_slot().await;
        let response = self
            .http
            .post(format!("{}{}", self.base, path))
            .header("Content-Type", "application/json")
            .header("X-BAPI-API-KEY", &creds.api_key)
            .header("X-BAPI-SIGN", sign_read_request(creds, timestamp, &payload))
            .header("X-BAPI-SIGN-TYPE", "2")
            .header("X-BAPI-TIMESTAMP", timestamp.to_string())
            .header("X-BAPI-RECV-WINDOW", RECV_WINDOW_MS.to_string())
            .body(payload)
            .send()
            .await
            .with_context(|| format!("Bybit authenticated POST failed: {path}"))?
            .error_for_status()?
            .json::<Value>()
            .await?;
        if response["retCode"].as_i64() != Some(0) {
            bail!(
                "Bybit {path} rejected (code {}): {}",
                response["retCode"].as_i64().unwrap_or(-1),
                response["retMsg"].as_str().unwrap_or("unknown error")
            );
        }
        Ok(response)
    }

    async fn fetch_order_status_endpoint(&self, endpoint: &str, query: &str) -> Result<Value> {
        let creds = self
            .creds
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Bybit API credentials are not available in Keychain/environment"))?;
        let timestamp = chrono::Utc::now().timestamp_millis() as u64;
        self.rest_slot().await;
        let response = self
            .http
            .get(format!("{}{endpoint}?{query}", self.base))
            .header("X-BAPI-API-KEY", &creds.api_key)
            .header("X-BAPI-SIGN", sign_read_request(creds, timestamp, query))
            .header("X-BAPI-SIGN-TYPE", "2")
            .header("X-BAPI-TIMESTAMP", timestamp.to_string())
            .header("X-BAPI-RECV-WINDOW", RECV_WINDOW_MS.to_string())
            .send()
            .await
            .context("Bybit live order status request failed")?
            .error_for_status()?
            .json::<Value>()
            .await?;
        Ok(response)
    }

    /// Fetch only actual BTCUSDT fills in the requested time range. The caller
    /// anchors `end_ms` to the latest completed strategy candle and supplies a
    /// 24-hour lookback; unfilled orders are never returned.
    pub async fn fetch_execution_fills(&self, start_ms: i64, end_ms: i64) -> Result<Vec<BybitExecutionFill>> {
        let start_ms = start_ms.max(0);
        let end_ms = end_ms.max(start_ms);
        let query =
            format!("category={BYBIT_CATEGORY}&symbol={BYBIT_SYMBOL}&limit=100&startTime={start_ms}&endTime={end_ms}");
        let response = self.fetch_order_status_endpoint("/v5/execution/list", &query).await?;
        if response["retCode"].as_i64() != Some(0) {
            bail!("Bybit execution history rejected: {}", response["retMsg"].as_str().unwrap_or("unknown error"));
        }
        Ok(response["result"]["list"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| {
                Some(BybitExecutionFill {
                    exec_id: row["execId"].as_str()?.to_string(),
                    order_id: row["orderId"].as_str().unwrap_or_default().to_string(),
                    ts_ms: row["execTime"].as_str()?.parse().ok()?,
                    side: row["side"].as_str().unwrap_or_default().to_string(),
                    price: row["execPrice"].as_str()?.parse().ok()?,
                    qty: row["execQty"].as_str()?.parse().ok()?,
                    fee: row["execFee"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0.0),
                    is_maker: row["isMaker"].as_str().is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true")),
                })
            })
            .collect())
    }

    pub async fn fetch_position_risk(&self) -> Result<Option<BybitPositionRisk>> {
        let query = format!("category={BYBIT_CATEGORY}&symbol={BYBIT_SYMBOL}");
        let response = self.fetch_order_status_endpoint("/v5/position/list", &query).await?;
        if response["retCode"].as_i64() != Some(0) {
            bail!("Bybit position query rejected: {}", response["retMsg"].as_str().unwrap_or("unknown error"));
        }
        let Some(row) = response["result"]["list"].as_array().and_then(|rows| rows.first()) else { return Ok(None) };
        let size = row["size"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        if size <= 0.0 {
            return Ok(None);
        }
        Ok(Some(BybitPositionRisk {
            side: row["side"].as_str().unwrap_or_default().to_string(),
            size,
            entry_price: row["avgPrice"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0.0),
            stop_loss: row["stopLoss"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0.0),
            take_profit: row["takeProfit"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0.0),
        }))
    }

    async fn fetch_live_order_status(&self, order_id: &str) -> Result<Option<(String, f64)>> {
        let query = format!("category={BYBIT_CATEGORY}&symbol={BYBIT_SYMBOL}&orderId={order_id}");
        let response = self.fetch_order_status_endpoint("/v5/order/realtime", &query).await?;
        if response["retCode"].as_i64() != Some(0) {
            bail!("Bybit order status rejected: {}", response["retMsg"].as_str().unwrap_or("unknown error"));
        }
        let list = response["result"]["list"].as_array().cloned().unwrap_or_default();
        let rows = if list.is_empty() {
            let history = self.fetch_order_status_endpoint("/v5/order/history", &query).await?;
            if history["retCode"].as_i64() != Some(0) {
                bail!("Bybit order history rejected: {}", history["retMsg"].as_str().unwrap_or("unknown error"));
            }
            history["result"]["list"].as_array().cloned().unwrap_or_default()
        } else {
            list
        };
        Ok(rows.first().map(|row| {
            (
                row["orderStatus"].as_str().unwrap_or("Unknown").to_string(),
                row["cumExecQty"].as_str().and_then(|v| v.parse().ok()).unwrap_or(0.0),
            )
        }))
    }

    async fn cancel_live_order(&self, order_id: &str) -> Result<()> {
        self.authenticated_post(
            "/v5/order/cancel",
            serde_json::json!({"category": BYBIT_CATEGORY, "symbol": BYBIT_SYMBOL, "orderId": order_id}),
        )
        .await
        .map(|_| ())
    }

    async fn wait_for_live_order_fill(&self, order_id: &str, qty: f64, retry_cancelled: bool) -> Result<bool> {
        for _ in 0..10 {
            if let Some((status, filled_qty)) = self.fetch_live_order_status(order_id).await? {
                if status == "Filled" && filled_qty + 1e-9 >= qty {
                    return Ok(true);
                }
                if status == "Cancelled" {
                    if filled_qty > 1e-9 {
                        bail!(
                            "Bybit mirror order {order_id} was partially filled ({filled_qty:.3}/{qty:.3}) before cancellation"
                        );
                    }
                    if retry_cancelled {
                        return Ok(false);
                    }
                    bail!("Bybit mirror order {order_id} was cancelled");
                }
                if matches!(status.as_str(), "Rejected" | "Deactivated") {
                    bail!("Bybit mirror order {order_id} ended with status {status}");
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.cancel_live_order(order_id).await.with_context(|| {
            format!("Bybit mirror order {order_id} could not be cancelled after the bounded fill window")
        })?;
        if let Some((status, filled_qty)) = self.fetch_live_order_status(order_id).await? {
            if status == "Filled" && filled_qty + 1e-9 >= qty {
                return Ok(true);
            }
            if filled_qty > 1e-9 {
                bail!(
                    "Bybit mirror order {order_id} was partially filled ({filled_qty:.3}/{qty:.3}); refusing to submit a duplicate order"
                );
            }
        }
        Ok(false)
    }

    /// Queries the live Bybit UNIFIED account wallet balance (`totalWalletBalance` in USD).
    pub async fn live_wallet_balance(&self) -> Result<f64> {
        let creds = self
            .creds
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Bybit API credentials are not available in Keychain/environment"))?;
        let query = "accountType=UNIFIED";
        let timestamp = chrono::Utc::now().timestamp_millis() as u64;
        let value = self
            .http
            .get(format!("{}/v5/account/wallet-balance?{}", self.base, query))
            .header("X-BAPI-API-KEY", &creds.api_key)
            .header("X-BAPI-SIGN", sign_read_request(creds, timestamp, query))
            .header("X-BAPI-SIGN-TYPE", "2")
            .header("X-BAPI-TIMESTAMP", timestamp.to_string())
            .header("X-BAPI-RECV-WINDOW", RECV_WINDOW_MS.to_string())
            .send()
            .await
            .context("Bybit wallet-balance read failed")?
            .error_for_status()?
            .json::<Value>()
            .await?;
        if value["retCode"].as_i64() != Some(0) {
            bail!("Bybit wallet-balance rejected: {}", value["retMsg"].as_str().unwrap_or("unknown error"));
        }
        let raw = value["result"]["list"]
            .as_array()
            .and_then(|list| list.first())
            .and_then(|acct| acct["totalWalletBalance"].as_str())
            .ok_or_else(|| anyhow::anyhow!("Bybit wallet-balance response missing totalWalletBalance"))?;
        let balance: f64 = raw.parse().context("invalid totalWalletBalance from Bybit")?;
        if !balance.is_finite() || balance < 0.0 {
            bail!("invalid Bybit totalWalletBalance: {balance}");
        }
        Ok(balance)
    }

    /// Queries the current account-level BTCUSDT leverage from `/v5/position/list`.
    pub async fn live_btc_leverage(&self) -> Result<f64> {
        let response = self.fetch_readonly_positions().await?;
        let raw = response["result"]["list"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["symbol"].as_str() == Some(BYBIT_SYMBOL)))
            .and_then(|row| row["leverage"].as_str())
            .ok_or_else(|| anyhow::anyhow!("Bybit position response missing BTCUSDT leverage"))?;
        let lev: f64 = raw.parse().context("invalid BTCUSDT leverage from Bybit")?;
        if !lev.is_finite() || lev <= 0.0 {
            bail!("invalid Bybit BTCUSDT leverage: {lev}");
        }
        Ok(lev)
    }

    #[allow(dead_code)]
    async fn enforce_isolated_11x(&self) -> Result<()> {
        let margin = serde_json::json!({
            "category": BYBIT_CATEGORY,
            "symbol": BYBIT_SYMBOL,
            "tradeMode": 1,
            "buyLeverage": ISOLATED_LEVERAGE.to_string(),
            "sellLeverage": ISOLATED_LEVERAGE.to_string()
        });
        // Bybit returns 110026 when the requested margin mode is already set,
        // and 100028 on Unified Trading Accounts where per-symbol switch-isolated is forbidden.
        if let Err(error) = self.authenticated_post("/v5/position/switch-isolated", margin).await
            && !error.to_string().contains("code 110026")
            && !error.to_string().contains("code 100028")
        {
            return Err(error);
        }
        // Bybit returns 110043 when the requested leverage is already set.
        if let Err(error) = self
            .authenticated_post(
                "/v5/position/set-leverage",
                serde_json::json!({
                    "category": BYBIT_CATEGORY,
                    "symbol": BYBIT_SYMBOL,
                    "buyLeverage": ISOLATED_LEVERAGE.to_string(),
                    "sellLeverage": ISOLATED_LEVERAGE.to_string()
                }),
            )
            .await
            && !error.to_string().contains("code 110043")
        {
            return Err(error);
        }
        Ok(())
    }

    async fn enforce_one_way_mode(&self) -> Result<()> {
        if let Err(error) = self
            .authenticated_post(
                "/v5/position/switch-mode",
                serde_json::json!({"category": BYBIT_CATEGORY, "symbol": BYBIT_SYMBOL, "mode": 0}),
            )
            .await
            && !error.to_string().contains("code 110025")
        {
            return Err(error);
        }
        Ok(())
    }

    /// Places the one live order permitted by this project: an exact mirror of
    /// an already-approved paper signal for BTCUSDT. No strategy decision is
    /// made here. Entries/exits use post-only BBO limits; hard risk exits use
    /// an immediate market reduce-only order.
    pub async fn place_live_mirror_order(
        &self,
        is_buy: bool,
        qty: f64,
        price: f64,
        reduce_only: bool,
        emergency: bool,
        order_link_id: &str,
    ) -> Result<Value> {
        // This is intentionally the lowest production boundary before any
        // authenticated POST or exchange-side preparation can occur.
        validate_live_order_policy(PAPER_ONLY, LIVE_MIRROR_ENABLED)?;
        self.place_live_mirror_order_unchecked(is_buy, qty, price, reduce_only, emergency, order_link_id).await
    }

    async fn place_live_mirror_order_unchecked(
        &self,
        is_buy: bool,
        qty: f64,
        price: f64,
        reduce_only: bool,
        emergency: bool,
        order_link_id: &str,
    ) -> Result<Value> {
        validate_symbol(BYBIT_SYMBOL)?;
        if !qty.is_finite() || qty < 0.001 {
            bail!("invalid BTCUSDT mirror quantity");
        }
        if !reduce_only {
            self.enforce_one_way_mode().await?;
        }
        if emergency {
            let body = serde_json::json!({
                "category": BYBIT_CATEGORY,
                "symbol": BYBIT_SYMBOL,
                "side": if is_buy { "Buy" } else { "Sell" },
                "orderType": "Market",
                "qty": format!("{qty:.3}"),
                "reduceOnly": reduce_only,
                "positionIdx": 0,
                "orderLinkId": order_link_id
            });
            let response = self.authenticated_post("/v5/order/create", body).await?;
            let order_id = response["result"]["orderId"]
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("Bybit accepted mirror request without an order ID"))?;
            if !self.wait_for_live_order_fill(order_id, qty, false).await? {
                bail!("Bybit market mirror order {order_id} did not fill within the bounded wait window");
            }
            return Ok(response);
        }
        if !price.is_finite() || price <= 0.0 {
            bail!("invalid BTCUSDT mirror price");
        }
        for attempt in 0..4 {
            let (bid, ask) = self
                .best_bid_ask()
                .await
                .ok_or_else(|| anyhow::anyhow!("Bybit BBO is stale or unavailable for maker order"))?;
            let maker_price = if is_buy { bid } else { ask };
            let body = serde_json::json!({
                "category": BYBIT_CATEGORY,
                "symbol": BYBIT_SYMBOL,
                "side": if is_buy { "Buy" } else { "Sell" },
                "orderType": "Limit",
                "qty": format!("{qty:.3}"),
                "price": format!("{maker_price:.1}"),
                "timeInForce": "PostOnly",
                "reduceOnly": reduce_only,
                "positionIdx": 0,
                "orderLinkId": format!("{order_link_id}-{attempt}")
            });
            let response = self.authenticated_post("/v5/order/create", body).await?;
            let order_id = response["result"]["orderId"]
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("Bybit accepted mirror request without an order ID"))?;
            if self.wait_for_live_order_fill(order_id, qty, true).await? {
                return Ok(response);
            }
        }
        bail!("Bybit Post-Only mirror order was not filled after bounded BBO repricing")
    }

    /// Explicit test-only adapter for the local mock server. It cannot call a
    /// real Bybit endpoint: the base URL must be an explicitly loopback HTTP
    /// URL with a port. Production code cannot access this method.
    #[cfg(test)]
    async fn place_test_mirror_order(
        &self,
        is_buy: bool,
        qty: f64,
        price: f64,
        reduce_only: bool,
        emergency: bool,
        order_link_id: &str,
    ) -> Result<Value> {
        let url = reqwest::Url::parse(&self.base).context("invalid test Bybit adapter URL")?;
        let is_loopback = url.scheme() == "http"
            && url.port().is_some()
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "::1"));
        if !is_loopback {
            bail!("test Bybit adapter accepts loopback HTTP endpoints only")
        }
        self.place_live_mirror_order_unchecked(is_buy, qty, price, reduce_only, emergency, order_link_id).await
    }

    /// Installs exchange-side full-position protection immediately after a
    /// mirrored entry. These levels are a last line of defence if the app or
    /// machine stops; the local paper engine still performs the richer
    /// intrabar/profit-lock/trailing logic when it is running.
    pub async fn set_live_protective_stops(
        &self,
        entry_price: f64,
        stop_loss_pct: f64,
        take_profit_pct: f64,
        is_long: bool,
    ) -> Result<Value> {
        // Protective stops are exchange-side writes too; PAPER_ONLY must
        // remain authoritative even if someone accidentally enables mirroring.
        validate_live_order_policy(PAPER_ONLY, LIVE_MIRROR_ENABLED)?;
        if !entry_price.is_finite() || entry_price <= 0.0 {
            bail!("invalid entry price for protective stops");
        }
        if !(0.0..1.0).contains(&stop_loss_pct) || !(0.0..1.0).contains(&take_profit_pct) {
            bail!("invalid protective stop percentages");
        }
        let stop_loss = if is_long { entry_price * (1.0 - stop_loss_pct) } else { entry_price * (1.0 + stop_loss_pct) };
        let take_profit =
            if is_long { entry_price * (1.0 + take_profit_pct) } else { entry_price * (1.0 - take_profit_pct) };
        let body = serde_json::json!({
            "category": BYBIT_CATEGORY,
            "symbol": BYBIT_SYMBOL,
            "tpslMode": "Full",
            "positionIdx": 0,
            "stopLoss": format!("{stop_loss:.1}"),
            "slTriggerBy": "MarkPrice",
            "takeProfit": format!("{take_profit:.1}"),
            "tpTriggerBy": "MarkPrice"
        });
        self.authenticated_post("/v5/position/trading-stop", body).await
    }

    /// Fetches Bybit v5 linear 1m klines. The API returns newest first; this returns ascending bars.
    /// All other strategy intervals are local resamples of this compliant native feed.
    pub async fn fetch_1m_candles(&self, symbol: &str, start_ms: i64, end_ms: i64, limit: usize) -> Result<Vec<Bar>> {
        validate_symbol(symbol)?;
        let limit = limit.min(1000);
        self.rest_slot().await;
        let v: Value = self
            .http
            .get(format!("{}/v5/market/kline", self.base))
            .query(&[
                ("category", BYBIT_CATEGORY),
                ("symbol", BYBIT_SYMBOL),
                ("interval", "1"),
                ("start", &start_ms.to_string()),
                ("end", &end_ms.to_string()),
                ("limit", &limit.to_string()),
            ])
            .send()
            .await
            .context("Bybit kline request failed")?
            .error_for_status()
            .context("Bybit kline HTTP error")?
            .json()
            .await
            .context("invalid Bybit kline response")?;
        if v["retCode"].as_i64() != Some(0) {
            bail!("Bybit kline rejected request: {}", v["retMsg"].as_str().unwrap_or("unknown error"));
        }
        let mut bars = v["result"]["list"]
            .as_array()
            .unwrap_or(&Vec::new())
            .iter()
            .filter_map(|r| {
                Some(Bar::new(
                    r.get(0)?.as_str()?.parse::<i64>().ok()? / 1000,
                    r.get(1)?.as_str()?.parse().ok()?,
                    r.get(2)?.as_str()?.parse().ok()?,
                    r.get(3)?.as_str()?.parse().ok()?,
                    r.get(4)?.as_str()?.parse().ok()?,
                    r.get(5)?.as_str()?.parse().ok()?,
                ))
            })
            .collect::<Vec<_>>();
        bars.retain(|b| b.ts >= start_ms / 1000 && b.ts <= end_ms / 1000);
        bars.sort_by_key(|b| b.ts);
        bars.dedup_by_key(|b| b.ts);
        Ok(bars)
    }

    pub async fn fetch_trailing_1m_candles(&self) -> Result<Vec<Bar>> {
        self.fetch_recent_1m_candles(REQUIRED_ONE_MINUTE_BARS).await
    }

    /// Fetches a recent 1m window using Bybit's maximum 1,000-row pages.
    /// Requests larger than 1,000 bars are split into REST pages and merged.
    pub async fn fetch_recent_1m_candles(&self, requested: usize) -> Result<Vec<Bar>> {
        let end = chrono::Utc::now().timestamp();
        let requested = requested.clamp(1, 10_000);
        let start = end - requested as i64 * 60;
        let mut cursor = start;
        let mut all = Vec::with_capacity(requested);
        while cursor < end {
            let remaining = ((end - cursor) / 60 + 1).max(1) as usize;
            let page_limit = remaining.min(1_000);
            let page_end = (cursor + page_limit as i64 * 60 - 60).min(end);
            let page = self.fetch_1m_candles(BYBIT_SYMBOL, cursor * 1000, page_end * 1000, page_limit).await?;
            if page.is_empty() {
                break;
            }
            cursor = page.last().map(|b| b.ts + 60).unwrap_or(page_end + 60);
            all.extend(page);
        }
        all.sort_by_key(|b| b.ts);
        all.dedup_by_key(|b| b.ts);
        all.retain(|b| b.ts >= start && b.ts <= end);
        Ok(all)
    }

    /// Fetches Bybit's persisted funding settlements for the requested window.
    /// The caller upserts them into `market_events`, so retries and restarts are
    /// harmless.
    pub async fn fetch_funding_history(&self, start_ms: i64, end_ms: i64) -> Result<Vec<FundingEvent>> {
        validate_symbol(BYBIT_SYMBOL)?;
        self.rest_slot().await;
        let response = self
            .http
            .get(format!(
                "{}/v5/market/funding/history?category={}&symbol={}&startTime={}&endTime={}&limit=200",
                self.base, BYBIT_CATEGORY, BYBIT_SYMBOL, start_ms, end_ms
            ))
            .send()
            .await
            .context("Bybit funding history request failed")?
            .error_for_status()?
            .json::<Value>()
            .await
            .context("invalid Bybit funding history response")?;
        if response["retCode"].as_i64() != Some(0) {
            bail!("Bybit funding history rejected: {}", response["retMsg"].as_str().unwrap_or("unknown error"));
        }
        let mut events = response["result"]["list"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let ts = row["fundingRateTimestamp"].as_str()?.parse::<i64>().ok()? / 1000;
                let rate = row["fundingRate"].as_str()?.parse::<f64>().ok()?;
                (ts > 0 && rate.is_finite() && rate.abs() < 0.1).then_some(FundingEvent { ts, rate })
            })
            .collect::<Vec<_>>();
        events.sort_by_key(|event| event.ts);
        events.dedup_by_key(|event| event.ts);
        Ok(events)
    }

    pub async fn fetch_last_price(&self) -> Result<f64> {
        if let Some((ts, bid, ask)) = *self.latest_bbo.read().await
            && chrono::Utc::now().timestamp_millis() - ts < 30_000
            && bid > 0.0
            && ask >= bid
        {
            return Ok((bid + ask) / 2.0);
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        if let Some((ts, price)) = *self.latest_rest_quote.read().await
            && now_ms - ts < 5_000
        {
            return Ok(price);
        }
        {
            let last_attempt = *self.last_rest_quote_attempt.read().await;
            if last_attempt.is_some_and(|ts| now_ms - ts < 5_000) {
                if let Some((ts, price)) = *self.latest_rest_quote.read().await
                    && now_ms - ts < 30_000
                {
                    return Ok(price);
                }
                bail!("Bybit ticker REST cooldown active");
            }
        }
        *self.last_rest_quote_attempt.write().await = Some(now_ms);
        self.rest_slot().await;
        let v: Value = self
            .http
            .get(format!("{}/v5/market/tickers", self.base))
            .query(&[("category", BYBIT_CATEGORY), ("symbol", BYBIT_SYMBOL)])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if v["retCode"].as_i64() != Some(0) {
            bail!("Bybit ticker rejected request");
        }
        let price = v["result"]["list"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|x| x["lastPrice"].as_str())
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| anyhow::anyhow!("Bybit BTCUSDT ticker unavailable"))?;
        *self.latest_rest_quote.write().await = Some((now_ms, price));
        Ok(price)
    }

    /// Returns the latest BTCUSDT price and Bybit's rolling 24-hour reference price.
    pub async fn fetch_24h_quote(&self) -> Result<(f64, f64)> {
        self.rest_slot().await;
        let v: Value = self
            .http
            .get(format!("{}/v5/market/tickers", self.base))
            .query(&[("category", BYBIT_CATEGORY), ("symbol", BYBIT_SYMBOL)])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if v["retCode"].as_i64() != Some(0) {
            bail!("Bybit ticker rejected request");
        }
        let row = v["result"]["list"]
            .as_array()
            .and_then(|a| a.first())
            .ok_or_else(|| anyhow::anyhow!("Bybit BTCUSDT ticker unavailable"))?;
        let parse = |name: &str| {
            row[name]
                .as_str()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|p| p.is_finite() && *p > 0.0)
                .ok_or_else(|| anyhow::anyhow!("Bybit BTCUSDT {name} unavailable"))
        };
        Ok((parse("lastPrice")?, parse("prevPrice24h")?))
    }

    /// WebSocket-first public feed. REST is intentionally not used for the live stream.
    /// The loop reconnects with bounded backoff and ignores stale/malformed events.
    pub async fn run_public_websocket(&self, tx: mpsc::Sender<BybitWsEvent>) -> Result<()> {
        validate_symbol(BYBIT_SYMBOL)?;
        let mut backoff = Duration::from_secs(1);
        loop {
            match connect_async(BYBIT_PUBLIC_WS).await {
                Ok((mut ws, _)) => {
                    backoff = Duration::from_secs(1);
                    ws.send(Message::Text(
                        serde_json::json!({"op":"subscribe","args":["kline.1.BTCUSDT","tickers.BTCUSDT"]})
                            .to_string()
                            .into(),
                    ))
                    .await?;
                    while let Some(message) = ws.next().await {
                        match message? {
                            Message::Ping(payload) => {
                                ws.send(Message::Pong(payload)).await?;
                            }
                            Message::Text(text) => {
                                if text.contains("\"op\":\"ping\"") {
                                    ws.send(Message::Text(r#"{"op":"pong"}"#.to_string().into())).await?;
                                    continue;
                                }
                                if let Some(event) = parse_public_event(&text) {
                                    if let BybitWsEvent::Bbo { bid, ask, ts, funding } = event {
                                        *self.latest_bbo.write().await = Some((ts, bid, ask));
                                        let event = BybitWsEvent::Bbo { bid, ask, ts, funding };
                                        if tx.send(event).await.is_err() {
                                            return Ok(());
                                        }
                                    } else if tx.send(event).await.is_err() {
                                        return Ok(());
                                    }
                                }
                            }
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "Bybit public WebSocket connection failed"),
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    }

    /// Same feed with SQLite persistence before forwarding an event to strategy consumers.
    pub async fn run_public_websocket_persisted(
        &self,
        cache_path: impl AsRef<std::path::Path>,
        tx: mpsc::Sender<BybitWsEvent>,
    ) -> Result<()> {
        let cache_path = cache_path.as_ref().to_path_buf();
        let mut backoff = Duration::from_secs(1);
        loop {
            let mut cache = match BarCache::open(&cache_path) {
                Ok(cache) => cache,
                Err(error) => {
                    tracing::warn!(%error, "Bybit live-feed cache unavailable; retrying");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
            };
            let (feed_tx, mut feed_rx) = mpsc::channel(256);
            let reader = self.clone();
            let reader_task = tokio::spawn(async move {
                let _ = reader.run_public_websocket(feed_tx).await;
            });
            let mut storage_failed = false;
            while let Some(event) = feed_rx.recv().await {
                let persisted = match &event {
                    BybitWsEvent::Kline(bar) => cache
                        .store_bybit_btc_1m(&[*bar])
                        .and_then(|_| serde_json::to_string(bar).map_err(Into::into))
                        .and_then(|payload| cache.store_market_event("kline", bar.ts, &payload)),
                    BybitWsEvent::Bbo { bid, ask, ts, funding } => {
                        let result = cache.store_market_event(
                            "bbo",
                            *ts / 1000,
                            &serde_json::json!({"bid": bid, "ask": ask, "ts": ts}).to_string(),
                        );
                        result.and_then(|_| {
                            funding.map_or(Ok(()), |rate| {
                                cache.store_market_event(
                                    "funding",
                                    *ts / 1000,
                                    &serde_json::json!({"rate": rate, "ts": ts}).to_string(),
                                )
                            })
                        })
                    }
                    BybitWsEvent::Funding { rate, ts } => cache.store_market_event(
                        "funding",
                        *ts / 1000,
                        &serde_json::json!({"rate": rate, "ts": ts}).to_string(),
                    ),
                };
                if let Err(error) = persisted {
                    tracing::warn!(%error, "Bybit live-feed persistence failed; restarting feed");
                    storage_failed = true;
                    break;
                }
                if tx.send(event).await.is_err() {
                    reader_task.abort();
                    return Ok(());
                }
                backoff = Duration::from_secs(1);
            }
            reader_task.abort();
            if !storage_failed {
                tracing::warn!("Bybit live-feed consumer ended; reconnecting");
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    }
}

fn parse_public_event(text: &str) -> Option<BybitWsEvent> {
    let v: Value = serde_json::from_str(text).ok()?;
    let topic = v["topic"].as_str()?;
    let data = &v["data"];
    if topic.starts_with("kline.") {
        let k = data.as_array()?.first()?;
        return Some(BybitWsEvent::Kline(Bar::new(
            k["start"].as_i64()? / 1000,
            k["open"].as_str()?.parse().ok()?,
            k["high"].as_str()?.parse().ok()?,
            k["low"].as_str()?.parse().ok()?,
            k["close"].as_str()?.parse().ok()?,
            k["volume"].as_str()?.parse().ok()?,
        )));
    }
    if topic.starts_with("tickers.") {
        let bid = data["bid1Price"].as_str()?.parse().ok()?;
        let ask = data["ask1Price"].as_str()?.parse().ok()?;
        return Some(BybitWsEvent::Bbo {
            bid,
            ask,
            ts: v["ts"]
                .as_i64()
                .or_else(|| v["ts"].as_str().and_then(|s| s.parse().ok()))
                .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
            funding: data["fundingRate"].as_str().and_then(|s| s.parse().ok()),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loopback_client(base: impl Into<String>) -> BybitClient {
        BybitClient {
            http: reqwest::Client::new(),
            base: base.into(),
            creds: Some(BybitCredentials { api_key: "test-key".into(), api_secret: "test-secret".into() }),
            latest_bbo: Arc::new(RwLock::new(None)),
            latest_rest_quote: Arc::new(RwLock::new(None)),
            last_rest_quote_attempt: Arc::new(RwLock::new(None)),
            rest_gate: Arc::new(Mutex::new(tokio::time::Instant::now() - Duration::from_secs(1))),
        }
    }
    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn hard_rules_are_fixed() {
        assert!(PAPER_ONLY);
        assert!(!LIVE_MIRROR_ENABLED);
        assert_eq!(BYBIT_SYMBOL, "BTCUSDT");
        assert_eq!(ISOLATED_LEVERAGE, 11);
        assert_eq!(MAX_CONCURRENT_POSITIONS, 1);
        assert_eq!(PAPER_SLIPPAGE_BPS, BACKTEST_SLIPPAGE_BPS);
        assert_eq!(EXECUTION_ALLOCATION, 0.95);
        assert_eq!(EXECUTION_COMMISSION, 0.0);
        assert_eq!(EXECUTION_QTY_STEP, 0.001);
        assert_eq!(calculate_bybit_execution_fee(1_000.0, false), 0.55);
    }
    #[test]
    fn rejects_other_symbols() {
        assert!(validate_symbol("ETHUSDT").is_err());
        assert!(validate_symbol("BTCUSDT").is_ok());
    }
    #[test]
    fn parses_websocket_kline() {
        let v = r#"{"topic":"kline.1.BTCUSDT","data":[{"start":1700000000000,"open":"1","high":"2","low":"0.5","close":"1.5","volume":"10"}]}"#;
        assert!(matches!(parse_public_event(v), Some(BybitWsEvent::Kline(_))));
    }
    #[test]
    fn signs_using_bybit_v5_payload_order() {
        let c = BybitCredentials { api_key: "key".into(), api_secret: "secret".into() };
        assert_eq!(sign_read_request(&c, 1_000, "category=linear&symbol=BTCUSDT").len(), 64);
    }

    #[test]
    fn paper_only_wins_even_if_live_mirroring_were_enabled() {
        let error = validate_live_order_policy(true, true).expect_err("PAPER_ONLY must block live orders");
        assert!(error.to_string().contains("PAPER_ONLY"));
    }

    #[tokio::test]
    async fn production_order_boundary_blocks_before_any_network_request() {
        let client = loopback_client("http://127.0.0.1:1");
        let error = client
            .place_live_mirror_order(true, 0.001, 43_500.0, false, true, "BLOCKED")
            .await
            .expect_err("PAPER_ONLY must block before contacting the endpoint");
        assert!(error.to_string().contains("PAPER_ONLY"));
    }

    #[tokio::test]
    async fn test_adapter_rejects_non_loopback_endpoint() {
        let client = loopback_client("https://api.bybit.com");
        let error = client
            .place_test_mirror_order(true, 0.001, 43_500.0, false, true, "TEST")
            .await
            .expect_err("test adapter must reject real Bybit endpoints");
        assert!(error.to_string().contains("loopback"));
    }

    #[tokio::test]
    async fn place_live_mirror_order_handles_110043_and_places_order() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping loopback Bybit fixture: {error}");
                return;
            }
            Err(error) => panic!("failed to bind loopback Bybit fixture: {error}"),
        };
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.contains("/v5/position/switch-mode") {
                    r#"{"retCode":110025,"retMsg":"Position mode is not modified","result":{}}"#
                } else if first_line.contains("/v5/position/switch-isolated") {
                    r#"{"retCode":110026,"retMsg":"Cross/isolated margin mode is not modified","result":{}}"#
                } else if first_line.contains("/v5/position/set-leverage") {
                    r#"{"retCode":110043,"retMsg":"Set leverage not modified","result":{}}"#
                } else if first_line.contains("/v5/order/create") {
                    r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"test-order-123"}}"#
                } else if first_line.contains("/v5/order/realtime") {
                    r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"test-order-123","orderStatus":"Filled","cumExecQty":"0.001"}]}}"#
                } else {
                    r#"{"retCode":0,"retMsg":"OK","result":{}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = BybitClient {
            http: reqwest::Client::new(),
            base: format!("http://{addr}"),
            creds: Some(BybitCredentials { api_key: "test-key".into(), api_secret: "test-secret".into() }),
            latest_bbo: Arc::new(RwLock::new(None)),
            latest_rest_quote: Arc::new(RwLock::new(None)),
            last_rest_quote_attempt: Arc::new(RwLock::new(None)),
            rest_gate: Arc::new(Mutex::new(tokio::time::Instant::now() - Duration::from_secs(1))),
        };

        let res = client
            .place_test_mirror_order(true, 0.001, 43500.0, false, true, "TEST")
            .await
            .expect("place_live_mirror_order should succeed even with 110025/110026/110043");
        assert_eq!(res["result"]["orderId"].as_str(), Some("test-order-123"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn place_live_mirror_order_exit_handles_110043_and_places_reduce_only_order() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                eprintln!("skipping loopback Bybit fixture: {error}");
                return;
            }
            Err(error) => panic!("failed to bind loopback Bybit fixture: {error}"),
        };
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.contains("/v5/position/switch-isolated") {
                    r#"{"retCode":110026,"retMsg":"Cross/isolated margin mode is not modified","result":{}}"#
                } else if first_line.contains("/v5/position/set-leverage") {
                    r#"{"retCode":110043,"retMsg":"Set leverage not modified","result":{}}"#
                } else if first_line.contains("/v5/order/create") {
                    r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"test-exit-456"}}"#
                } else if first_line.contains("/v5/order/realtime") {
                    r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"test-exit-456","orderStatus":"Filled","cumExecQty":"0.001"}]}}"#
                } else {
                    r#"{"retCode":0,"retMsg":"OK","result":{}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = BybitClient {
            http: reqwest::Client::new(),
            base: format!("http://{addr}"),
            creds: Some(BybitCredentials { api_key: "test-key".into(), api_secret: "test-secret".into() }),
            latest_bbo: Arc::new(RwLock::new(None)),
            latest_rest_quote: Arc::new(RwLock::new(None)),
            last_rest_quote_attempt: Arc::new(RwLock::new(None)),
            rest_gate: Arc::new(Mutex::new(tokio::time::Instant::now() - Duration::from_secs(1))),
        };

        let res = client
            .place_test_mirror_order(false, 0.001, 43550.0, true, true, "EXIT")
            .await
            .expect("reduce_only exit should succeed even with 110026/110043");
        assert_eq!(res["result"]["orderId"].as_str(), Some("test-exit-456"));
        server.await.unwrap();
    }
}
