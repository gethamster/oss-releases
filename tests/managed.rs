use releases::{
    managed::{
        Artifact, ArtifactStore, Check, Configuration, Mode, Outcome, PublicationState,
        PublishedArtifact, State,
    },
    source::MergedRevision,
    store::Store,
};

fn source() -> MergedRevision {
    MergedRevision {
        schema_version: 1,
        tenant_id: "tenant".into(),
        project_id: "project".into(),
        repository_id: "repo".into(),
        branch_ref: "refs/heads/main".into(),
        commit_sha: "a".repeat(40),
        tree_sha: "b".repeat(40),
    }
}
fn configuration() -> Configuration {
    Configuration {
        preparation: None,
        mode: Mode::BuildOnly,
        revision: 1,
        repository_id: "repo".into(),
        branch: "main".into(),
        recipe: "ci/dagger.json".into(),
        recipe_sha256: "c".repeat(64),
        platform: "linux/amd64".into(),
        required_checks: vec!["test".into()],
        environment: String::new(),
        variables: Default::default(),
        source_inputs: Default::default(),
        declared_source_inputs: Default::default(),
        artifact_inputs: Default::default(),
        secrets: Default::default(),
        publication: None,
        deployment: None,
    }
}

#[test]
fn configured_build_can_finish_without_qualification_checks() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("release.db")).unwrap();
    let id = store.record_source(&source()).unwrap();
    let mut config = configuration();
    config.required_checks.clear();
    let build = store
        .enqueue_build("tenant", "project", &id, config)
        .unwrap();
    let claim = store
        .claim_build("tenant", "project", &build.id, "worker", 1, 60)
        .unwrap()
        .unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            &build.id,
            &claim.token,
            2,
            Outcome::Succeeded {
                checks: vec![],
                artifacts: vec![Artifact {
                    name: "binary".into(),
                    digest: releases::managed::ContentDigest::Sha256("d".repeat(64)),
                    size: 1,
                }],
            },
        )
        .unwrap();
    assert_eq!(
        store
            .find_build("tenant", "project", &build.id)
            .unwrap()
            .unwrap()
            .state,
        State::Succeeded
    );
}

#[test]
fn recent_builds_are_scoped_bounded_and_keep_submission_order() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("release.db")).unwrap();
    let id = store.record_source(&source()).unwrap();
    let first = store
        .enqueue_build("tenant", "project", &id, configuration())
        .unwrap();
    let mut next = configuration();
    next.revision = 2;
    let second = store.enqueue_build("tenant", "project", &id, next).unwrap();
    assert_eq!(
        store.recent_builds("tenant", "project", 1).unwrap(),
        vec![second.clone()]
    );
    assert_eq!(
        store.recent_builds("tenant", "project", 20).unwrap(),
        vec![second, first]
    );
    assert!(
        store
            .recent_builds("other", "project", 20)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .recent_builds("tenant", "other", 20)
            .unwrap()
            .is_empty()
    );
    assert!(store.recent_builds("tenant", "project", 0).is_err());
    assert!(store.recent_builds("tenant", "project", 101).is_err());
}

#[test]
fn controller_claims_obey_configuration_and_recover_saved_handoffs() {
    use std::{os::unix::fs::PermissionsExt, process::Command};
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("release.db");
    let store = Store::open(&database).unwrap();
    let source_id = store.record_source(&source()).unwrap();
    let mut configured = configuration();
    configured.revision = 3;
    let build = store
        .enqueue_build("tenant", "project", &source_id, configured)
        .unwrap();
    let config = directory.path().join("project.json");
    let claim = directory.path().join("claim.json");
    let mut project = serde_json::json!({
        "source": {"provider":"our_git", "tenant_id":"tenant", "project_id":"project", "repository_id":"repo", "remote":"/unused", "branch":"main", "credential_env":null},
        "mode":"disabled", "revision":1, "recipe":"ci/dagger.json", "platform":"linux/amd64", "required_checks":["test"]
    });
    let run = |output: &std::path::Path| {
        {
            // Cargo applies the runner to the test executable, not to binaries
            // that a test launches itself. Keep those invocations on its target.
            let runner = std::env::var("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER")
                .ok()
                .filter(|_| cfg!(all(target_os = "linux", target_arch = "aarch64")));
            if let Some(runner) = runner {
                let mut words = runner.split_ascii_whitespace();
                let mut command = Command::new(words.next().expect("nonempty target runner"));
                command.args(words).arg(env!("CARGO_BIN_EXE_releases"));
                command
            } else {
                Command::new(env!("CARGO_BIN_EXE_releases"))
            }
        }
        .args([
            "managed-claim",
            "--build",
            &build.id,
            "--worker",
            "worker",
            "--config",
        ])
        .arg(&config)
        .arg("--database")
        .arg(&database)
        .arg("--output")
        .arg(output)
        .output()
        .unwrap()
    };
    std::fs::write(&config, serde_json::to_vec(&project).unwrap()).unwrap();
    let disabled = run(&claim);
    assert!(disabled.status.success());
    assert_eq!(disabled.stdout, b"null\n");
    assert!(!claim.exists());
    project["mode"] = "build_only".into();
    project["revision"] = 2.into();
    std::fs::write(&config, serde_json::to_vec(&project).unwrap()).unwrap();
    assert!(!run(&claim).status.success());
    assert!(!claim.exists());
    project["revision"] = 3.into();
    std::fs::write(&config, serde_json::to_vec(&project).unwrap()).unwrap();
    let first = run(&claim);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(
        std::fs::metadata(&claim).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let saved: releases::managed::Claim =
        serde_json::from_slice(&std::fs::read(&claim).unwrap()).unwrap();
    assert!(!String::from_utf8_lossy(&first.stdout).contains(&saved.token));
    let replay = run(&claim);
    assert!(replay.status.success());
    assert_eq!(replay.stdout, first.stdout);
    let other = run(&directory.path().join("other.json"));
    assert!(other.status.success());
    assert_eq!(other.stdout, first.stdout);
    let recovered: releases::managed::Claim =
        serde_json::from_slice(&std::fs::read(directory.path().join("other.json")).unwrap())
            .unwrap();
    assert_eq!(recovered.token, saved.token);

    let mut disabled: releases::managed::Project = serde_json::from_value(project).unwrap();
    disabled.mode = Mode::Disabled;
    disabled.revision = 4;
    store.configure_project(&disabled).unwrap();
    drop(store);
    let store = Store::open(&database).unwrap();
    assert_eq!(
        store
            .managed_project("tenant", "project")
            .unwrap()
            .unwrap()
            .mode,
        Mode::Disabled
    );
    assert!(store.managed_project("other", "project").unwrap().is_none());
    assert!(
        store
            .configure_project(
                &serde_json::from_slice::<releases::managed::Project>(
                    &std::fs::read(&config).unwrap()
                )
                .unwrap()
            )
            .is_err()
    );
    assert!(
        store
            .claim_build(
                "tenant",
                "project",
                &build.id,
                "next-worker",
                chrono::Utc::now().timestamp() + 3601,
                60
            )
            .unwrap()
            .is_none()
    );
}

#[test]
fn builds_are_opt_in_scoped_deduplicated_and_durable() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("release.db");
    let store = Store::open(&path).unwrap();
    let source_id = store.record_source(&source()).unwrap();
    let mut disabled = configuration();
    disabled.mode = Mode::Disabled;
    assert!(
        store
            .enqueue_build("tenant", "project", &source_id, disabled)
            .is_err()
    );
    assert!(
        store
            .enqueue_build("other", "project", &source_id, configuration())
            .is_err()
    );
    let queued = store
        .enqueue_build("tenant", "project", &source_id, configuration())
        .unwrap();
    assert_eq!(queued.state, State::Queued);
    assert_eq!(
        store
            .enqueue_build("tenant", "project", &source_id, configuration())
            .unwrap(),
        queued
    );
    drop(store);
    let store = Store::open(path).unwrap();
    assert_eq!(
        store.find_build("tenant", "project", &queued.id).unwrap(),
        Some(queued.clone())
    );
    assert!(
        store
            .find_build("tenant", "other", &queued.id)
            .unwrap()
            .is_none()
    );
    let mut updated = configuration();
    updated.revision = 2;
    assert_ne!(
        store
            .enqueue_build("tenant", "project", &source_id, updated)
            .unwrap()
            .id,
        queued.id
    );
}

