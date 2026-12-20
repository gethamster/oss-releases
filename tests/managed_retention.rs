use releases::{
    managed::{Artifact, ArtifactStore, Configuration, Mode, Outcome, RETAINED_SUCCESSFUL_BUILDS},
    source::MergedRevision,
    store::Store,
};
use sha2::{Digest, Sha256};

fn spool_bytes(root: &std::path::Path) -> u64 {
    std::fs::read_dir(root)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let metadata = std::fs::symlink_metadata(entry.path()).unwrap();
            if metadata.is_dir() {
                spool_bytes(&entry.path())
            } else if metadata.is_file() {
                metadata.len()
            } else {
                0
            }
        })
        .sum()
}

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

fn configuration(sequence: usize) -> Configuration {
    Configuration {
        preparation: None,
        mode: Mode::BuildOnly,
        revision: 1,
        repository_id: "repo".into(),
        branch: "main".into(),
        recipe: "ci/dagger.json".into(),
        recipe_sha256: "c".repeat(64),
        platform: "linux/amd64".into(),
        required_checks: vec![],
        environment: String::new(),
        // Distinct variables keep each queued build from deduplicating.
        variables: [("SEQUENCE".to_string(), sequence.to_string())].into(),
        source_inputs: Default::default(),
        declared_source_inputs: Default::default(),
        artifact_inputs: Default::default(),
        secrets: Default::default(),
        publication: None,
        deployment: None,
    }
}

fn artifact(bytes: &[u8]) -> Artifact {
    Artifact {
        name: "binary".into(),
        digest: releases::managed::ContentDigest::Sha256(hex::encode(Sha256::digest(bytes))),
        size: bytes.len() as u64,
    }
}

/// Enqueue, retain and finish one successful build whose single output is `bytes`.
fn succeed(
    store: &Store,
    spool: &ArtifactStore,
    sequence: usize,
    bytes: &[u8],
) -> (String, Artifact) {
    let id = store.record_source(&source()).unwrap();
    let build = store
        .enqueue_build("tenant", "project", &id, configuration(sequence))
        .unwrap();
    let claim = store
        .claim_build("tenant", "project", &build.id, "worker", 1, 60)
        .unwrap()
        .unwrap();
    let output = artifact(bytes);
    spool.retain("tenant", "project", &output, bytes).unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            &build.id,
            &claim.token,
            2,
            Outcome::Succeeded {
                checks: vec![],
                artifacts: vec![output.clone()],
            },
        )
        .unwrap();
    (build.id, output)
}

#[test]
fn superseded_build_outputs_are_retired_and_shared_bytes_survive() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("release.db")).unwrap();
    let spool = ArtifactStore::open(root.path().join("artifacts"), 1 << 20).unwrap();
    let total = RETAINED_SUCCESSFUL_BUILDS + 2;
    // The oldest build shares its bytes with the newest, so they must survive.
    let builds: Vec<_> = (0..total)
        .map(|n| {
            let bytes = if n == 0 || n == total - 1 {
                b"shared".to_vec()
            } else {
                format!("output-{n}").into_bytes()
            };
            succeed(&store, &spool, n, &bytes)
        })
        .collect();

    assert_eq!(
        store
            .retire_superseded_builds("tenant", "project", &spool)
            .unwrap(),
        2
    );
    for (n, (id, output)) in builds.iter().enumerate() {
        let retired = n < 2;
        assert_eq!(
            store.preparation_artifacts_retired(id).unwrap(),
            retired,
            "build {n}"
        );
        assert!(
            store
                .build_result("tenant", "project", id)
                .unwrap()
                .is_some(),
            "receipts stay"
        );
        let kept = !retired || n == 0;
        assert_eq!(
            spool.verify("tenant", "project", output).is_ok(),
            kept,
            "build {n} bytes"
        );
    }
    // Retiring again is a no-op.
    assert_eq!(
        store
            .retire_superseded_builds("tenant", "project", &spool)
            .unwrap(),
        0
    );
}

