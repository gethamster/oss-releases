use super::*;
use crate::source::Provider;
use serde_json::json;

fn request() -> PreparationRequest {
    PreparationRequest {
        source: Source {
            provider: Provider::OurGit,
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            repository_id: "repo".into(),
            remote: "/fixture".into(),
            branch: "main".into(),
            credential_env: None,
            credential_broker: None,
        },
        revision: MergedRevision {
            schema_version: 1,
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            repository_id: "repo".into(),
            branch_ref: "refs/heads/main".into(),
            commit_sha: "a".repeat(40),
            tree_sha: "b".repeat(40),
        },
        platform: "linux/amd64".into(),
        retry: false,
        source_inputs: BTreeMap::new(),
        preparation: Preparation {
            git_dependencies: Vec::new(),
            workspace: ".".into(),
            ecosystem: "python".into(),
            fingerprint: "c".repeat(64),
            base_image: format!("registry.test/thread@sha256:{}", "d".repeat(64)),
            implementation_sha256: "e".repeat(64),
            selection: json!({"workspace":".","ecosystem":"python","fingerprint":"c".repeat(64)}),
            runtime: json!({"platform":"linux/amd64","base_image":format!("registry.test/thread@sha256:{}","d".repeat(64))}),
        },
    }
}

#[test]
fn preparation_claims_without_release_enrollment_and_deduplicates_source_only_edits() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("db")).unwrap();
    let mut input = request();
    let first = store.enqueue_preparation(&input).unwrap();
    input.revision.commit_sha = "f".repeat(40);
    assert_eq!(store.enqueue_preparation(&input).unwrap().id, first.id);
    assert!(
        store
            .managed_project("tenant", "project")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        store.pending_builds("tenant", "project", 10).unwrap(),
        vec![first.clone()]
    );
    assert_eq!(
        store.managed_project_scopes().unwrap(),
        vec![("tenant".into(), "project".into())]
    );
    assert!(
        store
            .claim_build("other", "project", &first.id, "worker", 1, 10)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .claim_build("tenant", "project", &first.id, "worker", 1, 10)
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .current_preparations("other", "project")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn superseded_inputs_cannot_be_claimed_or_selected_and_failed_retry_gets_new_identity() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("db")).unwrap();
    let mut input = request();
    let first = store.enqueue_preparation(&input).unwrap();
    input.preparation.fingerprint = "f".repeat(64);
    input.preparation.selection["fingerprint"] = json!(input.preparation.fingerprint);
    let second = store.enqueue_preparation(&input).unwrap();
    assert_ne!(first.id, second.id);
    assert!(
        store
            .claim_build("tenant", "project", &first.id, "worker", 1, 10)
            .unwrap()
            .is_none()
    );
    let claim = store
        .claim_build("tenant", "project", &second.id, "worker", 1, 10)
        .unwrap()
        .unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            &second.id,
            &claim.token,
            2,
            super::super::Outcome::Failed {
                code: "build_failed".into(),
            },
        )
        .unwrap();
    assert_eq!(store.enqueue_preparation(&input).unwrap().id, second.id);
    input.retry = true;
    let retry = store.enqueue_preparation(&input).unwrap();
    assert_ne!(retry.id, second.id);
    let current = store.current_preparations("tenant", "project").unwrap();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].build.id, retry.id);
}

#[test]
fn preparation_cannot_enable_publication_or_mismatch_runtime() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("db")).unwrap();
    let first = store.enqueue_preparation(&request()).unwrap();
    let mut config = first.configuration.clone();
    config.mode = Mode::Publish;
    assert!(
        store
            .enqueue_build("tenant", "project", &first.source_id, config)
            .is_err()
    );
    let mut input = request();
    input.platform = "linux/arm64".into();
    assert!(store.enqueue_preparation(&input).is_err());
    input = request();
    input.preparation.workspace = "../escape".into();
    assert!(store.enqueue_preparation(&input).is_err());
}

#[test]
fn module_archive_rejects_symlinks_and_wrong_digest() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("module.tar");
    let mut archive = tar::Builder::new(std::fs::File::create(&path).unwrap());
    let mut header = tar::Header::new_gnu();
    header.set_size(2);
    header.set_mode(0o644);
    header.set_cksum();
    archive
        .append_data(&mut header, "dagger.json", b"{}".as_slice())
        .unwrap();
    archive.finish().unwrap();
    drop(archive);
    let hash = hex::encode(Sha256::digest(std::fs::read(&path).unwrap()));
    assert!(extract_module(&path, &hash).is_ok());
    assert!(extract_module(&path, &"0".repeat(64)).is_err());
    let mut archive = tar::Builder::new(std::fs::File::create(&path).unwrap());
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    header.set_cksum();
    archive
        .append_link(&mut header, "escape", "/tmp/foreign")
        .unwrap();
    archive.finish().unwrap();
    drop(archive);
    let hash = hex::encode(Sha256::digest(std::fs::read(&path).unwrap()));
    assert!(extract_module(&path, &hash).is_err());
}

