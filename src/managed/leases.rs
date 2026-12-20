use super::{Build, State};
use crate::store::Store;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::error::Error;

/// A bounded execution lease. Its token fences results from an expired worker.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    pub build: Build,
    pub token: String,
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<super::ExecutionAssignment>,
}

fn expiry(now: i64, seconds: i64) -> Result<i64, Box<dyn Error>> {
    if now < 0 || !(1..=3600).contains(&seconds) {
        return Err("invalid managed build lease duration".into());
    }
    now.checked_add(seconds)
        .ok_or_else(|| "lease expiry overflow".into())
}

impl Store {
    /// Check a controller's current fence without extending its lease.
    pub fn has_live_build_claim(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        token: &str,
        now: i64,
    ) -> Result<bool, Box<dyn Error>> {
        if now < 0 {
            return Err("invalid claim observation time".into());
        }
        Ok(self
            .build_dispatch(tenant, project, id, token, now)?
            .is_some())
    }

    /// Resolve the operation and expiry from the same live, scoped lease.
    pub fn build_dispatch(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        token: &str,
        now: i64,
    ) -> Result<Option<(String, i64)>, Box<dyn Error>> {
        Ok(self.conn.query_row(
            "SELECT l.worker,l.expires_at FROM managed_build_leases l JOIN managed_builds b ON b.id=l.build_id
             WHERE b.tenant_id=?1 AND b.project_id=?2 AND b.id=?3 AND l.token=?4 AND l.expires_at>?5",
            params![tenant,project,id,token,now], |row| Ok((row.get(0)?,row.get(1)?)),
        ).optional()?)
    }

    /// Claim queued work or recover expired work atomically across dispatchers.
    /// Time is supplied by the trusted service clock, never by a worker request.
    /// Repeating the same dispatch-operation worker ID recovers its current
    /// token without extending the lease. Reconcile that operation before dispatch.
    pub fn claim_build(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        worker: &str,
        now: i64,
        seconds: i64,
    ) -> Result<Option<Claim>, Box<dyn Error>> {
        self.claim_build_with_execution(tenant, project, id, worker, now, seconds, None)
    }

    /// Claim work within the selected provider's shared capacity.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_build_with_execution(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        worker: &str,
        now: i64,
        seconds: i64,
        execution: Option<&super::ExecutionCapacity>,
    ) -> Result<Option<Claim>, Box<dyn Error>> {
        let expires_at = expiry(now, seconds)?;
        if worker.is_empty() || worker.len() > 256 || worker.chars().any(char::is_control) {
            return Err("invalid managed build worker".into());
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let json: Option<String> = tx.query_row(
            "SELECT record_json FROM managed_builds WHERE id=?1 AND tenant_id=?2 AND project_id=?3",
            params![id, tenant, project], |row| row.get(0),
        ).optional()?;
        let Some(json) = json else { return Ok(None) };
        let mut build: Build = serde_json::from_str(&json)?;
        if !matches!(build.state, State::Queued | State::Running) {
            return Ok(None);
        }
        if build.configuration.preparation.is_some() {
            if !self.accepts_managed_build(&build)? {
                return Ok(None);
            }
        } else {
            // A configuration this binary cannot read authorizes no build.
            match self.managed_project(tenant, project) {
                Ok(Some(project)) if !project.accepts_build(&build) => return Ok(None),
                Ok(_) => {}
                Err(error) => {
                    error.downcast::<crate::store::InvalidRecord>()?.alert();
                    return Ok(None);
                }
            }
        }
        let assignment = self.execution_assignment("build", id)?;
        let prior: Option<(String, String, i64)> = tx
            .query_row(
                "SELECT worker,token,expires_at FROM managed_build_leases WHERE build_id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let registered = execution.is_some_and(|e| e.binding.starts_with("runner:"));
        // Never downgrade a registered build to a local or tunnel dispatch.
        // An expired operation cannot identify another signed job.
        if assignment.as_ref().is_some_and(|a| a.registered_runner())
            && (!registered
                || prior
                    .as_ref()
                    .is_some_and(|(owner, _, end)| owner == worker && *end <= now))
        {
            return Ok(None);
        }
        if let Some((owner, token, expires_at)) = prior
            && expires_at > now
        {
            if owner != worker {
                return Ok(None);
            }
            let assignment = if assignment.is_none() && execution.is_some() {
                // An old unbound token may have ordinary storage access.
                // A registered job always starts with its own fresh lease.
                if registered || !super::allocation::reserve(&tx, "build", id, execution, now)? {
                    return Ok(None);
                }
                execution.map(|selected| selected.assignment(expires_at))
            } else if super::allocation::matches_capacity(assignment.as_ref(), execution) {
                assignment
            } else {
                return Ok(None);
            };
            tx.commit()?;
            return Ok(Some(Claim {
                build,
                token,
                expires_at,
                execution: assignment,
            }));
        }
        if !super::allocation::reserve(&tx, "build", id, execution, now)? {
            return Ok(None);
        }
        let token = uuid::Uuid::new_v4().to_string();
        let changed = tx.execute(
            "INSERT INTO managed_build_leases(build_id,worker,token,expires_at) VALUES(?1,?2,?3,?4)
            ON CONFLICT(build_id) DO UPDATE SET worker=excluded.worker,token=excluded.token,expires_at=excluded.expires_at
            WHERE managed_build_leases.expires_at<=?5",
            params![id, worker, token, expires_at, now],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        build.state = State::Running;
        if build.started_at.is_none() {
            build.started_at = Some(now);
        }
        tx.execute(
            "UPDATE managed_builds SET record_json=?2 WHERE id=?1",
            params![id, serde_json::to_string(&build)?],
        )?;
        crate::telemetry::managed::admitted(&tx, &build, "build", &token, now);
        tx.commit()?;
        Ok(Some(Claim {
            build,
            token,
            expires_at,
            execution: execution.map(|selected| selected.assignment(expires_at)),
        }))
    }

    /// Renew only the current live lease; expiration always requires a new claim.
    pub fn renew_build(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        token: &str,
        now: i64,
        seconds: i64,
    ) -> Result<bool, Box<dyn Error>> {
        self.renew_dispatched_build(tenant, project, id, token, now, seconds, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn renew_dispatched_build(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        token: &str,
        now: i64,
        seconds: i64,
        runner_binding: Option<&str>,
    ) -> Result<bool, Box<dyn Error>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let assignment = self
            .execution_assignment("build", id)?
            .filter(|a| a.registered_runner());
        if assignment.as_ref().map(|a| a.binding.as_str()) != runner_binding {
            return Ok(false);
        }
        let now = if assignment.is_some() {
            chrono::Utc::now().timestamp()
        } else {
            now
        };
        if assignment.is_some() {
            let Some(build) = self.find_build(tenant, project, id)? else {
                return Ok(false);
            };
            if !self.accepts_managed_build(&build)? {
                return Ok(false);
            }
        }
        let expires_at = expiry(now, seconds)?;
        let renewed = tx.execute(
            "UPDATE managed_build_leases SET expires_at=MAX(expires_at,?1)
            WHERE build_id=?2 AND token=?3 AND expires_at>?4
            AND EXISTS(SELECT 1 FROM managed_builds WHERE id=?2 AND tenant_id=?5 AND project_id=?6)",
            params![expires_at,id,token,now,tenant,project],
        )? == 1;
        tx.commit()?;
        Ok(renewed)
    }
}