#[test]
fn a_project_with_few_builds_keeps_everything() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("release.db")).unwrap();
    let spool = ArtifactStore::open(root.path().join("artifacts"), 1 << 20).unwrap();
    let builds: Vec<_> = (0..RETAINED_SUCCESSFUL_BUILDS)
        .map(|n| succeed(&store, &spool, n, format!("output-{n}").as_bytes()))
        .collect();
    assert_eq!(
        store
            .retire_superseded_builds("tenant", "project", &spool)
            .unwrap(),
        0
    );
    for (id, output) in &builds {
        assert!(!store.preparation_artifacts_retired(id).unwrap());
        assert!(spool.verify("tenant", "project", output).is_ok());
    }
}

/// A Publish project with built-in publication still queues a publication
/// action for every successful build of its revision, oldest first, and only
/// creates each action when the queue is next read. Retention must keep those
/// builds' bytes until their action succeeds, or the action can never finish.
#[test]
fn builds_awaiting_their_publication_action_are_kept_until_it_succeeds() {
    use releases::managed::{ActionState, Bindings, Project};
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("release.db")).unwrap();
    let spool = ArtifactStore::open(root.path().join("artifacts"), 1 << 20).unwrap();
    let project: Project = serde_json::from_value(serde_json::json!({
        "source": {"provider":"our_git","tenant_id":"tenant","project_id":"project","repository_id":"repo","remote":"/unused","branch":"main"},
        "mode":"publish","revision":1,"recipe":"ci/dagger.json","platform":"linux/amd64","required_checks":[],"publication":{}
    }))
    .unwrap();
    store.configure_project(&project).unwrap();
    let total = RETAINED_SUCCESSFUL_BUILDS + 2;
    let builds: Vec<_> = (0..total)
        .map(|n| {
            let mut revision = source();
            revision.commit_sha = format!("{n:040}");
            let id = store.record_source(&revision).unwrap();
            let mut config = configuration(n);
            config.mode = Mode::Publish;
            config.variables.clear();
            config.publication = Some(Bindings::default());
            let build = store
                .enqueue_build("tenant", "project", &id, config)
                .unwrap();
            let claim = store
                .claim_build("tenant", "project", &build.id, "worker", 1, 60)
                .unwrap()
                .unwrap();
            let bytes = format!("output-{n}").into_bytes();
            let output = artifact(&bytes);
            spool
                .retain("tenant", "project", &output, bytes.as_slice())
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
                        artifacts: vec![output],
                    },
                )
                .unwrap();
            build.id
        })
        .collect();

    // No action exists yet, but every build will be offered for publication.
    assert_eq!(
        store
            .retire_superseded_builds("tenant", "project", &spool)
            .unwrap(),
        0
    );

    // Publish the two oldest explicitly: the action queue prioritizes newer builds.
    // This test covers retention, independently of publication scheduling order.
    for build_id in builds.iter().take(2) {
        let action = store
            .pending_actions("tenant", "project", u32::try_from(total).unwrap())
            .unwrap()
            .into_iter()
            .find(|action| &action.build_id == build_id)
            .unwrap();
        let claim = store
            .claim_action("tenant", "project", &action.id, "publisher", 3, 60)
            .unwrap()
            .unwrap();
        let mut done = claim.action.clone();
        done.state = ActionState::Succeeded;
        done.logs = vec![artifact(b"publication log")];
        spool
            .retain("tenant", "project", &done.logs[0], &b"publication log"[..])
            .unwrap();
        store
            .complete_action("tenant", "project", &done.id, &claim.token, 4, &done)
            .unwrap();
    }
    let before_retirement = spool_bytes(&root.path().join("artifacts"));
    assert_eq!(
        store
            .retire_superseded_builds("tenant", "project", &spool)
            .unwrap(),
        2
    );
    for (n, id) in builds.iter().enumerate() {
        assert_eq!(
            store.preparation_artifacts_retired(id).unwrap(),
            n < 2,
            "build {n}"
        );
        assert_eq!(
            spool
                .verify(
                    "tenant",
                    "project",
                    &artifact(format!("output-{n}").as_bytes())
                )
                .is_ok(),
            n >= 2,
            "settled action history does not extend retired output lifetime"
        );
    }
    spool
        .verify("tenant", "project", &artifact(b"publication log"))
        .unwrap();
    let after_retirement = spool_bytes(&root.path().join("artifacts"));
    assert_eq!(
        before_retirement - after_retirement,
        2 * artifact(b"output-0").size
    );
    // The queue offers only builds whose bytes remain.
    let pending = store.pending_actions("tenant", "project", 100).unwrap();
    assert_eq!(pending.len(), total - 2);
    assert!(
        pending
            .iter()
            .all(|action| !builds[..2].contains(&action.build_id))
    );
}

