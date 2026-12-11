//! SQLite cache of bars so the terminal can paint instantly from disk on cold start
//! and refresh from the network afterwards.

use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, params};
use tr_core::{Bar, Timeframe};

pub struct BarCache {
    conn: Connection,
}

/// A persisted Bybit linear-perpetual funding settlement.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FundingEvent {
    pub ts: i64,
    pub rate: f64,
}

/// The only market-data cache accepted by the Bybit BTC bot: real BTCUSDT linear 1m bars
/// within the rolling five-day testing window plus real indicator warmup. The database is authoritative; callers should not
/// make a strategy decision until this succeeds.
#[cfg(not(target_arch = "wasm32"))]
impl BarCache {
    pub fn store_bybit_btc_1m(&mut self, bars: &[Bar]) -> Result<()> {
        let cutoff =
            chrono::Utc::now().timestamp() - crate::TESTING_WINDOW_SECONDS - crate::WARMUP_ONE_MINUTE_BARS as i64 * 60;
        let valid: Vec<Bar> = bars
            .iter()
            .copied()
            .filter(|b| b.ts >= cutoff && b.ts <= chrono::Utc::now().timestamp() && b.ts % 60 == 0)
            .collect();
        if valid.len() != bars.len() {
            tracing::warn!(
                received = bars.len(),
                accepted = valid.len(),
                "discarded Bybit bars outside the five-day BTCUSDT testing window plus warmup"
            );
        }
        self.store("BTCUSDT", Timeframe::M1, &valid)?;
        self.conn.execute("DELETE FROM bars WHERE symbol = 'BTCUSDT' AND tf = '1m' AND ts < ?1", params![cutoff])?;
        Ok(())
    }
}

impl BarCache {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS bars (
                symbol TEXT NOT NULL, tf TEXT NOT NULL, ts INTEGER NOT NULL,
                o REAL NOT NULL, h REAL NOT NULL, l REAL NOT NULL, c REAL NOT NULL, v REAL NOT NULL,
                PRIMARY KEY (symbol, tf, ts)
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS active_universe (
                symbol TEXT PRIMARY KEY,
                updated_ts INTEGER NOT NULL
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS market_events (
                symbol TEXT NOT NULL, kind TEXT NOT NULL, ts INTEGER NOT NULL,
                payload TEXT NOT NULL, PRIMARY KEY (symbol, kind, ts)
            ) WITHOUT ROWID;",
        )?;
        Ok(Self { conn })
    }

    pub fn store_market_event(&mut self, kind: &str, ts: i64, payload: &str) -> Result<()> {
        self.conn.execute("INSERT INTO market_events(symbol,kind,ts,payload) VALUES ('BTCUSDT',?1,?2,?3) ON CONFLICT(symbol,kind,ts) DO UPDATE SET payload=excluded.payload", params![kind, ts, payload])?;
        Ok(())
    }

