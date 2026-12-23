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
            aliases: Vec::new(),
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
        digest: crate::managed::ContentDigest::Sha256(hex::encode(Sha256::digest(b"cache"))),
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
                    evidence: crate::managed::ContentDigest::Sha256("a".repeat(64)),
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
        follow_approved_source: false,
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
    let claim = store
        .claim_build("tenant", "project", &sibling.id, "worker", 1, 10)
        .unwrap()
        .unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            &sibling.id,
            &claim.token,
            2,
            super::super::Outcome::Failed {
                code: "build_failed".into(),
            },
        )
        .unwrap();
    store
        .remove_preparations("tenant", "project", None)
        .unwrap();
    // The finished build is evidence, so the scope stays known without a slot.
    assert!(store.has_preparation_scope("tenant", "project").unwrap());
}

/// A request in the shape of a real workspace: one path and one SHA-256 for each
/// dependency input file. 497 files is the root of oss-system (about 67 KiB).
fn with_inputs(mut input: PreparationRequest, files: usize) -> PreparationRequest {
    let inputs: serde_json::Map<String, serde_json::Value> = (0..files)
        .map(|n| {
            (
                format!("crates/workspace-member-{n:05}/sources/dependency/tree/Cargo.toml"),
                json!(hex::encode(Sha256::digest(n.to_string()))),
            )
        })
        .collect();
    input.preparation.selection["inputs"] = inputs.into();
    input
}

fn in_workspace(mut input: PreparationRequest, workspace: &str) -> PreparationRequest {
    input.preparation.workspace = workspace.into();
    input.preparation.selection["workspace"] = json!(workspace);
    input
}

fn with_fingerprint(mut input: PreparationRequest, fingerprint: char) -> PreparationRequest {
    input.preparation.fingerprint = fingerprint.to_string().repeat(64);
    input.preparation.selection["fingerprint"] = json!(input.preparation.fingerprint);
    input
}

