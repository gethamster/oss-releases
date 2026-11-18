//! A recipe declares the repositories it builds against; Releases takes each
//! commit from the build's own source and checks it in the enrolled project.
use releases::{managed::Project, store::Store};
use std::{path::Path, process::Command};

const ADAM: &str = "https://code.example.test/team/adam.git";

fn git(path: &Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
        ])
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

fn commit(path: &Path, file: &str, content: &str) -> String {
    std::fs::write(path.join(file), content).unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "--quiet", "-m", content]);
    git(path, &["rev-parse", "HEAD"])
}

fn lock(commit: &str) -> String {
    format!(
        "[[package]]\nname = \"adam\"\nsource = \"git+{ADAM}?rev={commit}#{commit}\"\n\n[[package]]\nname = \"adam-build\"\nsource = \"git+{ADAM}?rev={commit}#{commit}\"\n"
    )
}

fn project(id: &str, remote: &Path, extra: serde_json::Value) -> Project {
    let mut value = serde_json::json!({
        "source": {"provider": "our_git", "tenant_id": "tenant", "project_id": id,
                   "repository_id": format!("{id}-repository"), "remote": remote, "branch": "main",
                   "credential_env": null},
        "mode": "build_only", "revision": 1, "recipe": "recipe.json", "platform": "linux/amd64",
        "required_checks": ["test"]
    });
    for (key, field) in extra.as_object().unwrap() {
        if key == "aliases" {
            value["source"]["aliases"] = field.clone();
        } else {
            value[key] = field.clone();
        }
    }
    serde_json::from_value(value).unwrap()
}

struct Fixture {
    _root: tempfile::TempDir,
    adam: std::path::PathBuf,
    system: std::path::PathBuf,
    store: Store,
    first: String,
    second: String,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let adam = root.path().join("adam");
    let system = root.path().join("system");
    for repository in [&adam, &system] {
        std::fs::create_dir(repository).unwrap();
        git(repository, &["init", "--quiet", "-b", "main"]);
    }
    std::fs::write(
        adam.join("recipe.json"),
        r#"{"schema_version":1,"module":".","build":"build","checks":{"test":"test"}}"#,
    )
    .unwrap();
    let first = commit(&adam, "sdk.txt", "one");
    let second = commit(&adam, "sdk.txt", "two");
    std::fs::write(
        system.join("recipe.json"),
        serde_json::json!({"schema_version": 1, "module": ".", "build": "build", "checks": {"test": "test"},
            "inputs_argument": "source-inputs",
            "source_inputs": {"sdk": {"repository": ADAM, "lock": "agent/Cargo.lock"}}})
        .to_string(),
    )
    .unwrap();
    std::fs::create_dir(system.join("agent")).unwrap();
    commit(&system, "agent/Cargo.lock", &lock(&first));
    let store = Store::open(root.path().join("releases.db")).unwrap();
    store
        .configure_project(&project(
            "adam",
            &adam,
            serde_json::json!({"aliases": [ADAM]}),
        ))
        .unwrap();
    Fixture {
        _root: root,
        adam,
        system,
        store,
        first,
        second,
    }
}

#[test]
fn a_lock_bump_alone_builds_against_the_new_commit() {
    let fixture = fixture();
    let system = project("system", &fixture.system, serde_json::json!({}));
    let build = system.reconcile(&fixture.store).unwrap().unwrap();
    let sdk = &build.configuration.source_inputs["sdk"];
    assert_eq!(sdk.commit_sha, fixture.first);
    assert_eq!(
        sdk.tree_sha,
        git(
            &fixture.adam,
            &["rev-parse", &format!("{}^{{tree}}", fixture.first)]
        )
    );
    assert_eq!(
        (sdk.project_id.as_str(), sdk.branch_ref.as_str()),
        ("adam", "refs/heads/main")
    );
    assert!(build.configuration.declared_source_inputs.contains("sdk"));
    assert!(fixture.store.accepts_managed_build(&build).unwrap());
    // The same source reconciles to the same build.
    assert_eq!(
        system.reconcile(&fixture.store).unwrap().unwrap().id,
        build.id
    );

    // Only the lock changes. The project setting is not written again.
    commit(&fixture.system, "agent/Cargo.lock", &lock(&fixture.second));
    let bumped = system.reconcile(&fixture.store).unwrap().unwrap();
    assert_ne!(bumped.id, build.id);
    assert_eq!(
        bumped.configuration.source_inputs["sdk"].commit_sha,
        fixture.second
    );
    assert_eq!(bumped.configuration.revision, 1);
    assert!(fixture.store.accepts_managed_build(&bumped).unwrap());
    assert!(
        fixture
            .store
            .reconciliation_hold("tenant", "system")
            .unwrap()
            .is_none()
    );

    // A project that supplies an input and is then disabled no longer admits the build.
    fixture
        .store
        .configure_project(&project(
            "adam",
            &fixture.adam,
            serde_json::json!({"aliases": [ADAM], "mode": "disabled", "revision": 2}),
        ))
        .unwrap();
    assert!(!fixture.store.accepts_managed_build(&bumped).unwrap());
    let error = system.reconcile(&fixture.store).unwrap_err().to_string();
    assert!(error.contains("no enabled project"), "{error}");
}

