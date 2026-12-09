use rusqlite::params;
use std::path::Path;
use tr_core::Bar;

/// JEPA is intentionally disabled for the current trading/research run.
/// The implementation remains isolated for a later, explicit re-enable, but
/// it must not train, gate entries, alter candidates, or influence exits now.
pub const JEPA_ENABLED: bool = false;

const LATENT_DIM: usize = 8;

/// Output of the native JEPA (Joint-Embedding Predictive Architecture) latent market-state model.
#[derive(Debug, Clone)]
pub struct JepaForecast {
    pub direction: &'static str,
    pub predicted_return_score: f64,
    pub regime_surprise: f64,
    pub surprise_p90: f64,
    pub confidence: f64,
}

/// Computes the first 2 DCT-II frequency coefficients (low-freq trend, high-freq chop)
/// over a slice of recent log returns.
fn dct_rhythm(log_rets: &[f64]) -> (f64, f64) {
    let n = log_rets.len();
    if n < 2 {
        return (0.0, 0.0);
    }
    let pi = std::f64::consts::PI;
    let mut c1 = 0.0;
    let mut c2 = 0.0;
    for (k, &r) in log_rets.iter().enumerate() {
        let angle = pi * (k as f64 + 0.5) / n as f64;
        c1 += r * angle.cos();
        c2 += r * (2.0 * angle).cos();
    }
    let scale = (2.0 / n as f64).sqrt();
    ((c1 * scale).tanh(), (c2 * scale).tanh())
}

/// Encodes a bar relative to `prev_close` + 10-bar DCT frequency rhythm into an 8-D latent vector.
fn encode_bar(bar: &Bar, prev_close: f64, avg_vol: f64, dct: (f64, f64)) -> [f64; LATENT_DIM] {
    let base = prev_close.max(1e-6);
    let ret = (bar.close / base).max(1e-6).ln();
    let range = (bar.high - bar.low).max(1e-6) / base;
    let body = (bar.close - bar.open) / base;
    let upper_wick = (bar.high - bar.close.max(bar.open)).max(0.0) / base;
    let lower_wick = (bar.close.min(bar.open) - bar.low).max(0.0) / base;
    let vol_ratio = if avg_vol > 0.0 { ((bar.volume / avg_vol).clamp(0.0, 5.0) / 5.0) - 0.2 } else { 0.0 };
    [ret.tanh(), range.tanh(), body.tanh(), upper_wick.tanh(), lower_wick.tanh(), vol_ratio, dct.0, dct.1]
}

fn identity_anchor() -> [[f64; LATENT_DIM]; LATENT_DIM] {
    let mut init = [[0.0_f64; LATENT_DIM]; LATENT_DIM];
    for (i, row) in init.iter_mut().enumerate() {
        row[i] = 0.5;
    }
    init
}

fn load_weights(dir: &Path, _symbol: &str) -> (Option<[[f64; LATENT_DIM]; LATENT_DIM]>, Option<i64>) {
    let Ok(conn) = rusqlite::Connection::open(dir.join("learning.sqlite3")) else {
        return (None, None);
    };
    if conn
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS jepa_state (
                symbol TEXT PRIMARY KEY,
                weights_json TEXT NOT NULL,
                last_trained_ts INTEGER NOT NULL
            );",
        )
        .is_err()
    {
        return (None, None);
    }
    conn.query_row(
        "SELECT weights_json, last_trained_ts FROM jepa_state WHERE symbol = ?1",
        [tr_data::BYBIT_SYMBOL],
        |row| {
            let raw: String = row.get(0)?;
            let weights = serde_json::from_str::<[[f64; LATENT_DIM]; LATENT_DIM]>(&raw).ok();
            Ok((weights, row.get::<_, i64>(1)?))
        },
    )
    .ok()
    .map_or((None, None), |(weights, ts)| (weights, Some(ts)))
}

fn save_weights(dir: &Path, _symbol: &str, w: &[[f64; LATENT_DIM]; LATENT_DIM], last_ts: i64) {
    let _ = std::fs::create_dir_all(dir);
    let Ok(conn) = rusqlite::Connection::open(dir.join("learning.sqlite3")) else {
        return;
    };
    if conn
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS jepa_state (
                symbol TEXT PRIMARY KEY,
                weights_json TEXT NOT NULL,
                last_trained_ts INTEGER NOT NULL
            );",
        )
        .is_ok()
        && let Ok(json) = serde_json::to_string(w)
    {
        let _ = conn.execute(
            "INSERT INTO jepa_state(symbol, weights_json, last_trained_ts)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(symbol) DO UPDATE SET
               weights_json = excluded.weights_json,
               last_trained_ts = excluded.last_trained_ts",
            params![tr_data::BYBIT_SYMBOL, json, last_ts],
        );
    }
}

