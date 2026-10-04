#[path = "support/http_git.rs"]
mod http_git;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use releases::{
    Config, Engine,
    config::{CloudRunConfig, NativeProcessConfig, ProjectConfig},
    model::{
        Acceptance, Checkpoint, NativeArtifact, NativePlatform, NativeSource, PreviewRequest,
        PreviewState, ReleaseRequest, ReleaseState,
    },
    store::Store,
};
use sha2::{Digest, Sha256};
use std::{fs, net::TcpListener, path::Path, process::Command};
fn git(root: &Path, args: &[&str]) -> String {
    let r = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(r.status.success(), "git command failed");
    String::from_utf8(r.stdout).unwrap().trim().into()
}
fn sign<T: serde::Serialize>(value: &T, domain: &[u8]) -> (String, String) {
    let b = serde_json::to_vec(value).unwrap();
    let mut m = Hmac::<Sha256>::new_from_slice(&[7; 32]).unwrap();
    m.update(domain);
    m.update(&b);
    (STANDARD.encode(b), hex::encode(m.finalize().into_bytes()))
}
fn port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}
#[test]
fn real_native_preview_promotes_verified_archive_and_recovers_owned_process() {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    fs::create_dir(&work).unwrap();
    let remote = tmp.path().join("remote.git");
    git(tmp.path(), &["init", "--bare", remote.to_str().unwrap()]);
    git(&work, &["init", "-b", "main"]);
    git(&work, &["config", "user.email", "native@example.invalid"]);
    git(&work, &["config", "user.name", "Native test"]);
    fs::write(work.join("source.txt"), "base").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "base"]);
    let main = git(&work, &["rev-parse", "HEAD"]);
    git(
        &work,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&work, &["push", "origin", "main"]);
    git(&work, &["checkout", "-b", "run-native"]);
    let source = r#"use std::{net::TcpListener,io::{Read,Write}};fn main(){let state=std::env::var("SYSTEM_RELEASE_STATE_DIR").unwrap();let sqlite=std::env::var("SQLITE_PATH").unwrap();assert_eq!(sqlite,format!("{state}/notes.sqlite"));std::fs::write(sqlite,"slot-owned state").unwrap();let listener=TcpListener::bind(std::env::var("LISTEN_ADDR").unwrap()).unwrap();for stream in listener.incoming(){let mut stream=stream.unwrap();let mut data=[0;4096];let _=stream.read(&mut data);let body=std::env::var("SYSTEM_RELEASE_SOURCE_COMMIT").unwrap();write!(stream,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();}}"#;
    fs::write(work.join("server.rs"), source).unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-m", "native server"]);
    let commit = git(&work, &["rev-parse", "HEAD"]);
    let tree = git(&work, &["rev-parse", "HEAD^{tree}"]);
    git(&work, &["push", "origin", "run-native"]);
    let binary = tmp.path().join("app");
    assert!(
        Command::new("rustc")
            .arg(work.join("server.rs"))
            .arg("-o")
            .arg(&binary)
            .status()
            .unwrap()
            .success()
    );
    // Simulate controller death in the exact pre-receipt window: the inherited
    // pipe closes and the one-shot helper exits without starting the application.
    {
        use std::os::unix::{
            fs::PermissionsExt,
            io::{AsRawFd, FromRawFd},
            process::CommandExt,
        };
        let gate_port = port();
        let request = tmp.path().join("pending-launch.json");
        let identity = format!(
            "sha256:{}",
            hex::encode(Sha256::digest(fs::read(&binary).unwrap()))
        );
        fs::write(&request,serde_json::to_vec(&serde_json::json!({"executable":binary,"executable_hash":identity,"arguments":[],"environment":{"LISTEN_ADDR":format!("127.0.0.1:{gate_port}")}})).unwrap()).unwrap();
        fs::set_permissions(&request, fs::Permissions::from_mode(0o600)).unwrap();
        let mut fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read = unsafe { fs::File::from_raw_fd(fds[0]) };
        let write = unsafe { fs::File::from_raw_fd(fds[1]) };
        for fd in fds {
            assert!(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } >= 0);
        }
        let fd = read.as_raw_fd();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_releases"));
        cmd.arg("native-exec")
            .arg("--request")
            .arg(&request)
            .arg("--gate-fd")
            .arg(fd.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        drop(read);
        drop(write);
        let failed = child.wait_with_output().unwrap();
        assert!(!failed.status.success());
        assert!(
            String::from_utf8_lossy(&failed.stderr)
                .contains("controller exited before committed startup")
        );
        assert!(TcpListener::bind(format!("127.0.0.1:{gate_port}")).is_ok());
    }
    let mut tar = tar::Builder::new(Vec::new());
    tar.append_path_with_name(&binary, "app").unwrap();
    let bytes = tar.into_inner().unwrap();
    let hash = hex::encode(Sha256::digest(&bytes));
    let store_root = tmp.path().join("archives");
    fs::create_dir(&store_root).unwrap();
    fs::write(store_root.join(format!("{hash}.tar")), &bytes).unwrap();
    unsafe {
        std::env::set_var("NATIVE_TEST_SQLITE_PATH", "{state_dir}/notes.sqlite");
    }
    let target = NativeProcessConfig {
        launcher: Some(std::path::PathBuf::from(env!("CARGO_BIN_EXE_releases"))),
        store_root,
        runtime_root: tmp.path().join("runtime"),
        port: port(),
        preview_port: port(),
        health_path: "/healthz".into(),
        runtime_env: std::collections::BTreeMap::from([(
            "SQLITE_PATH".into(),
            "NATIVE_TEST_SQLITE_PATH".into(),
        )]),
    };
    target.validate().unwrap();
    struct Cleanup(NativeProcessConfig);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = releases::native::stop(&self.0, true);
            let _ = releases::native::stop(&self.0, false);
        }
    }
    let _cleanup = Cleanup(target.clone());
    let artifact = NativeArtifact {
        kind: "native-archive".into(),
        digest: format!("sha256:{hash}"),
        bytes: bytes.len() as u64,
        platform: NativePlatform {
            os: if cfg!(target_os = "macos") {
                "darwin"
            } else {
                "linux"
            }
            .into(),
            architecture: if cfg!(target_arch = "aarch64") {
                "arm64"
            } else {
                "x86_64"
            }
            .into(),
        },
        entrypoint: vec!["app".into()],
        build_id: "native-build-1".into(),
        source: NativeSource {
            commit: commit.clone(),
            tree: tree.clone(),
            recipe_digest: "a".repeat(64),
        },
    };
    let http = http_git::GitHttp::new(&remote);
    let project = ProjectConfig {
        tenant_id: "tenant-native".into(),
        project_id: "project-native".into(),
        git_remote: http.url.clone(),
        github: None,
        atomic_git_http: true,
        git_bearer_token_env: None,
        main_branch: "main".into(),
        required_checks: vec![vec!["rustc".into(), "server.rs".into()]],
        allowed_image_prefix: String::new(),
        cloud_run: CloudRunConfig::default(),
        docker_compose: None,
        native_process: Some(target.clone()),
    };
    let checkpoint = Checkpoint {
        tenant_id: project.tenant_id.clone(),
        project_id: project.project_id.clone(),
        thread_id: Some("thread-native".into()),
        brief_id: Some("brief-native".into()),
        run_id: "run-native".into(),
        branch_ref: "refs/heads/run-native".into(),
        commit_sha: commit.clone(),
        validation_id: "validation-native".into(),
        passed_checks: project.required_checks.clone(),
        tree_sha: Some(tree),
        expected_main_head: Some(main.clone()),
        artifact_digest: Some(artifact.digest.clone()),
        build_id: Some(artifact.build_id.clone()),
        artifact_protocol_version: Some(1),
        artifact: Some(artifact.clone()),
    };
    let (payload, signature) = sign(&checkpoint, b"horde-native-checkpoint-v1\0");
    assert!(releases::attest::verify(&payload, &signature, &[7; 32]).is_ok());
    let (_, legacy) = sign(&checkpoint, b"horde-run-checkpoint-v1\0");
    assert!(releases::attest::verify(&payload, &legacy, &[7; 32]).is_err());
    let db = tmp.path().join("releases.sqlite");
    let engine = Engine::new(
        Config {
            projects: vec![project.clone()],
        },
        Store::open(&db).unwrap(),
        vec![7; 32],
        vec![7; 32],
    );
    let preview = engine
        .preview(PreviewRequest {
            checkpoint_payload_b64: payload.clone(),
            checkpoint_signature_hex: signature.clone(),
        })
        .unwrap();
    assert_eq!(preview.state, PreviewState::Ready);
    releases::native::stop(&target, true).unwrap();
    let recovered = engine
        .preview(PreviewRequest {
            checkpoint_payload_b64: payload.clone(),
            checkpoint_signature_hex: signature.clone(),
        })
        .unwrap();
    assert_eq!(recovered.state, PreviewState::Ready);
    assert_eq!(recovered.preview_id, preview.preview_id);
    assert_eq!(
        reqwest::blocking::get(format!("http://127.0.0.1:{}/healthz", target.preview_port))
            .unwrap()
            .text()
            .unwrap(),
        commit
    );
    let proof = Acceptance {
        tenant_id: project.tenant_id.clone(),
        project_id: project.project_id.clone(),
        thread_id: "thread-native".into(),
        brief_id: "brief-native".into(),
        run_id: checkpoint.run_id.clone(),
        branch_ref: checkpoint.branch_ref.clone(),
        commit_sha: commit.clone(),
        validation_id: checkpoint.validation_id.clone(),
        preview_id: preview.preview_id.clone(),
        artifact_digest: artifact.digest.clone(),
        decision: "accept".into(),
        actor_id: "human-native".into(),
        accepted_at: chrono::Utc::now().to_rfc3339(),
    };
    let (acceptance_payload_b64, acceptance_signature_hex) =
        sign(&proof, b"adam-run-acceptance-v1\0");
    let req = ReleaseRequest {
        idempotency_key: "native-release-1".into(),
        expected_main_head: main,
        checkpoint_payload_b64: payload,
        checkpoint_signature_hex: signature,
        preview_id: preview.preview_id,
        artifact_digest: artifact.digest,
        acceptance_payload_b64,
        acceptance_signature_hex,
    };
    let result = engine.promote(req.clone()).unwrap();
    assert_eq!(result.state, ReleaseState::Succeeded, "{:?}", result.reason);
    drop(engine);
    let restarted = Engine::new(
        Config {
            projects: vec![project],
        },
        Store::open(&db).unwrap(),
        vec![7; 32],
        vec![7; 32],
    );
    assert_eq!(
        restarted.promote(req.clone()).unwrap().state,
        ReleaseState::Succeeded
    );
    for port in [target.preview_port, target.port] {
        let actual = reqwest::blocking::get(format!("http://127.0.0.1:{port}/healthz"))
            .unwrap()
            .text()
            .unwrap();
        assert_eq!(actual, commit);
    }
    let preview_state = target.runtime_root.join("preview/process.json");
    let original = fs::read(&preview_state).unwrap();
    releases::native::deploy(&target, &checkpoint, true).unwrap();
    assert_eq!(
        fs::read(&preview_state).unwrap(),
        original,
        "restart must reuse the exact owned ready process"
    );
    for slot in ["preview", "accepted"] {
        assert_eq!(
            fs::read_to_string(target.runtime_root.join(slot).join("state/notes.sqlite")).unwrap(),
            "slot-owned state"
        );
    }
    unsafe {
        std::env::set_var("NATIVE_TEST_SQLITE_PATH", tmp.path().join("escaped.sqlite"));
    }
    let escaped = releases::native::deploy(&target, &checkpoint, true);
    unsafe {
        std::env::set_var("NATIVE_TEST_SQLITE_PATH", "{state_dir}/notes.sqlite");
    }
    assert!(
        escaped.is_err(),
        "SQLITE_PATH must stay in its selected private slot"
    );
    assert!(!tmp.path().join("escaped.sqlite").exists());
    assert_eq!(
        fs::read(&preview_state).unwrap(),
        original,
        "invalid SQLite configuration must not replace the owned process"
    );
    let mut fake: serde_json::Value = serde_json::from_slice(&original).unwrap();
    fake["pid"] = serde_json::json!(std::process::id());
    fs::write(&preview_state, serde_json::to_vec(&fake).unwrap()).unwrap();
    let denied = releases::native::stop(&target, true).is_err();
    fs::write(&preview_state, &original).unwrap();
    assert!(denied, "an unrelated/recycled PID must never be stopped");
    let mut stale = req;
    stale.idempotency_key = "native-stale-release".into();
    stale.expected_main_head = "e".repeat(40);
    assert!(restarted.promote(stale).is_err());
    assert!(target.runtime_root.join("preview/state").is_dir());
    assert!(target.runtime_root.join("accepted/state").is_dir());
    releases::native::stop(&target, true).unwrap();
    releases::native::stop(&target, false).unwrap();
    // Replaced bytes never execute, even when the archive path and signed ID are unchanged.
    fs::write(target.store_root.join(format!("{hash}.tar")), b"tampered").unwrap();
    assert!(releases::native::verify(&target, &checkpoint).is_err());
}