#[test]
fn rejects_other_repositories_branches_and_escaping_recipes() {
    let store = Store::open(":memory:").unwrap();
    let id = store.record_source(&source()).unwrap();
    for field in ["repo", "branch", "recipe"] {
        let mut config = configuration();
        match field {
            "repo" => config.repository_id = "other".into(),
            "branch" => config.branch = "unreviewed".into(),
            _ => config.recipe = "../outside/dagger.json".into(),
        }
        assert!(
            store
                .enqueue_build("tenant", "project", &id, config)
                .is_err()
        );
    }
    let omitted: serde_json::Value = serde_json::json!({"revision":1,"repository_id":"repo","branch":"main","recipe":"ci/dagger.json","recipe_sha256":"c".repeat(64),"platform":"linux/amd64","required_checks":["test"]});
    assert_eq!(
        serde_json::from_value::<Configuration>(omitted)
            .unwrap()
            .mode,
        Mode::Disabled
    );
}

#[test]
fn restarted_workers_recover_expired_leases_and_fence_old_tokens() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("release.db");
    let first = Store::open(&path).unwrap();
    let source_id = first.record_source(&source()).unwrap();
    let build = first
        .enqueue_build("tenant", "project", &source_id, configuration())
        .unwrap();
    assert!(
        first
            .claim_build("other", "project", &build.id, "worker-a", 100, 30)
            .unwrap()
            .is_none()
    );
    let claim = first
        .claim_build("tenant", "project", &build.id, "worker-a", 100, 30)
        .unwrap()
        .unwrap();
    assert_eq!(claim.build.state, State::Running);
    let second = Store::open(&path).unwrap();
    let replay = second
        .claim_build("tenant", "project", &build.id, "worker-a", 101, 3600)
        .unwrap()
        .unwrap();
    assert_eq!(replay.token, claim.token);
    assert_eq!(replay.expires_at, claim.expires_at);
    assert!(
        second
            .claim_build("tenant", "project", &build.id, "worker-b", 101, 30)
            .unwrap()
            .is_none()
    );
    assert!(
        first
            .renew_build("tenant", "project", &build.id, &claim.token, 120, 30)
            .unwrap()
    );
    assert!(
        second
            .claim_build("tenant", "project", &build.id, "worker-b", 149, 30)
            .unwrap()
            .is_none()
    );
    drop(first);
    let recovered = second
        .claim_build("tenant", "project", &build.id, "worker-b", 150, 30)
        .unwrap()
        .unwrap();
    assert_ne!(recovered.token, claim.token);
    assert!(
        !second
            .renew_build("tenant", "project", &build.id, &claim.token, 151, 30)
            .unwrap()
    );
    assert!(
        !second
            .renew_build("other", "project", &build.id, &recovered.token, 151, 30)
            .unwrap()
    );
    assert_eq!(
        second
            .enqueue_build("tenant", "project", &source_id, configuration())
            .unwrap()
            .state,
        State::Running
    );
    assert!(
        !second
            .renew_build("tenant", "project", &build.id, &recovered.token, 180, 30)
            .unwrap()
    );
}

#[test]
fn completion_requires_live_ownership_and_evidence_and_replays_without_changing_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("release.db");
    let store = Store::open(&path).unwrap();
    let source_id = store.record_source(&source()).unwrap();
    let build = store
        .enqueue_build("tenant", "project", &source_id, configuration())
        .unwrap();
    let stale = store
        .claim_build("tenant", "project", &build.id, "stale", 100, 10)
        .unwrap()
        .unwrap();
    let claim = store
        .claim_build("tenant", "project", &build.id, "current", 110, 30)
        .unwrap()
        .unwrap();
    assert_eq!(stale.build.started_at, Some(100));
    assert_eq!(claim.build.started_at, Some(100));
    let outcome = Outcome::Succeeded {
        checks: vec![Check {
            name: "test".into(),
            passed: true,
            evidence: releases::managed::ContentDigest::Sha256("d".repeat(64)),
        }],
        artifacts: vec![Artifact {
            name: "app.tar.gz".into(),
            digest: releases::managed::ContentDigest::Sha256("e".repeat(64)),
            size: 42,
        }],
    };
    assert!(
        store
            .finish_build(
                "tenant",
                "project",
                &build.id,
                &stale.token,
                111,
                outcome.clone()
            )
            .is_err()
    );
    assert!(
        store
            .finish_build(
                "other",
                "project",
                &build.id,
                &claim.token,
                111,
                outcome.clone()
            )
            .is_err()
    );
    assert!(
        store
            .finish_build(
                "tenant",
                "project",
                &build.id,
                &claim.token,
                111,
                Outcome::Succeeded {
                    checks: vec![],
                    artifacts: vec![]
                }
            )
            .is_err()
    );
    let mut unsafe_path = outcome.clone();
    if let Outcome::Succeeded { artifacts, .. } = &mut unsafe_path {
        artifacts[0].name = "../outside".into();
    }
    assert!(
        store
            .finish_build(
                "tenant",
                "project",
                &build.id,
                &claim.token,
                111,
                unsafe_path
            )
            .is_err()
    );
    let receipt = store
        .finish_build(
            "tenant",
            "project",
            &build.id,
            &claim.token,
            111,
            outcome.clone(),
        )
        .unwrap();
    assert_eq!(receipt.worker, "current");
    assert_eq!(receipt.completed_at, 111);
    let recorded = store
        .find_build("tenant", "project", &build.id)
        .unwrap()
        .unwrap();
    assert!(recorded.queued_at.is_some());
    assert_eq!(recorded.started_at, Some(100));
    assert_eq!(recorded.finished_at, Some(111));
    assert!(
        !store
            .renew_build("tenant", "project", &build.id, &claim.token, 112, 30)
            .unwrap()
    );
    drop(store);
    let store = Store::open(path).unwrap();
    assert_eq!(
        store
            .finish_build("tenant", "project", &build.id, &claim.token, 200, outcome)
            .unwrap(),
        receipt
    );
    assert_eq!(
        store
            .find_build("tenant", "project", &build.id)
            .unwrap()
            .unwrap()
            .finished_at,
        Some(111)
    );
    assert_eq!(
        store.build_result("tenant", "project", &build.id).unwrap(),
        Some(receipt)
    );
    assert!(
        store
            .build_result("tenant", "other", &build.id)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .finish_build(
                "tenant",
                "project",
                &build.id,
                &claim.token,
                200,
                Outcome::Failed {
                    code: "execution_failed".into()
                }
            )
            .is_err()
    );
    assert!(
        store
            .claim_build("tenant", "project", &build.id, "again", 200, 30)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .find_build("tenant", "project", &build.id)
            .unwrap()
            .unwrap()
            .state,
        State::Succeeded
    );
}

