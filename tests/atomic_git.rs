use releases::{
    atomic_git::{AtomicPush, push},
    git::GitRepo,
};
use std::{
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    process::{Command, Stdio},
};
fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn exercise(move_branch: bool) {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    let remote = temp.path().join("remote.git");
    std::fs::create_dir(&work).unwrap();
    git(temp.path(), &["init", "--bare", remote.to_str().unwrap()]);
    git(&work, &["init", "-b", "main"]);
    git(&work, &["config", "user.name", "Test"]);
    git(&work, &["config", "user.email", "test@localhost"]);
    std::fs::write(work.join("file"), "base").unwrap();
    git(&work, &["add", "file"]);
    git(&work, &["commit", "-m", "base"]);
    git(
        &work,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&work, &["push", "origin", "main"]);
    let main = git(&work, &["rev-parse", "HEAD"]);
    git(&work, &["checkout", "-b", "run"]);
    std::fs::write(work.join("file"), "change").unwrap();
    git(&work, &["commit", "-am", "change"]);
    git(&work, &["push", "origin", "run"]);
    let run = git(&work, &["rev-parse", "HEAD"]);
    let repo = GitRepo::open(remote.to_str().unwrap(), "main", "refs/heads/run").unwrap();
    let merge = repo.merge_checkpoint(&main, &run, "release-test").unwrap();
    // The created merge lives in the source clone used by GitRepo. Recreate the
    // deterministic commit in work so this protocol fixture can package it.
    let tree = git(&work, &["rev-parse", "HEAD^{tree}"]);
    let date = git(&work, &["show", "-s", "--format=%cI", &run]);
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Release",
            "-c",
            "user.email=release@localhost",
            "commit-tree",
            &tree,
            "-p",
            &main,
            "-p",
            &run,
            "-m",
            "Release checkpoint release-test",
        ])
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .current_dir(&work)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), merge);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server_remote = remote.clone();
    let server_main = main.clone();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                header.push(byte[0]);
            }
            let text = String::from_utf8(header).unwrap();
            let is_get = text.starts_with("GET ");
            let length = text
                .lines()
                .find_map(|line| {
                    line.to_lowercase()
                        .strip_prefix("content-length:")
                        .map(|s| s.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            let mut body = vec![0; length];
            stream.read_exact(&mut body).unwrap();
            if !is_get && move_branch {
                git(
                    &server_remote,
                    &["update-ref", "refs/heads/run", &server_main],
                );
            }
            let mut command = Command::new("git");
            command.arg("receive-pack").arg("--stateless-rpc");
            if is_get {
                command.arg("--advertise-refs");
            }
            command
                .arg(&server_remote)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut child = command.spawn().unwrap();
            child.stdin.take().unwrap().write_all(&body).unwrap();
            let output = child.wait_with_output().unwrap();
            let mut response = Vec::new();
            if is_get {
                let data = b"# service=git-receive-pack\n";
                response.extend_from_slice(format!("{:04x}", data.len() + 4).as_bytes());
                response.extend_from_slice(data);
                response.extend_from_slice(b"0000");
            }
            response.extend_from_slice(&output.stdout);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len()
            )
            .unwrap();
            stream.write_all(&response).unwrap();
        }
    });
    let result = push(AtomicPush {
        dir: &work,
        remote: &format!("http://{address}/repo.git"),
        main: "main",
        branch: "refs/heads/run",
        merge: &merge,
        expected_main: &main,
        checkpoint: &run,
        token_env: None,
    });
    server.join().unwrap();
    let actual = git(&remote, &["rev-parse", "refs/heads/main"]);
    if move_branch {
        assert!(result.is_err());
        assert_eq!(actual, main);
    } else {
        result.unwrap();
        assert_eq!(actual, merge);
        assert_eq!(git(&remote, &["rev-parse", "refs/heads/run"]), run);
    }
}
#[test]
fn atomic_http_advances_main_with_unchanged_run_assertion() {
    exercise(false)
}
#[test]
fn atomic_http_rejects_changed_run_without_advancing_main() {
    exercise(true)
}
