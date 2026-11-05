//! Reuse the GitHub outbox for independently managed, published source builds.
use super::*;
use crate::{
    config::GitHubConfig,
    managed::{Build, Mode},
    source::Provider,
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedMirror {
    pub tenant_id: String,
    pub project_id: String,
    pub github: GitHubConfig,
    pub source_credential_env: String,
}

fn projects(store: &Store, mirrors: &[ManagedMirror]) -> Result<Config> {
    let mut projects = Vec::new();
    let mut scopes = std::collections::BTreeSet::new();
    for mirror in mirrors {
        if !scopes.insert((&mirror.tenant_id, &mirror.project_id)) {
            return Err("duplicate managed source mirror".into());
        }
        mirror.github.validate()?;
        let project = store
            .managed_project(&mirror.tenant_id, &mirror.project_id)?
            .ok_or("managed source mirror has no registered project")?;
        project.source.validate()?;
        let mut writer = project.source.clone();
        writer.credential_env = Some(mirror.source_credential_env.clone());
        writer.credential_broker = None;
        writer.validate()?;
        if mirror.github.enabled && std::env::var(&mirror.source_credential_env).is_err() {
            return Err("source mirror write credential is unavailable".into());
        }
        if !matches!(project.source.provider, Provider::OurGit) {
            return Err("managed source mirror requires an Our Git source".into());
        }
        // The existing transport uses only these source fields. No deployment
        // target is constructed or invoked by source synchronization.
        projects.push(ProjectConfig {
            tenant_id: mirror.tenant_id.clone(),
            project_id: mirror.project_id.clone(),
            git_remote: project.source.remote,
            github: Some(mirror.github.clone()),
            atomic_git_http: true,
            git_bearer_token_env: Some(mirror.source_credential_env.clone()),
            main_branch: project.source.branch,
            required_checks: Vec::new(),
            allowed_image_prefix: String::new(),
            cloud_run: Default::default(),
            docker_compose: None,
            native_process: None,
        });
    }
    Ok(Config { projects })
}

pub fn configure_managed(store: &Store, mirrors: &[ManagedMirror]) -> Result<()> {
    configure(store, &projects(store, mirrors)?)
}

fn enqueue_published(store: &Store, config: &Config) -> Result<()> {
    for project in &config.projects {
        if !project.github.as_ref().is_some_and(|github| github.enabled) {
            continue;
        }
        let selected = store
            .managed_project(&project.tenant_id, &project.project_id)?
            .ok_or("managed source project disappeared")?;
        if !matches!(selected.mode, Mode::Publish | Mode::Deploy) {
            continue;
        }
        let mut statement = store.conn.prepare(
            "SELECT DISTINCT b.record_json FROM managed_builds b JOIN managed_publications p
             ON p.tenant_id=b.tenant_id AND p.project_id=b.project_id
             AND json_extract(p.record_json,'$.build_id')=b.id
             WHERE b.tenant_id=?1 AND b.project_id=?2
             AND json_extract(b.record_json,'$.state')='succeeded'
             AND json_extract(p.record_json,'$.state')='succeeded'",
        )?;
        let rows = statement.query_map(params![project.tenant_id, project.project_id], |r| {
            r.get::<_, String>(0)
        })?;
        for row in rows {
            let build: Build = serde_json::from_str(&row?)?;
            if selected.accepts_build(&build) {
                store.conn.execute(
                    "INSERT OR IGNORE INTO github_publications(tenant,project,id,sha) VALUES(?1,?2,?3,?4)",
                    params![project.tenant_id, project.project_id, build.id, build.source.commit_sha],
                )?;
            }
        }
    }
    Ok(())
}

/// Source approval is sufficient for source export, including source-only projects.
/// Build and artifact publication remain independent consumers of the same revision.
fn enqueue_source_approved(store: &Store, config: &Config) -> Result<()> {
    for project in &config.projects {
        if !project.github.as_ref().is_some_and(|github| github.enabled) {
            continue;
        }
        let selected = store
            .managed_project(&project.tenant_id, &project.project_id)?
            .ok_or("managed source project disappeared")?;
        // Independently configured hosts retain their publication-based contract.
        // Only the explicit Studio approval endpoint authorizes this source path.
        if !matches!(
            selected.source.credential_broker,
            Some(crate::source::CredentialBroker::Studio)
        ) {
            continue;
        }
        // Only the ref advertisement is polled once its tree is retained. Pending
        // review still rechecks Source without downloading every blob again.
        let directory = tempfile::tempdir()?;
        let branch = format!("refs/heads/{}", selected.source.branch);
        let advertised = heads(
            directory.path(),
            &project.git_remote,
            project.git_bearer_token_env.as_deref(),
            &[&branch],
        )?;
        let Some((_, commit)) = advertised.into_iter().find(|(name, _)| name == &branch) else {
            continue;
        };
        use rusqlite::OptionalExtension;
        let retained: Option<String> = store.conn.query_row(
            "SELECT record_json FROM source_revisions WHERE tenant_id=?1 AND project_id=?2 AND json_extract(record_json,'$.repository_id')=?3 AND json_extract(record_json,'$.branch_ref')=?4 AND json_extract(record_json,'$.commit_sha')=?5 LIMIT 1",
            params![project.tenant_id, project.project_id, selected.source.repository_id, branch, commit],
            |row| row.get(0),
        ).optional()?;
        let revision: crate::source::MergedRevision = match retained {
            Some(value) => serde_json::from_str(&value)?,
            None => selected.source.observe()?.revision,
        };
        let id = store.record_source(&revision)?;
        if !selected.source.permits_revision(store, &revision)? {
            continue;
        }
        store.conn.execute(
            "INSERT OR IGNORE INTO github_publications(tenant,project,id,sha) VALUES(?1,?2,?3,?4)",
            params![
                project.tenant_id,
                project.project_id,
                id,
                revision.commit_sha
            ],
        )?;
    }
    Ok(())
}

pub fn tick_managed(store: &Store, mirrors: &[ManagedMirror]) -> Result<()> {
    let config = projects(store, mirrors)?;
    enqueue_source_approved(store, &config)?;
    enqueue_published(store, &config)?;
    tick(store, &config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn brokered_source_keeps_a_separate_mirror_writer() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path().join("releases.db")).unwrap();
        let selected: crate::managed::Project = serde_json::from_value(json!({
            "source":{"provider":"our_git","tenant_id":"tenant","project_id":"project","repository_id":"repo","remote":"https://source.example.test/team/repo.git","branch":"main","credential_broker":"studio"},
            "mode":"disabled","revision":1,"recipe":"release.json","platform":"linux/amd64","required_checks":["test"]
        })).unwrap();
        store.configure_project(&selected).unwrap();
        let mirror = ManagedMirror {
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            source_credential_env: "SOURCE_WRITER".into(),
            github: GitHubConfig {
                repository: "team/repo".into(),
                base_branch: "main".into(),
                credential_env: "GITHUB_TOKEN".into(),
                enabled: false,
            },
        };
        let config = projects(&store, &[mirror]).unwrap();
        assert_eq!(
            config.projects[0].git_bearer_token_env.as_deref(),
            Some("SOURCE_WRITER")
        );
        assert!(
            store
                .managed_project("tenant", "project")
                .unwrap()
                .unwrap()
                .source
                .credential_broker
                .is_some()
        );
    }

    #[test]
    fn only_current_published_builds_enter_the_existing_outbox() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path().join("releases.db")).unwrap();
        let selected: crate::managed::Project = serde_json::from_value(json!({
            "source":{"provider":"our_git","tenant_id":"tenant","project_id":"project","repository_id":"repo","remote":"https://source.example.test/team/repo.git","branch":"main","credential_env":"SOURCE_TOKEN"},
            "mode":"publish","revision":1,"recipe":"release.json","platform":"linux/amd64","required_checks":["test"]
        })).unwrap();
        store.configure_project(&selected).unwrap();
        let source = json!({"schema_version":1,"tenant_id":"tenant","project_id":"project","repository_id":"repo","branch_ref":"refs/heads/main","commit_sha":"a".repeat(40),"tree_sha":"b".repeat(40)});
        let build: Build = serde_json::from_value(json!({"schema_version":1,"id":"c".repeat(64),"source_id":"d".repeat(64),"source":source,"configuration":{"mode":"publish","revision":1,"repository_id":"repo","branch":"main","recipe":"release.json","recipe_sha256":"e".repeat(64),"platform":"linux/amd64","required_checks":["test"]},"state":"succeeded"})).unwrap();
        store
            .conn
            .execute(
                "INSERT INTO managed_builds VALUES(?1,'tenant','project',?2)",
                params![build.id, serde_json::to_string(&build).unwrap()],
            )
            .unwrap();
        let config = Config {
            projects: vec![ProjectConfig {
                tenant_id: "tenant".into(),
                project_id: "project".into(),
                git_remote: selected.source.remote.clone(),
                github: Some(GitHubConfig {
                    repository: "team/repo".into(),
                    base_branch: "main".into(),
                    credential_env: "GITHUB_TOKEN".into(),
                    enabled: true,
                }),
                atomic_git_http: true,
                git_bearer_token_env: Some("SOURCE_TOKEN".into()),
                main_branch: "main".into(),
                required_checks: vec![],
                allowed_image_prefix: String::new(),
                cloud_run: Default::default(),
                docker_compose: None,
                native_process: None,
            }],
        };
        enqueue_published(&store, &config).unwrap();
        let count = || {
            store
                .conn
                .query_row("SELECT COUNT(*) FROM github_publications", [], |r| {
                    r.get::<_, u32>(0)
                })
                .unwrap()
        };
        assert_eq!(count(), 0);
        store
            .conn
            .execute(
                "INSERT INTO managed_publications VALUES('publication','tenant','project',?1)",
                params![json!({"build_id":build.id,"state":"failed"}).to_string()],
            )
            .unwrap();
        enqueue_published(&store, &config).unwrap();
        assert_eq!(count(), 0);
        store
            .conn
            .execute(
                "UPDATE managed_publications SET record_json=?1",
                params![json!({"build_id":build.id,"state":"succeeded"}).to_string()],
            )
            .unwrap();
        enqueue_published(&store, &config).unwrap();
        enqueue_published(&store, &config).unwrap();
        assert_eq!(count(), 1);
        store
            .conn
            .execute("DELETE FROM github_publications", [])
            .unwrap();
        let mut changed = selected;
        changed.revision = 2;
        store.configure_project(&changed).unwrap();
        enqueue_published(&store, &config).unwrap();
        assert_eq!(count(), 0);
    }
}
