//! Market bars — M0.6 chart feed.
//!
//! Keyless public OHLC (Kraken) → `data/bars.db` (SQLite, upsert-deduped).
//! The chart reads `/api/bars`; a background loop refreshes every 5 minutes.
//! M1 moves the canonical store to Parquet + the Python research sidecar —
//! this stays as the live-serving copy.

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;

/// Allowed Kraken `interval` values, in minutes.
const KRAKEN_INTERVALS: [u32; 9] = [1, 5, 15, 30, 60, 240, 1440, 10080, 21600];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bar {
    /// Unix seconds (UTC) — exactly what lightweight-charts expects.
    pub time: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

/// Dashboard chart feed config (`config/chart.yaml`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChartCfg {
    #[serde(default = "d_interval")]
    pub interval_minutes: u32,
    #[serde(default = "d_pairs")]
    pub pairs: Vec<String>,
}

fn d_interval() -> u32 {
    60
}
fn d_pairs() -> Vec<String> {
    vec!["BTC/USD".into(), "ETH/USD".into()]
}

impl Default for ChartCfg {
    fn default() -> Self {
        Self {
            interval_minutes: d_interval(),
            pairs: d_pairs(),
        }
    }
}

impl ChartCfg {
    pub fn load(config_dir: &Path) -> Self {
        match std::fs::read_to_string(config_dir.join("chart.yaml")) {
            Ok(raw) => serde_yaml::from_str(&raw).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }
}

pub struct BarStore {
    conn: Connection,
}

impl BarStore {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS bars (
                 pair     TEXT NOT NULL,
                 interval INTEGER NOT NULL,
                 time     INTEGER NOT NULL,
                 open     REAL NOT NULL,
                 high     REAL NOT NULL,
                 low      REAL NOT NULL,
                 close    REAL NOT NULL,
                 volume   REAL NOT NULL,
                 PRIMARY KEY (pair, interval, time)
             );
             CREATE INDEX IF NOT EXISTS idx_bars_pair ON bars(pair, interval, time);",
        )
        .map_err(|e| e.to_string())?;
        Ok(Self { conn })
    }

    /// Upsert — re-fetching the same window replaces rows, never duplicates.
    pub fn upsert(&self, pair: &str, interval_min: u32, bars: &[Bar]) -> Result<usize, String> {
        let mut stmt = self
            .conn
            .prepare(
                "INSERT INTO bars (pair, interval, time, open, high, low, close, volume)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(pair, interval, time) DO UPDATE SET
                   open=excluded.open, high=excluded.high, low=excluded.low,
                   close=excluded.close, volume=excluded.volume",
            )
            .map_err(|e| e.to_string())?;
        let mut n = 0usize;
        for b in bars {
            n += stmt
                .execute(params![pair, interval_min as i64, b.time, b.open, b.high, b.low, b.close, b.volume])
                .map_err(|e| e.to_string())?;
        }
        Ok(n)
    }

    /// Newest `limit` bars, returned ascending (chart order).
    pub fn recent(&self, pair: &str, interval_min: u32, limit: u32) -> Result<Vec<Bar>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT time, open, high, low, close, volume FROM bars
                 WHERE pair=?1 AND interval=?2
                 ORDER BY time DESC LIMIT ?3",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![pair, interval_min as i64, limit], |r| {
                Ok(Bar {
                    time: r.get(0)?,
                    open: r.get(1)?,
                    high: r.get(2)?,
                    low: r.get(3)?,
                    close: r.get(4)?,
                    volume: r.get(5)?,
                })
            })
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| e.to_string())?);
        }
        out.reverse();
        Ok(out)
    }

    pub fn count(&self) -> Result<u64, String> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM bars", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        Ok(n as u64)
    }
}

/// `BTC/USD` → Kraken's `XBTUSD` (BTC is XBT there); slash removed.
pub fn kraken_code(pair: &str) -> String {
    pair.replace("BTC/", "XBT/").replace('/', "")
}

pub fn validate_interval(minutes: u32) -> Result<(), String> {
    if KRAKEN_INTERVALS.contains(&minutes) {
        Ok(())
    } else {
        Err(format!(
            "interval {minutes}min not supported by Kraken (allowed: {KRAKEN_INTERVALS:?})"
        ))
    }
}

/// Kraken mixes types: times are numbers, prices are strings.
fn json_f64(v: &serde_json::Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
}
fn json_i64(v: &serde_json::Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
}

