//! SCOUTING — the "go find stocks/coins worth trading" job box.
//!
//! Contract (RESTART.md):
//!
//! - **In:** the category tree (only enabled categories/subcategories are
//!   searched), the source registry (addable/equal/LLM-judged inputs), and
//!   autonomous web search.
//! - **Out:** [`Candidate`]s (researched, worth-trading verdict) handed to
//!   ANALYSIS/TRADE; everything not worth trading goes to TRASH with a
//!   reason.
//! - Memecoin research checks the owner's criteria before qualifying.
//! - Runs on an LLM (strong model first, engineered down later — see
//!   `config/models.yaml`).
//!
//! This crate owns *what scout searches and how candidates are shaped*.
//! The LLM loop itself lives in `athena-llm`; execution wiring comes with
//! the v2 daemon swap.

use athena_core::config::CategoryTree;

/// Everything scout is allowed to search right now: `(category, subcategory)`
/// pairs where the toggle is on. Empty tree → scout searches nothing.
pub fn enabled_targets(tree: &CategoryTree) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for cat in &tree.categories {
        if !cat.enabled {
            continue;
        }
        if cat.subcategories.is_empty() {
            out.push((cat.id.clone(), None));
        } else {
            for sub in &cat.subcategories {
                if sub.enabled {
                    out.push((cat.id.clone(), Some(sub.id.clone())));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_toggled_targets_are_searched() {
        let tree: CategoryTree = serde_yaml::from_str(
            "categories:\n  - id: stocks\n    name: Stocks\n    enabled: false\n  - id: crypto\n    name: Crypto\n    enabled: true\n    subcategories:\n      - id: pairs\n        name: Pairs\n        enabled: true\n      - id: memecoins\n        name: Memecoins\n        enabled: false\n",
        )
        .unwrap();
        assert_eq!(
            enabled_targets(&tree),
            vec![("crypto".to_string(), Some("pairs".to_string()))]
        );
    }
}
