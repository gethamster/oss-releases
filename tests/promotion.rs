use base64::{Engine as _, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use releases::{
    Config, Engine, ReleaseRequest,
    cloudrun::Deployer,
    config::{CloudRunConfig, ProjectConfig},
    model::{Acceptance, Checkpoint, PreviewRecord, PreviewState, ReleaseState},
    store::Store,
};
use sha2::Sha256;
use std::{
    path::Path,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

struct Fixture {
    temp: tempfile::TempDir,
    main: String,
    run: String,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let bare = temp.path().join("remote.git");
        let work = temp.path().join("work");
        std::fs::create_dir(&work).unwrap();
        git(temp.path(), &["init", "--bare", bare.to_str().unwrap()]);
        git(&work, &["init", "-b", "main"]);
        git(&work, &["config", "user.email", "test@example.com"]);
        git(&work, &["config", "user.name", "Test"]);
        std::fs::write(work.join("file"), "base\n").unwrap();
        git(&work, &["add", "file"]);
        git(&work, &["commit", "-m", "base"]);
        let main = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&work, &["push", "origin", "main"]);
        git(&work, &["checkout", "-b", "horde/run-1"]);
        std::fs::write(work.join("file"), "change\n").unwrap();
        git(&work, &["commit", "-am", "change"]);
        let run = git(&work, &["rev-parse", "HEAD"]);
        git(&work, &["push", "origin", "horde/run-1"]);
        Self { temp, main, run }
    }

    fn remote(&self) -> String {
        self.temp.path().join("remote.git").to_str().unwrap().into()
    }
    fn work(&self) -> std::path::PathBuf {
        self.temp.path().join("work")
    }
    fn main_head(&self) -> String {
        git(&self.work(), &["ls-remote", "origin", "refs/heads/main"])
            .split_whitespace()
            .next()
            .unwrap()
            .into()
    }
}

struct MockDeployer {
    calls: Arc<AtomicUsize>,
    fail_first: bool,
    verify_failure: bool,
}
impl Deployer for MockDeployer {
    fn verify_checkpoint(
        &self,
        _: &ProjectConfig,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), String> {
        if self.verify_failure {
            Err("invalid provenance".into())
        } else {
            Ok(())
        }
    }
    fn deploy(&self, _: &ProjectConfig, _: &str) -> Result<(), String> {
        let number = self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_first && number == 0 {
            Err("temporary deploy error".into())
        } else {
            Ok(())
        }
    }
}

