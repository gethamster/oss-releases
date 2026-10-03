use super::*;

impl Store {
    /// Append one stable recovery intent without resetting the release or its HELD evidence.
    pub fn record_recovery(
        &self,
        req: &ReleaseRequest,
        record: &ReleaseRecord,
    ) -> Result<String, Box<dyn Error>> {
        let scope = scoped_release_id(&record.tenant_id, &record.project_id, &req.idempotency_key);
        let hash = Self::hash_request(req)?;
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<String, Box<dyn Error>> {
            let (stored_hash, stored_record): (String, String) = self.conn.query_row(
                "SELECT request_hash,record_json FROM releases WHERE idempotency_key=?1",
                [&scope],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if stored_hash != hash || stored_record != serde_json::to_string(record)? {
                return Err("release changed before recovery admission".into());
            }
            let witness: Option<String> = self.conn.query_row("SELECT event_id FROM release_events WHERE release_id=?1 AND json_extract(event_json,'$.event_type')='release.state_changed' AND json_extract(event_json,'$.payload.state')='held' ORDER BY seq DESC LIMIT 1",[&scope],|row|row.get(0)).optional()?;
            let witness = witness.ok_or("recovery requires a recorded HELD release")?;
            let mut digest = Sha256::new();
            digest.update(b"release-held-recovery-v1\0");
            for value in [&scope, &hash, &witness] {
                digest.update(value.as_bytes());
                digest.update([0]);
            }
            let id = hex::encode(digest.finalize());
            let event = release_event(
                record,
                scope.clone(),
                id.clone(),
                "release.recovery_requested",
                chrono::Utc::now().to_rfc3339(),
            );
            self.conn.execute("INSERT OR IGNORE INTO release_events(event_id,release_id,tenant_id,project_id,event_json) VALUES(?1,?2,?3,?4,?5)",params![id,scope,record.tenant_id,record.project_id,serde_json::to_string(&event)?])?;
            Ok(id)
        })();
        match result {
            Ok(id) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(id)
            }
            Err(error) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }
}
