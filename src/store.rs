mod records;
mod recovery;

pub use records::{InvalidRecord, decode};

use crate::model::{
    PreviewRecord, PreviewState, ReleaseEvent, ReleaseEventPage, ReleaseEventPayload,
    ReleaseRecord, ReleaseRequest,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{error::Error, path::Path};

pub struct Store {
    pub(crate) conn: Connection,
}

fn scoped_release_id(tenant: &str, project: &str, key: &str) -> String {
    let mut hasher = Sha256::new();
    for part in [tenant, project, key] {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    hex::encode(hasher.finalize())
}

impl Store {
    /// Directory for retained Git objects that survive between reconciliations.
    /// `RELEASES_CACHE_DIR` moves it off the database volume; an in-memory store has none.
    pub(crate) fn cache_dir(&self, name: &str) -> Option<std::path::PathBuf> {
        if let Some(root) = std::env::var_os("RELEASES_CACHE_DIR").filter(|root| !root.is_empty()) {
            return Some(Path::new(&root).join(name));
        }
        let database = self.conn.path().filter(|path| !path.is_empty())?;
        Some(Path::new(database).parent()?.join("cache").join(name))
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self, Box<dyn Error>> {
        Self::prepare(Connection::open(path)?)
    }

    /// Whether this binary can open the database at `path`, without changing it.
    ///
    /// `open` changes the schema to the one this binary needs. This copies the
    /// schema, with no rows, to memory and makes those changes there. It proves
    /// that the changes apply to the tables and columns the database has now. It
    /// does not prove a change that depends on the rows. A database that does
    /// not exist yet passes: `open` creates it.
    pub fn check(path: impl AsRef<Path>) -> Result<(), Box<dyn Error>> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(());
        }
        let copy = Connection::open_in_memory()?;
        (|| -> Result<(), Box<dyn Error>> {
            let source = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            source.busy_timeout(std::time::Duration::from_secs(5))?;
            let version: i64 = source.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            let mut objects = source.prepare(
                "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%'
                 ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'index' THEN 1 ELSE 2 END, rowid",
            )?;
            for sql in objects.query_map([], |row| row.get::<_, String>(0))? {
                copy.execute_batch(&sql?)?;
            }
            copy.pragma_update(None, "user_version", version)?;
            Ok(())
        })()
        .map_err(|error| format!("the database {} cannot be read: {error}", path.display()))?;
        Self::prepare(copy).map(|_| ()).map_err(|error| {
            format!(
                "this binary cannot change the schema of the database {}: {error}",
                path.display()
            )
            .into()
        })
    }

    fn prepare(conn: Connection) -> Result<Self, Box<dyn Error>> {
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
            );
            CREATE TABLE IF NOT EXISTS release_events (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                event_id TEXT NOT NULL UNIQUE,
                release_id TEXT NOT NULL,
                tenant_id TEXT NOT NULL DEFAULT '',
                project_id TEXT NOT NULL DEFAULT '',
                event_json TEXT NOT NULL
            );",
        )?;
        let schema_version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if schema_version < 1 {
            // Existing v1 databases used the caller key as the primary key. Re-key them to
            // tenant/project scope before serving reads; the signed record supplies that scope.
            let mut stmt = conn.prepare("SELECT idempotency_key,record_json FROM releases")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut migrations = Vec::new();
            for row in rows {
                let (stored_key, json) = row?;
                let record: ReleaseRecord = serde_json::from_str(&json)?;
                let scoped = scoped_release_id(
                    &record.tenant_id,
                    &record.project_id,
                    &record.idempotency_key,
                );
                if stored_key != scoped {
                    migrations.push((stored_key, scoped));
                }
            }
            drop(stmt);
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let result = (|| -> Result<(), Box<dyn Error>> {
                for (old, new) in migrations {
                    conn.execute(
                        "UPDATE releases SET idempotency_key=?2 WHERE idempotency_key=?1",
                        params![old, new],
                    )?;
                }
                conn.execute_batch("PRAGMA user_version=1")?;
                Ok(())
            })();
            match result {
                Ok(()) => conn.execute_batch("COMMIT")?,
                Err(err) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(err);
                }
            }
        }
        if schema_version < 2 {
            let mut columns = Vec::new();
            let mut stmt = conn.prepare("PRAGMA table_info(release_events)")?;
            for row in stmt.query_map([], |row| row.get::<_, String>(1))? {
                columns.push(row?);
            }
            drop(stmt);
            conn.execute_batch("BEGIN IMMEDIATE")?;
            let result = (|| -> Result<(), Box<dyn Error>> {
                if !columns.iter().any(|name| name == "tenant_id") {
                    conn.execute_batch(
                        "ALTER TABLE release_events ADD COLUMN tenant_id TEXT NOT NULL DEFAULT ''",
                    )?;
                }
                if !columns.iter().any(|name| name == "project_id") {
                    conn.execute_batch(
                        "ALTER TABLE release_events ADD COLUMN project_id TEXT NOT NULL DEFAULT ''",
                    )?;
                }
                let mut stmt = conn.prepare(
                    "SELECT seq,event_json FROM release_events WHERE tenant_id='' OR project_id=''",
                )?;
                let rows = stmt.query_map([], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?;
                let mut updates = Vec::new();
                for row in rows {
                    let (seq, json) = row?;
                    let event: ReleaseEvent = serde_json::from_str(&json)?;
                    updates.push((seq, event.tenant_id, event.project_id));
                }
                drop(stmt);
                for (seq, tenant, project) in updates {
                    conn.execute(
                        "UPDATE release_events SET tenant_id=?2,project_id=?3 WHERE seq=?1",
                        params![seq, tenant, project],
                    )?;
                }
                conn.execute_batch("CREATE INDEX IF NOT EXISTS idx_release_events_scope_seq ON release_events(tenant_id,project_id,seq); PRAGMA user_version=2")?;
                Ok(())
            })();
            match result {
                Ok(()) => conn.execute_batch("COMMIT")?,
                Err(err) => {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(err);
                }
            }
        }
        crate::sync::schema(&conn)?;
        crate::source::schema(&conn)?;
        crate::managed::schema(&conn)?;
        records::require_json_text(&conn)?;
        Ok(Self { conn })
    }

    pub fn find_release(
        &self,
        tenant: &str,
        project: &str,
        key: &str,
    ) -> Result<Option<(String, ReleaseRecord)>, Box<dyn Error>> {
        let scoped = scoped_release_id(tenant, project, key);
        let row: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT request_hash, record_json FROM releases WHERE idempotency_key = ?1",
                [scoped],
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
        let scoped = scoped_release_id(&record.tenant_id, &record.project_id, &req.idempotency_key);
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<(), Box<dyn Error>> {
            let prior: Option<(String, String)> = self
                .conn
                .query_row(
                    "SELECT request_hash,record_json FROM releases WHERE idempotency_key=?1",
                    [&scoped],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if prior
                .as_ref()
                .is_some_and(|(old_hash, _)| old_hash != &hash)
            {
                return Err("idempotency key already used for a different release".into());
            }
            let changed = prior
                .as_ref()
                .map(|(_, old)| -> Result<bool, Box<dyn Error>> {
                    let old: ReleaseRecord = serde_json::from_str(old)?;
                    Ok(old.state != record.state || old.reason != record.reason)
                })
                .transpose()?
                .unwrap_or(true);
            self.conn.execute("INSERT INTO releases (idempotency_key,request_hash,record_json)
                VALUES (?1,?2,?3) ON CONFLICT(idempotency_key) DO UPDATE SET record_json=excluded.record_json",
                params![scoped, hash, json])?;
            if changed {
                let count: i64 = self.conn.query_row(
                    "SELECT COUNT(*) FROM release_events WHERE release_id=?1",
                    [&scoped],
                    |row| row.get(0),
                )?;
                let mut hasher = Sha256::new();
                hasher.update(b"release-state-v1\0");
                hasher.update(scoped.as_bytes());
                hasher.update([0]);
                hasher.update(count.to_be_bytes());
                let event = release_event(
                    record,
                    scoped.clone(),
                    hex::encode(hasher.finalize()),
                    "release.state_changed",
                    record.updated_at.clone(),
                );
                self.conn.execute(
                    "INSERT INTO release_events (event_id,release_id,tenant_id,project_id,event_json) VALUES (?1,?2,?3,?4,?5)",
                    params![event.event_id, scoped, event.tenant_id, event.project_id, serde_json::to_string(&event)?],
                )?;
            }
            crate::sync::enqueue(&self.conn, record)?;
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

    pub fn list_events(
        &self,
        tenant: &str,
        project: &str,
        after: u64,
        limit: u32,
    ) -> Result<ReleaseEventPage, Box<dyn Error>> {
        if tenant.is_empty() || project.is_empty() {
            return Err("tenant and project are required for event feed".into());
        }
        if !(1..=100).contains(&limit) {
            return Err("event limit must be 1..100".into());
        }
        let after = i64::try_from(after).map_err(|_| "event cursor is out of range")?;
        let mut statement = self.conn.prepare(
            "SELECT seq,event_json FROM release_events WHERE tenant_id=?1 AND project_id=?2 AND seq>?3 ORDER BY seq LIMIT ?4",
        )?;
        let rows = statement.query_map(
            params![tenant, project, after, i64::from(limit) + 1],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )?;
        let mut page = Vec::new();
        for row in rows {
            page.push(row?);
        }
        let has_more = page.len() > limit as usize;
        page.truncate(limit as usize);
        let next_cursor = if has_more {
            page.last().map(|(seq, _)| seq.to_string())
        } else {
            None
        };
        let events = page
            .into_iter()
            .map(|(_, json)| serde_json::from_str(&json))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ReleaseEventPage {
            events,
            next_cursor,
        })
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

    pub fn has_other_active_preview_run(
        &self,
        tenant: &str,
        project: &str,
        run: &str,
    ) -> Result<bool, Box<dyn Error>> {
        let mut stmt = self.conn.prepare("SELECT record_json FROM previews")?;
        for row in stmt.query_map([], |row| row.get::<_, String>(0))? {
            let preview: PreviewRecord = serde_json::from_str(&row?)?;
            if preview.tenant_id == tenant
                && preview.project_id == project
                && preview.run_id != run
                && matches!(
                    preview.state,
                    PreviewState::Ready | PreviewState::Deploying | PreviewState::RetryableFailure
                )
            {
                let released: bool = self.conn.query_row("SELECT EXISTS(SELECT 1 FROM releases WHERE json_extract(record_json,'$.tenant_id')=?1 AND json_extract(record_json,'$.project_id')=?2 AND json_extract(record_json,'$.run_id')=?3 AND json_extract(record_json,'$.state')='succeeded')", params![tenant,project,preview.run_id], |row|row.get(0))?;
                if !released {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub fn hold_other_project_previews(
        &self,
        tenant: &str,
        project: &str,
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
                    && record.state == PreviewState::Ready
                {
                    record.state = PreviewState::Held;
                    record.reason = Some("superseded by a newer project preview".into());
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

fn release_event(
    record: &ReleaseRecord,
    release_id: String,
    event_id: String,
    event_type: &str,
    occurred_at: String,
) -> ReleaseEvent {
    ReleaseEvent {
        schema_version: 1,
        event_id,
        event_type: event_type.into(),
        occurred_at,
        tenant_id: record.tenant_id.clone(),
        project_id: record.project_id.clone(),
        thread_id: record.thread_id.clone(),
        brief_id: record.brief_id.clone(),
        run_id: record.run_id.clone(),
        idempotency_key: record.idempotency_key.clone(),
        release_id,
        branch_ref: record.branch_ref.clone(),
        commit_sha: record.commit_sha.clone(),
        artifact_digest: record.artifact_digest.clone(),
        payload: ReleaseEventPayload {
            validated_tree_sha: record.validated_tree_sha.clone(),
            expected_main_head: record.expected_main_head.clone(),
            merge_commit_sha: record.merge_commit_sha.clone(),
            branch_ref: record.branch_ref.clone(),
            commit_sha: record.commit_sha.clone(),
            artifact_digest: record.artifact_digest.clone(),
            validation_id: record.validation_id.clone(),
            preview_id: record.preview_id.clone(),
            actor_id: record.actor_id.clone(),
            state: record.state,
            reason: record.reason.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ReleaseState;

    fn tables(path: &Path) -> Vec<String> {
        let conn = Connection::open(path).unwrap();
        let mut statement = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn check_accepts_an_older_schema_and_leaves_the_database_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("releases.db");
        assert!(
            Store::check(&path).is_ok(),
            "a database that does not exist yet"
        );
        assert!(!path.exists());
        // A database from before events carried their scope: `open` adds two columns.
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA user_version=1;
                 CREATE TABLE release_events (seq INTEGER PRIMARY KEY AUTOINCREMENT,
                     event_id TEXT NOT NULL UNIQUE, release_id TEXT NOT NULL, event_json TEXT NOT NULL);
                 INSERT INTO release_events (event_id,release_id,event_json) VALUES ('e','r','not read');",
            )
            .unwrap();
        Store::check(&path).unwrap();
        assert_eq!(tables(&path), ["release_events", "sqlite_sequence"]);
        let version: i64 = Connection::open(&path)
            .unwrap()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 1);
        // Also while the service holds the database open.
        let serving = Store::open(dir.path().join("serving.db")).unwrap();
        Store::check(dir.path().join("serving.db")).unwrap();
        drop(serving);
    }

    #[test]
    fn check_names_a_database_this_binary_cannot_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("releases.db");
        std::fs::write(&path, "not a database, and long enough to be read as one").unwrap();
        let error = Store::check(&path).unwrap_err().to_string();
        assert!(error.contains("cannot be read"), "{error}");
        std::fs::remove_file(&path).unwrap();
        // A table that a schema change of this binary reads, with other columns.
        Connection::open(&path)
            .unwrap()
            .execute_batch("PRAGMA user_version=1; CREATE TABLE release_events (other TEXT);")
            .unwrap();
        let error = Store::check(&path).unwrap_err().to_string();
        assert!(error.contains("cannot change the schema"), "{error}");
        assert_eq!(tables(&path), ["release_events"]);
    }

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
                        validated_tree_sha: None,
                        expected_main_head: None,
                        merge_commit_sha: None,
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
                .find_release("tenant", "project", "release-123")
                .unwrap()
                .unwrap()
                .1
                .state,
            ReleaseState::Pending
        );
        let first = reopened.list_events("tenant", "project", 0, 1).unwrap();
        assert_eq!(first.events.len(), 1);
        assert_eq!(first.events[0].event_type, "release.state_changed");
        assert_eq!(first.events[0].payload.state, ReleaseState::Pending);
        assert!(first.next_cursor.is_none());
        let record = reopened
            .find_release("tenant", "project", "release-123")
            .unwrap()
            .unwrap()
            .1;
        reopened.put_release(&req, &record).unwrap();
        assert_eq!(
            reopened
                .list_events("tenant", "project", 0, 100)
                .unwrap()
                .events
                .len(),
            1
        );
        let mut changed = record.clone();
        changed.state = ReleaseState::RetryableFailure;
        changed.reason = Some("temporary deployment failure".into());
        reopened.put_release(&req, &changed).unwrap();
        let page_one = reopened.list_events("tenant", "project", 0, 1).unwrap();
        assert!(page_one.next_cursor.is_some());
        let cursor = page_one.next_cursor.unwrap().parse().unwrap();
        let page_two = reopened
            .list_events("tenant", "project", cursor, 1)
            .unwrap();
        assert_eq!(
            page_two.events[0].payload.state,
            ReleaseState::RetryableFailure
        );
        assert_ne!(page_one.events[0].event_id, page_two.events[0].event_id);
        assert_eq!(
            reopened
                .list_events("tenant", "project", cursor, 1)
                .unwrap()
                .events[0]
                .event_id,
            page_two.events[0].event_id
        );
    }

    #[test]
    fn same_idempotency_key_is_isolated_by_tenant_and_project() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("releases.db")).unwrap();
        let req = ReleaseRequest {
            idempotency_key: "shared-key".into(),
            expected_main_head: "a".repeat(40),
            checkpoint_payload_b64: "payload".into(),
            checkpoint_signature_hex: "signature".into(),
            preview_id: "preview".into(),
            artifact_digest: "digest".into(),
            acceptance_payload_b64: "acceptance".into(),
            acceptance_signature_hex: "signature".into(),
        };
        let base = ReleaseRecord {
            schema_version: 1,
            idempotency_key: req.idempotency_key.clone(),
            tenant_id: "tenant-one".into(),
            project_id: "project-one".into(),
            thread_id: "thread".into(),
            brief_id: "brief".into(),
            run_id: "run".into(),
            branch_ref: "refs/heads/horde/run".into(),
            validation_id: "validation".into(),
            preview_id: "preview".into(),
            actor_id: "actor".into(),
            state: ReleaseState::Pending,
            validated_tree_sha: None,
            expected_main_head: None,
            merge_commit_sha: None,
            commit_sha: "b".repeat(40),
            artifact_digest: "digest".into(),
            reason: None,
            updated_at: chrono::Utc::now().to_rfc3339(),
        };
        store.put_release(&req, &base).unwrap();
        let mut second = base.clone();
        second.tenant_id = "tenant-two".into();
        store.put_release(&req, &second).unwrap();
        assert_eq!(
            store
                .find_release("tenant-one", "project-one", "shared-key")
                .unwrap()
                .unwrap()
                .1
                .tenant_id,
            "tenant-one"
        );
        assert_eq!(
            store
                .find_release("tenant-two", "project-one", "shared-key")
                .unwrap()
                .unwrap()
                .1
                .tenant_id,
            "tenant-two"
        );
        assert!(
            store
                .find_release("tenant-one", "project-two", "shared-key")
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .list_events("tenant-one", "project-one", 0, 100)
                .unwrap()
                .events
                .len(),
            1
        );
        assert_eq!(
            store
                .list_events("tenant-two", "project-one", 0, 100)
                .unwrap()
                .events
                .len(),
            1
        );
        let mut first_update = base.clone();
        first_update.state = ReleaseState::RetryableFailure;
        first_update.reason = Some("temporary deployment failure".into());
        store.put_release(&req, &first_update).unwrap();
        let page_one = store
            .list_events("tenant-one", "project-one", 0, 1)
            .unwrap();
        assert_eq!(page_one.events.len(), 1);
        assert!(page_one.next_cursor.is_some());
        let cursor: u64 = page_one.next_cursor.unwrap().parse().unwrap();
        let page_two = store
            .list_events("tenant-one", "project-one", cursor, 1)
            .unwrap();
        assert_eq!(page_two.events.len(), 1);
        assert_eq!(
            page_two.events[0].payload.state,
            ReleaseState::RetryableFailure
        );
        assert!(
            page_two
                .events
                .iter()
                .all(|event| event.tenant_id == "tenant-one")
        );
        let other_page = store
            .list_events("tenant-two", "project-one", cursor, 100)
            .unwrap();
        assert_eq!(other_page.events.len(), 1);
        assert_eq!(other_page.events[0].tenant_id, "tenant-two");
        assert!(
            store
                .list_events("tenant-one", "project-two", 0, 100)
                .unwrap()
                .events
                .is_empty()
        );
        assert_ne!(
            store
                .list_events("tenant-one", "project-one", 0, 100)
                .unwrap()
                .events[0]
                .release_id,
            store
                .list_events("tenant-two", "project-one", 0, 100)
                .unwrap()
                .events[0]
                .release_id
        );
    }

    #[test]
    fn legacy_unscoped_release_is_migrated_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE releases (idempotency_key TEXT PRIMARY KEY, request_hash TEXT NOT NULL, record_json TEXT NOT NULL);").unwrap();
        let record = ReleaseRecord {
            schema_version: 1,
            idempotency_key: "shared-key".into(),
            tenant_id: "tenant-one".into(),
            project_id: "project-one".into(),
            thread_id: "thread".into(),
            brief_id: "brief".into(),
            run_id: "run".into(),
            branch_ref: "refs/heads/horde/run".into(),
            validation_id: "validation".into(),
            preview_id: "preview".into(),
            actor_id: "actor".into(),
            state: ReleaseState::Pending,
            validated_tree_sha: None,
            expected_main_head: None,
            merge_commit_sha: None,
            commit_sha: "b".repeat(40),
            artifact_digest: "digest".into(),
            reason: None,
            updated_at: chrono::Utc::now().to_rfc3339(),
        };
        conn.execute(
            "INSERT INTO releases VALUES (?1,?2,?3)",
            params![
                "shared-key",
                "hash",
                serde_json::to_string(&record).unwrap()
            ],
        )
        .unwrap();
        drop(conn);
        let migrated = Store::open(&path).unwrap();
        assert!(
            migrated
                .find_release("tenant-one", "project-one", "shared-key")
                .unwrap()
                .is_some()
        );
        assert!(
            migrated
                .find_release("tenant-two", "project-one", "shared-key")
                .unwrap()
                .is_none()
        );
        drop(migrated);
        assert!(
            Store::open(&path)
                .unwrap()
                .find_release("tenant-one", "project-one", "shared-key")
                .unwrap()
                .is_some()
        );
    }
}