#[test]
fn retained_artifacts_survive_restart_and_refuse_conflicting_bytes() {
    use sha2::{Digest, Sha256};
    let directory = tempfile::tempdir().unwrap();
    let store = ArtifactStore::open(directory.path(), 1024).unwrap();
    let artifact = Artifact {
        name: "fixture.txt".into(),
        size: 7,
        digest: releases::managed::ContentDigest::Sha256(hex::encode(Sha256::digest(b"fixture"))),
    };
    assert!(
        store
            .retain("tenant", "project", &artifact, &b"invalid"[..])
            .is_err()
    );
    let path = store
        .retain("tenant", "project", &artifact, &b"fixture"[..])
        .unwrap();
    drop(store);
    let store = ArtifactStore::open(directory.path(), 1024).unwrap();
    assert_eq!(store.verify("tenant", "project", &artifact).unwrap(), path);
    assert!(store.verify("other", "project", &artifact).is_err());
    assert_eq!(
        store
            .retain("tenant", "project", &artifact, std::io::empty())
            .unwrap(),
        path
    );
    std::fs::write(&path, b"corrupt").unwrap();
    assert!(
        store
            .retain("tenant", "project", &artifact, &b"fixture"[..])
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"corrupt");
    let mut too_large = artifact.clone();
    too_large.size = 1025;
    assert!(
        store
            .retain("tenant", "project", &too_large, std::io::empty())
            .is_err()
    );
}