fn stored_builds(store: &Store) -> Vec<String> {
    let mut statement = store
        .conn
        .prepare("SELECT id FROM managed_builds ORDER BY rowid")
        .unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn fail(store: &Store, id: &str, now: i64) {
    let claim = store
        .claim_build("tenant", "project", id, "worker", now, 10)
        .unwrap()
        .unwrap();
    store
        .finish_build(
            "tenant",
            "project",
            id,
            &claim.token,
            now + 1,
            super::super::Outcome::Failed {
                code: "build_failed".into(),
            },
        )
        .unwrap();
}

#[test]
fn a_request_is_judged_before_any_source_is_read() {
    // The fixture's remote does not exist, so only reading it can fail.
    assert!(request().validate().is_ok());
    assert!(request().verify_source().is_err());

    let mut input = request();
    input.platform = "linux/arm64".into();
    assert!(input.validate().is_err(), "runtime names another platform");
    input = request();
    input.platform = "darwin/arm64".into();
    input.preparation.runtime["platform"] = json!("darwin/arm64");
    assert!(input.validate().is_err(), "no worker runs this platform");
    input = request();
    input.revision.repository_id = "other".into();
    assert!(input.validate().is_err(), "revision of another repository");
    input = request();
    input.revision.project_id = "other".into();
    assert!(input.validate().is_err(), "revision of another project");
    input = request();
    input.preparation.git_dependencies = vec![GitDependency {
        input: "library".into(),
        remote: "/library".into(),
        commit: "a".repeat(40),
    }];
    assert!(input.validate().is_err(), "Git dependency with no input");
    let dependency = PreparationSource {
        source: Source {
            repository_id: "library".into(),
            remote: "/library".into(),
            ..request().source
        },
        revision: MergedRevision {
            repository_id: "library".into(),
            ..request().revision
        },
    };
    input.source_inputs = BTreeMap::from([("library".into(), dependency.clone())]);
    assert!(input.validate().is_ok());
    input
        .source_inputs
        .get_mut("library")
        .unwrap()
        .revision
        .commit_sha = "f".repeat(40);
    assert!(
        input.validate().is_err(),
        "Git dependency at another commit"
    );
    input.source_inputs = BTreeMap::from([("library".into(), dependency.clone())]);
    input
        .source_inputs
        .get_mut("library")
        .unwrap()
        .source
        .repository_id = "moved".into();
    assert!(
        input.validate().is_err(),
        "input revision of another source"
    );
    input.source_inputs = BTreeMap::from([("library".into(), dependency)]);
    let foreign = input.source_inputs.get_mut("library").unwrap();
    foreign.source.project_id = "other".into();
    foreign.revision.project_id = "other".into();
    assert!(input.validate().is_err(), "input of another project");
}

#[test]
fn a_real_rust_workspace_fits_and_the_limit_is_exact() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("db")).unwrap();
    let input = with_inputs(request(), 497);
    let size = serde_json::to_vec(&input.preparation).unwrap().len();
    assert!(
        size > 64 * 1024,
        "larger than the old limit and old body limit: {size}"
    );
    let build = store.enqueue_preparation(&input).unwrap();
    // The worker reads the selection again from the build and the stored request.
    assert_eq!(
        build.configuration.preparation.as_ref(),
        Some(&input.preparation)
    );
    assert_eq!(
        store
            .preparation_request(&build)
            .unwrap()
            .unwrap()
            .preparation,
        input.preparation
    );
    assert_eq!(
        store.current_preparations("tenant", "project").unwrap()[0].build,
        build
    );

    // Pad one input path so the preparation is exactly the limit, then one byte more.
    let mut exact = with_inputs(in_workspace(request(), "exact"), 1800);
    let room = MAX_PREPARATION_BYTES - serde_json::to_vec(&exact.preparation).unwrap().len();
    exact.preparation.selection["inputs"]["pad"] = json!("p".repeat(room - r#""pad":"","#.len()));
    assert_eq!(
        serde_json::to_vec(&exact.preparation).unwrap().len(),
        MAX_PREPARATION_BYTES
    );
    store.enqueue_preparation(&exact).unwrap();
    // A workspace name of the same length, and one more byte of padding.
    let mut over = in_workspace(exact, "above");
    let pad = &mut over.preparation.selection["inputs"]["pad"];
    *pad = json!(format!("{}p", pad.as_str().unwrap()));
    assert_eq!(
        serde_json::to_vec(&over.preparation).unwrap().len(),
        MAX_PREPARATION_BYTES + 1
    );
    assert!(over.validate().is_err());
    assert!(store.enqueue_preparation(&over).is_err());
    assert_eq!(
        stored_builds(&store).len(),
        2,
        "a refused request stores nothing"
    );
}

#[test]
fn a_page_of_pending_builds_is_bounded_in_bytes() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("db")).unwrap();
    let large = with_inputs(request(), 1800);
    let mut ids = Vec::new();
    for slot in 0..30 {
        let input = in_workspace(large.clone(), &format!("workspace-{slot:02}"));
        ids.push(store.enqueue_preparation(&input).unwrap().id);
    }
    let page = store.pending_builds("tenant", "project", 100).unwrap();
    let bytes = serde_json::to_vec(&page).unwrap().len();
    // A controller reads at most 8 MiB of this response.
    assert!(
        bytes <= super::super::PENDING_PAGE_BYTES + 64 * 1024,
        "{bytes}"
    );
    assert!(page.len() < ids.len() && page.len() >= 20, "{}", page.len());
    assert_eq!(
        page.iter().map(|build| &build.id).collect::<Vec<_>>(),
        ids.iter().take(page.len()).collect::<Vec<_>>(),
        "the oldest builds, in order"
    );
    // One build is returned even when it alone is over the allowance.
    assert_eq!(
        store.pending_builds("tenant", "project", 1).unwrap().len(),
        1
    );
    // When the head of the queue finishes, the next poll reaches the rest.
    for id in &ids[..page.len()] {
        fail(&store, id, 1);
    }
    let rest = store.pending_builds("tenant", "project", 100).unwrap();
    assert_eq!(
        rest.iter().map(|build| &build.id).collect::<Vec<_>>(),
        ids.iter().skip(page.len()).collect::<Vec<_>>()
    );
}

