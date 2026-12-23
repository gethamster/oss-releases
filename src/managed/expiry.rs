//! Close out running builds that can no longer finish.
//!
//! Ordinary workers can reclaim expired builds while settings still allow them.
//! Registered Macs have an additional boundary. A lost lease ends the signed
//! job, Studio can withdraw the project grant, and new project settings can
//! replace the ones the job was signed for, all before the lease expires.
use super::{Build, Mode, State};
use crate::store::Store;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::{collections::BTreeSet, error::Error};

/// The project now has different settings (a new revision, mode or inputs).
pub const EXPIRED_SETTINGS_CHANGED: &str = "expired_settings_changed";
/// The project is disabled.
pub const EXPIRED_PROJECT_DISABLED: &str = "expired_project_disabled";
/// The preparation request that asked for the build was released or replaced.
pub const EXPIRED_PREPARATION_RELEASED: &str = "expired_preparation_released";
/// A project that supplies a declared source input is no longer enrolled or enabled.
pub const EXPIRED_SOURCE_INPUT_WITHDRAWN: &str = "expired_source_input_withdrawn";

/// The Mac no longer has permission to run release builds for this project.
pub const RUNNER_ACCESS_REVOKED: &str = "runner_access_revoked";
/// A registered Mac build lost its controller lease.
pub const RUNNER_LEASE_EXPIRED: &str = "runner_lease_expired";

/// The worker name on the receipt of a build Releases closed out itself.
pub const CLOSED_BY_RELEASES: &str = "releases";

/// One build that [`Store::close_unfinishable_builds`] ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosedBuild {
    pub id: String,
    pub code: &'static str,
}

/// The live lease of a running registered Mac build.
struct RunnerLease {
    build_id: String,
    token: String,
    capacity_key: String,
}

impl Store {
    /// Check live Mac leases against the capacity keys of all project grants.
    /// Read the leases first so an old snapshot cannot cancel a new assignment.
    pub fn close_revoked_runner_builds(
        &self,
        tenant: &str,
        project: &str,
        now: i64,
        grants: impl FnOnce() -> Result<BTreeSet<String>, Box<dyn Error>>,
    ) -> Result<Vec<ClosedBuild>, Box<dyn Error>> {
        let leases = self.live_runner_leases(tenant, project, now)?;
        let mut closed = Vec::new();
        if leases.is_empty() {
            return Ok(closed);
        }
        // Offline Macs remain in this list. A failed broker read is not a revocation.
        let active = grants()?;
        for lease in leases {
            if active.contains(&lease.capacity_key) {
                continue;
            }
            let (id, token) = (lease.build_id, lease.token);
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            if !self.has_live_build_claim(tenant, project, &id, &token, now)? {
                continue;
            }
            let Some(build) = self.find_build(tenant, project, &id)? else {
                continue;
            };
            let code = RUNNER_ACCESS_REVOKED;
            super::results::record_closure(&tx, build, CLOSED_BY_RELEASES, code, now)?;
            tx.commit()?;
            closed.push(ClosedBuild { id, code });
        }
        Ok(closed)
    }

    /// Fail the running Mac builds of one project that its current settings no
    /// longer allow, while their lease is still live. Releases already refuses
    /// every call for such a build, its result included, so the lease would only
    /// keep the Mac from other work.
    pub fn close_replaced_runner_builds(
        &self,
        tenant: &str,
        project: &str,
        now: i64,
    ) -> Result<Vec<ClosedBuild>, Box<dyn Error>> {
        let leases = self.live_runner_leases(tenant, project, now)?;
        let mut closed = Vec::new();
        for lease in leases {
            let (id, token) = (lease.build_id, lease.token);
            // Settings are read under the writer lock, so they cannot change
            // between this decision and the receipt.
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            if !self.has_live_build_claim(tenant, project, &id, &token, now)? {
                continue;
            }
            let Some(build) = self.find_build(tenant, project, &id)? else {
                continue;
            };
            // The same question that every call for the build is refused by.
            if self.accepts_managed_build(&build)? {
                continue;
            }
            let code = self
                .withdrawn_reason(&build)?
                .unwrap_or(EXPIRED_SETTINGS_CHANGED);
            super::results::record_closure(&tx, build, CLOSED_BY_RELEASES, code, now)?;
            tx.commit()?;
            closed.push(ClosedBuild { id, code });
        }
        Ok(closed)
    }