#[test]
fn publication_status_is_separate_scoped_and_recovers_without_rebuilding() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("release.db");
    let store = Store::open(&path).unwrap();
    let source_id = store.record_source(&source()).unwrap();
    let mut config = configuration();
    config.mode = Mode::Publish;
    let mut project: releases::managed::Project = serde_json::from_value(serde_json::json!({
        "source": {"provider":"our_git", "tenant_id":"tenant", "project_id":"project", "repository_id":"repo", "remote":"/unused", "branch":"main", "credential_env":null},
        "mode":"publish", "revision":1, "recipe":"ci/dagger.json", "platform":"linux/amd64", "required_checks":["test"]
    })).unwrap();
    store.configure_project(&project).unwrap();
    let build = store
        .enqueue_build("tenant", "project", &source_id, config)
        .unwrap();
    let destination = "d".repeat(64);
    assert!(
        store
            .pending_publications("tenant", "project", &destination, 1, false)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .begin_publication("tenant", "project", &build.id, &destination)
            .is_err()
    );
    let claim = store
        .claim_build("tenant", "project", &build.id, "worker", 100, 30)
        .unwrap()
        .unwrap();
    let artifact = Artifact {
        name: "app".into(),
        digest: releases::managed::ContentDigest::Sha256("e".repeat(64)),
        size: 42,
    };
    store
        .finish_build(
            "tenant",
            "project",
            &build.id,
            &claim.token,
            101,
            Outcome::Succeeded {
                checks: vec![Check {
                    name: "test".into(),
                    passed: true,
                    evidence: releases::managed::ContentDigest::Sha256("c".repeat(64)),
                }],
                artifacts: vec![artifact.clone()],
            },
        )
        .unwrap();
    let pending = store
        .begin_publication("tenant", "project", &build.id, &destination)
        .unwrap();
    assert_eq!(
        store
            .pending_publications("tenant", "project", &destination, 1, false)
            .unwrap()
            .len(),
        1
    );
    assert!(
        store
            .pending_publications("other", "project", &destination, 1, false)
            .unwrap()
            .is_empty()
    );
    assert_eq!(pending.state, PublicationState::Pending);
    assert!(
        store
            .begin_publication("other", "project", &build.id, &destination)
            .is_err()
    );
    store
        .fail_publication("tenant", "project", &pending.id, "upload_failed")
        .unwrap();
    assert_eq!(
        store
            .find_build("tenant", "project", &build.id)
            .unwrap()
            .unwrap()
            .state,
        State::Succeeded
    );
    drop(store);
    let store = Store::open(path).unwrap();
    assert_eq!(
        store
            .pending_publications("tenant", "project", &destination, 1, false)
            .unwrap()
            .len(),
        1
    );
    let retry = store
        .begin_publication("tenant", "project", &build.id, &destination)
        .unwrap();
    assert_eq!(retry.id, pending.id);
    assert!(
        store
            .complete_publication("tenant", "project", &retry.id, vec![])
            .is_err()
    );
    let uploaded = PublishedArtifact {
        destination_id: destination.clone(),
        key: "immutable/app".into(),
        digest: artifact.digest,
        size: 42,
        etag: "etag".into(),
        version: None,
    };
    let done = store
        .complete_publication("tenant", "project", &retry.id, vec![uploaded.clone()])
        .unwrap();
    assert_eq!(done.state, PublicationState::Succeeded);
    assert_eq!(
        store
            .build_publications("tenant", "project", &build.id)
            .unwrap(),
        vec![done.clone()]
    );
    assert!(
        store
            .build_publications("other", "project", &build.id)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .pending_publications("tenant", "project", &destination, 1, false)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .pending_publications("tenant", "project", &"f".repeat(64), 1, false)
            .unwrap()
            .len(),
        1
    );
    project.mode = Mode::Disabled;
    project.revision = 2;
    store.configure_project(&project).unwrap();
    assert!(
        store
            .pending_publications("tenant", "project", &"f".repeat(64), 1, false)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .complete_publication("tenant", "project", &retry.id, vec![uploaded])
            .unwrap(),
        done
    );
    assert_eq!(
        store
            .fail_publication("tenant", "project", &retry.id, "stale_failure")
            .unwrap(),
        done
    );
    assert!(
        store
            .find_publication("tenant", "other", &retry.id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn pending_builds_survive_long_history_and_configuration_changes() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("release.db")).unwrap();
    let mut project: releases::managed::Project = serde_json::from_value(serde_json::json!({
        "source": {"provider":"our_git", "tenant_id":"tenant", "project_id":"project", "repository_id":"repo", "remote":"/unused", "branch":"main", "credential_env":null},
        "mode":"build_only", "revision":1, "recipe":"ci/dagger.json", "platform":"linux/amd64", "required_checks":["test"]
    })).unwrap();
    store.configure_project(&project).unwrap();
    let first_source = store.record_source(&source()).unwrap();
    let first = store
        .enqueue_build("tenant", "project", &first_source, configuration())
        .unwrap();
    for i in 0..105 {
        let mut revision = source();
        revision.commit_sha = format!("{i:040x}");
        let id = store.record_source(&revision).unwrap();
        let build = store
            .enqueue_build("tenant", "project", &id, configuration())
            .unwrap();
        let claim = store
            .claim_build("tenant", "project", &build.id, "worker", 1, 60)
            .unwrap()
            .unwrap();
        store
            .finish_build(
                "tenant",
                "project",
                &build.id,
                &claim.token,
                2,
                Outcome::Failed {
                    code: "fixture".into(),
                },
            )
            .unwrap();
    }
    assert_eq!(
        store.pending_builds("tenant", "project", 1).unwrap(),
        vec![first]
    );
    assert!(
        store
            .pending_builds("other", "project", 1)
            .unwrap()
            .is_empty()
    );
    assert!(store.pending_builds("tenant", "project", 0).is_err());
    project.revision = 2;
    store.configure_project(&project).unwrap();
    assert!(
        store
            .pending_builds("tenant", "project", 100)
            .unwrap()
            .is_empty()
    );
    let mut next_config = configuration();
    next_config.revision = 2;
    store
        .enqueue_build("tenant", "project", &first_source, next_config)
        .unwrap();
    assert_eq!(
        store
            .pending_builds("tenant", "project", 100)
            .unwrap()
            .len(),
        1
    );
    project.mode = Mode::Disabled;
    project.revision = 3;
    store.configure_project(&project).unwrap();
    assert!(
        store
            .pending_builds("tenant", "project", 100)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_newer_pending_or_successful_build_of_the_branch_supersedes_queued_ones() {
    let store = Store::open(":memory:").unwrap();
    let project: releases::managed::Project = serde_json::from_value(serde_json::json!({
        "source": {"provider":"our_git", "tenant_id":"tenant", "project_id":"project", "repository_id":"repo", "remote":"/unused", "branch":"main", "credential_env":null},
        "mode":"build_only", "revision":1, "recipe":"ci/dagger.json", "platform":"linux/amd64", "required_checks":["test"]
    })).unwrap();
    store.configure_project(&project).unwrap();
    let enqueue = |n: u32| {
        let mut revision = source();
        revision.commit_sha = format!("{n:040x}");
        let id = store.record_source(&revision).unwrap();
        store
            .enqueue_build("tenant", "project", &id, configuration())
            .unwrap()
    };
    let backlog: Vec<_> = (1..=3).map(enqueue).collect();
    let pending = || -> Vec<String> {
        store
            .pending_builds("tenant", "project", 100)
            .unwrap()
            .into_iter()
            .map(|build| build.id)
            .collect()
    };
    let reported = |build: &releases::managed::Build| {
        let stored = store
            .find_build("tenant", "project", &build.id)
            .unwrap()
            .unwrap();
        store.reported_state("tenant", "project", &stored).unwrap()
    };
    // A backlog of queued commits builds only the branch head.
    assert_eq!(pending(), vec![backlog[2].id.clone()]);
    assert_eq!(
        backlog.iter().map(reported).collect::<Vec<_>>(),
        [State::Superseded, State::Superseded, State::Queued]
    );
    // A build already claimed by a worker stays visible so it can finish.
    store
        .claim_build("tenant", "project", &backlog[0].id, "worker", 1, 60)
        .unwrap()
        .unwrap();
    assert_eq!(
        pending(),
        vec![backlog[0].id.clone(), backlog[2].id.clone()]
    );
    // When the head fails, the newest earlier commit becomes buildable again.
    let head = store
        .claim_build("tenant", "project", &backlog[2].id, "worker", 1, 60)
        .unwrap()
        .unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            &backlog[2].id,
            &head.token,
            2,
            Outcome::Failed {
                code: "fixture".into(),
            },
        )
        .unwrap();
    assert_eq!(
        pending(),
        vec![backlog[0].id.clone(), backlog[1].id.clone()]
    );
    assert_eq!(
        backlog.iter().map(reported).collect::<Vec<_>>(),
        [State::Running, State::Queued, State::Failed]
    );
    // Queued work for settings that are no longer current is superseded too.
    let mut changed = project;
    changed.revision = 2;
    store.configure_project(&changed).unwrap();
    assert_eq!(reported(&backlog[1]), State::Superseded);
}

#[test]
fn build_variable_snapshots_are_immutable_and_part_of_execution_identity() {
    let store = Store::open(":memory:").unwrap();
    let source_id = store.record_source(&source()).unwrap();
    let original = configuration();
    let legacy_json = serde_json::to_value(&original).unwrap();
    assert!(legacy_json.get("variables").is_none());
    assert!(legacy_json.get("environment").is_none());
    let replay: Configuration = serde_json::from_value(legacy_json).unwrap();
    let first = store
        .enqueue_build("tenant", "project", &source_id, original)
        .unwrap();
    assert_eq!(
        store
            .enqueue_build("tenant", "project", &source_id, replay)
            .unwrap()
            .id,
        first.id
    );
    let mut changed = configuration();
    changed.environment = "staging".into();
    changed
        .variables
        .insert("BUILD_MESSAGE".into(), "literal ' \" $() ; value".into());
    let with_variables = store
        .enqueue_build("tenant", "project", &source_id, changed.clone())
        .unwrap();
    assert_ne!(first.id, with_variables.id);
    assert_eq!(
        store
            .enqueue_build("tenant", "project", &source_id, changed.clone())
            .unwrap()
            .id,
        with_variables.id
    );
    changed
        .variables
        .insert("BUILD_MESSAGE".into(), "updated".into());
    assert_ne!(
        store
            .enqueue_build("tenant", "project", &source_id, changed.clone())
            .unwrap()
            .id,
        with_variables.id
    );
    assert_eq!(
        store
            .find_build("tenant", "project", &with_variables.id)
            .unwrap()
            .unwrap()
            .configuration
            .variables["BUILD_MESSAGE"],
        "literal ' \" $() ; value"
    );
    changed
        .variables
        .insert("INVALID-NAME".into(), "value".into());
    assert!(
        store
            .enqueue_build("tenant", "project", &source_id, changed)
            .is_err()
    );
}

#[test]
fn post_build_steps_keep_identity_fence_retries_and_gate_deployment() {
    use releases::managed::{ActionState, Bindings, Phase, Project};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("actions.db");
    let store = Store::open(&path).unwrap();
    let mut config = configuration();
    config.mode = Mode::Deploy;
    config.publication = Some(Bindings::default());
    config.deployment = Some(Bindings::default());
    let project:Project=serde_json::from_value(serde_json::json!({"source":{"provider":"our_git","tenant_id":"tenant","project_id":"project","repository_id":"repo","remote":"/unused","branch":"main"},"mode":"deploy","revision":1,"recipe":config.recipe,"platform":config.platform,"required_checks":config.required_checks,"publication":{},"deployment":{}})).unwrap();
    store.configure_project(&project).unwrap();
    let source_id = store.record_source(&source()).unwrap();
    let build = store
        .enqueue_build("tenant", "project", &source_id, config)
        .unwrap();
    // This fixture supplies the selection normally recorded by Project::reconcile.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "INSERT INTO managed_deployment_targets(tenant_id,project_id,revision,observation,build_id) VALUES('tenant','project',1,'fixture',?1)",
            [&build.id],
        )
        .unwrap();
    assert!(
        store
            .pending_actions("tenant", "project", 10)
            .unwrap()
            .is_empty()
    );
    let claim = store
        .claim_build("tenant", "project", &build.id, "builder", 1, 60)
        .unwrap()
        .unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            &build.id,
            &claim.token,
            2,
            Outcome::Succeeded {
                checks: vec![Check {
                    name: "test".into(),
                    passed: true,
                    evidence: releases::managed::ContentDigest::Sha256("d".repeat(64)),
                }],
                artifacts: vec![],
            },
        )
        .unwrap();
    assert!(
        store
            .pending_publications("tenant", "project", &"e".repeat(64), 1, false)
            .unwrap()
            .is_empty()
    );
    let retained = store
        .pending_publications("tenant", "project", &"e".repeat(64), 1, true)
        .unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].id, build.id);
    let actions = store.pending_actions("tenant", "project", 10).unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].phase, Phase::Publication);
    let first = store
        .claim_action("tenant", "project", &actions[0].id, "publisher", 3, 60)
        .unwrap()
        .unwrap();
    assert!(
        store
            .claim_action("other", "project", &first.action.id, "other", 4, 60)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .claim_action("tenant", "project", &first.action.id, "publisher", 4, 60)
            .unwrap()
            .unwrap()
            .token,
        first.token
    );
    let resumed = Store::open(&path).unwrap();
    let recovered = resumed
        .claim_action("tenant", "project", &first.action.id, "publisher", 63, 60)
        .unwrap()
        .unwrap();
    assert_ne!(first.token, recovered.token);
    assert_eq!(first.action.attempt, recovered.action.attempt);
    assert!(
        !resumed
            .has_live_action_claim("tenant", "project", &first.action.id, &first.token, 64)
            .unwrap()
    );
    let mut failed = recovered.action.clone();
    failed.state = ActionState::Failed;
    failed.failure_code = Some("execution_failed".into());
    failed.logs = vec![Artifact {
        name: "publication.log".into(),
        digest: releases::managed::ContentDigest::Sha256("f".repeat(64)),
        size: 0,
    }];
    resumed
        .complete_action(
            "tenant",
            "project",
            &failed.id,
            &recovered.token,
            64,
            &failed,
        )
        .unwrap();
    let retry = resumed
        .claim_action("tenant", "project", &failed.id, "publisher", 65, 60)
        .unwrap()
        .unwrap();
    assert_eq!(retry.action.attempt, 2);
    assert_eq!(retry.action.id, first.action.id);
    let mut succeeded = retry.action.clone();
    succeeded.state = ActionState::Succeeded;
    succeeded.logs = failed.logs;
    resumed
        .complete_action(
            "tenant",
            "project",
            &succeeded.id,
            &retry.token,
            66,
            &succeeded,
        )
        .unwrap();
    let next = resumed.pending_actions("tenant", "project", 10).unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].phase, Phase::Deployment);
    assert_eq!(
        resumed
            .recent_builds("tenant", "project", 10)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn source_inputs_participate_in_build_identity_and_cannot_cross_tenants() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("releases.db")).unwrap();
    let revision = source();
    let id = store.record_source(&revision).unwrap();
    let first = store
        .enqueue_build("tenant", "project", &id, configuration())
        .unwrap();
    let mut config = configuration();
    config.source_inputs.insert("sdk".into(), revision.clone());
    let pinned = store
        .enqueue_build("tenant", "project", &id, config.clone())
        .unwrap();
    assert_ne!(pinned.id, first.id);
    assert_eq!(pinned.configuration.source_inputs["sdk"], revision);
    config.source_inputs.get_mut("sdk").unwrap().tenant_id = "other".into();
    assert!(
        store
            .enqueue_build("tenant", "project", &id, config)
            .is_err()
    );
}

