use crate::model::{BacktestResult, DEFAULT_TESTING_BALANCE, StrategyParams, SymbolPaperConfig, TradingSystemConfig};
use crate::optimizer::STRATEGY_INTERVALS;
use anyhow::{Context, Result};
use rusqlite::params;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BacktestStatsRecord {
    pub interval: usize,
    pub return_pct: f64,
    pub win_rate: f64,
    pub profit_factor: f64,
    pub total_trades: usize,
    pub cum_pnl_usd: f64,
}

/// A profitable parameter set retained for warm-starting future optimization runs.
#[derive(Debug, Clone)]
pub struct ProfitableParamSeed {
    pub interval: usize,
    pub params: StrategyParams,
    pub return_pct: f64,
    pub total_trades: usize,
}

/// Persistent read-only Bybit execution used by the live-fill chart.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct LiveExecutionFill {
    pub exec_id: String,
    pub order_id: String,
    pub ts_ms: i64,
    pub side: String,
    pub price: f64,
    pub qty: f64,
    pub fee: f64,
    pub is_maker: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct LivePositionRisk {
    pub side: String,
    pub size: f64,
    pub entry_price: f64,
    pub stop_loss: f64,
    pub take_profit: f64,
}

pub fn save_live_position_risk(root: &Path, risk: Option<&LivePositionRisk>) -> Result<()> {
    let path = root.join("live_position_risk.json");
    if let Some(risk) = risk {
        std::fs::write(path, serde_json::to_vec_pretty(risk)?)?;
    } else if path.exists() {
        std::fs::rename(path, root.join("live_position_risk.cleared"))?;
    }
    Ok(())
}

pub fn load_live_position_risk(root: &Path) -> Option<LivePositionRisk> {
    serde_json::from_slice(&std::fs::read(root.join("live_position_risk.json")).ok()?).ok()
}

