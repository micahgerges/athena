//! The UI-manageable config universe (v2).
//!
//! Three schemas the API serves to the UI and every job reads:
//!
//! - [`CategoryTree`] — WHAT we trade (`config/categories.yaml`), toggles and
//!   all. Scout only ever searches what's enabled here.
//! - [`SourceRegistry`] — WHERE scout looks (`config/sources.yaml`). Sources
//!   are addable/editable/toggleable from the UI, all equal; an LLM judges
//!   each data point, not the source's rank.
//! - [`ModelAssignments`] — WHICH LLM runs each job (`config/models.yaml`).
//!   Strong model first to prove autonomy, then engineered down per job.
//!
//! Owner-owned files are NOT here and are never written by any job:
//! `risk.yaml`, `memecoin_rules.yaml` (anti-reward-hacking).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

fn load<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_yaml::from_str(&raw).map_err(|e| format!("{}: {e}", path.display()))
}

/// Atomic-ish save: write temp file, rename over the original, so a UI save
/// can never leave a half-written config behind.
fn save<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let yaml = serde_yaml::to_string(value).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("yaml.tmp");
    std::fs::write(&tmp, yaml).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

// ---------------------------------------------------------------- categories

/// One node of the WHAT-we-trade tree. Categories and subcategories are the
/// same type — `stocks` is a category with instruments; `crypto` is a
/// category whose subcategories are `pairs` and `memecoins`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Category {
    pub id: String,
    pub name: String,
    /// The master toggle (settings-menu switch style in the UI).
    #[serde(default)]
    pub enabled: bool,
    /// Venue ids that can execute this category (`alpaca`, dex ids, …).
    #[serde(default)]
    pub venues: Vec<String>,
    /// Concrete tradeables. Starts empty — scout fills it.
    #[serde(default)]
    pub instruments: Vec<String>,
    #[serde(default)]
    pub subcategories: Vec<Category>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CategoryTree {
    pub categories: Vec<Category>,
}

impl CategoryTree {
    pub fn load(path: &Path) -> Result<Self, String> {
        load(path)
    }
    pub fn save(&self, path: &Path) -> Result<(), String> {
        save(path, self)
    }

    fn find<'a>(&'a self, id: &str) -> Option<&'a Category> {
        fn walk<'a>(nodes: &'a [Category], id: &str) -> Option<&'a Category> {
            nodes.iter().find_map(|n| {
                if n.id == id {
                    Some(n)
                } else {
                    walk(&n.subcategories, id)
                }
            })
        }
        walk(&self.categories, id)
    }

    /// Is this category (and subcategory, if given) switched on? The scout
    /// consults this before it searches anything.
    pub fn is_enabled(&self, category: &str, subcategory: Option<&str>) -> bool {
        match self.find(category) {
            Some(c) if c.enabled => match subcategory {
                None => true,
                Some(s) => c
                    .subcategories
                    .iter()
                    .find(|x| x.id == s)
                    .map(|x| x.enabled)
                    .unwrap_or(false),
            },
            _ => false,
        }
    }
}

// ------------------------------------------------------------------- sources

/// One scout data source. Examples (direction, not spec): fomo.family
/// followed-wallet buys, London Strategic Edge, politician/company filings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub id: String,
    pub name: String,
    /// `api` | `feed` | `filing` | `wallet` | `search`
    pub kind: String,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub enabled: bool,
    /// Free-form: auth notes, what to watch, caveats.
    #[serde(default)]
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceRegistry {
    #[serde(default)]
    pub sources: Vec<Source>,
}

impl SourceRegistry {
    pub fn load(path: &Path) -> Result<Self, String> {
        load(path)
    }
    pub fn save(&self, path: &Path) -> Result<(), String> {
        save(path, self)
    }
    pub fn enabled(&self) -> impl Iterator<Item = &Source> {
        self.sources.iter().filter(|s| s.enabled)
    }
}

// -------------------------------------------------------------------- models

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct JobModel {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    /// Hard daily cap of LLM calls at this judgment point.
    /// **0 = unset = NO calls allowed (fail closed)** — cost is treated
    /// like risk: owner, "too expensive, running on emergency credits".
    #[serde(default)]
    pub daily_budget: u32,
}

/// Which LLM runs which job. `jobs` overrides `default` per job id
/// (`scout`, `trade`, `strategies`, `trash`, `judge`). Empty = default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelAssignments {
    #[serde(default)]
    pub default: JobModel,
    #[serde(default)]
    pub jobs: BTreeMap<String, JobModel>,
}

impl Default for ModelAssignments {
    fn default() -> Self {
        Self {
            default: JobModel::default(),
            jobs: BTreeMap::new(),
        }
    }
}

impl ModelAssignments {
    pub fn load(path: &Path) -> Result<Self, String> {
        load(path)
    }
    pub fn save(&self, path: &Path) -> Result<(), String> {
        save(path, self)
    }

    /// The model for a job: its own assignment if set, else the default.
    pub fn for_job(&self, job: &str) -> &JobModel {
        self.jobs.get(job).unwrap_or(&self.default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_toggles_work_as_the_scout_filter() {
        let tree: CategoryTree = serde_yaml::from_str(
            "categories:\n  - id: crypto\n    name: Crypto\n    enabled: true\n    subcategories:\n      - id: pairs\n        name: Pairs\n        enabled: true\n      - id: memecoins\n        name: Memecoins\n        enabled: false\n",
        )
        .unwrap();
        assert!(tree.is_enabled("crypto", Some("pairs")));
        assert!(!tree.is_enabled("crypto", Some("memecoins")));
        assert!(!tree.is_enabled("stocks", None)); // absent = off
    }

    #[test]
    fn model_assignment_falls_back_to_default() {
        let yaml = "default:\n  provider: openrouter\n  model: strong-model\njobs:\n  scout-assess:\n    provider: openrouter\n    model: small-model\n    daily_budget: 20\n";
        let m: ModelAssignments = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(m.for_job("scout-assess").model, "small-model");
        assert_eq!(m.for_job("scout-assess").daily_budget, 20);
        // unset budget defaults to0 = fail closed (no calls without an
        // explicit owner-set allowance)
        let fallback = m.for_job("trade-decide");
        assert_eq!(fallback.model, "strong-model");
        assert_eq!(fallback.daily_budget, 0);
    }
}