#[test]
fn rejected_completion_orphan_waits_for_terminal_receipt() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("release.db")).unwrap();
    let spool = ArtifactStore::open(root.path().join("artifacts"), 4096).unwrap();
    let source = store.record_source(&source()).unwrap();
    let build = store
        .enqueue_build("tenant", "project", &source, configuration(999))
        .unwrap();
    let claim = store
        .claim_build("tenant", "project", &build.id, "worker", 1, 60)
        .unwrap()
        .unwrap();
    let bytes = b"persisted-before-completion";
    let orphan = artifact(bytes);
    let path = spool
        .retain("tenant", "project", &orphan, &bytes[..])
        .unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            &build.id,
            &claim.token,
            62,
            Outcome::Succeeded {
                checks: vec![],
                artifacts: vec![orphan.clone()],
            },
        )
        .unwrap_err();
    assert!(
        store
            .build_result("tenant", "project", &build.id)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
    spool.verify("tenant", "project", &orphan).unwrap();
    let recovery = store
        .claim_build("tenant", "project", &build.id, "recovery", 63, 60)
        .unwrap()
        .unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            &build.id,
            &recovery.token,
            64,
            Outcome::Failed {
                code: "abandoned_fixture".into(),
            },
        )
        .unwrap();
    store.configure_project(&build_only_project()).unwrap();
    let reclaimed = store
        .prune_unreceipted_artifacts("tenant", "project", &spool)
        .unwrap();
    assert_eq!(reclaimed, 27);
    assert!(!path.exists());
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
}

fn publication_project() -> releases::managed::Project {
    serde_json::from_value(serde_json::json!({
        "source": {"provider":"our_git","tenant_id":"tenant","project_id":"project","repository_id":"repo","remote":"/unused","branch":"main"},
        "mode":"publish","revision":1,"recipe":"ci/dagger.json","platform":"linux/amd64","required_checks":[],"publication":{}
    })).unwrap()
}

fn build_only_project() -> releases::managed::Project {
    let mut project = publication_project();
    project.mode = Mode::BuildOnly;
    project.publication = None;
    project
}

