//! Optional managed builds consume retained merged-source observations.
//! Existing delivery and promotion paths never opt into this configuration.
use crate::{source::MergedRevision, store::Store};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    path::{Component, Path},
};

/// Maximum combined managed build output, sized for native distribution archives.
/// Source archives and diagnostic logs retain their smaller independent bounds.
pub const MAX_ARTIFACT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Most stored build bytes in one page of pending builds. A controller reads
/// at most 8 MiB of a response, and one preparation build can be 256 KiB.
pub const PENDING_PAGE_BYTES: usize = 6 * 1024 * 1024;

mod preparation;
mod retention;
pub use preparation::{
    MAX_PREPARATION_BYTES, Preparation, PreparationRequest, PreparationSource, PreparationStatus,
};
pub use retention::RETAINED_SUCCESSFUL_BUILDS;
mod artifact_inputs;
mod declared_inputs;
mod secret_input;
mod secrets;
mod source_inputs;
pub use declared_inputs::{DeclaredInput, Hold, Refused};
mod transfer;
pub use artifact_inputs::{ArtifactInput, artifact_input_receipt};
pub use secrets::{Bindings, SecretBinding};
pub use transfer::{BuildTransfer, GitSource, RemoteArtifact, Upload};
mod actions;
pub use actions::{Action, ActionClaim, ActionState, Phase};
mod allocation;
pub use allocation::{ExecutionAssignment, ExecutionCapacity};
mod leases;
pub use leases::Claim;
mod expiry;
pub use expiry::{
    CLOSED_BY_RELEASES, ClosedBuild, EXPIRED_PREPARATION_RELEASED, EXPIRED_PROJECT_DISABLED,
    EXPIRED_SETTINGS_CHANGED, EXPIRED_SOURCE_INPUT_WITHDRAWN, RUNNER_ACCESS_REVOKED,
    RUNNER_LEASE_EXPIRED,
};
mod digest;
pub use digest::ContentDigest;
mod results;
pub use results::{ABANDONED, Abandon, Artifact, Check, Outcome, Receipt};
mod artifacts;
pub use artifacts::{ArtifactStore, RetainTimings};
mod reconcile;
pub use reconcile::Project;
mod configuration_events;
mod projects;
pub use configuration_events::Actor;
#[cfg(test)]
pub(crate) use projects::{all_projects, readable_projects};
mod recipe;
pub use recipe::DaggerRecipe;
mod runner;
pub use runner::{DaggerRunner, Execution};
mod destination;
pub use destination::{Destination, Publisher};
mod github;
pub use github::{GithubDestination, GithubPublisher};
mod publication;
pub use publication::{FetchError, FetchReport, PublishedArtifact, S3Destination, S3Publisher};
mod publication_store;
pub use publication_store::{Publication, PublicationState};
mod check_results;
pub use check_results::{CheckReport, CheckResult, CheckStatus, valid_target};

/// Parse a request body or operator file, rejecting every field its type does
/// not know, at any depth. Project configuration, source identities and build
/// inputs are also stored records, and stored records must stay readable by a
/// binary one version older than their writer, so their types ignore unknown
/// fields and strictness is applied here, where untrusted input enters.
pub fn strict<T: serde::de::DeserializeOwned>(
    value: serde_json::Value,
) -> Result<T, Box<dyn Error>> {
    let mut unknown = None;
    let parsed = serde_ignored::deserialize(value, |path| {
        unknown.get_or_insert_with(|| path.to_string());
    })?;
    match unknown {
        Some(path) => Err(format!("unknown field {path}").into()),
        None => Ok(parsed),
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Disabled,
    BuildOnly,
    Publish,
    Deploy,
}

/// Stored inside each build record, so unknown fields are tolerated: a binary
/// one version older must still read records written by a newer one.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Configuration {
    /// Installation-owned dependency job, independent of release settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preparation: Option<Preparation>,
    #[serde(default)]
    pub mode: Mode,
    pub revision: u64,
    pub repository_id: String,
    pub branch: String,
    pub recipe: String,
    pub recipe_sha256: String,
    pub platform: String,
    pub required_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub environment: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variables: BTreeMap<String, String>,
    /// Exact revisions of other enrolled sources required by this build.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_inputs: BTreeMap<String, crate::source::MergedRevision>,
    /// The names in `source_inputs` that the recipe declared. Their revisions
    /// came from this build's own source commit, not from a project setting.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub declared_source_inputs: BTreeSet<String>,
    /// Immutable outputs of successful builds in this tenant.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub artifact_inputs: BTreeMap<String, ArtifactInput>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, SecretBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<Bindings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<Bindings>,
}

