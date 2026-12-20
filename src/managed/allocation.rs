//! Provider capacity is shared by build and action leases across projects.
use crate::store::Store;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::error::Error;

/// Nonsecret provider identity retained independently of immutable build inputs.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ExecutionAssignment {
    pub binding: String,
    pub capacity_key: String,
    pub expires_at: i64,
}

impl ExecutionAssignment {
    pub fn registered_runner(&self) -> bool {
        self.binding.starts_with("runner:") || self.capacity_key.starts_with("runner:")
    }
}

/// Trusted provider capacity supplied by the project connection broker.
#[derive(Clone, Debug)]
pub struct ExecutionCapacity {
    pub binding: String,
    pub capacity_key: String,
    pub concurrency: u32,
}

impl ExecutionCapacity {
    pub(super) fn assignment(&self, expires_at: i64) -> ExecutionAssignment {
        ExecutionAssignment {
            binding: self.binding.clone(),
            capacity_key: self.capacity_key.clone(),
            expires_at,
        }
    }
}

pub(super) fn matches_capacity(
    assignment: Option<&ExecutionAssignment>,
    selected: Option<&ExecutionCapacity>,
) -> bool {
    match (assignment, selected) {
        (None, None) => true,
        (Some(assignment), Some(selected)) => {
            assignment.binding == selected.binding
                && assignment.capacity_key == selected.capacity_key
        }
        _ => false,
    }
}

/// Called only inside the transaction that creates the corresponding lease.
pub(super) fn reserve(
    tx: &Transaction<'_>,
    kind: &str,
    id: &str,
    selected: Option<&ExecutionCapacity>,
    now: i64,
) -> Result<bool, Box<dyn Error>> {
    let Some(selected) = selected else {
        tx.execute(
            "DELETE FROM managed_execution_assignments WHERE kind=?1 AND job_id=?2",
            params![kind, id],
        )?;
        return Ok(true);
    };
    if !(1..=32).contains(&selected.concurrency)
        || [&selected.binding, &selected.capacity_key]
            .iter()
            .any(|value| {
                value.is_empty() || value.len() > 1024 || value.chars().any(char::is_control)
            })
    {
        return Err("invalid execution capacity".into());
    }
    let active: u32 = tx.query_row(
        "SELECT COUNT(*) FROM managed_execution_assignments a WHERE a.capacity_key=?1 AND (
         (a.kind='build' AND EXISTS(SELECT 1 FROM managed_build_leases l WHERE l.build_id=a.job_id AND l.expires_at>?2)) OR
         (a.kind='action' AND EXISTS(SELECT 1 FROM managed_action_leases l WHERE l.action_id=a.job_id AND l.expires_at>?2)))",
        params![selected.capacity_key,now], |row| row.get(0),
    )?;
    if active >= selected.concurrency {
        return Ok(false);
    }
    tx.execute(
        "INSERT INTO managed_execution_assignments(kind,job_id,binding,capacity_key) VALUES(?1,?2,?3,?4)
         ON CONFLICT(kind,job_id) DO UPDATE SET binding=excluded.binding,capacity_key=excluded.capacity_key",
        params![kind,id,selected.binding,selected.capacity_key],
    )?;
    Ok(true)
}

impl Store {
    /// Read the last provider assignment, including its current lease expiry.
    /// Callers authorize access to the associated build or action first.
    pub fn execution_assignment(
        &self,
        kind: &str,
        id: &str,
    ) -> Result<Option<ExecutionAssignment>, Box<dyn Error>> {
        Ok(self.conn.query_row(
            "SELECT a.binding,a.capacity_key,COALESCE(CASE a.kind
             WHEN 'build' THEN (SELECT expires_at FROM managed_build_leases WHERE build_id=a.job_id)
             WHEN 'action' THEN (SELECT expires_at FROM managed_action_leases WHERE action_id=a.job_id) END,0)
             FROM managed_execution_assignments a WHERE a.kind=?1 AND a.job_id=?2",
            params![kind,id], |row| Ok(ExecutionAssignment {binding:row.get(0)?,capacity_key:row.get(1)?,expires_at:row.get(2)?}),
        ).optional()?)
    }

    /// Recover only this operation's live build claim without consulting changed connections.
    pub fn recover_build_claim(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        worker: &str,
        now: i64,
    ) -> Result<Option<super::Claim>, Box<dyn Error>> {
        if !self.owns_execution_lease("build", id, worker, now)? {
            return Ok(None);
        }
        let assignment = self.execution_assignment("build", id)?;
        let capacity = assignment.map(|a| ExecutionCapacity {
            binding: a.binding,
            capacity_key: a.capacity_key,
            concurrency: 1,
        });
        self.claim_build_with_execution(tenant, project, id, worker, now, 1, capacity.as_ref())
    }

    /// Recover only this operation's live action claim without consulting changed connections.
    pub fn recover_action_claim(
        &self,
        tenant: &str,
        project: &str,
        id: &str,
        worker: &str,
        now: i64,
    ) -> Result<Option<super::ActionClaim>, Box<dyn Error>> {
        if !self.owns_execution_lease("action", id, worker, now)? {
            return Ok(None);
        }
        let assignment = self.execution_assignment("action", id)?;
        let capacity = assignment.map(|a| ExecutionCapacity {
            binding: a.binding,
            capacity_key: a.capacity_key,
            concurrency: 1,
        });
        self.claim_action_with_execution(tenant, project, id, worker, now, 1, capacity.as_ref())
    }

    fn owns_execution_lease(
        &self,
        kind: &str,
        id: &str,
        worker: &str,
        now: i64,
    ) -> Result<bool, Box<dyn Error>> {
        let query = match kind {
            "build" => {
                "SELECT EXISTS(SELECT 1 FROM managed_build_leases WHERE build_id=?1 AND worker=?2 AND expires_at>?3)"
            }
            "action" => {
                "SELECT EXISTS(SELECT 1 FROM managed_action_leases WHERE action_id=?1 AND worker=?2 AND expires_at>?3)"
            }
            _ => return Err("invalid execution kind".into()),
        };
        Ok(self
            .conn
            .query_row(query, params![id, worker, now], |row| row.get(0))?)
    }
}
