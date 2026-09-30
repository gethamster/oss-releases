use releases::publish::{PublishOperations, PublishRequest, publish};
use serde_json::{Value, json};
use std::{path::Path, process::Command, sync::Mutex};

fn git(dir: &Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap().trim().into()
}

struct MockCloud {
    calls: Mutex<Vec<Vec<String>>>,
    immutable: bool,
    existing: bool,
    candidate_tag: Option<String>,
    advance_main_on_build: Option<std::path::PathBuf>,
}

impl PublishOperations for MockCloud {
    fn gcloud(&self, args: &[String]) -> Result<Value, Box<dyn std::error::Error>> {
        self.calls.lock().unwrap().push(args.to_vec());
        match args.get(1).map(String::as_str) {
            Some("repositories") => Ok(json!({"dockerConfig":{"immutableTags":self.immutable}})),
            Some("docker") => {
                if args.get(2).map(String::as_str) == Some("images") {
                    return Ok(if self.existing || self.candidate_tag.is_some() {
                        json!([{"package":"release"}])
                    } else {
                        json!([])
                    });
                }
                if args.get(3).map(String::as_str) == Some("add") {
                    return Ok(Value::Null);
                }
                let built = self
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|call| call.get(1).map(String::as_str) == Some("submit"));
                if !self.existing && !built {
                    if let Some(candidate) = &self.candidate_tag {
                        return Ok(
                            json!([{"tag":format!("projects/p/locations/us-central1/repositories/apps/packages/release/tags/{candidate}")}]),
                        );
                    }
                    return Err("NOT_FOUND: image package does not exist".into());
                }
                if self.existing || built {
                    Ok(
                        json!([{"tag":"projects/p/locations/us-central1/repositories/apps/packages/release/tags/v0.1.0",
                        "version":format!("projects/p/locations/us-central1/repositories/apps/packages/release/versions/sha256:{}", "a".repeat(64))}]),
                    )
                } else {
                    Ok(json!([]))
                }
            }
            Some("submit") => {
                assert!(args.iter().any(|arg| arg == "--suppress-logs"));
                assert!(args.iter().any(|arg| arg == "--service-account=projects/p/serviceAccounts/builder@p.iam.gserviceaccount.com"));
                assert!(args.iter().any(|arg| arg
                    == "--gcs-source-staging-dir=gs://horde-fleet-system-releases-builds/source"));
                assert!(
                    args.iter()
                        .any(|arg| arg
                            == "--gcs-log-dir=gs://horde-fleet-system-releases-builds/logs")
                );
                let source = Path::new(&args[2]);
                assert_eq!(
                    std::fs::read_to_string(source.join("file")).unwrap(),
                    "exact commit\n"
                );
                if let Some(worktree) = &self.advance_main_on_build {
                    std::fs::write(worktree.join("new-file"), "new main\n").unwrap();
                    git(worktree, &["add", "."]);
                    git(worktree, &["commit", "-m", "new main"]);
                    git(worktree, &["push", "origin", "main"]);
                }
                assert!(!args.iter().any(|arg| arg.starts_with("--tag=")));
                let config_path = args
                    .iter()
                    .find_map(|arg| arg.strip_prefix("--config="))
                    .expect("explicit build config required");
                let config: Value =
                    serde_json::from_slice(&std::fs::read(config_path).unwrap()).unwrap();
                assert_eq!(config["steps"].as_array().unwrap().len(), 1);
                let step = &config["steps"][0];
                assert!(
                    step["name"]
                        .as_str()
                        .unwrap()
                        .starts_with("gcr.io/cloud-builders/docker@sha256:")
                );
                assert_eq!(step["env"], json!(["DOCKER_BUILDKIT=1"]));
                let tag = config["images"][0].as_str().unwrap();
                assert!(tag.starts_with("us-central1-docker.pkg.dev/p/apps/release:build-v0.1.0-"));
                assert_eq!(step["args"], json!(["build", "--tag", tag, "."]));
                assert!(args.iter().any(|arg| arg == "--project=p"));
                assert!(args.iter().any(|arg| arg == "--region=us-central1"));
                assert!(args.iter().any(|arg| arg
                    == "--impersonate-service-account=submitter@p.iam.gserviceaccount.com"));
                Ok(
                    json!({"status":"SUCCESS","id":"build-123","results":{"images":[
                    {"name":tag,
                        "digest":format!("sha256:{}", "a".repeat(64))}]}}),
                )
            }
            _ => Err("unexpected gcloud operation".into()),
        }
    }
}

