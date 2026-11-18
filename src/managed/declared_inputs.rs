//! Source inputs that a recipe declares. The build's own source names the other
//! repository and the file that holds its commit (a lock file or a pin file).
//! Releases finds the enrolled project of that repository and checks the commit
//! there, so a dependency bump is one change in one repository and no project
//! setting names a commit.
use super::{Mode, Project};
use crate::{
    source::{MergedRevision, Snapshot, repository_name, valid_repository_url},
    store::Store,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
    path::{Component, Path},
    sync::LazyLock,
};

/// Lock files of large workspaces pass 64 KiB; the agent's Cargo lock is 166 KiB.
const MAX_PIN_BYTES: u64 = 8 * 1024 * 1024;

/// One input a recipe declares under `source_inputs`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DeclaredInput {
    /// The HTTPS URL by which this source names the other repository.
    repository: String,
    /// A lock file that pins the repository as `<url>#<commit>`, as Cargo, uv,
    /// npm, pnpm, Yarn and Bun write a Git dependency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lock: Option<String>,
    /// A JSON file that holds the commit at the JSON Pointer `pointer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pointer: Option<String>,
}

/// Why a declared input cannot be built at this source commit. The text is for
/// a person: it names the input, the commit and the next step, and it never
/// carries an upstream error.
#[derive(Debug)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for Refused {}

fn refused(message: String) -> Box<dyn Error> {
    Box::new(Refused(message))
}

/// A build that waits because a declared input was refused.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Hold {
    /// Unix seconds of the first refusal with this reason.
    pub since: i64,
    /// The project's own source commit that is not built.
    pub source_commit: String,
    pub reason: String,
}

fn source_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && !path.chars().any(char::is_control)
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(name) if name != ".git"))
}

pub(super) fn validate(inputs: &BTreeMap<String, DeclaredInput>) -> Result<(), Box<dyn Error>> {
    if inputs.len() > 16 {
        return Err("too many declared source inputs".into());
    }
    for (name, input) in inputs {
        let located = match (&input.lock, &input.file, &input.pointer) {
            (Some(lock), None, None) => source_path(lock),
            (None, Some(file), Some(pointer)) => {
                source_path(file) && pointer.starts_with('/') && pointer.len() <= 256
            }
            _ => false,
        };
        if name.is_empty()
            || name.len() > 64
            || name == "source"
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || !valid_repository_url(&input.repository)
            || !located
        {
            return Err(
                "a declared source input needs a name, an HTTPS repository, and a lock or a file with a pointer"
                    .into(),
            );
        }
    }
    Ok(())
}

/// The declarations of a recipe read as plain JSON, as reconciliation reads it.
pub(super) fn declared(
    recipe: &serde_json::Value,
) -> Result<BTreeMap<String, DeclaredInput>, Box<dyn Error>> {
    let Some(value) = recipe.get("source_inputs") else {
        return Ok(BTreeMap::new());
    };
    let inputs: BTreeMap<String, DeclaredInput> = serde_json::from_value(value.clone())?;
    validate(&inputs)?;
    Ok(inputs)
}

/// Every commit a lock file pins for `repository`. Lock formats write a Git
/// dependency as its URL, an optional query, then `#` and the full commit.
fn locked_commits(lock: &str, repository: &str) -> BTreeSet<String> {
    static PIN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r#"(https://[^\s"'#?<>]+)(?:\?[^\s"'#<>]*)?#(?:commit=)?([0-9a-f]{64}|[0-9a-f]{40})\b"#,
        )
        .expect("the lock pin pattern is valid")
    });
    let wanted = repository_name(repository);
    PIN.captures_iter(lock)
        .filter(|found| repository_name(&found[1]) == wanted)
        .map(|found| found[2].to_owned())
        .collect()
}

impl DeclaredInput {
    fn path(&self) -> &str {
        self.lock.as_deref().or(self.file.as_deref()).unwrap_or("")
    }

