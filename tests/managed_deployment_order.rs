use releases::{
    managed::{Action, ActionState, Artifact, Bindings, Build, Mode, Outcome, Phase, Project},
    source::{Provider, Source},
    store::Store,
};
use std::{path::Path, process::Command};

fn git(path: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn project(path: &Path) -> Project {
    git(path, &["init", "--quiet", "-b", "main"]);
    git(path, &["config", "user.name", "Deployment test"]);
    git(path, &["config", "user.email", "deploy@example.test"]);
    std::fs::write(path.join("recipe.json"), r#"{"schema_version":1,"module":".","build":"build","checks":{},"source_paths":["recipe.json","input"]}"#).unwrap();
    commit(path, "first");
    Project {
        source: Source {
            provider: Provider::OurGit,
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            repository_id: "repo".into(),
            remote: path.display().to_string(),
            branch: "main".into(),
            credential_env: None,
            credential_broker: None,
            aliases: Vec::new(),
        },
        mode: Mode::Deploy,
        revision: 1,
        recipe: "recipe.json".into(),
        platform: "linux/amd64".into(),
        required_checks: vec![],
        environment: String::new(),
        variables: Default::default(),
        source_inputs: Default::default(),
        follow_source_inputs: false,
        follow_approved_source: false,
        follow_artifact_inputs: false,
        artifact_inputs: Default::default(),
        secrets: Default::default(),
        publication: Some(Bindings::default()),
        deployment: Some(Bindings::default()),
    }
}

fn commit(path: &Path, content: &str) {
    std::fs::write(path.join("input"), content).unwrap();
    git(path, &["add", "recipe.json", "input"]);
    git(path, &["commit", "--quiet", "-m", content]);
}

fn finish_build(store: &Store, build: &Build) {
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
                checks: vec![],
                artifacts: vec![],
            },
        )
        .unwrap();
}

fn publish(store: &Store, build: &Build) -> Action {
    let action = store
        .pending_actions("tenant", "project", 100)
        .unwrap()
        .into_iter()
        .find(|a| a.build_id == build.id && a.phase == Phase::Publication)
        .unwrap();
    let claim = store
        .claim_action("tenant", "project", &action.id, "publisher", 3, 60)
        .unwrap()
        .unwrap();
    let result = Action {
        state: ActionState::Succeeded,
        logs: vec![Artifact {
            name: "publication.log".into(),
            digest: releases::managed::ContentDigest::Sha256("a".repeat(64)),
            size: 0,
        }],
        ..claim.action
    };
    store
        .complete_action("tenant", "project", &action.id, &claim.token, 4, &result)
        .unwrap();
    store
        .pending_actions("tenant", "project", 100)
        .unwrap()
        .into_iter()
        .find(|a| a.build_id == build.id && a.phase == Phase::Deployment)
        .unwrap()
}

#[test]
fn newer_build_publishes_and_deploys_before_retrying_old_publication() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let project = project(&source);
    let store = Store::open(root.path().join("release.db")).unwrap();
    let first = project.reconcile(&store).unwrap().unwrap();
    finish_build(&store, &first);
    let old = store
        .pending_actions("tenant", "project", 1)
        .unwrap()
        .remove(0);
    let claim = store
        .claim_action("tenant", "project", &old.id, "old", 3, 60)
        .unwrap()
        .unwrap();
    store
        .complete_action(
            "tenant",
            "project",
            &old.id,
            &claim.token,
            4,
            &Action {
                state: ActionState::Failed,
                failure_code: Some("execution_failed".into()),
                logs: vec![Artifact {
                    name: "publication.log".into(),
                    digest: releases::managed::ContentDigest::Sha256("f".repeat(64)),
                    size: 0,
                }],
                ..claim.action
            },
        )
        .unwrap();

    commit(&source, "second");
    let second = project.reconcile(&store).unwrap().unwrap();
    finish_build(&store, &second);
    let next = store.pending_actions("tenant", "project", 1).unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].build_id, second.id);
    assert_eq!(next[0].phase, Phase::Publication);
    let deployment = publish(&store, &second);
    let next = store.pending_actions("tenant", "project", 1).unwrap();
    assert_eq!(next[0].id, deployment.id);
    assert_eq!(next[0].phase, Phase::Deployment);
    assert!(
        store
            .pending_actions("tenant", "project", 100)
            .unwrap()
            .iter()
            .any(|action| action.id == old.id),
        "historical publication remains retryable after current work"
    );
}

