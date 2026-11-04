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
