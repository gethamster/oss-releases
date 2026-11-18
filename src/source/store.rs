use super::MergedRevision;
use crate::store::Store;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::error::Error;

pub(crate) fn schema(connection: &Connection) -> Result<(), Box<dyn Error>> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS source_revisions (
        id TEXT PRIMARY KEY,
        tenant_id TEXT NOT NULL,
        project_id TEXT NOT NULL,
        record_json TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS github_merge_evidence (
        id TEXT PRIMARY KEY,
        evidence_json TEXT NOT NULL
    );",
    )?;
    Ok(())
}

fn revision_id(
    tenant: &str,
    project: &str,
    repository: &str,
    branch: &str,
    commit: &str,
) -> String {
    let mut digest = Sha256::new();
    for part in [tenant, project, repository, branch, commit] {
        digest.update(part.as_bytes());
        digest.update([0]);
    }
    hex::encode(digest.finalize())
}

impl Store {
    /// Retain an observation from the trusted Source reader, not an agent's
    /// assertion of approval. Repeated observations keep the same identity.
    pub fn record_source(&self, source: &MergedRevision) -> Result<String, Box<dyn Error>> {
        source.validate()?;
        let id = revision_id(
            &source.tenant_id,
            &source.project_id,
            &source.repository_id,
            &source.branch_ref,
            &source.commit_sha,
        );
        let json = serde_json::to_string(source)?;
        self.conn.execute(
            "INSERT INTO source_revisions(id,tenant_id,project_id,record_json) VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO NOTHING",
            params![id, source.tenant_id, source.project_id, json],
        )?;
        if self
            .find_source(&source.tenant_id, &source.project_id, &id)?
            .as_ref()
            != Some(source)
        {
            return Err("source observation conflicts with the recorded revision".into());
        }
        Ok(id)
    }

    /// The retained identity of `commit` on this source's branch, when a
    /// trusted reader observed it before.
    pub(crate) fn recorded_revision(
        &self,
        source: &super::Source,
        commit: &str,
    ) -> Result<Option<MergedRevision>, Box<dyn Error>> {
        let id = revision_id(
            &source.tenant_id,
            &source.project_id,
            &source.repository_id,
            &format!("refs/heads/{}", source.branch),
            commit,
        );
        self.find_source(&source.tenant_id, &source.project_id, &id)
    }

    pub fn find_source(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
    ) -> Result<Option<MergedRevision>, Box<dyn Error>> {
        let json: Option<String> = self.conn.query_row(
            "SELECT record_json FROM source_revisions WHERE id=?1 AND tenant_id=?2 AND project_id=?3",
            params![id, tenant, project], |row| row.get(0),
        ).optional()?;
        json.map(|json| serde_json::from_str(&json).map_err(Into::into))
            .transpose()
    }
}