#[test]
fn artifact_inputs_require_success_exact_bytes_and_the_same_tenant() {
    use releases::managed::ArtifactInput;
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("release.db")).unwrap();
    let source_id = store.record_source(&source()).unwrap();
    let build = store
        .enqueue_build("tenant", "project", &source_id, configuration())
        .unwrap();
    let artifact = Artifact {
        name: "component.tar.gz".into(),
        digest: releases::managed::ContentDigest::Sha256(hex::encode(Sha256::digest(b"ok"))),
        size: 2,
    };
    let mut inputs = std::collections::BTreeMap::from([(
        "component".into(),
        ArtifactInput {
            project_id: "project".into(),
            build_id: build.id.clone(),
            receipt_sha256: "0".repeat(64),
            artifacts: vec![artifact.clone()],
        },
    )]);
    assert!(store.validate_artifact_inputs("tenant", &inputs).is_err());
    let claim = store
        .claim_build("tenant", "project", &build.id, "worker", 10, 60)
        .unwrap()
        .unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            &build.id,
            &claim.token,
            11,
            Outcome::Succeeded {
                checks: vec![Check {
                    name: "test".into(),
                    passed: true,
                    evidence: releases::managed::ContentDigest::Sha256("e".repeat(64)),
                }],
                artifacts: vec![artifact],
            },
        )
        .unwrap();
    let finished = store
        .find_build("tenant", "project", &build.id)
        .unwrap()
        .unwrap();
    let receipt = store
        .build_result("tenant", "project", &build.id)
        .unwrap()
        .unwrap();
    let bytes = releases::managed::artifact_input_receipt(&finished, &receipt).unwrap();
    inputs.get_mut("component").unwrap().receipt_sha256 = hex::encode(Sha256::digest(&bytes));
    store.validate_artifact_inputs("tenant", &inputs).unwrap();
    assert!(store.validate_artifact_inputs("other", &inputs).is_err());
    let incoming = tempfile::tempdir().unwrap();
    let directory = incoming.path().join("component");
    std::fs::create_dir_all(directory.join("artifacts")).unwrap();
    std::fs::write(directory.join("receipt.json"), &bytes).unwrap();
    let artifact_path = directory.join("artifacts/component.tar.gz");
    std::fs::write(&artifact_path, b"ok").unwrap();
    let mut assembly = build.clone();
    assembly.configuration.artifact_inputs = inputs.clone();
    let stage = || {
        releases::managed::DaggerRunner::new(
            std::env::current_exe().unwrap(),
            "native:///fixture".into(),
            std::time::Duration::from_secs(1),
            1024,
        )
        .unwrap()
        .with_artifact_inputs(&assembly, incoming.path())
    };
    assert!(stage().is_ok());
    std::fs::write(&artifact_path, b"no").unwrap();
    assert!(stage().is_err());
    std::fs::write(&artifact_path, b"ok").unwrap();
    std::fs::write(directory.join("receipt.json"), b"{}").unwrap();
    assert!(stage().is_err());

    inputs.get_mut("component").unwrap().artifacts[0].size += 1;
    assert!(store.validate_artifact_inputs("tenant", &inputs).is_err());
}