#[test]
fn a_replaced_or_retired_slot_removes_its_build_that_has_no_result() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("db")).unwrap();
    let now = chrono::Utc::now().timestamp();
    let sources = |store: &Store| -> i64 {
        store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM managed_preparation_sources",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };

    // Queued and replaced: nothing can claim it, so it is removed.
    let queued = store.enqueue_preparation(&request()).unwrap();
    let failed = store
        .enqueue_preparation(&with_fingerprint(request(), '1'))
        .unwrap();
    assert_eq!(stored_builds(&store), std::slice::from_ref(&failed.id));
    assert_eq!(sources(&store), 1);
    assert!(
        store
            .find_build("tenant", "project", &queued.id)
            .unwrap()
            .is_none()
    );

    // Finished and replaced: the receipt is evidence, so it stays.
    fail(&store, &failed.id, 1);
    let held = store
        .enqueue_preparation(&with_fingerprint(request(), '2'))
        .unwrap();
    assert_eq!(stored_builds(&store), [failed.id.clone(), held.id.clone()]);

    // Replaced while a worker holds a live lease: the worker can still finish it.
    let claim = store
        .claim_build("tenant", "project", &held.id, "worker", now, 3600)
        .unwrap()
        .unwrap();
    let expired = store
        .enqueue_preparation(&with_fingerprint(request(), '3'))
        .unwrap();
    assert_eq!(
        stored_builds(&store),
        [failed.id.clone(), held.id.clone(), expired.id.clone()]
    );
    assert_eq!(
        store.pending_builds("tenant", "project", 10).unwrap(),
        std::slice::from_ref(&expired),
        "a build no slot names is not offered"
    );
    store
        .finish_build(
            "tenant",
            "project",
            &held.id,
            &claim.token,
            now + 1,
            super::super::Outcome::Failed {
                code: "build_failed".into(),
            },
        )
        .unwrap();

    // Replaced after its lease ran out: no worker can finish it, so it is removed
    // with its lease.
    store
        .claim_build("tenant", "project", &expired.id, "worker", 1, 10)
        .unwrap()
        .unwrap();
    let retired = store
        .enqueue_preparation(&with_fingerprint(request(), '4'))
        .unwrap();
    assert_eq!(
        stored_builds(&store),
        [failed.id.clone(), held.id.clone(), retired.id.clone()]
    );
    let leases: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM managed_build_leases", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(leases, 0);

    // Retired slot, and a sibling retired with the whole project.
    let sibling = store
        .enqueue_preparation(&in_workspace(request(), "packages/second"))
        .unwrap();
    store
        .remove_preparation_slot("tenant", "project", "repo", ".", "python", "linux/amd64")
        .unwrap();
    assert_eq!(
        stored_builds(&store),
        [failed.id.clone(), held.id.clone(), sibling.id.clone()]
    );
    store
        .remove_preparations("tenant", "project", None)
        .unwrap();
    assert_eq!(stored_builds(&store), [failed.id.clone(), held.id.clone()]);
    assert_eq!(sources(&store), 2);
    for id in [&failed.id, &held.id] {
        assert!(
            store
                .build_result("tenant", "project", id)
                .unwrap()
                .is_some()
        );
    }

    // The same request after its slot was retired is queued again and can run.
    let again = store.enqueue_preparation(&request()).unwrap();
    assert_eq!(again.id, queued.id);
    assert_eq!(again.state, State::Queued);
    assert!(
        store
            .claim_build("tenant", "project", &again.id, "worker", now, 60)
            .unwrap()
            .is_some()
    );
}

