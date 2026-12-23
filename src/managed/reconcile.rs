use super::{Build, Configuration, Mode};
use crate::{
    source::{Snapshot, Source},
    store::Store,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
};

/// Authorized project settings; recipe identity is resolved from merged source.
/// A stored record, so unknown fields are tolerated when it is read back; the
/// configure request and the operator file are parsed with `super::strict`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Project {
    pub source: Source,
    #[serde(default)]
    pub mode: Mode,
    pub revision: u64,
    pub recipe: String,
    pub platform: String,
    pub required_checks: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub environment: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variables: BTreeMap<String, String>,
    /// Exact revisions of other enrolled sources required by this build.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_inputs: BTreeMap<String, crate::source::MergedRevision>,
    /// Resolve source bundles from their current canonical branches when queuing a build.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub follow_source_inputs: bool,
    /// Build the branch's newest commit that a registered machine may build, when
    /// the tip itself is not approved for one. The approval does not change.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub follow_approved_source: bool,
    /// Follow the latest completed outputs from the configured component projects.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub follow_artifact_inputs: bool,
    /// Immutable outputs of successful builds in this tenant.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub artifact_inputs: BTreeMap<String, super::ArtifactInput>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, super::SecretBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publication: Option<super::Bindings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<super::Bindings>,
}

/// How many of a branch's newest commits `follow_approved_source` asks about, and
/// for how long it starts another question.
const APPROVED_SOURCE_COMMITS: usize = 20;
const APPROVED_SOURCE_TIME: std::time::Duration = std::time::Duration::from_secs(20);

impl Project {
    /// The newest commit of the branch approved for a registered machine, or
    /// `None` when none of the newest ones is. No answer is an error, not a no.
    /// `tip` was asked about already.
    fn newest_approved(
        &self,
        store: &Store,
        tip: &str,
    ) -> Result<Option<Snapshot>, Box<dyn Error>> {
        let cache = store.cache_dir("sources");
        let deadline = std::time::Instant::now() + APPROVED_SOURCE_TIME;
        for revision in self
            .source
            .recent_revisions(APPROVED_SOURCE_COMMITS, cache.as_deref())?
            .into_iter()
            .filter(|revision| revision.commit_sha != tip)
        {
            if std::time::Instant::now() >= deadline {
                return Err("asking which commit is approved took too long".into());
            }
            if self.source.permits_registered_runner(&revision)? {
                return self
                    .source
                    .checkout_recent(&revision, cache.as_deref())
                    .map(Some);
            }
        }
        Ok(None)
    }