#[test]
fn concurrent_action_polls_create_each_action_once_and_idle_polls_skip_the_write_lock() {
    use releases::managed::{Bindings, Phase, Project};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("actions.db");
    let store = Store::open(&path).unwrap();
    let mut config = configuration();
    config.mode = Mode::Publish;
    config.publication = Some(Bindings::default());
    let project:Project=serde_json::from_value(serde_json::json!({"source":{"provider":"our_git","tenant_id":"tenant","project_id":"project","repository_id":"repo","remote":"/unused","branch":"main"},"mode":"publish","revision":1,"recipe":config.recipe,"platform":config.platform,"required_checks":config.required_checks,"publication":{}})).unwrap();
    store.configure_project(&project).unwrap();
    let source_id = store.record_source(&source()).unwrap();
    let build = store
        .enqueue_build("tenant", "project", &source_id, config)
        .unwrap();
    let claim = store
        .claim_build("tenant", "project", &build.id, "builder", 1, 60)
        .unwrap()
        .unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            &build.id,
            &claim.token,
            2,
            Outcome::Succeeded {
                checks: vec![Check {
                    name: "test".into(),
                    passed: true,
                    evidence: releases::managed::ContentDigest::Sha256("d".repeat(64)),
                }],
                artifacts: vec![],
            },
        )
        .unwrap();
    drop(store);

    let pollers = 8;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(pollers));
    let polls = (0..pollers)
        .map(|_| {
            let barrier = barrier.clone();
            let path = path.clone();
            std::thread::spawn(move || {
                let store = Store::open(&path).unwrap();
                barrier.wait();
                (0..5)
                    .map(|_| {
                        store
                            .pending_actions("tenant", "project", 10)
                            .unwrap()
                            .into_iter()
                            .map(|action| (action.id, action.phase, action.attempt))
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect::<Vec<_>>();
    let expected = vec![(
        releases::managed::Action::identity(&build.id, Phase::Publication),
        Phase::Publication,
        0,
    )];
    for poll in polls {
        for result in poll.join().unwrap() {
            assert_eq!(result, expected);
        }
    }

    let raw = rusqlite::Connection::open(&path).unwrap();
    let count = |sql: &str| -> i64 { raw.query_row(sql, [], |row| row.get(0)).unwrap() };
    assert_eq!(count("SELECT count(*) FROM managed_actions"), 1);
    assert_eq!(
        count("SELECT count(*) FROM managed_telemetry WHERE operation='publication.queued'"),
        1
    );
    let plan: String = raw
        .query_row(
            "EXPLAIN QUERY PLAN SELECT record_json FROM managed_builds WHERE tenant_id=?1 AND project_id=?2 AND json_extract(record_json,'$.state')='succeeded' AND json_extract(record_json,'$.configuration.revision')=?3 ORDER BY rowid",
            rusqlite::params!["tenant", "project", 1],
            |row| row.get(3),
        )
        .unwrap();
    assert!(plan.contains("managed_builds_revision_state"), "{plan}");
    let plan: String = raw
        .query_row(
            "EXPLAIN QUERY PLAN SELECT record_json FROM managed_publications WHERE tenant_id=?1 AND project_id=?2 AND json_extract(record_json,'$.build_id')=?3 ORDER BY rowid DESC LIMIT 20",
            rusqlite::params!["tenant", "project", build.id],
            |row| row.get(3),
        )
        .unwrap();
    assert!(plan.contains("managed_publications_build"), "{plan}");

    // Another writer holds the lock; an idle poll still answers at once.
    raw.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = std::time::Instant::now();
    let store = Store::open(&path).unwrap();
    assert_eq!(
        store
            .pending_actions("tenant", "project", 10)
            .unwrap()
            .len(),
        1
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    raw.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn execution_capacity_is_atomic_across_projects_and_recovers_without_double_counting() {
    use releases::managed::ExecutionCapacity;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("capacity.db");
    let store = Store::open(&path).unwrap();
    let builds: Vec<_> = (0..8)
        .map(|index| {
            let mut source = source();
            source.project_id = format!("project-{index}");
            let source_id = store.record_source(&source).unwrap();
            store
                .enqueue_build("tenant", &source.project_id, &source_id, configuration())
                .unwrap()
        })
        .collect();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(builds.len()));
    let workers: Vec<_> = builds
        .iter()
        .cloned()
        .map(|build| {
            let path = path.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let store = Store::open(path).unwrap();
                let execution = ExecutionCapacity {
                    binding: format!("{}-alias", build.source.project_id),
                    capacity_key: "shared-linux".into(),
                    concurrency: 2,
                };
                barrier.wait();
                store
                    .claim_build_with_execution(
                        "tenant",
                        &build.source.project_id,
                        &build.id,
                        "operation",
                        100,
                        30,
                        Some(&execution),
                    )
                    .unwrap()
            })
        })
        .collect();
    let claims: Vec<_> = workers
        .into_iter()
        .filter_map(|worker| worker.join().unwrap())
        .collect();
    assert_eq!(
        claims.len(),
        2,
        "aliases and projects share the same two slots"
    );
    let claim = &claims[0];
    let assignment = claim.execution.as_ref().unwrap();
    let recovered = store
        .recover_build_claim(
            "tenant",
            &claim.build.source.project_id,
            &claim.build.id,
            "operation",
            101,
        )
        .unwrap()
        .unwrap();
    assert_eq!(recovered.token, claim.token);
    assert_eq!(recovered.expires_at, 130);
    assert_eq!(recovered.execution.as_ref(), Some(assignment));
    assert!(
        store
            .recover_build_claim(
                "other",
                &claim.build.source.project_id,
                &claim.build.id,
                "operation",
                101
            )
            .unwrap()
            .is_none()
    );
    let unclaimed = builds
        .iter()
        .find(|build| !claims.iter().any(|claim| claim.build.id == build.id))
        .unwrap();
    let same = ExecutionCapacity {
        binding: "another-alias".into(),
        capacity_key: "shared-linux".into(),
        concurrency: 2,
    };
    assert!(
        store
            .claim_build_with_execution(
                "tenant",
                &unclaimed.source.project_id,
                &unclaimed.id,
                "other",
                101,
                30,
                Some(&same)
            )
            .unwrap()
            .is_none()
    );
    let fallback = ExecutionCapacity {
        binding: "mac".into(),
        capacity_key: "mac-host".into(),
        concurrency: 1,
    };
    let moved = store
        .claim_build_with_execution(
            "tenant",
            &claim.build.source.project_id,
            &claim.build.id,
            "replacement",
            130,
            30,
            Some(&fallback),
        )
        .unwrap()
        .unwrap();
    assert_ne!(moved.token, claim.token);
    assert_eq!(moved.execution.unwrap().binding, "mac");
    assert!(
        !store
            .renew_build(
                "tenant",
                &claim.build.source.project_id,
                &claim.build.id,
                &claim.token,
                131,
                30
            )
            .unwrap()
    );
    assert!(
        store
            .claim_build_with_execution(
                "tenant",
                &unclaimed.source.project_id,
                &unclaimed.id,
                "other",
                130,
                30,
                Some(&same)
            )
            .unwrap()
            .is_some()
    );
}

#[test]
fn build_and_action_share_capacity_and_completion_releases_it() {
    use releases::managed::{Bindings, ExecutionCapacity, Project};
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("capacity.db")).unwrap();
    let mut config = configuration();
    config.mode = Mode::Publish;
    config.publication = Some(Bindings::default());
    let project:Project=serde_json::from_value(serde_json::json!({"source":{"provider":"our_git","tenant_id":"tenant","project_id":"project","repository_id":"repo","remote":"/unused","branch":"main"},"mode":"publish","revision":1,"recipe":config.recipe,"platform":config.platform,"required_checks":config.required_checks,"publication":{}})).unwrap();
    store.configure_project(&project).unwrap();
    let source_id = store.record_source(&source()).unwrap();
    let build = store
        .enqueue_build("tenant", "project", &source_id, config)
        .unwrap();
    let execution = ExecutionCapacity {
        binding: "linux".into(),
        capacity_key: "shared".into(),
        concurrency: 1,
    };
    let claim = store
        .claim_build_with_execution(
            "tenant",
            "project",
            &build.id,
            "build",
            1,
            60,
            Some(&execution),
        )
        .unwrap()
        .unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            &build.id,
            &claim.token,
            2,
            Outcome::Succeeded {
                checks: vec![Check {
                    name: "test".into(),
                    passed: true,
                    evidence: releases::managed::ContentDigest::Sha256("d".repeat(64)),
                }],
                artifacts: vec![],
            },
        )
        .unwrap();
    assert_eq!(
        store
            .execution_assignment("build", &build.id)
            .unwrap()
            .unwrap()
            .binding,
        "linux"
    );
    let action = store
        .pending_actions("tenant", "project", 10)
        .unwrap()
        .remove(0);
    let mut another = source();
    another.project_id = "other".into();
    let another_source = store.record_source(&another).unwrap();
    let another_build = store
        .enqueue_build("tenant", "other", &another_source, configuration())
        .unwrap();
    let busy = store
        .claim_build_with_execution(
            "tenant",
            "other",
            &another_build.id,
            "other",
            3,
            60,
            Some(&execution),
        )
        .unwrap()
        .unwrap();
    assert!(
        store
            .claim_action_with_execution(
                "tenant",
                "project",
                &action.id,
                "publish",
                3,
                60,
                Some(&execution)
            )
            .unwrap()
            .is_none()
    );
    let action_claim = store
        .claim_action_with_execution(
            "tenant",
            "project",
            &action.id,
            "publish",
            63,
            60,
            Some(&execution),
        )
        .unwrap()
        .unwrap();
    let recovered = store
        .recover_action_claim("tenant", "project", &action.id, "publish", 64)
        .unwrap()
        .unwrap();
    assert_eq!(recovered.token, action_claim.token);
    assert_eq!(recovered.expires_at, 123);
    assert!(
        store
            .claim_build_with_execution(
                "tenant",
                "other",
                &another_build.id,
                "new",
                64,
                60,
                Some(&execution)
            )
            .unwrap()
            .is_none()
    );
    assert!(
        !store
            .renew_build("tenant", "other", &another_build.id, &busy.token, 64, 30)
            .unwrap()
    );
}

#[test]
fn live_unassigned_leases_adopt_capacity_without_changing_their_fence() {
    use releases::managed::{Bindings, ExecutionCapacity, Project};
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("upgrade.db")).unwrap();
    let mut config = configuration();
    config.mode = Mode::Publish;
    config.publication = Some(Bindings::default());
    let project:Project=serde_json::from_value(serde_json::json!({"source":{"provider":"our_git","tenant_id":"tenant","project_id":"project","repository_id":"repo","remote":"/unused","branch":"main"},"mode":"publish","revision":1,"recipe":config.recipe,"platform":config.platform,"required_checks":config.required_checks,"publication":{}})).unwrap();
    store.configure_project(&project).unwrap();
    let source_id = store.record_source(&source()).unwrap();
    let build = store
        .enqueue_build("tenant", "project", &source_id, config)
        .unwrap();
    let original = store
        .claim_build("tenant", "project", &build.id, "owner", 10, 60)
        .unwrap()
        .unwrap();
    let provider = ExecutionCapacity {
        binding: "linux".into(),
        capacity_key: "host".into(),
        concurrency: 1,
    };
    assert!(
        store
            .claim_build_with_execution(
                "tenant",
                "project",
                &build.id,
                "other",
                11,
                60,
                Some(&provider)
            )
            .unwrap()
            .is_none()
    );
    let adopted = store
        .claim_build_with_execution(
            "tenant",
            "project",
            &build.id,
            "owner",
            11,
            3600,
            Some(&provider),
        )
        .unwrap()
        .unwrap();
    assert_eq!(adopted.token, original.token);
    assert_eq!(adopted.expires_at, original.expires_at);
    assert_eq!(
        store.execution_assignment("build", &build.id).unwrap(),
        adopted.execution
    );
    let elsewhere = ExecutionCapacity {
        binding: "elsewhere".into(),
        capacity_key: "elsewhere".into(),
        concurrency: 1,
    };
    assert!(
        store
            .claim_build_with_execution(
                "tenant",
                "project",
                &build.id,
                "owner",
                12,
                60,
                Some(&elsewhere)
            )
            .unwrap()
            .is_none()
    );
    store
        .finish_build(
            "tenant",
            "project",
            &build.id,
            &original.token,
            12,
            Outcome::Succeeded {
                checks: vec![Check {
                    name: "test".into(),
                    passed: true,
                    evidence: releases::managed::ContentDigest::Sha256("d".repeat(64)),
                }],
                artifacts: vec![],
            },
        )
        .unwrap();
    let action = store
        .pending_actions("tenant", "project", 10)
        .unwrap()
        .remove(0);
    let original = store
        .claim_action("tenant", "project", &action.id, "publisher", 13, 60)
        .unwrap()
        .unwrap();
    let mut another = source();
    another.project_id = "other".into();
    let another_id = store.record_source(&another).unwrap();
    let another = store
        .enqueue_build("tenant", "other", &another_id, configuration())
        .unwrap();
    store
        .claim_build_with_execution(
            "tenant",
            "other",
            &another.id,
            "occupant",
            14,
            2,
            Some(&provider),
        )
        .unwrap()
        .unwrap();
    assert!(
        store
            .claim_action_with_execution(
                "tenant",
                "project",
                &action.id,
                "publisher",
                15,
                60,
                Some(&provider)
            )
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .execution_assignment("action", &action.id)
            .unwrap()
            .is_none()
    );
    let adopted = store
        .claim_action_with_execution(
            "tenant",
            "project",
            &action.id,
            "publisher",
            16,
            3600,
            Some(&provider),
        )
        .unwrap()
        .unwrap();
    assert_eq!(adopted.token, original.token);
    assert_eq!(adopted.expires_at, original.expires_at);
    assert_eq!(adopted.action.attempt, original.action.attempt);
    assert_eq!(
        store.execution_assignment("action", &action.id).unwrap(),
        adopted.execution
    );
    assert!(
        store
            .claim_action_with_execution(
                "tenant",
                "project",
                &action.id,
                "publisher",
                17,
                60,
                Some(&elsewhere)
            )
            .unwrap()
            .is_none()
    );
}

#[test]
fn an_operator_abandons_a_running_build_and_frees_its_provider_at_once() {
    use releases::managed::{ABANDONED, Abandon, ExecutionCapacity};
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("abandon.db")).unwrap();
    let execution = ExecutionCapacity {
        binding: "linux".into(),
        capacity_key: "shared".into(),
        concurrency: 1,
    };
    let enqueue = |project: &str| {
        let mut revision = source();
        revision.project_id = project.into();
        let source_id = store.record_source(&revision).unwrap();
        store
            .enqueue_build("tenant", project, &source_id, configuration())
            .unwrap()
    };
    let stuck = enqueue("project");
    let waiting = enqueue("other");
    let claim = store
        .claim_build_with_execution(
            "tenant",
            "project",
            &stuck.id,
            "w1",
            10,
            3600,
            Some(&execution),
        )
        .unwrap()
        .unwrap();
    // The single slot is held: the other project's build cannot start.
    assert!(
        store
            .claim_build_with_execution(
                "tenant",
                "other",
                &waiting.id,
                "w2",
                20,
                60,
                Some(&execution)
            )
            .unwrap()
            .is_none()
    );

    let Abandon::Abandoned(receipt) = store
        .abandon_build("tenant", "project", &stuck.id, 30)
        .unwrap()
    else {
        panic!("a running build is abandoned");
    };
    assert_eq!(
        receipt.outcome,
        Outcome::Failed {
            code: ABANDONED.into()
        }
    );
    let build = store
        .find_build("tenant", "project", &stuck.id)
        .unwrap()
        .unwrap();
    assert_eq!((build.state, build.finished_at), (State::Failed, Some(30)));

    // Its worker is fenced: no renewal, no late result, no reclaim.
    assert!(
        !store
            .renew_build("tenant", "project", &stuck.id, &claim.token, 31, 60)
            .unwrap()
    );
    assert!(
        store
            .finish_build(
                "tenant",
                "project",
                &stuck.id,
                &claim.token,
                32,
                Outcome::Failed {
                    code: "timeout".into()
                }
            )
            .is_err()
    );
    assert!(
        store
            .claim_build_with_execution(
                "tenant",
                "project",
                &stuck.id,
                "w1",
                33,
                60,
                Some(&execution)
            )
            .unwrap()
            .is_none()
    );
    // The slot is free well before the abandoned lease would have expired.
    assert!(
        store
            .claim_build_with_execution(
                "tenant",
                "other",
                &waiting.id,
                "w2",
                34,
                60,
                Some(&execution)
            )
            .unwrap()
            .is_some()
    );

    // Repeating the request returns the same receipt and changes nothing.
    assert_eq!(
        store
            .abandon_build("tenant", "project", &stuck.id, 40)
            .unwrap(),
        Abandon::Abandoned(receipt)
    );
    assert_eq!(
        store
            .abandon_build("tenant", "project", "missing", 40)
            .unwrap(),
        Abandon::NotFound
    );
    assert_eq!(
        store
            .abandon_build("tenant", "elsewhere", &stuck.id, 40)
            .unwrap(),
        Abandon::NotFound
    );
}