fn open_param_db(root: &Path) -> Result<rusqlite::Connection> {
    let path = root.join("bars.sqlite3");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = rusqlite::Connection::open(path)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS profitable_strategy_params (
            symbol TEXT NOT NULL, interval INTEGER NOT NULL, params_json TEXT NOT NULL,
            return_pct REAL NOT NULL, total_trades INTEGER NOT NULL, updated_at INTEGER NOT NULL,
            PRIMARY KEY(symbol, interval, params_json)
        );
        CREATE TABLE IF NOT EXISTS best_interval_evidence (
            symbol TEXT PRIMARY KEY, interval INTEGER NOT NULL, return_pct REAL NOT NULL,
            win_rate REAL NOT NULL, profit_factor REAL NOT NULL, total_trades INTEGER NOT NULL,
            jepa_enabled INTEGER NOT NULL DEFAULT 1, updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS interval_evidence (
            symbol TEXT NOT NULL, interval INTEGER NOT NULL, return_pct REAL NOT NULL,
            win_rate REAL NOT NULL, profit_factor REAL NOT NULL, total_trades INTEGER NOT NULL,
            jepa_enabled INTEGER NOT NULL DEFAULT 1, updated_at INTEGER NOT NULL,
            PRIMARY KEY(symbol, interval)
        );
        CREATE TABLE IF NOT EXISTS winning_strategies (
            id INTEGER PRIMARY KEY AUTOINCREMENT, symbol TEXT NOT NULL, interval INTEGER NOT NULL,
            direction TEXT NOT NULL, rank INTEGER NOT NULL, source TEXT NOT NULL,
            params_json TEXT NOT NULL, result_json TEXT NOT NULL, created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS optimizer_direction_runs (
            id INTEGER PRIMARY KEY AUTOINCREMENT, symbol TEXT NOT NULL, interval INTEGER NOT NULL,
            direction TEXT NOT NULL, candidate_count INTEGER NOT NULL, completed_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS live_execution_fills (
            exec_id TEXT PRIMARY KEY, order_id TEXT NOT NULL, ts_ms INTEGER NOT NULL,
            side TEXT NOT NULL, price REAL NOT NULL, qty REAL NOT NULL,
            fee REAL NOT NULL, is_maker INTEGER NOT NULL, stored_at INTEGER NOT NULL
        );",
    )?;
    Ok(conn)
}

/// Upserts actual Bybit fills by execution ID; repeated polling is idempotent.
pub fn save_live_execution_fills(root: &Path, fills: &[LiveExecutionFill]) -> Result<()> {
    let conn = open_param_db(root)?;
    let tx = conn.unchecked_transaction()?;
    for fill in fills {
        tx.execute(
            "INSERT INTO live_execution_fills(exec_id,order_id,ts_ms,side,price,qty,fee,is_maker,stored_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,unixepoch())
             ON CONFLICT(exec_id) DO UPDATE SET order_id=excluded.order_id,ts_ms=excluded.ts_ms,
             side=excluded.side,price=excluded.price,qty=excluded.qty,fee=excluded.fee,is_maker=excluded.is_maker",
            params![
                fill.exec_id,
                fill.order_id,
                fill.ts_ms,
                fill.side,
                fill.price,
                fill.qty,
                fill.fee,
                fill.is_maker as i64
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Returns only the latest completed-4m-candle anchor and preceding 24 hours.
pub fn load_live_execution_fills(root: &Path, anchor_ms: i64) -> Result<Vec<LiveExecutionFill>> {
    let conn = open_param_db(root)?;
    let cutoff = anchor_ms - 24 * 60 * 60 * 1_000;
    let mut stmt = conn.prepare(
        "SELECT exec_id,order_id,ts_ms,side,price,qty,fee,is_maker FROM live_execution_fills
         WHERE ts_ms >= ?1 AND ts_ms <= ?2 ORDER BY ts_ms ASC, exec_id ASC",
    )?;
    let rows = stmt.query_map(params![cutoff, anchor_ms], |row| {
        Ok(LiveExecutionFill {
            exec_id: row.get(0)?,
            order_id: row.get(1)?,
            ts_ms: row.get(2)?,
            side: row.get(3)?,
            price: row.get(4)?,
            qty: row.get(5)?,
            fee: row.get(6)?,
            is_maker: row.get::<_, i64>(7)? != 0,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Durable audit marker proving that both directional candidate pools were evaluated.
pub fn record_optimizer_direction_run(
    root: &Path,
    symbol: &str,
    interval: usize,
    direction: &str,
    candidate_count: usize,
) -> Result<()> {
    let conn = open_param_db(root)?;
    conn.execute(
        "INSERT INTO optimizer_direction_runs(symbol,interval,direction,candidate_count,completed_at) VALUES (?1,?2,?3,?4,unixepoch())",
        params![symbol, interval as i64, direction, candidate_count as i64],
    )?;
    Ok(())
}

/// Durable audit record for every qualified interval winner and ranked candidate
/// supplied by an optimization cycle. Results are append-only for later analysis.
pub fn save_winning_strategy(root: &Path, symbol: &str, res: &BacktestResult, rank: usize, source: &str) -> Result<()> {
    let conn = open_param_db(root)?;
    conn.execute(
        "INSERT INTO winning_strategies(symbol,interval,direction,rank,source,params_json,result_json,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,unixepoch())",
        params![
            symbol,
            res.interval as i64,
            format!("{:?}", res.params.direction),
            rank as i64,
            source,
            serde_json::to_string(&res.params)?,
            serde_json::to_string(res)?
        ],
    )?;
    Ok(())
}

/// Persist both sides of one unified long/short winner as one atomic research
/// batch. Both rows intentionally share the same interval, result, rank, and
/// timestamp so paper execution cannot load mismatched directional winners.
#[allow(clippy::too_many_arguments)]
pub fn save_unified_strategy_pair(
    root: &Path,
    symbol: &str,
    interval: usize,
    long_params: &StrategyParams,
    short_params: &StrategyParams,
    combined: &BacktestResult,
    long_result: &BacktestResult,
    short_result: &BacktestResult,
    rank: usize,
    source: &str,
) -> Result<()> {
    // Long and short are optimized independently and paired directly. A
    // rolling crypto window is never discarded solely because it has few trades.
    let _ = combined;
    if long_result.params.direction != crate::model::TradeDirection::Long
        || short_result.params.direction != crate::model::TradeDirection::Short
    {
        return Ok(());
    }
    let conn = open_param_db(root)?;
    let created_at = chrono::Utc::now().timestamp();
    for (params, result) in [(long_params, long_result), (short_params, short_result)] {
        conn.execute(
            "INSERT INTO winning_strategies(symbol,interval,direction,rank,source,params_json,result_json,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                symbol,
                interval as i64,
                format!("{:?}", params.direction),
                rank as i64,
                source,
                serde_json::to_string(params)?,
                serde_json::to_string(&result)?,
                created_at,
            ],
        )?;
    }
    // Keep the account-level replay separately identifiable. Directional rows
    // are used for params/audit; summary consumers must never mistake one side
    // for the unified account result.
    conn.execute(
        "INSERT INTO winning_strategies(symbol,interval,direction,rank,source,params_json,result_json,created_at)
         VALUES (?1,?2,'Combined',?3,?4,?5,?6,?7)",
        params![
            symbol,
            interval as i64,
            rank as i64,
            source,
            serde_json::to_string(long_params)?,
            serde_json::to_string(combined)?,
            created_at,
        ],
    )?;
    Ok(())
}

/// Persist the latest independently replayed long/short results for charting
/// and audit even when the pair is not promotion-qualified.  These rows are
/// never read by paper/live parameter loaders.
#[allow(clippy::too_many_arguments)]
pub fn save_unified_strategy_audit(
    root: &Path,
    symbol: &str,
    interval: usize,
    long_params: &StrategyParams,
    short_params: &StrategyParams,
    combined: &BacktestResult,
    long_result: &BacktestResult,
    short_result: &BacktestResult,
) -> Result<()> {
    let conn = open_param_db(root)?;
    let created_at = chrono::Utc::now().timestamp();
    for (params, result) in [(long_params, long_result), (short_params, short_result)] {
        conn.execute(
            "INSERT INTO winning_strategies(symbol,interval,direction,rank,source,params_json,result_json,created_at)
             VALUES (?1,?2,?3,0,'unified_long_short_audit',?4,?5,?6)",
            params![
                symbol,
                interval as i64,
                format!("{:?}", params.direction),
                serde_json::to_string(params)?,
                serde_json::to_string(result)?,
                created_at,
            ],
        )?;
    }
    conn.execute(
        "INSERT INTO winning_strategies(symbol,interval,direction,rank,source,params_json,result_json,created_at)
         VALUES (?1,?2,'Combined',0,'unified_long_short_audit',?3,?4,?5)",
        params![
            symbol,
            interval as i64,
            serde_json::to_string(long_params)?,
            serde_json::to_string(combined)?,
            created_at,
        ],
    )?;
    Ok(())
}

/// Loads a persisted, promotion-qualified strategy for an exact interval.
/// Research/config defaults are deliberately not valid backtest-chart inputs.
pub fn load_promoted_params(root: &Path, symbol: &str, interval: usize) -> Option<StrategyParams> {
    // Compatibility API: promotion is now a paired unified result. Return its
    // long side only for legacy callers; paper execution loads both sides.
    load_unified_promoted_params(root, symbol, interval).map(|(long, _short)| long)
}

/// Loads one side of the newest unified promotion-qualified pair. Standalone
/// directional rows are audit-only and can never be activated for paper.
pub fn load_promoted_params_for_direction(
    root: &Path,
    symbol: &str,
    interval: usize,
    direction: crate::model::TradeDirection,
) -> Option<StrategyParams> {
    let (long, short) = load_unified_promoted_params(root, symbol, interval)?;
    Some(match direction {
        crate::model::TradeDirection::Long => long,
        crate::model::TradeDirection::Short => short,
        crate::model::TradeDirection::Unified => long,
    })
}

/// Loads the two sides of one unified winner batch. A pair is valid only when
/// both directions share the requested interval and exact creation timestamp.
pub fn load_unified_promoted_params(
    root: &Path,
    symbol: &str,
    interval: usize,
) -> Option<(StrategyParams, StrategyParams)> {
    let conn = open_param_db(root).ok()?;
    let cutoff = chrono::Utc::now().timestamp() - 24 * 60 * 60;
    let requested_interval = crate::optimizer::normalize_strategy_interval(interval);
    let mut stmt = conn
        .prepare(
            "SELECT created_at,direction,params_json,result_json FROM winning_strategies
             WHERE symbol = ?1 AND source = 'unified_long_short_winner' AND interval = ?2 AND created_at >= ?3
             ORDER BY created_at DESC",
        )
        .ok()?;
    let rows = stmt
        .query_map(params![symbol, requested_interval as i64, cutoff], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
        })
        .ok()?;
    let mut latest_batch = None;
    let mut long = None;
    let mut short = None;
    for row in rows.flatten() {
        let (created_at, direction, params_json, result_json) = row;
        if latest_batch.is_none() {
            latest_batch = Some(created_at);
        }
        if Some(created_at) != latest_batch {
            break;
        }
        let params = serde_json::from_str::<StrategyParams>(&params_json).ok()?;
        let result = serde_json::from_str::<BacktestResult>(&result_json).ok()?;
        if direction != "Combined" && result.params.direction != params.direction {
            return None;
        }
        match direction.as_str() {
            "Long" => long = Some(params),
            "Short" => short = Some(params),
            _ => {}
        }
    }
    Some((long?, short?))
}

/// Loads the newest complete unified long/short winner for the symbol.
///
/// This is intentionally not interval-selected: the latest persisted winner
/// is the source of truth for paper trading.  Incomplete or invalid batches
/// are skipped so a transient/legacy row can never activate a one-sided
/// strategy.
pub fn load_latest_unified_promoted(
    root: &Path,
    symbol: &str,
) -> Option<(usize, StrategyParams, StrategyParams, BacktestResult)> {
    type WinnerRow = (usize, String, String, String);
    type WinnerBatch = (i64, Vec<WinnerRow>);

    let conn = open_param_db(root).ok()?;
    let cutoff = chrono::Utc::now().timestamp() - 24 * 60 * 60;
    let mut stmt = conn
        .prepare(
            "SELECT created_at,interval,direction,params_json,result_json
             FROM winning_strategies
             WHERE symbol = ?1 AND source = 'unified_long_short_winner' AND created_at >= ?2
             ORDER BY created_at DESC, id DESC",
        )
        .ok()?;
    let rows = stmt
        .query_map(params![symbol, cutoff], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .ok()?;

    let mut batches: Vec<WinnerBatch> = Vec::new();
    for row in rows.flatten() {
        let (created_at, interval, direction, params_json, result_json) = row;
        if let Some((batch_ts, entries)) = batches.last_mut()
            && *batch_ts == created_at
        {
            entries.push((interval as usize, direction, params_json, result_json));
        } else {
            batches.push((created_at, vec![(interval as usize, direction, params_json, result_json)]));
        }
    }

    for (_, entries) in batches {
        let mut interval = None;
        let mut long = None;
        let mut short = None;
        let mut combined = None;
        for (entry_interval, direction, params_json, result_json) in entries {
            let Ok(result) = serde_json::from_str::<BacktestResult>(&result_json) else {
                interval = None;
                break;
            };
            let Ok(params) = serde_json::from_str::<StrategyParams>(&params_json) else {
                interval = None;
                break;
            };
            if direction != "Combined" && result.params.direction != params.direction {
                interval = None;
                break;
            }
            interval.get_or_insert(entry_interval);
            if interval != Some(entry_interval) {
                interval = None;
                break;
            }
            match direction.as_str() {
                "Long" if long.is_none() => long = Some(params),
                "Short" if short.is_none() => short = Some(params),
                _ => {}
            }
            if direction == "Combined" {
                combined = Some(result);
            }
        }
        if let (Some(interval), Some(long), Some(short), Some(result)) = (interval, long, short, combined)
            && (4..=14).contains(&interval)
        {
            return Some((interval, long, short, result));
        }
    }
    None
}

/// Loads the independently optimized Long and Short results from the newest
/// complete unified winner batch. These are research/audit trades, not the
/// one-position combined replay.
pub fn load_latest_unified_directional_results(root: &Path, symbol: &str) -> Option<(BacktestResult, BacktestResult)> {
    let conn = open_param_db(root).ok()?;
    let cutoff = chrono::Utc::now().timestamp() - 24 * 60 * 60;
    let mut stmt = conn
        .prepare(
            "SELECT created_at,direction,result_json FROM winning_strategies
             WHERE symbol=?1 AND source IN ('unified_long_short_winner','unified_long_short_audit') AND direction IN ('Long','Short') AND created_at>=?2
             ORDER BY created_at DESC,id DESC",
        )
        .ok()?;
    let rows = stmt
        .query_map(params![symbol, cutoff], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        })
        .ok()?;
    let mut batch = None;
    let mut long = None;
    let mut short = None;
    for row in rows.flatten() {
        let (created_at, direction, raw) = row;
        if batch.is_none() {
            batch = Some(created_at);
        }
        if batch != Some(created_at) {
            break;
        }
        let result = serde_json::from_str::<BacktestResult>(&raw).ok()?;
        match direction.as_str() {
            "Long" => long = Some(result),
            "Short" => short = Some(result),
            _ => {}
        }
    }
    Some((long?, short?))
}

/// Loads the best currently persisted, promotion-qualified BTCUSDT result.
/// The JSON summary is only a cache; SQLite is authoritative and survives a
/// research-cycle reset of `backtest_stats.json`.
pub fn load_promoted_stats(root: &Path, _symbol: &str) -> Option<BacktestStatsRecord> {
    let conn = open_param_db(root).ok()?;
    let mut stmt = conn
        .prepare(
            "SELECT created_at, result_json FROM winning_strategies
             WHERE symbol = ?1 AND source = 'unified_long_short_winner' AND direction = 'Combined'
             ORDER BY created_at DESC, rank ASC",
        )
        .ok()?;
    let rows = stmt
        .query_map(params![tr_data::BYBIT_SYMBOL], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))
        .ok()?;
    let mut best: Option<BacktestStatsRecord> = None;
    let mut latest_batch: Option<i64> = None;
    for (created_at, raw) in rows.flatten() {
        let Ok(result) = serde_json::from_str::<BacktestResult>(&raw) else { continue };
        latest_batch.get_or_insert(created_at);
        if Some(created_at) != latest_batch {
            break;
        }
        let record = BacktestStatsRecord {
            interval: crate::optimizer::normalize_strategy_interval(result.interval),
            return_pct: result.total_return_pct,
            win_rate: result.win_rate,
            profit_factor: result.profit_factor,
            total_trades: result.entry_campaign_count(),
            cum_pnl_usd: result.ending_equity - DEFAULT_TESTING_BALANCE,
        };
        let replace = best.as_ref().is_none_or(|current| {
            record.return_pct > current.return_pct
                || (record.return_pct == current.return_pct && record.total_trades > current.total_trades)
        });
        if replace {
            best = Some(record);
        }
    }
    best
}

/// Persist the latest completed result for every tested interval. The global winner is
/// stored separately by `save_backtest_stats`; this table preserves the complete sweep.
pub fn save_interval_evidence(root: &Path, _symbol: &str, res: &BacktestResult) -> Result<()> {
    let conn = open_param_db(root)?;
    conn.execute(
        "INSERT INTO interval_evidence(symbol,interval,return_pct,win_rate,profit_factor,total_trades,jepa_enabled,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,1,unixepoch())
         ON CONFLICT(symbol,interval) DO UPDATE SET return_pct=excluded.return_pct,
         win_rate=excluded.win_rate, profit_factor=excluded.profit_factor,
         total_trades=excluded.total_trades, jepa_enabled=1, updated_at=excluded.updated_at",
        params![tr_data::BYBIT_SYMBOL, res.interval as i64, res.total_return_pct, res.win_rate, res.profit_factor, res.total_trades as i64],
    )?;
    Ok(())
}

pub fn save_profitable_params(
    root: &Path,
    _symbol: &str,
    interval: usize,
    params_value: &StrategyParams,
    res: &BacktestResult,
) -> Result<()> {
    if !res.total_return_pct.is_finite()
        || res.total_return_pct <= 0.0
    {
        return Ok(());
    }
    let conn = open_param_db(root)?;
    let json = serde_json::to_string(params_value)?;
    conn.execute(
        "INSERT INTO profitable_strategy_params(symbol, interval, params_json, return_pct, total_trades, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, unixepoch())
         ON CONFLICT(symbol, interval, params_json) DO UPDATE SET
           return_pct = MAX(return_pct, excluded.return_pct),
           total_trades = MAX(total_trades, excluded.total_trades),
           updated_at = excluded.updated_at",
        params![tr_data::BYBIT_SYMBOL, interval as i64, json, res.total_return_pct, res.total_trades as i64],
    )?;
    Ok(())
}

pub fn load_profitable_params(root: &Path, _symbol: &str, limit: usize) -> Vec<ProfitableParamSeed> {
    let Ok(conn) = open_param_db(root) else { return Vec::new() };
    let Ok(mut stmt) = conn.prepare(
        "SELECT interval, params_json, return_pct, total_trades FROM profitable_strategy_params
         WHERE symbol = ?1 AND return_pct > 0 ORDER BY return_pct DESC, total_trades DESC LIMIT ?2",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![tr_data::BYBIT_SYMBOL, limit as i64], |row| {
        let raw: String = row.get(1)?;
        let parsed = serde_json::from_str::<StrategyParams>(&raw)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e)))?;
        Ok(ProfitableParamSeed {
            interval: row.get::<_, i64>(0)? as usize,
            params: parsed,
            return_pct: row.get(2)?,
            total_trades: row.get::<_, i64>(3)? as usize,
        })
    }) else {
        return Vec::new();
    };
    rows.filter_map(Result::ok).collect()
}

type StatsCacheMap = HashMap<(PathBuf, String), (Instant, Option<BacktestStatsRecord>)>;

static STATS_CACHE: OnceLock<Mutex<StatsCacheMap>> = OnceLock::new();

pub fn save_backtest_stats(root: &Path, symbol: &str, res: &BacktestResult) -> Result<()> {
    let slug = symbol_slug(symbol);
    let dir = root.join("strategies").join(&slug);
    std::fs::create_dir_all(&dir)?;
    let cum_pnl_usd = if res.ending_equity > 0.0 {
        res.ending_equity - DEFAULT_TESTING_BALANCE
    } else {
        DEFAULT_TESTING_BALANCE * (res.total_return_pct / 100.0)
    };
    let rec = BacktestStatsRecord {
        interval: res.interval,
        return_pct: res.total_return_pct,
        win_rate: res.win_rate,
        profit_factor: res.profit_factor,
        total_trades: res.total_trades,
        cum_pnl_usd,
    };
    std::fs::write(dir.join("backtest_stats.json"), serde_json::to_string_pretty(&rec)?)?;
    let conn = open_param_db(root)?;
    conn.execute(
        "INSERT INTO best_interval_evidence(symbol,interval,return_pct,win_rate,profit_factor,total_trades,jepa_enabled,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,1,unixepoch())
         ON CONFLICT(symbol) DO UPDATE SET interval=excluded.interval, return_pct=excluded.return_pct,
         win_rate=excluded.win_rate, profit_factor=excluded.profit_factor, total_trades=excluded.total_trades,
         jepa_enabled=1, updated_at=excluded.updated_at
         WHERE excluded.return_pct >= best_interval_evidence.return_pct",
        params![tr_data::BYBIT_SYMBOL, res.interval as i64, res.total_return_pct, res.win_rate, res.profit_factor, res.total_trades as i64],
    )?;
    if let Ok(mut guard) = STATS_CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock() {
        guard.insert((root.to_path_buf(), slug), (Instant::now(), Some(rec)));
    }
    Ok(())
}

/// Removes the UI's current-cycle summary before a new research run starts.
/// Detailed interval/candidate evidence remains in SQLite for auditability.
pub fn clear_backtest_stats(root: &Path, symbol: &str) -> Result<()> {
    let slug = symbol_slug(symbol);
    let path = root.join("strategies").join(slug).join("backtest_stats.json");
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if let Ok(mut guard) = STATS_CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock() {
        guard.insert((root.to_path_buf(), symbol_slug(symbol)), (Instant::now(), None));
    }
    Ok(())
}

pub fn load_backtest_stats(root: &Path, symbol: &str) -> Option<BacktestStatsRecord> {
    let slug = symbol_slug(symbol);
    let path = root.join("strategies").join(slug).join("backtest_stats.json");
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Cached loader for 60fps UI rendering paths (refreshes at most every 2s).
pub fn load_backtest_stats_cached(root: &Path, symbol: &str) -> Option<BacktestStatsRecord> {
    let slug = symbol_slug(symbol);
    let key = (root.to_path_buf(), slug);
    let cache = STATS_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some((ts, cached)) = guard.get(&key)
        && ts.elapsed() < Duration::from_secs(2)
    {
        return cached.clone();
    }
    let loaded = load_backtest_stats(root, symbol);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, (Instant::now(), loaded.clone()));
    }
    loaded
}

/// Maps any US/QFEX symbol representation (`"MRNA-USD"`, `"US.MRNA"`, `"MRNA US Equity"`, `"MRNA"`)
/// to its canonical strategy folder slug (`"US-MRNA"`).
pub fn symbol_slug(symbol: &str) -> String {
    let _ = symbol;
    "US-BTCUSDT".to_string()
}

pub fn slug_to_symbol(slug: &str) -> String {
    if slug == "US-BTCUSDT" { tr_data::BYBIT_SYMBOL.to_string() } else { String::new() }
}

pub fn load_trading_system(root: &Path) -> Result<TradingSystemConfig> {
    let path = root.join("trading_system.json");
    if path.exists() {
        let content = std::fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
        let mut config: TradingSystemConfig =
            serde_json::from_str(&content).with_context(|| format!("failed to parse {}", path.display()))?;
        config.active_symbol = tr_data::BYBIT_SYMBOL.to_string();
        config.active_symbols = vec![tr_data::BYBIT_SYMBOL.to_string()];
        config.market = "BYBIT_LINEAR".to_string();
        // Rewrite stale installs immediately so the on-disk config is authoritative too.
        let _ = save_trading_system(root, &config);
        Ok(config)
    } else {
        Ok(TradingSystemConfig::default())
    }
}

pub fn save_trading_system(root: &Path, config: &TradingSystemConfig) -> Result<()> {
    let path = root.join("trading_system.json");
    let content = serde_json::to_string_pretty(config)?;
    std::fs::write(&path, content)?;
    Ok(())
}

pub fn strategy_path(root: &Path, symbol: &str) -> PathBuf {
    let slug = symbol_slug(symbol);
    root.join("strategies").join(slug).join("paper.json")
}

pub fn load_symbol_strategy(root: &Path, symbol: &str) -> Result<SymbolPaperConfig> {
    let path = strategy_path(root, symbol);
    if path.exists() {
        let content = std::fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
        let mut config: SymbolPaperConfig =
            serde_json::from_str(&content).with_context(|| format!("failed to parse {}", path.display()))?;
        config.symbol = tr_data::BYBIT_SYMBOL.to_string();
        config.mode = "PAPER".to_string();
        config.interval = crate::optimizer::normalize_strategy_interval(config.interval);
        // Hard rule: every loaded paper configuration has independent Long and
        // Short defaults. Legacy files are upgraded immediately, never used as
        // a one-sided runtime configuration.
        if config.short_params.is_none() {
            let mut short = config.params.clone();
            short.direction = crate::model::TradeDirection::Short;
            config.short_params = Some(short);
        }
        let _ = save_symbol_strategy(root, &config);
        Ok(config)
    } else {
        let (long_params, short_params) = StrategyParams::default_pair();
        Ok(SymbolPaperConfig {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: STRATEGY_INTERVALS[0],
            mode: "PAPER".to_string(),
            params: long_params,
            short_params: Some(short_params),
            run_id: "DEFAULT".to_string(),
            updated_at: chrono::Utc::now().to_rfc3339(),
        })
    }
}

pub fn save_symbol_strategy(root: &Path, config: &SymbolPaperConfig) -> Result<()> {
    let mut canonical = config.clone();
    canonical.symbol = tr_data::BYBIT_SYMBOL.to_string();
    canonical.mode = "PAPER".to_string();
    let path = strategy_path(root, tr_data::BYBIT_SYMBOL);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut value = serde_json::to_value(&canonical)?;
    if canonical.short_params.is_none()
        && let Ok(existing) = std::fs::read_to_string(&path)
        && let Ok(existing_value) = serde_json::from_str::<serde_json::Value>(&existing)
        && let Some(short_params) = existing_value.get("short_params")
    {
        value["short_params"] = short_params.clone();
    }
    let content = serde_json::to_string_pretty(&value)?;
    std::fs::write(&path, content)?;
    Ok(())
}

pub fn list_configured_symbols(root: &Path) -> Vec<String> {
    let dir = root.join("strategies");
    let mut symbols = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir()
                && let Some(name) = entry.file_name().to_str()
                && !name.starts_with("AU-")
            {
                symbols.push(slug_to_symbol(name));
            }
        }
    }
    symbols.sort();
    symbols
}

#[cfg(test)]
mod profitable_seed_tests {
    use super::*;
    use crate::model::StrategyParams;
    use tr_core::Bar;

    #[test]
    fn profitable_params_round_trip_through_bars_db() {
        let root = std::env::temp_dir().join(format!("qfex_seed_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut result = crate::backtest::run_backtest(
            "MRNA-USD",
            4,
            &[Bar::new(0, 100.0, 101.0, 99.0, 100.5, 1.0); 40],
            &StrategyParams::default(),
            100.0,
            0.95,
            2.0,
            0.0,
        );
        result.total_trades = 4;
        result.total_return_pct = 2.5;
        save_profitable_params(&root, "MRNA-USD", 4, &StrategyParams::default(), &result).unwrap();
        let seeds = load_profitable_params(&root, "MRNA-USD", 10);
        assert_eq!(seeds.len(), 1);
        assert_eq!(seeds[0].interval, 4);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn paper_config_round_trips_independent_short_params() {
        let root = std::env::temp_dir().join(format!("paper_config_pair_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let short = StrategyParams {
            direction: crate::model::TradeDirection::Short,
            grid_lookback: 17,
            ..StrategyParams::default()
        };
        let config = SymbolPaperConfig {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: 4,
            mode: "PAPER".to_string(),
            params: StrategyParams::default(),
            short_params: Some(short.clone()),
            run_id: "PAIR-TEST".to_string(),
            updated_at: String::new(),
        };
        save_symbol_strategy(&root, &config).unwrap();
        let loaded = load_symbol_strategy(&root, tr_data::BYBIT_SYMBOL).unwrap();
        assert_eq!(loaded.short_params.as_ref().map(|p| p.direction), Some(crate::model::TradeDirection::Short));
        assert_eq!(loaded.short_params.as_ref().map(|p| p.grid_lookback), Some(17));
        assert_eq!(loaded.params.fast_sma_period, StrategyParams::default().fast_sma_period);
        assert_eq!(loaded.params.slow_sma_period, StrategyParams::default().slow_sma_period);
        assert_eq!(loaded.short_params.as_ref().map(|p| p.fast_sma_period), Some(short.fast_sma_period));
        assert_eq!(loaded.short_params.as_ref().map(|p| p.slow_sma_period), Some(short.slow_sma_period));
        let _ = std::fs::remove_dir_all(root);
    }
}
