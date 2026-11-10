//! Durable semantic observations share the transaction that owns each release transition.
use crate::managed::{Build, Outcome};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, error::Error};

pub type Timings = BTreeMap<String, serde_json::Number>;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Diagnostic {
    pub code: String,
    pub error_type: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
}

impl Diagnostic {
    pub fn valid(&self) -> bool {
        let id = |value: &str| {
            !value.is_empty()
                && value.len() <= 128
                && value.as_bytes()[0].is_ascii_alphabetic()
                && value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.:/-".contains(&c))
        };
        id(&self.code)
            && id(&self.error_type)
            && self.message.len() <= 8192
            && self.source_file.as_ref().is_none_or(|v| v.len() <= 256)
            && self.cause.as_ref().is_none_or(|v| v.len() <= 8192)
    }
    pub(crate) fn sanitized(&self) -> Self {
        let identifier = |value: &str| {
            value
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || "_.:/-".contains(*c))
                .take(128)
                .collect::<String>()
        };
        Self {
            code: identifier(&self.code),
            error_type: identifier(&self.error_type),
            message: super::sanitize(&self.message),
            source_file: self
                .source_file
                .as_ref()
                .filter(|path| {
                    path.len() <= 256
                        && std::path::Path::new(path)
                            .components()
                            .all(|c| matches!(c, std::path::Component::Normal(_)))
                })
                .map(|path| super::sanitize(path)),
            source_line: self.source_line,
            cause: self.cause.as_ref().map(|cause| super::sanitize(cause)),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ControllerObservation {
    pub operation_id: String,
    pub phase: String,
    pub attempt: u32,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Diagnostic>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub timings: Timings,
}

impl ControllerObservation {
    pub fn valid(&self) -> bool {
        uuid::Uuid::parse_str(&self.operation_id).is_ok()
            && matches!(self.phase.as_str(), "build" | "publication" | "deployment")
            && matches!(self.outcome.as_str(), "error" | "success")
            && self.attempt > 0
            && self.diagnostics.as_ref().is_none_or(Diagnostic::valid)
            && validate_timings(&self.timings)
    }
}

#[derive(Debug)]
pub struct ObservationConflict;

impl std::fmt::Display for ObservationConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("release observation identity was reused")
    }
}

impl Error for ObservationConflict {}

pub fn validate_timings(timings: &Timings) -> bool {
    timings.iter().all(|(name, value)| {
        matches!(
            name.as_str(),
            "source_transfer_seconds"
                | "execution_seconds"
                | "artifact_retention_seconds"
                | "total_seconds"
        ) && value
            .as_f64()
            .is_some_and(|v| v.is_finite() && (0.0..=604_800.0).contains(&v))
    })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Record {
    pub id: String,
    pub build_id: String,
    pub tenant: String,
    pub project: String,
    pub source_revision: String,
    pub release: String,
    pub track: String,
    pub operation: String,
    pub attempt: u32,
    pub observed_at: i64,
    pub started_at: i64,
    pub duration_ms: f64,
    pub outcome: String,
    pub diagnostics: Option<Diagnostic>,
    pub timings: Timings,
}

pub(crate) fn schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS managed_telemetry (
        id TEXT PRIMARY KEY, build_id TEXT NOT NULL, operation TEXT NOT NULL,
        observed_at INTEGER NOT NULL, window_start INTEGER NOT NULL,
        record_json TEXT NOT NULL, reported INTEGER NOT NULL DEFAULT 0, traced INTEGER NOT NULL DEFAULT 0
    ); CREATE INDEX IF NOT EXISTS managed_telemetry_pending ON managed_telemetry(reported,window_start);
    CREATE TABLE IF NOT EXISTS managed_telemetry_reports (
        window_start INTEGER PRIMARY KEY, payload TEXT NOT NULL, delivered INTEGER NOT NULL DEFAULT 0
    );")
}

fn timestamp() -> i64 {
    chrono::Utc::now().timestamp()
}

