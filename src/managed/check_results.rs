//! Release check results, kept on the build they checked (`releases-check-results`).
//!
//! A release check installs or runs a build for one deployment target and says how it went.
//! Its result is one record per build and deployment target, level 1 of
//! `contracts/v1/release-check-result.schema.json` (oss-system), and the build read returns a
//! build's records as `check_results`. What a check sends is level 1 of
//! `contracts/v1/release-check-report.schema.json` there. A later run on the same build and target updates that
//! record and raises `runs`: a rerun, never a second verdict. A check names each run
//! (`run_id`), so sending one run's result again counts once. A late `running` does not replace
//! its own run's verdict, and a report of a run the record has moved past changes nothing.
//! Reports carry no order, so Releases knows only the runs it has heard from: a run first heard
//! of after a newer one counts as a rerun and replaces it, and when one run sends two verdicts,
//! the one that arrives last stands.
//!
//! A result is a fact about a build, like a controller observation: it changes nothing about
//! the build's outcome, its publication or any hold. The Studio that owns the project reads it
//! with the build and tells the threads whose changes are in it.
use super::Build;
use crate::store::Store;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::error::Error;

/// The longest `step` a result keeps, as the contract bounds it.
const STEP_MAX: usize = 480;
/// The longest deployment target, checker or run name.
const NAME_MAX: usize = 128;

pub(super) fn schema(connection: &Connection) -> Result<(), Box<dyn Error>> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS managed_check_results (
        build_id TEXT NOT NULL, deployment_target TEXT NOT NULL,
        tenant_id TEXT NOT NULL, project_id TEXT NOT NULL,
        status TEXT NOT NULL, step TEXT, runs INTEGER NOT NULL,
        checker TEXT NOT NULL, run_id TEXT NOT NULL, updated_at TEXT NOT NULL,
        PRIMARY KEY(build_id,deployment_target)
    );
    CREATE TABLE IF NOT EXISTS managed_check_runs (
        build_id TEXT NOT NULL, deployment_target TEXT NOT NULL, run_id TEXT NOT NULL,
        PRIMARY KEY(build_id,deployment_target,run_id)
    );",
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Running,
    Passed,
    Failed,
    Held,
}

impl CheckStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Held => "held",
        }
    }
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "running" => Self::Running,
            "passed" => Self::Passed,
            "failed" => Self::Failed,
            "held" => Self::Held,
            _ => return None,
        })
    }
}

/// What a release check sends for one run on one build and deployment target.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CheckReport {
    /// The level of `contracts/v1/release-check-report.schema.json` the check speaks: 1.
    pub schema_version: u32,
    /// The run this report is of. The same `run_id` again updates that run; another one is a
    /// rerun.
    pub run_id: String,
    pub status: CheckStatus,
    /// The failing or holding step. Needed with `failed` and `held`, absent otherwise.
    #[serde(default)]
    pub step: Option<String>,
    /// The check that wrote it, for example a release check host; not a credential.
    pub checker: String,
}

fn name(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= NAME_MAX && !value.chars().any(char::is_control)
}

/// Whether `target` can name a deployment target in a route.
pub fn valid_target(target: &str) -> bool {
    name(target) && !target.contains('/')
}

impl CheckReport {
    /// Whether the report is one a record can be made from.
    pub fn valid(&self) -> bool {
        let step = self.step.as_deref().map(str::trim).unwrap_or_default();
        let stepped = !step.is_empty()
            && step.chars().count() <= STEP_MAX
            && !step.chars().any(char::is_control);
        self.schema_version == 1
            && name(&self.run_id)
            && name(&self.checker)
            && match self.status {
                CheckStatus::Failed | CheckStatus::Held => stepped,
                CheckStatus::Running | CheckStatus::Passed => step.is_empty(),
            }
    }
}

/// One record per build and deployment target: level 1 of the contract, field for field.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CheckResult {
    pub schema_version: u32,
    pub tenant_id: String,
    pub project_id: String,
    pub build_id: String,
    pub deployment_target: String,
    pub status: CheckStatus,
    pub step: Option<String>,
    pub runs: u32,
    pub checker: String,
    pub updated_at: String,
}

type Row = (
    String,
    String,
    String,
    String,
    Option<String>,
    u32,
    String,
    String,
);
const COLUMNS: &str =
    "tenant_id,project_id,build_id,deployment_target,step,runs,checker,updated_at,status";