fn fixture() -> (tempfile::TempDir, PublishRequest) {
    let temp = tempfile::tempdir().unwrap();
    let bare = temp.path().join("remote.git");
    let source = temp.path().join("source");
    std::fs::create_dir(&source).unwrap();
    git(temp.path(), &["init", "--bare", bare.to_str().unwrap()]);
    git(&source, &["init", "-b", "main"]);
    git(&source, &["config", "user.email", "test@example.com"]);
    git(&source, &["config", "user.name", "Test"]);
    std::fs::write(source.join("Dockerfile"), "FROM scratch\n").unwrap();
    std::fs::write(source.join("file"), "exact commit\n").unwrap();
    git(&source, &["add", "."]);
    git(&source, &["commit", "-m", "release"]);
    let sha = git(&source, &["rev-parse", "HEAD"]);
    git(
        &source,
        &["remote", "add", "origin", bare.to_str().unwrap()],
    );
    git(&source, &["push", "origin", "main"]);
    (
        temp,
        PublishRequest {
            source,
            commit_sha: sha,
            version: "v0.1.0".into(),
            image: "us-central1-docker.pkg.dev/p/apps/release".into(),
            project: "p".into(),
            location: "us-central1".into(),
            repository: "apps".into(),
            build_bucket: "horde-fleet-system-releases-builds".into(),
            builder_service_account: "projects/p/serviceAccounts/builder@p.iam.gserviceaccount.com"
                .into(),
            submitter_service_account: "submitter@p.iam.gserviceaccount.com".into(),
        },
    )
}

#[test]
fn publishes_exact_remote_main_to_immutable_tag_and_receipts_digest() {
    let (_temp, req) = fixture();
    let cloud = MockCloud {
        calls: Mutex::new(Vec::new()),
        immutable: true,
        existing: false,
        candidate_tag: None,
        advance_main_on_build: None,
    };
    let receipt = publish(&req, &cloud).unwrap();
    assert_eq!(receipt.commit_sha, req.commit_sha);
    assert_eq!(receipt.version, "v0.1.0");
    assert_eq!(
        receipt.image_ref,
        format!("{}@sha256:{}", req.image, "a".repeat(64))
    );
    assert_eq!(receipt.build_id, "build-123");
    assert_eq!(cloud.calls.lock().unwrap().len(), 5);
}

#[test]
fn refuses_mutable_repository_existing_version_and_moved_main() {
    let (_temp, req) = fixture();
    let mutable = MockCloud {
        calls: Mutex::new(Vec::new()),
        immutable: false,
        existing: false,
        candidate_tag: None,
        advance_main_on_build: None,
    };
    assert!(publish(&req, &mutable).is_err());
    assert_eq!(mutable.calls.lock().unwrap().len(), 1);
    let existing = MockCloud {
        calls: Mutex::new(Vec::new()),
        immutable: true,
        existing: true,
        candidate_tag: None,
        advance_main_on_build: None,
    };
    assert!(publish(&req, &existing).is_err());
    assert_eq!(existing.calls.lock().unwrap().len(), 3);
    let mut wrong = req.clone();
    wrong.commit_sha = "b".repeat(40);
    assert!(publish(&wrong, &existing).is_err());
    let mut wrong_bucket = req.clone();
    wrong_bucket.build_bucket = "gs://other-project/bucket".into();
    assert!(publish(&wrong_bucket, &existing).is_err());
    let mut wrong_builder = req.clone();
    wrong_builder.builder_service_account = "builder@p.iam.gserviceaccount.com".into();
    let builder_cloud = MockCloud {
        calls: Mutex::new(Vec::new()),
        immutable: true,
        existing: false,
        candidate_tag: None,
        advance_main_on_build: None,
    };
    assert!(publish(&wrong_builder, &builder_cloud).is_err());
    assert!(builder_cloud.calls.lock().unwrap().is_empty());
    std::fs::write(req.source.join("file"), "dirty\n").unwrap();
    assert!(publish(&req, &existing).is_err());
}

#[test]
fn moving_main_during_build_does_not_publish_version_tag() {
    let (_temp, req) = fixture();
    let cloud = MockCloud {
        calls: Mutex::new(Vec::new()),
        immutable: true,
        existing: false,
        candidate_tag: None,
        advance_main_on_build: Some(req.source.clone()),
    };
    assert!(publish(&req, &cloud).is_err());
    assert!(
        !cloud
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|args| args.get(3).map(String::as_str) == Some("add"))
    );
}

#[test]
fn existing_candidate_requires_operator_reconciliation_before_rebuild() {
    let (_temp, req) = fixture();
    let cloud = MockCloud {
        calls: Mutex::new(Vec::new()),
        immutable: true,
        existing: false,
        candidate_tag: Some(format!("build-v0.1.0-{}", &req.commit_sha[..20])),
        advance_main_on_build: None,
    };
    assert!(publish(&req, &cloud).is_err());
    assert!(
        !cloud
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| { call.get(1).map(String::as_str) == Some("submit") })
    );
}