#[test]
fn no_result_builds_block_orphan_collection_regardless_of_eligibility() {
    for control in [
        "live",
        "expired",
        "superseded",
        "revoked",
        "stored_queued",
        "stored_running",
        "stored_superseded",
        "stored_failed",
        "stored_succeeded",
        "stored_unknown",
    ] {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("release.db");
        let store = Store::open(&database).unwrap();
        let spool = ArtifactStore::open(root.path().join("artifacts"), 4096).unwrap();
        let prior_source = store.record_source(&source()).unwrap();
        let prior = store
            .enqueue_build("tenant", "project", &prior_source, configuration(99))
            .unwrap();
        let prior_claim = store
            .claim_build("tenant", "project", &prior.id, "prior", 1, 60)
            .unwrap()
            .unwrap();
        let prior_bytes = b"persisted-before-completion";
        spool
            .retain(
                "tenant",
                "project",
                &artifact(prior_bytes),
                &prior_bytes[..],
            )
            .unwrap();
        store
            .finish_build(
                "tenant",
                "project",
                &prior.id,
                &prior_claim.token,
                2,
                Outcome::Failed {
                    code: "abandoned_fixture".into(),
                },
            )
            .unwrap();
        let mut project = publication_project();
        store.configure_project(&project).unwrap();
        let source = store.record_source(&source()).unwrap();
        let mut config = configuration(100);
        config.mode = Mode::Publish;
        config.publication = Some(Default::default());
        config.variables.clear();
        let build = store
            .enqueue_build("tenant", "project", &source, config)
            .unwrap();
        store
            .claim_build("tenant", "project", &build.id, "worker", 1, 60)
            .unwrap()
            .unwrap();
        let bytes = b"persisted-before-completion";
        let equal = artifact(bytes);
        let path = spool
            .retain("tenant", "project", &equal, &bytes[..])
            .unwrap();
        // A second producer's identical bytes do not confer ownership on the collector.
        spool
            .retain("tenant", "project", &equal, &bytes[..])
            .unwrap();
        let conn = rusqlite::Connection::open(&database).unwrap();
        if control != "live" {
            conn.execute(
                "UPDATE managed_build_leases SET expires_at=0 WHERE build_id=?1",
                [&build.id],
            )
            .unwrap();
        }
        if control == "superseded" {
            project.revision = 2;
            store.configure_project(&project).unwrap();
            assert!(
                store
                    .pending_builds("tenant", "project", 10)
                    .unwrap()
                    .is_empty()
            );
        } else if control == "revoked" {
            conn.execute(
                "DELETE FROM managed_projects WHERE tenant_id='tenant' AND project_id='project'",
                [],
            )
            .unwrap();
            assert!(
                store
                    .pending_builds("tenant", "project", 10)
                    .unwrap()
                    .is_empty()
            );
        } else if control.starts_with("stored_") {
            conn.execute("UPDATE managed_builds SET record_json=json_set(record_json,'$.state',?2) WHERE id=?1",
                rusqlite::params![build.id, control.strip_prefix("stored_").unwrap()]).unwrap();
            // Even with no lease, a purported terminal record without a receipt blocks.
            conn.execute(
                "DELETE FROM managed_build_leases WHERE build_id=?1",
                [&build.id],
            )
            .unwrap();
        }
        if matches!(control, "superseded" | "revoked") {
            // A newer completed row does not let the old, ineligible no-result
            // producer disappear from the quiescence decision.
            let mut current = configuration(101);
            current.mode = Mode::Publish;
            current.publication = Some(Default::default());
            current.variables.clear();
            current.revision = project.revision;
            let mut revision = build.source.clone();
            revision.commit_sha = "e".repeat(40);
            let newer_source = store.record_source(&revision).unwrap();
            let newer = store
                .enqueue_build("tenant", "project", &newer_source, current)
                .unwrap();
            let claim = store
                .claim_build("tenant", "project", &newer.id, "newer", 63, 60)
                .unwrap()
                .unwrap();
            store
                .finish_build(
                    "tenant",
                    "project",
                    &newer.id,
                    &claim.token,
                    64,
                    Outcome::Failed {
                        code: "execution_failed".into(),
                    },
                )
                .unwrap();
            assert!(
                store
                    .pending_builds("tenant", "project", 10)
                    .unwrap()
                    .is_empty()
            );
            conn.execute(
                "DELETE FROM managed_build_leases WHERE build_id=?1",
                [&build.id],
            )
            .unwrap();
        }
        assert!(
            store
                .build_result("tenant", "project", &build.id)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .prune_unreceipted_artifacts("tenant", "project", &spool)
                .unwrap(),
            0
        );
        let preparation = store.prune_preparation_artifacts("tenant", "project", &spool, 1000);
        if control == "stored_unknown" {
            assert!(preparation.is_err());
        } else {
            preparation.unwrap();
        }
        assert!(path.exists());
    }
}