#[test]
fn abandoning_leaves_finished_builds_alone_and_ends_queued_ones() {
    use releases::managed::Abandon;
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("abandon.db")).unwrap();
    let source_id = store.record_source(&source()).unwrap();
    let mut config = configuration();
    config.required_checks.clear();
    let finished = store
        .enqueue_build("tenant", "project", &source_id, config.clone())
        .unwrap();
    let claim = store
        .claim_build("tenant", "project", &finished.id, "w", 1, 60)
        .unwrap()
        .unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            &finished.id,
            &claim.token,
            2,
            Outcome::Failed {
                code: "tests_failed".into(),
            },
        )
        .unwrap();
    assert_eq!(
        store
            .abandon_build("tenant", "project", &finished.id, 3)
            .unwrap(),
        Abandon::AlreadyFinished
    );
    let result = store
        .build_result("tenant", "project", &finished.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        result.outcome,
        Outcome::Failed {
            code: "tests_failed".into()
        }
    );

    let mut later = source();
    later.commit_sha = "e".repeat(40);
    let later_source = store.record_source(&later).unwrap();
    let queued = store
        .enqueue_build("tenant", "project", &later_source, config)
        .unwrap();
    assert!(matches!(
        store
            .abandon_build("tenant", "project", &queued.id, 4)
            .unwrap(),
        Abandon::Abandoned(_)
    ));
    assert!(
        store
            .claim_build("tenant", "project", &queued.id, "w", 5, 60)
            .unwrap()
            .is_none()
    );
}