pub(super) fn insert(conn: &Connection, record: &Record) -> rusqlite::Result<()> {
    // A committed/sealed window is immutable at the central receiver. Writers and
    // sealing share SQLite's writer lock, so a late transaction advances safely.
    let sealed: Option<i64> = conn.query_row(
        "SELECT max(window_start) FROM managed_telemetry_reports",
        [],
        |row| row.get(0),
    )?;
    let mut record = record.clone();
    if let Some(sealed) = sealed {
        record.observed_at = record.observed_at.max(sealed.saturating_add(60));
    }
    conn.execute(
        "INSERT INTO managed_telemetry(id,build_id,operation,observed_at,window_start,record_json)
        VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(id) DO NOTHING",
        params![
            record.id,
            record.build_id,
            record.operation,
            record.observed_at,
            record.observed_at - record.observed_at.rem_euclid(60),
            json!(record).to_string()
        ],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)] // One observation retains its owning transition identity.
fn record(
    conn: &Connection,
    build: &Build,
    operation: &str,
    identity: &str,
    attempt: u32,
    started_at: i64,
    finished_at: i64,
    outcome: &str,
    diagnostics: Option<&Diagnostic>,
    timings: &Timings,
) {
    let event = Record {
        id: hex::encode(Sha256::digest(format!(
            "{}\0{operation}\0{identity}",
            build.id
        ))),
        build_id: build.id.clone(),
        tenant: build.source.tenant_id.clone(),
        project: build.source.project_id.clone(),
        source_revision: build.source.commit_sha.clone(),
        release: super::release(),
        track: super::track(),
        operation: operation.into(),
        attempt,
        observed_at: timestamp(),
        started_at,
        duration_ms: finished_at.saturating_sub(started_at).max(0) as f64 * 1000.0,
        outcome: outcome.into(),
        diagnostics: diagnostics.map(Diagnostic::sanitized),
        timings: timings.clone(),
    };
    if insert(conn, &event).is_err() {
        eprintln!("Releases semantic telemetry could not be retained");
    }
}

pub(crate) fn queued(conn: &Connection, build: &Build, phase: &str) {
    let now = timestamp();
    record(
        conn,
        build,
        &format!("{phase}.queued"),
        "queued",
        0,
        now,
        now,
        "success",
        None,
        &Timings::new(),
    );
}

fn latest_admission(conn: &Connection, build: &Build, phase: &str) -> Option<(u32, i64)> {
    conn.query_row(
        "SELECT json_extract(record_json,'$.attempt'),json_extract(record_json,'$.started_at') FROM managed_telemetry
        WHERE build_id=?1 AND operation=?2 ORDER BY rowid DESC LIMIT 1",
        params![build.id, format!("{phase}.admission")],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .ok()
    .flatten()
}

pub(crate) fn admitted(conn: &Connection, build: &Build, phase: &str, identity: &str, now: i64) {
    let prior = latest_admission(conn, build, phase);
    if let Some((attempt, started)) = prior {
        let finished: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM managed_telemetry WHERE build_id=?1 AND operation=?2 AND json_extract(record_json,'$.attempt')=?3)",
            params![build.id, phase, attempt], |row| row.get(0)).unwrap_or(false);
        if !finished {
            let error = Diagnostic {
                code: "lease_expired".into(),
                error_type: "release_lease".into(),
                message: "Release execution lease expired before completion".into(),
                source_file: None,
                source_line: None,
                cause: None,
            };
            record(
                conn,
                build,
                &format!("{phase}.recovery"),
                &format!("attempt-{attempt}"),
                attempt,
                started,
                now,
                "platform_error",
                Some(&error),
                &Timings::new(),
            );
        }
    }
    let attempt = prior.map_or(1, |(n, _)| n.saturating_add(1));
    let queued = if prior.is_some() {
        conn.query_row(
            "SELECT max(CAST(json_extract(record_json,'$.started_at') + json_extract(record_json,'$.duration_ms') / 1000 AS INTEGER)) FROM managed_telemetry WHERE build_id=?1 AND operation=?2",
            params![build.id, phase],
            |row| row.get::<_, Option<i64>>(0),
        )
        .ok()
        .flatten()
    } else if phase == "build" {
        build.queued_at
    } else {
        build.finished_at
    };
    if let Some(queued) = queued {
        record(
            conn,
            build,
            &format!("{phase}.queue"),
            identity,
            attempt,
            queued,
            now,
            "success",
            None,
            &Timings::new(),
        );
    }
    record(
        conn,
        build,
        &format!("{phase}.admission"),
        identity,
        attempt,
        now,
        now,
        "success",
        None,
        &Timings::new(),
    );
}

