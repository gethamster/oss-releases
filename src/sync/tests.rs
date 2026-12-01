use super::*;
use crate::config::GitHubConfig;
struct Fixture {
    root: tempfile::TempDir,
    project: ProjectConfig,
    github: String,
    work: std::path::PathBuf,
    first: String,
    second: String,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        git(&work, &["init", "--quiet", "-b", "main"], None).unwrap();
        git(
            &work,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.test",
                "commit",
                "--allow-empty",
                "-m",
                "one",
            ],
            None,
        )
        .unwrap();
        let first = git(&work, &["rev-parse", "HEAD"], None).unwrap();
        let github = root.path().join("github.git").to_str().unwrap().to_owned();
        let walgit = root.path().join("walgit.git").to_str().unwrap().to_owned();
        git(root.path(), &["init", "--bare", "--quiet", &github], None).unwrap();
        git(root.path(), &["init", "--bare", "--quiet", &walgit], None).unwrap();
        git(&work, &["push", &github, "HEAD:refs/heads/main"], None).unwrap();
        git(
            &work,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.test",
                "commit",
                "--allow-empty",
                "-m",
                "two",
            ],
            None,
        )
        .unwrap();
        let second = git(&work, &["rev-parse", "HEAD"], None).unwrap();
        git(&work, &["push", &walgit, "HEAD:refs/heads/main"], None).unwrap();
        let mut config: Config =
            serde_json::from_str(include_str!("../../config.example.json")).unwrap();
        let mut project = config.projects.remove(0);
        project.git_remote = walgit;
        project.git_bearer_token_env = None;
        project.github = Some(GitHubConfig {
            repository: "owner/repo".into(),
            base_branch: "main".into(),
            credential_env: "TOKEN".into(),
            enabled: true,
        });
        Self {
            root,
            project,
            github,
            work,
            first,
            second,
        }
    }
    fn store(&self) -> Store {
        Store::open(self.root.path().join("sync.db")).unwrap()
    }
    fn job(&self) -> Publication {
        Publication {
            release_id: "a".repeat(64),
            commit_sha: self.second.clone(),
            state: "pending".into(),
            branch_published: false,
            tag_published: false,
            attempts: 0,
            reason: None,
        }
    }
    fn scratch(&self) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "--quiet"], None).unwrap();
        dir
    }
}
#[test]
fn retained_repository_fetches_each_commit_once() {
    let f = Fixture::new();
    let (dir, scratch) = workspace(&f.store(), &f.project).unwrap();
    assert!(
        scratch.is_none(),
        "a database on disk retains its repository"
    );
    fetch(&dir, &f.project.git_remote, &[&f.second], None).unwrap();

    // A later cycle opens the same repository and needs no remote at all.
    let (again, _) = workspace(&f.store(), &f.project).unwrap();
    assert_eq!(again, dir);
    fetch(
        &again,
        "/nonexistent/remote.git",
        &[&f.second, &f.second],
        None,
    )
    .unwrap();
    git(
        &again,
        &["merge-base", "--is-ancestor", &f.first, &f.second],
        None,
    )
    .unwrap();
    // An unknown commit still reaches the remote.
    assert!(fetch(&again, "/nonexistent/remote.git", &[&"0".repeat(40)], None).is_err());
}

#[test]
fn configured_main_import_is_forward_only_and_repeatable() {
    let f = Fixture::new();
    let upstream = "refs/heads/upstreams/github/base/main";
    git(
        &f.work,
        &[
            "push",
            &f.project.git_remote,
            &format!("{}:{upstream}", f.first),
        ],
        None,
    )
    .unwrap();
    fast_forward_imported_main(&f.store(), &f.project, None).unwrap();
    assert_eq!(
        heads(&f.work, &f.project.git_remote, None, &["refs/heads/main"]).unwrap()[0].1,
        f.second
    );
    git(
        &f.work,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "--allow-empty",
            "-m",
            "three",
        ],
        None,
    )
    .unwrap();
    let third = git(&f.work, &["rev-parse", "HEAD"], None).unwrap();
    git(
        &f.work,
        &[
            "push",
            &f.project.git_remote,
            &format!("{third}:{upstream}"),
        ],
        None,
    )
    .unwrap();
    fast_forward_imported_main(&f.store(), &f.project, None).unwrap();
    fast_forward_imported_main(&f.store(), &f.project, None).unwrap();
    assert_eq!(
        heads(&f.work, &f.project.git_remote, None, &["refs/heads/main"]).unwrap()[0].1,
        third
    );
}

