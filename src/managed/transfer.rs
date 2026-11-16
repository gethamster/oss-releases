//! Build-scoped source and storage access carried only in worker memory.
use crate::source::MergedRevision;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GitSource {
    pub remote: String,
    pub revision: MergedRevision,
    pub token: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildTransfer {
    pub sources: BTreeMap<String, GitSource>,
    pub endpoint: String,
    pub token: String,
    #[serde(default)]
    pub artifacts: BTreeMap<String, RemoteArtifact>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteArtifact {
    pub artifact: super::Artifact,
    pub url: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    pub artifact: super::Artifact,
    pub url: String,
}

impl crate::store::Store {
    /// Check a narrowly scoped transfer credential against the live build lease.
    pub fn transfer_claim(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
    ) -> Result<Option<String>, Box<dyn std::error::Error>> {
        use rusqlite::OptionalExtension;
        Ok(self.conn.query_row(
            "SELECT l.token FROM managed_build_leases l JOIN managed_builds b ON b.id=l.build_id WHERE b.tenant_id=?1 AND b.project_id=?2 AND b.id=?3 AND l.expires_at>?4 UNION ALL SELECT l.token FROM managed_action_leases l JOIN managed_actions a ON a.id=l.action_id WHERE a.tenant_id=?1 AND a.project_id=?2 AND a.id=?3 AND l.expires_at>?4",
            rusqlite::params![tenant, project, id, chrono::Utc::now().timestamp()],
            |row| row.get(0),
        ).optional()?)
    }
}
