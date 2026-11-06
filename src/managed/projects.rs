//! Authorized project configuration is durable and rejects stale writers.
use super::Project;
use crate::store::Store;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::error::Error;

impl Store {
    /// Retain trusted configuration. Changed settings require a higher revision;
    /// replaying the same revision must preserve every configured field.
    pub fn configure_project(&self, project: &Project) -> Result<(), Box<dyn Error>> {
        project.source.validate()?;

        super::validate_source_inputs(&project.source.tenant_id, &project.source_inputs)?;
        if project.mode == super::Mode::Deploy && project.deployment.is_none() {
            return Err("deployment requires a configured source-controlled step".into());
        }
        super::validate_variables(&project.environment, &project.variables)?;
        super::secrets::validate(&project.variables, &project.secrets)?;
        for bindings in project.publication.iter().chain(project.deployment.iter()) {
            bindings.validate()?;
        }
        let revision = i64::try_from(project.revision)?;
        if revision < 1 {
            return Err("project configuration revision must be positive".into());
        }
        let json = serde_json::to_string(project)?;
        if json.len() > 65_536 {
            return Err("project configuration exceeds its limit".into());
        }
        let source = &project.source;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        self.validate_artifact_inputs(&project.source.tenant_id, &project.artifact_inputs)?;
        let prior: Option<(i64, String)> = tx.query_row(
            "SELECT revision,record_json FROM managed_projects WHERE tenant_id=?1 AND project_id=?2",
            params![source.tenant_id, source.project_id], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        if let Some((stored_revision, stored_json)) = prior {
            if stored_revision > revision || (stored_revision == revision && stored_json != json) {
                return Err("project configuration changed; use a newer revision".into());
            }
            if stored_revision == revision {
                return Ok(());
            }
        }
        tx.execute(
            "INSERT INTO managed_projects(tenant_id,project_id,revision,record_json) VALUES(?1,?2,?3,?4)
            ON CONFLICT(tenant_id,project_id) DO UPDATE SET revision=excluded.revision,record_json=excluded.record_json",
            params![source.tenant_id,source.project_id,revision,json],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// List configured project identities for an authorized controller to filter.
    pub fn managed_project_scopes(&self) -> Result<Vec<(String, String)>, Box<dyn Error>> {
        let mut statement = self.conn.prepare(
            "SELECT tenant_id,project_id FROM managed_projects UNION SELECT tenant_id,project_id FROM managed_preparations UNION SELECT b.tenant_id,b.project_id FROM managed_builds b JOIN managed_preparation_sources s ON s.build_id=b.id JOIN managed_build_results r ON r.build_id=b.id ORDER BY tenant_id,project_id",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Return only the configuration owned by the specified tenant and project.
    pub fn managed_project(
        &self,
        tenant: &str,
        project: &str,
    ) -> Result<Option<Project>, Box<dyn Error>> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT record_json FROM managed_projects WHERE tenant_id=?1 AND project_id=?2",
                params![tenant, project],
                |row| row.get(0),
            )
            .optional()?;
        json.map(|json| serde_json::from_str(&json).map_err(Into::into))
            .transpose()
    }
}