#[test]
fn imports_preserve_history_rewrites_and_deletions_without_touching_main() {
    let f = Fixture::new();
    let store = f.store();
    let scratch = f.scratch();
    let source = "refs/heads/main".to_owned();
    let refs = vec![(source.clone(), f.first.clone())];
    import_refs(&store, &f.project, scratch.path(), &f.github, None, &refs).unwrap();
    import_refs(&store, &f.project, scratch.path(), &f.github, None, &refs).unwrap();
    assert_eq!(
        status(&store, &f.project.tenant_id, &f.project.project_id)
            .unwrap()
            .observations
            .len(),
        1
    );
    let initial = heads(
        scratch.path(),
        &f.project.git_remote,
        None,
        &["refs/heads/main"],
    )
    .unwrap();
    assert_eq!(initial[0].1, f.second);
    git(
        &f.work,
        &["push", &f.github, &format!("{}:refs/heads/main", f.second)],
        None,
    )
    .unwrap();
    import_refs(
        &store,
        &f.project,
        scratch.path(),
        &f.github,
        None,
        &[(source, f.second.clone())],
    )
    .unwrap();
    let obs = status(&store, &f.project.tenant_id, &f.project.project_id)
        .unwrap()
        .observations;
    assert_eq!(obs.len(), 2);
    assert_eq!(obs.iter().filter(|o| o.present).count(), 1);
    git(
        &f.work,
        &[
            "push",
            "--force",
            &f.github,
            &format!("{}:refs/heads/main", f.first),
        ],
        None,
    )
    .unwrap();
    git(
        &f.work,
        &["push", &f.github, &format!("{}:refs/pull/7/head", f.second)],
        None,
    )
    .unwrap();
    import_refs(
        &store,
        &f.project,
        scratch.path(),
        &f.github,
        None,
        &[
            ("refs/heads/main".into(), f.first.clone()),
            ("refs/pull/7/head".into(), f.second.clone()),
        ],
    )
    .unwrap();
    assert_eq!(
        heads(
            scratch.path(),
            &f.project.git_remote,
            None,
            &["refs/heads/upstreams/github/base/main"]
        )
        .unwrap()[0]
            .1,
        f.first
    );
    import_refs(&store, &f.project, scratch.path(), &f.github, None, &[]).unwrap();
    let base = heads(
        scratch.path(),
        &f.project.git_remote,
        None,
        &["refs/heads/upstreams/github/base/main"],
    )
    .unwrap();
    assert!(base.is_empty());
    assert_eq!(
        heads(
            scratch.path(),
            &f.project.git_remote,
            None,
            &["refs/heads/imports/github/*"]
        )
        .unwrap()
        .len(),
        3
    );
    assert!(
        status(&store, &f.project.tenant_id, &f.project.project_id)
            .unwrap()
            .observations
            .iter()
            .all(|o| !o.present)
    );
    assert!(
        status(&store, "other", &f.project.project_id)
            .unwrap()
            .observations
            .is_empty()
    );
    let long = format!("refs/heads/{}", "a".repeat(400));
    assert_eq!(
        archive(&long, &f.first).split('/').nth(4).unwrap().len(),
        64
    );
}
#[test]
fn publication_is_idempotent_and_preserves_exact_commits() {
    let f = Fixture::new();
    let scratch = f.scratch();
    let job = f.job();
    assert_eq!(
        publish_remote(&f.project, scratch.path(), &job, &f.github, None).unwrap(),
        (true, true, false)
    );
    assert_eq!(
        publish_remote(&f.project, scratch.path(), &job, &f.github, None).unwrap(),
        (true, true, false)
    );
    let refs = heads(
        scratch.path(),
        &f.github,
        None,
        &["refs/heads/*", "refs/tags/*"],
    )
    .unwrap();
    assert_eq!(refs.len(), 2);
    assert!(refs.iter().all(|(_, s)| s == &f.second));
}
#[test]
fn concurrent_divergence_holds_then_later_descendant_resolves_old_publication() {
    let f = Fixture::new();
    let scratch = f.scratch();
    let job = f.job();
    git(&f.work, &["checkout", "--detach", &f.first], None).unwrap();
    git(
        &f.work,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "--allow-empty",
            "-m",
            "concurrent",
        ],
        None,
    )
    .unwrap();
    let concurrent = git(&f.work, &["rev-parse", "HEAD"], None).unwrap();
    git(&f.work, &["push", &f.github, "HEAD:refs/heads/main"], None).unwrap();
    assert_eq!(
        publish_remote(&f.project, scratch.path(), &job, &f.github, None).unwrap(),
        (false, true, true)
    );
    assert_eq!(
        heads(scratch.path(), &f.github, None, &["refs/heads/main"]).unwrap()[0].1,
        concurrent
    );
    git(
        &f.work,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.test",
            "merge",
            "--no-ff",
            &f.second,
            "-m",
            "integrate",
        ],
        None,
    )
    .unwrap();
    git(&f.work, &["push", &f.github, "HEAD:refs/heads/main"], None).unwrap();
    assert_eq!(
        publish_remote(&f.project, scratch.path(), &job, &f.github, None).unwrap(),
        (true, true, false)
    );
    assert_eq!(
        heads(
            scratch.path(),
            &f.github,
            None,
            &[&format!("refs/tags/releases/{}", job.release_id)]
        )
        .unwrap()[0]
            .1,
        f.second
    );
}
#[test]
fn immutable_tag_conflict_and_missing_base_hold() {
    let f = Fixture::new();
    let scratch = f.scratch();
    let job = f.job();
    let tag = format!("refs/tags/releases/{}", job.release_id);
    git(
        &f.work,
        &["push", &f.github, &format!("{}:{tag}", f.first)],
        None,
    )
    .unwrap();
    assert_eq!(
        publish_remote(&f.project, scratch.path(), &job, &f.github, None).unwrap(),
        (false, false, true)
    );
    assert_eq!(
        heads(scratch.path(), &f.github, None, &[&tag]).unwrap()[0].1,
        f.first
    );
    let mut other = job.clone();
    other.release_id = "b".repeat(64);
    git(
        std::path::Path::new(&f.github),
        &["update-ref", "-d", "refs/heads/main"],
        None,
    )
    .unwrap();
    assert_eq!(
        publish_remote(&f.project, scratch.path(), &other, &f.github, None).unwrap(),
        (false, true, true)
    );
}
#[test]
fn outbox_is_atomic_scoped_deduplicated_and_survives_restart() {
    let f = Fixture::new();
    let store = f.store();
    configure(
        &store,
        &Config {
            projects: vec![f.project.clone()],
        },
    )
    .unwrap();
    let request = crate::model::ReleaseRequest {
        idempotency_key: "test-release".into(),
        expected_main_head: f.first.clone(),
        checkpoint_payload_b64: "x".into(),
        checkpoint_signature_hex: "x".into(),
        preview_id: "preview".into(),
        artifact_digest: "digest".into(),
        acceptance_payload_b64: "x".into(),
        acceptance_signature_hex: "x".into(),
    };
    let record = ReleaseRecord {
        schema_version: 1,
        idempotency_key: request.idempotency_key.clone(),
        tenant_id: f.project.tenant_id.clone(),
        project_id: f.project.project_id.clone(),
        thread_id: "thread".into(),
        brief_id: "brief".into(),
        run_id: "run".into(),
        branch_ref: "refs/heads/run".into(),
        validation_id: "validation".into(),
        preview_id: "preview".into(),
        actor_id: "actor".into(),
        state: ReleaseState::Succeeded,
        validated_tree_sha: None,
        expected_main_head: Some(f.first.clone()),
        merge_commit_sha: Some(f.second.clone()),
        commit_sha: f.second.clone(),
        artifact_digest: "digest".into(),
        reason: None,
        updated_at: chrono::Utc::now().to_rfc3339(),
    };
    store.conn.execute_batch("CREATE TRIGGER fail_enqueue BEFORE INSERT ON github_publications BEGIN SELECT RAISE(FAIL,'simulated disk failure'); END;").unwrap();
    assert!(store.put_release(&request, &record).is_err());
    assert!(
        store
            .find_release(
                &record.tenant_id,
                &record.project_id,
                &request.idempotency_key
            )
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .list_events(&record.tenant_id, &record.project_id, 0, 100)
            .unwrap()
            .events
            .is_empty()
    );
    store
        .conn
        .execute_batch("DROP TRIGGER fail_enqueue")
        .unwrap();
    store.put_release(&request, &record).unwrap();
    store.put_release(&request, &record).unwrap();
    drop(store);
    let store = f.store();
    let result = status(&store, &f.project.tenant_id, &f.project.project_id).unwrap();
    assert_eq!(result.publications.len(), 1);
    assert!(result.enabled);
    assert_eq!(result.publications[0].commit_sha, f.second);
    assert!(retry(&store, "other", &f.project.project_id, &release_id(&record)).is_err());
    retry(
        &store,
        &f.project.tenant_id,
        &f.project.project_id,
        &release_id(&record),
    )
    .unwrap();
    let mut changed = f.project.clone();
    changed.github.as_mut().unwrap().repository = "other/repo".into();
    assert!(
        configure(
            &store,
            &Config {
                projects: vec![changed]
            }
        )
        .is_err()
    );
    assert!(
        status(&store, &f.project.tenant_id, &f.project.project_id)
            .unwrap()
            .enabled
    );
    configure(&store, &Config { projects: vec![] }).unwrap();
    assert!(
        !status(&store, &f.project.tenant_id, &f.project.project_id)
            .unwrap()
            .enabled
    );
    let mut disabled = record.clone();
    disabled.idempotency_key = "disabled".into();
    let disabled_request = crate::model::ReleaseRequest {
        idempotency_key: disabled.idempotency_key.clone(),
        ..request
    };
    store.put_release(&disabled_request, &disabled).unwrap();
    assert_eq!(
        status(&store, &f.project.tenant_id, &f.project.project_id)
            .unwrap()
            .publications
            .len(),
        1
    );
}
#[test]
fn lease_fences_commands_and_renews_unique_project_owner() {
    let f = Fixture::new();
    let store = f.store();
    let now = chrono::Utc::now().timestamp();
    store
        .conn
        .execute(
            "INSERT INTO github_claims VALUES(?1,?2,'owner',?3)",
            params![f.project.tenant_id, f.project.project_id, now + 120],
        )
        .unwrap();
    let lease = renew(&store, &f.project, "owner").unwrap();
    assert!(fence().is_ok());
    store
        .conn
        .execute("UPDATE github_claims SET owner='stolen'", [])
        .unwrap();
    assert!(fence_connection(&store.conn).is_err());
    assert!(git(f.root.path(), &["version"], None).is_err());
    LEASE_VALID.with(|v| {
        v.borrow()
            .as_ref()
            .unwrap()
            .store(false, std::sync::atomic::Ordering::SeqCst)
    });
    assert!(git(f.root.path(), &["version"], None).is_err());
    drop(lease);
    assert!(fence().is_ok());
    assert!(heads(f.root.path(), "/absent/repo", None, &["refs/heads/*"]).is_err());
}