fn enrolled(store: &Store, mode: &str, revision: u64) {
    let project: releases::managed::Project = serde_json::from_value(serde_json::json!({
        "source": {"provider":"our_git", "tenant_id":"tenant", "project_id":"project", "repository_id":"repo", "remote":"/unused", "branch":"main", "credential_env":null},
        "mode":mode, "revision":revision, "recipe":"ci/dagger.json", "platform":"linux/amd64", "required_checks":["test"]
    })).unwrap();
    store.configure_project(&project).unwrap();
}

fn passed() -> Outcome {
    Outcome::Succeeded {
        checks: vec![releases::managed::Check {
            name: "test".into(),
            passed: true,
            evidence: releases::managed::ContentDigest::Sha256("d".repeat(64)),
        }],
        artifacts: Vec::new(),
    }
}

#[test]
fn an_expired_build_the_settings_no_longer_accept_is_closed_out() {
    use releases::managed::{CLOSED_BY_RELEASES, EXPIRED_SETTINGS_CHANGED, ExecutionCapacity};
    let store = Store::open(":memory:").unwrap();
    enrolled(&store, "build_only", 1);
    let source_id = store.record_source(&source()).unwrap();
    let stuck = store
        .enqueue_build("tenant", "project", &source_id, configuration())
        .unwrap();
    let execution = ExecutionCapacity {
        binding: "linux".into(),
        capacity_key: "shared".into(),
        concurrency: 1,
    };
    let claim = store
        .claim_build_with_execution(
            "tenant",
            "project",
            &stuck.id,
            "w1",
            10,
            60,
            Some(&execution),
        )
        .unwrap()
        .unwrap();
    // The settings move on while the worker runs, and the worker then dies.
    enrolled(&store, "build_only", 2);
    // One second before the lease ends the build is still the worker's.
    assert!(
        store
            .close_unfinishable_builds("tenant", "project", 69)
            .unwrap()
            .is_empty()
    );
    // The lease ends at 70: no claim can take the build again, so it closes.
    assert!(
        store
            .claim_build_with_execution(
                "tenant",
                "project",
                &stuck.id,
                "w2",
                70,
                60,
                Some(&execution)
            )
            .unwrap()
            .is_none()
    );
    let closed = store
        .close_unfinishable_builds("tenant", "project", 70)
        .unwrap();
    assert_eq!(closed.len(), 1);
    assert_eq!(
        (closed[0].id.as_str(), closed[0].code),
        (stuck.id.as_str(), EXPIRED_SETTINGS_CHANGED)
    );
    let build = store
        .find_build("tenant", "project", &stuck.id)
        .unwrap()
        .unwrap();
    assert_eq!((build.state, build.finished_at), (State::Failed, Some(70)));
    let receipt = store
        .build_result("tenant", "project", &stuck.id)
        .unwrap()
        .unwrap();
    assert_eq!(receipt.worker, CLOSED_BY_RELEASES);
    assert_eq!(
        receipt.outcome,
        Outcome::Failed {
            code: EXPIRED_SETTINGS_CHANGED.into()
        }
    );
    // The dead worker stays fenced and the build leaves the queue.
    assert!(
        !store
            .renew_build("tenant", "project", &stuck.id, &claim.token, 71, 60)
            .unwrap()
    );
    assert!(
        store
            .finish_build("tenant", "project", &stuck.id, &claim.token, 71, passed())
            .is_err()
    );
    assert!(
        store
            .pending_builds("tenant", "project", 100)
            .unwrap()
            .is_empty()
    );
    // Repeating the pass changes nothing.
    assert!(
        store
            .close_unfinishable_builds("tenant", "project", 200)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .build_result("tenant", "project", &stuck.id)
            .unwrap()
            .unwrap(),
        receipt
    );

    // Its provider slot serves the new revision's build.
    let mut config = configuration();
    config.revision = 2;
    let current = store
        .enqueue_build("tenant", "project", &source_id, config)
        .unwrap();
    assert!(
        store
            .claim_build_with_execution(
                "tenant",
                "project",
                &current.id,
                "w2",
                72,
                60,
                Some(&execution)
            )
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_live_build_is_never_closed_out_and_finishes_normally() {
    let store = Store::open(":memory:").unwrap();
    enrolled(&store, "build_only", 1);
    let source_id = store.record_source(&source()).unwrap();
    let running = store
        .enqueue_build("tenant", "project", &source_id, configuration())
        .unwrap();
    let claim = store
        .claim_build("tenant", "project", &running.id, "w1", 10, 60)
        .unwrap()
        .unwrap();
    // Even settings that no longer accept the build leave a live lease alone.
    enrolled(&store, "disabled", 2);
    assert!(
        store
            .close_unfinishable_builds("tenant", "project", 50)
            .unwrap()
            .is_empty()
    );
    // A renewal keeps it live past the first expiry.
    assert!(
        store
            .renew_build("tenant", "project", &running.id, &claim.token, 55, 60)
            .unwrap()
    );
    assert!(
        store
            .close_unfinishable_builds("tenant", "project", 100)
            .unwrap()
            .is_empty()
    );
    let receipt = store
        .finish_build(
            "tenant",
            "project",
            &running.id,
            &claim.token,
            110,
            passed(),
        )
        .unwrap();
    assert_eq!(receipt.worker, "w1");
    assert_eq!(receipt.outcome, passed());
    assert!(
        store
            .close_unfinishable_builds("tenant", "project", 1000)
            .unwrap()
            .is_empty()
    );
    let build = store
        .find_build("tenant", "project", &running.id)
        .unwrap()
        .unwrap();
    assert_eq!(build.state, State::Succeeded);
}

#[test]
fn after_a_restart_an_expired_build_still_accepted_is_claimed_again_not_closed() {
    let store = Store::open(":memory:").unwrap();
    enrolled(&store, "build_only", 1);
    let source_id = store.record_source(&source()).unwrap();
    let build = store
        .enqueue_build("tenant", "project", &source_id, configuration())
        .unwrap();
    store
        .claim_build("tenant", "project", &build.id, "before-restart", 10, 60)
        .unwrap()
        .unwrap();
    // The controller restarted and its worker is gone; the settings did not change.
    assert!(
        store
            .close_unfinishable_builds("tenant", "project", 500)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.pending_builds("tenant", "project", 100).unwrap()[0].id,
        build.id
    );
    let again = store
        .claim_build("tenant", "project", &build.id, "after-restart", 500, 60)
        .unwrap()
        .unwrap();
    store
        .finish_build("tenant", "project", &build.id, &again.token, 510, passed())
        .unwrap();
    assert_eq!(
        store
            .find_build("tenant", "project", &build.id)
            .unwrap()
            .unwrap()
            .state,
        State::Succeeded
    );
}

#[test]
fn close_out_names_a_disabled_project_and_skips_a_project_with_no_record() {
    use releases::managed::EXPIRED_PROJECT_DISABLED;
    let store = Store::open(":memory:").unwrap();
    let source_id = store.record_source(&source()).unwrap();
    let build = store
        .enqueue_build("tenant", "project", &source_id, configuration())
        .unwrap();
    store
        .claim_build("tenant", "project", &build.id, "w1", 10, 60)
        .unwrap()
        .unwrap();
    // Without a project record a claim still accepts the build.
    assert!(
        store
            .close_unfinishable_builds("tenant", "project", 100)
            .unwrap()
            .is_empty()
    );
    enrolled(&store, "build_only", 1);
    enrolled(&store, "disabled", 2);
    let closed = store
        .close_unfinishable_builds("tenant", "project", 100)
        .unwrap();
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].code, EXPIRED_PROJECT_DISABLED);
    // Other projects in the tenant are not touched by this project's pass.
    assert!(
        store
            .close_unfinishable_builds("tenant", "other", 100)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .close_unfinishable_builds("tenant", "project", -1)
            .is_err()
    );
}