#[test]
fn deployment_follows_reconciled_source_and_serializes_live_claims() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let project = project(&source);
    let store = Store::open(root.path().join("release.db")).unwrap();
    let first = project.reconcile(&store).unwrap().unwrap();
    finish_build(&store, &first);
    let old_action = publish(&store, &first);
    let old_claim = store
        .claim_action("tenant", "project", &old_action.id, "old-worker", 5, 60)
        .unwrap()
        .unwrap();

    commit(&source, "second");
    let second = project.reconcile(&store).unwrap().unwrap();
    assert!(
        store
            .pending_actions("tenant", "project", 100)
            .unwrap()
            .iter()
            .all(|a| a.phase != Phase::Deployment),
        "a newer selected build suppresses old deployment while it builds"
    );
    finish_build(&store, &second);
    let new_action = publish(&store, &second);
    assert!(
        store
            .pending_actions("tenant", "project", 100)
            .unwrap()
            .iter()
            .all(|a| a.phase != Phase::Deployment || a.build_id == second.id)
    );
    assert!(
        store
            .claim_action("tenant", "project", &new_action.id, "new-worker", 6, 60)
            .unwrap()
            .is_none(),
        "the previous deployment still owns its live lease"
    );
    assert!(
        store
            .has_live_action_claim("tenant", "project", &old_action.id, &old_claim.token, 6)
            .unwrap(),
        "the in-flight deployment retains its settlement lease"
    );
    let completed = Action {
        state: ActionState::Succeeded,
        logs: vec![Artifact {
            name: "deployment.log".into(),
            digest: releases::managed::ContentDigest::Sha256("c".repeat(64)),
            size: 0,
        }],
        ..old_claim.action
    };
    store
        .complete_action(
            "tenant",
            "project",
            &old_action.id,
            &old_claim.token,
            7,
            &completed,
        )
        .unwrap();
    assert!(
        store
            .claim_action("tenant", "project", &old_action.id, "old-worker", 66, 60)
            .unwrap()
            .is_none()
    );
    let new_claim = store
        .claim_action("tenant", "project", &new_action.id, "new-worker", 8, 60)
        .unwrap()
        .unwrap();
    assert!(
        store
            .has_live_action_claim("tenant", "project", &new_action.id, &new_claim.token, 9)
            .unwrap()
    );

    let mut old_configuration = first.configuration.clone();
    old_configuration.recipe_sha256 = "b".repeat(64);
    let historical = store
        .enqueue_build("tenant", "project", &first.source_id, old_configuration)
        .unwrap();
    finish_build(&store, &historical);
    let pending = store.pending_actions("tenant", "project", 100).unwrap();
    assert!(
        pending
            .iter()
            .any(|a| a.phase == Phase::Publication && a.build_id == historical.id),
        "publication history remains available"
    );
    assert!(
        pending
            .iter()
            .all(|a| a.phase != Phase::Deployment || a.build_id == second.id),
        "a later-enqueued historical source cannot become the deployment target"
    );
}

#[test]
fn fingerprint_reuse_and_reverted_inputs_select_the_reconciled_build() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let project = project(&source);
    let database = root.path().join("release.db");
    let store = Store::open(&database).unwrap();
    let first = project.reconcile(&store).unwrap().unwrap();
    finish_build(&store, &first);
    publish(&store, &first);
    git(
        &source,
        &["commit", "--quiet", "--allow-empty", "-m", "docs only"],
    );
    assert_eq!(project.reconcile(&store).unwrap().unwrap().id, first.id);
    assert!(
        store
            .pending_actions("tenant", "project", 100)
            .unwrap()
            .iter()
            .any(|a| a.phase == Phase::Deployment && a.build_id == first.id)
    );

    commit(&source, "second");
    let second = project.reconcile(&store).unwrap().unwrap();
    finish_build(&store, &second);
    publish(&store, &second);
    git(&source, &["reset", "--hard", &first.source.commit_sha]);
    let reverted = project.reconcile(&store).unwrap().unwrap();
    assert_eq!(reverted.id, first.id);
    let reopened = Store::open(&database).unwrap();
    let pending = reopened.pending_actions("tenant", "project", 100).unwrap();
    assert!(
        pending
            .iter()
            .any(|a| a.phase == Phase::Deployment && a.build_id == first.id)
    );
    assert!(
        pending
            .iter()
            .all(|a| a.phase != Phase::Deployment || a.build_id == first.id)
    );
}

#[test]
fn expired_deployment_claim_cannot_restart_after_source_advances() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let project = project(&source);
    let store = Store::open(root.path().join("release.db")).unwrap();
    let first = project.reconcile(&store).unwrap().unwrap();
    finish_build(&store, &first);
    let old_action = publish(&store, &first);
    store
        .claim_action("tenant", "project", &old_action.id, "old-worker", 5, 60)
        .unwrap()
        .unwrap();
    commit(&source, "second");
    let second = project.reconcile(&store).unwrap().unwrap();
    finish_build(&store, &second);
    let new_action = publish(&store, &second);
    assert!(
        store
            .claim_action("tenant", "project", &new_action.id, "new-worker", 6, 60)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .claim_action("tenant", "project", &old_action.id, "old-worker", 65, 60)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .claim_action("tenant", "project", &new_action.id, "new-worker", 65, 60)
            .unwrap()
            .is_some()
    );
}

#[test]
fn existing_projects_wait_for_reconciliation_before_deployment() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    std::fs::create_dir(&source).unwrap();
    let project = project(&source);
    let database = root.path().join("release.db");
    let store = Store::open(&database).unwrap();
    let build = project.reconcile(&store).unwrap().unwrap();
    finish_build(&store, &build);
    let action = publish(&store, &build);
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute("DELETE FROM managed_deployment_targets", [])
        .unwrap();
    assert!(
        store
            .pending_actions("tenant", "project", 100)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .claim_action("tenant", "project", &action.id, "worker", 5, 60)
            .unwrap()
            .is_none()
    );
    assert_eq!(project.reconcile(&store).unwrap().unwrap().id, build.id);
    assert!(
        store
            .claim_action("tenant", "project", &action.id, "worker", 6, 60)
            .unwrap()
            .is_some()
    );
}