    fn live_runner_leases(
        &self,
        tenant: &str,
        project: &str,
        now: i64,
    ) -> Result<Vec<RunnerLease>, Box<dyn Error>> {
        let mut query = self.conn.prepare(
            "SELECT b.id, l.token, a.capacity_key FROM managed_builds b
             JOIN managed_build_leases l ON l.build_id=b.id
             JOIN managed_execution_assignments a ON a.kind='build' AND a.job_id=b.id
             WHERE b.tenant_id=?1 AND b.project_id=?2 AND l.expires_at>?3
               AND a.capacity_key GLOB 'runner:*' AND json_extract(b.record_json,'$.state')='running'",
        )?;
        let rows = query
            .query_map(params![tenant, project, now], |row| {
                Ok(RunnerLease {
                    build_id: row.get(0)?,
                    token: row.get(1)?,
                    capacity_key: row.get(2)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// Fail the running builds of one project whose lease has expired and that
    /// are registered Mac jobs or no longer allowed by current settings.
    /// A failed receipt ends the lease and removes the build from the queue.
    /// An unreadable project record stops the pass with its error.
    pub fn close_unfinishable_builds(
        &self,
        tenant: &str,
        project: &str,
        now: i64,
    ) -> Result<Vec<ClosedBuild>, Box<dyn Error>> {
        if now < 0 {
            return Err("invalid close-out time".into());
        }
        let candidates = self.expired_running_builds(tenant, project, now)?;
        let mut closed = Vec::new();
        for id in candidates {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            // Read again under the writer lock: a claim, renewal or result may
            // have landed since the candidate list was read.
            let Some(build) = self.unfinished_expired_build(&tx, tenant, project, &id, now)? else {
                continue;
            };
            let Some(code) = self.unfinishable_reason(&build)? else {
                continue;
            };
            super::results::record_closure(&tx, build, CLOSED_BY_RELEASES, code, now)?;
            tx.commit()?;
            closed.push(ClosedBuild { id, code });
        }
        Ok(closed)
    }

    fn expired_running_builds(
        &self,
        tenant: &str,
        project: &str,
        now: i64,
    ) -> Result<Vec<String>, Box<dyn Error>> {
        let mut statement = self.conn.prepare(
            "SELECT b.id FROM managed_builds b
             WHERE b.tenant_id=?1 AND b.project_id=?2
               AND json_extract(b.record_json,'$.state')='running'
               AND NOT EXISTS (SELECT 1 FROM managed_build_results r WHERE r.build_id=b.id)
               AND NOT EXISTS (SELECT 1 FROM managed_build_leases l WHERE l.build_id=b.id AND l.expires_at>?3)
             ORDER BY b.rowid ASC",
        )?;
        let rows = statement.query_map(params![tenant, project, now], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    fn unfinished_expired_build(
        &self,
        tx: &Transaction<'_>,
        tenant: &str,
        project: &str,
        id: &str,
        now: i64,
    ) -> Result<Option<Build>, Box<dyn Error>> {
        let json: Option<String> = tx
            .query_row(
                "SELECT b.record_json FROM managed_builds b
                 WHERE b.id=?1 AND b.tenant_id=?2 AND b.project_id=?3
                   AND NOT EXISTS (SELECT 1 FROM managed_build_results r WHERE r.build_id=b.id)
                   AND NOT EXISTS (SELECT 1 FROM managed_build_leases l WHERE l.build_id=b.id AND l.expires_at>?4)",
                params![id, tenant, project, now],
                |row| row.get(0),
            )
            .optional()?;
        let Some(json) = json else { return Ok(None) };
        let build: Build = serde_json::from_str(&json)?;
        Ok((build.state == State::Running).then_some(build))
    }

    /// Why Releases should close this expired build instead of leaving it for retry.
    fn unfinishable_reason(&self, build: &Build) -> Result<Option<&'static str>, Box<dyn Error>> {
        if self
            .execution_assignment("build", &build.id)?
            .is_some_and(|a| a.registered_runner())
        {
            return Ok(Some(RUNNER_LEASE_EXPIRED));
        }
        self.withdrawn_reason(build)
    }

    /// Why the project's current settings no longer allow this build, if they do not.
    fn withdrawn_reason(&self, build: &Build) -> Result<Option<&'static str>, Box<dyn Error>> {
        if build.configuration.preparation.is_some() {
            let current = self.accepts_managed_build(build)?;
            return Ok((!current).then_some(EXPIRED_PREPARATION_RELEASED));
        }
        let source = &build.source;
        // No record: a claim does not consult settings, so the build can still run.
        let Some(project) = self.managed_project(&source.tenant_id, &source.project_id)? else {
            return Ok(None);
        };
        if project.mode == Mode::Disabled {
            return Ok(Some(EXPIRED_PROJECT_DISABLED));
        }
        if !project.accepts_build(build) {
            return Ok(Some(EXPIRED_SETTINGS_CHANGED));
        }
        if !self.accepts_managed_build(build)? {
            return Ok(Some(EXPIRED_SOURCE_INPUT_WITHDRAWN));
        }
        Ok(None)
    }
}
