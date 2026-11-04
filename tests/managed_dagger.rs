use releases::{
    managed::{ArtifactStore, Execution, Mode, Outcome, Project, S3Destination, State},
    source::{Provider, Source},
    store::Store,
};
use std::{path::Path, process::Command, time::Instant};

fn git(path: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-c")
        .arg("commit.gpgsign=false")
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

#[tokio::test]
#[ignore = "requires dedicated Dagger and S3 fixture endpoints"]
async fn merged_source_runs_checks_exports_bytes_and_records_completion() {
    let root = tempfile::tempdir().unwrap();
    let source_root = root.path().join("source");
    std::fs::create_dir(&source_root).unwrap();
    for name in [
        "dagger.json",
        ".dagger/pyproject.toml",
        ".dagger/src/release_fixture/main.py",
        ".dagger/src/release_fixture/__init__.py",
    ] {
        let output = source_root.join(name);
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/managed-dagger")
                .join(name),
            output,
        )
        .unwrap();
    }
    std::fs::write(
        source_root.join("release.json"),
        r#"{"schema_version":1,"module":".","build":"build","checks":{"test":"test"}}"#,
    )
    .unwrap();
    git(&source_root, &["init", "--quiet", "-b", "main"]);
    git(&source_root, &["config", "user.name", "Release fixture"]);
    git(
        &source_root,
        &["config", "user.email", "fixture@example.test"],
    );
    git(&source_root, &["add", "."]);
    git(
        &source_root,
        &["commit", "--quiet", "-m", "Approved fixture"],
    );
    let project = Project {
        source: Source {
            provider: Provider::OurGit,
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            repository_id: "fixture".into(),
            remote: source_root.to_str().unwrap().into(),
            branch: "main".into(),
            credential_env: None,
            credential_broker: None,
        },
        mode: Mode::Publish,
        revision: 1,
        recipe: "release.json".into(),
        platform: "linux/amd64".into(),
        required_checks: vec!["test".into()],
        environment: String::new(),
        variables: Default::default(),
        secrets: Default::default(),
        publication: None,
        deployment: None,
    };
    let store = Store::open(root.path().join("releases.db")).unwrap();
    let build = project.reconcile(&store).unwrap().unwrap();
    let project_file = root.path().join("project.json");
    let archive = root.path().join("source.tar");
    std::fs::write(&project_file, serde_json::to_vec(&project).unwrap()).unwrap();
    let claim_file = root.path().join("claim.json");
    let claim_command = || {
        Command::new(env!("CARGO_BIN_EXE_releases"))
            .args([
                "managed-claim",
                "--build",
                &build.id,
                "--worker",
                "fixture-worker",
                "--config",
            ])
            .arg(&project_file)
            .arg("--database")
            .arg(root.path().join("releases.db"))
            .arg("--output")
            .arg(&claim_file)
            .output()
            .unwrap()
    };
    let response = claim_command();
    assert!(
        response.status.success(),
        "{}",
        String::from_utf8_lossy(&response.stderr)
    );
    let claim: releases::managed::Claim =
        serde_json::from_slice(&std::fs::read(&claim_file).unwrap()).unwrap();
    assert_eq!(
        serde_json::from_slice::<releases::managed::Build>(&response.stdout).unwrap(),
        claim.build
    );
    assert!(!String::from_utf8_lossy(&response.stdout).contains(&claim.token));
    let replay = claim_command();
    assert!(
        replay.status.success(),
        "{}",
        String::from_utf8_lossy(&replay.stderr)
    );
    assert_eq!(replay.stdout, response.stdout);
    let archived = Command::new(env!("CARGO_BIN_EXE_releases"))
        .arg("managed-archive")
        .arg("--config")
        .arg(&project_file)
        .arg("--database")
        .arg(root.path().join("releases.db"))
        .args([
            "--tenant",
            "tenant",
            "--project",
            "project",
            "--build",
            &build.id,
            "--output",
        ])
        .arg(&archive)
        .output()
        .unwrap();
    assert!(
        archived.status.success(),
        "{}",
        String::from_utf8_lossy(&archived.stderr)
    );
    let spool = ArtifactStore::open(root.path().join("artifacts"), 8 * 1024 * 1024).unwrap();
    let request = root.path().join("request.json");
    let result = root.path().join("result.json");
    std::fs::write(&request, serde_json::to_vec(&claim.build).unwrap()).unwrap();
    let execute = |dagger: &str| {
        Command::new(env!("CARGO_BIN_EXE_releases"))
            .arg("managed-execute")
            .arg("--build")
            .arg(&request)
            .arg("--source-archive")
            .arg(&archive)
            .arg("--artifact-spool")
            .arg(root.path().join("artifacts"))
            .arg("--dagger")
            .arg(dagger)
            .arg("--engine")
            .arg(std::env::var("TEST_DAGGER_ENGINE").unwrap())
            .arg("--result")
            .arg(&result)
            .args(["--timeout-seconds", "180"])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .output()
            .unwrap()
    };
    let started = Instant::now();
    let response = execute(&std::env::var("TEST_DAGGER_BIN").unwrap());
    assert!(
        response.status.success(),
        "{}",
        String::from_utf8_lossy(&response.stderr)
    );
    let execution: Execution = serde_json::from_slice(&response.stdout).unwrap();
    execution.verify(&claim.build, &spool).unwrap();
    let replay = execute("/no-tools/dagger");
    assert!(
        replay.status.success(),
        "{}",
        String::from_utf8_lossy(&replay.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Execution>(&replay.stdout).unwrap(),
        execution
    );
    let mut wrong = execution.clone();
    wrong.build_id = "another-build".into();
    assert!(wrong.verify(&claim.build, &spool).is_err());
    assert_eq!(execution.logs.len(), 2);
    for log in &execution.logs {
        spool.verify("tenant", "project", log).unwrap();
    }
    let Outcome::Succeeded { checks, artifacts } = &execution.outcome else {
        panic!("Dagger fixture failed");
    };
    assert_eq!(checks.len(), 1);
    assert!(checks[0].passed);
    assert_eq!(artifacts.len(), 1);
    let artifact = &artifacts[0];
    assert_eq!(artifact.name, "hello.txt");
    let file = spool.verify("tenant", "project", artifact).unwrap();
    assert_eq!(std::fs::read(file).unwrap(), b"Hello from linux/amd64\n");
    let destination = S3Destination {
        endpoint: std::env::var("SYSTEM_KNOWLEDGE_S3_ENDPOINT").unwrap(),
        bucket: std::env::var("SYSTEM_KNOWLEDGE_S3_BUCKET").unwrap(),
        region: "us-east-1".into(),
        prefix: format!("dagger-fixture-{}", uuid::Uuid::new_v4()),
        access_key_env: "SYSTEM_KNOWLEDGE_S3_ACCESS_KEY".into(),
        secret_key_env: "SYSTEM_KNOWLEDGE_S3_SECRET_KEY".into(),
    };
    let config = root.path().join("destination.json");
    std::fs::write(&config, serde_json::to_vec(&destination).unwrap()).unwrap();
    let completed = Command::new(env!("CARGO_BIN_EXE_releases"))
        .arg("managed-complete")
        .arg("--database")
        .arg(root.path().join("releases.db"))
        .arg("--claim")
        .arg(&claim_file)
        .arg("--result")
        .arg(&result)
        .arg("--artifact-spool")
        .arg(root.path().join("artifacts"))
        .output()
        .unwrap();
    assert!(
        completed.status.success(),
        "{}",
        String::from_utf8_lossy(&completed.stderr)
    );
    let receipt: releases::managed::Receipt = serde_json::from_slice(&completed.stdout).unwrap();
    assert_eq!(receipt.logs.len(), 2);
    let response = Command::new(env!("CARGO_BIN_EXE_releases"))
        .args([
            "managed-publish",
            "--tenant",
            "tenant",
            "--project",
            "project",
            "--build",
            &build.id,
            "--config",
        ])
        .arg(config)
        .arg("--database")
        .arg(root.path().join("releases.db"))
        .arg("--artifact-spool")
        .arg(root.path().join("artifacts"))
        .env_remove("RELEASES_CONFIG")
        .env_remove("RELEASES_HORDE_ATTESTATION_KEY")
        .env_remove("RELEASES_ADAM_ACCEPTANCE_KEY")
        .output()
        .unwrap();
    assert!(
        response.status.success(),
        "{}",
        String::from_utf8_lossy(&response.stderr)
    );
    let published: releases::managed::Publication =
        serde_json::from_slice(&response.stdout).unwrap();
    assert_eq!(published.artifacts.len(), 1);
    drop(store);
    let store = Store::open(root.path().join("releases.db")).unwrap();
    let publisher = destination.connect().unwrap();
    assert_eq!(
        publisher
            .publish_build(&store, &spool, "tenant", "project", &build.id)
            .await
            .unwrap(),
        published
    );
    assert_eq!(
        project.reconcile(&store).unwrap().unwrap().state,
        State::Succeeded
    );
    println!(
        "verified merged source → Dagger → durable S3 publication in {:?}",
        started.elapsed()
    );
}
