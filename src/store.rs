use crate::model::{PreviewRecord, PreviewState, ReleaseRecord, ReleaseRequest};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{error::Error, path::Path};

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Box<dyn Error>> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA busy_timeout=5000;
            CREATE TABLE IF NOT EXISTS releases (
                idempotency_key TEXT PRIMARY KEY,
                request_hash TEXT NOT NULL,
                record_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS previews (
                preview_id TEXT PRIMARY KEY,
                record_json TEXT NOT NULL
            );",
        )?;
        Ok(Self { conn })
    }

    pub fn find_release(
        &self,
        key: &str,
    ) -> Result<Option<(String, ReleaseRecord)>, Box<dyn Error>> {
        let row: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT request_hash, record_json FROM releases WHERE idempotency_key = ?1",
                [key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(hash, json)| Ok((hash, serde_json::from_str(&json)?)))
            .transpose()
    }

    pub fn put_release(
        &self,
        req: &ReleaseRequest,
        record: &ReleaseRecord,
    ) -> Result<(), Box<dyn Error>> {
        let hash = hex::encode(Sha256::digest(serde_json::to_vec(req)?));
        let json = serde_json::to_string(record)?;
        self.conn.execute("INSERT INTO releases (idempotency_key,request_hash,record_json)
            VALUES (?1,?2,?3) ON CONFLICT(idempotency_key) DO UPDATE SET record_json=excluded.record_json
            WHERE releases.request_hash=excluded.request_hash",
            params![req.idempotency_key, hash, json])?;
        Ok(())
    }

    pub fn hash_request(req: &ReleaseRequest) -> Result<String, Box<dyn Error>> {
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(req)?)))
    }

    pub fn get_preview(&self, id: &str) -> Result<Option<PreviewRecord>, Box<dyn Error>> {
        let row: Option<String> = self
            .conn
            .query_row(
                "SELECT record_json FROM previews WHERE preview_id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        row.map(|json| Ok(serde_json::from_str(&json)?)).transpose()
    }

    pub fn put_preview(&self, record: &PreviewRecord) -> Result<(), Box<dyn Error>> {
        self.conn.execute(
            "INSERT INTO previews (preview_id,record_json) VALUES (?1,?2)
            ON CONFLICT(preview_id) DO UPDATE SET record_json=excluded.record_json",
            params![record.preview_id, serde_json::to_string(record)?],
        )?;
        Ok(())
    }

    pub fn hold_other_previews(
        &self,
        tenant: &str,
        project: &str,
        run: &str,
        active_id: &str,
    ) -> Result<(), Box<dyn Error>> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<(), Box<dyn Error>> {
            let mut stmt = self
                .conn
                .prepare("SELECT preview_id, record_json FROM previews")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut updates = Vec::new();
            for row in rows {
                let (id, json) = row?;
                let mut record: PreviewRecord = serde_json::from_str(&json)?;
                if id != active_id
                    && record.tenant_id == tenant
                    && record.project_id == project
                    && record.run_id == run
                    && record.state == PreviewState::Ready
                {
                    record.state = PreviewState::Held;
                    record.reason = Some("superseded by a newer Run preview".into());
                    record.updated_at = chrono::Utc::now().to_rfc3339();
                    updates.push((id, serde_json::to_string(&record)?));
                }
            }
            drop(stmt);
            for (id, json) in updates {
                self.conn.execute(
                    "UPDATE previews SET record_json=?2 WHERE preview_id=?1",
                    params![id, json],
                )?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(())
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ReleaseState;

    #[test]
    fn intent_survives_reopen_with_full_synchronous_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("releases.db");
        let req = ReleaseRequest {
            idempotency_key: "release-123".into(),
            expected_main_head: "a".repeat(40),
            checkpoint_payload_b64: "payload".into(),
            checkpoint_signature_hex: "signature".into(),
            preview_id: "preview".into(),
            artifact_digest: "digest".into(),
            acceptance_payload_b64: "acceptance".into(),
            acceptance_signature_hex: "signature".into(),
        };
        {
            let store = Store::open(&path).unwrap();
            let mode: i64 = store
                .conn
                .query_row("PRAGMA synchronous", [], |row| row.get(0))
                .unwrap();
            assert_eq!(mode, 2);
            store
                .put_release(
                    &req,
                    &ReleaseRecord {
                        schema_version: 1,
                        idempotency_key: req.idempotency_key.clone(),
                        tenant_id: "tenant".into(),
                        project_id: "project".into(),
                        thread_id: "thread".into(),
                        brief_id: "brief".into(),
                        run_id: "run".into(),
                        branch_ref: "refs/heads/horde/run".into(),
                        validation_id: "validation".into(),
                        preview_id: "preview".into(),
                        actor_id: "actor".into(),
                        state: ReleaseState::Pending,
                        commit_sha: "b".repeat(40),
                        artifact_digest: "digest".into(),
                        reason: None,
                        updated_at: chrono::Utc::now().to_rfc3339(),
                    },
                )
                .unwrap();
        }
        let reopened = Store::open(&path).unwrap();
        assert_eq!(
            reopened
                .find_release("release-123")
                .unwrap()
                .unwrap()
                .1
                .state,
            ReleaseState::Pending
        );
    }
}
