//! Temporary real Git smart HTTP and SQLite; deployment remains mocked.
use super::*;
use releases::ReleaseRecord;
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::Stdio,
    sync::atomic::AtomicBool,
};
struct HttpGit {
    address: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    pushes: Arc<AtomicUsize>,
    unavailable: Arc<AtomicBool>,
}
impl HttpGit {
    fn start(
        f: &Fixture,
        lose_push_reply: bool,
        move_branch_on_push: bool,
        unavailable_after_push: bool,
    ) -> Self {
        git(
            &f.temp.path().join("remote.git"),
            &["config", "http.receivepack", "true"],
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let root = f.temp.path().to_path_buf();
        let main = f.main.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let pushes = Arc::new(AtomicUsize::new(0));
        let writes = pushes.clone();
        let unavailable = Arc::new(AtomicBool::new(false));
        let disconnected = unavailable.clone();
        let worker = std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                let (mut stream, _) = listener.accept().unwrap();
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                if disconnected.load(Ordering::SeqCst) {
                    drop(stream);
                    continue;
                }
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    if stream.read_exact(&mut byte).is_err() {
                        return;
                    }
                    header.push(byte[0]);
                }
                let text = String::from_utf8(header).unwrap();
                let mut first = text.lines().next().unwrap().split_whitespace();
                let method = first.next().unwrap();
                let url = first.next().unwrap();
                let (path, query) = url.split_once('?').unwrap_or((url, ""));
                let field = |name: &str| {
                    text.lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.eq_ignore_ascii_case(name))
                        .map(|(_, v)| v.trim().to_string())
                        .unwrap_or_default()
                };
                let len = field("content-length").parse::<usize>().unwrap_or(0);
                let mut body = vec![0; len];
                stream.read_exact(&mut body).unwrap();
                let push = method == "POST" && path.ends_with("/git-receive-pack");
                if push {
                    writes.fetch_add(1, Ordering::SeqCst);
                    if move_branch_on_push {
                        git(
                            &root.join("remote.git"),
                            &["update-ref", "refs/heads/horde/run-1", &main],
                        );
                    }
                }
                let mut child = Command::new("git")
                    .arg("http-backend")
                    .env("GIT_PROJECT_ROOT", &root)
                    .env("GIT_HTTP_EXPORT_ALL", "1")
                    .env("REQUEST_METHOD", method)
                    .env("PATH_INFO", path)
                    .env("QUERY_STRING", query)
                    .env("CONTENT_TYPE", field("content-type"))
                    .env("CONTENT_LENGTH", len.to_string())
                    .env("HTTP_GIT_PROTOCOL", field("git-protocol"))
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                child.stdin.take().unwrap().write_all(&body).unwrap();
                let output = child.wait_with_output().unwrap();
                assert!(output.status.success());
                // The write commits, but the owning engine gets no HTTP receipt.
                if push && lose_push_reply {
                    disconnected.store(unavailable_after_push, Ordering::SeqCst);
                    drop(stream);
                    continue;
                }
                let boundary = output
                    .stdout
                    .windows(4)
                    .position(|x| x == b"\r\n\r\n")
                    .unwrap();
                let headers = String::from_utf8(output.stdout[..boundary].to_vec()).unwrap();
                let data = &output.stdout[boundary + 4..];
                let status = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("Status: "))
                    .unwrap_or("200 OK");
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    data.len()
                )
                .unwrap();
                for line in headers.lines().filter(|line| !line.starts_with("Status:")) {
                    write!(stream, "{line}\r\n").unwrap();
                }
                write!(stream, "\r\n").unwrap();
                let _ = stream.write_all(data);
            }
        });
        Self {
            address,
            stop,
            worker: Some(worker),
            pushes,
            unavailable,
        }
    }
    fn url(&self) -> String {
        format!("http://{}/remote.git", self.address)
    }
}
impl Drop for HttpGit {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        self.worker.take().unwrap().join().unwrap();
    }
}
fn held(f: &Fixture) -> (ReleaseRequest, ReleaseRecord) {
    let (engine, mut req, calls) = setup(f, false);
    let mut cp: Checkpoint =
        serde_json::from_slice(&STANDARD.decode(&req.checkpoint_payload_b64).unwrap()).unwrap();
    cp.tree_sha = Some(git(&f.work(), &["rev-parse", "HEAD^{tree}"]));
    let payload = serde_json::to_vec(&cp).unwrap();
    req.checkpoint_payload_b64 = STANDARD.encode(&payload);
    req.checkpoint_signature_hex = checkpoint_signature(&payload, &[7; 32]);
    let original = engine.promote(req.clone()).unwrap();
    assert_eq!(original.state, ReleaseState::Held);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(f.main_head(), f.main);
    (req, original)
}
fn corrected(f: &Fixture, http: &HttpGit) -> (Engine, Arc<AtomicUsize>) {
    let mut config = config_for(f);
    config.projects[0].git_remote = http.url();
    config.projects[0].atomic_git_http = true;
    let calls = Arc::new(AtomicUsize::new(0));
    let engine = Engine::with_deployer(
        config,
        Store::open(f.temp.path().join("release.db")).unwrap(),
        vec![7; 32],
        vec![8; 32],
        Box::new(MockDeployer {
            calls: calls.clone(),
            fail_first: false,
            verify_failure: false,
        }),
    );
    (engine, calls)
}
#[test]
fn held_recovery_keeps_original_identity_audit_and_reconciles_lost_push() {
    let f = Fixture::new();
    let (req, original) = held(&f);
    let http = HttpGit::start(&f, true, false, false);
    let (engine, calls) = corrected(&f, &http);
    assert_eq!(
        engine.promote(req.clone()).unwrap().state,
        ReleaseState::Held
    );
    let recovered = engine.recover_held(req.clone()).unwrap();
    assert_eq!(recovered.state, ReleaseState::Succeeded);
    assert_eq!(recovered.merge_commit_sha, original.merge_commit_sha);
    assert_eq!(recovered.commit_sha, original.commit_sha);
    assert_eq!(recovered.artifact_digest, original.artifact_digest);
    assert_eq!(http.pushes.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        engine.recover_held(req).unwrap().state,
        ReleaseState::Succeeded
    );
    assert_eq!(http.pushes.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let events = Store::open(f.temp.path().join("release.db"))
        .unwrap()
        .list_events("tenant", "project", 0, 100)
        .unwrap()
        .events;
    assert!(
        events
            .iter()
            .any(|e| e.event_type == "release.state_changed"
                && e.payload.state == ReleaseState::Held
                && e.payload.reason == original.reason)
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event_type == "release.recovery_requested")
            .count(),
        1
    );
}
#[test]
fn held_recovery_rechecks_heads_and_atomic_noop_branch_assertion() {
    for move_main in [false, true] {
        let f = Fixture::new();
        let (req, _) = held(&f);
        let http = HttpGit::start(&f, false, !move_main, false);
        let (engine, calls) = corrected(&f, &http);
        if move_main {
            git(
                &f.temp.path().join("remote.git"),
                &["update-ref", "refs/heads/main", &f.run],
            );
        }
        let before = f.main_head();
        let mut changed = req.clone();
        changed.idempotency_key = "replacement-release".into();
        assert!(engine.recover_held(changed).is_err());
        let mut changed = req.clone();
        let mut cp: Checkpoint =
            serde_json::from_slice(&STANDARD.decode(&changed.checkpoint_payload_b64).unwrap())
                .unwrap();
        cp.passed_checks.push(vec!["different".into()]);
        let bytes = serde_json::to_vec(&cp).unwrap();
        changed.checkpoint_payload_b64 = STANDARD.encode(&bytes);
        changed.checkpoint_signature_hex = checkpoint_signature(&bytes, &[7; 32]);
        assert!(engine.recover_held(changed).is_err());
        assert_eq!(http.pushes.load(Ordering::SeqCst), 0);
        assert_eq!(engine.recover_held(req).unwrap().state, ReleaseState::Held);
        assert_eq!(f.main_head(), before);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(http.pushes.load(Ordering::SeqCst), usize::from(!move_main));
    }
}

#[test]
fn recovery_reconciles_saved_merge_after_unknown_receipt_before_another_effect() {
    let f = Fixture::new();
    let (req, original) = held(&f);
    let http = HttpGit::start(&f, true, false, true);
    let (engine, calls) = corrected(&f, &http);
    let uncertain = engine.recover_held(req.clone()).unwrap();
    assert_eq!(uncertain.state, ReleaseState::RetryableFailure);
    assert_eq!(uncertain.merge_commit_sha, original.merge_commit_sha);
    assert_eq!(f.main_head(), original.merge_commit_sha.unwrap());
    assert_eq!(http.pushes.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    http.unavailable.store(false, Ordering::SeqCst);
    let recovered = engine.recover_held(req).unwrap();
    assert_eq!(recovered.state, ReleaseState::Succeeded);
    assert_eq!(http.pushes.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