    /// The commit this source names for the input, read at the build's commit.
    fn commit(&self, name: &str, snapshot: &Snapshot) -> Result<String, Box<dyn Error>> {
        let path = self.path();
        let repository = &self.repository;
        let bytes = snapshot.bounded_file(path, MAX_PIN_BYTES).map_err(|_| {
            refused(format!(
                "Source input `{name}` reads `{path}`, and this commit has no such file of at most 8 MiB. Correct the path in the recipe."
            ))
        })?;
        if let Some(pointer) = &self.pointer {
            let commit = serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|pins| pins.pointer(pointer)?.as_str().map(str::to_owned))
                .filter(|commit| crate::git::valid_sha(commit))
                .filter(|commit| commit.bytes().all(|b| !b.is_ascii_uppercase()));
            return commit.ok_or_else(|| {
                refused(format!(
                    "Source input `{name}` reads `{path}`, and it has no full commit at `{pointer}`. Write the commit of {repository} there."
                ))
            });
        }
        let commits = locked_commits(&String::from_utf8_lossy(&bytes), repository);
        let mut found = commits.iter();
        match (found.next(), found.next()) {
            (Some(commit), None) => Ok(commit.clone()),
            (None, _) => Err(refused(format!(
                "Source input `{name}` reads `{path}`, and it pins no commit of {repository}. Pin that dependency to a full commit."
            ))),
            _ => Err(refused(format!(
                "Source input `{name}` reads `{path}`, and it pins more than one commit of {repository}: {}. Use one commit for every package from it.",
                commits
                    .iter()
                    .map(|c| &c[..12])
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }
}

impl Project {
    /// Resolve each input the recipe declares, at this project's source commit.
    pub(super) fn declared_source_inputs(
        &self,
        store: &Store,
        snapshot: &Snapshot,
        declared: &BTreeMap<String, DeclaredInput>,
    ) -> Result<BTreeMap<String, MergedRevision>, Box<dyn Error>> {
        let tenant = &self.source.tenant_id;
        let mut inputs = BTreeMap::new();
        for (name, input) in declared {
            let repository = &input.repository;
            let commit = input.commit(name, snapshot)?;
            let provider = store.project_of_repository(tenant, repository)?.ok_or_else(|| {
                refused(format!(
                    "Source input `{name}` names {repository}, and no enabled project of this tenant has that repository. Enroll the repository, or add this URL to the aliases of its project."
                ))
            })?;
            let source = &provider.source;
            let branch = format!("refs/heads/{}", source.branch);
            let revision = match store.recorded_revision(source, &commit)? {
                Some(revision) => revision,
                None => source
                    .revision_on_branch(&commit, store.cache_dir("sources").as_deref())?
                    .ok_or_else(|| {
                        refused(format!(
                            "Source input `{name}` names commit {commit} of {repository}, and that commit is not on {branch} of project `{}`. Merge the commit there, or name a commit that is there.",
                            source.project_id
                        ))
                    })?,
            };
            if !source.permits_revision(store, &revision)? {
                return Err(refused(format!(
                    "Source input `{name}` names commit {commit} of {repository}, and the source approval of project `{}` does not accept it. Name an approved commit.",
                    source.project_id
                )));
            }
            store.record_source(&revision)?;
            inputs.insert(name.clone(), revision);
        }
        Ok(inputs)
    }
}

pub(super) fn schema(connection: &rusqlite::Connection) -> Result<(), Box<dyn Error>> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS managed_reconcile_holds (
        tenant_id TEXT NOT NULL, project_id TEXT NOT NULL, since INTEGER NOT NULL,
        source_commit TEXT NOT NULL, reason TEXT NOT NULL,
        PRIMARY KEY(tenant_id,project_id)
    );",
    )?;
    Ok(())
}

impl Store {
    /// The enabled project of this tenant whose repository source code names
    /// `repository`: by its remote, or by an alias the operator recorded.
    /// Projects of one repository and branch are equal here; the first by
    /// identifier is used, so every build names the same one.
    fn project_of_repository(
        &self,
        tenant: &str,
        repository: &str,
    ) -> Result<Option<Project>, Box<dyn Error>> {
        let mut statement = self.conn.prepare(
            "SELECT record_json FROM managed_projects WHERE tenant_id=?1 ORDER BY project_id",
        )?;
        let rows = statement.query_map([tenant], |row| row.get::<_, String>(0))?;
        let mut found: Option<Project> = None;
        for row in rows {
            let project: Project = serde_json::from_str(&row?)?;
            if project.mode == Mode::Disabled || !project.source.names(repository) {
                continue;
            }
            match &found {
                None => found = Some(project),
                Some(first)
                    if first.source.repository_id != project.source.repository_id
                        || first.source.branch != project.source.branch =>
                {
                    return Err(refused(format!(
                        "Projects `{}` and `{}` both answer to {repository} with different repositories or branches. Keep that URL on one repository and branch.",
                        first.source.project_id, project.source.project_id
                    )));
                }
                Some(_) => {}
            }
        }
        Ok(found)
    }

    /// Whether the project that supplies a declared input is still enrolled,
    /// enabled, and on the repository and branch the build froze.
    pub(super) fn supplies(&self, revision: &MergedRevision) -> Result<bool, Box<dyn Error>> {
        Ok(self
            .managed_project(&revision.tenant_id, &revision.project_id)?
            .is_some_and(|project| {
                project.mode != Mode::Disabled
                    && project.source.repository_id == revision.repository_id
                    && format!("refs/heads/{}", project.source.branch) == revision.branch_ref
            }))
    }

    /// Record why this project's newest source commit is not built, and say so
    /// once in the service log when the reason is new.
    pub(super) fn hold_reconciliation(
        &self,
        project: &Project,
        source_commit: &str,
        reason: &str,
    ) -> Result<(), Box<dyn Error>> {
        let (tenant, id) = (&project.source.tenant_id, &project.source.project_id);
        let current = self.reconciliation_hold(tenant, id)?;
        if current
            .as_ref()
            .is_some_and(|hold| hold.source_commit == source_commit && hold.reason == reason)
        {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO managed_reconcile_holds(tenant_id,project_id,since,source_commit,reason) VALUES(?1,?2,?3,?4,?5)
             ON CONFLICT(tenant_id,project_id) DO UPDATE SET since=excluded.since,source_commit=excluded.source_commit,reason=excluded.reason",
            params![tenant, id, chrono::Utc::now().timestamp(), source_commit, reason],
        )?;
        eprintln!("managed build of {tenant}/{id} at {source_commit} is held: {reason}");
        Ok(())
    }

