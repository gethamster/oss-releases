use releases::{
    managed::{Artifact, ArtifactStore, Configuration, Mode, Outcome, RETAINED_SUCCESSFUL_BUILDS},
    source::MergedRevision,
    store::Store,
};
use sha2::{Digest, Sha256};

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
        artifact_inputs: Default::default(),
        secrets: Default::default(),
        publication: None,
        deployment: None,
    }
}

fn artifact(bytes: &[u8]) -> Artifact {
    Artifact {
        name: "binary".into(),
        sha256: hex::encode(Sha256::digest(bytes)),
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

    // The two oldest publish; only then can they be retired.
    for _ in 0..2 {
        let action = store
            .pending_actions("tenant", "project", 1)
            .unwrap()
            .remove(0);
        let claim = store
            .claim_action("tenant", "project", &action.id, "publisher", 3, 60)
            .unwrap()
            .unwrap();
        let mut done = claim.action.clone();
        done.state = ActionState::Succeeded;
        done.logs = vec![artifact(b"publication log")];
        store
            .complete_action("tenant", "project", &done.id, &claim.token, 4, &done)
            .unwrap();
    }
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
    }
    // The queue offers only builds whose bytes remain.
    let pending = store.pending_actions("tenant", "project", 100).unwrap();
    assert_eq!(pending.len(), total - 2);
    assert!(
        pending
            .iter()
            .all(|action| !builds[..2].contains(&action.build_id))
    );
}