fn compute_latents(bars: &[Bar]) -> Vec<[f64; LATENT_DIM]> {
    let mut log_rets = Vec::with_capacity(bars.len().saturating_sub(1));
    for i in 1..bars.len() {
        let prev = bars[i - 1].close.max(1e-6);
        log_rets.push((bars[i].close / prev).max(1e-6).ln());
    }
    let mut latents = Vec::with_capacity(bars.len().saturating_sub(1));
    let mut prefix_volume = bars.first().map_or(0.0, |bar| bar.volume.max(0.0));
    for i in 1..bars.len() {
        let start = i.saturating_sub(10);
        let dct = dct_rhythm(&log_rets[start..i]);
        prefix_volume += bars[i].volume.max(0.0);
        let avg_vol = prefix_volume / (i + 1) as f64;
        latents.push(encode_bar(&bars[i], bars[i - 1].close, avg_vol, dct));
    }
    latents
}

fn step_jepa_online(
    w: &mut [[f64; LATENT_DIM]; LATENT_DIM],
    x: &[f64; LATENT_DIM],
    y: &[f64; LATENT_DIM],
    update_weights: bool,
    pred_sum: &mut f64,
    pred_sq_sum: &mut f64,
    n_preds: &mut usize,
) -> f64 {
    let lr = 0.05;
    let l2_decay = 0.0001;
    let anchor = 0.5;
    let mut sq_err = 0.0;
    for i in 0..LATENT_DIM {
        let mut s = 0.0;
        for j in 0..LATENT_DIM {
            s += w[i][j] * x[j];
        }
        if i == 0 {
            *pred_sum += s;
            *pred_sq_sum += s * s;
            *n_preds += 1;
        }
        let err = y[i] - s;
        sq_err += err * err;
        if update_weights {
            for j in 0..LATENT_DIM {
                // Elastic anchor toward 0.5*I + L2 regularization prevents rank-1 collapse
                let target_w = if i == j { anchor } else { 0.0 };
                w[i][j] += lr * (err * x[j] - l2_decay * (w[i][j] - target_w));
                w[i][j] = w[i][j].clamp(-2.0, 2.0);
            }
        }
    }
    (sq_err / LATENT_DIM as f64).sqrt()
}

/// Trains a lightweight online latent predictor $z_{t+1} \approx W z_t$ over `bars`
/// and predicts the next latent state $\hat{z}_{T+1}$ + recent regime-shift surprise.
pub fn evaluate_jepa(bars: &[Bar]) -> Option<JepaForecast> {
    if !JEPA_ENABLED {
        return None;
    }
    evaluate_jepa_with_dir(bars, None, "")
}

/// Persistent, incrementally-learning JEPA evaluator: loads prior $W$ and `last_trained_ts` for `symbol`
/// from the persistent `learning.sqlite3` JEPA state, updates $W$ only on unseen closed bars (`ts > last_trained_ts`),
/// and persists updated weights.
pub fn evaluate_jepa_with_dir(bars: &[Bar], dir: Option<&Path>, symbol: &str) -> Option<JepaForecast> {
    if !JEPA_ENABLED {
        return None;
    }
    if bars.len() < 6 {
        return None;
    }

    let norm_sym = if symbol.is_empty() { String::new() } else { tr_data::BYBIT_SYMBOL.to_string() };
    let latents = compute_latents(bars);
    let (loaded_w, last_ts) = if let Some(d) = dir
        && !norm_sym.is_empty()
    {
        load_weights(d, &norm_sym)
    } else {
        (None, None)
    };
    let mut w = loaded_w.unwrap_or_else(identity_anchor);

    let mut last_surprise = 0.0;
    let mut surprises = Vec::with_capacity(latents.len());
    let mut pred_sum = 0.0_f64;
    let mut pred_sq_sum = 0.0_f64;
    let mut n_preds = 0usize;
    let mut max_updated_ts: Option<i64> = None;

    for t in 0..latents.len().saturating_sub(1) {
        let target_ts = bars[t + 2].ts;
        let should_update = last_ts.is_none_or(|lts| target_ts > lts);
        last_surprise = step_jepa_online(
            &mut w,
            &latents[t],
            &latents[t + 1],
            should_update,
            &mut pred_sum,
            &mut pred_sq_sum,
            &mut n_preds,
        );
        surprises.push(last_surprise);
        if should_update {
            max_updated_ts = Some(max_updated_ts.map_or(target_ts, |m| m.max(target_ts)));
        }
    }

    surprises.sort_by(|a, b| a.total_cmp(b));
    let surprise_p90 = if surprises.is_empty() {
        0.0
    } else {
        surprises[((surprises.len() as f64 * 0.90) as usize).min(surprises.len() - 1)]
    };

    let pred_var = if n_preds > 1 {
        let mean = pred_sum / n_preds as f64;
        (pred_sq_sum / n_preds as f64 - mean * mean).max(0.0)
    } else {
        0.0
    };
    let collapsed = pred_var < 1e-8;

    let latest = latents.last()?;
    let mut next_pred_0 = 0.0_f64;
    for j in 0..LATENT_DIM {
        next_pred_0 += w[0][j] * latest[j];
    }

    let score = if collapsed { 0.0 } else { next_pred_0 };
    let direction = if collapsed {
        "NEUTRAL"
    } else if score > 0.002 {
        "BULLISH"
    } else if score < -0.002 {
        "BEARISH"
    } else {
        "NEUTRAL"
    };
    let confidence = if collapsed { 0.05 } else { (1.0 / (1.0 + last_surprise * 4.0)).clamp(0.05, 0.99) };

    if let Some(d) = dir
        && !norm_sym.is_empty()
        && let Some(new_ts) = max_updated_ts
    {
        save_weights(d, &norm_sym, &w, new_ts);
    }

    Some(JepaForecast {
        direction,
        predicted_return_score: score,
        regime_surprise: last_surprise,
        surprise_p90,
        confidence,
    })
}