#[test]
fn orphan_collection_preserves_action_attempt_history_and_blocks_uncertain_state() {
    use releases::managed::{ActionState, Bindings};
    let root = tempfile::tempdir().unwrap();
    let database = root.path().join("release.db");
    let store = Store::open(&database).unwrap();
    let spool = ArtifactStore::open(root.path().join("artifacts"), 4096).unwrap();
    store.configure_project(&publication_project()).unwrap();
    let source = store.record_source(&source()).unwrap();
    let mut config = configuration(200);
    config.mode = Mode::Publish;
    config.publication = Some(Bindings::default());
    config.variables.clear();
    let build = store
        .enqueue_build("tenant", "project", &source, config)
        .unwrap();
    let claim = store
        .claim_build("tenant", "project", &build.id, "worker", 1, 60)
        .unwrap()
        .unwrap();
    let output = artifact(b"retained output");
    spool
        .retain("tenant", "project", &output, &b"retained output"[..])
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
                artifacts: vec![output.clone()],
            },
        )
        .unwrap();
    let action = store
        .pending_actions("tenant", "project", 1)
        .unwrap()
        .remove(0);
    let orphan_bytes = b"persisted-before-completion";
    let orphan = artifact(orphan_bytes);
    let orphan_path = spool
        .retain("tenant", "project", &orphan, &orphan_bytes[..])
        .unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
    let claim = store
        .claim_action("tenant", "project", &action.id, "publisher", 3, 60)
        .unwrap()
        .unwrap();
    let first_log = artifact(b"first failed action log");
    spool
        .retain(
            "tenant",
            "project",
            &first_log,
            &b"first failed action log"[..],
        )
        .unwrap();
    let mut done = claim.action.clone();
    done.state = ActionState::Failed;
    done.failure_code = Some("execution_failed".into());
    done.logs = vec![first_log.clone()];
    store
        .complete_action("tenant", "project", &done.id, &claim.token, 4, &done)
        .unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        27
    );
    assert!(!orphan_path.exists());
    let retry = store
        .claim_action("tenant", "project", &action.id, "retry", 5, 60)
        .unwrap()
        .unwrap();
    assert_eq!(retry.action.attempt, 2);
    assert_eq!(retry.action.state, ActionState::Running);
    // A retry keeps the failed attempt's log readable while it runs.
    assert_eq!(retry.action.logs, vec![first_log.clone()]);
    assert!(
        store
            .has_live_action_claim("tenant", "project", &action.id, &retry.token, 6)
            .unwrap()
    );
    spool
        .retain("tenant", "project", &orphan, &orphan_bytes[..])
        .unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
    let conn = rusqlite::Connection::open(&database).unwrap();
    conn.execute(
        "UPDATE managed_action_leases SET expires_at=0 WHERE action_id=?1",
        [&action.id],
    )
    .unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
    let recovered = store
        .claim_action("tenant", "project", &action.id, "recovery", 66, 60)
        .unwrap()
        .unwrap();
    let second_log = artifact(b"second successful action log");
    spool
        .retain(
            "tenant",
            "project",
            &second_log,
            &b"second successful action log"[..],
        )
        .unwrap();
    let mut done = recovered.action.clone();
    done.state = ActionState::Succeeded;
    done.logs = vec![second_log.clone()];
    store
        .complete_action("tenant", "project", &done.id, &recovered.token, 67, &done)
        .unwrap();
    let logs = store
        .build_action_logs("tenant", "project", &build.id)
        .unwrap();
    assert!(logs.contains(&first_log) && logs.contains(&second_log));
    // Missing or mismatched committed attempt evidence must fail closed.
    let terminal_json = serde_json::to_string(&done).unwrap();
    conn.execute("INSERT INTO managed_build_leases(build_id,worker,token,expires_at) VALUES(?1,'expired','fixture',0)", [&build.id]).unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
    conn.execute(
        "DELETE FROM managed_build_leases WHERE build_id=?1",
        [&build.id],
    )
    .unwrap();
    conn.execute("INSERT INTO managed_action_leases(action_id,worker,token,expires_at) VALUES(?1,'expired','fixture',0)", [&action.id]).unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
    conn.execute(
        "DELETE FROM managed_action_leases WHERE action_id=?1",
        [&action.id],
    )
    .unwrap();
    conn.execute(
        "DELETE FROM managed_action_attempts WHERE action_id=?1 AND attempt=2",
        [&action.id],
    )
    .unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
    conn.execute(
        "INSERT INTO managed_action_attempts(action_id,attempt,record_json) VALUES(?1,2,?2)",
        rusqlite::params![action.id, serde_json::to_string(&claim.action).unwrap()],
    )
    .unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
    conn.execute(
        "UPDATE managed_action_attempts SET record_json='{}' WHERE action_id=?1 AND attempt=2",
        [&action.id],
    )
    .unwrap();
    assert!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .is_err()
    );
    assert!(orphan_path.exists());
    conn.execute(
        "UPDATE managed_action_attempts SET record_json=?2 WHERE action_id=?1 AND attempt=2",
        rusqlite::params![action.id, terminal_json],
    )
    .unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        27
    );
    for retained in [&first_log, &second_log, &output] {
        spool.verify("tenant", "project", retained).unwrap();
    }
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
}