#[test]
fn retirement_preserves_receipts_and_open_downloads() {
    use super::super::{Artifact, ArtifactStore, Check, Outcome};
    use std::io::Read;
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("db")).unwrap();
    let spool = ArtifactStore::open(root.path().join("artifacts"), 1024).unwrap();
    let build = store.enqueue_preparation(&request()).unwrap();
    let claim = store
        .claim_build("tenant", "project", &build.id, "worker", 1, 10)
        .unwrap()
        .unwrap();
    let artifact = Artifact {
        name: "dependencies.tar.gz".into(),
        sha256: hex::encode(Sha256::digest(b"cache")),
        size: 5,
    };
    let path = spool
        .retain("tenant", "project", &artifact, b"cache".as_slice())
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
                    name: "dependencies".into(),
                    passed: true,
                    evidence_sha256: "a".repeat(64),
                }],
                artifacts: vec![artifact.clone()],
            },
        )
        .unwrap();
    store
        .prune_preparation_artifacts("tenant", "project", &spool, 3)
        .unwrap();
    assert!(path.exists());
    let mut active = std::fs::File::open(&path).unwrap();
    let receipt = store
        .build_result("tenant", "project", &build.id)
        .unwrap()
        .unwrap();
    let completed = store
        .find_build("tenant", "project", &build.id)
        .unwrap()
        .unwrap();
    let mut consumer = super::super::Project {
        follow_source_inputs: false,
        follow_artifact_inputs: false,
        source: Source {
            project_id: "consumer".into(),
            ..request().source
        },
        mode: Mode::Disabled,
        revision: 1,
        recipe: "release.json".into(),
        platform: "linux/amd64".into(),
        required_checks: vec!["test".into()],
        environment: String::new(),
        variables: BTreeMap::new(),
        source_inputs: BTreeMap::new(),
        artifact_inputs: BTreeMap::from([(
            "cache".into(),
            super::super::ArtifactInput {
                project_id: "project".into(),
                build_id: build.id.clone(),
                receipt_sha256: hex::encode(Sha256::digest(
                    artifact_input_receipt(&completed, &receipt).unwrap(),
                )),
                artifacts: vec![artifact.clone()],
            },
        )]),
        secrets: BTreeMap::new(),
        publication: None,
        deployment: None,
    };
    store.configure_project(&consumer).unwrap();
    store
        .remove_preparations("tenant", "project", None)
        .unwrap();
    store
        .prune_preparation_artifacts("tenant", "project", &spool, 3)
        .unwrap();
    assert!(
        path.exists(),
        "another project's artifact reference retains the cache"
    );
    consumer.artifact_inputs.clear();
    consumer.revision = 2;
    store.configure_project(&consumer).unwrap();
    store
        .prune_preparation_artifacts("tenant", "project", &spool, 3)
        .unwrap();
    assert!(!path.exists());
    assert!(store.preparation_artifacts_retired(&build.id).unwrap());
    assert!(
        store
            .build_result("tenant", "project", &build.id)
            .unwrap()
            .is_some()
    );
    let mut bytes = Vec::new();
    active.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"cache");
    store
        .prune_preparation_artifacts("tenant", "project", &spool, 3)
        .unwrap();
}

#[test]
fn local_image_identity_requires_a_verified_archive() {
    let mut input = request();
    input.preparation.base_image = format!("sha256:{}", "d".repeat(64));
    input.preparation.runtime["base_image"] = json!(input.preparation.base_image);
    assert!(input.preparation.validate().is_err());
    input.preparation.runtime["base_archive_sha256"] = json!("f".repeat(64));
    assert!(input.preparation.validate().is_ok());
}

#[test]
fn removing_one_workspace_preserves_sibling_preparations() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("db")).unwrap();
    let mut input = request();
    store.enqueue_preparation(&input).unwrap();
    input.preparation.workspace = "packages/second".into();
    input.preparation.selection["workspace"] = json!(input.preparation.workspace);
    let sibling = store.enqueue_preparation(&input).unwrap();
    store
        .remove_preparation_slot("tenant", "project", "repo", ".", "python", "linux/amd64")
        .unwrap();
    let current = store.current_preparations("tenant", "project").unwrap();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].build.id, sibling.id);
    store
        .remove_preparations("tenant", "project", None)
        .unwrap();
    assert!(store.has_preparation_scope("tenant", "project").unwrap());
}
