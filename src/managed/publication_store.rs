use super::{Mode, Outcome, PublishedArtifact, State};
use crate::store::Store;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, error::Error};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PublicationState {
    Pending,
    Succeeded,
    Failed,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub id: String,
    pub tenant_id: String,
    pub project_id: String,
    pub build_id: String,
    pub destination_id: String,
    pub state: PublicationState,
    pub artifacts: Vec<PublishedArtifact>,
    pub failure_code: Option<String>,
}

impl Store {
    /// Recent destination attempts for this exact build, without credentials.
    pub fn build_publications(
        &self,
        tenant: &str,
        project: &str,
        build: &str,
    ) -> Result<Vec<Publication>, Box<dyn Error>> {
        let mut query = self.conn.prepare(
            "SELECT record_json FROM managed_publications
             WHERE tenant_id=?1 AND project_id=?2
               AND json_extract(record_json,'$.build_id')=?3
             ORDER BY rowid DESC LIMIT 20",
        )?;
        let rows = query.query_map(params![tenant, project, build], |row| {
            row.get::<_, String>(0)
        })?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    /// Successful, currently authorized builds still awaiting this destination.
    pub fn pending_publications(
        &self,
        tenant: &str,
        project: &str,
        destination: &str,
        limit: u32,
        include_step_builds: bool,
    ) -> Result<Vec<super::Build>, Box<dyn Error>> {
        if !(1..=100).contains(&limit)
            || destination.len() != 64
            || !destination.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("invalid publication queue request".into());
        }
        let Some(configuration) = self.managed_project(tenant, project)? else {
            return Ok(Vec::new());
        };
        if !matches!(configuration.mode, Mode::Publish | Mode::Deploy)
            || (configuration.publication.is_some() && !include_step_builds)
        {
            return Ok(Vec::new());
        }
        let mut statement = self.conn.prepare(
            "SELECT b.record_json FROM managed_builds b
             WHERE b.tenant_id=?1 AND b.project_id=?2
               AND json_extract(b.record_json,'$.state')='succeeded'
               AND json_extract(b.record_json,'$.configuration.revision')=?3
               AND NOT EXISTS (SELECT 1 FROM managed_publications p
                   WHERE p.tenant_id=b.tenant_id AND p.project_id=b.project_id
                     AND json_extract(p.record_json,'$.build_id')=b.id
                     AND json_extract(p.record_json,'$.destination_id')=?4
                     AND json_extract(p.record_json,'$.state')='succeeded')
             ORDER BY b.rowid ASC LIMIT ?5",
        )?;
        let rows = statement.query_map(
            params![tenant, project, configuration.revision, destination, limit],
            |row| row.get::<_, String>(0),
        )?;
        let builds: Vec<super::Build> = rows
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect::<Result<_, Box<dyn Error>>>()?;
        Ok(builds
            .into_iter()
            .filter(|build| configuration.accepts_build(build))
            .collect())
    }

    pub fn find_publication(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
    ) -> Result<Option<Publication>, Box<dyn Error>> {
        let json:Option<String> = self.conn.query_row("SELECT record_json FROM managed_publications WHERE id=?1 AND tenant_id=?2 AND project_id=?3",params![id,tenant,project],|row|row.get(0)).optional()?;
        json.map(|s| serde_json::from_str(&s).map_err(Into::into))
            .transpose()
    }

    /// Record identity before any destination mutation. Only verified successful
    /// builds configured for publication can enter this queue.
    pub fn begin_publication(
        &self,
        tenant: &str,
        project: &str,
        build_id: &str,
        destination: &str,
    ) -> Result<Publication, Box<dyn Error>> {
        let build = self
            .find_build(tenant, project, build_id)?
            .ok_or("build not found in project")?;
        if build.state != State::Succeeded
            || !matches!(build.configuration.mode, Mode::Publish | Mode::Deploy)
            || destination.len() != 64
            || !destination.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("build or destination is not eligible for publication".into());
        }
        let id = hex::encode(Sha256::digest(serde_json::to_vec(&(
            build_id,
            destination,
        ))?));
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let json: Option<String> = tx
            .query_row(
                "SELECT record_json FROM managed_publications WHERE id=?1",
                [&id],
                |row| row.get(0),
            )
            .optional()?;
        let mut record = match json {
            Some(json) => serde_json::from_str(&json)?,
            None => Publication {
                id: id.clone(),
                tenant_id: tenant.into(),
                project_id: project.into(),
                build_id: build_id.into(),
                destination_id: destination.into(),
                state: PublicationState::Pending,
                artifacts: Vec::new(),
                failure_code: None,
            },
        };
        if record.tenant_id != tenant
            || record.project_id != project
            || record.build_id != build_id
            || record.destination_id != destination
        {
            return Err("publication identity conflict".into());
        }
        if record.state == PublicationState::Failed {
            record.state = PublicationState::Pending;
            record.failure_code = None;
        }
        tx.execute("INSERT INTO managed_publications(id,tenant_id,project_id,record_json) VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET record_json=excluded.record_json",params![id,tenant,project,serde_json::to_string(&record)?])?;
        tx.commit()?;
        Ok(record)
    }

    pub fn complete_publication(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        artifacts: Vec<PublishedArtifact>,
    ) -> Result<Publication, Box<dyn Error>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut record = self
            .find_publication(tenant, project, id)?
            .ok_or("publication not found in project")?;
        if record.state == PublicationState::Succeeded {
            return if record.artifacts == artifacts {
                Ok(record)
            } else {
                Err("publication result conflict".into())
            };
        }
        let receipt = self
            .build_result(tenant, project, &record.build_id)?
            .ok_or("build evidence missing")?;
        let Outcome::Succeeded {
            artifacts: expected,
            ..
        } = receipt.outcome
        else {
            return Err("build did not succeed".into());
        };
        let counts = |items: Vec<(super::ContentDigest, u64)>| {
            let mut counts = BTreeMap::new();
            for key in items {
                *counts.entry(key).or_insert(0u32) += 1;
            }
            counts
        };
        if artifacts
            .iter()
            .any(|a| a.destination_id != record.destination_id)
            || counts(expected.into_iter().map(|a| (a.digest, a.size)).collect())
                != counts(
                    artifacts
                        .iter()
                        .map(|a| (a.digest.clone(), a.size))
                        .collect(),
                )
        {
            return Err("published artifacts differ from successful build".into());
        }
        record.state = PublicationState::Succeeded;
        record.artifacts = artifacts;
        record.failure_code = None;
        tx.execute(
            "UPDATE managed_publications SET record_json=?2 WHERE id=?1",
            params![id, serde_json::to_string(&record)?],
        )?;
        tx.commit()?;
        Ok(record)
    }

    pub fn fail_publication(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        code: &str,
    ) -> Result<Publication, Box<dyn Error>> {
        if code.is_empty()
            || code.len() > 128
            || !code
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err("invalid publication failure code".into());
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut record = self
            .find_publication(tenant, project, id)?
            .ok_or("publication not found in project")?;
        if record.state != PublicationState::Succeeded {
            record.state = PublicationState::Failed;
            record.failure_code = Some(code.into());
            tx.execute(
                "UPDATE managed_publications SET record_json=?2 WHERE id=?1",
                params![id, serde_json::to_string(&record)?],
            )?;
        }
        tx.commit()?;
        Ok(record)
    }
}
