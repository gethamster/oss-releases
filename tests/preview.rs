use std::{cell::RefCell, error::Error, path::Path, process::Command};

use releases::{
    config::{CloudRunConfig, ProjectConfig},
    model::{Checkpoint, PreviewState},
    preview::{BuildEvidence, PreviewOperations, build_preview_with_ops, preview_id_for},
    store::Store,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn git(dir: &Path, args: &[&str]) -> TestResult<String> {
    let output = Command::new("git").current_dir(dir).args(args).output()?;
    if !output.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

struct Fixture {
    _dir: tempfile::TempDir,
    project: ProjectConfig,
    checkpoint: Checkpoint,
    store: Store,
}

fn fixture() -> TestResult<Fixture> {
    let dir = tempfile::tempdir()?;
    let remote = dir.path().join("remote.git");
    let work = dir.path().join("work");
    std::fs::create_dir(&work)?;
    git(dir.path(), &["init", "--bare", remote.to_str().unwrap()])?;
    git(&work, &["init", "--initial-branch=main"])?;
    git(&work, &["config", "user.name", "Preview Test"])?;
    git(&work, &["config", "user.email", "preview@example.invalid"])?;
    std::fs::write(work.join("Dockerfile"), "FROM scratch\n")?;
    git(&work, &["add", "Dockerfile"])?;
    git(&work, &["commit", "-m", "base"])?;
    git(
        &work,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    )?;
    git(&work, &["push", "origin", "main"])?;
    git(&work, &["checkout", "-b", "run-1"])?;
    std::fs::write(work.join("revision.txt"), "checkpoint content\n")?;
    git(&work, &["add", "revision.txt"])?;
    git(&work, &["commit", "-m", "validated checkpoint"])?;
    let commit_sha = git(&work, &["rev-parse", "HEAD"])?;
    git(&work, &["push", "origin", "run-1"])?;

    let project = ProjectConfig {
        tenant_id: "tenant-a".into(),
        project_id: "project-a".into(),
        github: None,
        git_remote: remote.to_string_lossy().into_owned(),
        atomic_git_http: false,
        git_bearer_token_env: None,
        main_branch: "main".into(),
        required_checks: vec![vec!["cargo".into(), "test".into()]],
        allowed_image_prefix: "us-docker.pkg.dev/example/builds/app".into(),
        docker_compose: None,
        native_process: None,
        cloud_run: CloudRunConfig {
            project: "tenant-gcp".into(),
            region: "us-central1".into(),
            service: "production".into(),
            preview_service_prefix: "preview".into(),
            builder_service_account: "builder@example.iam.gserviceaccount.com".into(),
            deployer_service_account: "deployer@example.iam.gserviceaccount.com".into(),
            runtime_service_account: "production@example.iam.gserviceaccount.com".into(),
            preview_runtime_service_account: "preview@example.iam.gserviceaccount.com".into(),
            health_url: "https://production.example.invalid/healthz".into(),
        },
    };
    let checkpoint = Checkpoint {
        tenant_id: project.tenant_id.clone(),
        project_id: project.project_id.clone(),
        thread_id: Some("thread-1".into()),
        brief_id: Some("brief-1".into()),
        run_id: "run-1".into(),
        branch_ref: "refs/heads/run-1".into(),
        commit_sha,
        validation_id: "validation-1".into(),
        passed_checks: project.required_checks.clone(),
        tree_sha: None,
        expected_main_head: None,
        artifact_digest: None,
        build_id: None,
        artifact_protocol_version: None,
        artifact: None,
    };
    let store = Store::open(dir.path().join("releases.sqlite"))?;
    Ok(Fixture {
        _dir: dir,
        project,
        checkpoint,
        store,
    })
}

#[derive(Default)]
struct MockOperations {
    builds: RefCell<Vec<(String, String)>>,
    deploys: RefCell<Vec<(String, String)>>,
    fail_next_deploy: RefCell<bool>,
    build_digest_override: RefCell<Option<String>>,
}

impl PreviewOperations for MockOperations {
    fn build_push(
        &self,
        source: &Path,
        image_tag: &str,
        _project: &ProjectConfig,
    ) -> TestResult<BuildEvidence> {
        let head = git(source, &["rev-parse", "HEAD"])?;
        self.builds.borrow_mut().push((head, image_tag.into()));
        Ok(BuildEvidence {
            digest: self
                .build_digest_override
                .borrow()
                .clone()
                .unwrap_or_else(|| format!("sha256:{}", "a".repeat(64))),
            build_id: "build-1".into(),
        })
    }

    fn deploy(
        &self,
        service_name: &str,
        image_ref: &str,
        _project: &ProjectConfig,
    ) -> TestResult<String> {
        self.deploys
            .borrow_mut()
            .push((service_name.into(), image_ref.into()));
        if std::mem::take(&mut *self.fail_next_deploy.borrow_mut()) {
            return Err("simulated deployment failure token=private".into());
        }
        Ok(format!("https://{service_name}-abc.a.run.app"))
    }
}

#[test]
fn builds_fetched_exact_commit_and_deploys_only_its_digest() -> TestResult {
    let fixture = fixture()?;
    let ops = MockOperations::default();
    let id = preview_id_for(&fixture.checkpoint);

    let record = build_preview_with_ops(
        &fixture.checkpoint,
        &fixture.project,
        &fixture.store,
        &id,
        &ops,
    )?;
    assert_eq!(record.state, PreviewState::Ready);
    assert_eq!(record.commit_sha, fixture.checkpoint.commit_sha);
    let expected_digest = format!(
        "{}@sha256:{}",
        fixture.project.allowed_image_prefix,
        "a".repeat(64)
    );
    assert_eq!(
        record.artifact_digest.as_deref(),
        Some(expected_digest.as_str())
    );
    assert_eq!(record.build_id.as_deref(), Some("build-1"));
    assert_eq!(ops.builds.borrow().len(), 1);
    assert_eq!(ops.builds.borrow()[0].0, fixture.checkpoint.commit_sha);
    assert_eq!(ops.deploys.borrow().len(), 1);
    assert!(
        ops.deploys.borrow()[0]
            .1
            .ends_with(&format!("@sha256:{}", "a".repeat(64)))
    );
    assert_eq!(fixture.store.get_preview(&id)?.unwrap().url, record.url);

    let repeated = build_preview_with_ops(
        &fixture.checkpoint,
        &fixture.project,
        &fixture.store,
        &id,
        &ops,
    )?;
    assert_eq!(repeated.url, record.url);
    assert_eq!(ops.builds.borrow().len(), 1);
    assert_eq!(ops.deploys.borrow().len(), 1);
    Ok(())
}

#[test]
fn failed_deploy_preserves_built_digest_and_retries_without_rebuild() -> TestResult {
    let fixture = fixture()?;
    let ops = MockOperations::default();
    *ops.fail_next_deploy.borrow_mut() = true;
    let id = preview_id_for(&fixture.checkpoint);

    let failure = build_preview_with_ops(
        &fixture.checkpoint,
        &fixture.project,
        &fixture.store,
        &id,
        &ops,
    )
    .unwrap_err()
    .to_string();
    assert_eq!(failure, "preview deployment or readback failed");
    let failed = fixture.store.get_preview(&id)?.unwrap();
    assert_eq!(failed.state, PreviewState::RetryableFailure);
    assert_eq!(
        failed.reason.as_deref(),
        Some("preview deployment or readback failed")
    );
    assert!(failed.artifact_digest.is_some());
    assert_eq!(ops.builds.borrow().len(), 1);

    let ready = build_preview_with_ops(
        &fixture.checkpoint,
        &fixture.project,
        &fixture.store,
        &id,
        &ops,
    )?;
    assert_eq!(ready.state, PreviewState::Ready);
    assert_eq!(ops.builds.borrow().len(), 1);
    assert_eq!(ops.deploys.borrow().len(), 2);
    let remote_head = git(
        fixture._dir.path(),
        &[
            "--git-dir",
            &fixture.project.git_remote,
            "rev-parse",
            "refs/heads/run-1",
        ],
    )?;
    assert_eq!(remote_head, fixture.checkpoint.commit_sha);
    Ok(())
}

#[test]
fn refuses_checkpoint_that_is_not_current_run_head() -> TestResult {
    let fixture = fixture()?;
    let ops = MockOperations::default();
    let mut checkpoint = fixture.checkpoint.clone();
    checkpoint.commit_sha = "b".repeat(40);
    let id = preview_id_for(&checkpoint);

    assert!(
        build_preview_with_ops(&checkpoint, &fixture.project, &fixture.store, &id, &ops).is_err()
    );
    assert!(ops.builds.borrow().is_empty());
    assert!(ops.deploys.borrow().is_empty());
    Ok(())
}

#[test]
fn rejects_builder_response_without_immutable_digest() -> TestResult {
    let fixture = fixture()?;
    let ops = MockOperations::default();
    *ops.build_digest_override.borrow_mut() = Some("latest".into());
    let id = preview_id_for(&fixture.checkpoint);

    assert!(
        build_preview_with_ops(
            &fixture.checkpoint,
            &fixture.project,
            &fixture.store,
            &id,
            &ops
        )
        .is_err()
    );
    assert_eq!(
        fixture.store.get_preview(&id)?.unwrap().state,
        PreviewState::Held
    );
    assert!(ops.deploys.borrow().is_empty());
    Ok(())
}

#[test]
fn transient_git_fetch_failure_can_retry_same_checkpoint() -> TestResult {
    let fixture = fixture()?;
    let ops = MockOperations::default();
    let id = preview_id_for(&fixture.checkpoint);
    let mut unavailable_project = fixture.project.clone();
    unavailable_project.git_remote = fixture
        ._dir
        .path()
        .join("temporarily-unavailable.git")
        .to_string_lossy()
        .into_owned();

    assert!(
        build_preview_with_ops(
            &fixture.checkpoint,
            &unavailable_project,
            &fixture.store,
            &id,
            &ops
        )
        .is_err()
    );
    assert_eq!(
        fixture.store.get_preview(&id)?.unwrap().state,
        PreviewState::RetryableFailure
    );
    assert!(ops.builds.borrow().is_empty());

    let ready = build_preview_with_ops(
        &fixture.checkpoint,
        &fixture.project,
        &fixture.store,
        &id,
        &ops,
    )?;
    assert_eq!(ready.state, PreviewState::Ready);
    assert_eq!(ops.builds.borrow().len(), 1);
    Ok(())
}

#[test]
fn newer_checkpoint_holds_old_preview_before_reusing_run_service() -> TestResult {
    let fixture = fixture()?;
    let ops = MockOperations::default();
    let first_id = preview_id_for(&fixture.checkpoint);
    build_preview_with_ops(
        &fixture.checkpoint,
        &fixture.project,
        &fixture.store,
        &first_id,
        &ops,
    )?;

    let work = fixture._dir.path().join("work");
    std::fs::write(work.join("revision.txt"), "new checkpoint content\n")?;
    git(&work, &["add", "revision.txt"])?;
    git(&work, &["commit", "-m", "second validated checkpoint"])?;
    git(&work, &["push", "origin", "run-1"])?;
    let mut second_checkpoint = fixture.checkpoint.clone();
    second_checkpoint.commit_sha = git(&work, &["rev-parse", "HEAD"])?;
    second_checkpoint.validation_id = "validation-2".into();
    let second_id = preview_id_for(&second_checkpoint);
    *ops.fail_next_deploy.borrow_mut() = true;

    assert!(
        build_preview_with_ops(
            &second_checkpoint,
            &fixture.project,
            &fixture.store,
            &second_id,
            &ops
        )
        .is_err()
    );
    assert_eq!(
        fixture.store.get_preview(&first_id)?.unwrap().state,
        PreviewState::Held
    );
    assert_eq!(
        fixture.store.get_preview(&second_id)?.unwrap().state,
        PreviewState::RetryableFailure
    );

    build_preview_with_ops(
        &second_checkpoint,
        &fixture.project,
        &fixture.store,
        &second_id,
        &ops,
    )?;
    assert_eq!(
        fixture.store.get_preview(&second_id)?.unwrap().state,
        PreviewState::Ready
    );
    assert_eq!(ops.deploys.borrow()[0].0, ops.deploys.borrow()[1].0);
    assert_eq!(ops.deploys.borrow()[1].0, ops.deploys.borrow()[2].0);
    Ok(())
}
