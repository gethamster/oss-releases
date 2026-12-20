//! Bounded retention for ordinary build outputs.
//!
//! Every successful build keeps its receipt forever, but its artifact bytes are
//! only needed while something can still read them: the newest builds (latest
//! outputs, followed component inputs, preview publication), builds another
//! build or project names as an input, and builds whose publication or
//! post-build action is unfinished or not yet created. Older builds are retired, which makes their artifact
//! downloads answer 410, and bytes no live build references are deleted.
use super::{Action, ActionState, Build, Mode, Outcome, Phase, Project, Receipt, State};
use crate::store::Store;
use rusqlite::{Transaction, TransactionBehavior, params};
use std::collections::BTreeSet;
use std::error::Error;

/// Successful builds per project whose outputs are always retained.
pub const RETAINED_SUCCESSFUL_BUILDS: usize = 5;

impl Store {
    /// Reclaim only unreceipted canonical objects in a fully settled scope.
    /// Busy or no-result scopes can starve collection forever; expiry is not abandonment.
    pub fn prune_unreceipted_artifacts(
        &self,
        tenant: &str,
        project: &str,
        spool: &super::ArtifactStore,
    ) -> Result<u64, Box<dyn Error>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let known: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM managed_projects WHERE tenant_id=?1 AND project_id=?2)
             OR EXISTS(SELECT 1 FROM managed_preparations WHERE tenant_id=?1 AND project_id=?2)
             OR EXISTS(SELECT 1 FROM managed_builds b
                JOIN managed_preparation_sources s ON s.build_id=b.id
                JOIN managed_build_results r ON r.build_id=b.id
                WHERE b.tenant_id=?1 AND b.project_id=?2)",
            params![tenant, project],
            |row| row.get(0),
        )?;
        if !known || !scope_settled(&tx, tenant, project)? {
            return Ok(0);
        }
        let roots = semantic_roots(&tx, tenant, project)?;
        let reclaimed = spool.prune_unrooted(tenant, project, &roots)?;
        tx.commit()?;
        Ok(reclaimed)
    }

    /// Retire superseded successful builds of one project and delete the
    /// artifact bytes that no retained build of that project still names.
    /// Safe while the project is busy: running builds only read older outputs
    /// through declared artifact inputs, which are never retired.
    pub fn retire_superseded_builds(
        &self,
        tenant: &str,
        project: &str,
        spool: &super::ArtifactStore,
    ) -> Result<usize, Box<dyn Error>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let configured: Option<Project> = self.managed_project(tenant, project)?;
        let referenced = referenced_builds(&tx, tenant)?;
        let unfinished = unfinished_builds(&tx, tenant, project)?;
        let published = published_builds(&tx, tenant, project)?;
        let succeeded_actions = succeeded_actions(&tx, tenant, project)?;
        // Newest first, so the first RETAINED_SUCCESSFUL_BUILDS are kept.
        let mut statement = tx.prepare(
            "SELECT b.record_json, EXISTS(SELECT 1 FROM managed_retired_preparations p WHERE p.build_id=b.id)
             FROM managed_builds b JOIN managed_build_results r ON r.build_id=b.id
             WHERE b.tenant_id=?1 AND b.project_id=?2 ORDER BY b.rowid DESC",
        )?;
        let builds = statement
            .query_map(params![tenant, project], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
            })?
            .map(|row| {
                let (json, retired) = row?;
                Ok((serde_json::from_str::<Build>(&json)?, retired))
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        drop(statement);
        let mut successful = 0;
        let mut retired_now = 0;
        for (build, retired) in builds {
            // Preparations keep their own idle-only cache pruning.
            if build.state != State::Succeeded || build.configuration.preparation.is_some() {
                continue;
            }
            successful += 1;
            if retired
                || successful <= RETAINED_SUCCESSFUL_BUILDS
                || referenced.contains(&build.id)
                || unfinished.contains(&build.id)
                || awaits_publication(configured.as_ref(), &build, &published)
                || awaits_action(configured.as_ref(), &build, &succeeded_actions)
            {
                continue;
            }
            tx.execute(
                "INSERT INTO managed_retired_preparations(build_id) VALUES(?1) ON CONFLICT DO NOTHING",
                [&build.id],
            )?;
            retired_now += 1;
        }
        let garbage = unreferenced_artifacts(&tx, tenant, project)?;
        // Persist retirement before deleting bytes, so a crash can only leave
        // extra files behind, never a live receipt whose bytes are gone.
        tx.commit()?;
        for artifact in &garbage {
            spool.remove_cache_artifact(tenant, project, artifact)?;
        }
        Ok(retired_now)
    }
}