/// Parse Kraken's `/public/OHLC` payload into bars.
pub fn parse_kraken_ohlcv(body: &str) -> Result<Vec<Bar>, String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("json: {e}"))?;
    let errs = v
        .get("error")
        .and_then(|e| e.as_array())
        .cloned()
        .unwrap_or_default();
    if !errs.is_empty() {
        return Err(format!("kraken error: {errs:?}"));
    }
    let result = v
        .get("result")
        .and_then(|r| r.as_object())
        .ok_or("kraken: no result object")?;
    // The payload has exactly one series key plus a "last" cursor.
    let key = result
        .keys()
        .find(|k| k.as_str() != "last")
        .ok_or("kraken: no series key")?;
    let rows = result[key]
        .as_array()
        .ok_or("kraken: series not an array")?;

    let mut bars = Vec::with_capacity(rows.len());
    for row in rows {
        let cells = match row.as_array() {
            Some(c) if c.len() >= 5 => c,
            _ => continue,
        };
        // [time, open, high, low, close, vwap, volume, count]
        let (Some(t), Some(o), Some(h), Some(l), Some(c)) = (
            json_i64(&cells[0]),
            json_f64(&cells[1]),
            json_f64(&cells[2]),
            json_f64(&cells[3]),
            json_f64(&cells[4]),
        ) else {
            continue;
        };
        let volume = cells.get(6).and_then(json_f64).unwrap_or(0.0);
        bars.push(Bar {
            time: t,
            open: o,
            high: h,
            low: l,
            close: c,
            volume,
        });
    }
    if bars.is_empty() {
        return Err("kraken: zero usable rows".into());
    }
    bars.sort_by_key(|b| b.time);
    Ok(bars)
}

/// Fetch public OHLC for one pair (no API key, no geo drama).
pub fn fetch_kraken(pair: &str, interval_min: u32) -> Result<Vec<Bar>, String> {
    validate_interval(interval_min)?;
    let url = format!(
        "https://api.kraken.com/0/public/OHLC?pair={}&interval={}",
        kraken_code(pair),
        interval_min
    );
    let body = ureq::get(&url)
        .timeout(Duration::from_secs(15))
        .call()
        .map_err(|e| format!("http: {e}"))?
        .into_string()
        .map_err(|e| format!("body: {e}"))?;
    parse_kraken_ohlcv(&body)
}

/// One shot: fetch → store. Used by the CLI and the serve background loop.
pub fn fetch_and_store(data_dir: &Path, pair: &str, interval_min: u32) -> Result<usize, String> {
    let bars = fetch_kraken(pair, interval_min)?;
    let n = bars.len();
    let store = BarStore::open(&data_dir.join("bars.db"))?;
    store.upsert(pair, interval_min, &bars)?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
        "error": [],
        "result": {
            "XXBTZUSD": [
                [1764454800, "87250.0", "87500.0", "87100.0", "87400.0", "87300.0", "12.5", 90],
                [1764458400, "87400.0", "87600.0", "87300.0", "87550.0", "87450.0", "10.2", 70],
                [1764462000, "87550.0", "87700.0", "87400.0", "87650.0", "87550.0", "9.8", 61]
            ],
            "last": 1764462000
        }
    }"#;

    #[test]
    fn parses_kraken_payload() {
        let bars = parse_kraken_ohlcv(SAMPLE).unwrap();
        assert_eq!(bars.len(), 3);
        assert_eq!(bars[0].time, 1764454800);
        assert_eq!(bars[0].open, 87250.0);
        assert_eq!(bars[0].volume, 12.5); // index 6 = volume, not vwap
        assert_eq!(bars[2].close, 87650.0);
    }

    #[test]
    fn rejects_error_payloads() {
        assert!(parse_kraken_ohlcv(r#"{"error":["EQuery:Unknown asset pair"],"result":{}}"#).is_err());
        assert!(parse_kraken_ohlcv("not json").is_err());
        assert!(parse_kraken_ohlcv(r#"{"error":[],"result":{"last":1}}"#).is_err());
    }

    #[test]
    fn kraken_pair_mapping() {
        assert_eq!(kraken_code("BTC/USD"), "XBTUSD");
        assert_eq!(kraken_code("ETH/USD"), "ETHUSD");
        assert_eq!(kraken_code("SOL/USD"), "SOLUSD");
    }

    #[test]
    fn interval_validation() {
        assert!(validate_interval(60).is_ok());
        assert!(validate_interval(1440).is_ok());
        assert!(validate_interval(7).is_err());
    }

    #[test]
    fn store_roundtrip_dedup_and_order() {
        let db = std::env::temp_dir().join(format!("athena-bars-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let store = BarStore::open(&db).unwrap();
        let mk = |t: i64| Bar { time: t, open: 1.0, high: 2.0, low: 0.5, close: 1.5, volume: 10.0 };

        store.upsert("BTC/USD", 60, &[mk(100), mk(200), mk(300)]).unwrap();
        assert_eq!(store.count().unwrap(), 3);

        // Re-upsert overlapping window: idempotent, plus one new bar.
        store.upsert("BTC/USD", 60, &[mk(300), mk(400)]).unwrap();
        assert_eq!(store.count().unwrap(), 4, "no duplicates from re-fetch");

        // Another pair/interval lives in its own keyspace.
        store.upsert("ETH/USD", 60, &[mk(100)]).unwrap();
        assert_eq!(store.count().unwrap(), 5);

        let rows = store.recent("BTC/USD", 60, 10).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].time, 100, "ascending order for the chart");
        assert_eq!(rows[3].time, 400);

        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(db.with_extension("db-wal"));
        let _ = std::fs::remove_file(db.with_extension("db-shm"));
    }
}
