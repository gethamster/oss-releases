//! Real bootstrap coverage: no empty-project exception or fabricated tenant grants.

use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn binary() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_releases"));
    command.env_clear();
    if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", profile);
    }
    command
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn real_server_stands_by_without_projects_or_credentials_and_does_not_create_a_database() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("empty.json");
    let database = directory.path().join("must-not-exist.db");
    std::fs::write(&config, r#"{"projects":[]}"#).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let bind = listener.local_addr().unwrap();
    drop(listener);
    let mut server = Server(
        binary()
            .arg("serve")
            .env("SYSTEM_SETUP_ONLY", "1")
            .env("RELEASES_BIND", bind.to_string())
            .env("RELEASES_CONFIG", &config)
            .env("RELEASES_DB", &database)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let base = format!("http://{bind}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "server exited before readiness"
        );
        if client.get(format!("{base}/healthz")).send().is_ok() {
            break;
        }
        assert!(Instant::now() < deadline, "server did not become ready");
        std::thread::sleep(Duration::from_millis(20));
    }
    for path in ["/", "/healthz", "/setup/status"] {
        let response = client.get(format!("{base}{path}")).send().unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = serde_json::from_str(&response.text().unwrap()).unwrap();
        assert_eq!(body["component"], "releases");
        assert_eq!(body["configured"], false);
        assert_eq!(body["execution_enabled"], false);
    }
    for path in ["/v1/releases", "/v1/previews", "/v1/sync/release/retry"] {
        assert_eq!(
            client
                .post(format!("{base}{path}"))
                .body("{}")
                .send()
                .unwrap()
                .status(),
            reqwest::StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert!(
        !database.exists(),
        "standby must not initialize persistent tenant state"
    );
    #[cfg(unix)]
    {
        assert!(
            Command::new("/bin/kill")
                .arg("-TERM")
                .arg(server.0.id().to_string())
                .status()
                .unwrap()
                .success()
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = server.0.try_wait().unwrap() {
                assert!(status.success(), "SIGTERM must exit cleanly: {status}");
                break;
            }
            assert!(Instant::now() < deadline, "SIGTERM did not stop the server");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn setup_mode_denies_one_shot_execution_before_reading_request_files() {
    for args in [
        vec!["promote", "/does-not-exist.json"],
        vec![
            "native-exec",
            "--request",
            "/does-not-exist.json",
            "--gate-fd",
            "0",
        ],
    ] {
        let output = binary()
            .args(args)
            .env("SYSTEM_SETUP_ONLY", "1")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("work is unavailable until tenant setup")
        );
    }
}

#[test]
fn ordinary_mode_still_rejects_empty_project_configuration() {
    let config = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(config.path(), r#"{"projects":[]}"#).unwrap();
    for flag in [None, Some("0")] {
        let mut command = binary();
        command.arg("serve").env("RELEASES_CONFIG", config.path());
        if let Some(flag) = flag {
            command.env("SYSTEM_SETUP_ONLY", flag);
        }
        let output = command.output().unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("at least one project is required")
        );
    }
}

#[test]
fn public_binds_and_ambiguous_setup_flags_are_rejected() {
    for (flag, bind) in [("1", "0.0.0.0:0"), ("1", "[::]:0"), ("true", "127.0.0.1:0")] {
        let output = binary()
            .arg("serve")
            .env("SYSTEM_SETUP_ONLY", flag)
            .env("RELEASES_BIND", bind)
            .output()
            .unwrap();
        assert!(!output.status.success());
    }
}

#[cfg(unix)]
#[test]
fn non_unicode_setup_configuration_fails_closed() {
    use std::os::unix::ffi::OsStringExt;
    for name in ["SYSTEM_SETUP_ONLY", "RELEASES_BIND"] {
        let output = binary()
            .arg("serve")
            .env("SYSTEM_SETUP_ONLY", "1")
            .env(name, std::ffi::OsString::from_vec(vec![0xff]))
            .output()
            .unwrap();
        assert!(!output.status.success());
    }
}

#[test]
fn dedicated_preparation_server_starts_without_application_enrollment() {
    let directory = tempfile::tempdir().unwrap();
    let scopes = directory.path().join("scopes.json");
    std::fs::write(&scopes, "[]").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let bind = listener.local_addr().unwrap();
    drop(listener);
    let token = "p".repeat(40);
    let mut server = Server(
        binary()
            .arg("managed-serve")
            .arg("--bind")
            .arg(bind.to_string())
            .arg("--database")
            .arg(directory.path().join("preparation.db"))
            .arg("--scopes")
            .arg(scopes)
            .arg("--artifact-spool")
            .arg(directory.path().join("artifacts"))
            .env("RELEASES_API_TOKEN", &token)
            .env("RELEASES_PREPARATION_TOKEN", &token)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let base = format!("http://{bind}/v1/managed");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "preparation service exited"
        );
        if let Ok(response) = client
            .get(format!("{base}/projects"))
            .bearer_auth(&token)
            .send()
        {
            assert!(response.status().is_success());
            assert_eq!(response.text().unwrap(), "[]");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "preparation service did not become ready"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let scope = format!("{}/{}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    assert_eq!(
        client
            .get(format!("{base}/{scope}/configuration"))
            .bearer_auth(&token)
            .send()
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        client
            .get(format!("{base}/{scope}/preparations"))
            .bearer_auth(&token)
            .send()
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .get(format!("{base}/projects"))
            .send()
            .unwrap()
            .status(),
        401
    );
}