/// Builds that any build or project configuration in the tenant takes as an input.
fn referenced_builds(
    tx: &Transaction<'_>,
    tenant: &str,
) -> Result<BTreeSet<String>, Box<dyn Error>> {
    let mut referenced = BTreeSet::new();
    let mut builds = tx.prepare("SELECT record_json FROM managed_builds WHERE tenant_id=?1")?;
    for row in builds.query_map([tenant], |row| row.get::<_, String>(0))? {
        let build: Build = serde_json::from_str(&row?)?;
        referenced.extend(
            build
                .configuration
                .artifact_inputs
                .into_values()
                .map(|input| input.build_id),
        );
    }
    for project in super::projects::all_projects(tx, tenant)? {
        referenced.extend(
            project
                .artifact_inputs
                .into_values()
                .map(|input| input.build_id),
        );
    }
    Ok(referenced)
}

/// Builds with a queued or running action, or a publication that has not succeeded.
fn unfinished_builds(
    tx: &Transaction<'_>,
    tenant: &str,
    project: &str,
) -> Result<BTreeSet<String>, Box<dyn Error>> {
    let mut unfinished = BTreeSet::new();
    let mut actions =
        tx.prepare("SELECT record_json FROM managed_actions WHERE tenant_id=?1 AND project_id=?2")?;
    for row in actions.query_map(params![tenant, project], |row| row.get::<_, String>(0))? {
        let action: super::Action = serde_json::from_str(&row?)?;
        if matches!(action.state, ActionState::Queued | ActionState::Running) {
            unfinished.insert(action.build_id);
        }
    }
    let mut publications = tx.prepare(
        "SELECT json_extract(record_json,'$.build_id') FROM managed_publications
         WHERE tenant_id=?1 AND project_id=?2 AND json_extract(record_json,'$.state')!='succeeded'",
    )?;
    for row in publications.query_map(params![tenant, project], |row| row.get::<_, String>(0))? {
        unfinished.insert(row?);
    }
    Ok(unfinished)
}

/// Builds with at least one successful publication.
fn published_builds(
    tx: &Transaction<'_>,
    tenant: &str,
    project: &str,
) -> Result<BTreeSet<String>, Box<dyn Error>> {
    let mut statement = tx.prepare(
        "SELECT json_extract(record_json,'$.build_id') FROM managed_publications
         WHERE tenant_id=?1 AND project_id=?2 AND json_extract(record_json,'$.state')='succeeded'",
    )?;
    let published = statement
        .query_map(params![tenant, project], |row| row.get::<_, String>(0))?
        .collect::<Result<BTreeSet<_>, _>>()?;
    Ok(published)
}

/// The publication queue still selects an unpublished build of the current
/// project revision, so its bytes must remain until it publishes.
fn awaits_publication(
    project: Option<&Project>,
    build: &Build,
    published: &BTreeSet<String>,
) -> bool {
    let Some(project) = project else { return false };
    matches!(project.mode, Mode::Publish | Mode::Deploy)
        && project.publication.is_none()
        && build.configuration.revision == project.revision
        && !published.contains(&build.id)
}