#[allow(clippy::too_many_arguments)] // The committed result has a fixed phase and attempt context.
pub(crate) fn completed(
    conn: &Connection,
    build: &Build,
    phase: &str,
    identity: &str,
    failed: bool,
    diagnostics: Option<&Diagnostic>,
    timings: &Timings,
    now: i64,
) {
    let (attempt, started) =
        latest_admission(conn, build, phase).unwrap_or((0, build.started_at.unwrap_or(now)));
    let fallback = Diagnostic {
        code: "execution_failed".into(),
        error_type: "release_execution".into(),
        message: format!("Managed {phase} failed"),
        source_file: None,
        source_line: None,
        cause: None,
    };
    let diagnostics = if failed {
        Some(diagnostics.unwrap_or(&fallback))
    } else {
        None
    };
    record(
        conn,
        build,
        phase,
        identity,
        attempt,
        started,
        now,
        if failed { "platform_error" } else { "success" },
        diagnostics,
        timings,
    );
}

pub(crate) fn build_completed(
    conn: &Connection,
    build: &Build,
    outcome: &Outcome,
    diagnostics: Option<&Diagnostic>,
    timings: &Timings,
    now: i64,
) {
    let fallback = match outcome {
        Outcome::Failed { code } => Some(Diagnostic {
            code: code.clone(),
            error_type: "release_execution".into(),
            message: "Managed build failed".into(),
            source_file: None,
            source_line: None,
            cause: None,
        }),
        _ => None,
    };
    completed(
        conn,
        build,
        "build",
        "complete",
        matches!(outcome, Outcome::Failed { .. }),
        diagnostics.or(fallback.as_ref()),
        timings,
        now,
    );
}

fn controller(
    conn: &Connection,
    build: &Build,
    input: &ControllerObservation,
) -> Result<(), Box<dyn Error>> {
    if !input.valid() {
        return Err("invalid release observation".into());
    }
    let now = timestamp();
    let operation = format!("{}.controller", input.phase);
    let mut event = Record {
        id: uuid::Uuid::parse_str(&input.operation_id)?.to_string(),
        build_id: build.id.clone(),
        tenant: build.source.tenant_id.clone(),
        project: build.source.project_id.clone(),
        source_revision: build.source.commit_sha.clone(),
        release: super::release(),
        track: super::track(),
        operation,
        attempt: input.attempt,
        observed_at: now,
        started_at: now,
        duration_ms: input
            .timings
            .get("total_seconds")
            .and_then(serde_json::Number::as_f64)
            .unwrap_or(0.0)
            * 1000.0,
        outcome: if input.outcome == "error" {
            "platform_error".into()
        } else {
            "success".into()
        },
        diagnostics: (input.outcome == "error").then(|| {
            input
                .diagnostics
                .as_ref()
                .map(Diagnostic::sanitized)
                .unwrap_or_else(|| Diagnostic {
                    code: "controller_failed".into(),
                    error_type: "release_controller".into(),
                    message: "Release controller operation failed".into(),
                    source_file: None,
                    source_line: None,
                    cause: None,
                })
        }),
        timings: input.timings.clone(),
    };
    let previous: Option<String> = conn
        .query_row(
            "SELECT record_json FROM managed_telemetry WHERE id=?1",
            [&event.id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(previous) = previous {
        let prior: Record = serde_json::from_str(&previous)?;
        event.observed_at = prior.observed_at;
        event.started_at = prior.started_at;
        event.release.clone_from(&prior.release);
        event.track.clone_from(&prior.track);
        if json!(event) != json!(prior) {
            return Err(Box::new(ObservationConflict));
        }
        return Ok(());
    }
    insert(conn, &event)?;
    Ok(())
}

pub(super) fn attributes(event: &Record) -> Vec<Value> {
    vec![
        json!({"key":"release.build_id","value":{"stringValue":event.build_id}}),
        json!({"key":"release.operation_id","value":{"stringValue":event.id}}),
        json!({"key":"release.attempt","value":{"intValue":event.attempt.to_string()}}),
        json!({"key":"source.revision","value":{"stringValue":event.source_revision}}),
    ]
}

impl crate::store::Store {
    pub fn record_controller_observation(
        &self,
        build: &Build,
        input: &ControllerObservation,
    ) -> Result<(), Box<dyn Error>> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        controller(&tx, build, input)?;
        tx.commit()?;
        Ok(())
    }
}
