use releases::{
    managed::{Configuration, Mode, State},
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
        mode: Mode::BuildOnly,
        revision: 1,
        repository_id: "repo".into(),
        branch: "main".into(),
        recipe: "ci/dagger.json".into(),
        recipe_sha256: "c".repeat(64),
        platform: "linux/amd64".into(),
        required_checks: vec!["test".into()],
    }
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
