//! Authorized project configuration is durable and rejects stale writers.
use super::{Actor, Project};
use crate::store::{InvalidRecord, Store, decode};
use rusqlite::Connection;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params, types::Value};
use std::error::Error;

impl Store {
    /// Retain trusted configuration. Changed settings require a higher revision;
    /// replaying the same revision must preserve every configured field.
    /// The change, if any, is recorded as made by this process.
    pub fn configure_project(&self, project: &Project) -> Result<(), Box<dyn Error>> {
        self.configure_project_by(project, &Actor::this_process())
    }

    /// [`Store::configure_project`] by ACTOR: a new revision is kept with who
    /// wrote it, when, and what changed, in the same transaction.
    pub fn configure_project_by(
        &self,
        project: &Project,
        actor: &Actor,
    ) -> Result<(), Box<dyn Error>> {
        project.source.validate()?;

        super::validate_source_inputs(&project.source.tenant_id, &project.source_inputs)?;
        // Only a registered Mac needs this approval, and a deployment must never step back.
        if project.follow_approved_source
            && (project.mode == super::Mode::Deploy
                || project.mode == super::Mode::Publish
                || !project.platform.starts_with("darwin/")
                || !matches!(project.source.provider, crate::source::Provider::OurGit))
        {
            return Err(
                "follow_approved_source needs a build_only Mac project with an Our Git source"
                    .into(),
            );
        }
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
        // The prior record is compared, never decoded: a newer revision replaces
        // a record this binary cannot read.
        let prior: Option<(i64, Value)> = tx.query_row(
            "SELECT revision,record_json FROM managed_projects WHERE tenant_id=?1 AND project_id=?2",
            params![source.tenant_id, source.project_id], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        if let Some((stored_revision, stored)) = &prior {
            let stored_revision = *stored_revision;
            let same = matches!(stored, Value::Text(stored) if *stored == json);
            if stored_revision > revision || (stored_revision == revision && !same) {
                return Err("project configuration changed; use a newer revision".into());
            }
            if stored_revision == revision {
                return Ok(());
            }
        }
        let prior = prior.map(|(revision, stored)| match stored {
            Value::Text(text) => (revision, Some(text)),
            _ => (revision, None),
        });
        super::configuration_events::record(&tx, project, &json, prior, actor)?;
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
    /// A stored record this binary cannot read is an [`InvalidRecord`] error.
    pub fn managed_project(
        &self,
        tenant: &str,
        project: &str,
    ) -> Result<Option<Project>, Box<dyn Error>> {
        let stored: Option<Value> = self
            .conn
            .query_row(
                "SELECT record_json FROM managed_projects WHERE tenant_id=?1 AND project_id=?2",
                params![tenant, project],
                |row| row.get(0),
            )
            .optional()?;
        stored
            .map(|value| decode(PROJECTS, format!("{tenant}/{project}"), value).map_err(Into::into))
            .transpose()
    }

    /// The stored revision of a project, also when its record cannot be read.
    pub fn managed_project_revision(
        &self,
        tenant: &str,
        project: &str,
    ) -> Result<Option<u64>, Box<dyn Error>> {
        let revision: Option<i64> = self
            .conn
            .query_row(
                "SELECT revision FROM managed_projects WHERE tenant_id=?1 AND project_id=?2",
                params![tenant, project],
                |row| row.get(0),
            )
            .optional()?;
        revision.map(u64::try_from).transpose().map_err(Into::into)
    }
}

const PROJECTS: &str = "managed_projects";

/// Every readable project of a tenant. An unreadable one is skipped with an
/// alert line, so it cannot stop work for the other projects.
pub(crate) fn readable_projects(
    conn: &Connection,
    tenant: &str,
) -> Result<Vec<Project>, Box<dyn Error>> {
    Ok(tenant_projects(conn, tenant)?
        .into_iter()
        .filter_map(|project| project.map_err(|invalid| invalid.alert()).ok())
        .collect())
}

/// Every project of a tenant, for a caller that must not act on a partial set,
/// such as deleting artifacts nothing references: an unreadable project is an
/// [`InvalidRecord`] error.
pub(crate) fn all_projects(
    conn: &Connection,
    tenant: &str,
) -> Result<Vec<Project>, Box<dyn Error>> {
    tenant_projects(conn, tenant)?
        .into_iter()
        .map(|project| project.map_err(Into::into))
        .collect()
}

fn tenant_projects(
    conn: &Connection,
    tenant: &str,
) -> Result<Vec<Result<Project, InvalidRecord>>, Box<dyn Error>> {
    let mut statement = conn.prepare(
        "SELECT project_id,record_json FROM managed_projects WHERE tenant_id=?1 ORDER BY project_id",
    )?;
    let rows = statement.query_map([tenant], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Value>(1)?))
    })?;
    let mut projects = Vec::new();
    for row in rows {
        let (project, value) = row?;
        projects.push(decode(PROJECTS, format!("{tenant}/{project}"), value));
    }
    Ok(projects)
}
