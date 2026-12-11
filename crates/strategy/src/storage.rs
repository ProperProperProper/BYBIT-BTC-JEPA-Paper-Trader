use crate::agents::EquationRewrite;
use crate::model::{BacktestResult, DEFAULT_TESTING_BALANCE, StrategyParams, SymbolPaperConfig, TradingSystemConfig};
use crate::optimizer::STRATEGY_INTERVALS;
use crate::parity::ReplayManifest;
use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ResearchTaskStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Rejected,
    Promoted,
}
impl ResearchTaskStatus {
    fn text(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Rejected => "rejected",
            Self::Promoted => "promoted",
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResearchTask {
    pub id: String,
    pub hypothesis_type: String,
    pub params_json: String,
    pub config_json: String,
    pub source_start_ts: i64,
    pub source_end_ts: i64,
    pub source_candle_hash: String,
    pub status: ResearchTaskStatus,
    pub created_at: i64,
    pub updated_at: i64,
    pub claimed_at: Option<i64>,
    pub attempt_count: u32,
    pub error: Option<String>,
    pub result_manifest_ref: Option<String>,
}
#[derive(Debug, Clone)]
pub struct NewResearchTask {
    pub id: String,
    pub hypothesis_type: String,
    pub params_json: String,
    pub config_json: String,
    pub source_start_ts: i64,
    pub source_end_ts: i64,
    pub source_candle_hash: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BacktestStatsRecord {
    pub interval: usize,
    pub return_pct: f64,
    pub win_rate: f64,
    pub profit_factor: f64,
    pub total_trades: usize,
    pub cum_pnl_usd: f64,
    #[serde(default)]
    pub campaign_count: usize,
    #[serde(default)]
    pub fill_count: usize,
    #[serde(default)]
    pub build_hash: String,
    #[serde(default)]
    pub config_hash: String,
    #[serde(default)]
    pub recorded_at: i64,
}

fn result_metadata(res: &BacktestResult) -> (String, String) {
    let build_hash = option_env!("GIT_COMMIT_HASH").unwrap_or(env!("CARGO_PKG_VERSION")).to_string();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(&res.params).unwrap_or_default().hash(&mut hasher);
    res.interval.hash(&mut hasher);
    let config_hash = format!("{:016x}", hasher.finish());
    (build_hash, config_hash)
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
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS research_runs (
            run_id TEXT PRIMARY KEY, symbol TEXT NOT NULL, interval INTEGER NOT NULL,
            scored_start_ts INTEGER, scored_end_ts INTEGER, input_rows INTEGER NOT NULL,
            scored_rows INTEGER NOT NULL, expected_scored_rows INTEGER NOT NULL,
            data_hash TEXT NOT NULL, manifest_json TEXT NOT NULL, created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS interval_evidence (
            symbol TEXT NOT NULL, interval INTEGER NOT NULL, return_pct REAL NOT NULL,
            win_rate REAL NOT NULL, profit_factor REAL NOT NULL, total_trades INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY(symbol, interval)
        );
        CREATE TABLE IF NOT EXISTS winning_strategies (
            id INTEGER PRIMARY KEY AUTOINCREMENT, symbol TEXT NOT NULL, interval INTEGER NOT NULL,
            direction TEXT NOT NULL, rank INTEGER NOT NULL, source TEXT NOT NULL,
            params_json TEXT NOT NULL, result_json TEXT NOT NULL, created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS equation_winning_strategies (
            id INTEGER PRIMARY KEY AUTOINCREMENT, symbol TEXT NOT NULL, interval INTEGER NOT NULL,
            strategy_id TEXT NOT NULL, rank INTEGER NOT NULL, source TEXT NOT NULL,
            rewrite_json TEXT NOT NULL, result_json TEXT NOT NULL, evidence_json TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS optimizer_direction_runs (
            id INTEGER PRIMARY KEY AUTOINCREMENT, symbol TEXT NOT NULL, interval INTEGER NOT NULL,
            direction TEXT NOT NULL, candidate_count INTEGER NOT NULL, completed_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS live_execution_fills (
            exec_id TEXT PRIMARY KEY, order_id TEXT NOT NULL, ts_ms INTEGER NOT NULL,
            side TEXT NOT NULL, price REAL NOT NULL, qty REAL NOT NULL,
            fee REAL NOT NULL, is_maker INTEGER NOT NULL, stored_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS research_tasks (
            id TEXT PRIMARY KEY, hypothesis_type TEXT NOT NULL, params_json TEXT NOT NULL,
            config_json TEXT NOT NULL, source_start_ts INTEGER NOT NULL, source_end_ts INTEGER NOT NULL,
            source_candle_hash TEXT NOT NULL, status TEXT NOT NULL, created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL, claimed_at INTEGER, attempt_count INTEGER NOT NULL DEFAULT 0,
            error TEXT, result_manifest_ref TEXT
        );",
    )?;
    // The production contract is a single four-minute interval.  Older
    // workers wrote 5/7-minute rows into these tables; remove them whenever
    // the database is opened so stale evidence cannot influence selection or
    // dashboard reads.
    conn.execute("DELETE FROM interval_evidence WHERE interval != 4", [])?;
    conn.execute("DELETE FROM best_interval_evidence WHERE interval != 4", [])?;
    conn.execute("DELETE FROM profitable_strategy_params WHERE interval != 4", [])?;
    conn.execute("DELETE FROM winning_strategies WHERE interval != 4", [])?;
    conn.execute("DELETE FROM equation_winning_strategies WHERE interval != 4", [])?;
    conn.execute("DELETE FROM optimizer_direction_runs WHERE interval != 4", [])?;
    Ok(conn)
}

pub fn enqueue_research_task(root: &Path, t: &NewResearchTask, now: i64) -> Result<bool> {
    let c = open_param_db(root)?;
    Ok(c.execute("INSERT OR IGNORE INTO research_tasks(id,hypothesis_type,params_json,config_json,source_start_ts,source_end_ts,source_candle_hash,status,created_at,updated_at)VALUES(?1,?2,?3,?4,?5,?6,?7,'queued',?8,?8)",params![t.id,t.hypothesis_type,t.params_json,t.config_json,t.source_start_ts,t.source_end_ts,t.source_candle_hash,now])?==1)
}
pub fn claim_research_task(root: &Path, _worker: &str, lease: Duration) -> Result<Option<ResearchTask>> {
    let now = chrono::Utc::now().timestamp();
    let mut c = open_param_db(root)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE research_tasks SET status='queued',claimed_at=NULL WHERE status='running' AND updated_at<=?1",
        params![now - lease.as_secs() as i64],
    )?;
    let id: Option<String> = tx
        .query_row("SELECT id FROM research_tasks WHERE status='queued' ORDER BY created_at,id LIMIT 1", [], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(id) = id else {
        tx.commit()?;
        return Ok(None);
    };
    tx.execute("UPDATE research_tasks SET status='running',updated_at=?1,claimed_at=?1,attempt_count=attempt_count+1,error=NULL WHERE id=?2",params![now,id])?;
    let t=tx.query_row("SELECT id,hypothesis_type,params_json,config_json,source_start_ts,source_end_ts,source_candle_hash,status,created_at,updated_at,claimed_at,attempt_count,error,result_manifest_ref FROM research_tasks WHERE id=?1",params![id],|r|Ok(ResearchTask{id:r.get(0)?,hypothesis_type:r.get(1)?,params_json:r.get(2)?,config_json:r.get(3)?,source_start_ts:r.get(4)?,source_end_ts:r.get(5)?,source_candle_hash:r.get(6)?,status:match r.get::<_,String>(7)?.as_str(){"queued"=>ResearchTaskStatus::Queued,"running"=>ResearchTaskStatus::Running,"completed"=>ResearchTaskStatus::Completed,"failed"=>ResearchTaskStatus::Failed,"rejected"=>ResearchTaskStatus::Rejected,"promoted"=>ResearchTaskStatus::Promoted,_=>ResearchTaskStatus::Failed},created_at:r.get(8)?,updated_at:r.get(9)?,claimed_at:r.get(10)?,attempt_count:r.get::<_,i64>(11)?as u32,error:r.get(12)?,result_manifest_ref:r.get(13)?}))?;
    tx.commit()?;
    Ok(Some(t))
}
pub fn finish_research_task(
    root: &Path,
    id: &str,
    status: ResearchTaskStatus,
    error: Option<&str>,
    manifest: Option<&str>,
) -> Result<bool> {
    let c = open_param_db(root)?;
    Ok(c.execute("UPDATE research_tasks SET status=?1,updated_at=unixepoch(),error=?2,result_manifest_ref=?3 WHERE id=?4 AND status='running'",params![status.text(),error,manifest,id])?==1)
}

/// Append an immutable machine-readable manifest for a completed replay.
/// Reusing a run id is rejected: evidence must never be silently overwritten.
pub fn save_replay_manifest(root: &Path, manifest: &ReplayManifest) -> Result<()> {
    let dir = root.join("strategies").join(symbol_slug(&manifest.symbol));
    std::fs::create_dir_all(&dir)?;
    let json = serde_json::to_string_pretty(manifest)?;
    std::fs::write(dir.join(format!("replay_manifest_{}.json", manifest.run_id)), &json)?;
    let conn = open_param_db(root)?;
    let inserted = conn.execute(
        "INSERT OR IGNORE INTO research_runs(run_id,symbol,interval,scored_start_ts,scored_end_ts,input_rows,scored_rows,expected_scored_rows,data_hash,manifest_json,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![manifest.run_id, manifest.symbol, manifest.interval_minutes as i64,
            manifest.scored_start_ts, manifest.scored_end_ts, manifest.input_rows as i64,
            manifest.scored_rows as i64, manifest.expected_scored_rows as i64,
            manifest.data_hash, json, manifest.created_at_ts],
    )?;
    if inserted == 0 {
        anyhow::bail!("research run id already exists: {}", manifest.run_id);
    }
    Ok(())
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

/// Durable append-only record for an equation rewrite that passed the
/// equation-specific OOS promotion gate.  The rewrite and its search evidence
/// are stored separately from the legacy parameter winner schema so old
/// loaders cannot accidentally activate an equation as ordinary parameters.
pub fn save_equation_winning_strategy(
    root: &Path,
    symbol: &str,
    rewrite: &EquationRewrite,
    result: &BacktestResult,
    evidence_json: &str,
    rank: usize,
    source: &str,
) -> Result<()> {
    let conn = open_param_db(root)?;
    conn.execute(
        "INSERT INTO equation_winning_strategies(symbol,interval,strategy_id,rank,source,rewrite_json,result_json,evidence_json,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,unixepoch())",
        params![
            symbol,
            result.interval as i64,
            rewrite.strategy_id,
            rank as i64,
            source,
            serde_json::to_string(rewrite)?,
            serde_json::to_string(result)?,
            evidence_json,
        ],
    )?;
    Ok(())
}

/// Persist the long-only winner. The legacy short arguments remain in the
/// signature for source compatibility with older callers, but are ignored and
/// never serialized.
#[allow(clippy::too_many_arguments)]
pub fn save_unified_strategy_pair(
    root: &Path,
    symbol: &str,
    interval: usize,
    long_params: &StrategyParams,
    _short_params: &StrategyParams,
    _combined: &BacktestResult,
    long_result: &BacktestResult,
    _short_result: &BacktestResult,
    rank: usize,
    source: &str,
) -> Result<()> {
    if long_result.params.direction != crate::model::TradeDirection::Long {
        return Ok(());
    }
    let conn = open_param_db(root)?;
    let created_at = chrono::Utc::now().timestamp();
    conn.execute(
        "INSERT INTO winning_strategies(symbol,interval,direction,rank,source,params_json,result_json,created_at)
         VALUES (?1,?2,'Long',?3,?4,?5,?6,?7)",
        params![
            symbol,
            interval as i64,
            rank as i64,
            source,
            serde_json::to_string(long_params)?,
            serde_json::to_string(long_result)?,
            created_at
        ],
    )?;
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
            serde_json::to_string(long_result)?,
            created_at,
        ],
    )?;
    Ok(())
}

/// Persist the latest long-only research result for charting/audit.
#[allow(clippy::too_many_arguments)]
pub fn save_unified_strategy_audit(
    root: &Path,
    symbol: &str,
    interval: usize,
    long_params: &StrategyParams,
    _short_params: &StrategyParams,
    _combined: &BacktestResult,
    long_result: &BacktestResult,
    _short_result: &BacktestResult,
) -> Result<()> {
    let conn = open_param_db(root)?;
    let created_at = chrono::Utc::now().timestamp();
    conn.execute(
        "INSERT INTO winning_strategies(symbol,interval,direction,rank,source,params_json,result_json,created_at)
         VALUES (?1,?2,'Long',0,'long_only_audit',?3,?4,?5)",
        params![
            symbol,
            interval as i64,
            serde_json::to_string(long_params)?,
            serde_json::to_string(long_result)?,
            created_at
        ],
    )?;
    conn.execute(
        "INSERT INTO winning_strategies(symbol,interval,direction,rank,source,params_json,result_json,created_at)
         VALUES (?1,?2,'Combined',0,'unified_long_short_audit',?3,?4,?5)",
        params![
            symbol,
            interval as i64,
            serde_json::to_string(long_params)?,
            serde_json::to_string(long_result)?,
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
    let (long, _short) = load_unified_promoted_params(root, symbol, interval)?;
    let _ = direction;
    Some(long)
}

/// Loads the long-only winner. The tuple return is retained for old callers;
/// both values are the persisted long parameters and no short row is read.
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
            "Short" => continue,
            _ => {}
        }
    }
    let long = long?;
    Some((long.clone(), long))
}

/// Loads the newest long-only winner for the symbol. The compatibility tuple
/// repeats the long parameters; no short parameters are persisted or loaded.
///
/// This is intentionally not interval-selected: the latest persisted winner
/// is the source of truth for paper trading.  Incomplete or invalid batches
/// are skipped so a transient/legacy row can never activate a one-sided
/// strategy.
pub fn load_latest_unified_promoted_with_created_at(
    root: &Path,
    symbol: &str,
) -> Option<(usize, StrategyParams, StrategyParams, BacktestResult, i64)> {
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

    for (created_at, entries) in batches {
        let mut interval = None;
        let mut long = None;
        let mut combined = None;
        for (entry_interval, direction, params_json, result_json) in entries {
            let Ok(result) = serde_json::from_str::<BacktestResult>(&result_json) else {
                interval = None;
                break;
            };
            if result.total_trades < crate::model::MIN_BACKTEST_TRADES
                || result.total_return_pct <= 0.0
                || result.trades.is_empty()
                || result.trades.iter().any(|trade| trade.net_pnl <= 0.0)
            {
                interval = None;
                break;
            }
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
                "Short" => continue,
                _ => {}
            }
            if direction == "Combined" {
                combined = Some(result);
            }
        }
        if let (Some(interval), Some(long), Some(result)) = (interval, long, combined)
            && (4..=14).contains(&interval)
        {
            return Some((interval, long.clone(), long, result, created_at));
        }
    }
    None
}

/// Loads the newest promotion-qualified unified winner without exposing the
/// storage timestamp to legacy callers.
pub fn load_latest_unified_promoted(
    root: &Path,
    symbol: &str,
) -> Option<(usize, StrategyParams, StrategyParams, BacktestResult)> {
    load_latest_unified_promoted_with_created_at(root, symbol)
        .map(|(interval, long, short, result, _created_at)| (interval, long, short, result))
}

/// Loads the newest long-only result. The compatibility tuple repeats it.
pub fn load_latest_unified_directional_results(root: &Path, symbol: &str) -> Option<(BacktestResult, BacktestResult)> {
    let conn = open_param_db(root).ok()?;
    let cutoff = chrono::Utc::now().timestamp() - 24 * 60 * 60;
    let mut stmt = conn
        .prepare(
            "SELECT created_at,direction,result_json FROM winning_strategies
             WHERE symbol=?1 AND source IN ('unified_long_short_winner','long_only_audit') AND direction='Long' AND created_at>=?2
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
    for row in rows.flatten() {
        let (created_at, direction, raw) = row;
        if batch.is_none() {
            batch = Some(created_at);
        }
        if batch != Some(created_at) {
            break;
        }
        let result = serde_json::from_str::<BacktestResult>(&raw).ok()?;
        if direction == "Long" {
            long = Some(result);
        }
    }
    let long = long?;
    Some((long.clone(), long))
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
        // Never reinterpret legacy evidence as current production evidence.
        // Normalizing a historical 7m/other-interval row to 4m makes the
        // dashboard display stale results as if they belonged to the active
        // paper strategy. The raw persisted interval must match exactly.
        if result.interval != crate::optimizer::STRATEGY_INTERVALS[0] {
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
            total_trades: result.entry_campaign_count(),
            cum_pnl_usd: result.ending_equity - DEFAULT_TESTING_BALANCE,
            campaign_count: result.entry_campaign_count(),
            fill_count: result.exit_fill_count(),
            build_hash: option_env!("GIT_COMMIT_HASH").unwrap_or(env!("CARGO_PKG_VERSION")).to_string(),
            config_hash: String::new(),
            recorded_at: created_at,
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
pub fn save_interval_evidence(root: &Path, symbol: &str, res: &BacktestResult) -> Result<()> {
    if res.interval != 4 {
        anyhow::bail!("refusing non-production interval evidence: {} minutes", res.interval);
    }
    let conn = open_param_db(root)?;
    conn.execute(
        "INSERT INTO interval_evidence(symbol,interval,return_pct,win_rate,profit_factor,total_trades,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,unixepoch())
         ON CONFLICT(symbol,interval) DO UPDATE SET return_pct=excluded.return_pct,
         win_rate=excluded.win_rate, profit_factor=excluded.profit_factor,
         total_trades=excluded.total_trades, updated_at=excluded.updated_at",
        params![
            symbol,
            res.interval as i64,
            res.total_return_pct,
            res.win_rate,
            res.profit_factor,
            res.total_trades as i64
        ],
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
    if !res.total_return_pct.is_finite() || res.total_return_pct <= 0.0 {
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
        campaign_count: res.entry_campaign_count(),
        fill_count: res.exit_fill_count(),
        build_hash: result_metadata(res).0,
        config_hash: result_metadata(res).1,
        recorded_at: chrono::Utc::now().timestamp(),
    };
    std::fs::write(dir.join("backtest_stats.json"), serde_json::to_string_pretty(&rec)?)?;
    std::fs::write(
        dir.join("backtest_result_metadata.json"),
        serde_json::json!({
            "symbol": symbol,
            "interval": res.interval,
            "campaign_count": res.entry_campaign_count(),
            "fill_count": res.exit_fill_count(),
            "total_return_pct": res.total_return_pct,
            "win_rate": res.win_rate,
            "profit_factor": res.profit_factor,
            "build_hash": rec.build_hash,
            "config_hash": rec.config_hash,
            "recorded_at": rec.recorded_at,
        })
        .to_string(),
    )?;
    let conn = open_param_db(root)?;
    conn.execute(
        "INSERT INTO best_interval_evidence(symbol,interval,return_pct,win_rate,profit_factor,total_trades,updated_at)
         VALUES (?1,?2,?3,?4,?5,?6,unixepoch())
         ON CONFLICT(symbol) DO UPDATE SET interval=excluded.interval, return_pct=excluded.return_pct,
         win_rate=excluded.win_rate, profit_factor=excluded.profit_factor, total_trades=excluded.total_trades,
         updated_at=excluded.updated_at
         WHERE excluded.return_pct >= best_interval_evidence.return_pct",
        params![
            tr_data::BYBIT_SYMBOL,
            res.interval as i64,
            res.total_return_pct,
            res.win_rate,
            res.profit_factor,
            res.total_trades as i64
        ],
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

/// Maps the active BTC symbol to its canonical strategy folder slug.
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
        let original = config.clone();
        config.active_symbol = tr_data::BYBIT_SYMBOL.to_string();
        config.active_symbols = vec![tr_data::BYBIT_SYMBOL.to_string()];
        config.market = "BYBIT_LINEAR".to_string();
        config.minute_intervals = STRATEGY_INTERVALS.to_vec();
        config.mode = "PAPER".to_string();
        config.research_workers = crate::governor::preferred_research_workers();
        // Rewrite stale installs immediately, but do not rewrite this file on
        // every chart frame when it is already canonical.
        if config != original {
            let _ = save_trading_system(root, &config);
        }
        Ok(config)
    } else {
        Ok(TradingSystemConfig::default())
    }
}

pub fn save_trading_system(root: &Path, config: &TradingSystemConfig) -> Result<()> {
    let path = root.join("trading_system.json");
    let content = serde_json::to_string_pretty(config)?;
    if std::fs::read_to_string(&path).ok().as_deref() != Some(content.as_str()) {
        std::fs::write(&path, content)?;
    }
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
        let original = config.clone();
        config.symbol = tr_data::BYBIT_SYMBOL.to_string();
        config.mode = "PAPER".to_string();
        config.interval = STRATEGY_INTERVALS[0];
        // Long-only storage rule: discard any legacy short parameters and
        // rewrite only when the canonical content actually changed.
        if config != original
            || serde_json::from_str::<serde_json::Value>(&content)
                .ok()
                .and_then(|value| value.get("short_params").cloned())
                .is_some()
        {
            let _ = save_symbol_strategy(root, &config);
        }
        Ok(config)
    } else {
        let long_params = StrategyParams { direction: crate::model::TradeDirection::Long, ..StrategyParams::default() };
        Ok(SymbolPaperConfig {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: STRATEGY_INTERVALS[0],
            mode: "PAPER".to_string(),
            params: long_params,
            alternative_params: None,
            campaign_replay_origin_ts: None,
            campaign_replay_activation_ts: None,
            staged_evidence_hash: None,
            run_id: "DEFAULT".to_string(),
            updated_at: chrono::Utc::now().to_rfc3339(),
        })
    }
}

pub fn save_symbol_strategy(root: &Path, config: &SymbolPaperConfig) -> Result<()> {
    let mut canonical = config.clone();
    canonical.symbol = tr_data::BYBIT_SYMBOL.to_string();
    canonical.mode = "PAPER".to_string();
    canonical.interval = STRATEGY_INTERVALS[0];
    let path = strategy_path(root, tr_data::BYBIT_SYMBOL);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut value = serde_json::to_value(&canonical)?;
    if let Some(object) = value.as_object_mut() {
        object.remove("short_params");
    }
    let content = serde_json::to_string_pretty(&value)?;
    if std::fs::read_to_string(&path).ok().as_deref() != Some(content.as_str()) {
        std::fs::write(&path, content)?;
    }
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
    fn paper_config_drops_legacy_short_params() {
        let root = std::env::temp_dir().join(format!("paper_config_pair_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let config = SymbolPaperConfig {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: 4,
            mode: "PAPER".to_string(),
            params: StrategyParams::default(),
            alternative_params: None,
            campaign_replay_origin_ts: Some(1_700_000_000),
            campaign_replay_activation_ts: Some(1_700_001_800),
            staged_evidence_hash: None,
            run_id: "PAIR-TEST".to_string(),
            updated_at: String::new(),
        };
        save_symbol_strategy(&root, &config).unwrap();
        let loaded = load_symbol_strategy(&root, tr_data::BYBIT_SYMBOL).unwrap();
        let raw = std::fs::read_to_string(strategy_path(&root, tr_data::BYBIT_SYMBOL)).unwrap();
        assert!(!raw.contains("short_params"));
        assert_eq!(loaded.interval, STRATEGY_INTERVALS[0]);
        assert_eq!(loaded.params.direction, crate::model::TradeDirection::Long);
        assert_eq!(loaded.campaign_replay_origin_ts, Some(1_700_000_000));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn created_at_is_available_to_prevent_stale_sqlite_shadowing() {
        let root = std::env::temp_dir().join(format!("paper_promotion_precedence_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let params = StrategyParams::default();
        let result = BacktestResult {
            symbol: tr_data::BYBIT_SYMBOL.to_string(),
            interval: 4,
            params: params.clone(),
            trades: vec![crate::model::Trade {
                entry_time: "100".into(),
                exit_time: "200".into(),
                entry_price: 100.0,
                exit_price: 101.0,
                qty: 1.0,
                gross_pnl: 1.0,
                costs: 0.0,
                net_pnl: 1.0,
                return_pct: 1.0,
                reason: "TP".into(),
                strategy_snapshot: None,
            }],
            total_return_pct: 1.0,
            win_rate: 100.0,
            profit_factor: 99.9,
            max_drawdown: 0.0,
            total_trades: 1,
            sharpe: 1.0,
            ending_equity: 101.0,
            funding_pnl: 0.0,
        };
        save_unified_strategy_pair(
            &root,
            tr_data::BYBIT_SYMBOL,
            4,
            &params,
            &params,
            &result,
            &result,
            &result,
            0,
            "unified_long_short_winner",
        )
        .unwrap();
        let (_, _, _, _, sqlite_created_at) =
            load_latest_unified_promoted_with_created_at(&root, tr_data::BYBIT_SYMBOL).unwrap();
        let paper_timestamp = chrono::DateTime::parse_from_rfc3339("2099-01-01T00:00:00Z").unwrap().timestamp();
        assert!(paper_timestamp > sqlite_created_at);
        let _ = std::fs::remove_dir_all(root);
    }
}