#[test]
fn remote_policy_rejection_is_safe_and_preserves_successful_tag() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let scratch = f.scratch();
    let job = f.job();
    let hook = std::path::Path::new(&f.github).join("hooks/update");
    std::fs::write(&hook,"#!/bin/sh\nif [ \"$1\" = refs/heads/main ]; then echo 'GH013 protected branch secret-that-must-not-leak' >&2; exit 1; fi\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Server hooks remain active even though client-side hooks are disabled.
    let err = publish_remote(&f.project, scratch.path(), &job, &f.github, None).unwrap_err();
    assert!(err.downcast_ref::<GitPolicyError>().is_some());
    assert!(!err.to_string().contains("secret"));
    assert_eq!(
        heads(
            scratch.path(),
            &f.github,
            None,
            &[&format!("refs/tags/releases/{}", job.release_id)]
        )
        .unwrap()[0]
            .1,
        f.second
    );
    assert_eq!(
        heads(scratch.path(), &f.github, None, &["refs/heads/main"]).unwrap()[0].1,
        f.first
    );
    std::fs::remove_file(hook).unwrap();
    assert_eq!(
        publish_remote(&f.project, scratch.path(), &job, &f.github, None).unwrap(),
        (true, true, false)
    );
}

#[test]
fn durable_worker_recovers_partial_refs_and_rechecks_held_jobs() {
    let f = Fixture::new();
    let store = f.store();
    let config = Config {
        projects: vec![f.project.clone()],
    };
    configure(&store, &config).unwrap();
    let job = f.job();
    store
        .conn
        .execute(
            "INSERT INTO github_publications(tenant,project,id,sha) VALUES(?1,?2,?3,?4)",
            params![
                f.project.tenant_id,
                f.project.project_id,
                job.release_id,
                job.commit_sha
            ],
        )
        .unwrap();
    let imports = |s: &Store, p: &ProjectConfig, d: &Path| {
        import_refs(
            s,
            p,
            d,
            &f.github,
            None,
            &[("refs/heads/main".into(), f.first.clone())],
        )
    };
    tick_with(
        &store,
        &config,
        |_| f.github.clone(),
        imports,
        |p, d, j| {
            publish_remote(p, d, j, &f.github, None)?;
            Err("lost push response".into())
        },
    )
    .unwrap();
    let status1 = status(&store, &f.project.tenant_id, &f.project.project_id).unwrap();
    assert_eq!(status1.publications[0].state, "retryable_failure");
    assert_eq!(status1.publications[0].attempts, 1);
    retry(
        &store,
        &f.project.tenant_id,
        &f.project.project_id,
        &job.release_id,
    )
    .unwrap();
    tick_with(
        &store,
        &config,
        |_| f.github.clone(),
        imports,
        |_, _, _| Ok((false, true, true)),
    )
    .unwrap();
    assert_eq!(
        status(&store, &f.project.tenant_id, &f.project.project_id)
            .unwrap()
            .publications[0]
            .state,
        "held"
    );
    store
        .conn
        .execute("UPDATE github_publications SET next_at=0,attempts=8", [])
        .unwrap();
    drop(store);
    let store = f.store();
    tick_with(
        &store,
        &config,
        |_| f.github.clone(),
        imports,
        |p, d, j| publish_remote(p, d, j, &f.github, None),
    )
    .unwrap();
    let ready = status(&store, &f.project.tenant_id, &f.project.project_id).unwrap();
    assert_eq!(ready.publications[0].state, "published");
    assert!(ready.publications[0].tag_published);
    assert!(ready.publications[0].branch_published);
    tick_with(
        &store,
        &config,
        |_| f.github.clone(),
        imports,
        |_, _, _| panic!("published jobs must not repeat"),
    )
    .unwrap();
    assert!(
        retry(
            &store,
            &f.project.tenant_id,
            &f.project.project_id,
            &job.release_id
        )
        .is_err()
    );
    store
        .conn
        .execute(
            "INSERT INTO github_claims VALUES(?1,?2,'other',?3)",
            params![
                f.project.tenant_id,
                f.project.project_id,
                chrono::Utc::now().timestamp() + 120
            ],
        )
        .unwrap();
    tick_with(
        &store,
        &config,
        |_| f.github.clone(),
        |_, _, _| panic!("active project claim must skip"),
        |_, _, _| panic!("active claim must skip"),
    )
    .unwrap();
}

