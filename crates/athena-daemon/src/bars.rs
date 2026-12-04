//! Market bars — M0.6 chart feed.
//!
//! Keyless public OHLC (Kraken) → `data/bars.db` (SQLite, upsert-deduped).
//! The chart reads `/api/bars`; a background loop refreshes every 5 minutes.
//! Research history lives in Parquet (M1) — this stays as the live-serving
//! copy; memecoin pairs arrive as GeckoTerminal hourly candles (mint keys).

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
    /// Intervals (minutes) to INGEST for majors — phase1 trades on
    /// `interval_minutes` (hourly, DESIGN §14.3 first validation) while
    ///15m/5m accumulate so the registered timeframe trial has data.
    #[serde(default = "d_intervals")]
    pub intervals: Vec<u32>,
    #[serde(default = "d_pairs")]
    pub pairs: Vec<String>,
    /// Stock/ETF symbols paper-traded on the keyless Yahoo feed — the
    /// Alpaca account swaps in the real venue later (no account needed
    /// to paper-trade stocks now).
    #[serde(default)]
    pub stock_pairs: Vec<String>,
    /// pair → TradingView symbol for the embedded widget (majors only —
    /// on-chain mints don't exist on exchange feeds; empty = self-hosted
    /// chart is the only engine for that pair).
    #[serde(default)]
    pub tv_symbols: std::collections::HashMap<String, String>,
}

fn d_interval() -> u32 {
    60
}
fn d_intervals() -> Vec<u32> {
    vec![60, 15, 5]
}
fn d_pairs() -> Vec<String> {
    vec!["BTC/USD".into(), "ETH/USD".into()]
}

impl Default for ChartCfg {
    fn default() -> Self {
        Self {
            interval_minutes: d_interval(),
            intervals: d_intervals(),
            pairs: d_pairs(),
            stock_pairs: Vec::new(),
            tv_symbols: std::collections::HashMap::new(),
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

// ---------------------------------------------- Yahoo (stocks & ETFs)

/// Keyless stock/ETF feed — the paper lane runs on this until the Alpaca
/// account exists (owner: "start paper trading stocks and ETFs").
/// Yahoo caps intraday history on their side: ≤15m intervals get60d,
/// hourly+ gets1y.
pub fn fetch_yahoo(sym: &str, interval_min: u32) -> Result<Vec<Bar>, String> {
    let iv = match interval_min {
        m if m < 60 => format!("{m}m"),
        60 => "60m".to_string(),
        m if m < 1440 => format!("{}h", m / 60),
        d => format!("{d}d"),
    };
    let range = if interval_min <= 15 { "60d" } else { "1y" };
    let url = format!(
        "https://query1.finance.yahoo.com/v8/finance/chart/{sym}?interval={iv}&range={range}"
    );
    let body = ureq::get(&url)
        .timeout(Duration::from_secs(15))
        .set("User-Agent", "Mozilla/5.0 (athena/0.2)")
        .call()
        .map_err(|e| format!("http: {e}"))?
        .into_string()
        .map_err(|e| format!("body: {e}"))?;
    parse_yahoo_chart(&body)
}

/// Yahoo chart payload → bars. Closed-market slots carry nulls — those
/// rows are skipped (the engine treats gaps as no-new-bar, which is
/// exactly right for market-hours data).
pub fn parse_yahoo_chart(body: &str) -> Result<Vec<Bar>, String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("json: {e}"))?;
    if let Some(desc) = v
        .pointer("/chart/error")
        .and_then(|e| e.get("description"))
        .and_then(|d| d.as_str())
    {
        return Err(format!("yahoo: {desc}"));
    }
    let result = v.pointer("/chart/result/0").ok_or("yahoo: no result")?;
    let ts = result
        .get("timestamp")
        .and_then(|t| t.as_array())
        .ok_or("yahoo: no timestamps")?;
    let quote = result
        .pointer("/indicators/quote/0")
        .ok_or("yahoo: no quote")?;
    let col = |k: &str| -> Vec<serde_json::Value> {
        quote.get(k).and_then(|a| a.as_array()).cloned().unwrap_or_default()
    };
    let (opens, highs, lows, closes, vols) =
        (col("open"), col("high"), col("low"), col("close"), col("volume"));
    let mut bars = Vec::with_capacity(ts.len());
    for (i, t) in ts.iter().enumerate() {
        let (Some(time), Some(close)) = (t.as_i64(), closes.get(i).and_then(|x| x.as_f64()))
        else {
            continue; // market closed → null close
        };
        let (Some(open), Some(high), Some(low)) = (
            opens.get(i).and_then(|x| x.as_f64()),
            highs.get(i).and_then(|x| x.as_f64()),
            lows.get(i).and_then(|x| x.as_f64()),
        ) else {
            continue;
        };
        bars.push(Bar {
            time,
            open,
            high,
            low,
            close,
            volume: vols.get(i).and_then(|x| x.as_f64()).unwrap_or(0.0),
        });
    }
    if bars.is_empty() {
        return Err("yahoo: no usable bars".into());
    }
    Ok(bars)
}

/// Same upsert path as Kraken — one bars.db, any feed.
pub fn fetch_and_store_stock(data_dir: &Path, sym: &str, interval_min: u32) -> Result<usize, String> {
    let bars = fetch_yahoo(sym, interval_min)?;
    let n = bars.len();
    let store = BarStore::open(&data_dir.join("bars.db"))?;
    store.upsert(sym, interval_min, &bars)?;
    Ok(n)
}

#[cfg(test)]
mod yahoo_tests {
    use super::*;

