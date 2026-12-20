//! Dependency jobs share execution receipts without configuring application releases.
use super::{Build, Configuration, Mode, Receipt, State, artifact_input_receipt};
use crate::{
    source::{MergedRevision, Source},
    store::Store,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    error::Error,
    path::{Component, Path},
};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Preparation {
    pub workspace: String,
    pub ecosystem: String,
    pub fingerprint: String,
    pub base_image: String,
    pub implementation_sha256: String,
    pub selection: serde_json::Value,
    pub runtime: serde_json::Value,
    #[serde(default)]
    pub git_dependencies: Vec<GitDependency>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct GitDependency {
    pub input: String,
    pub remote: String,
    pub commit: String,
}

/// Largest serialized [`Preparation`] that Releases takes.
///
/// Almost all of a preparation is `selection.inputs`: one path and one SHA-256
/// for each dependency input file, about 134 bytes each. A Rust workspace of
/// 500 such files is 67 KiB, so this allows about 1,900. The bound that follows
/// from it is the worker's Dagger session request (1 MiB), which carries the
/// preparation as one string argument. The page of pending builds is bounded
/// in bytes on its own, see [`Store::pending_builds`].
pub const MAX_PREPARATION_BYTES: usize = 256 * 1024;

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Preparation {
    pub(super) fn validate(&self) -> Result<(), Box<dyn Error>> {
        if self.workspace.is_empty()
            || self.workspace.len() > 1024
            || self.workspace.chars().any(char::is_control)
            || !Path::new(&self.workspace)
                .components()
                .all(|p| matches!(p, Component::Normal(_) | Component::CurDir))
            || !matches!(self.ecosystem.as_str(), "python" | "node" | "rust" | "go")
            || !digest(&self.fingerprint)
            || !digest(&self.implementation_sha256)
            || self.base_image.len() > 1024
            || !(self
                .base_image
                .rsplit_once("@sha256:")
                .is_some_and(|(name, hash)| !name.is_empty() && digest(hash))
                || self.base_image.strip_prefix("sha256:").is_some_and(digest)
                    && self
                        .runtime
                        .get("base_archive_sha256")
                        .and_then(|v| v.as_str())
                        .is_some_and(digest))
            || self.selection.get("workspace").and_then(|v| v.as_str())
                != Some(self.workspace.as_str())
            || self.selection.get("ecosystem").and_then(|v| v.as_str())
                != Some(self.ecosystem.as_str())
            || self.selection.get("fingerprint").and_then(|v| v.as_str())
                != Some(self.fingerprint.as_str())
            || self.runtime.get("base_image").and_then(|v| v.as_str())
                != Some(self.base_image.as_str())
            || !self.selection.is_object()
            || !self.runtime.is_object()
        {
            return Err("invalid dependency preparation inputs".into());
        }
        if serde_json::to_vec(self)?.len() > MAX_PREPARATION_BYTES {
            return Err("dependency preparation inputs exceed 256 KiB".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreparationSource {
    pub source: Source,
    pub revision: MergedRevision,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreparationRequest {
    pub source: Source,
    pub revision: MergedRevision,
    pub preparation: Preparation,
    pub platform: String,
    #[serde(default)]
    pub source_inputs: BTreeMap<String, PreparationSource>,
    #[serde(default)]
    pub retry: bool,
}

impl PreparationRequest {
    fn slot(&self) -> Result<String, Box<dyn Error>> {
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(
            &self.source.repository_id,
            &self.preparation.workspace,
            &self.preparation.ecosystem,
            &self.platform,
        ))?)))
    }

    fn configuration(&self, revision: u64) -> Configuration {
        Configuration {
            preparation: Some(self.preparation.clone()),
            mode: Mode::BuildOnly,
            revision,
            repository_id: self.source.repository_id.clone(),
            branch: self.source.branch.clone(),
            recipe: "dependency-preparation".into(),
            recipe_sha256: self.preparation.implementation_sha256.clone(),
            platform: self.platform.clone(),
            required_checks: vec!["dependencies".into()],
            environment: String::new(),
            variables: BTreeMap::new(),
            source_inputs: self
                .source_inputs
                .iter()
                .map(|(n, s)| (n.clone(), s.revision.clone()))
                .collect(),
            declared_source_inputs: Default::default(),
            artifact_inputs: BTreeMap::new(),
            secrets: BTreeMap::new(),
            publication: None,
            deployment: None,
        }
    }

    /// Everything that can be decided from the request alone, without reading a
    /// source or the store. A request that fails here can never be taken as
    /// sent, so callers report it as the caller's error, not as a source fault.
    pub fn validate(&self) -> Result<(), Box<dyn Error>> {
        self.source.validate()?;
        if self.source.tenant_id != self.revision.tenant_id
            || self.source.project_id != self.revision.project_id
        {
            return Err("preparation source identity mismatch".into());
        }
        // The build this request would queue. This checks the preparation itself,
        // the platform, the repository and branch binding and the source input
        // names here, and not first inside the store.
        self.configuration(1).validate(&self.revision)?;
        for git in &self.preparation.git_dependencies {
            let input = self
                .source_inputs
                .get(&git.input)
                .ok_or("Git dependency has no authorized source input")?;
            if git.remote != input.source.remote || git.commit != input.revision.commit_sha {
                return Err("Git dependency differs from its authorized source input".into());
            }
        }
        for dependency in self.source_inputs.values() {
            dependency.source.validate()?;
            if dependency.source.tenant_id != self.source.tenant_id
                || dependency.source.project_id != self.source.project_id
            {
                return Err("preparation dependency belongs to another project".into());
            }
            if dependency.revision.project_id != dependency.source.project_id
                || dependency.revision.repository_id != dependency.source.repository_id
                || dependency.revision.branch_ref
                    != format!("refs/heads/{}", dependency.source.branch)
            {
                return Err("preparation dependency identity mismatch".into());
            }
        }
        Ok(())
    }

    /// Verify authorized source bytes before accepting the initial branch revision.
    /// This deliberately creates no application-release merge approval.
    /// An error from a valid request is a source read that did not succeed now:
    /// the remote or its credential was not reachable, or the branch has moved.
    pub fn verify_source(&self) -> Result<(), Box<dyn Error>> {
        self.verify_retained(None)
    }

    /// Verify each preparation input using this store's authenticated source cache.
    pub fn verify_retained(&self, store: Option<&Store>) -> Result<(), Box<dyn Error>> {
        self.validate()?;
        let cache = store.and_then(|s| s.cache_dir("sources"));
        if self.source.observe_retained(cache.as_deref())?.revision != self.revision {
            return Err("preparation source is no longer the selected branch tip".into());
        }
        for dependency in self.source_inputs.values() {
            match store {
                Some(s) => s.checkout_source(&dependency.source, &dependency.revision, false)?,
                None => dependency.source.checkout(&dependency.revision)?,
            };
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct PreparationStatus {
    pub build: Build,
    pub result: Option<Receipt>,
    pub receipt_sha256: Option<String>,
}

impl Store {
    /// Repeated compatible requests reuse their original source and output identity.
    /// The caller must first verify the source through the authorized reader.
    pub fn enqueue_preparation(
        &self,
        request: &PreparationRequest,
    ) -> Result<Build, Box<dyn Error>> {
        request.validate()?;
        let tenant = &request.source.tenant_id;
        let project = &request.source.project_id;
        let slot = request.slot()?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let prior: Option<(String,String)> = tx.query_row(
            "SELECT build_id,request_json FROM managed_preparations WHERE tenant_id=?1 AND project_id=?2 AND slot=?3",
            params![tenant,project,slot], |row| Ok((row.get(0)?,row.get(1)?)),
        ).optional()?;
        let mut revision = 1;
        if let Some((id, json)) = prior {
            let old: PreparationRequest = serde_json::from_str(&json)?;
            let build = self
                .find_build(tenant, project, &id)?
                .ok_or("preparation build missing")?;
            if old.preparation == request.preparation
                && old.platform == request.platform
                && old.source.remote == request.source.remote
                && old.source.branch == request.source.branch
                && !(request.retry && build.state == State::Failed)
            {
                return Ok(build);
            }
            revision = build
                .configuration
                .revision
                .checked_add(1)
                .ok_or("preparation revision overflow")?;
        }
        let source_id = self.record_source(&request.revision)?;
        let configuration = request.configuration(revision);
        let build = self.enqueue_build(tenant, project, &source_id, configuration)?;
        let json = serde_json::to_string(request)?;
        tx.execute(
            "INSERT INTO managed_preparation_sources(build_id,request_json) VALUES(?1,?2)
            ON CONFLICT(build_id) DO NOTHING",
            params![build.id, json],
        )?;
        tx.execute("INSERT INTO managed_preparations(tenant_id,project_id,slot,build_id,request_json) VALUES(?1,?2,?3,?4,?5)
            ON CONFLICT(tenant_id,project_id,slot) DO UPDATE SET build_id=excluded.build_id,request_json=excluded.request_json",
            params![tenant,project,slot,build.id,json])?;
        // The build this slot named before can no longer be claimed.
        self.discard_unnamed_preparations_in(
            Some((tenant, project)),
            chrono::Utc::now().timestamp(),
        )?;
        tx.commit()?;
        Ok(build)
    }

    pub fn preparation_request(
        &self,
        build: &Build,
    ) -> Result<Option<PreparationRequest>, Box<dyn Error>> {
        if build.configuration.preparation.is_none() {
            return Ok(None);
        }
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT request_json FROM managed_preparation_sources WHERE build_id=?1",
                [&build.id],
                |row| row.get(0),
            )
            .optional()?;
        json.map(|json| serde_json::from_str(&json).map_err(Into::into))
            .transpose()
    }

    pub fn accepts_managed_build(&self, build: &Build) -> Result<bool, Box<dyn Error>> {
        if build.configuration.preparation.is_some() {
            return Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM managed_preparations WHERE tenant_id=?1 AND project_id=?2 AND build_id=?3)",
                params![build.source.tenant_id,build.source.project_id,build.id],|row|row.get(0))?);
        }
        if !self
            .managed_project(&build.source.tenant_id, &build.source.project_id)?
            .is_some_and(|project| project.accepts_build(build))
        {
            return Ok(false);
        }
        // An input the recipe declared has no project setting to compare with:
        // the project that supplies it must still be enrolled and enabled.
        let configuration = &build.configuration;
        for name in &configuration.declared_source_inputs {
            if !configuration
                .source_inputs
                .get(name)
                .map(|revision| self.supplies(revision))
                .transpose()?
                .unwrap_or(false)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn current_preparations(
        &self,
        tenant: &str,
        project: &str,
    ) -> Result<Vec<PreparationStatus>, Box<dyn Error>> {
        let mut statement = self.conn.prepare("SELECT build_id FROM managed_preparations WHERE tenant_id=?1 AND project_id=?2 ORDER BY slot LIMIT 1000")?;
        let ids = statement.query_map(params![tenant, project], |row| row.get::<_, String>(0))?;
        let mut output = Vec::new();
        for id in ids {
            let id = id?;
            let build = self
                .find_build(tenant, project, &id)?
                .ok_or("preparation build missing")?;
            let result = self.build_result(tenant, project, &id)?;
            let receipt_sha256 = result
                .as_ref()
                .map(|result| {
                    artifact_input_receipt(&build, result)
                        .map(|bytes| hex::encode(Sha256::digest(bytes)))
                })
                .transpose()?;
            output.push(PreparationStatus {
                build,
                result,
                receipt_sha256,
            });
        }
        Ok(output)
    }
}

/// Only regular files/directories within an immutable installed module are accepted.
pub(super) fn extract_module(
    path: &Path,
    expected: &str,
) -> Result<tempfile::TempDir, Box<dyn Error>> {
    use std::io::{Read, Seek};
    let mut file = std::fs::File::open(path)?;
    if file.metadata()?.len() > 64 * 1024 * 1024 {
        return Err("preparation module exceeds 64 MiB".into());
    }
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    if hex::encode(hash.finalize()) != expected {
        return Err("preparation module digest differs from installed job identity".into());
    }
    file.rewind()?;
    let root = tempfile::tempdir()?;
    let mut total = 0_u64;
    for entry in tar::Archive::new(file).entries()? {
        let mut entry = entry?;
        let relative = entry.path()?.into_owned();
        let kind = entry.header().entry_type();
        if !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
            || (!kind.is_file() && !kind.is_dir())
        {
            return Err("unsafe preparation module member".into());
        }
        total = total
            .checked_add(entry.size())
            .ok_or("module size overflow")?;
        if total > 64 * 1024 * 1024 {
            return Err("expanded module exceeds 64 MiB".into());
        }
        if !entry.unpack_in(root.path())? {
            return Err("module member escapes installation".into());
        }
    }
    if !root.path().join("dagger.json").is_file() {
        return Err("preparation module lacks dagger.json".into());
    }
    Ok(root)
}

impl Store {
    /// Unlink only current dependency bindings; retain immutable build evidence.
    /// A build that has no result is not evidence: it leaves with its binding.
    pub fn remove_preparations(
        &self,
        tenant: &str,
        project: &str,
        repository: Option<&str>,
    ) -> Result<(), Box<dyn Error>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM managed_preparations WHERE tenant_id=?1 AND project_id=?2
            AND (?3 IS NULL OR json_extract(request_json,'$.source.repository_id')=?3)",
            params![tenant, project, repository],
        )?;
        self.discard_unnamed_preparations_in(
            Some((tenant, project)),
            chrono::Utc::now().timestamp(),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Retire one workspace/platform without invalidating its sibling outputs.
    pub fn remove_preparation_slot(
        &self,
        tenant: &str,
        project: &str,
        repository: &str,
        workspace: &str,
        ecosystem: &str,
        platform: &str,
    ) -> Result<(), Box<dyn Error>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM managed_preparations WHERE tenant_id=?1 AND project_id=?2
            AND json_extract(request_json,'$.source.repository_id')=?3
            AND json_extract(request_json,'$.preparation.workspace')=?4
            AND json_extract(request_json,'$.preparation.ecosystem')=?5
            AND json_extract(request_json,'$.platform')=?6",
            params![tenant, project, repository, workspace, ecosystem, platform],
        )?;
        self.discard_unnamed_preparations_in(
            Some((tenant, project)),
            chrono::Utc::now().timestamp(),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Remove, in every project, the preparation builds that can never get a
    /// receipt. Replacing or retiring a slot already does this for its project;
    /// this also reaches rows stored before that, and projects with no slot left.
    /// Returns the number of builds removed.
    pub fn discard_unnamed_preparations(&self, now: i64) -> Result<usize, Box<dyn Error>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let removed = self.discard_unnamed_preparations_in(None, now)?;
        tx.commit()?;
        Ok(removed)
    }

    /// A preparation build can never get a receipt when it has none, no slot
    /// names it (so no worker can claim it) and no worker holds a live lease on
    /// it (so none can complete it). Such a build is not evidence, and until it
    /// is removed every poll for pending work reads it. A build with a result is
    /// always kept. The caller holds the write transaction.
    fn discard_unnamed_preparations_in(
        &self,
        scope: Option<(&str, &str)>,
        now: i64,
    ) -> Result<usize, Box<dyn Error>> {
        // The scoped form names the project first, so that SQLite finds its builds
        // through the index on (tenant_id, project_id) and reads no other project.
        let sql = format!(
            "SELECT b.id FROM managed_builds b WHERE {}
             NOT EXISTS(SELECT 1 FROM managed_build_results r WHERE r.build_id=b.id)
             AND NOT EXISTS(SELECT 1 FROM managed_preparations p WHERE p.tenant_id=b.tenant_id
                AND p.project_id=b.project_id AND p.build_id=b.id)
             AND NOT EXISTS(SELECT 1 FROM managed_build_leases l WHERE l.build_id=b.id AND l.expires_at>?1)
             AND json_type(b.record_json,'$.configuration.preparation')='object'",
            if scope.is_some() {
                "b.tenant_id=?2 AND b.project_id=?3 AND"
            } else {
                ""
            }
        );
        let mut statement = self.conn.prepare(&sql)?;
        let ids = match scope {
            Some((tenant, project)) => statement
                .query_map(params![now, tenant, project], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?,
            None => statement
                .query_map([now], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?,
        };
        drop(statement);
        for id in &ids {
            self.conn.execute(
                "DELETE FROM managed_execution_assignments WHERE kind='build' AND job_id=?1",
                [id],
            )?;
            // An expired lease goes first: it refers to the build.
            self.conn
                .execute("DELETE FROM managed_build_leases WHERE build_id=?1", [id])?;
            self.conn.execute(
                "DELETE FROM managed_preparation_sources WHERE build_id=?1",
                [id],
            )?;
            self.conn
                .execute("DELETE FROM managed_check_results WHERE build_id=?1", [id])?;
            self.conn
                .execute("DELETE FROM managed_check_runs WHERE build_id=?1", [id])?;
            self.conn
                .execute("DELETE FROM managed_builds WHERE id=?1", [id])?;
        }
        Ok(ids.len())
    }

    pub fn has_preparation_scope(
        &self,
        tenant: &str,
        project: &str,
    ) -> Result<bool, Box<dyn Error>> {
        Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM managed_builds WHERE tenant_id=?1 AND project_id=?2 AND json_type(record_json,'$.configuration.preparation')='object')",
            params![tenant, project], |row| row.get(0))?)
    }

    pub fn preparation_artifacts_retired(&self, build_id: &str) -> Result<bool, Box<dyn Error>> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM managed_retired_preparations WHERE build_id=?1)",
            [build_id],
            |row| row.get(0),
        )?)
    }

    /// Reclaim optional superseded caches only while this project's workers are idle.
    /// Receipts remain immutable. Open downloads retain their file descriptors.
    pub fn prune_preparation_artifacts(
        &self,
        tenant: &str,
        project: &str,
        spool: &super::ArtifactStore,
        now: i64,
    ) -> Result<(), Box<dyn Error>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let active:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM managed_build_leases l JOIN managed_builds b ON b.id=l.build_id
            WHERE b.tenant_id=?1 AND b.project_id=?2 AND l.expires_at>?3
            AND NOT EXISTS(SELECT 1 FROM managed_build_results r WHERE r.build_id=b.id))",params![tenant,project,now],|row|row.get(0))?;
        if active || !self.pending_builds(tenant, project, 1)?.is_empty() {
            return Ok(());
        }
        let mut statement=tx.prepare("SELECT b.record_json,r.record_json FROM managed_builds b JOIN managed_build_results r ON r.build_id=b.id
            WHERE b.tenant_id=?1 AND b.project_id=?2")?;
        let records = statement
            .query_map(params![tenant, project], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .map(|row| {
                let (build, receipt) = row?;
                Ok((
                    serde_json::from_str::<Build>(&build)?,
                    serde_json::from_str::<Receipt>(&receipt)?,
                ))
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        let mut all_builds =
            tx.prepare("SELECT record_json FROM managed_builds WHERE tenant_id=?1")?;
        let references = all_builds
            .query_map(params![tenant], |row| row.get::<_, String>(0))?
            .map(|row| Ok(serde_json::from_str::<Build>(&row?)?))
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        let configured = super::projects::all_projects(&tx, tenant)?;
        for (build, _) in &records {
            if build.configuration.preparation.is_none() || self.accepts_managed_build(build)? {
                continue;
            }
            let referenced = references.iter().any(|owner| {
                owner
                    .configuration
                    .artifact_inputs
                    .values()
                    .any(|input| input.build_id == build.id)
            }) || configured.iter().any(|owner| {
                owner
                    .artifact_inputs
                    .values()
                    .any(|input| input.build_id == build.id)
            });
            if referenced {
                continue;
            }
            tx.execute("INSERT INTO managed_retired_preparations(build_id) VALUES(?1) ON CONFLICT DO NOTHING",[&build.id])?;
        }
        drop(statement);
        drop(all_builds);
        // Persist retirement before touching files, so a crash cannot resurrect an
        // immutable receipt whose optional cache has already been deleted.
        tx.commit()?;
        self.delete_retired_preparation_files(tenant, project, spool, now)
    }

    fn delete_retired_preparation_files(
        &self,
        tenant: &str,
        project: &str,
        spool: &super::ArtifactStore,
        now: i64,
    ) -> Result<(), Box<dyn Error>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let active:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM managed_build_leases l JOIN managed_builds b ON b.id=l.build_id
            WHERE b.tenant_id=?1 AND b.project_id=?2 AND l.expires_at>?3
            AND NOT EXISTS(SELECT 1 FROM managed_build_results r WHERE r.build_id=b.id))",params![tenant,project,now],|row|row.get(0))?;
        if active || !self.pending_builds(tenant, project, 1)?.is_empty() {
            return Ok(());
        }
        let mut statement=tx.prepare("SELECT r.record_json, EXISTS(SELECT 1 FROM managed_retired_preparations p WHERE p.build_id=b.id)
            FROM managed_builds b JOIN managed_build_results r ON r.build_id=b.id WHERE b.tenant_id=?1 AND b.project_id=?2")?;
        let records = statement
            .query_map(params![tenant, project], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?))
            })?
            .map(|row| {
                let (json, retired) = row?;
                Ok((serde_json::from_str::<Receipt>(&json)?, retired))
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        let mut retained = std::collections::BTreeSet::new();
        let mut garbage = Vec::new();
        for (receipt, retired) in records {
            for log in receipt.logs {
                retained.insert(log.digest.into_hex());
            }
            if let super::Outcome::Succeeded { artifacts, .. } = receipt.outcome {
                if retired {
                    garbage.extend(artifacts);
                } else {
                    for artifact in artifacts {
                        retained.insert(artifact.digest.into_hex());
                    }
                }
            }
        }
        for artifact in garbage {
            if !retained.contains(artifact.digest.hex()) {
                spool.remove_cache_artifact(tenant, project, &artifact)?;
            }
        }
        drop(statement);
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "preparation_tests.rs"]
mod tests;