#[test]
fn open_pr_inventory_is_paginated_validated_and_authenticated() {
    use std::io::{Read, Write};
    fn server(pages: Vec<String>) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/pulls", listener.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            for (i, body) in pages.into_iter().enumerate() {
                let (mut socket, _) = listener.accept().unwrap();
                let mut buffer = [0; 4096];
                let n = socket.read(&mut buffer).unwrap();
                let request = String::from_utf8_lossy(&buffer[..n]);
                assert!(request.contains("state=open&per_page=100"));
                assert!(request.contains(&format!("page={}", i + 1)));
                assert!(
                    request
                        .to_lowercase()
                        .contains("authorization: bearer test-token")
                );
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                        .as_bytes(),
                    )
                    .unwrap();
            }
        });
        (endpoint, thread)
    }
    let page: Vec<_> = (1..=100)
        .map(|n| serde_json::json!({"number":n,"head":{"sha":"a".repeat(40)}}))
        .collect();
    let (url, t) = server(vec![serde_json::to_string(&page).unwrap(), "[]".into()]);
    let refs = open_pr_heads(&url, "test-token").unwrap();
    assert_eq!(refs.len(), 100);
    assert_eq!(refs[0].0, "refs/pull/1/head");
    t.join().unwrap();
    for body in [
        "{}",
        "[{\"number\":1,\"head\":{\"sha\":\"invalid\"}}]",
        "[{\"head\":{}}]",
    ] {
        let (url, t) = server(vec![body.into()]);
        assert!(open_pr_heads(&url, "test-token").is_err());
        t.join().unwrap();
    }
}
#[test]
fn renamed_repository_is_migrated_explicitly_and_keeps_its_outbox() {
    let f = Fixture::new();
    let store = f.store();
    let config = |repository: &str| {
        let mut project = f.project.clone();
        project.github.as_mut().unwrap().repository = repository.into();
        Config {
            projects: vec![project],
        }
    };
    configure(&store, &config("owner/repo")).unwrap();
    store
        .conn
        .execute(
            "INSERT INTO github_publications(tenant,project,id,sha,state) VALUES(?1,?2,'kept','abc','published')",
            params![f.project.tenant_id, f.project.project_id],
        )
        .unwrap();
    let refused = configure(&store, &config("owner/renamed")).unwrap_err();
    assert!(refused.to_string().contains("managed-sync-migrate"));
    let (tenant, project) = (&f.project.tenant_id, &f.project.project_id);
    // Only the recorded repository moves, to a valid name, while nothing syncs.
    assert!(migrate_identity(&store, tenant, project, "owner/other", "owner/renamed").is_err());
    assert!(migrate_identity(&store, tenant, project, "owner/repo", "not a repo").is_err());
    store
        .conn
        .execute(
            "INSERT INTO github_claims VALUES(?1,?2,'running',?3)",
            params![tenant, project, chrono::Utc::now().timestamp() + 60],
        )
        .unwrap();
    assert!(migrate_identity(&store, tenant, project, "owner/repo", "owner/renamed").is_err());
    store.conn.execute("DELETE FROM github_claims", []).unwrap();
    migrate_identity(&store, tenant, project, "owner/repo", "owner/renamed").unwrap();
    configure(&store, &config("owner/renamed")).unwrap();
    assert!(configure(&store, &config("owner/repo")).is_err());
    let status = status(&store, tenant, project).unwrap();
    assert!(status.enabled);
    assert_eq!(status.publications.len(), 1);
}