    #[test]
    fn parse_yahoo_skips_closed_market_nulls() {
        let body = r#"{"chart":{"result":[{"timestamp":[1700000000,1700003600,1700007200],
            "indicators":{"quote":[{"open":[100.0,null,101.0],"high":[101.0,null,102.0],
            "low":[99.0,null,100.0],"close":[100.5,null,101.5],"volume":[10,null,12]}]}}],"error":null}}"#;
        let bars = parse_yahoo_chart(body).unwrap();
        assert_eq!(bars.len(), 2); // the null slot is skipped
        assert_eq!(bars[0].close, 100.5);
        assert_eq!(bars[1].time, 1700007200);
    }

    #[test]
    fn parse_yahoo_surfaces_api_errors() {
        let body = r#"{"chart":{"result":null,"error":{"code":"Not Found","description":"No data found, symbol may be delisted"}}}"#;
        let err = parse_yahoo_chart(body).unwrap_err();
        assert!(err.contains("delisted"), "err: {err}");
    }
}

// ------------------------------------------------- GeckoTerminal (memecoins)

/// GeckoTerminal OHLCV for a DEX pool → bars. Timeframe/aggregate pairs are
/// strict on their side: minute (1,5,15,30), hour (1,4,12), day — we map
/// the engine's hourly requirement to hour+aggregate=1. Hourly candles exist
/// for a token from its FIRST hour of life.
pub fn fetch_gecko(network: &str, pool: &str, interval_min: u32, limit: u32) -> Result<Vec<Bar>, String> {
    let (tf, agg) = if interval_min < 60 {
        ("minute", interval_min)
    } else if interval_min < 1440 {
        ("hour", (interval_min / 60).max(1))
    } else {
        ("day", (interval_min / 1440).max(1))
    };
    let url = format!(
        "https://api.geckoterminal.com/api/v2/networks/{network}/pools/{pool}/ohlcv/{tf}?aggregate={agg}&limit={limit}"
    );
    let body = ureq::get(&url)
        .timeout(Duration::from_secs(15))
        .set("User-Agent", "athena/0.2")
        .call()
        .map_err(|e| format!("http: {e}"))?
        .into_string()
        .map_err(|e| format!("body: {e}"))?;
    parse_gecko_ohlcv(&body)
}

pub fn parse_gecko_ohlcv(body: &str) -> Result<Vec<Bar>, String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("json: {e}"))?;
    let list = v
        .get("data")
        .and_then(|d| d.get("attributes"))
        .and_then(|a| a.get("ohlcv_list"))
        .and_then(|x| x.as_array())
        .ok_or_else(|| "no ohlcv_list".to_string())?;
    let mut bars: Vec<Bar> = list
        .iter()
        .filter_map(|row| {
            let arr = row.as_array()?;
            if arr.len() < 6 {
                return None;
            }
            Some(Bar {
                time: arr[0].as_i64()?,
                open: arr[1].as_f64()?,
                high: arr[2].as_f64()?,
                low: arr[3].as_f64()?,
                close: arr[4].as_f64()?,
                volume: arr[5].as_f64().unwrap_or(0.0),
            })
        })
        .collect();
    if bars.is_empty() {
        return Err("empty ohlcv".into());
    }
    bars.sort_by_key(|b| b.time); // API serves newest-first; engine wants ascending
    Ok(bars)
}

/// Deepest pool for a token — used when a scout row carried no pool address
/// (FOMO board rows only have the mint).
pub fn gecko_pool_for(network: &str, mint: &str) -> Result<String, String> {
    let url = format!(
        "https://api.geckoterminal.com/api/v2/networks/{network}/tokens/{mint}/pools?page=1"
    );
    let body = ureq::get(&url)
        .timeout(Duration::from_secs(15))
        .set("User-Agent", "athena/0.2")
        .call()
        .map_err(|e| format!("http: {e}"))?
        .into_string()
        .map_err(|e| format!("body: {e}"))?;
    let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| format!("json: {e}"))?;
    let pools = v
        .get("data")
        .and_then(|d| d.as_array())
        .ok_or_else(|| "no pools".to_string())?;
    let mut best: Option<(f64, String)> = None;
    for p in pools {
        let id = p.get("id").and_then(|i| i.as_str()).unwrap_or("");
        let addr = id.split_once('_').map(|(_, a)| a).unwrap_or(id);
        if addr.is_empty() {
            continue;
        }
        let reserve = p
            .get("attributes")
            .and_then(|a| a.get("reserve_in_usd"))
            .and_then(json_f64)
            .unwrap_or(0.0);
        if best.as_ref().map(|(r, _)| reserve > *r).unwrap_or(true) {
            best = Some((reserve, addr.to_string()));
        }
    }
    best.map(|(_, a)| a).ok_or_else(|| "no pools".into())
}

/// Fetch → upsert (hourly bars for one memecoin pair).
pub fn gecko_and_store(data_dir: &Path, pair: &str, network: &str, pool: &str) -> Result<usize, String> {
    let bars = fetch_gecko(network, pool, 60, 500)?;
    let n = bars.len();
    let store = BarStore::open(&data_dir.join("bars.db"))?;
    store.upsert(pair, 60, &bars)?;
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

    const GECKO: &str = r#"{"data":{"attributes":{"ohlcv_list":[
        [1764462000, 2.0, 3.0, 1.5, 2.5, 120.5],
        [1764458400, 1.0, 2.2, 0.9, 2.0, 99.1]
    ]}}}"#;

    #[test]
    fn parses_gecko_ohlcv_ascending() {
        let bars = parse_gecko_ohlcv(GECKO).unwrap();
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].time, 1764458400); // sorted oldest-first
        assert_eq!(bars[1].close, 2.5);
        assert!(parse_gecko_ohlcv("not json").is_err());
        assert!(parse_gecko_ohlcv(r#"{"data":{"attributes":{}}}"#).is_err());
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