/// Identities of the project's post-build actions that have succeeded.
fn succeeded_actions(
    tx: &Transaction<'_>,
    tenant: &str,
    project: &str,
) -> Result<BTreeSet<String>, Box<dyn Error>> {
    let mut statement = tx.prepare(
        "SELECT id FROM managed_actions
         WHERE tenant_id=?1 AND project_id=?2 AND json_extract(record_json,'$.state')='succeeded'",
    )?;
    let succeeded = statement
        .query_map(params![tenant, project], |row| row.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    Ok(succeeded)
}

/// The action queue offers every successful build of the current revision a
/// publication (and, when deploying, a deployment) action, oldest first, and
/// creates each action only when the queue is next read. Until that action
/// succeeds the build's bytes are still needed, whether or not it exists yet.
fn awaits_action(project: Option<&Project>, build: &Build, succeeded: &BTreeSet<String>) -> bool {
    let Some(project) = project else { return false };
    let pending = |phase: Phase| {
        phase.bindings(build).is_some() && !succeeded.contains(&Action::identity(&build.id, phase))
    };
    matches!(project.mode, Mode::Publish | Mode::Deploy)
        && build.configuration.revision == project.revision
        && (pending(Phase::Publication)
            || (project.mode == Mode::Deploy && pending(Phase::Deployment)))
}

/// Artifacts of retired builds that no unretired result in the project names.
fn unreferenced_artifacts(
    tx: &Transaction<'_>,
    tenant: &str,
    project: &str,
) -> Result<Vec<super::Artifact>, Box<dyn Error>> {
    let mut statement = tx.prepare(
        "SELECT b.record_json, r.record_json, EXISTS(SELECT 1 FROM managed_retired_preparations p WHERE p.build_id=b.id)
         FROM managed_builds b JOIN managed_build_results r ON r.build_id=b.id
         WHERE b.tenant_id=?1 AND b.project_id=?2",
    )?;
    let mut retained = BTreeSet::new();
    let mut candidates = Vec::new();
    for row in statement.query_map(params![tenant, project], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, bool>(2)?,
        ))
    })? {
        let (build, receipt, retired) = row?;
        let build: Build = serde_json::from_str(&build)?;
        let receipt: Receipt = serde_json::from_str(&receipt)?;
        // Logs stay downloadable evidence for every build.
        retained.extend(receipt.logs.into_iter().map(|log| log.digest.into_hex()));
        if let Outcome::Succeeded { artifacts, .. } = receipt.outcome {
            // Retired preparation caches are deleted only while the project is
            // idle (prune_preparation_artifacts); this path never touches them.
            if retired && build.configuration.preparation.is_none() {
                candidates.extend(artifacts);
            } else {
                retained.extend(
                    artifacts
                        .into_iter()
                        .map(|artifact| artifact.digest.into_hex()),
                );
            }
        }
    }
    let mut seen = BTreeSet::new();
    Ok(candidates
        .into_iter()
        .filter(|artifact| {
            !retained.contains(artifact.digest.hex())
                && seen.insert(artifact.digest.hex().to_owned())
        })
        .collect())
}

