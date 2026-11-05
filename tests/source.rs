use releases::source::{Provider, Source};
use std::{path::Path, process::Command};

fn git(path: &Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .args(args)
        .current_dir(path)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap().trim().into()
}

#[test]
fn managed_cli_reconciles_merged_source_without_legacy_service_configuration() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    git(path, &["init", "--quiet", "-b", "main"]);
    git(path, &["config", "user.name", "Source test"]);
    git(path, &["config", "user.email", "source@example.test"]);
    git(
        path,
        &["commit", "--quiet", "--allow-empty", "-m", "parent"],
    );
    std::fs::write(
        path.join("recipe.json"),
        r#"{"schema_version":1,"module":".","build":"build","checks":{"test":"test"}}"#,
    )
    .unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "--quiet", "-m", "recipe"]);
    let merged = git(path, &["rev-parse", "HEAD"]);
    let project = serde_json::json!({"source": {
        "provider":"our_git", "tenant_id":"tenant", "project_id":"project", "repository_id":"repo",
        "remote":path, "branch":"main", "credential_env":null
    },"mode":"build_only","revision":1,"recipe":"recipe.json","platform":"linux/amd64","required_checks":["test"]});
    let config = path.join("project.json");
    std::fs::write(&config, serde_json::to_vec(&project).unwrap()).unwrap();
    let database = path.join("release.db");
    let run = || {
        let output = Command::new(env!("CARGO_BIN_EXE_releases"))
            .args(["managed-reconcile", "--config"])
            .arg(&config)
            .arg("--database")
            .arg(&database)
            .env_remove("RELEASES_CONFIG")
            .env_remove("RELEASES_HORDE_ATTESTATION_KEY")
            .env_remove("RELEASES_ADAM_ACCEPTANCE_KEY")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<releases::managed::Build>(&output.stdout).unwrap()
    };
    let first = run();
    assert_eq!(first.source.commit_sha, merged);
    assert_eq!(run(), first);
    let configured: releases::managed::Project = serde_json::from_value(project.clone()).unwrap();
    let snapshot = configured.source.checkout(&first.source).unwrap();
    assert!(
        snapshot.bundle().is_err(),
        "incomplete history cannot form a standalone bundle"
    );
    let inputs = path.join("source-inputs");
    std::fs::create_dir(&inputs).unwrap();
    std::io::copy(
        &mut configured
            .source
            .checkout_for_bundle(&first.source)
            .unwrap()
            .bundle()
            .unwrap(),
        &mut std::fs::File::create(inputs.join("source.bundle")).unwrap(),
    )
    .unwrap();
    std::fs::copy(inputs.join("source.bundle"), inputs.join("sdk.bundle")).unwrap();
    let mut pinned = first.clone();
    pinned
        .configuration
        .source_inputs
        .insert("sdk".into(), first.source.clone());
    let runner = || {
        releases::managed::DaggerRunner::new(
            "/usr/bin/true".into(),
            "unix:///unused".into(),
            std::time::Duration::from_secs(10),
            1024,
        )
        .unwrap()
    };
    assert!(runner().with_source_inputs(&first, &inputs).is_ok());
    assert!(runner().with_source_inputs(&pinned, &inputs).is_ok());
    pinned
        .configuration
        .source_inputs
        .get_mut("sdk")
        .unwrap()
        .tree_sha = "0".repeat(40);
    assert!(runner().with_source_inputs(&pinned, &inputs).is_err());
    let recipe = releases::managed::DaggerRecipe::load(&snapshot, &first).unwrap();
    assert_eq!(recipe.build_function(), "build");
    let mut stale_recipe = first.clone();
    stale_recipe.configuration.recipe_sha256 = "0".repeat(64);
    assert!(releases::managed::DaggerRecipe::load(&snapshot, &stale_recipe).is_err());
    git(path, &["checkout", "--quiet", "-b", "thread/work"]);
    std::fs::write(path.join("recipe.json"), "{\"changed\":true}").unwrap();
    git(path, &["commit", "--quiet", "-am", "unmerged work"]);
    assert_eq!(run(), first);
    git(path, &["checkout", "--quiet", "main"]);
    git(path, &["merge", "--quiet", "--ff-only", "thread/work"]);
    let next = run();
    assert_ne!(next.id, first.id);
    assert_ne!(
        next.configuration.recipe_sha256,
        first.configuration.recipe_sha256
    );
    let mut disabled = project;
    disabled["mode"] = serde_json::json!("disabled");
    disabled["revision"] = serde_json::json!(2);
    disabled["source"]["remote"] = serde_json::json!("/does-not-exist");
    let disabled: releases::managed::Project = serde_json::from_value(disabled).unwrap();
    assert!(
        disabled
            .reconcile(&releases::store::Store::open(database).unwrap())
            .unwrap()
            .is_none()
    );
}

