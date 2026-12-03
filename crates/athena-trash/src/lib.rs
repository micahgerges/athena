//! TRASH — the "keep every reasoned rejection" job box.
//!
//! Contract (RESTART.md): every strategy, trade, idea, fix or candidate
//! rejected **for a good reason** lands here as an [`athena_core::Rejection`]
//! — the *why* is mandatory, the record is append-only, and everything is
//! queryable through `/api/trash`.
//!
//! Why it exists: when the self-improvement loop (STRATEGIES) is mature
//! enough to learn from history, this is the dataset — what was turned down
//! and why, not just what survived.

use athena_core::Rejection;
use std::io::Write;
use std::path::{Path, PathBuf};

/// What this box stores: one reasoned rejection.
pub type Record = athena_core::Rejection;

/// Append-only JSONL log of rejections. One line per rejection, never
/// edited, never pruned — the dataset's value is in the complete history.
#[derive(Debug, Clone)]
pub struct TrashLog {
    path: PathBuf,
}

impl TrashLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one rejection (creates the file/dirs on first write).
    pub fn record(&self, rejection: &Rejection) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let line = serde_json::to_string(rejection).map_err(|e| e.to_string())?;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| e.to_string())?;
        writeln!(f, "{line}").map_err(|e| e.to_string())
    }

    /// Read the whole log, newest last. Corrupt lines are skipped — one
    /// bad line must never hide the rejections after it.
    pub fn list(&self) -> Result<Vec<Rejection>, String> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(&self.path).map_err(|e| e.to_string())?;
        Ok(raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<Rejection>(l).ok())
            .collect())
    }

    /// List with an optional kind filter (the UI's trash view).
    pub fn list_kind(&self, kind: athena_core::RejectionKind) -> Result<Vec<Rejection>, String> {
        Ok(self.list()?.into_iter().filter(|r| r.kind == kind).collect())
    }

    pub fn count(&self) -> Result<usize, String> {
        Ok(self.list()?.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use athena_core::RejectionKind;
    use chrono::Utc;

    fn rej(kind: RejectionKind, subject: &str) -> Rejection {
        Rejection {
            id: format!("rej-{subject}"),
            kind,
            subject_id: subject.to_string(),
            reason: "failed walk-forward: expectancy negative in10/12 windows"
                .to_string(),
            decided_by: "strategies".to_string(),
            ts: Utc::now(),
        }
    }

    fn log(name: &str) -> TrashLog {
        let dir = std::env::temp_dir().join(format!("athena-trash-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        TrashLog::new(dir.join("trash.jsonl"))
    }

    #[test]
    fn record_then_list_round_trips() {
        let t = log("round");
        t.record(&rej(RejectionKind::Strategy, "mom20-flip")).unwrap();
        t.record(&rej(RejectionKind::Candidate, "pepe4")).unwrap();
        let all = t.list().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].subject_id, "mom20-flip");
        assert_eq!(all[1].kind, RejectionKind::Candidate);
        // the WHY survives — the whole point of the box
        assert!(all[0].reason.contains("walk-forward"));
    }

    #[test]
    fn kind_filter_and_count() {
        let t = log("kind");
        t.record(&rej(RejectionKind::Strategy, "a")).unwrap();
        t.record(&rej(RejectionKind::Trade, "b")).unwrap();
        t.record(&rej(RejectionKind::Strategy, "c")).unwrap();
        assert_eq!(t.count().unwrap(), 3);
        assert_eq!(t.list_kind(RejectionKind::Strategy).unwrap().len(), 2);
    }

    #[test]
    fn corrupt_line_does_not_hide_the_rest() {
        let t = log("corrupt");
        t.record(&rej(RejectionKind::Idea, "good-one")).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(t.path())
            .unwrap()
            .write_all(b"{not json\n")
            .unwrap();
        t.record(&rej(RejectionKind::Fix, "also-good")).unwrap();
        let all = t.list().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].subject_id, "also-good");
    }

    #[test]
    fn missing_file_is_an_empty_log() {
        let t = log("empty");
        assert!(t.list().unwrap().is_empty());
        assert_eq!(t.count().unwrap(), 0);
    }
}