/// Stored rows, not queue eligibility or lease expiry, establish quiescence.
pub(super) fn scope_settled(
    tx: &Transaction<'_>,
    tenant: &str,
    project: &str,
) -> Result<bool, Box<dyn Error>> {
    let blocked: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM managed_builds b WHERE b.tenant_id=?1 AND b.project_id=?2
         AND (NOT EXISTS(SELECT 1 FROM managed_build_results r WHERE r.build_id=b.id)
         OR EXISTS(SELECT 1 FROM managed_build_leases l WHERE l.build_id=b.id)))
         OR EXISTS(SELECT 1 FROM managed_action_leases l JOIN managed_actions a ON a.id=l.action_id
         WHERE a.tenant_id=?1 AND a.project_id=?2)",
        params![tenant, project],
        |row| row.get(0),
    )?;
    if blocked {
        return Ok(false);
    }
    let mut builds = tx.prepare(
        "SELECT b.record_json,r.record_json FROM managed_builds b JOIN managed_build_results r ON r.build_id=b.id
         WHERE b.tenant_id=?1 AND b.project_id=?2",
    )?;
    for row in builds.query_map(params![tenant, project], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (build, receipt) = row?;
        let build: Build = serde_json::from_str(&build)?;
        let receipt: Receipt = serde_json::from_str(&receipt)?;
        if !matches!(
            (&build.state, &receipt.outcome),
            (State::Succeeded, Outcome::Succeeded { .. }) | (State::Failed, Outcome::Failed { .. })
        ) {
            return Ok(false);
        }
    }
    let mut actions = tx.prepare(
        "SELECT a.id,a.record_json,t.record_json FROM managed_actions a
         LEFT JOIN managed_action_attempts t ON t.action_id=a.id
         AND t.attempt=json_extract(a.record_json,'$.attempt')
         WHERE a.tenant_id=?1 AND a.project_id=?2",
    )?;
    for row in actions.query_map(params![tenant, project], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })? {
        let (id, json, attempt) = row?;
        let action: Action = serde_json::from_str(&json)?;
        let Some(attempt) = attempt else {
            return Ok(false);
        };
        let attempt: Action = serde_json::from_str(&attempt)?;
        if action.id != id
            || action.attempt == 0
            || !matches!(action.state, ActionState::Succeeded | ActionState::Failed)
            || action != attempt
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Conservatively root all immutable receipt and action history, including retired outputs.
pub(super) fn semantic_roots(
    tx: &Transaction<'_>,
    tenant: &str,
    project: &str,
) -> Result<BTreeSet<String>, Box<dyn Error>> {
    let mut roots = BTreeSet::new();
    let mut receipts = tx.prepare(
        "SELECT r.record_json FROM managed_builds b JOIN managed_build_results r ON r.build_id=b.id
         WHERE b.tenant_id=?1 AND b.project_id=?2",
    )?;
    for row in receipts.query_map(params![tenant, project], |row| row.get::<_, String>(0))? {
        let receipt: Receipt = serde_json::from_str(&row?)?;
        roots.extend(
            receipt
                .logs
                .into_iter()
                .map(|artifact| artifact.digest.into_hex()),
        );
        if let Outcome::Succeeded { artifacts, .. } = receipt.outcome {
            roots.extend(
                artifacts
                    .into_iter()
                    .map(|artifact| artifact.digest.into_hex()),
            );
        }
    }
    let mut builds = tx.prepare("SELECT record_json FROM managed_builds WHERE tenant_id=?1")?;
    for row in builds.query_map([tenant], |row| row.get::<_, String>(0))? {
        let build: Build = serde_json::from_str(&row?)?;
        for input in build.configuration.artifact_inputs.into_values() {
            if input.project_id == project {
                roots.extend(
                    input
                        .artifacts
                        .into_iter()
                        .map(|artifact| artifact.digest.into_hex()),
                );
            }
        }
    }
    for owner in super::projects::all_projects(tx, tenant)? {
        for input in owner.artifact_inputs.into_values() {
            if input.project_id == project {
                roots.extend(
                    input
                        .artifacts
                        .into_iter()
                        .map(|artifact| artifact.digest.into_hex()),
                );
            }
        }
    }
    let mut actions = tx.prepare(
        "SELECT record_json FROM managed_actions WHERE tenant_id=?1 AND project_id=?2
         UNION ALL SELECT t.record_json FROM managed_action_attempts t JOIN managed_actions a ON a.id=t.action_id
         WHERE a.tenant_id=?1 AND a.project_id=?2",
    )?;
    for row in actions.query_map(params![tenant, project], |row| row.get::<_, String>(0))? {
        let action: Action = serde_json::from_str(&row?)?;
        roots.extend(
            action
                .logs
                .into_iter()
                .map(|artifact| artifact.digest.into_hex()),
        );
        roots.extend(
            action
                .artifacts
                .into_iter()
                .map(|artifact| artifact.digest.into_hex()),
        );
    }
    if roots.iter().any(|digest| {
        !matches!(digest.len(), 64 | 96)
            || !digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) {
        return Err("malformed artifact root digest".into());
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::{Artifact, ArtifactStore};
    use sha2::{Digest, Sha256};

    fn project() -> Project {
        serde_json::from_value(serde_json::json!({
            "source": {"provider":"our_git","tenant_id":"tenant","project_id":"project",
                "repository_id":"repo","remote":"/unused","branch":"main"},
            "mode":"build_only","revision":1,"recipe":"ci/dagger.json",
            "platform":"linux/amd64","required_checks":[]
        }))
        .unwrap()
    }

    fn artifact(bytes: &[u8]) -> Artifact {
        Artifact {
            name: "output".into(),
            digest: crate::managed::ContentDigest::Sha256(hex::encode(Sha256::digest(bytes))),
            size: bytes.len() as u64,
        }
    }

    #[test]
    fn writer_transaction_blocks_collection_until_release() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("release.db");
        let writer = Store::open(&database).unwrap();
        writer.configure_project(&project()).unwrap();
        let spool = ArtifactStore::open(root.path().join("artifacts"), 4096).unwrap();
        let bytes = b"guarded orphan";
        let output = artifact(bytes);
        let path = spool
            .retain("tenant", "project", &output, &bytes[..])
            .unwrap();
        let collector = Store::open(&database).unwrap();
        collector
            .conn
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        let tx = Transaction::new_unchecked(&writer.conn, TransactionBehavior::Immediate).unwrap();
        let blocked = collector
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap_err();
        assert!(matches!(blocked.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::DatabaseBusy));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        tx.commit().unwrap();
        assert_eq!(
            collector
                .prune_unreceipted_artifacts("tenant", "project", &spool)
                .unwrap(),
            output.size
        );
        assert!(!path.exists());
    }
}
