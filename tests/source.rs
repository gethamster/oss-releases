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