    pub(super) fn release_reconciliation(&self, project: &Project) -> Result<(), Box<dyn Error>> {
        let (tenant, id) = (&project.source.tenant_id, &project.source.project_id);
        if self.conn.execute(
            "DELETE FROM managed_reconcile_holds WHERE tenant_id=?1 AND project_id=?2",
            params![tenant, id],
        )? > 0
        {
            eprintln!("managed build of {tenant}/{id} is no longer held");
        }
        Ok(())
    }

    /// The refusal that keeps this project's newest source commit from a build.
    pub fn reconciliation_hold(
        &self,
        tenant: &str,
        project: &str,
    ) -> Result<Option<Hold>, Box<dyn Error>> {
        Ok(self
            .conn
            .query_row(
                "SELECT since,source_commit,reason FROM managed_reconcile_holds WHERE tenant_id=?1 AND project_id=?2",
                params![tenant, project],
                |row| {
                    Ok(Hold {
                        since: row.get(0)?,
                        source_commit: row.get(1)?,
                        reason: row.get(2)?,
                    })
                },
            )
            .optional()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADAM: &str = "https://github.com/gethamster/adam.git";
    const A: &str = "ceb7daaed35a3e1d4d524a0cfa5a55a6f9f945bc";
    const B: &str = "e80e0f1166650f0d1cbb4a7b56a1c2d3e4f5a6b7";

    #[test]
    fn lock_formats_pin_one_repository_by_url_and_commit() {
        let cargo = format!(
            "[[package]]\nname = \"adam\"\nsource = \"git+{ADAM}?rev={A}#{A}\"\n\n[[package]]\nname = \"other\"\nsource = \"git+https://github.com/else/where.git?rev={B}#{B}\"\n"
        );
        assert_eq!(locked_commits(&cargo, ADAM), BTreeSet::from([A.to_owned()]));
        // The recipe and the lock may differ in the `.git` suffix.
        assert_eq!(
            locked_commits(&cargo, "https://github.com/gethamster/adam"),
            BTreeSet::from([A.to_owned()])
        );
        let npm = format!("\"resolved\": \"git+https://github.com/gethamster/adam.git#{A}\"");
        let yarn =
            format!("resolution: \"adam@https://github.com/gethamster/adam.git#commit={A}\"");
        let uv =
            format!("source = {{ git = \"https://github.com/gethamster/adam?rev=main#{A}\" }}");
        for lock in [npm, yarn, uv] {
            assert_eq!(locked_commits(&lock, ADAM), BTreeSet::from([A.to_owned()]));
        }
        // A short or longer hash is not a full commit, and another repository is not this one.
        assert!(locked_commits(&format!("{ADAM}#{}", &A[..12]), ADAM).is_empty());
        assert!(locked_commits(&format!("{ADAM}#{A}0"), ADAM).is_empty());
        assert!(
            locked_commits(
                &format!("https://github.com/gethamster/adam-tools.git#{A}"),
                ADAM
            )
            .is_empty()
        );
        assert_eq!(
            locked_commits(&format!("{ADAM}#{A}\n{ADAM}?rev=x#{B}"), ADAM).len(),
            2
        );
    }

    #[test]
    fn a_declaration_names_a_repository_and_one_place_for_its_commit() {
        let parse =
            |value: serde_json::Value| declared(&serde_json::json!({"source_inputs": value}));
        assert!(
            parse(
                serde_json::json!({"sdk": {"repository": ADAM, "lock": "apps/agent/Cargo.lock"}})
            )
            .is_ok()
        );
        assert!(
            parse(serde_json::json!({"sre": {"repository": ADAM, "file": "pins.json", "pointer": "/sre/commit"}}))
                .is_ok()
        );
        for invalid in [
            serde_json::json!({"sdk": {"repository": ADAM}}),
            serde_json::json!({"sdk": {"repository": ADAM, "lock": "a.lock", "file": "b.json", "pointer": "/c"}}),
            serde_json::json!({"sdk": {"repository": ADAM, "file": "b.json"}}),
            serde_json::json!({"sdk": {"repository": ADAM, "lock": "../a.lock"}}),
            serde_json::json!({"sdk": {"repository": "https://token@github.com/a/b.git", "lock": "a.lock"}}),
            serde_json::json!({"sdk": {"repository": "git@github.com:a/b.git", "lock": "a.lock"}}),
            serde_json::json!({"source": {"repository": ADAM, "lock": "a.lock"}}),
            serde_json::json!({"SDK": {"repository": ADAM, "lock": "a.lock"}}),
            serde_json::json!({"sdk": {"repository": ADAM, "lock": "a.lock", "commit": A}}),
        ] {
            assert!(parse(invalid.clone()).is_err(), "{invalid}");
        }
        assert!(declared(&serde_json::json!({})).unwrap().is_empty());
    }
}