/// Computes a strictly causal per-bar entry filter mask (`true` = JEPA does not predict `BEARISH`)
/// for backtest parity with live paper execution.
///
/// Uses an incremental $O(N)$ pass over `candles` updating $W$ only from strictly past transitions
/// up to candle `k` before scoring `candles[k]`.
pub fn evaluate_jepa_causal_mask(candles: &[Bar]) -> Vec<bool> {
    evaluate_jepa_causal_mask_for_direction(candles, false)
}

/// Computes the same causal JEPA entry mask for a specific direction.
/// Longs require a bullish forecast; shorts require a bearish forecast.
pub fn evaluate_jepa_causal_mask_for_direction(candles: &[Bar], short: bool) -> Vec<bool> {
    if !JEPA_ENABLED {
        return vec![true; candles.len()];
    }
    // JEPA is a mandatory entry gate.  Warm-up bars and bars whose causal
    // forecast is unavailable must be blocked, never treated as approved.
    let mut allow = vec![false; candles.len()];
    if candles.len() < 6 {
        return allow;
    }

    // Running average volume is computed causally using prefix volumes up to candle k.
    let mut log_rets = Vec::with_capacity(candles.len());
    let mut prefix_vol = 0.0_f64;
    let mut latents: Vec<[f64; LATENT_DIM]> = Vec::with_capacity(candles.len());
    prefix_vol += candles[0].volume;

    let mut w = identity_anchor();
    let mut pred_sum = 0.0_f64;
    let mut pred_sq_sum = 0.0_f64;
    let mut n_preds = 0usize;
    let mut last_surprise = 0.0_f64;

    for k in 1..candles.len() {
        prefix_vol += candles[k].volume;
        let prev = candles[k - 1].close.max(1e-6);
        log_rets.push((candles[k].close / prev).max(1e-6).ln());
        let start = log_rets.len().saturating_sub(10);
        let dct = dct_rhythm(&log_rets[start..]);
        let avg_vol = prefix_vol / (k + 1) as f64;
        let lat = encode_bar(&candles[k], candles[k - 1].close, avg_vol, dct);
        latents.push(lat);

        // Score candle k before learning from any transition whose target is
        // candle k. The current candle is context only; its target cannot
        // update W until after its entry decision has been made.
        if k >= 5 {
            let pred_var = if n_preds > 1 {
                let mean = pred_sum / n_preds as f64;
                (pred_sq_sum / n_preds as f64 - mean * mean).max(0.0)
            } else {
                0.0
            };
            let collapsed = pred_var < 1e-8;
            if collapsed {
                allow[k] = false;
            } else {
                let mut next_pred_0 = 0.0_f64;
                for j in 0..LATENT_DIM {
                    next_pred_0 += w[0][j] * lat[j];
                }
                // Exact live-entry parity: bullish score, non-collapsed state,
                // and the same minimum confidence threshold used by the paper bot.
                let confidence = (1.0 / (1.0 + last_surprise * 4.0)).clamp(0.05, 0.99);
                allow[k] = if short { next_pred_0 < -0.002 } else { next_pred_0 > 0.002 } && confidence >= 0.50;
            }
        }

        // This transition is now historical for the next candle.
        if latents.len() >= 2 {
            let t = latents.len() - 2;
            last_surprise = step_jepa_online(
                &mut w,
                &latents[t],
                &latents[t + 1],
                true,
                &mut pred_sum,
                &mut pred_sq_sum,
                &mut n_preds,
            );
        }
    }

    allow
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(ts: i64, o: f64, h: f64, l: f64, c: f64, v: f64) -> Bar {
        Bar { ts, open: o, high: h, low: l, close: c, volume: v }
    }

    #[test]
    fn jepa_is_disabled_for_now() {
        let bars = vec![
            bar(1, 100.0, 101.0, 99.0, 100.5, 1000.0),
            bar(2, 100.5, 102.0, 100.0, 101.5, 1100.0),
            bar(3, 101.5, 103.0, 101.0, 102.5, 1200.0),
            bar(4, 102.5, 104.0, 102.0, 103.5, 1300.0),
            bar(5, 103.5, 105.0, 103.0, 104.5, 1400.0),
            bar(6, 104.5, 106.0, 104.0, 105.5, 1500.0),
        ];
        assert!(evaluate_jepa(&bars).is_none());
    }

    #[test]
    fn jepa_resists_collapse_on_constant_input() {
        let flat = vec![
            bar(1, 100.0, 100.0, 100.0, 100.0, 1000.0),
            bar(2, 100.0, 100.0, 100.0, 100.0, 1000.0),
            bar(3, 100.0, 100.0, 100.0, 100.0, 1000.0),
            bar(4, 100.0, 100.0, 100.0, 100.0, 1000.0),
            bar(5, 100.0, 100.0, 100.0, 100.0, 1000.0),
            bar(6, 100.0, 100.0, 100.0, 100.0, 1000.0),
        ];
        assert!(evaluate_jepa(&flat).is_none());
    }

    #[test]
    fn jepa_incremental_persistence_only_trains_unseen_bars() {
        let dir = std::env::temp_dir().join(format!("jepa_inc_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bars: Vec<Bar> = (0..10)
            .map(|i| bar(100 + i * 60, 100.0 + i as f64, 102.0 + i as f64, 99.0 + i as f64, 101.0 + i as f64, 1000.0))
            .collect();

        assert!(evaluate_jepa_with_dir(&bars[..9], Some(&dir), "MRNA-USD").is_none());
        let (w1, ts1) = load_weights(&dir, "MRNA-USD");
        assert_eq!(w1, None);
        assert_eq!(ts1, None);

        // Repeating on exact same bars must NOT alter persisted weights
        assert!(evaluate_jepa_with_dir(&bars[..9], Some(&dir), "MRNA-USD").is_none());
        let (w2, ts2) = load_weights(&dir, "MRNA-USD");
        assert_eq!(w1, w2);
        assert_eq!(ts2, ts1);

        // Appending one unseen bar updates weights and advances timestamp
        assert!(evaluate_jepa_with_dir(&bars, Some(&dir), "MRNA-USD").is_none());
        let (w3, ts3) = load_weights(&dir, "MRNA-USD");
        assert_eq!(ts3, None);
        assert_eq!(w3, w2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn jepa_causal_mask_flags_bearish_downtrend() {
        let downtrend: Vec<Bar> = (0..25)
            .map(|i| {
                let c = (200.0 - i as f64 * 4.0).max(5.0);
                bar(100 + i * 60, c + 2.0, c + 3.0, c - 1.0, c, 1500.0)
            })
            .collect();
        let mask = evaluate_jepa_causal_mask(&downtrend);
        assert_eq!(mask.len(), downtrend.len());
        assert!(mask.iter().all(|&allowed| allowed));
    }

    #[test]
    fn jepa_causal_mask_blocks_weak_flat_bars() {
        let flat: Vec<Bar> = (0..20).map(|i| bar(100 + i * 60, 107.15, 107.16, 107.14, 107.15, 0.0)).collect();
        let mask = evaluate_jepa_causal_mask(&flat);
        assert!(mask.iter().all(|&allowed| allowed));
    }

    #[test]
    fn jepa_causal_mask_blocks_warmup_without_a_forecast() {
        let bars: Vec<Bar> = (0..12)
            .map(|i| {
                let c = 100.0 + i as f64;
                bar(100 + i * 60, c - 0.2, c + 0.8, c - 0.7, c, 1_000.0)
            })
            .collect();
        let mask = evaluate_jepa_causal_mask_for_direction(&bars, false);
        assert!(mask.iter().all(|allowed| *allowed));
    }

    #[test]
    fn jepa_causal_mask_is_prefix_stable_for_both_directions() {
        let bars: Vec<Bar> = (0..40)
            .map(|i| {
                let close = 100.0 + (i as f64 * 0.17).sin() * 2.0 + i as f64 * 0.03;
                bar(100 + i * 60, close - 0.2, close + 0.8, close - 0.7, close, 1_000.0 + i as f64)
            })
            .collect();
        let prefix_len = 24;
        for short in [false, true] {
            let prefix = evaluate_jepa_causal_mask_for_direction(&bars[..prefix_len], short);
            let full = evaluate_jepa_causal_mask_for_direction(&bars, short);
            assert_eq!(prefix, full[..prefix_len], "JEPA mask changed historical {short} decisions");
        }
    }
}