#[test]
fn orphan_collection_preserves_receipts_inputs_and_noncanonical_entries() {
    use releases::managed::{ArtifactInput, Execution};
    let root = tempfile::tempdir().unwrap();
    let database = root.path().join("release.db");
    let store = Store::open(&database).unwrap();
    let spool_root = root.path().join("artifacts");
    let spool = ArtifactStore::open(&spool_root, 4096).unwrap();
    let (producer, output) = succeed(&store, &spool, 300, b"historical output");
    let build = store
        .find_build("tenant", "project", &producer)
        .unwrap()
        .unwrap();
    let receipt = store
        .build_result("tenant", "project", &producer)
        .unwrap()
        .unwrap();
    let input = ArtifactInput {
        project_id: "project".into(),
        build_id: producer.clone(),
        receipt_sha256: hex::encode(Sha256::digest(
            releases::managed::artifact_input_receipt(&build, &receipt).unwrap(),
        )),
        artifacts: vec![output.clone()],
    };
    let mut config = configuration(301);
    config
        .artifact_inputs
        .insert("historical".into(), input.clone());
    let source = store.record_source(&source()).unwrap();
    let consumer = store
        .enqueue_build("tenant", "project", &source, config)
        .unwrap();
    let now = chrono::Utc::now().timestamp();
    let claim = store
        .claim_build("tenant", "project", &consumer.id, "consumer", now, 60)
        .unwrap()
        .unwrap();
    let log = artifact(b"immutable failed build log");
    spool
        .retain(
            "tenant",
            "project",
            &log,
            &b"immutable failed build log"[..],
        )
        .unwrap();
    store
        .finish_execution(
            &claim,
            Execution {
                build_id: consumer.id.clone(),
                outcome: Outcome::Failed {
                    code: "execution_failed".into(),
                },
                logs: vec![log.clone()],
                diagnostics: None,
                timings: Default::default(),
            },
            &spool,
        )
        .unwrap();
    let mut project = publication_project();
    project.mode = Mode::BuildOnly;
    project.publication = None;
    project.artifact_inputs.insert("historical".into(), input);
    store.configure_project(&project).unwrap();
    let conn = rusqlite::Connection::open(&database).unwrap();
    // Fault-injected historical state, not input-only roots admitted by Store APIs.
    let historical_only = artifact(b"historical input only");
    let project_only = artifact(b"project input only");
    spool
        .retain(
            "tenant",
            "project",
            &historical_only,
            &b"historical input only"[..],
        )
        .unwrap();
    spool
        .retain(
            "tenant",
            "project",
            &project_only,
            &b"project input only"[..],
        )
        .unwrap();
    let mut historical = store
        .find_build("tenant", "project", &consumer.id)
        .unwrap()
        .unwrap();
    historical
        .configuration
        .artifact_inputs
        .get_mut("historical")
        .unwrap()
        .artifacts = vec![historical_only.clone()];
    assert!(
        store
            .enqueue_build(
                "tenant",
                "project",
                &source,
                historical.configuration.clone()
            )
            .is_err()
    );
    project
        .artifact_inputs
        .get_mut("historical")
        .unwrap()
        .artifacts = vec![project_only.clone()];
    project.revision = 2;
    assert!(store.configure_project(&project).is_err());
    project.revision = 1;
    conn.execute(
        "UPDATE managed_builds SET record_json=?2 WHERE id=?1",
        rusqlite::params![consumer.id, serde_json::to_string(&historical).unwrap()],
    )
    .unwrap();
    conn.execute(
        "UPDATE managed_projects SET record_json=?1 WHERE tenant_id='tenant' AND project_id='project'",
        [serde_json::to_string(&project).unwrap()],
    ).unwrap();
    // Existing immutable receipts remain roots even when ordinary retention
    // previously marked their optional outputs retired.
    conn.execute(
        "INSERT INTO managed_retired_preparations(build_id) VALUES(?1)",
        [&producer],
    )
    .unwrap();
    let orphan_bytes = b"persisted-before-completion";
    let orphan = artifact(orphan_bytes);
    let orphan_path = spool
        .retain("tenant", "project", &orphan, &orphan_bytes[..])
        .unwrap();
    let scope = orphan_path.parent().unwrap();
    let temp = scope.join(".untracked-upload");
    let uppercase = scope.join("A".repeat(64));
    let directory = scope.join("d".repeat(64));
    std::fs::write(&temp, b"temp").unwrap();
    std::fs::write(&uppercase, b"foreign").unwrap();
    std::fs::create_dir(&directory).unwrap();
    let foreign = artifact(b"foreign scoped file");
    let foreign_path = spool
        .retain(
            "other-tenant",
            "project",
            &foreign,
            &b"foreign scoped file"[..],
        )
        .unwrap();
    #[cfg(unix)]
    let symlink = {
        let path = scope.join("e".repeat(64));
        std::os::unix::fs::symlink(&foreign_path, &path).unwrap();
        path
    };
    let reclaimed = store
        .prune_unreceipted_artifacts("tenant", "project", &spool)
        .unwrap();
    assert_eq!(reclaimed, 27);
    assert!(!orphan_path.exists());
    assert!(temp.exists() && uppercase.exists() && directory.is_dir() && foreign_path.exists());
    #[cfg(unix)]
    assert!(
        std::fs::symlink_metadata(symlink)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    spool.verify("tenant", "project", &output).unwrap();
    spool.verify("tenant", "project", &log).unwrap();
    spool.verify("tenant", "project", &historical_only).unwrap();
    spool.verify("tenant", "project", &project_only).unwrap();
    assert!(
        store
            .build_result("tenant", "project", &producer)
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .build_result("tenant", "project", &consumer.id)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
}

#[test]
fn receipt_reader_survives_orphan_collection_without_an_extra_guard() {
    use std::io::Read;
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("release.db")).unwrap();
    let spool = ArtifactStore::open(root.path().join("artifacts"), 4096).unwrap();
    let bytes = b"authorized receipt bytes";
    let (id, output) = succeed(&store, &spool, 400, bytes);
    store.configure_project(&build_only_project()).unwrap();
    let receipt = store
        .build_result("tenant", "project", &id)
        .unwrap()
        .unwrap();
    assert!(!store.preparation_artifacts_retired(&id).unwrap());
    assert!(
        matches!(&receipt.outcome, Outcome::Succeeded { artifacts, .. }
        if artifacts.iter().any(|artifact| artifact == &output))
    );
    // The new scanner's full receipt root excludes this path without a reader lock.
    let path = spool.verify("tenant", "project", &output).unwrap();
    let mut reader = std::fs::File::open(&path).unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
    assert!(path.exists());
    let mut downloaded = Vec::new();
    reader.read_to_end(&mut downloaded).unwrap();
    assert_eq!(downloaded, bytes);
    spool.verify("tenant", "project", &output).unwrap();
}

#[test]
fn ordinary_retention_progresses_while_busy_and_orphan_collection_waits() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("release.db")).unwrap();
    let spool = ArtifactStore::open(root.path().join("artifacts"), 4096).unwrap();
    let builds: Vec<_> = (0..7)
        .map(|n| {
            succeed(
                &store,
                &spool,
                500 + n,
                format!("busy-output-{n}").as_bytes(),
            )
        })
        .collect();
    let source = store.record_source(&source()).unwrap();
    let live = store
        .enqueue_build("tenant", "project", &source, configuration(507))
        .unwrap();
    let claim = store
        .claim_build("tenant", "project", &live.id, "live", 3, 60)
        .unwrap()
        .unwrap();
    store.configure_project(&build_only_project()).unwrap();
    let bytes = b"persisted-before-completion";
    let upload = artifact(bytes);
    let upload_path = spool
        .retain("tenant", "project", &upload, &bytes[..])
        .unwrap();
    assert!(
        store
            .has_live_build_claim("tenant", "project", &live.id, &claim.token, 4)
            .unwrap()
    );
    assert!(
        store
            .build_result("tenant", "project", &live.id)
            .unwrap()
            .is_none()
    );
    let before = spool_bytes(&root.path().join("artifacts"));
    assert_eq!(
        store
            .retire_superseded_builds("tenant", "project", &spool)
            .unwrap(),
        2
    );
    let ordinary_reclaimed: u64 = builds[..2].iter().map(|(_, output)| output.size).sum();
    assert_eq!(
        before - spool_bytes(&root.path().join("artifacts")),
        ordinary_reclaimed
    );
    for (n, (id, output)) in builds.iter().enumerate() {
        assert_eq!(store.preparation_artifacts_retired(id).unwrap(), n < 2);
        assert!(
            store
                .build_result("tenant", "project", id)
                .unwrap()
                .is_some()
        );
        assert_eq!(spool.verify("tenant", "project", output).is_ok(), n >= 2);
    }
    assert!(upload_path.exists());
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
    // Retired receipt outputs remain roots for orphan collection.
    let restored = spool
        .retain("tenant", "project", &builds[0].1, &b"busy-output-0"[..])
        .unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            &live.id,
            &claim.token,
            5,
            Outcome::Failed {
                code: "execution_failed".into(),
            },
        )
        .unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        27
    );
    assert!(!upload_path.exists());
    assert!(restored.exists());
    for (_, output) in &builds[2..] {
        spool.verify("tenant", "project", output).unwrap();
    }
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
}