fn result(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Row, String)> {
    Ok((
        (
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get(6)?,
            row.get(7)?,
        ),
        row.get(8)?,
    ))
}

fn record(
    ((tenant_id, project_id, build_id, deployment_target, step, runs, checker, updated_at), status): (
        Row,
        String,
    ),
) -> Result<CheckResult, Box<dyn Error>> {
    Ok(CheckResult {
        schema_version: 1,
        tenant_id,
        project_id,
        build_id,
        deployment_target,
        status: CheckStatus::parse(&status).ok_or("stored check result has an unknown status")?,
        step,
        runs,
        checker,
        updated_at,
    })
}

impl Store {
    /// Records a check's report on `build` of the scope it was read under, for `target`, and
    /// returns the build's one record for that target. The first report makes the record with
    /// `runs` 1. A report of the run the record holds updates it in place. A report of a run
    /// not seen before is a rerun: it replaces the status and step and raises `runs`.
    ///
    /// Reports can arrive again or out of order after an uncertain answer. A `running` report
    /// does not replace its own run's verdict, and a report of a run the record has moved past
    /// changes nothing: the record, and `runs`, stay as they are. Reports carry no order, so a
    /// run first heard of after a newer one counts as a rerun and replaces it, and when one run
    /// sends two verdicts, the one that arrives last stands. Either way the answer is the record
    /// as it stands.
    pub fn record_check_result(
        &self,
        (tenant, project): (&str, &str),
        build: &Build,
        target: &str,
        report: &CheckReport,
    ) -> Result<CheckResult, Box<dyn Error>> {
        if !valid_target(target) || !report.valid() {
            return Err("invalid check result".into());
        }
        let step = report
            .step
            .as_deref()
            .map(str::trim)
            .filter(|step| !step.is_empty());
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let held: Option<(String, String)> = tx
            .query_row(
                "SELECT run_id,status FROM managed_check_results WHERE build_id=?1 AND deployment_target=?2",
                params![build.id, target],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let seen: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM managed_check_runs WHERE build_id=?1 AND deployment_target=?2 AND run_id=?3)",
            params![build.id, target, report.run_id],
            |row| row.get(0),
        )?;
        let update = |runs: &str| {
            tx.execute(
                &format!(
                    "UPDATE managed_check_results SET status=?3,step=?4,checker=?5,run_id=?6,updated_at=?7,runs={runs}
                     WHERE build_id=?1 AND deployment_target=?2"
                ),
                params![
                    build.id,
                    target,
                    report.status.as_str(),
                    step,
                    report.checker,
                    report.run_id,
                    now
                ],
            )
        };
        // A record made before runs were kept holds a run that no list names: list it before
        // it can be replaced, so its late report is known as seen. Opening the database must
        // not write, so this is done here and not in `schema`.
        if let Some((run, _)) = &held {
            tx.execute(
                "INSERT OR IGNORE INTO managed_check_runs(build_id,deployment_target,run_id) VALUES(?1,?2,?3)",
                params![build.id, target, run],
            )?;
        }
        match held {
            None => {
                tx.execute(
                    "INSERT INTO managed_check_results(build_id,deployment_target,tenant_id,project_id,status,step,runs,checker,run_id,updated_at)
                     VALUES(?1,?2,?3,?4,?5,?6,1,?7,?8,?9)",
                    params![
                        build.id,
                        target,
                        tenant,
                        project,
                        report.status.as_str(),
                        step,
                        report.checker,
                        report.run_id,
                        now
                    ],
                )?;
            }
            // The run the record holds: its verdict stands against a late `running`.
            Some((run, status)) if run == report.run_id => {
                if report.status != CheckStatus::Running || status == "running" {
                    update("runs")?;
                }
            }
            // A run the record moved past: its late report changes nothing.
            Some(_) if seen => {}
            // A run not seen before: a rerun.
            Some(_) => {
                update("runs+1")?;
            }
        }
        tx.execute(
            "INSERT OR IGNORE INTO managed_check_runs(build_id,deployment_target,run_id) VALUES(?1,?2,?3)",
            params![build.id, target, report.run_id],
        )?;
        let stored = tx.query_row(
            &format!("SELECT {COLUMNS} FROM managed_check_results WHERE build_id=?1 AND deployment_target=?2"),
            params![build.id, target],
            result,
        )?;
        tx.commit()?;
        record(stored)
    }

    /// The check results of one build, one per deployment target, by target.
    pub fn build_check_results(
        &self,
        tenant: &str,
        project: &str,
        build: &str,
    ) -> Result<Vec<CheckResult>, Box<dyn Error>> {
        let mut query = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM managed_check_results
             WHERE build_id=?1 AND tenant_id=?2 AND project_id=?3 ORDER BY deployment_target LIMIT 100"
        ))?;
        let rows = query.query_map(params![build, tenant, project], result)?;
        rows.map(|row| record(row?)).collect()
    }

    /// One build's result for one deployment target, if a check reported one.
    pub fn check_result(
        &self,
        build: &str,
        target: &str,
    ) -> Result<Option<CheckResult>, Box<dyn Error>> {
        self.conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM managed_check_results WHERE build_id=?1 AND deployment_target=?2"),
                params![build, target],
                result,
            )
            .optional()?
            .map(record)
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::{Configuration, Mode};
    use crate::source::MergedRevision;

    fn store_with_build() -> (tempfile::TempDir, Store, Build) {
        let root = tempfile::tempdir().unwrap();
        let (store, build) = store_with_build_at(root.path());
        (root, store, build)
    }

    fn store_with_build_at(root: &std::path::Path) -> (Store, Build) {
        let store = Store::open(root.join("releases.db")).unwrap();
        let source_id = store
            .record_source(&MergedRevision {
                schema_version: 1,
                tenant_id: "tenant".into(),
                project_id: "project".into(),
                repository_id: "repo".into(),
                branch_ref: "refs/heads/main".into(),
                commit_sha: "a".repeat(40),
                tree_sha: "b".repeat(40),
            })
            .unwrap();
        let build = store
            .enqueue_build(
                "tenant",
                "project",
                &source_id,
                Configuration {
                    preparation: None,
                    mode: Mode::BuildOnly,
                    revision: 1,
                    repository_id: "repo".into(),
                    branch: "main".into(),
                    recipe: "release.json".into(),
                    recipe_sha256: "c".repeat(64),
                    platform: "linux/amd64".into(),
                    required_checks: vec![],
                    environment: String::new(),
                    variables: Default::default(),
                    source_inputs: Default::default(),
                    declared_source_inputs: Default::default(),
                    artifact_inputs: Default::default(),
                    secrets: Default::default(),
                    publication: None,
                    deployment: None,
                },
            )
            .unwrap();
        (store, build)
    }

    fn report(run: &str, status: CheckStatus, step: Option<&str>) -> CheckReport {
        CheckReport {
            schema_version: 1,
            run_id: run.into(),
            status,
            step: step.map(str::to_owned),
            checker: "release-check".into(),
        }
    }

    const TARGET: &str = "standalone-linux-x86_64";
    const SCOPE: (&str, &str) = ("tenant", "project");

    #[test]
    fn a_build_keeps_one_result_per_target_and_a_second_run_is_a_rerun() {
        let (_root, store, build) = store_with_build();
        assert!(
            store
                .build_check_results("tenant", "project", &build.id)
                .unwrap()
                .is_empty()
        );

        // One run: it starts, then fails. One record, one run.
        let running = store
            .record_check_result(
                SCOPE,
                &build,
                TARGET,
                &report("run-1", CheckStatus::Running, None),
            )
            .unwrap();
        assert_eq!(
            (running.status, running.runs, running.step.clone()),
            (CheckStatus::Running, 1, None)
        );
        let failed = store
            .record_check_result(
                SCOPE,
                &build,
                TARGET,
                &report(
                    "run-1",
                    CheckStatus::Failed,
                    Some("native install: first start"),
                ),
            )
            .unwrap();
        assert_eq!(failed.status, CheckStatus::Failed);
        assert_eq!(failed.step.as_deref(), Some("native install: first start"));
        assert_eq!(
            failed.runs, 1,
            "the verdict of a run that reported running is the same run"
        );

        // The same report again, after an uncertain answer, counts once.
        let again = store
            .record_check_result(
                SCOPE,
                &build,
                TARGET,
                &report(
                    "run-1",
                    CheckStatus::Failed,
                    Some("native install: first start"),
                ),
            )
            .unwrap();
        assert_eq!(again.runs, 1);

        // A second run on the same build and target updates the record: a rerun, never a
        // second verdict.
        let rerun = store
            .record_check_result(
                SCOPE,
                &build,
                TARGET,
                &report("run-2", CheckStatus::Running, None),
            )
            .unwrap();
        assert_eq!(
            (rerun.status, rerun.runs, rerun.step.clone()),
            (CheckStatus::Running, 2, None)
        );
        let passed = store
            .record_check_result(
                SCOPE,
                &build,
                TARGET,
                &report("run-2", CheckStatus::Passed, None),
            )
            .unwrap();
        assert_eq!((passed.status, passed.runs), (CheckStatus::Passed, 2));
        let all = store
            .build_check_results("tenant", "project", &build.id)
            .unwrap();
        assert_eq!(
            all,
            std::slice::from_ref(&passed),
            "one record for the target"
        );
        assert_eq!(store.check_result(&build.id, TARGET).unwrap(), Some(passed));

        // Another target has its own record, and the build read lists them by target.
        let held = store
            .record_check_result(
                SCOPE,
                &build,
                "kubernetes-hosted",
                &report(
                    "run-9",
                    CheckStatus::Held,
                    Some("waits for the Standalone result"),
                ),
            )
            .unwrap();
        assert_eq!(held.runs, 1);
        let targets: Vec<String> = store
            .build_check_results("tenant", "project", &build.id)
            .unwrap()
            .into_iter()
            .map(|result| result.deployment_target)
            .collect();
        assert_eq!(targets, ["kubernetes-hosted", TARGET]);
        // Another scope reads nothing of this build.
        assert!(
            store
                .build_check_results("tenant", "other", &build.id)
                .unwrap()
                .is_empty()
        );
    }

    /// Edwin's two sequences: reports that arrive late, after an uncertain answer or out of
    /// order, never undo a newer one.
    #[test]
    fn a_late_report_never_overwrites_a_newer_verdict_or_counts_as_a_run() {
        let (_root, store, build) = store_with_build();
        let send = |run: &str, status, step: Option<&str>| {
            store
                .record_check_result(SCOPE, &build, TARGET, &report(run, status, step))
                .unwrap()
        };
        let step = Some("native install: first start");
        send("run-1", CheckStatus::Running, None);
        let failed = send("run-1", CheckStatus::Failed, step);
        // The run's own `running`, delivered again after its verdict, does not reset it.
        let late_running = send("run-1", CheckStatus::Running, None);
        assert_eq!(late_running, failed, "the verdict stands");
        // A rerun passes.
        send("run-2", CheckStatus::Running, None);
        let passed = send("run-2", CheckStatus::Passed, None);
        assert_eq!((passed.status, passed.runs), (CheckStatus::Passed, 2));
        // A delayed retry of the first run's failure arrives after it: nothing changes, and it
        // is not a third run.
        let late_failed = send("run-1", CheckStatus::Failed, step);
        assert_eq!(late_failed, passed, "the newer run's verdict stands");
        assert_eq!(late_failed.runs, 2);
        let late_running = send("run-1", CheckStatus::Running, None);
        assert_eq!(late_running, passed);
        // The newer run's own `running`, late, does not reset its verdict either.
        assert_eq!(send("run-2", CheckStatus::Running, None), passed);
        assert_eq!(
            store
                .build_check_results("tenant", "project", &build.id)
                .unwrap(),
            std::slice::from_ref(&passed)
        );
        // A run not seen before is still a rerun, and a run can correct its own verdict.
        let third = send("run-3", CheckStatus::Held, Some("waits for a host"));
        assert_eq!((third.status, third.runs), (CheckStatus::Held, 3));
        let corrected = send("run-3", CheckStatus::Failed, Some("host never came up"));
        assert_eq!((corrected.status, corrected.runs), (CheckStatus::Failed, 3));
    }

    /// A record written before Releases kept which runs it has seen holds a run that no list
    /// names. The next report lists it, so its late report after a rerun changes nothing.
    #[test]
    fn a_run_recorded_before_runs_were_kept_is_known_as_seen() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("releases.db");
        let (store, build) = store_with_build_at(root.path());
        store
            .record_check_result(
                SCOPE,
                &build,
                TARGET,
                &report("run-1", CheckStatus::Failed, Some("first start")),
            )
            .unwrap();
        // As the earlier release left it: the record, and no list of runs.
        store
            .conn
            .execute("DELETE FROM managed_check_runs", [])
            .unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        let passed = store
            .record_check_result(
                SCOPE,
                &build,
                TARGET,
                &report("run-2", CheckStatus::Passed, None),
            )
            .unwrap();
        assert_eq!((passed.status, passed.runs), (CheckStatus::Passed, 2));
        let late = store
            .record_check_result(
                SCOPE,
                &build,
                TARGET,
                &report("run-1", CheckStatus::Failed, Some("first start")),
            )
            .unwrap();
        assert_eq!(
            late, passed,
            "the earlier run is known, so its late report changes nothing"
        );
    }

    #[test]
    fn the_record_is_level_one_of_the_contract_field_for_field() {
        let (_root, store, build) = store_with_build();
        let stored = store
            .record_check_result(
                SCOPE,
                &build,
                TARGET,
                &report(
                    "run-1",
                    CheckStatus::Failed,
                    Some("native install: first start"),
                ),
            )
            .unwrap();
        let value = serde_json::to_value(&stored).unwrap();
        let mut fields: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        // The required and only properties of contracts/v1/release-check-result.schema.json.
        assert_eq!(
            fields,
            [
                "build_id",
                "checker",
                "deployment_target",
                "project_id",
                "runs",
                "schema_version",
                "status",
                "step",
                "tenant_id",
                "updated_at"
            ]
        );
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["build_id"], build.id);
        assert_eq!(value["status"], "failed");
        assert_eq!(value["runs"], 1);
        assert!(
            chrono::DateTime::parse_from_rfc3339(value["updated_at"].as_str().unwrap()).is_ok()
        );
        // A passed result has a null step, as the contract says.
        let passed = store
            .record_check_result(
                SCOPE,
                &build,
                TARGET,
                &report("run-2", CheckStatus::Passed, None),
            )
            .unwrap();
        assert!(serde_json::to_value(&passed).unwrap()["step"].is_null());
    }

    #[test]
    fn a_report_that_is_not_level_one_is_refused() {
        assert!(report("run-1", CheckStatus::Running, None).valid());
        assert!(report("run-1", CheckStatus::Passed, Some("  ")).valid());
        assert!(report("run-1", CheckStatus::Failed, Some("first start")).valid());
        // A verdict that failed or holds names its step; a run that passed or still runs has none.
        assert!(!report("run-1", CheckStatus::Failed, None).valid());
        assert!(!report("run-1", CheckStatus::Held, Some(" ")).valid());
        assert!(!report("run-1", CheckStatus::Passed, Some("first start")).valid());
        assert!(!report("run-1", CheckStatus::Running, Some("first start")).valid());
        assert!(!report("", CheckStatus::Running, None).valid());
        // A name of only spaces names nothing.
        assert!(!report("   ", CheckStatus::Running, None).valid());
        let mut blank = report("run-1", CheckStatus::Running, None);
        blank.checker = " \t ".into();
        assert!(!blank.valid());
        assert!(!valid_target("   "));
        assert!(!report(&"r".repeat(129), CheckStatus::Running, None).valid());
        assert!(!report("run-1", CheckStatus::Failed, Some(&"s".repeat(481))).valid());
        let mut other_level = report("run-1", CheckStatus::Running, None);
        other_level.schema_version = 2;
        assert!(!other_level.valid());
        let mut unnamed = report("run-1", CheckStatus::Running, None);
        unnamed.checker = String::new();
        assert!(!unnamed.valid());
        // An unknown field or status is not level 1.
        assert!(serde_json::from_str::<CheckReport>(
            r#"{"schema_version":1,"run_id":"r","status":"running","checker":"c","verdict":"ok"}"#
        )
        .is_err());
        assert!(
            serde_json::from_str::<CheckReport>(
                r#"{"schema_version":1,"run_id":"r","status":"skipped","checker":"c"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<CheckReport>(
                r#"{"schema_version":1,"run_id":"r","status":"passed","step":null,"checker":"c"}"#
            )
            .is_ok()
        );
        assert!(valid_target("standalone-linux-x86_64"));
        assert!(!valid_target(""));
        assert!(!valid_target("a/b"));
        assert!(!valid_target(&"t".repeat(129)));
    }
}
