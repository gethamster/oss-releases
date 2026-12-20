use super::{ArtifactStore, Build, Claim, Execution, State};
use crate::store::Store;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    error::Error,
    path::{Component, Path},
};

/// Bytes produced by a build. Publication destinations are configured separately.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub name: String,
    #[serde(flatten)]
    pub digest: super::ContentDigest,
    pub size: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub name: String,
    pub passed: bool,
    #[serde(flatten, with = "super::digest::evidence")]
    pub evidence: super::ContentDigest,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    Succeeded {
        checks: Vec<Check>,
        artifacts: Vec<Artifact>,
    },
    Failed {
        code: String,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub worker: String,
    pub completed_at: i64,
    pub outcome: Outcome,
    #[serde(default)]
    pub logs: Vec<Artifact>,
}

/// The failure code of a build an operator abandoned.
pub const ABANDONED: &str = "abandoned_by_operator";

/// What [`Store::abandon_build`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Abandon {
    /// The build is failed with [`ABANDONED`] (now or by an earlier request).
    Abandoned(Receipt),
    /// The build finished on its own first; nothing changed.
    AlreadyFinished,
    /// No such build in this project.
    NotFound,
}

fn abandoned() -> Outcome {
    Outcome::Failed {
        code: ABANDONED.into(),
    }
}

struct Evidence {
    runner_binding: Option<String>,
    outcome: Outcome,
    logs: Vec<Artifact>,
    diagnostics: Option<crate::telemetry::managed::Diagnostic>,
    timings: crate::telemetry::managed::Timings,
}

impl Outcome {
    pub(super) fn validate(&self, build: &Build) -> Result<(), Box<dyn Error>> {
        match self {
            Self::Failed { code } => {
                if code.is_empty()
                    || code.len() > 128
                    || !code
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                {
                    return Err("invalid build failure code".into());
                }
            }
            Self::Succeeded { checks, artifacts } => {
                let required: BTreeSet<_> = build
                    .configuration
                    .required_checks
                    .iter()
                    .map(String::as_str)
                    .collect();
                let names: BTreeSet<_> = checks.iter().map(|check| check.name.as_str()).collect();
                if names != required
                    || names.len() != checks.len()
                    || checks
                        .iter()
                        .any(|check| !check.passed || !check.evidence.valid())
                {
                    return Err("required build checks did not pass with evidence".into());
                }
                let mut names = BTreeSet::new();
                if artifacts.len() > 1024
                    || artifacts.iter().any(|artifact| {
                        artifact.name.is_empty()
                            || artifact.name.len() > 1024
                            || artifact.name.chars().any(char::is_control)
                            || !Path::new(&artifact.name)
                                .components()
                                .all(|p| matches!(p, Component::Normal(_)))
                            || !artifact.digest.valid()
                            || !names.insert(&artifact.name)
                    })
                {
                    return Err("invalid or duplicate build artifact".into());
                }
            }
        }
        Ok(())
    }
}

impl Store {
    /// Retain a result only from the active worker. Replays return the first receipt.
    pub fn finish_build(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        token: &str,
        now: i64,
        outcome: Outcome,
    ) -> Result<Receipt, Box<dyn Error>> {
        self.finish_with_evidence(
            tenant,
            project,
            id,
            token,
            now,
            Evidence {
                runner_binding: None,
                outcome,
                logs: Vec::new(),
                diagnostics: None,
                timings: Default::default(),
            },
        )
    }

    /// Verify transferred worker output before committing a fenced result.
    pub fn finish_execution(
        &self,
        claim: &Claim,
        execution: Execution,
        spool: &ArtifactStore,
    ) -> Result<Receipt, Box<dyn Error>> {
        let source = &claim.build.source;
        self.finish_transferred_execution(
            &source.tenant_id,
            &source.project_id,
            &claim.build.id,
            &claim.token,
            execution,
            spool,
        )
    }