#[test]
fn a_commit_that_is_missing_or_not_on_the_branch_is_refused_by_name() {
    let fixture = fixture();
    let system = project("system", &fixture.system, serde_json::json!({}));
    let built = system.reconcile(&fixture.store).unwrap().unwrap();

    // A commit that exists only on a side branch of the dependency.
    git(&fixture.adam, &["checkout", "--quiet", "-b", "work"]);
    let unmerged = commit(&fixture.adam, "sdk.txt", "unmerged");
    git(&fixture.adam, &["checkout", "--quiet", "main"]);
    let at = commit(&fixture.system, "agent/Cargo.lock", &lock(&unmerged));
    let error = system.reconcile(&fixture.store).unwrap_err();
    let refused = error.downcast_ref::<releases::managed::Refused>().unwrap();
    for part in [
        "`sdk`",
        unmerged.as_str(),
        ADAM,
        "refs/heads/main",
        "`adam`",
    ] {
        assert!(refused.0.contains(part), "{} lacks {part}", refused.0);
    }
    let hold = fixture
        .store
        .reconciliation_hold("tenant", "system")
        .unwrap()
        .unwrap();
    assert_eq!(
        (hold.source_commit.as_str(), hold.reason.as_str()),
        (at.as_str(), refused.0.as_str())
    );
    // The refusal queues nothing, and the earlier build stays the newest.
    assert_eq!(
        fixture.store.recent_builds("tenant", "system", 10).unwrap()[0].id,
        built.id
    );
    // The same refusal keeps its first time.
    assert!(system.reconcile(&fixture.store).is_err());
    assert_eq!(
        fixture
            .store
            .reconciliation_hold("tenant", "system")
            .unwrap()
            .unwrap()
            .since,
        hold.since
    );

    // The commit reaches the branch: the next pass builds it with no other change.
    git(&fixture.adam, &["merge", "--quiet", "--ff-only", "work"]);
    let build = system.reconcile(&fixture.store).unwrap().unwrap();
    assert_eq!(
        build.configuration.source_inputs["sdk"].commit_sha,
        unmerged
    );
    assert!(
        fixture
            .store
            .reconciliation_hold("tenant", "system")
            .unwrap()
            .is_none()
    );

    // A commit the repository does not have, and a lock with two commits.
    let absent = "0123456789abcdef0123456789abcdef01234567";
    commit(&fixture.system, "agent/Cargo.lock", &lock(absent));
    let error = system.reconcile(&fixture.store).unwrap_err().to_string();
    assert!(
        error.contains(absent) && error.contains("is not on refs/heads/main"),
        "{error}"
    );
    commit(
        &fixture.system,
        "agent/Cargo.lock",
        &(lock(&fixture.first) + &lock(&fixture.second)),
    );
    let error = system.reconcile(&fixture.store).unwrap_err().to_string();
    assert!(error.contains("more than one commit"), "{error}");
}

#[test]
fn a_declaration_replaces_a_stale_setting_and_a_pin_file_names_a_commit() {
    let fixture = fixture();
    // The setting written by hand before the recipe declared the input names the first commit.
    let stale = serde_json::json!({"schema_version": 1, "tenant_id": "tenant", "project_id": "adam",
        "repository_id": "adam-repository", "branch_ref": "refs/heads/main", "commit_sha": fixture.first,
        "tree_sha": git(&fixture.adam, &["rev-parse", &format!("{}^{{tree}}", fixture.first)])});
    let system = project(
        "system",
        &fixture.system,
        serde_json::json!({"source_inputs": {"sdk": stale}}),
    );
    commit(&fixture.system, "agent/Cargo.lock", &lock(&fixture.second));
    let build = system.reconcile(&fixture.store).unwrap().unwrap();
    assert_eq!(
        build.configuration.source_inputs["sdk"].commit_sha,
        fixture.second
    );
    assert!(fixture.store.accepts_managed_build(&build).unwrap());

    // A JSON pin file, as System writes its controller and worker revisions.
    std::fs::write(
        fixture.system.join("recipe.json"),
        serde_json::json!({"schema_version": 1, "module": ".", "build": "build", "checks": {"test": "test"},
            "inputs_argument": "source-inputs",
            "source_inputs": {"sdk": {"repository": ADAM, "file": "pins.json", "pointer": "/sdk/commit"}}})
        .to_string(),
    )
    .unwrap();
    commit(
        &fixture.system,
        "pins.json",
        &serde_json::json!({"sdk": {"commit": fixture.first}}).to_string(),
    );
    let pinned = system.reconcile(&fixture.store).unwrap().unwrap();
    assert_eq!(
        pinned.configuration.source_inputs["sdk"].commit_sha,
        fixture.first
    );
    commit(&fixture.system, "pins.json", r#"{"sdk":{"commit":"main"}}"#);
    let error = system.reconcile(&fixture.store).unwrap_err().to_string();
    assert!(error.contains("no full commit at `/sdk/commit`"), "{error}");

    // A declaration that names no place for the commit is refused before a build is queued.
    commit(
        &fixture.system,
        "recipe.json",
        r#"{"schema_version":1,"module":".","build":"build","checks":{"test":"test"},
            "inputs_argument":"source-inputs","source_inputs":{"sdk":{"repository":"https://code.example.test/team/adam.git"}}}"#,
    );
    let error = system.reconcile(&fixture.store).unwrap_err();
    assert!(error.is::<releases::managed::Refused>(), "{error}");
    assert!(
        fixture
            .store
            .reconciliation_hold("tenant", "system")
            .unwrap()
            .unwrap()
            .reason
            .contains("`recipe.json`")
    );
}