fn validate_variables(
    environment: &str,
    variables: &BTreeMap<String, String>,
) -> Result<(), Box<dyn Error>> {
    if environment.len() > 128
        || !environment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        || variables.len() > 256
        || serde_json::to_vec(variables)?.len() > 32 * 1024
        || variables.iter().any(|(name, value)| {
            let mut bytes = name.bytes();
            name.len() > 128
                || !bytes
                    .next()
                    .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
                || !bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                || value.contains('\0')
        })
    {
        return Err("invalid build environment or variable snapshot (maximum 32 KiB)".into());
    }
    Ok(())
}

pub(crate) fn validate_source_inputs(
    tenant: &str,
    inputs: &BTreeMap<String, MergedRevision>,
) -> Result<(), Box<dyn Error>> {
    if inputs.len() > 16 {
        return Err("too many source inputs".into());
    }
    for (name, revision) in inputs {
        revision.validate()?;
        if name.is_empty()
            || name.len() > 64
            || name == "source"
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || revision.tenant_id != tenant
        {
            return Err("invalid source input name or tenant".into());
        }
    }
    Ok(())
}

impl Configuration {
    fn validate(&self, source: &MergedRevision) -> Result<(), Box<dyn Error>> {
        source.validate()?;
        if let Some(preparation) = &self.preparation {
            preparation.validate()?;
            if preparation.runtime.get("platform").and_then(|v| v.as_str())
                != Some(self.platform.as_str())
            {
                return Err("preparation runtime platform mismatch".into());
            }
            if self.mode != Mode::BuildOnly
                || self.publication.is_some()
                || self.deployment.is_some()
                || !self.secrets.is_empty()
                || !self.variables.is_empty()
                || self.recipe != "dependency-preparation"
                || self.recipe_sha256 != preparation.implementation_sha256
                || self.required_checks != ["dependencies"]
                || !matches!(self.platform.as_str(), "linux/amd64" | "linux/arm64")
            {
                return Err("invalid dependency preparation execution configuration".into());
            }
        }
        validate_variables(&self.environment, &self.variables)?;
        validate_source_inputs(&source.tenant_id, &self.source_inputs)?;
        if !self
            .declared_source_inputs
            .iter()
            .all(|name| self.source_inputs.contains_key(name))
        {
            return Err("a declared source input has no resolved revision".into());
        }
        artifact_inputs::validate(&self.artifact_inputs)?;
        secrets::validate(&self.variables, &self.secrets)?;
        for bindings in self.publication.iter().chain(self.deployment.iter()) {
            bindings.validate()?;
        }
        let path = Path::new(&self.recipe);
        if self.mode == Mode::Disabled {
            return Err("managed releases are disabled".into());
        }
        if self.revision == 0
            || self.repository_id != source.repository_id
            || format!("refs/heads/{}", self.branch) != source.branch_ref
            || self.recipe.is_empty()
            || path.is_absolute()
            || path
                .components()
                .any(|p| !matches!(p, Component::Normal(_)))
            || self.recipe_sha256.len() != 64
            || !self.recipe_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || self.platform.is_empty()
            || self.platform.len() > 64
            || !self
                .platform
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/_-".contains(&b))
            || self.required_checks.len() > 64
            || self.required_checks.iter().any(|name| {
                name.is_empty() || name.len() > 256 || name.chars().any(char::is_control)
            })
        {
            return Err("invalid managed build configuration or source binding".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Queued,
    Running,
    Succeeded,
    Failed,
    /// Reported by the build list and detail responses for a queued build that
    /// `pending` no longer returns. Derived when read and never stored: the
    /// record stays `queued`, and reads as `queued` again if it becomes buildable.
    Superseded,
}

/// A stored record. Unknown fields are tolerated so that a binary one version
/// older can still read builds written by a newer one.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Build {
    pub schema_version: u32,
    pub id: String,
    pub source_id: String,
    pub source: MergedRevision,
    pub configuration: Configuration,
    pub state: State,
    /// Unix seconds. Missing on builds stored before event times were recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
}

pub(crate) fn schema(connection: &Connection) -> Result<(), Box<dyn Error>> {
    crate::telemetry::managed::schema(connection)?;
    declared_inputs::schema(connection)?;
    check_results::schema(connection)?;
    connection.execute_batch(configuration_events::SCHEMA)?;
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS managed_preparations (
        tenant_id TEXT NOT NULL, project_id TEXT NOT NULL, slot TEXT NOT NULL,
        build_id TEXT NOT NULL, request_json TEXT NOT NULL,
        PRIMARY KEY(tenant_id,project_id,slot)
    );
    CREATE TABLE IF NOT EXISTS managed_retired_preparations (build_id TEXT PRIMARY KEY);
    CREATE TABLE IF NOT EXISTS managed_preparation_sources (build_id TEXT PRIMARY KEY, request_json TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS managed_actions(id TEXT PRIMARY KEY,tenant_id TEXT NOT NULL,project_id TEXT NOT NULL,record_json TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS managed_action_leases(action_id TEXT PRIMARY KEY REFERENCES managed_actions(id),worker TEXT NOT NULL,token TEXT NOT NULL,expires_at INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS managed_action_attempts(action_id TEXT NOT NULL REFERENCES managed_actions(id),attempt INTEGER NOT NULL,record_json TEXT NOT NULL,PRIMARY KEY(action_id,attempt));
    CREATE TABLE IF NOT EXISTS managed_projects (
        tenant_id TEXT NOT NULL,
        project_id TEXT NOT NULL,
        revision INTEGER NOT NULL,
        record_json TEXT NOT NULL,
        PRIMARY KEY(tenant_id,project_id)
    );
    CREATE TABLE IF NOT EXISTS managed_builds (
        id TEXT PRIMARY KEY,
        tenant_id TEXT NOT NULL,
        project_id TEXT NOT NULL,
        record_json TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS managed_builds_source_environment ON managed_builds(
        tenant_id, project_id, json_extract(record_json,'$.source.commit_sha'),
        coalesce(json_extract(record_json,'$.configuration.environment'),'')
    );
    CREATE INDEX IF NOT EXISTS managed_builds_revision_state ON managed_builds(
        tenant_id, project_id, json_extract(record_json,'$.configuration.revision'),
        json_extract(record_json,'$.state')
    );
    CREATE TABLE IF NOT EXISTS managed_build_inputs (
        tenant_id TEXT NOT NULL,
        project_id TEXT NOT NULL,
        fingerprint TEXT NOT NULL,
        build_id TEXT NOT NULL REFERENCES managed_builds(id),
        PRIMARY KEY(tenant_id,project_id,fingerprint)
    );
    CREATE TABLE IF NOT EXISTS managed_deployment_targets (
        tenant_id TEXT NOT NULL,
        project_id TEXT NOT NULL,
        revision INTEGER NOT NULL,
        observation TEXT NOT NULL,
        build_id TEXT REFERENCES managed_builds(id),
        PRIMARY KEY(tenant_id,project_id)
    );
    CREATE TABLE IF NOT EXISTS managed_build_leases (
        build_id TEXT PRIMARY KEY REFERENCES managed_builds(id),
        worker TEXT NOT NULL,
        token TEXT NOT NULL,
        expires_at INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS managed_execution_assignments (
        kind TEXT NOT NULL, job_id TEXT NOT NULL, binding TEXT NOT NULL, capacity_key TEXT NOT NULL,
        PRIMARY KEY(kind,job_id)
    );
    CREATE INDEX IF NOT EXISTS managed_execution_capacity ON managed_execution_assignments(capacity_key);
    CREATE TABLE IF NOT EXISTS managed_build_results (
        build_id TEXT PRIMARY KEY REFERENCES managed_builds(id),
        token TEXT NOT NULL,
        record_json TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS managed_publications (
        id TEXT PRIMARY KEY,
        tenant_id TEXT NOT NULL,
        project_id TEXT NOT NULL,
        record_json TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS managed_publications_build ON managed_publications(
        tenant_id, project_id, json_extract(record_json,'$.build_id')
    );",
    )?;
    Ok(())
}

impl Store {
    /// Oldest unfinished builds still authorized by the current project settings.
    /// Completed history cannot hide an older queued build, but a newer build of
    /// the same branch that is still pending or has succeeded supersedes it, so a
    /// backlog (for example after a worker outage) builds only the branch head.
    /// A build a worker has claimed stays listed so that worker can finish it.
    /// The page also ends before it exceeds [`PENDING_PAGE_BYTES`]; it always
    /// holds the oldest build, so a controller that polls again reaches the rest.
    pub fn pending_builds(
        &self,
        tenant: &str,
        project: &str,
        limit: u32,
    ) -> Result<Vec<Build>, Box<dyn Error>> {
        if !(1..=100).contains(&limit) {
            return Err("build list limit must be between 1 and 100".into());
        }
        let mut statement = self.conn.prepare(
            "SELECT b.rowid, b.record_json FROM managed_builds b
             WHERE b.tenant_id=?1 AND b.project_id=?2
               AND NOT EXISTS (SELECT 1 FROM managed_build_results r WHERE r.build_id=b.id)
             ORDER BY b.rowid ASC",
        )?;
        let rows = statement.query_map(params![tenant, project], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut builds = Vec::new();
        let mut bytes = 0;
        for row in rows {
            let (rowid, record) = row?;
            let build: Build = serde_json::from_str(&record)?;
            if self.outstanding_build(tenant, project, rowid, &build)? {
                bytes += record.len();
                if bytes > PENDING_PAGE_BYTES && !builds.is_empty() {
                    break;
                }
                builds.push(build);
                if builds.len() == limit as usize {
                    break;
                }
            }
        }
        Ok(builds)
    }

    /// Whether an unfinished build is still work for a controller.
    fn outstanding_build(
        &self,
        tenant: &str,
        project: &str,
        rowid: i64,
        build: &Build,
    ) -> Result<bool, Box<dyn Error>> {
        Ok(self.accepts_managed_build(build)?
            && (build.state == State::Running
                || !self.superseded_build(tenant, project, rowid, build)?))
    }

    /// The state the build list and detail responses report: a queued build
    /// that `pending_builds` no longer returns is `superseded`, not `queued`.
    pub fn reported_state(
        &self,
        tenant: &str,
        project: &str,
        build: &Build,
    ) -> Result<State, Box<dyn Error>> {
        if build.state != State::Queued {
            return Ok(build.state.clone());
        }
        let rowid: i64 = self.conn.query_row(
            "SELECT rowid FROM managed_builds WHERE id=?1 AND tenant_id=?2 AND project_id=?3",
            params![build.id, tenant, project],
            |row| row.get(0),
        )?;
        Ok(if self.outstanding_build(tenant, project, rowid, build)? {
            State::Queued
        } else {
            State::Superseded
        })
    }

    /// Whether a newer build of the same repository branch, still authorized by
    /// the current settings, is pending or succeeded. Preparation builds are
    /// keyed by their own request and are never superseded here.
    fn superseded_build(
        &self,
        tenant: &str,
        project: &str,
        rowid: i64,
        build: &Build,
    ) -> Result<bool, Box<dyn Error>> {
        if build.configuration.preparation.is_some() {
            return Ok(false);
        }
        let mut statement = self.conn.prepare(
            "SELECT b.record_json FROM managed_builds b
             LEFT JOIN managed_build_results r ON r.build_id=b.id
             WHERE b.tenant_id=?1 AND b.project_id=?2 AND b.rowid>?3
               AND json_extract(b.record_json,'$.source.repository_id')=?4
               AND json_extract(b.record_json,'$.source.branch_ref')=?5
               AND json_extract(b.record_json,'$.configuration.preparation') IS NULL
               AND (r.build_id IS NULL OR json_extract(r.record_json,'$.outcome.status')='succeeded')
             ORDER BY b.rowid DESC",
        )?;
        let rows = statement.query_map(
            params![
                tenant,
                project,
                rowid,
                build.source.repository_id,
                build.source.branch_ref
            ],
            |row| row.get::<_, String>(0),
        )?;
        for row in rows {
            let newer: Build = serde_json::from_str(&row?)?;
            if self.accepts_managed_build(&newer)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Read a bounded page of builds in reverse submission order for one project.
    pub fn recent_builds(
        &self,
        tenant: &str,
        project: &str,
        limit: u32,
    ) -> Result<Vec<Build>, Box<dyn Error>> {
        if !(1..=100).contains(&limit) {
            return Err("build list limit must be between 1 and 100".into());
        }
        let mut statement = self.conn.prepare(
            "SELECT record_json FROM managed_builds WHERE tenant_id=?1 AND project_id=?2 ORDER BY rowid DESC LIMIT ?3",
        )?;
        let rows = statement.query_map(params![tenant, project, limit], |row| {
            row.get::<_, String>(0)
        })?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    /// Read builds of one exact commit and environment, including historical receipts.
    pub fn builds_for_source_commit(
        &self,
        tenant: &str,
        project: &str,
        commit: &str,
        environment: &str,
        limit: u32,
    ) -> Result<Vec<Build>, Box<dyn Error>> {
        if !(1..=100).contains(&limit) {
            return Err("build list limit must be between 1 and 100".into());
        }
        let mut statement = self.conn.prepare(
            "SELECT record_json FROM managed_builds WHERE tenant_id=?1 AND project_id=?2
             AND json_extract(record_json,'$.source.commit_sha')=?3
             AND coalesce(json_extract(record_json,'$.configuration.environment'),'')=?4
             ORDER BY rowid DESC LIMIT ?5",
        )?;
        let rows = statement.query_map(
            params![tenant, project, commit, environment, limit],
            |row| row.get::<_, String>(0),
        )?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    /// The caller supplies trusted project configuration; a request cannot
    /// substitute an unobserved revision or a source in another project.
    pub fn enqueue_build(
        &self,
        tenant: &str,
        project: &str,
        source_id: &str,
        configuration: Configuration,
    ) -> Result<Build, Box<dyn Error>> {
        // Preparation may call this inside its binding transaction. Ordinary
        // callers acquire the same writer lock before validating artifact refs.
        let tx = if self.conn.is_autocommit() {
            Some(rusqlite::Transaction::new_unchecked(
                &self.conn,
                rusqlite::TransactionBehavior::Immediate,
            )?)
        } else {
            None
        };
        let source = self
            .find_source(tenant, project, source_id)?
            .ok_or("merged source was not observed in this project")?;
        configuration.validate(&source)?;
        self.validate_artifact_inputs(tenant, &configuration.artifact_inputs)?;
        let id = hex::encode(Sha256::digest(serde_json::to_vec(&(
            source_id,
            &configuration,
        ))?));
        let build = Build {
            schema_version: 1,
            id: id.clone(),
            source_id: source_id.into(),
            source,
            configuration,
            state: State::Queued,
            queued_at: Some(chrono::Utc::now().timestamp()),
            started_at: None,
            finished_at: None,
        };
        let inserted = self.conn.execute(
            "INSERT INTO managed_builds(id,tenant_id,project_id,record_json) VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO NOTHING",
            params![id,tenant,project,serde_json::to_string(&build)?],
        )?;
        if inserted == 1 {
            crate::telemetry::managed::queued(&self.conn, &build, "build");
        }
        let recorded = self
            .find_build(tenant, project, &id)?
            .ok_or("managed build was not retained")?;
        if recorded.source != build.source || recorded.configuration != build.configuration {
            return Err("managed build identity conflicts with its recorded inputs".into());
        }
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(recorded)
    }

    pub fn find_build(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
    ) -> Result<Option<Build>, Box<dyn Error>> {
        let json: Option<String> = self.conn.query_row(
            "SELECT record_json FROM managed_builds WHERE id=?1 AND tenant_id=?2 AND project_id=?3",
            params![id,tenant,project], |row| row.get(0),
        ).optional()?;
        json.map(|json| serde_json::from_str(&json).map_err(Into::into))
            .transpose()
    }
}