    /// Loads persisted Bybit market events in chronological order for causal
    /// execution replay. BBO and funding events are retained separately from
    /// candle data so a backtest can use the same observable data as paper.
    pub fn load_market_events(&self, kind: &str, start_ts: i64, end_ts: i64) -> Result<Vec<(i64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT ts,payload FROM market_events
             WHERE symbol='BTCUSDT' AND kind=?1 AND ts>=?2 AND ts<=?3
             ORDER BY ts ASC",
        )?;
        let rows = stmt.query_map(params![kind, start_ts, end_ts], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Loads valid funding settlements in time order. The market_events primary
    /// key makes ingestion idempotent; this method also de-duplicates malformed
    /// duplicate payloads defensively for restart-safe accounting.
    pub fn load_funding_events(&self, start_ts: i64, end_ts: i64) -> Result<Vec<FundingEvent>> {
        let mut out = Vec::new();
        for (ts, payload) in self.load_market_events("funding", start_ts, end_ts)? {
            let rate = serde_json::from_str::<serde_json::Value>(&payload)
                .ok()
                .and_then(|v| v.get("rate").and_then(|r| r.as_f64()))
                .filter(|r| r.is_finite() && r.abs() < 0.1);
            if let Some(rate) = rate
                && !out.iter().any(|event: &FundingEvent| event.ts == ts)
            {
                out.push(FundingEvent { ts, rate });
            }
        }
        Ok(out)
    }

    pub fn store(&mut self, symbol: &str, tf: Timeframe, bars: &[Bar]) -> Result<()> {
        if !symbol.eq_ignore_ascii_case(crate::bybit::BYBIT_SYMBOL) {
            anyhow::bail!("only BTCUSDT market data may be persisted");
        }
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare_cached(
                "INSERT INTO bars (symbol, tf, ts, o, h, l, c, v) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT (symbol, tf, ts) DO UPDATE SET o = excluded.o, h = excluded.h, l = excluded.l,
                   c = excluded.c, v = excluded.v
                 WHERE bars.ts >= (strftime('%s', 'now') - 120) OR excluded.tf != '1m'",
            )?;
            for b in bars {
                st.execute(params![symbol, tf.label(), b.ts, b.open, b.high, b.low, b.close, b.volume])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Returns the newest bar timestamp stored for `(symbol, tf)`, if any.
    pub fn latest_bar_ts(&self, symbol: &str, tf: Timeframe) -> Option<i64> {
        self.conn
            .query_row("SELECT MAX(ts) FROM bars WHERE symbol = ?1 AND tf = ?2", params![symbol, tf.label()], |r| {
                r.get::<_, Option<i64>>(0)
            })
            .ok()
            .flatten()
    }

    /// Returns the earliest stored Unix timestamp (`MIN(ts)`) for `symbol` and `tf`, used for historical backfill.
    pub fn earliest_bar_ts(&self, symbol: &str, tf: Timeframe) -> Option<i64> {
        self.conn
            .query_row("SELECT MIN(ts) FROM bars WHERE symbol = ?1 AND tf = ?2", params![symbol, tf.label()], |r| {
                r.get::<_, Option<i64>>(0)
            })
            .ok()
            .flatten()
    }

    /// Returns the total number of stored bars for `symbol` and `tf`, used to check the five-day-plus-warmup backfill threshold.
    pub fn bar_count(&self, symbol: &str, tf: Timeframe) -> usize {
        self.conn
            .query_row("SELECT COUNT(*) FROM bars WHERE symbol = ?1 AND tf = ?2", params![symbol, tf.label()], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0)
            .max(0) as usize
    }

    /// The most recent `limit` cached bars, ascending.
    pub fn load(&self, symbol: &str, tf: Timeframe, limit: usize) -> Result<Vec<Bar>> {
        let mut st = self.conn.prepare_cached(
            "SELECT ts, o, h, l, c, v FROM bars WHERE symbol = ?1 AND tf = ?2 ORDER BY ts DESC LIMIT ?3",
        )?;
        let mut bars: Vec<Bar> = st
            .query_map(params![symbol, tf.label(), limit as i64], |r| {
                Ok(Bar::new(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        bars.reverse();
        Ok(bars)
    }

    /// Persists the fixed Bybit BTCUSDT universe in SQLite.
    pub fn save_active_universe(&mut self, symbols: &[String]) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM active_universe", [])?;
        {
            let mut st = tx.prepare_cached(
                "INSERT INTO active_universe (symbol, updated_ts) VALUES (?1, ?2)
                 ON CONFLICT (symbol) DO UPDATE SET updated_ts = excluded.updated_ts",
            )?;
            for sym in symbols {
                if !sym.eq_ignore_ascii_case(crate::bybit::BYBIT_SYMBOL) {
                    continue;
                }
                st.execute(params![crate::bybit::BYBIT_SYMBOL, now])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Loads the persisted active Bybit universe; it can only contain BTCUSDT.
    pub fn load_active_universe(&self) -> Result<Vec<String>> {
        let mut st = self.conn.prepare_cached("SELECT symbol FROM active_universe WHERE symbol = 'BTCUSDT'")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows.flatten() {
            if r.eq_ignore_ascii_case(crate::bybit::BYBIT_SYMBOL)
                && !out.contains(&crate::bybit::BYBIT_SYMBOL.to_string())
            {
                out.push(crate::bybit::BYBIT_SYMBOL.to_string());
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod universe_tests {
    use super::*;

    #[test]
    fn active_universe_is_btc_only() {
        let mut cache = BarCache::open_in_memory().unwrap();
        cache.save_active_universe(&["BTCUSDT".into(), "ETHUSDT".into(), "MRNA-USD".into()]).unwrap();
        let loaded = cache.load_active_universe().unwrap();
        assert_eq!(loaded, vec!["BTCUSDT".to_string()]);
    }

    #[test]
    fn latest_bar_ts_returns_max_ts_without_duplicates() {
        let mut cache = BarCache::open_in_memory().unwrap();
        let b1 = Bar::new(1_700_000_000, 100.0, 101.0, 99.0, 100.5, 10.0);
        let b2 = Bar::new(1_700_000_060, 100.5, 102.0, 100.0, 101.5, 12.0);
        cache.store("BTCUSDT", Timeframe::M1, &[b1, b2]).unwrap();
        // Upserting the same timestamp updates in-place with zero duplicates.
        let b2_upd = Bar::new(1_700_000_060, 100.5, 102.5, 100.0, 102.0, 15.0);
        cache.store("BTCUSDT", Timeframe::M1, &[b2_upd]).unwrap();
        assert_eq!(cache.latest_bar_ts("BTCUSDT", Timeframe::M1), Some(1_700_000_060));
        assert_eq!(cache.load("BTCUSDT", Timeframe::M1, 10).unwrap().len(), 2);
    }

    #[test]
    fn funding_events_are_idempotent_and_ordered() {
        let mut cache = BarCache::open_in_memory().unwrap();
        cache.store_market_event("funding", 300, r#"{"rate":0.001}"#).unwrap();
        cache.store_market_event("funding", 100, r#"{"rate":-0.0005}"#).unwrap();
        cache.store_market_event("funding", 300, r#"{"rate":0.002}"#).unwrap();
        let events = cache.load_funding_events(0, 400).unwrap();
        assert_eq!(events, vec![FundingEvent { ts: 100, rate: -0.0005 }, FundingEvent { ts: 300, rate: 0.002 }]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_and_load_recent() {
        let mut c = BarCache::open_in_memory().unwrap();
        let bars: Vec<Bar> = (0..50).map(|i| Bar::new(i * 60, 1.0, 2.0, 0.5, 1.5, 10.0)).collect();
        c.store("BTCUSDT", Timeframe::M1, &bars).unwrap();
        c.store("BTCUSDT", Timeframe::M1, &[Bar::new(49 * 60, 1.0, 3.0, 0.5, 2.5, 11.0)]).unwrap();
        let got = c.load("BTCUSDT", Timeframe::M1, 10).unwrap();
        assert_eq!(got.len(), 10);
        assert_eq!(got[0].ts, 40 * 60);
        assert_eq!(got[9].close, 1.5);
        assert!(c.load("BTCUSDT", Timeframe::M5, 10).unwrap().is_empty());
    }
}