    /// Commit a transferred result using only authoritative stored build inputs.
    pub fn finish_transferred_execution(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        token: &str,
        execution: Execution,
        spool: &ArtifactStore,
    ) -> Result<Receipt, Box<dyn Error>> {
        self.finish_dispatched_execution(tenant, project, id, token, execution, spool, || Ok(None))
    }

    /// Verify potentially large outputs before checking the grant one last
    /// time. The transaction then compares the binding and current lease.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_dispatched_execution(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        token: &str,
        execution: Execution,
        spool: &ArtifactStore,
        revalidate: impl FnOnce() -> Result<Option<String>, Box<dyn Error>>,
    ) -> Result<Receipt, Box<dyn Error>> {
        let build = self
            .find_build(tenant, project, id)?
            .ok_or("claimed build is not recorded in this project")?;
        let registered = self
            .execution_assignment("build", id)?
            .is_some_and(|a| a.registered_runner());
        let valid_digest =
            |a: &Artifact| matches!(a.digest, super::ContentDigest::Sha384(_)) == registered;
        if !execution.logs.iter().all(valid_digest)
            || matches!(&execution.outcome, Outcome::Succeeded { artifacts, checks } if !artifacts.iter().all(valid_digest)
                || checks.iter().any(|c| matches!(c.evidence, super::ContentDigest::Sha384(_)) != registered))
        {
            return Err("digest algorithm does not match the assigned executor".into());
        }
        execution.verify(&build, spool)?;
        let runner_binding = revalidate()?;
        self.finish_with_evidence(
            tenant,
            project,
            &build.id,
            token,
            chrono::Utc::now().timestamp(),
            Evidence {
                runner_binding,
                outcome: execution.outcome,
                logs: execution.logs,
                diagnostics: execution.diagnostics,
                timings: execution.timings,
            },
        )
    }

    fn finish_with_evidence(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        token: &str,
        now: i64,
        evidence: Evidence,
    ) -> Result<Receipt, Box<dyn Error>> {
        let Evidence {
            runner_binding,
            outcome,
            logs,
            diagnostics,
            timings,
        } = evidence;
        if now < 0 {
            return Err("invalid build completion time".into());
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let json: String = tx.query_row(
            "SELECT record_json FROM managed_builds WHERE id=?1 AND tenant_id=?2 AND project_id=?3",
            params![id, tenant, project],
            |row| row.get(0),
        )?;
        let mut build: Build = serde_json::from_str(&json)?;
        let registered = self
            .execution_assignment("build", id)?
            .filter(|a| a.registered_runner());
        if registered.as_ref().map(|a| &a.binding) != runner_binding.as_ref()
            || (registered.is_some() && !self.accepts_managed_build(&build)?)
        {
            return Err("runner grant missing or changed".into());
        }
        let now = if registered.is_some() {
            chrono::Utc::now().timestamp()
        } else {
            now
        };
        outcome.validate(&build)?;
        let prior: Option<(String, String)> = tx
            .query_row(
                "SELECT token,record_json FROM managed_build_results WHERE build_id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((recorded_token, json)) = prior {
            let receipt: Receipt = serde_json::from_str(&json)?;
            if recorded_token == token && receipt.outcome == outcome {
                return Ok(receipt);
            }
            return Err("build already completed with another result".into());
        }
        let worker: Option<String> = tx.query_row(
            "SELECT worker FROM managed_build_leases WHERE build_id=?1 AND token=?2 AND expires_at>?3",
            params![id,token,now], |row| row.get(0),
        ).optional()?;
        let worker = worker.ok_or("managed build lease expired or was replaced")?;
        if build.state != State::Running {
            return Err("build is not running".into());
        }
        build.state = match outcome {
            Outcome::Succeeded { .. } => State::Succeeded,
            Outcome::Failed { .. } => State::Failed,
        };
        build.finished_at = Some(now);
        let receipt = Receipt {
            worker,
            completed_at: now,
            outcome,
            logs,
        };
        tx.execute(
            "INSERT INTO managed_build_results(build_id,token,record_json) VALUES(?1,?2,?3)",
            params![id, token, serde_json::to_string(&receipt)?],
        )?;
        tx.execute(
            "UPDATE managed_builds SET record_json=?2 WHERE id=?1",
            params![id, serde_json::to_string(&build)?],
        )?;
        tx.execute("DELETE FROM managed_build_leases WHERE build_id=?1", [id])?;
        crate::telemetry::managed::build_completed(
            &tx,
            &build,
            &receipt.outcome,
            diagnostics.as_ref(),
            &timings,
            now,
        );
        tx.commit()?;
        Ok(receipt)
    }

    /// End a queued or running build as failed with [`ABANDONED`], as an operator.
    ///
    /// The build's lease ends with it, so its provider capacity is free at once:
    /// the worker's next renewal is refused and its late result is fenced like
    /// any result from an expired lease. Abandoning an abandoned build returns
    /// the same receipt; a build that finished on its own is refused.
    pub fn abandon_build(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        now: i64,
    ) -> Result<Abandon, Box<dyn Error>> {
        if now < 0 {
            return Err("invalid abandon time".into());
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let json: Option<String> = tx
            .query_row(
                "SELECT record_json FROM managed_builds WHERE id=?1 AND tenant_id=?2 AND project_id=?3",
                params![id, tenant, project],
                |row| row.get(0),
            )
            .optional()?;
        let Some(json) = json else {
            return Ok(Abandon::NotFound);
        };
        let build: Build = serde_json::from_str(&json)?;
        let prior: Option<String> = tx
            .query_row(
                "SELECT record_json FROM managed_build_results WHERE build_id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(json) = prior {
            let receipt: Receipt = serde_json::from_str(&json)?;
            if receipt.outcome == abandoned() {
                return Ok(Abandon::Abandoned(receipt));
            }
            return Ok(Abandon::AlreadyFinished);
        }
        if !matches!(build.state, State::Queued | State::Running) {
            return Ok(Abandon::AlreadyFinished);
        }
        let receipt = record_closure(&tx, build, "operator", ABANDONED, now)?;
        tx.commit()?;
        Ok(Abandon::Abandoned(receipt))
    }

    pub fn build_result(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
    ) -> Result<Option<Receipt>, Box<dyn Error>> {
        let json: Option<String> = self.conn.query_row(
            "SELECT r.record_json FROM managed_build_results r JOIN managed_builds b ON b.id=r.build_id WHERE b.id=?1 AND b.tenant_id=?2 AND b.project_id=?3",
            params![id,tenant,project], |row| row.get(0),
        ).optional()?;
        json.map(|json| serde_json::from_str(&json).map_err(Into::into))
            .transpose()
    }
}

/// Fail an unfinished build without a worker result, inside the caller's write
/// transaction. A fresh token fences the old worker's late result, and its
/// lease row goes, so the build holds no provider slot and leaves the queue.
pub(super) fn record_closure(
    tx: &Transaction<'_>,
    mut build: Build,
    worker: &str,
    code: &str,
    now: i64,
) -> Result<Receipt, Box<dyn Error>> {
    build.state = State::Failed;
    build.finished_at = Some(now);
    let receipt = Receipt {
        worker: worker.into(),
        completed_at: now,
        outcome: Outcome::Failed { code: code.into() },
        logs: Vec::new(),
    };
    receipt.outcome.validate(&build)?;
    tx.execute(
        "INSERT INTO managed_build_results(build_id,token,record_json) VALUES(?1,?2,?3)",
        params![
            build.id,
            uuid::Uuid::new_v4().to_string(),
            serde_json::to_string(&receipt)?
        ],
    )?;
    tx.execute(
        "UPDATE managed_builds SET record_json=?2 WHERE id=?1",
        params![build.id, serde_json::to_string(&build)?],
    )?;
    tx.execute(
        "DELETE FROM managed_build_leases WHERE build_id=?1",
        [&build.id],
    )?;
    crate::telemetry::managed::build_completed(
        tx,
        &build,
        &receipt.outcome,
        None,
        &Default::default(),
        now,
    );
    Ok(receipt)
}