    /// This project's newest build, to see whether one was queued meanwhile.
    fn newest_build(&self, store: &Store) -> Result<Option<String>, Box<dyn Error>> {
        use rusqlite::OptionalExtension;
        Ok(store
            .conn
            .query_row(
                "SELECT id FROM managed_builds WHERE tenant_id=?1 AND project_id=?2 ORDER BY rowid DESC LIMIT 1",
                rusqlite::params![self.source.tenant_id, self.source.project_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// The configured inputs. A name the recipe declares is left out: the
    /// declaration replaces a setting of that name, also one written before
    /// the recipe declared it.
    fn resolved_source_inputs(
        &self,
        store: &Store,
        source: &crate::source::MergedRevision,
        declared: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, crate::source::MergedRevision>, Box<dyn Error>> {
        let mut inputs = self.source_inputs.clone();
        inputs.retain(|name, _| !declared.contains(name));
        if self.follow_source_inputs {
            for input in inputs.values_mut() {
                let selected = if input.repository_id == source.repository_id
                    && input.branch_ref == source.branch_ref
                {
                    source.clone()
                } else {
                    store
                        .managed_project(&input.tenant_id, &input.project_id)?
                        .ok_or("source input project is not enrolled")?
                        .source
                        .observe_retained(store.cache_dir("sources").as_deref())?
                        .revision
                };
                if selected.repository_id != input.repository_id
                    || selected.branch_ref != input.branch_ref
                {
                    return Err("source input project changed its repository or branch".into());
                }
                input.commit_sha = selected.commit_sha;
                input.tree_sha = selected.tree_sha;
            }
        }
        Ok(inputs)
    }

    /// Compare the configured inputs of a frozen build with this project's
    /// settings. The inputs its recipe declared are checked against their own
    /// projects by `Store::accepts_managed_build`.
    fn accepts_source_inputs(
        &self,
        inputs: &BTreeMap<String, crate::source::MergedRevision>,
        declared: &BTreeSet<String>,
    ) -> bool {
        let configured: BTreeMap<_, _> = self
            .source_inputs
            .iter()
            .filter(|(name, _)| !declared.contains(*name))
            .collect();
        let inputs: BTreeMap<_, _> = inputs
            .iter()
            .filter(|(name, _)| !declared.contains(*name))
            .collect();
        if !self.follow_source_inputs {
            return configured == inputs;
        }
        configured.len() == inputs.len()
            && configured.iter().all(|(name, configured)| {
                inputs.get(name).is_some_and(|input| {
                    input.tenant_id == configured.tenant_id
                        && input.project_id == configured.project_id
                        && input.repository_id == configured.repository_id
                        && input.branch_ref == configured.branch_ref
                })
            })
    }

    fn resolved_artifact_inputs(
        &self,
        store: &Store,
    ) -> Result<BTreeMap<String, super::ArtifactInput>, Box<dyn Error>> {
        let mut inputs = self.artifact_inputs.clone();
        if self.follow_artifact_inputs {
            for input in inputs.values_mut() {
                if let Some(build) = store
                    .recent_builds(&self.source.tenant_id, &input.project_id, 100)?
                    .into_iter()
                    .find(|build| build.state == super::State::Succeeded)
                {
                    let receipt = store
                        .build_result(&self.source.tenant_id, &input.project_id, &build.id)?
                        .ok_or("completed component has no retained receipt")?;
                    let super::Outcome::Succeeded { artifacts, .. } = &receipt.outcome else {
                        return Err("completed component has no successful outcome".into());
                    };
                    let selected = input
                        .artifacts
                        .iter()
                        .map(|old| {
                            artifacts
                                .iter()
                                .find(|new| new.name == old.name)
                                .cloned()
                                .ok_or("completed component changed its output names")
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    input.build_id = build.id.clone();
                    input.receipt_sha256 = hex::encode(Sha256::digest(
                        super::artifact_input_receipt(&build, &receipt)?,
                    ));
                    input.artifacts = selected;
                }
            }
        }
        Ok(inputs)
    }

    fn accepts_artifact_inputs(&self, inputs: &BTreeMap<String, super::ArtifactInput>) -> bool {
        if !self.follow_artifact_inputs {
            return self.artifact_inputs == *inputs;
        }
        self.artifact_inputs.len() == inputs.len()
            && self.artifact_inputs.iter().all(|(name, configured)| {
                inputs.get(name).is_some_and(|input| {
                    input.project_id == configured.project_id
                        && input
                            .artifacts
                            .iter()
                            .map(|a| &a.name)
                            .eq(configured.artifacts.iter().map(|a| &a.name))
                })
            })
    }

    /// Check frozen build inputs against the currently authorized settings.
    pub fn accepts_build(&self, build: &Build) -> bool {
        let config = &build.configuration;
        let source = &build.source;
        config.preparation.is_none()
            && self.mode != Mode::Disabled
            && self.mode == config.mode
            && self.revision == config.revision
            && self.source.tenant_id == source.tenant_id
            && self.source.project_id == source.project_id
            && self.source.repository_id == config.repository_id
            && self.source.branch == config.branch
            && self.recipe == config.recipe
            && self.platform == config.platform
            && self.required_checks == config.required_checks
            && self.environment == config.environment
            && self.variables == config.variables
            && self.accepts_source_inputs(&config.source_inputs, &config.declared_source_inputs)
            && self.accepts_artifact_inputs(&config.artifact_inputs)
            && self.secrets == config.secrets
            && self.publication == config.publication
            && self.deployment == config.deployment
    }

    /// Reconcile authoritative source readback. Webhooks are only wake-up hints;
    /// repeating this operation after restart retains the same build identity.
    pub fn reconcile(&self, store: &Store) -> Result<Option<Build>, Box<dyn Error>> {
        store.configure_project(self)?;
        if self.mode == Mode::Disabled {
            store.release_reconciliation(self)?;
            return Ok(None);
        }
        let observation = if self.mode == Mode::Deploy {
            Some(store.begin_deployment_observation(self)?)
        } else {
            None
        };
        let newest_build = self.newest_build(store)?;
        let mut snapshot = self
            .source
            .observe_retained(store.cache_dir("sources").as_deref())?;
        let mut passed_over = None;
        if self.follow_approved_source
            && !self.source.permits_registered_runner(&snapshot.revision)?
        {
            let tip = snapshot.revision.commit_sha.clone();
            let Some(approved) = self.newest_approved(store, &tip)? else {
                let reason = format!(
                    "None of the newest {APPROVED_SOURCE_COMMITS} commits on `{}` is approved for a registered machine. Merge one through the Hamster project that lends the machine.",
                    self.source.branch
                );
                store.hold_reconciliation(self, &tip, &reason)?;
                return Err(Box::new(super::Refused(reason)));
            };
            snapshot = approved;
            passed_over = Some(tip);
        }
        if !self.source.permits_revision(store, &snapshot.revision)? {
            return Ok(None);
        }
        let bytes = snapshot.source_file(&self.recipe)?;
        let recipe: serde_json::Value = serde_json::from_slice(&bytes)?;
        let declared = match super::declared_inputs::declared(&recipe) {
            Ok(declared) => declared,
            Err(_) => {
                // The worker refuses the same recipe. Say so before a build is spent on it.
                let reason = format!(
                    "The recipe `{}` has a `source_inputs` entry that Releases cannot read. Give each input an HTTPS `repository`, and a `lock` or a `file` with a `pointer`.",
                    self.recipe
                );
                store.hold_reconciliation(self, &snapshot.revision.commit_sha, &reason)?;
                return Err(Box::new(super::Refused(reason)));
            }
        };
        let source_paths = match recipe_source_paths(&recipe) {
            Ok(paths) => paths,
            Err(problem) => {
                // The fingerprint refuses the same list. Hold with the reason
                // instead of failing every pass without one.
                let reason = format!(
                    "The recipe `{}` cannot select its build inputs: {problem}.",
                    self.recipe
                );
                store.hold_reconciliation(self, &snapshot.revision.commit_sha, &reason)?;
                return Err(Box::new(super::Refused(reason)));
            }
        };
        let declared_source_inputs: BTreeSet<String> = declared.keys().cloned().collect();
        let mut source_inputs =
            self.resolved_source_inputs(store, &snapshot.revision, &declared_source_inputs)?;
        for revision in source_inputs.values() {
            let dependency = store
                .managed_project(&revision.tenant_id, &revision.project_id)?
                .ok_or("source input project is not enrolled")?;
            if !dependency.source.permits_revision(store, revision)? {
                return Ok(None);
            }
            store.record_source(revision)?;
        }
        match self.declared_source_inputs(store, &snapshot, &declared) {
            Ok(resolved) => {
                store.release_reconciliation(self)?;
                source_inputs.extend(resolved);
            }
            Err(error) => {
                if let Some(refused) = error.downcast_ref::<super::Refused>() {
                    store.hold_reconciliation(self, &snapshot.revision.commit_sha, &refused.0)?;
                }
                return Err(error);
            }
        }
        let configuration = Configuration {
            preparation: None,
            mode: self.mode.clone(),
            revision: self.revision,
            repository_id: self.source.repository_id.clone(),
            branch: self.source.branch.clone(),
            recipe: self.recipe.clone(),
            recipe_sha256: hex::encode(Sha256::digest(&bytes)),
            platform: self.platform.clone(),
            required_checks: self.required_checks.clone(),
            environment: self.environment.clone(),
            variables: self.variables.clone(),
            source_inputs,
            declared_source_inputs,
            artifact_inputs: self.resolved_artifact_inputs(store)?,
            secrets: self.secrets.clone(),
            publication: self.publication.clone(),
            deployment: self.deployment.clone(),
        };
        configuration.validate(&snapshot.revision)?;
        let id = store.record_source(&snapshot.revision)?;
        let fingerprint = if source_paths.is_empty() {
            None
        } else {
            let input = self.source.input_fingerprint(&snapshot, &source_paths)?;
            Some(hex::encode(Sha256::digest(serde_json::to_vec(&(
                self,
                &configuration.recipe_sha256,
                &configuration.artifact_inputs,
                &configuration.source_inputs,
                input,
            ))?)))
        };
        let transaction = rusqlite::Transaction::new_unchecked(
            &store.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        if let Some(observation) = &observation
            && !store.deployment_observation_current(self, observation)?
        {
            return Ok(None);
        }
        // Asking for an approval takes time, also about an approved tip. A build that
        // another pass queued meanwhile is of a newer commit, and one queued after it
        // would replace it for good.
        if self.follow_approved_source && self.newest_build(store)? != newest_build {
            return Ok(None);
        }
        if let Some(fingerprint) = &fingerprint {
            use rusqlite::OptionalExtension;
            // Reuse only the project's newest build. Inputs reverted to an earlier
            // state need a new build, or followers keep the build between them.
            let retained: Option<String> = transaction.query_row(
                "SELECT b.record_json FROM managed_build_inputs i JOIN managed_builds b ON b.id=i.build_id
                 WHERE i.tenant_id=?1 AND i.project_id=?2 AND i.fingerprint=?3
                 AND json_extract(b.record_json,'$.state')!='failed'
                 AND b.rowid=(SELECT MAX(n.rowid) FROM managed_builds n
                              WHERE n.tenant_id=?1 AND n.project_id=?2
                              AND json_extract(n.record_json,'$.state')!='failed')",
                rusqlite::params![self.source.tenant_id, self.source.project_id, fingerprint],
                |row| row.get(0),
            ).optional()?;
            if let Some(retained) = retained {
                let build: Build = serde_json::from_str(&retained)?;
                if let Some(observation) = &observation {
                    store.select_deployment_build(self, observation, &build.id)?;
                }
                transaction.commit()?;
                return Ok(Some(build));
            }
        }
        let build = store.enqueue_build(
            &self.source.tenant_id,
            &self.source.project_id,
            &id,
            configuration,
        )?;
        if let Some(fingerprint) = fingerprint {
            transaction.execute(
                "INSERT INTO managed_build_inputs(tenant_id,project_id,fingerprint,build_id) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(tenant_id,project_id,fingerprint) DO UPDATE SET build_id=excluded.build_id",
                rusqlite::params![self.source.tenant_id,self.source.project_id,fingerprint,build.id],
            )?;
        }
        if let Some(observation) = &observation {
            store.select_deployment_build(self, observation, &build.id)?;
        }
        let queued = self.newest_build(store)? != newest_build;
        transaction.commit()?;
        if let Some(tip) = passed_over.filter(|_| queued) {
            eprintln!(
                "managed build {} of {}/{} uses commit {}: it is the newest one on `{}` that is approved for a registered machine, and the tip {tip} is not",
                build.id,
                self.source.tenant_id,
                self.source.project_id,
                snapshot.revision.commit_sha,
                self.source.branch
            );
        }
        Ok(Some(build))
    }
}

/// The recipe's `source_paths`, checked as the fingerprint checks them. An
/// absent or empty list means the build follows every commit.
fn recipe_source_paths(recipe: &serde_json::Value) -> Result<Vec<String>, String> {
    let Some(paths) = recipe.get("source_paths") else {
        return Ok(Vec::new());
    };
    let paths: Vec<String> = serde_json::from_value(paths.clone())
        .map_err(|_| "`source_paths` must be a list of strings".to_owned())?;
    if !paths.is_empty() {
        crate::source::check_source_paths(&paths)?;
    }
    Ok(paths)
}

impl Store {
    fn begin_deployment_observation(&self, project: &Project) -> Result<String, Box<dyn Error>> {
        let observation = uuid::Uuid::new_v4().to_string();
        let source = &project.source;
        // Fence before network I/O. A slower observation cannot replace the
        // selection made by a later reconciliation or configuration revision.
        let changed = self.conn.execute(
            "INSERT INTO managed_deployment_targets(tenant_id,project_id,revision,observation,build_id)
             SELECT tenant_id,project_id,revision,?4,NULL FROM managed_projects
             WHERE tenant_id=?1 AND project_id=?2 AND revision=?3
             ON CONFLICT(tenant_id,project_id) DO UPDATE SET
             build_id=CASE WHEN managed_deployment_targets.revision=excluded.revision
                           THEN managed_deployment_targets.build_id END,
             revision=excluded.revision,observation=excluded.observation",
            rusqlite::params![source.tenant_id, source.project_id, project.revision, observation],
        )?;
        if changed != 1 {
            return Err("project configuration changed before source observation".into());
        }
        Ok(observation)
    }

    fn deployment_observation_current(
        &self,
        project: &Project,
        observation: &str,
    ) -> Result<bool, Box<dyn Error>> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM managed_deployment_targets t
             JOIN managed_projects p USING(tenant_id,project_id)
             WHERE t.tenant_id=?1 AND t.project_id=?2 AND t.revision=?3
             AND p.revision=t.revision AND t.observation=?4)",
            rusqlite::params![
                project.source.tenant_id,
                project.source.project_id,
                project.revision,
                observation
            ],
            |row| row.get(0),
        )?)
    }

    fn select_deployment_build(
        &self,
        project: &Project,
        observation: &str,
        build: &str,
    ) -> Result<(), Box<dyn Error>> {
        self.conn.execute(
            "UPDATE managed_deployment_targets SET build_id=?5
             WHERE tenant_id=?1 AND project_id=?2 AND revision=?3 AND observation=?4",
            rusqlite::params![
                project.source.tenant_id,
                project.source.project_id,
                project.revision,
                observation,
                build
            ],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_observation_and_configuration_fence_stale_selection() {
        let store = Store::open(":memory:").unwrap();
        let mut project: Project = serde_json::from_value(serde_json::json!({
            "source": {"provider":"our_git","tenant_id":"tenant","project_id":"project",
                "repository_id":"repo","remote":"/unused","branch":"main"},
            "mode":"deploy","revision":1,"recipe":"recipe.json","platform":"linux/amd64",
            "required_checks":[],"publication":{},"deployment":{}
        }))
        .unwrap();
        store.configure_project(&project).unwrap();
        let first = store.begin_deployment_observation(&project).unwrap();
        let second = store.begin_deployment_observation(&project).unwrap();
        assert!(
            !store
                .deployment_observation_current(&project, &first)
                .unwrap()
        );
        assert!(
            store
                .deployment_observation_current(&project, &second)
                .unwrap()
        );
        project.revision = 2;
        store.configure_project(&project).unwrap();
        assert!(
            !store
                .deployment_observation_current(&project, &second)
                .unwrap()
        );
        let previous = Project {
            revision: 1,
            ..project.clone()
        };
        assert!(store.begin_deployment_observation(&previous).is_err());
        let current = store.begin_deployment_observation(&project).unwrap();
        assert!(
            store
                .deployment_observation_current(&project, &current)
                .unwrap()
        );
    }
}
