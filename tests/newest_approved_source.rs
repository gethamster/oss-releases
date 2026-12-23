//! `follow_approved_source`: a registered Mac's project builds the newest approved commit.
use axum::{Json, Router, http::StatusCode, routing::post};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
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
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Changes a file the recipe selects, so each commit would be its own build.
fn commit(path: &Path, content: &str) -> String {
    std::fs::write(path.join("input"), content).unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "--quiet", "-m", content]);
    git(path, &["rev-parse", "HEAD"])
}

#[tokio::test]
async fn an_unapproved_tip_yields_to_the_newest_approved_commit() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "--quiet", "-b", "main"]);
    std::fs::write(
        source.join("release.json"),
        r#"{"schema_version":1,"module":".","build":"build","checks":{},"source_paths":["input"]}"#,
    )
    .unwrap();
    std::fs::write(
        source.join("whole.json"),
        r#"{"schema_version":1,"module":".","build":"build","checks":{}}"#,
    )
    .unwrap();
    let first = commit(&source, "first");
    let second = commit(&source, "second");
    // A commit a merge brought in is never taken, even if it were approved.
    git(&source, &["checkout", "--quiet", "-b", "work"]);
    let inside = commit(&source, "inside a merge");
    git(&source, &["checkout", "--quiet", "main"]);
    git(
        &source,
        &["merge", "--quiet", "--no-ff", "-m", "merge", "work"],
    );
    let tip = git(&source, &["rev-parse", "HEAD"]);

    // The commits Studio approves; None stands for an answer that fails.
    let approved: Arc<Mutex<Option<Vec<String>>>> = Arc::new(Mutex::new(Some(Vec::new())));
    let answers = approved.clone();
    // The one commit whose question fails.
    let failing: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let fails = failing.clone();
    // Holds the answer about one commit until the test lets it go.
    type Slow = Option<(String, Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>;
    let slow: Arc<Mutex<Slow>> = Arc::new(Mutex::new(None));
    let held_answer = slow.clone();
    let broker = Router::new().route(
        "/t/{project}/source-approval",
        post(move |Json(body): Json<Value>| async move {
            assert_eq!(body["registered_runner"], true);
            let commit = body["commit_sha"].as_str().unwrap().to_owned();
            let wait = held_answer
                .lock()
                .unwrap()
                .take_if(|(name, ..)| *name == commit);
            if let Some((_, reached, gate)) = wait {
                reached.notify_one();
                gate.notified().await;
            }
            if fails.lock().unwrap().as_ref() == Some(&commit) {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({})));
            }
            match answers.lock().unwrap().as_ref() {
                Some(list) => (
                    StatusCode::OK,
                    Json(json!({"approved": list.contains(&commit)})),
                ),
                None => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({}))),
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let broker_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, broker).await.unwrap() });

    let scopes: Vec<_> = ["follows", "plain", "whole"]
        .map(|project| json!({"tenant_id":"t","project_id":project}))
        .into();
    std::fs::write(
        root.path().join("scopes"),
        serde_json::to_vec(&scopes).unwrap(),
    )
    .unwrap();
    let address = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let auth = uuid::Uuid::new_v4().to_string();
    let log = root.path().join("log");
    let server = Server(
        Command::new(env!("CARGO_BIN_EXE_releases"))
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap())
            .env("RELEASES_API_TOKEN", &auth)
            .env("RELEASES_SOURCE_BROKER_URL", broker_url)
            .current_dir(root.path())
            .args(["managed-serve", "--database", "db", "--scopes", "scopes"])
            .args(["--bind", &address.to_string()])
            .stderr(Stdio::from(std::fs::File::create(&log).unwrap()))
            .spawn()
            .unwrap(),
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let url =
        |project: &str, action: &str| format!("http://{address}/v1/managed/t/{project}/{action}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while client
        .get(url("follows", "configuration"))
        .bearer_auth(&auth)
        .send()
        .await
        .is_err()
    {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for (project, follow) in [("follows", true), ("plain", false), ("whole", true)] {
        // "whole" has a recipe without source_paths.
        let recipe = if project == "whole" {
            "whole.json"
        } else {
            "release.json"
        };
        let mut settings = json!({"mode":"build_only","revision":1,"recipe":recipe,
            "platform":"darwin/arm64","required_checks":[],
            "source":{"provider":"our_git","tenant_id":"t","project_id":project,"repository_id":"repo",
                "remote":source.to_str().unwrap(),"branch":"main"}});
        if follow {
            settings["follow_approved_source"] = json!(true);
            for (field, value) in [("platform", "linux/amd64"), ("mode", "publish")] {
                let mut wrong = settings.clone();
                wrong[field] = json!(value);
                let refused = client
                    .put(url(project, "configuration"))
                    .bearer_auth(&auth)
                    .json(&wrong)
                    .send()
                    .await
                    .unwrap();
                assert!(!refused.status().is_success(), "{field}");
            }
        }
        let configured = client
            .put(url(project, "configuration"))
            .bearer_auth(&auth)
            .json(&settings)
            .send()
            .await
            .unwrap();
        assert!(configured.status().is_success(), "{}", configured.status());
    }
    let reconcile = |project: &'static str| {
        let request = client
            .post(url(project, "reconcile"))
            .bearer_auth(&auth)
            .send();
        async move {
            let response = request.await.unwrap();
            let status = response.status();
            (status, response.json::<Value>().await.unwrap_or_default())
        }
    };
    let hold = || {
        let request = client.get(url("follows", "hold")).bearer_auth(&auth).send();
        async move { request.await.unwrap().json::<Value>().await.unwrap() }
    };

    // Nothing is approved: no build, and the reason is kept for people.
    let (status, build) = reconcile("follows").await;
    assert_eq!((status, build), (StatusCode::OK, Value::Null));
    let held = hold().await;
    assert_eq!(held["source_commit"], tip);
    assert!(held["reason"].as_str().unwrap().contains("newest 20"));

    // No answer is not "not approved": it ends the pass, whatever came before it.
    *approved.lock().unwrap() = None;
    assert_eq!(reconcile("follows").await.0, StatusCode::BAD_GATEWAY);

    // Also when the tip gets a clear no and only an older commit gets no answer.
    *approved.lock().unwrap() = Some(vec![first.clone()]);
    *failing.lock().unwrap() = Some(second.clone());
    assert_eq!(reconcile("follows").await.0, StatusCode::BAD_GATEWAY);
    *failing.lock().unwrap() = None;

    // The commit inside the merge does not count. The newest approved one is taken.
    *approved.lock().unwrap() = Some(vec![inside.clone(), first.clone(), second.clone()]);
    let (_, build) = reconcile("follows").await;
    assert_eq!(build["source"]["commit_sha"], second);
    assert_eq!(build["state"], "queued");
    assert_eq!(hold().await, Value::Null);
    // Asking again finds the same build and does not log it again.
    assert_eq!(reconcile("follows").await.1["id"], build["id"]);
    let lines = std::fs::read_to_string(&log).unwrap();
    let taken: Vec<_> = lines
        .lines()
        .filter(|line| line.contains("newest one on `main`"))
        .collect();
    assert_eq!(taken.len(), 1, "{lines}");
    assert!(taken[0].contains(&second) && taken[0].contains(&tip));

    // Also without source_paths, where a repeated pass finds the build another way.
    for _ in 0..3 {
        let (_, build) = reconcile("whole").await;
        assert_eq!(build["source"]["commit_sha"], second);
    }
    let lines = std::fs::read_to_string(&log).unwrap();
    let count = lines
        .lines()
        .filter(|line| line.contains("t/whole uses commit"))
        .count();
    assert_eq!(count, 1, "{lines}");

    // Another project keeps following the tip.
    let (_, plain) = reconcile("plain").await;
    assert_eq!(plain["source"]["commit_sha"], tip);

    // An approved tip is used as before.
    approved.lock().unwrap().as_mut().unwrap().push(tip.clone());
    let (_, newest) = reconcile("follows").await;
    assert_eq!(newest["source"]["commit_sha"], tip);

    // A newer commit is approved and queued while a slow pass still waits for the
    // answer about an older one: it must not queue that older commit behind it. The
    // older one is below an unapproved tip first, and the approved tip itself then.
    for (round, unapproved_tip) in [("a", true), ("b", false)] {
        let approve = |commit: &String| {
            let mut approved = approved.lock().unwrap();
            approved.as_mut().unwrap().push(commit.clone());
        };
        let older = commit(&source, &format!("older approved {round}"));
        approve(&older);
        if unapproved_tip {
            commit(&source, "unapproved tip");
        }
        let gate = Arc::new(tokio::sync::Notify::new());
        let reached = Arc::new(tokio::sync::Notify::new());
        *slow.lock().unwrap() = Some((older.clone(), reached.clone(), gate.clone()));
        let pass = tokio::spawn(reconcile("whole"));
        reached.notified().await;
        let latest = commit(&source, &format!("latest approved {round}"));
        approve(&latest);
        let (_, fast) = reconcile("whole").await;
        assert_eq!(fast["source"]["commit_sha"], latest);
        gate.notify_one();
        assert_eq!(pass.await.unwrap(), (StatusCode::OK, Value::Null));
        let (_, after) = reconcile("whole").await;
        assert_eq!(after["id"], fast["id"]);
        assert_eq!(after["state"], "queued");
    }
    drop(server);
}
