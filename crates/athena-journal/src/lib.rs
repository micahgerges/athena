//! Append-only event journal — the audit trail and, eventually, the backbone
//! of the self-improvement loop (decisions, reflections, trial ledger).
//!
//! Rules: rows are never updated or deleted by application code; every row
//! carries a UTC timestamp and a correlation ID spanning one order lifecycle.

use chrono::Utc;
use rusqlite::{params, Connection};
use serde::Serialize;
use std::fs;
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("serialize error: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone)]
pub struct EventRow {
    pub id: i64,
    pub ts: String,
    pub kind: String,
    pub correlation_id: String,
    pub payload: String,
}

pub struct Journal {
    conn: Connection,
}

impl Journal {
    pub fn open(path: &Path) -> Result<Self, JournalError> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS events (
                 id              INTEGER PRIMARY KEY AUTOINCREMENT,
                 ts              TEXT NOT NULL,
                 kind            TEXT NOT NULL,
                 correlation_id  TEXT NOT NULL,
                 payload         TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_events_kind ON events(kind);
             CREATE INDEX IF NOT EXISTS idx_events_corr ON events(correlation_id);",
        )?;
        Ok(Self { conn })
    }

    /// Append one event. Returns the row id.
    pub fn append(
        &self,
        kind: &str,
        correlation_id: &str,
        payload: &impl Serialize,
    ) -> Result<i64, JournalError> {
        let json = serde_json::to_string(payload)?;
        let ts = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO events (ts, kind, correlation_id, payload) VALUES (?1, ?2, ?3, ?4)",
            params![ts, kind, correlation_id, json],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn recent(&self, limit: u32) -> Result<Vec<EventRow>, JournalError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, ts, kind, correlation_id, payload FROM events
             ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |r| {
            Ok(EventRow {
                id: r.get(0)?,
                ts: r.get(1)?,
                kind: r.get(2)?,
                correlation_id: r.get(3)?,
                payload: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn count(&self) -> Result<u64, JournalError> {
        let n: i64 = self.conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?;
        Ok(n as u64)
    }

    pub fn integrity_check(&self) -> Result<String, JournalError> {
        let out: String = self
            .conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Serialize, Deserialize)]
    struct Dummy {
        notional: f64,
        reason: String,
    }

    fn tmp_db(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("athena-journal-test-{}-{}.db", tag, std::process::id()))
    }

    #[test]
    fn append_read_back_and_persist_across_reopen() {
        let db = tmp_db("roundtrip");
        let _ = fs::remove_file(&db);
        let _ = fs::remove_file(db.with_extension("db-wal"));
        let _ = fs::remove_file(db.with_extension("db-shm"));

        {
            let j = Journal::open(&db).unwrap();
            let id1 = j
                .append(
                    "decision",
                    "corr-1",
                    &Dummy { notional: 12.5, reason: "test".into() },
                )
                .unwrap();
            assert_eq!(id1, 1);
            j.append(
                "risk_verdict",
                "corr-1",
                &Dummy { notional: 12.5, reason: "allowed".into() },
            )
            .unwrap();
            j.append(
                "heartbeat",
                "sys",
                &Dummy { notional: 0.0, reason: "ok".into() },
            )
            .unwrap();
            assert_eq!(j.count().unwrap(), 3);
            assert_eq!(j.integrity_check().unwrap(), "ok");
        }

        // Reopen — WAL must flush; all three rows still there.
        let j = Journal::open(&db).unwrap();
        assert_eq!(j.count().unwrap(), 3, "rows must survive reopen");
        let recent = j.recent(2).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].kind, "heartbeat", "newest first");
        assert_eq!(recent[1].correlation_id, "corr-1");

        let _ = fs::remove_file(&db);
        let _ = fs::remove_file(db.with_extension("db-wal"));
        let _ = fs::remove_file(db.with_extension("db-shm"));
    }

    #[test]
    fn open_creates_missing_parent_dirs() {
        let db = std::env::temp_dir()
            .join(format!("athena-journal-nested-{}", std::process::id()))
            .join("deeper")
            .join("state.db");
        let _ = fs::remove_dir_all(db.parent().unwrap());
        let j = Journal::open(&db).unwrap();
        assert_eq!(j.count().unwrap(), 0);
        let _ = fs::remove_dir_all(db.parent().unwrap().parent().unwrap());
    }
}
