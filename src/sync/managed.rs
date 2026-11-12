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
    /// Dedicated writer for forward-only imports of the configured GitHub main.
    #[serde(default)]
    pub github_main_credential_env: Option<String>,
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
        let rows = statement
            .query_map(params![project.tenant_id, project.project_id], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // End the read snapshot before writing beside other repository workers.
        drop(statement);
        for row in rows {
            let build: Build = serde_json::from_str(&row)?;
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
        // The configured source admission contract authorizes canonical main.
        // Its public mirror must not wait for an artifact build or publication.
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
            None => {
                selected
                    .source
                    .observe_retained(store.cache_dir("sources").as_deref())?
                    .revision
            }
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

fn tick_mirror(store: &Store, mirror: &ManagedMirror) -> Result<()> {
    let config = projects(store, std::slice::from_ref(mirror))?;
    enqueue_source_approved(store, &config)?;
    enqueue_published(store, &config)?;
    tick(store, &config)?;
    if mirror.github.enabled
        && let Some(writer) = &mirror.github_main_credential_env
    {
        fast_forward_imported_main(store, &config.projects[0], Some(writer))?;
    }
    Ok(())
}

pub fn tick_managed(store: &Store, mirrors: &[ManagedMirror]) -> Result<()> {
    projects(store, mirrors)?;
    // Each repository owns its synchronization lease. Publish its imported main
    // immediately rather than waiting for every other repository's Git transfer.
    let Some(database) = store.conn.path().filter(|path| !path.is_empty()) else {
        for mirror in mirrors {
            tick_mirror(store, mirror)?;
        }
        return Ok(());
    };
    let mut failed = false;
    for batch in mirrors.chunks(4) {
        failed |= std::thread::scope(|scope| {
            let handles: Vec<_> = batch
                .iter()
                .map(|mirror| {
                    scope.spawn(move || {
                        match Store::open(database).and_then(|local| tick_mirror(&local, mirror)) {
                            Ok(()) => false,
                            Err(error) => {
                                eprintln!(
                                    "source mirror {}/{}: {error}",
                                    mirror.tenant_id, mirror.project_id
                                );
                                true
                            }
                        }
                    })
                })
                .collect();
            let mut failed = false;
            for handle in handles {
                failed = handle.join().unwrap_or(true) || failed;
            }
            failed
        });
    }
    if failed {
        return Err("managed source synchronization failed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn source_exports_follow_the_configured_admission_contract() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
            process::Command,
            time::{Duration, Instant},
        };
        if let Ok(root) = std::env::var("SOURCE_EXPORT_TEST_ROOT") {
            let store = Store::open(Path::new(&root).join("releases.db")).unwrap();
            let mut selected: crate::managed::Project = serde_json::from_value(json!({
                "source":{"provider":"our_git","tenant_id":"tenant","project_id":"project","repository_id":"repo","remote":root,"branch":"main","credential_broker":"studio"},
                "mode":"disabled","revision":1,"recipe":"release.json","platform":"linux/amd64","required_checks":["test"]
            })).unwrap();
            store.configure_project(&selected).unwrap();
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
                    git_bearer_token_env: None,
                    main_branch: "main".into(),
                    required_checks: vec![],
                    allowed_image_prefix: String::new(),
                    cloud_run: Default::default(),
                    docker_compose: None,
                    native_process: None,
                }],
            };
            for expected in [0, 1, 1] {
                enqueue_source_approved(&store, &config).unwrap();
                let count: u32 = store
                    .conn
                    .query_row("SELECT COUNT(*) FROM github_publications", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(count, expected);
            }
            let builds: u32 = store
                .conn
                .query_row("SELECT COUNT(*) FROM managed_builds", [], |r| r.get(0))
                .unwrap();
            assert_eq!(builds, 0);
            selected.source.credential_broker = None;
            selected.revision += 1;
            store.configure_project(&selected).unwrap();
            store
                .conn
                .execute("DELETE FROM github_publications", [])
                .unwrap();
            enqueue_source_approved(&store, &config).unwrap();
            let direct: u32 = store
                .conn
                .query_row("SELECT COUNT(*) FROM github_publications", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                direct, 1,
                "canonical direct source exports without an artifact build"
            );
            return;
        }
        // Give the child an isolated environment; never mutate process-wide
        // broker settings while other Rust tests are running.
        let root = tempfile::tempdir().unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec!["config", "user.email", "test@example.invalid"],
            vec!["config", "user.name", "Source test"],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(root.path())
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }
        std::fs::write(root.path().join("README.md"), "accepted source").unwrap();
        for args in [
            vec!["add", "README.md"],
            vec!["commit", "-m", "Source fixture"],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(root.path())
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut approvals = 0;
            let mut credentials = 0;
            while approvals < 3 && Instant::now() < deadline {
                let (mut socket, _) = match listener.accept() {
                    Ok(value) => value,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(error) => panic!("{error}"),
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                let request = String::from_utf8(request).unwrap();
                let length: usize = request
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|n| n.trim().parse().unwrap())
                    })
                    .unwrap();
                let mut body = vec![0; length];
                socket.read_exact(&mut body).unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["repository_id"], "repo");
                let response = if request.starts_with("POST /tenant/project/source-credential ") {
                    credentials += 1;
                    json!({"token":"fixture-read-token", "expires_at":chrono::Utc::now()+chrono::Duration::minutes(30)})
                } else {
                    assert!(request.starts_with("POST /tenant/project/source-approval "));
                    assert_eq!(body["branch"], "main");
                    assert_eq!(body["commit_sha"].as_str().unwrap().len(), 40);
                    assert_eq!(body["tree_sha"].as_str().unwrap().len(), 40);
                    approvals += 1;
                    json!({"approved": approvals > 1})
                }.to_string();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response.len(),
                    response
                )
                .unwrap();
            }
            assert_eq!((credentials, approvals), (1, 3));
        });
        let output = {
            // Cargo applies the runner to the test executable, not to binaries
            // that a test launches itself. Keep those invocations on its target.
            let runner = std::env::var("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER")
                .ok()
                .filter(|_| cfg!(all(target_os = "linux", target_arch = "aarch64")));
            if let Some(runner) = runner {
                let mut words = runner.split_ascii_whitespace();
                let mut command = Command::new(words.next().expect("nonempty target runner"));
                command.args(words).arg(std::env::current_exe().unwrap());
                command
            } else {
                Command::new(std::env::current_exe().unwrap())
            }
        }
        .args([
            "--exact",
            "sync::managed::tests::source_exports_follow_the_configured_admission_contract",
            "--nocapture",
        ])
        .env("SOURCE_EXPORT_TEST_ROOT", root.path())
        .env("RELEASES_SOURCE_BROKER_URL", format!("http://{address}"))
        .env("RELEASES_API_TOKEN", "x".repeat(40))
        .output()
        .unwrap();
        server.join().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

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
            github_main_credential_env: None,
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
        // A newer binary may store fields this one does not know. The records are
        // stored as written so those fields reach the readers below.
        let mut stored = serde_json::to_value(&selected).unwrap();
        stored["added_later"] = 1.into();
        stored["source"]["added_later"] = 1.into();
        store
            .conn
            .execute(
                "UPDATE managed_projects SET record_json=?1",
                params![stored.to_string()],
            )
            .unwrap();
        let source = json!({"schema_version":1,"tenant_id":"tenant","project_id":"project","repository_id":"repo","branch_ref":"refs/heads/main","commit_sha":"a".repeat(40),"tree_sha":"b".repeat(40),"added_later":1});
        let revision: crate::source::MergedRevision =
            serde_json::from_value(source.clone()).unwrap();
        let id = store.record_source(&revision).unwrap();
        store
            .conn
            .execute(
                "UPDATE source_revisions SET record_json=?1",
                params![source.to_string()],
            )
            .unwrap();
        assert_eq!(store.record_source(&revision).unwrap(), id);
        let record = json!({"schema_version":1,"id":"c".repeat(64),"source_id":"d".repeat(64),"source":source,"configuration":{"mode":"publish","revision":1,"repository_id":"repo","branch":"main","recipe":"release.json","recipe_sha256":"e".repeat(64),"platform":"linux/amd64","required_checks":["test"],"added_later":true},"state":"succeeded","added_later":1});
        let build: Build = serde_json::from_value(record.clone()).unwrap();
        store
            .conn
            .execute(
                "INSERT INTO managed_builds VALUES(?1,'tenant','project',?2)",
                params![build.id, record.to_string()],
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
