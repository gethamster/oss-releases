//! Durable, fenced post-build steps consume retained artifacts, never rebuild them.
use super::{Artifact, Build, Mode, State};
use crate::store::Store;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::error::Error;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Publication,
    Deployment,
}
impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Self::Publication => "publication",
            Self::Deployment => "deployment",
        }
    }
    pub fn bindings(self, build: &Build) -> Option<&super::Bindings> {
        match self {
            Self::Publication => build.configuration.publication.as_ref(),
            Self::Deployment => build.configuration.deployment.as_ref(),
        }
    }
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActionState {
    Queued,
    Running,
    Succeeded,
    Failed,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub id: String,
    pub build_id: String,
    pub phase: Phase,
    pub artifacts: Vec<Artifact>,
    pub attempt: u32,
    pub state: ActionState,
    pub logs: Vec<Artifact>,
    pub failure_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<crate::telemetry::managed::Diagnostic>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub timings: crate::telemetry::managed::Timings,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ActionClaim {
    pub action: Action,
    pub build: Build,
    pub token: String,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<super::ExecutionAssignment>,
}
impl Action {
    pub fn identity(build: &str, phase: Phase) -> String {
        hex::encode(Sha256::digest(format!(
            "managed-action-v1\0{build}\0{}",
            phase.name()
        )))
    }
}
impl Store {
    pub fn find_action(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
    ) -> Result<Option<Action>, Box<dyn Error>> {
        let json: Option<String> = self.conn.query_row("SELECT record_json FROM managed_actions WHERE id=?1 AND tenant_id=?2 AND project_id=?3",params![id,tenant,project],|row|row.get(0)).optional()?;
        json.map(|value| serde_json::from_str(&value).map_err(Into::into))
            .transpose()
    }
    pub fn build_actions(
        &self,
        tenant: &str,
        project: &str,
        build: &str,
    ) -> Result<Vec<Action>, Box<dyn Error>> {
        let mut query=self.conn.prepare("SELECT record_json FROM managed_actions WHERE tenant_id=?1 AND project_id=?2 AND json_extract(record_json,'$.build_id')=?3 ORDER BY rowid")?;
        query
            .query_map(params![tenant, project, build], |row| {
                row.get::<_, String>(0)
            })?
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect()
    }
    /// Logs of every recorded attempt of the build's actions, newest first.
    pub fn build_action_logs(
        &self,
        tenant: &str,
        project: &str,
        build: &str,
    ) -> Result<Vec<Artifact>, Box<dyn Error>> {
        let mut query = self.conn.prepare(
            "SELECT record_json FROM managed_actions WHERE tenant_id=?1 AND project_id=?2 AND json_extract(record_json,'$.build_id')=?3
             UNION ALL SELECT t.record_json FROM managed_action_attempts t JOIN managed_actions a ON a.id=t.action_id
             WHERE a.tenant_id=?1 AND a.project_id=?2 AND json_extract(a.record_json,'$.build_id')=?3",
        )?;
        let mut logs = Vec::new();
        for row in query.query_map(params![tenant, project, build], |row| {
            row.get::<_, String>(0)
        })? {
            let action: Action = serde_json::from_str(&row?)?;
            logs.extend(action.logs);
        }
        Ok(logs)
    }
    fn action_eligible(
        &self,
        tenant: &str,
        project: &str,
        action: &Action,
    ) -> Result<Option<Build>, Box<dyn Error>> {
        let Some(build) = self.find_build(tenant, project, &action.build_id)? else {
            return Ok(None);
        };
        let Some(config) = self.managed_project(tenant, project)? else {
            return Ok(None);
        };
        // A retired build's bytes are gone, so its action could never finish;
        // a newer build of the same revision supersedes it.
        if build.state != State::Succeeded
            || !config.accepts_build(&build)
            || action.phase.bindings(&build).is_none()
            || self.preparation_artifacts_retired(&build.id)?
        {
            return Ok(None);
        }
        let ready = match action.phase {
            Phase::Publication => matches!(config.mode, Mode::Publish | Mode::Deploy),
            Phase::Deployment => {
                config.mode == Mode::Deploy
                    && if config.publication.is_some() {
                        self.find_action(
                            tenant,
                            project,
                            &Action::identity(&build.id, Phase::Publication),
                        )?
                        .is_some_and(|a| a.state == ActionState::Succeeded)
                    } else {
                        self.build_publications(tenant, project, &build.id)?
                            .iter()
                            .any(|p| p.state == super::PublicationState::Succeeded)
                    }
            }
        };
        Ok(ready.then_some(build))
    }
    fn deployment_selected(&self, build: &Build) -> Result<bool, Box<dyn Error>> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM managed_deployment_targets
             WHERE tenant_id=?1 AND project_id=?2 AND revision=?3 AND build_id=?4)",
            params![
                build.source.tenant_id,
                build.source.project_id,
                build.configuration.revision,
                build.id
            ],
            |row| row.get(0),
        )?)
    }
    /// Queued or running post-build steps for the project's current revision,
    /// creating any that became eligible. Controllers poll this continuously, so
    /// a poll that finds every eligible action already stored reads under a
    /// deferred transaction and never takes the write lock. Only a poll that
    /// must insert reruns the scan under an immediate transaction, where the
    /// fresh read and `ON CONFLICT DO NOTHING` keep each action created once.
    pub fn pending_actions(
        &self,
        tenant: &str,
        project: &str,
        limit: u32,
    ) -> Result<Vec<Action>, Box<dyn Error>> {
        if !(1..=100).contains(&limit) {
            return Err("invalid action page limit".into());
        }
        if !self.conn.is_autocommit() {
            return Ok(self
                .scan_actions(tenant, project, limit, true)?
                .unwrap_or_default());
        }
        {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
            if let Some(result) = self.scan_actions(tenant, project, limit, false)? {
                tx.commit()?;
                return Ok(result);
            }
            // Release the read snapshot before asking for the write lock: WAL
            // cannot upgrade a stale snapshot and would fail without waiting.
            tx.rollback()?;
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let result = self
            .scan_actions(tenant, project, limit, true)?
            .unwrap_or_default();
        tx.commit()?;
        Ok(result)
    }
    /// Returns `None` when `insert` is false and an eligible action is missing.
    fn scan_actions(
        &self,
        tenant: &str,
        project: &str,
        limit: u32,
        insert: bool,
    ) -> Result<Option<Vec<Action>>, Box<dyn Error>> {
        let Some(config) = self.managed_project(tenant, project)? else {
            return Ok(Some(vec![]));
        };
        if !matches!(config.mode, Mode::Publish | Mode::Deploy) {
            return Ok(Some(vec![]));
        }
        // A failed historical publication must not occupy the first page while
        // a newer successful build waits to publish and deploy.
        let mut query=self.conn.prepare("SELECT record_json FROM managed_builds WHERE tenant_id=?1 AND project_id=?2 AND json_extract(record_json,'$.state')='succeeded' AND json_extract(record_json,'$.configuration.revision')=?3 ORDER BY rowid DESC")?;
        let builds = query
            .query_map(params![tenant, project, config.revision], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut result = vec![];
        for value in builds {
            let build: Build = serde_json::from_str(&value)?;
            for phase in [Phase::Publication, Phase::Deployment] {
                let artifacts = match self
                    .build_result(tenant, project, &build.id)?
                    .ok_or("build result missing")?
                    .outcome
                {
                    super::Outcome::Succeeded { artifacts, .. } => artifacts,
                    _ => return Err("build did not pass".into()),
                };
                let action = Action {
                    id: Action::identity(&build.id, phase),
                    build_id: build.id.clone(),
                    phase,
                    artifacts,
                    attempt: 0,
                    state: ActionState::Queued,
                    logs: vec![],
                    failure_code: None,
                    diagnostics: None,
                    timings: Default::default(),
                };
                if self.action_eligible(tenant, project, &action)?.is_none() {
                    continue;
                }
                if phase == Phase::Deployment && !self.deployment_selected(&build)? {
                    continue;
                }
                let current = if insert {
                    let inserted = self.conn.execute("INSERT INTO managed_actions(id,tenant_id,project_id,record_json) VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO NOTHING",params![action.id,tenant,project,serde_json::to_string(&action)?])?;
                    if inserted == 1 {
                        crate::telemetry::managed::queued(&self.conn, &build, phase.name());
                    }
                    self.find_action(tenant, project, &action.id)?
                        .ok_or("action disappeared")?
                } else {
                    match self.find_action(tenant, project, &action.id)? {
                        Some(current) => current,
                        None => return Ok(None),
                    }
                };
                if current.state != ActionState::Succeeded {
                    result.push(current);
                }
                if result.len() >= limit as usize {
                    return Ok(Some(result));
                }
            }
        }
        Ok(Some(result))
    }
    pub fn claim_action(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        worker: &str,
        now: i64,
        seconds: i64,
    ) -> Result<Option<ActionClaim>, Box<dyn Error>> {
        self.claim_action_with_execution(tenant, project, id, worker, now, seconds, None)
    }
    /// Claim an action within the selected provider's shared capacity.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_action_with_execution(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        worker: &str,
        now: i64,
        seconds: i64,
        execution: Option<&super::ExecutionCapacity>,
    ) -> Result<Option<ActionClaim>, Box<dyn Error>> {
        if worker.is_empty() || worker.len() > 256 || now < 0 || !(1..=3600).contains(&seconds) {
            return Err("invalid action claim".into());
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let Some(mut action) = self.find_action(tenant, project, id)? else {
            return Ok(None);
        };
        let Some(build) = self.action_eligible(tenant, project, &action)? else {
            return Ok(None);
        };
        if action.state == ActionState::Succeeded {
            return Ok(None);
        }
        if action.phase == Phase::Deployment
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM managed_action_leases l
                 JOIN managed_actions a ON a.id=l.action_id
                 WHERE a.tenant_id=?1 AND a.project_id=?2 AND a.id!=?3
                 AND json_extract(a.record_json,'$.phase')='deployment' AND l.expires_at>?4)",
                params![tenant, project, id, now],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(None);
        }
        let assignment = self.execution_assignment("action", id)?;
        let prior: Option<(String, String, i64)> = tx
            .query_row(
                "SELECT worker,token,expires_at FROM managed_action_leases WHERE action_id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((owner, token, expires_at)) = prior
            && expires_at > now
        {
            if owner != worker {
                return Ok(None);
            }
            let assignment = if assignment.is_none() && execution.is_some() {
                if !super::allocation::reserve(&tx, "action", id, execution, now)? {
                    return Ok(None);
                }
                execution.map(|selected| selected.assignment(expires_at))
            } else if super::allocation::matches_capacity(assignment.as_ref(), execution) {
                assignment
            } else {
                return Ok(None);
            };
            tx.commit()?;
            return Ok(Some(ActionClaim {
                action,
                build,
                token,
                expires_at,
                execution: assignment,
            }));
        }
        // A live deployment must settle under its existing lease even after
        // source advances. Only a new lease requires the selected build.
        if action.phase == Phase::Deployment && !self.deployment_selected(&build)? {
            return Ok(None);
        }
        if !super::allocation::reserve(&tx, "action", id, execution, now)? {
            return Ok(None);
        }
        if action.state != ActionState::Running {
            action.attempt = action
                .attempt
                .checked_add(1)
                .ok_or("action attempt overflow")?;
        }
        action.state = ActionState::Running;
        // The previous attempt's logs stay readable until this attempt finishes.
        action.failure_code = None;
        action.diagnostics = None;
        action.timings.clear();
        let token = uuid::Uuid::new_v4().to_string();
        let expires_at = now.checked_add(seconds).ok_or("action lease overflow")?;
        tx.execute("INSERT INTO managed_action_leases(action_id,worker,token,expires_at) VALUES(?1,?2,?3,?4) ON CONFLICT(action_id) DO UPDATE SET worker=excluded.worker,token=excluded.token,expires_at=excluded.expires_at",params![id,worker,token,expires_at])?;
        tx.execute(
            "UPDATE managed_actions SET record_json=?2 WHERE id=?1",
            params![id, serde_json::to_string(&action)?],
        )?;
        crate::telemetry::managed::admitted(&tx, &build, action.phase.name(), &token, now);
        tx.commit()?;
        Ok(Some(ActionClaim {
            action,
            build,
            token,
            expires_at,
            execution: execution.map(|selected| selected.assignment(expires_at)),
        }))
    }
    pub fn has_live_action_claim(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        token: &str,
        now: i64,
    ) -> Result<bool, Box<dyn Error>> {
        let Some(action) = self.find_action(tenant, project, id)? else {
            return Ok(false);
        };
        if action.state != ActionState::Running
            || self.action_eligible(tenant, project, &action)?.is_none()
        {
            return Ok(false);
        }
        Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM managed_action_leases WHERE action_id=?1 AND token=?2 AND expires_at>?3)",params![id,token,now],|row|row.get(0))?)
    }
    pub fn renew_action(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        token: &str,
        now: i64,
        seconds: i64,
    ) -> Result<(), Box<dyn Error>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        if !(1..=3600).contains(&seconds)
            || !self.has_live_action_claim(tenant, project, id, token, now)?
        {
            return Err("action lease is not active".into());
        }
        self.conn.execute("UPDATE managed_action_leases SET expires_at=MAX(expires_at,?3) WHERE action_id=?1 AND token=?2",params![id,token,now.checked_add(seconds).ok_or("action lease overflow")?])?;
        tx.commit()?;
        Ok(())
    }
    pub fn complete_action(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        token: &str,
        now: i64,
        result: &Action,
    ) -> Result<Action, Box<dyn Error>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let current = self
            .find_action(tenant, project, id)?
            .ok_or("action missing")?;
        if current.id == result.id
            && current.build_id == result.build_id
            && current.phase == result.phase
            && current.artifacts == result.artifacts
            && current.attempt == result.attempt
            && current.state == result.state
            && current.logs == result.logs
            && current.failure_code == result.failure_code
            && matches!(current.state, ActionState::Succeeded | ActionState::Failed)
        {
            return Ok(current);
        }
        if !self.has_live_action_claim(tenant, project, id, token, now)?
            || result.id != id
            || result.build_id != current.build_id
            || result.phase != current.phase
            || result.artifacts != current.artifacts
            || result.attempt != current.attempt
            || !matches!(result.state, ActionState::Succeeded | ActionState::Failed)
            || result.diagnostics.as_ref().is_some_and(|d| !d.valid())
            || !crate::telemetry::managed::validate_timings(&result.timings)
            || result.logs.len() != 1
            || result.logs[0].size > 4 * 1024 * 1024
            || (result.state == ActionState::Succeeded) != result.failure_code.is_none()
            || result
                .failure_code
                .as_ref()
                .is_some_and(|code| code != "execution_failed")
        {
            return Err("invalid action result or stale lease".into());
        }
        let mut sanitized = result.clone();
        sanitized.diagnostics = sanitized
            .diagnostics
            .as_ref()
            .map(crate::telemetry::managed::Diagnostic::sanitized);
        let result = &sanitized;
        let json = serde_json::to_string(result)?;
        tx.execute(
            "INSERT INTO managed_action_attempts(action_id,attempt,record_json) VALUES(?1,?2,?3)",
            params![id, result.attempt, json],
        )?;
        tx.execute(
            "UPDATE managed_actions SET record_json=?2 WHERE id=?1",
            params![id, json],
        )?;
        tx.execute("DELETE FROM managed_action_leases WHERE action_id=?1", [id])?;
        if let Some(build) = self.find_build(tenant, project, &result.build_id)? {
            crate::telemetry::managed::completed(
                &tx,
                &build,
                result.phase.name(),
                &format!("complete-{}", result.attempt),
                result.state == ActionState::Failed,
                result.diagnostics.as_ref(),
                &result.timings,
                now,
            );
        }
        tx.commit()?;
        Ok(result.clone())
    }
}