fn setup(f: &Fixture, fail_first: bool) -> (Engine, ReleaseRequest, Arc<AtomicUsize>) {
    setup_with_verification(f, fail_first, false)
}
fn setup_with_verification(
    f: &Fixture,
    fail_first: bool,
    verify_failure: bool,
) -> (Engine, ReleaseRequest, Arc<AtomicUsize>) {
    let digest = format!("us-docker.pkg.dev/t/p/app@sha256:{}", "a".repeat(64));
    let config = config_for(f);
    let store = Store::open(f.temp.path().join("release.db")).unwrap();
    let preview_id = "preview-1";
    store
        .put_preview(&PreviewRecord {
            schema_version: 1,
            preview_id: preview_id.into(),
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            thread_id: "thread-1".into(),
            brief_id: "brief-1".into(),
            run_id: "run-1".into(),
            branch_ref: "refs/heads/horde/run-1".into(),
            commit_sha: f.run.clone(),
            validation_id: "validation-1".into(),
            artifact_digest: Some(digest.clone()),
            build_id: Some("build-1".into()),
            url: Some("https://run.example.com".into()),
            state: PreviewState::Ready,
            reason: None,
            updated_at: chrono::Utc::now().to_rfc3339(),
        })
        .unwrap();
    let checkpoint = Checkpoint {
        tenant_id: "tenant".into(),
        project_id: "project".into(),
        thread_id: Some("thread-1".into()),
        brief_id: Some("brief-1".into()),
        run_id: "run-1".into(),
        branch_ref: "refs/heads/horde/run-1".into(),
        commit_sha: f.run.clone(),
        validation_id: "validation-1".into(),
        passed_checks: vec![vec!["cargo".into(), "test".into()]],
        tree_sha: None,
        expected_main_head: None,
        artifact_digest: None,
        build_id: None,
        artifact_protocol_version: None,
        artifact: None,
    };
    let payload = serde_json::to_vec(&checkpoint).unwrap();
    let key = vec![7u8; 32];
    let acceptance = Acceptance {
        tenant_id: "tenant".into(),
        project_id: "project".into(),
        thread_id: "thread-1".into(),
        brief_id: "brief-1".into(),
        run_id: "run-1".into(),
        branch_ref: "refs/heads/horde/run-1".into(),
        commit_sha: f.run.clone(),
        validation_id: "validation-1".into(),
        preview_id: preview_id.into(),
        artifact_digest: digest.clone(),
        decision: "accept".into(),
        actor_id: "human-1".into(),
        accepted_at: chrono::Utc::now().to_rfc3339(),
    };
    let acceptance_payload = serde_json::to_vec(&acceptance).unwrap();
    let acceptance_key = vec![8u8; 32];
    let req = ReleaseRequest {
        idempotency_key: "release-1".into(),
        expected_main_head: f.main.clone(),
        checkpoint_payload_b64: STANDARD.encode(&payload),
        checkpoint_signature_hex: checkpoint_signature(&payload, &key),
        preview_id: preview_id.into(),
        artifact_digest: digest,
        acceptance_payload_b64: STANDARD.encode(&acceptance_payload),
        acceptance_signature_hex: signature(
            &acceptance_payload,
            &acceptance_key,
            b"adam-run-acceptance-v1\0",
        ),
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let engine = Engine::with_deployer(
        config,
        store,
        key,
        acceptance_key,
        Box::new(MockDeployer {
            calls: calls.clone(),
            fail_first,
            verify_failure,
        }),
    );
    (engine, req, calls)
}

fn checkpoint_signature(payload: &[u8], key: &[u8]) -> String {
    signature(payload, key, b"horde-run-checkpoint-v1\0")
}

fn signature(payload: &[u8], key: &[u8], domain: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(domain);
    mac.update(payload);
    hex::encode(mac.finalize().into_bytes())
}

#[test]
fn promotes_exact_reviewed_digest_and_is_idempotent() {
    let f = Fixture::new();
    let (engine, req, calls) = setup(&f, false);
    assert_eq!(
        engine.promote(req.clone()).unwrap().state,
        ReleaseState::Succeeded
    );
    assert_ne!(f.main_head(), f.run);
    assert_eq!(
        git(
            &f.work(),
            &["--git-dir", &f.remote(), "rev-parse", "main^{tree}"]
        ),
        git(&f.work(), &["rev-parse", &format!("{}^{{tree}}", f.run)])
    );
    assert_eq!(engine.promote(req).unwrap().state, ReleaseState::Succeeded);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn resumes_after_deploy_failure_without_repush() {
    let f = Fixture::new();
    let (engine, req, calls) = setup(&f, true);
    assert_eq!(
        engine.promote(req.clone()).unwrap().state,
        ReleaseState::RetryableFailure
    );
    assert_ne!(f.main_head(), f.run);
    assert_eq!(
        git(
            &f.work(),
            &["--git-dir", &f.remote(), "rev-parse", "main^{tree}"]
        ),
        git(&f.work(), &["rev-parse", &format!("{}^{{tree}}", f.run)])
    );
    assert_eq!(engine.promote(req).unwrap().state, ReleaseState::Succeeded);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let store = Store::open(f.temp.path().join("release.db")).unwrap();
    let events = store
        .list_events("tenant", "project", 0, 100)
        .unwrap()
        .events;
    let states: Vec<_> = events.iter().map(|event| event.payload.state).collect();
    assert_eq!(
        states,
        vec![
            ReleaseState::Pending,
            ReleaseState::GitPromoted,
            ReleaseState::RetryableFailure,
            ReleaseState::GitPromoted,
            ReleaseState::Succeeded
        ]
    );
    assert!(
        events
            .iter()
            .all(|event| event.run_id == "run-1" && event.payload.commit_sha == f.run)
    );
}

#[test]
fn holds_when_branch_moves() {
    let f = Fixture::new();
    let (engine, req, calls) = setup(&f, false);
    std::fs::write(f.work().join("file"), "more\n").unwrap();
    git(&f.work(), &["commit", "-am", "more"]);
    git(&f.work(), &["push", "origin", "horde/run-1"]);
    assert_eq!(engine.promote(req).unwrap().state, ReleaseState::Held);
    assert_eq!(f.main_head(), f.main);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn rejects_tampered_attestation_and_unpreviewed_digest() {
    let f = Fixture::new();
    let (engine, mut req, _) = setup(&f, false);
    req.checkpoint_signature_hex = "00".repeat(32);
    assert!(engine.promote(req).is_err());
    let (engine, mut req, _) = setup(&f, false);
    req.acceptance_signature_hex = "00".repeat(32);
    assert!(engine.promote(req).is_err());
    let (engine, mut req, _) = setup(&f, false);
    let mut acceptance: Acceptance =
        serde_json::from_slice(&STANDARD.decode(&req.acceptance_payload_b64).unwrap()).unwrap();
    acceptance.decision = "reject".into();
    let payload = serde_json::to_vec(&acceptance).unwrap();
    req.acceptance_payload_b64 = STANDARD.encode(&payload);
    req.acceptance_signature_hex = signature(&payload, &[8u8; 32], b"adam-run-acceptance-v1\0");
    assert!(engine.promote(req).is_err());
    let (engine, mut req, _) = setup(&f, false);
    req.artifact_digest = format!("us-docker.pkg.dev/t/p/app@sha256:{}", "b".repeat(64));
    assert!(engine.promote(req).is_err());
    assert_eq!(f.main_head(), f.main);
}

#[test]
fn holds_when_main_moves_even_if_release_would_fast_forward() {
    let f = Fixture::new();
    let (engine, req, calls) = setup(&f, false);
    git(&f.work(), &["checkout", "main"]);
    std::fs::write(f.work().join("separate"), "new main commit\n").unwrap();
    git(&f.work(), &["add", "separate"]);
    git(&f.work(), &["commit", "-m", "main update"]);
    git(&f.work(), &["push", "origin", "main"]);
    assert_eq!(engine.promote(req).unwrap().state, ReleaseState::Held);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn holds_when_host_policy_rejects_direct_main_update() {
    let f = Fixture::new();
    let (engine, req, calls) = setup(&f, false);
    let hook = f.temp.path().join("remote.git/hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\necho protected branch >&2\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let outcome = engine.promote(req).unwrap();
    assert_eq!(outcome.state, ReleaseState::Held);
    assert_eq!(f.main_head(), f.main);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn holds_deployment_when_run_branch_moves_post_cas() {
    let f = Fixture::new();
    let (engine, req, calls) = setup(&f, true);
    std::fs::write(f.work().join("file"), "follow-up work\n").unwrap();
    git(&f.work(), &["commit", "-am", "follow-up"]);
    let next = git(&f.work(), &["rev-parse", "HEAD"]);
    git(
        &f.work(),
        &["push", "origin", "HEAD:refs/heads/staged-next"],
    );
    let hook = f.temp.path().join("remote.git/hooks/post-receive");
    std::fs::write(&hook, format!("#!/bin/sh\nwhile read old new ref; do\n  if [ \"$ref\" = refs/heads/main ]; then git update-ref refs/heads/horde/run-1 {next}; fi\ndone\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_eq!(
        engine.promote(req.clone()).unwrap().state,
        ReleaseState::Held
    );
    assert_ne!(f.main_head(), f.run);
    assert_eq!(
        git(
            &f.work(),
            &["--git-dir", &f.remote(), "rev-parse", "main^{tree}"]
        ),
        git(&f.work(), &["rev-parse", &format!("{}^{{tree}}", f.run)])
    );
    assert_eq!(
        git(
            &f.work(),
            &["ls-remote", "origin", "refs/heads/horde/run-1"]
        )
        .split_whitespace()
        .next(),
        Some(next.as_str())
    );
    assert_eq!(engine.promote(req).unwrap().state, ReleaseState::Held);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn signed_tree_mismatch_holds_without_promotion() {
    let f = Fixture::new();
    let (engine, mut req, calls) = setup(&f, false);
    let mut checkpoint: Checkpoint =
        serde_json::from_slice(&STANDARD.decode(&req.checkpoint_payload_b64).unwrap()).unwrap();
    checkpoint.tree_sha = Some("a".repeat(40));
    let payload = serde_json::to_vec(&checkpoint).unwrap();
    req.checkpoint_payload_b64 = STANDARD.encode(&payload);
    req.checkpoint_signature_hex = checkpoint_signature(&payload, &[7u8; 32]);
    assert_eq!(engine.promote(req).unwrap().state, ReleaseState::Held);
    assert_eq!(f.main_head(), f.main);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn merge_record_and_events_keep_built_commit_and_digest() {
    let f = Fixture::new();
    let (engine, req, _) = setup(&f, false);
    let result = engine.promote(req.clone()).unwrap();
    assert_eq!(result.commit_sha, f.run);
    assert_eq!(result.artifact_digest, req.artifact_digest);
    assert_eq!(
        result.merge_commit_sha.as_deref(),
        Some(f.main_head().as_str())
    );
    assert_eq!(result.expected_main_head.as_deref(), Some(f.main.as_str()));
    assert_ne!(result.merge_commit_sha.as_deref(), Some(f.run.as_str()));
    let parents = git(
        &f.work(),
        &[
            "--git-dir",
            &f.remote(),
            "rev-list",
            "--parents",
            "-1",
            "main",
        ],
    );
    assert_eq!(
        parents.split_whitespace().collect::<Vec<_>>(),
        [f.main_head(), f.main, f.run]
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );
}

#[test]
fn holds_when_checkpoint_has_not_integrated_expected_main() {
    let f = Fixture::new();
    let (engine, mut req, calls) = setup(&f, false);
    git(&f.work(), &["checkout", "main"]);
    std::fs::write(f.work().join("separate"), "main change").unwrap();
    git(&f.work(), &["add", "separate"]);
    git(&f.work(), &["commit", "-m", "main change"]);
    git(&f.work(), &["push", "origin", "main"]);
    req.expected_main_head = f.main_head();
    assert_eq!(engine.promote(req).unwrap().state, ReleaseState::Held);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn artifact_provenance_is_checked_before_git_write() {
    let f = Fixture::new();
    let (engine, req, calls) = setup_with_verification(&f, false, true);
    assert_eq!(
        engine.promote(req).unwrap().state,
        ReleaseState::RetryableFailure
    );
    assert_eq!(f.main_head(), f.main);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

fn config_for(f: &Fixture) -> Config {
    Config {
        projects: vec![ProjectConfig {
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            github: None,
            git_remote: f.remote(),
            atomic_git_http: false,
            git_bearer_token_env: None,
            main_branch: "main".into(),
            required_checks: vec![vec!["cargo".into(), "test".into()]],
            allowed_image_prefix: "us-docker.pkg.dev/t/p/app".into(),
            docker_compose: None,
            native_process: None,
            cloud_run: CloudRunConfig {
                project: "target".into(),
                region: "us-central1".into(),
                service: "app".into(),
                preview_service_prefix: "run".into(),
                builder_service_account: "builder@target.iam.gserviceaccount.com".into(),
                deployer_service_account: "deployer@target.iam.gserviceaccount.com".into(),
                runtime_service_account: "app@target.iam.gserviceaccount.com".into(),
                preview_runtime_service_account: "preview@target.iam.gserviceaccount.com".into(),
                health_url: "https://example.com/health".into(),
            },
        }],
    }
}

#[path = "promotion/recovery.rs"]
mod recovery;
