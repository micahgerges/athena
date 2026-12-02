//! Helius signal poller — tracked wallets → signals.jsonl (the real
//! copy-signal feed).
//!
//! Design notes:
//!  * READ-ONLY observation: polling runs even when paused/kill-tripped;
//!    the checklist + risk gate gate everything downstream (DESIGN §11).
//!  * Signals come from WALLET BALANCE DELTAS, not swap detection — so
//!    FOMO's airdrop-style transfers (see WALKTHROUGH copy intel) are
//!    caught exactly like any other buy: a balance change is a balance
//!    change regardless of how it looked on-chain.
//!  * First run per wallet = cursor init only (no replaying history).
//!  * Cursor + last-poll persist in data/copy/watch_state.json (restart-safe).
//!  * Cost: 1 credit/signature-list + ~0.1 credit/tx — trivial vs the
//!    free tier's 1M/month.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const RPC: &str = "https://mainnet.helius-rpc.com/?api-key=";
/// Quote/wrap assets that are never a memecoin "buy".
const STABLES: [&str; 3] = [
    "So11111111111111111111111111111111111111112", // wSOL
    "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v", // USDC
    "Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB", // USDT
];

#[derive(Debug, Clone, Deserialize)]
pub struct WatchedWallet {
    pub label: String,
    pub address: String,
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
struct WatchFile {
    #[serde(default = "d_interval")]
    poll_interval_secs: u64,
    #[serde(default = "d_backfill")]
    backfill_limit: usize,
    #[serde(default)]
    wallets: Vec<WatchedWallet>,
}

fn d_interval() -> u64 {
    300
}
fn d_backfill() -> usize {
    20
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct WatchState {
    #[serde(default)]
    last_poll_epoch: u64,
    /// wallet address → newest signature seen (cursor)
    #[serde(default)]
    cursors: HashMap<String, String>,
    /// handle → resolved wallet address (fomoapi cache; one call per handle
    /// ever, so the 1,000 calls/month free tier is never pressured)
    #[serde(default)]
    resolved: HashMap<String, String>,
    /// handle → last resolution ATTEMPT epoch (12h cooldown while their
    /// API is degraded — prevents burning the call budget on a dead service)
    #[serde(default)]
    resolve_attempts: HashMap<String, u64>,
}

fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("copy").join("watch_state.json")
}

fn load_state(data_dir: &Path) -> WatchState {
    fs::read_to_string(state_path(data_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_state(data_dir: &Path, state: &WatchState) -> Result<(), String> {
    let p = state_path(data_dir);
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    fs::write(&p, serde_json::to_string_pretty(state).unwrap()).map_err(|e| e.to_string())
}

fn helius_key() -> Result<String, String> {
    secret_value("HELIUS_API_KEY")
}

fn fomoapi_key() -> Result<String, String> {
    secret_value("FOMOAPI_KEY")
}

fn secret_value(name: &str) -> Result<String, String> {
    // Settings store first — a key entered in the dashboard UI must
    // take effect (Clear falls back to env)
    if let Ok(raw) = fs::read_to_string("/app/data/api_keys.json") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(s) = v.get(name).and_then(|x| x.as_str()) {
                if !s.is_empty() {
                    return Ok(s.to_string());
                }
            }
        }
    }
    if let Ok(v) = std::env::var(name) {
        if !v.is_empty() {
            return Ok(v);
        }
    }
    if let Ok(raw) = fs::read_to_string("/app/.env") {
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix(&format!("{name}=")) {
                let v = rest.trim();
                if !v.is_empty() {
                    return Ok(v.to_string());
                }
            }
        }
    }
    Err(format!("{name} not configured (.env)"))
}

fn is_base58(s: &str) -> bool {
    (32..=44).contains(&s.len())
        && s.chars().all(|c| {
            matches!(c, '1'..='9' | 'A'..='H' | 'J'..='N' | 'P'..='Z' | 'a'..='k' | 'm'..='z')
        })
}

/// Depth-limited recursive search for a string satisfying `pred(key, value)`.
fn search_json(v: &serde_json::Value, key_hint: &str, depth: u8, pred: &dyn Fn(&str, &str) -> bool) -> Option<String> {
    if depth > 10 {
        return None;
    }
    match v {
        serde_json::Value::String(s) => {
            if pred(key_hint, s) {
                Some(s.clone())
            } else {
                None
            }
        }
        serde_json::Value::Object(map) => {
            for (k, val) in map {
                if let Some(found) = search_json(val, k, depth + 1, pred) {
                    return Some(found);
                }
            }
            None
        }
        serde_json::Value::Array(arr) => {
            for val in arr {
                if let Some(found) = search_json(val, key_hint, depth + 1, pred) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// fomoapi /v2/users/{handle} → Solana wallet. Schema-tolerant (their API
/// shape has shifted; their liveData was mid-outage when this was built):
/// 1) prefer a base58 string whose KEY mentions sol+wallet/address,
/// 2) fall back to any base58 string under a wallet/address-ish key.
fn extract_solana_wallet(v: &serde_json::Value) -> Option<String> {
    search_json(v, "", 0, &|key, s| {
        let k = key.to_lowercase();
        is_base58(s) && k.contains("sol") && (k.contains("wallet") || k.contains("address") || k.contains("addr"))
    })
    .or_else(|| {
        search_json(v, "", 0, &|key, s| {
            let k = key.to_lowercase();
            is_base58(s) && (k.contains("wallet") || k.contains("address") || k.contains("addr"))
        })
    })
}

fn resolve_wallet(handle: &str, fomo_key: &str) -> Result<String, String> {
    let resp = ureq::get(&format!("https://api.fomoapi.io/v2/users/{handle}"))
        .set("Authorization", &format!("Bearer {fomo_key}"))
        .set("User-Agent", "Mozilla/5.0")
        .timeout(std::time::Duration::from_secs(20))
        .call()
        .map_err(|e| format!("fomoapi {handle}: {e}"))?;
    let v: serde_json::Value = resp.into_json().map_err(|e| format!("parse: {e}"))?;
    extract_solana_wallet(&v).ok_or_else(|| format!("no solana wallet in response for {handle}"))
}

fn rpc(key: &str, method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
    let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let resp = ureq::post(&format!("{RPC}{key}"))
        .set("Content-Type", "application/json")
        .timeout(std::time::Duration::from_secs(30))
        .send_json(body)
        .map_err(|e| format!("rpc {method}: {e}"))?;
    let v: serde_json::Value = resp.into_json().map_err(|e| format!("rpc parse: {e}"))?;
    if let Some(err) = v.get("error") {
        if !err.is_null() {
            return Err(format!("rpc {method}: {err}"));
        }
    }
    Ok(v["result"].clone())
}

/// Pure helper (unit-tested): signatures arrive newest-first; return the
/// ones newer than `cursor`, oldest-first (chronological signal order).
/// No cursor → first run → empty (cursor init happens outside).
fn unseen<'a>(sigs: &'a [(String, u64)], cursor: Option<&str>) -> Vec<&'a (String, u64)> {
    let Some(c) = cursor else {
        return vec![]; // first run: init only, never replay history
    };
    let pos = sigs.iter().position(|(s, _)| s == c);
    match pos {
        Some(i) => sigs[..i].iter().rev().collect(), // newer than cursor, oldest-first
        None => vec![], // cursor rolled off the window — resync silently (no replay)
    }
}

/// Pure helper (unit-tested): net per-mint balance delta for ONE owner.
fn owner_deltas(
    pre: &[(String, String, String)], // (mint, owner, amount)
    post: &[(String, String, String)],
    owner: &str,
) -> Vec<(String, f64)> {
    let mut map: HashMap<String, (f64, f64)> = HashMap::new();
    for (mint, o, amt) in pre {
        if o == owner {
            let v = amt.parse::<f64>().unwrap_or(0.0);
            map.entry(mint.clone()).or_insert((v, 0.0)).0 = v;
        }
    }
    for (mint, o, amt) in post {
        if o == owner {
            let v = amt.parse::<f64>().unwrap_or(0.0);
            map.entry(mint.clone()).or_insert((0.0, v)).1 = v;
        }
    }
    let mut out: Vec<(String, f64)> = map
        .into_iter()
        .map(|(m, (p, q))| (m, q - p))
        .filter(|(_, d)| d.abs() > 0.0)
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn tradable(mint: &str) -> bool {
    !STABLES.contains(&mint)
}

fn parse_balances(v: &serde_json::Value) -> Vec<(String, String, String)> {
    v.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|e| {
                    let mint = e["mint"].as_str()?.to_string();
                    let owner = e["owner"].as_str()?.to_string();
                    let amt = e["uiTokenAmount"]["amount"].as_str()?.to_string();
                    Some((mint, owner, amt))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn signal_line(
    sig: &str,
    mint: &str,
    side: &str,
    block_time: u64,
    trader: &str,
    delta: f64,
) -> String {
    serde_json::json!({
        "id": format!("{sig}-{mint}"),
        "token_mint": mint,
        "chain": "solana",
        "side": side,
        "ts_unix": block_time,
        "trader": trader,
        "source": "helius",
        "delta_tokens": delta,
    })
    .to_string()
}

/// One polling pass. Returns journal-ready event strings.
pub fn poll_once(config_dir: &Path, data_dir: &Path) -> Result<Vec<String>, String> {
    let key = helius_key()?;
    let raw = fs::read_to_string(config_dir.join("watched_wallets.yaml"))
        .map_err(|e| format!("watched_wallets.yaml: {e}"))?;
    let wf: WatchFile = serde_yaml::from_str(&raw).map_err(|e| format!("watched_wallets: {e}"))?;
    let active: Vec<&WatchedWallet> = wf
        .wallets
        .iter()
        .filter(|w| w.enabled && !w.label.is_empty())
        .collect();
    if active.is_empty() {
        return Ok(vec![]); // nothing configured yet — silent
    }

    let mut state = load_state(data_dir);
    let signals_path = data_dir.join("copy").join("signals.jsonl");
    let mut events = vec![];
    let fomo_key = fomoapi_key().ok();

    for w in active {
        // ---- wallet address: manual config > cached resolution > fomoapi
        let mut address = w.address.clone();
        if address.is_empty() {
            if let Some(a) = state.resolved.get(&w.label) {
                address = a.clone();
            } else {
                let last = state.resolve_attempts.get(&w.label).copied().unwrap_or(0);
                let cooldown = 12 * 3600;
                if now_epoch().saturating_sub(last) < cooldown {
                    continue; // already tried recently — silent until next window
                }
                state.resolve_attempts.insert(w.label.clone(), now_epoch());
                let _ = save_state(data_dir, &state); // reserve the attempt BEFORE the call
                match (fomo_key.as_deref(), resolve_wallet(&w.label, fomo_key.as_deref().unwrap_or_default())) {
                    (Some(_), Ok(addr)) => {
                        events.push(format!("poller {}: wallet resolved {}", w.label, &addr[..6.min(addr.len())]));
                        state.resolved.insert(w.label.clone(), addr.clone());
                        let _ = save_state(data_dir, &state);
                        address = addr;
                    }
                    (_, Err(e)) => {
                        events.push(format!("poller {}: resolution deferred ({})", w.label, e));
                        continue;
                    }
                    (None, _) => {
                        events.push(format!("poller {}: FOMOAPI_KEY missing", w.label));
                        continue;
                    }
                }
            }
        }
        if address.is_empty() {
            continue;
        }

        let sigs_raw = rpc(
            &key,
            "getSignaturesForAddress",
            serde_json::json!([address, {"limit": wf.backfill_limit.max(20)}]),
        )?;
        let sigs: Vec<(String, u64)> = sigs_raw
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|s| {
                        Some((
                            s["signature"].as_str()?.to_string(),
                            s["blockTime"].as_u64().unwrap_or(0),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();

        let cursor = state.cursors.get(&address).cloned();
        if cursor.is_none() {
            // first run: init cursor at the newest signature, no replay
            if let Some((newest, _)) = sigs.first() {
                state.cursors.insert(address.clone(), newest.clone());
                events.push(format!(
                    "poller {}: cursor initialized ({} recent sigs, no replay)",
                    w.label,
                    sigs.len()
                ));
            }
            continue;
        }

        for (sig, block_time) in unseen(&sigs, cursor.as_deref()) {
            let tx = rpc(
                &key,
                "getTransaction",
                serde_json::json!([sig, {"encoding": "jsonParsed", "maxSupportedTransactionVersion": 0, "commitment": "confirmed"}]),
            )?;
            if tx.is_null() {
                continue; // not yet available / pruned
            }
            let pre = parse_balances(&tx["meta"]["preTokenBalances"]);
            let post = parse_balances(&tx["meta"]["postTokenBalances"]);
            for (mint, delta) in owner_deltas(&pre, &post, &address) {
                if !tradable(&mint) {
                    continue;
                }
                let side = if delta > 0.0 { "buy" } else { "sell" };
                let line = signal_line(sig, &mint, side, *block_time, &w.label, delta);
                if let Some(dir) = signals_path.parent() {
                    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                }
                use std::io::Write;
                let mut f = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&signals_path)
                    .map_err(|e| e.to_string())?;
                writeln!(f, "{line}").map_err(|e| e.to_string())?;
                events.push(format!(
                    "copy_signal {}: {} {} (Δ{:.0} tokens)",
                    w.label, side, &mint[..8.min(mint.len())], delta
                ));
            }
            state.cursors.insert(address.clone(), sig.clone());
        }
        // persist per-wallet progress (restart-resilient)
        state.last_poll_epoch = now_epoch();
        save_state(data_dir, &state)?;
    }
    Ok(events)
}

/// Heartbeat hook: poll when the interval has elapsed. Errors are logged
/// (never fatal to the daemon); polling pauses nothing else.
pub fn maybe_tick(config_dir: &Path, data_dir: &Path) -> Vec<String> {
    let raw = match fs::read_to_string(config_dir.join("watched_wallets.yaml")) {
        Ok(r) => r,
        Err(_) => return vec![],
    };
    let wf: WatchFile = match serde_yaml::from_str(&raw) {
        Ok(w) => w,
        Err(_) => return vec![],
    };
    let state = load_state(data_dir);
    if now_epoch().saturating_sub(state.last_poll_epoch) < wf.poll_interval_secs {
        return vec![];
    }
    match poll_once(config_dir, data_dir) {
        Ok(events) => events,
        Err(e) => {
            eprintln!("helius poll: {e}");
            vec![]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unseen_cursor_logic() {
        // newest-first list
        let sigs = vec![
            ("s4".to_string(), 400u64),
            ("s3".to_string(), 300),
            ("s2".to_string(), 200),
            ("s1".to_string(), 100),
        ];
        // first run → no replay
        assert!(unseen(&sigs, None).is_empty());
        // cursor at s2 → only s3,s4 (oldest-first)
        let u = unseen(&sigs, Some("s2"));
        assert_eq!(
            u.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>(),
            vec!["s3", "s4"]
        );
        // cursor unknown (fell off window) → silent resync, no replay
        assert!(unseen(&sigs, Some("gone")).is_empty());
    }

    #[test]
    fn owner_balance_deltas() {
        let pre = vec![
            ("MINTA".into(), "W".into(), "100.0".into()),
            ("MINTB".into(), "W".into(), "5.0".into()),
            ("MINTC".into(), "OTHER".into(), "999.0".into()), // not our wallet
        ];
        let post = vec![
            ("MINTA".into(), "W".into(), "250.0".into()), // +150 buy
            ("MINTC".into(), "OTHER".into(), "1.0".into()),
        ];
        let d = owner_deltas(&pre, &post, "W");
        assert_eq!(d.len(), 2); // MINTA +150, MINTB -5
        let a = d.iter().find(|(m, _)| m == "MINTA").unwrap();
        assert!((a.1 - 150.0).abs() < 1e-9, "buy delta");
        let b = d.iter().find(|(m, _)| m == "MINTB").unwrap();
        assert!((b.1 + 5.0).abs() < 1e-9, "sell delta");
        assert!(!d.iter().any(|(m, _)| m == "MINTC"), "foreign owner ignored");
    }

    #[test]
    fn tradable_excludes_wraps_and_stables() {
        assert!(!tradable(STABLES[0]));
        assert!(!tradable(STABLES[1]));
        assert!(!tradable(STABLES[2]));
        assert!(tradable("DezXAZ8z7PnrnBj2v57UfgZmk1Gqi7fD1ZrVW3a4pump"));
    }

    #[test]
    fn signal_line_shape() {
        let l = signal_line("SIG123", "MINTX", "buy", 1796000000, "trader1", 500.0);
        let v: serde_json::Value = serde_json::from_str(&l).unwrap();
        assert_eq!(v["side"], "buy");
        assert_eq!(v["trader"], "trader1");
        assert_eq!(v["source"], "helius");
        assert_eq!(v["ts_unix"], 1796000000);
        assert_eq!(v["id"], "SIG123-MINTX");
    }

    #[test]
    fn wallet_extraction_schema_tolerant() {
        // shape A: nested wallets array with chain tags
        let a: serde_json::Value = serde_json::from_str(
            r#"{"wallets":[{"chain":"solana","address":"6bQSxWmsoAbCdEfGhJkLmNoPqRsTuVwXyZ12"}]}"#,
        )
        .unwrap();
        assert!(extract_solana_wallet(&a).is_some(), "shape A");
        // shape B: flat solWallet field
        let b: serde_json::Value = serde_json::from_str(
            r#"{"solWallet":"DezXAZ8z7PnrnBj2v57UfgZmk1Gqi7fD1ZrW3a4pump"}"#,
        )
        .unwrap();
        assert!(extract_solana_wallet(&b).is_some(), "shape B");
        // shape C: no base58 anywhere → None (never guesses)
        let c: serde_json::Value = serde_json::from_str(r#"{"handle":"x","followers":3}"#).unwrap();
        assert!(extract_solana_wallet(&c).is_none(), "shape C");
        assert!(!is_base58("not-a-wallet-address-xyz"));
        assert!(is_base58("DezXAZ8z7PnrnBj2v57UfgZmk1Gqi7fD1ZrW3a4pump"));
    }
}
