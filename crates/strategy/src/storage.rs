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
        );",
    )?;
    Ok(conn)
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

/// Stores provisional long/short research results while the causal AI decision
/// gate is pending. These records are display-only and are never promotion inputs.
pub fn save_pending_strategy_preview(root: &Path, _symbol: &str, results: &[BacktestResult]) -> Result<()> {
    let conn = open_param_db(root)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pending_strategy_previews (
            symbol TEXT NOT NULL, rank INTEGER NOT NULL, interval INTEGER NOT NULL,
            direction TEXT NOT NULL, params_json TEXT NOT NULL, result_json TEXT NOT NULL,
            reason TEXT NOT NULL, created_at INTEGER NOT NULL,
            PRIMARY KEY(symbol, rank)
        );",
    )?;
    conn.execute("DELETE FROM pending_strategy_previews WHERE symbol = ?1", params![tr_data::BYBIT_SYMBOL])?;
    for (rank, result) in results.iter().enumerate() {
        conn.execute(
            "INSERT INTO pending_strategy_previews(symbol,rank,interval,direction,params_json,result_json,reason,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,unixepoch())",
            params![
                tr_data::BYBIT_SYMBOL,
                rank as i64,
                result.interval as i64,
                format!("{:?}", result.params.direction),
                serde_json::to_string(&result.params)?,
                serde_json::to_string(result)?,
                "AI_DIRECTION_PENDING"
            ],
        )?;
    }
    Ok(())
}

pub fn load_pending_strategy_preview(root: &Path, _symbol: &str) -> Vec<BacktestResult> {
    let Ok(conn) = open_param_db(root) else { return Vec::new() };
    let Ok(mut stmt) =
        conn.prepare("SELECT result_json FROM pending_strategy_previews WHERE symbol = ?1 ORDER BY rank ASC")
    else {
        return Vec::new();
    };
    stmt.query_map(params![tr_data::BYBIT_SYMBOL], |row| row.get::<_, String>(0))
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|raw| serde_json::from_str::<BacktestResult>(&raw).ok())
        .collect()
}

/// Remove the display-only preview once a causal AI-gated cycle has completed.
pub fn clear_pending_strategy_preview(root: &Path, _symbol: &str) -> Result<()> {
    let conn = open_param_db(root)?;
    conn.execute("DELETE FROM pending_strategy_previews WHERE symbol = ?1", params![tr_data::BYBIT_SYMBOL])?;
    Ok(())
}

/// Durable audit record for every qualified interval winner and ranked candidate
/// supplied by an optimization cycle. Results are append-only for later analysis.
pub fn save_winning_strategy(root: &Path, symbol: &str, res: &BacktestResult, rank: usize, source: &str) -> Result<()> {
    // A winner must have a completed trade and satisfy the same promotion gate
    // used by the optimizer. This is the final persistence boundary, so stale
    // callers cannot label zero-trade or unqualified results as winners.
    if !crate::optimizer::is_promotion_eligible(res) {
        return Ok(());
    }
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
    rank: usize,
    source: &str,
) -> Result<()> {
    if !crate::optimizer::is_promotion_eligible(combined) {
        return Ok(());
    }
    let conn = open_param_db(root)?;
    let created_at = chrono::Utc::now().timestamp();
    let mut long_result = combined.clone();
    long_result.interval = interval;
    long_result.params = long_params.clone();
    let mut short_result = combined.clone();
    short_result.interval = interval;
    short_result.params = short_params.clone();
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
        let result = serde_json::from_str::<BacktestResult>(&result_json).ok()?;
        if !crate::optimizer::is_promotion_eligible(&result) {
            return None;
        }
        let params = serde_json::from_str::<StrategyParams>(&params_json).ok()?;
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
            if !crate::optimizer::is_promotion_eligible(&result) {
                interval = None;
                break;
            }
            let Ok(params) = serde_json::from_str::<StrategyParams>(&params_json) else {
                interval = None;
                break;
            };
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
            combined = Some(result);
        }
        if let (Some(interval), Some(long), Some(short), Some(result)) = (interval, long, short, combined)
            && (4..=14).contains(&interval)
        {
            return Some((interval, long, short, result));
        }
    }
    None
}

/// Loads the best currently persisted, promotion-qualified BTCUSDT result.
/// The JSON summary is only a cache; SQLite is authoritative and survives a
/// research-cycle reset of `backtest_stats.json`.
pub fn load_promoted_stats(root: &Path, _symbol: &str) -> Option<BacktestStatsRecord> {
    let conn = open_param_db(root).ok()?;
    let mut stmt = conn
        .prepare(
            "SELECT created_at, result_json FROM winning_strategies
             WHERE symbol = ?1 AND source = 'unified_long_short_winner'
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
        if !crate::optimizer::is_promotion_eligible(&result) {
            continue;
        }
        latest_batch.get_or_insert(created_at);
        if Some(created_at) != latest_batch {
            break;
        }
        let record = BacktestStatsRecord {
            interval: crate::optimizer::normalize_strategy_interval(result.interval),
            return_pct: result.total_return_pct,
            win_rate: result.win_rate,
            profit_factor: result.profit_factor,
            total_trades: result.total_trades,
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
    if res.total_trades == 0 || !res.total_return_pct.is_finite() || res.total_return_pct <= 0.0 {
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
        let _ = save_symbol_strategy(root, &config);
        Ok(config)
    } else {
        Ok(SymbolPaperConfig {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: STRATEGY_INTERVALS[0],
            mode: "PAPER".to_string(),
            params: StrategyParams::default(),
            short_params: None,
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
        result.total_trades = 3;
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
        let _ = std::fs::remove_dir_all(root);
    }
}