#[test]
fn unknown_scope_keeps_unreceipted_artifacts() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("release.db")).unwrap();
    let spool = ArtifactStore::open(root.path().join("artifacts"), 4096).unwrap();
    let bytes = b"unknown scope";
    let output = artifact(bytes);
    let path = spool
        .retain("tenant", "project", &output, &bytes[..])
        .unwrap();
    assert!(store.managed_project_scopes().unwrap().is_empty());
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
    assert_eq!(std::fs::read(path).unwrap(), bytes);
}

#[test]
fn configured_empty_scope_collects_only_its_unreceipted_artifacts() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("release.db")).unwrap();
    store.configure_project(&build_only_project()).unwrap();
    let spool = ArtifactStore::open(root.path().join("artifacts"), 4096).unwrap();
    let bytes = b"owned orphan";
    let output = artifact(bytes);
    let path = spool
        .retain("tenant", "project", &output, &bytes[..])
        .unwrap();
    let foreign = spool
        .retain("tenant", "unknown", &output, &bytes[..])
        .unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        output.size
    );
    assert!(!path.exists());
    assert_eq!(std::fs::read(foreign).unwrap(), bytes);
}

#[test]
fn preparation_scopes_collect_after_settlement_and_keep_historical_ownership() {
    use releases::{
        managed::{Preparation, PreparationRequest},
        source::{Provider, Source},
    };
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("release.db")).unwrap();
    let spool = ArtifactStore::open(root.path().join("artifacts"), 4096).unwrap();
    let request = PreparationRequest {
        source: Source {
            provider: Provider::OurGit,
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            repository_id: "repo".into(),
            remote: "/fixture".into(),
            branch: "main".into(),
            credential_env: None,
            credential_broker: None,
            aliases: Vec::new(),
        },
        revision: source(),
        platform: "linux/amd64".into(),
        retry: false,
        source_inputs: Default::default(),
        preparation: Preparation {
            git_dependencies: vec![],
            workspace: ".".into(),
            ecosystem: "python".into(),
            fingerprint: "c".repeat(64),
            base_image: format!("registry.test/thread@sha256:{}", "d".repeat(64)),
            implementation_sha256: "e".repeat(64),
            selection: serde_json::json!({"workspace":".","ecosystem":"python","fingerprint":"c".repeat(64)}),
            runtime: serde_json::json!({"platform":"linux/amd64","base_image":format!("registry.test/thread@sha256:{}","d".repeat(64))}),
        },
    };
    let build = store.enqueue_preparation(&request).unwrap();
    assert!(
        store
            .managed_project("tenant", "project")
            .unwrap()
            .is_none()
    );
    let bytes = b"preparation orphan";
    let output = artifact(bytes);
    let path = spool
        .retain("tenant", "project", &output, &bytes[..])
        .unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        0
    );
    assert!(path.exists());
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
                code: "execution_failed".into(),
            },
        )
        .unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        output.size
    );
    assert!(!path.exists());
    store
        .remove_preparations("tenant", "project", None)
        .unwrap();
    assert!(
        store
            .current_preparations("tenant", "project")
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.managed_project_scopes().unwrap(),
        vec![("tenant".into(), "project".into())]
    );
    let path = spool
        .retain("tenant", "project", &output, &bytes[..])
        .unwrap();
    assert_eq!(
        store
            .prune_unreceipted_artifacts("tenant", "project", &spool)
            .unwrap(),
        output.size
    );
    assert!(!path.exists());
}