#[test]
fn builds_left_by_earlier_versions_are_removed_in_every_project() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path().join("db")).unwrap();
    let now = chrono::Utc::now().timestamp();
    // What an earlier version left: every replaced build stays, and a project
    // whose slots were all retired keeps its builds.
    let keep_rows = |store: &Store, input: &PreparationRequest| {
        let build = store.enqueue_preparation(input).unwrap();
        let record = serde_json::to_string(&build).unwrap();
        let request = serde_json::to_string(input).unwrap();
        move |store: &Store| {
            store
                .conn
                .execute(
                    "INSERT INTO managed_builds(id,tenant_id,project_id,record_json) VALUES(?1,?2,?3,?4)",
                    params![build.id, build.source.tenant_id, build.source.project_id, record],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO managed_preparation_sources(build_id,request_json) VALUES(?1,?2)",
                    params![build.id, request],
                )
                .unwrap();
            build
        }
    };
    let restore = keep_rows(&store, &request());
    let finished = store
        .enqueue_preparation(&with_fingerprint(request(), '1'))
        .unwrap();
    fail(&store, &finished.id, 1);
    let current = store
        .enqueue_preparation(&with_fingerprint(request(), '2'))
        .unwrap();
    let superseded = restore(&store);

    let slots = |store: &Store, project: &str| {
        store
            .conn
            .execute(
                "DELETE FROM managed_preparations WHERE project_id=?1",
                [project],
            )
            .unwrap()
    };
    let in_project = |project: &str| {
        let mut input = request();
        input.source.project_id = project.into();
        input.revision.project_id = project.into();
        input
    };
    // Retired by an earlier version after a worker took it and stopped: the
    // record says running and its lease ran out.
    let orphan = store.enqueue_preparation(&in_project("gone")).unwrap();
    store
        .claim_build("tenant", "gone", &orphan.id, "worker", 1, 10)
        .unwrap()
        .unwrap();
    assert_eq!(slots(&store, "gone"), 1);
    // Retired by an earlier version while a worker still holds it.
    let held = store.enqueue_preparation(&in_project("busy")).unwrap();
    store
        .claim_build("tenant", "busy", &held.id, "worker", now, 3600)
        .unwrap()
        .unwrap();
    assert_eq!(slots(&store, "busy"), 1);

    // An application build with no result is not a preparation and stays.
    let source = store.record_source(&request().revision).unwrap();
    let application = store
        .enqueue_build(
            "tenant",
            "project",
            &source,
            Configuration {
                preparation: None,
                recipe: "release.json".into(),
                required_checks: vec!["test".into()],
                ..request().configuration(1)
            },
        )
        .unwrap();

    let before = stored_builds(&store);
    assert_eq!(before.len(), 6);
    assert!(
        store
            .pending_builds("tenant", "project", 10)
            .unwrap()
            .iter()
            .all(|build| build.id != superseded.id)
    );
    assert_eq!(store.discard_unnamed_preparations(now).unwrap(), 2);
    let mut kept = vec![finished.id, current.id, application.id, held.id];
    kept.sort();
    let mut after = stored_builds(&store);
    after.sort();
    assert_eq!(after, kept);
    assert!(!after.contains(&superseded.id) && !after.contains(&orphan.id));
    assert_eq!(store.discard_unnamed_preparations(now).unwrap(), 0);
    assert!(!store.has_preparation_scope("tenant", "gone").unwrap());
    let leases: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM managed_build_leases", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(leases, 1, "only the live lease is left");
}

#[test]
fn a_busy_store_is_reported_as_busy_and_not_as_a_bad_request() {
    let root = tempfile::tempdir().unwrap();
    let database = root.path().join("db");
    let writer = Store::open(&database).unwrap();
    let store = Store::open(&database).unwrap();
    store.conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    let tx = Transaction::new_unchecked(&writer.conn, TransactionBehavior::Immediate).unwrap();
    let busy = store.enqueue_preparation(&request()).unwrap_err();
    assert!(matches!(busy.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::DatabaseBusy));
    tx.commit().unwrap();
    store.enqueue_preparation(&request()).unwrap();
}
