//! Close out running builds that can no longer finish.
//!
//! A worker holds a running build through its lease. When the lease expires,
//! a controller normally claims the build again and runs it. It cannot when the
//! project's current settings no longer authorize the build: the claim is
//! refused, so before this the build stayed `running` with no result forever.
//! Such a build is failed here, with a code that says why.
//!
//! A build with a live lease is never touched, whatever the settings say: its
//! worker may still finish it. An expired lease cannot be renewed and its
//! worker's result is refused, so closing the build changes nothing that could
//! still happen.
use super::{Build, Mode, State};
use crate::store::Store;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::error::Error;

/// The project now has different settings (a new revision, mode or inputs).
pub const EXPIRED_SETTINGS_CHANGED: &str = "expired_settings_changed";
/// The project is disabled.
pub const EXPIRED_PROJECT_DISABLED: &str = "expired_project_disabled";
/// The preparation request that asked for the build was released or replaced.
pub const EXPIRED_PREPARATION_RELEASED: &str = "expired_preparation_released";
/// A project that supplies a declared source input is no longer enrolled or enabled.
pub const EXPIRED_SOURCE_INPUT_WITHDRAWN: &str = "expired_source_input_withdrawn";

/// The worker name on the receipt of a build Releases closed out itself.
pub const CLOSED_BY_RELEASES: &str = "releases";

/// One build that [`Store::close_unfinishable_builds`] ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosedBuild {
    pub id: String,
    pub code: &'static str,
}

impl Store {
    /// Fail the running builds of one project whose lease has expired and that
    /// the current settings no longer authorize. Each gets a failed receipt
    /// with an `expired_*` code; its lease row goes, so it holds no slot and
    /// leaves the pending list. Builds with a live lease, builds a controller
    /// can still reclaim, and builds of a project with no record are left alone.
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

    /// Why no controller can claim this build again, or `None` when one can.
    fn unfinishable_reason(&self, build: &Build) -> Result<Option<&'static str>, Box<dyn Error>> {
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
