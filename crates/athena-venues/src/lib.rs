//! Venue adapters — where orders actually go.
//!
//! - **`alpaca`** — US stocks/ETFs. Owner can't open the account yet, so the
//!   adapter is built but **INERT**: no keys, no orders, `can_trade()` false
//!   until the owner enables it from the UI with real credentials.
//! - **`dex`** — crypto execution. Venue choice is an open item
//!   (RESTART.md: spot vs native-BTC routes vs perps — safety-checklist
//!   review first).

use serde::{Deserialize, Serialize};
use std::path::Path;

/// Alpaca configuration. Defaults to inert; enabling requires the owner to
/// supply keys *from the UI* — nothing here can turn itself on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlpacaCfg {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub key_id: String,
    #[serde(default)]
    pub secret: String,
    /// Paper vs live endpoint — always paper until the gate passes.
    #[serde(default = "default_base_url")]
    pub base_url: String,
}

fn default_base_url() -> String {
    "https://paper-api.alpaca.markets".to_string()
}

impl Default for AlpacaCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            key_id: String::new(),
            secret: String::new(),
            base_url: default_base_url(),
        }
    }
}

impl AlpacaCfg {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_yaml::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The inert guard: orders are only ever possible when explicitly
    /// enabled AND credentials exist. Default state fails both.
    pub fn can_trade(&self) -> bool {
        self.enabled && !self.key_id.trim().is_empty() && !self.secret.trim().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpaca_starts_inert() {
        let cfg = AlpacaCfg::default();
        assert!(!cfg.enabled);
        assert!(!cfg.can_trade());
        assert_eq!(cfg.base_url, "https://paper-api.alpaca.markets");
    }

    #[test]
    fn enabling_without_keys_is_still_inert() {
        let cfg = AlpacaCfg {
            enabled: true,
            ..Default::default()
        };
        assert!(!cfg.can_trade());
    }
}