#[test]
fn snapshots_only_the_selected_merged_branch_without_changing_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    git(path, &["init", "--quiet", "-b", "main"]);
    git(path, &["config", "user.name", "Source test"]);
    git(path, &["config", "user.email", "source@example.test"]);
    std::fs::write(path.join("app.txt"), "merged").unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "--quiet", "-m", "initial"]);
    let main = git(path, &["rev-parse", "HEAD"]);
    git(path, &["checkout", "--quiet", "-b", "thread/work"]);
    std::fs::write(path.join("app.txt"), "thread").unwrap();
    git(path, &["commit", "--quiet", "-am", "thread work"]);
    let thread = git(path, &["rev-parse", "HEAD"]);
    let source = Source {
        provider: Provider::OurGit,
        tenant_id: "tenant".into(),
        project_id: "project".into(),
        repository_id: "repo".into(),
        remote: path.to_str().unwrap().into(),
        branch: "main".into(),
        credential_env: None,
        credential_broker: None,
    };
    let first = source.observe().unwrap();
    assert_eq!(first.revision.commit_sha, main);
    assert_eq!(
        std::fs::read_to_string(first.path().join("app.txt")).unwrap(),
        "merged"
    );
    assert_eq!(git(path, &["rev-parse", "HEAD"]), thread);
    git(path, &["checkout", "--quiet", "main"]);
    git(path, &["merge", "--quiet", "--ff-only", "thread/work"]);
    let next = source.observe().unwrap();
    assert_eq!(next.revision.commit_sha, thread);
    assert_eq!(
        next.revision.tree_sha,
        git(path, &["rev-parse", "HEAD^{tree}"])
    );
    assert_eq!(first.revision.commit_sha, main);
    assert_eq!(first.revision.tenant_id, "tenant");
    let revision = first.revision.clone();
    drop(first);
    let restored = source.checkout(&revision).unwrap();
    assert_eq!(restored.revision, revision);
    assert_eq!(
        std::fs::read_to_string(restored.path().join("app.txt")).unwrap(),
        "merged"
    );
    let bundle = path.join("source.bundle");
    std::io::copy(
        &mut source
            .checkout_for_bundle(&revision)
            .unwrap()
            .bundle()
            .unwrap(),
        &mut std::fs::File::create(&bundle).unwrap(),
    )
    .unwrap();
    let cloned = path.join("bundle-clone");
    git(
        path,
        &[
            "clone",
            "--quiet",
            bundle.to_str().unwrap(),
            cloned.to_str().unwrap(),
        ],
    );
    assert_eq!(git(&cloned, &["rev-parse", "HEAD"]), revision.commit_sha);
    assert_eq!(
        git(&cloned, &["rev-parse", "HEAD^{tree}"]),
        revision.tree_sha
    );
    assert!(
        !cloned
            .join(".git/config")
            .to_str()
            .unwrap()
            .contains("Authorization")
    );
    let mut archive = Vec::new();
    restored.archive(&mut archive).unwrap();
    let imported =
        releases::source::Snapshot::from_archive(revision.clone(), archive.as_slice()).unwrap();
    assert_eq!(
        std::fs::read_to_string(imported.path().join("app.txt")).unwrap(),
        "merged"
    );
    assert!(
        !std::fs::read_to_string(imported.path().join(".git/config"))
            .unwrap()
            .contains("remote")
    );
    let mut bad_archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(7);
    header.set_mode(0o644);
    header.set_cksum();
    bad_archive
        .append_data(&mut header, "app.txt", &b"altered"[..])
        .unwrap();
    assert!(
        releases::source::Snapshot::from_archive(
            revision.clone(),
            bad_archive.into_inner().unwrap().as_slice()
        )
        .is_err()
    );
    let mut wrong_tree = revision.clone();
    wrong_tree.tree_sha = "f".repeat(40);
    assert!(source.checkout(&wrong_tree).is_err());
    let mut wrong_project = revision;
    wrong_project.project_id = "other".into();
    assert!(source.checkout(&wrong_project).is_err());
}

#[test]
fn refuses_credential_urls_and_non_branch_refs_before_fetching() {
    let mut source = Source {
        provider: Provider::OurGit,
        tenant_id: "tenant".into(),
        project_id: "project".into(),
        repository_id: "repo".into(),
        remote: "https://token@example.test/repo.git".into(),
        branch: "main".into(),
        credential_env: None,
        credential_broker: None,
    };
    assert!(source.observe().is_err());
    source.remote = "https://example.test/repo.git".into();
    source.branch = "refs/tags/release".into();
    assert!(source.observe().is_err());
    source.branch = "main~1".into();
    assert!(source.observe().is_err());
}

#[test]
fn recorded_source_is_idempotent_scoped_and_survives_restart() {
    use releases::{source::MergedRevision, store::Store};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("releases.db");
    let source = MergedRevision {
        schema_version: 1,
        tenant_id: "tenant".into(),
        project_id: "project".into(),
        repository_id: "repo".into(),
        branch_ref: "refs/heads/main".into(),
        commit_sha: "a".repeat(40),
        tree_sha: "b".repeat(40),
    };
    let id = {
        let store = Store::open(&path).unwrap();
        let id = store.record_source(&source).unwrap();
        assert_eq!(store.record_source(&source).unwrap(), id);
        id
    };
    let store = Store::open(&path).unwrap();
    assert_eq!(
        store.find_source("tenant", "project", &id).unwrap(),
        Some(source.clone())
    );
    assert!(
        store
            .find_source("other", "project", &id)
            .unwrap()
            .is_none()
    );
    assert!(store.find_source("tenant", "other", &id).unwrap().is_none());
    let mut conflicting = source.clone();
    conflicting.tree_sha = "c".repeat(40);
    assert!(store.record_source(&conflicting).is_err());
    assert_eq!(
        store.find_source("tenant", "project", &id).unwrap(),
        Some(source)
    );
    conflicting.schema_version = 2;
    assert!(store.record_source(&conflicting).is_err());
}
