//! Exercise the managed service with a scoped Studio broker and a real SQLite
//! store. Keep the process environment and lease clock independent of other tests.
use axum::{
    Json, Router,
    http::HeaderMap,
    routing::{get, post},
};
use releases::{
    managed::{Project, artifact_input_receipt},
    store::Store,
};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha384};
use std::{
    process::{Child, Command},
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn enqueue(store: &Store, project: &str, provider: &str, broker: Value, commit: char) -> String {
    enqueue_with(store, project, provider, broker, commit, json!({}))
}

fn enqueue_with(
    store: &Store,
    project: &str,
    provider: &str,
    broker: Value,
    commit: char,
    artifact_inputs: Value,
) -> String {
    let config = json!({"artifact_inputs":artifact_inputs,"mode":"build_only","revision":1,"repository_id":"repo","branch":"main",
        "recipe":"release.json","recipe_sha256":"c".repeat(64),"platform":"darwin/arm64","required_checks":["build"]});
    let mut settings = config.clone();
    settings["source"] = json!({"tenant_id":"t","project_id":project,"repository_id":"repo","branch":"main",
        "remote":"https://source.invalid/project","provider":provider,"credential_broker":broker});
    store
        .configure_project(&serde_json::from_value::<Project>(settings).unwrap())
        .unwrap();
    let revision = serde_json::from_value(json!({"schema_version":1,"tenant_id":"t","project_id":project,
        "repository_id":"repo","branch_ref":"refs/heads/main","commit_sha":commit.to_string().repeat(40),"tree_sha":"b".repeat(40)})).unwrap();
    let source = store.record_source(&revision).unwrap();
    store
        .enqueue_build(
            "t",
            project,
            &source,
            serde_json::from_value(config).unwrap(),
        )
        .unwrap()
        .id
}

/// Save the project's settings again as a new revision, as an operator would.
fn replace_settings(store: &Store, project: &str) {
    replace_mode(store, project, "build_only");
}

fn replace_mode(store: &Store, project: &str, mode: &str) {
    let current = store.managed_project("t", project).unwrap().unwrap();
    let mut settings = serde_json::to_value(current).unwrap();
    settings["revision"] = json!(settings["revision"].as_u64().unwrap() + 1);
    settings["mode"] = json!(mode);
    let next = serde_json::from_value::<Project>(settings).unwrap();
    store.configure_project(&next).unwrap();
}

async fn start_broker(
    grant: Arc<Mutex<Value>>,
    approval: Arc<Mutex<Value>>,
    health: Arc<Mutex<Value>>,
) -> String {
    let mut users = Router::new();
    for project in ["user", "user-16", "user-17"] {
        let lent = grant.clone();
        users = users.route(
            &format!("/t/{project}/execution"),
            get(move || async move { Json(json!({"connections":[lent.lock().unwrap().clone()]})) }),
        );
    }
    let broker = users
        .route(
            "/t/p/runner-health",
            get(move || async move { Json(health.lock().unwrap().clone()) }),
        )
        .route(
            "/t/p/execution",
            get(
                move || async move { Json(json!({"connections":[grant.lock().unwrap().clone()]})) },
            ),
        )
        .route(
            "/t/other/execution",
            get(|| async { Json(json!({"connections":[]})) }),
        )
        .route(
            "/t/{project}/source-approval",
            post(move |Json(body): Json<Value>| async move {
                assert_eq!(body["registered_runner"], true);
                assert_eq!(body["tree_sha"], "b".repeat(40));
                let mut answer = approval.lock().unwrap().clone();
                // "status" is the HTTP status. "refuse" is the first letter of a commit
                // that is not approved. Neither is part of the reply.
                let fields = answer.as_object_mut().unwrap();
                let status = fields.remove("status").and_then(|s| s.as_u64());
                let refuse = fields.remove("refuse");
                if refuse.is_some_and(|r| {
                    let commit = body["commit_sha"].as_str().unwrap();
                    commit.starts_with(r.as_str().unwrap())
                }) {
                    answer = json!({"approved":false});
                }
                let status = StatusCode::from_u16(status.unwrap_or(200) as u16).unwrap();
                (status, Json(answer))
            }),
        )
        .route(
            "/t/p/runner",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert!(!headers.contains_key("x-release-claim"));
                assert!(!headers.contains_key("x-release-execution"));
                Json(body)
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let broker_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, broker).await.unwrap() });
    broker_url
}

#[tokio::test]
async fn registered_runner_requires_current_grant_approved_source_and_live_lease() {
    let runner = Uuid::new_v4();
    let binding = format!("runner:{runner}:1");
    let candidate = json!({"runner_id":runner.to_string(),"binding":binding,"capacity_key":format!("runner:{runner}"),
        "transport":"registered_runner","platforms":["darwin/arm64"],"concurrency":1,"free_slots":1,"allow_releases":true});
    let grant = Arc::new(Mutex::new(candidate.clone()));
    let approval = Arc::new(Mutex::new(json!({"approved":true})));
    let health = Arc::new(Mutex::new(
        json!({"state":"offline","runners":[{"id":runner.to_string(),"online":false}]}),
    ));
    let broker_url = start_broker(grant.clone(), approval.clone(), health.clone()).await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let database = root.join("db");
    let scopes = [
        "p", "other", "outside", "base", "base-2", "input", "nested", "user", "user-16", "user-17",
    ]
    .map(|project| json!({"tenant_id":"t","project_id":project}));
    std::fs::write(root.join("scopes"), serde_json::to_vec(&scopes).unwrap()).unwrap();
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let auth = Uuid::new_v4().to_string();
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_releases"))
            .env_clear()
            .env("TOKIO_WORKER_THREADS", "2")
            .env("RELEASES_API_TOKEN", &auth)
            .env("RELEASES_SOURCE_BROKER_URL", broker_url)
            .env("RELEASES_BUILD_CONNECTIONS", "true")
            .current_dir(root)
            .args([
                "managed-serve",
                "--database",
                "db",
                "--scopes",
                "scopes",
                "--bind",
                &addr.to_string(),
                "--artifact-spool",
                "artifacts",
            ])
            .spawn()
            .unwrap(),
    );
    let base = format!("http://{addr}/v1/managed/t");
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while client
        .get(format!("{base}/p/execution"))
        .bearer_auth(&auth)
        .send()
        .await
        .is_err()
    {
        assert!(server.0.try_wait().unwrap().is_none() && tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let store = Store::open(&database).unwrap();
    let claim = |project: &str, id: &str, operation: Uuid| {
        client
            .post(format!("{base}/{project}/builds/{id}/claim"))
            .bearer_auth(&auth)
            .header("x-release-execution", &binding)
            .json(&json!({"operation_id":operation.to_string(),"lease_seconds":90}))
            .send()
    };
    for (project, provider, broker) in [
        ("outside", "github", json!("studio")),
        ("other", "our_git", json!("studio")),
    ] {
        let id = enqueue(&store, project, provider, broker, 'd');
        assert!(
            claim(project, &id, Uuid::new_v4())
                .await
                .unwrap()
                .status()
                .is_client_error()
        );
    }
    // A retained input is another build's output: the source it was built from needs approval too.
    // "input" is built from the output of "base", so this is a chain of two.
    let finished = |project: &str, commit: char, inputs: Value| {
        let artifact = json!({"name":"worker","size":1,"sha256":"a".repeat(64)});
        let id = enqueue_with(&store, project, "our_git", Value::Null, commit, inputs);
        let held = store
            .claim_build("t", project, &id, "local", 1, 60)
            .unwrap()
            .unwrap();
        let outcome = json!({"status":"succeeded","artifacts":[artifact],
            "checks":[{"name":"build","passed":true,"evidence_sha256":"a".repeat(64)}]});
        let outcome = serde_json::from_value(outcome).unwrap();
        store
            .finish_build("t", project, &id, &held.token, 2, outcome)
            .unwrap();
        let build = store.find_build("t", project, &id).unwrap().unwrap();
        let receipt = store.build_result("t", project, &id).unwrap().unwrap();
        let receipt = artifact_input_receipt(&build, &receipt).unwrap();
        json!({"worker":{"project_id":project,"build_id":id,"artifacts":[artifact],
            "receipt_sha256":hex::encode(sha2::Sha256::digest(receipt))}})
    };
    let base_input = finished("base", 'f', json!({}));
    let inputs = finished("input", 'e', base_input);
    let user = enqueue_with(&store, "user", "our_git", Value::Null, 'd', inputs.clone());
    let op = Uuid::new_v4();
    for unapproved in ["d", "e", "f"] {
        *approval.lock().unwrap() = json!({"approved":true,"refuse":unapproved});
        let refused = claim("user", &user, op).await.unwrap().status();
        assert_eq!(refused, StatusCode::FORBIDDEN, "{unapproved}");
    }
    *approval.lock().unwrap() = json!({"approved":true});
    let granted = claim("user", &user, op).await.unwrap();
    assert_eq!(granted.json::<Value>().await.unwrap()["build"]["id"], user);
    let free_slot = || {
        rusqlite::Connection::open(&database)
            .unwrap()
            .execute("UPDATE managed_build_leases SET expires_at=0", [])
            .unwrap()
    };
    free_slot();
    // At most 16 builds may stand behind a job, however they are nested.
    let sixteen: serde_json::Map<_, _> = (0..16)
        .map(|n| {
            let project = ["base", "base-2"][n / 8];
            let commit = char::from_digit(n as u32 % 8, 16).unwrap();
            let input = finished(project, commit, json!({}))["worker"].take();
            (format!("worker-{n}"), input)
        })
        .collect();
    let nested = finished("nested", '9', Value::Object(sixteen.clone()));
    let user = enqueue_with(&store, "user-17", "our_git", Value::Null, '1', nested);
    let refused = claim("user-17", &user, Uuid::new_v4())
        .await
        .unwrap()
        .status();
    assert_eq!(refused, StatusCode::FORBIDDEN, "17 builds");
    let user = enqueue_with(
        &store,
        "user-16",
        "our_git",
        Value::Null,
        '2',
        Value::Object(sixteen),
    );
    let granted = claim("user-16", &user, Uuid::new_v4()).await.unwrap();
    assert_eq!(granted.status(), StatusCode::OK, "16 builds");
    free_slot();
    // Read with a stored token, as Foundry's own projects are: Studio still decides.
    let ids = ['a', 'c'].map(|c| enqueue(&store, "p", "our_git", Value::Null, c));
    let ops = [Uuid::new_v4(), Uuid::new_v4()];
    for (answer, refusal) in [
        (json!({"approved":false}), StatusCode::FORBIDDEN),
        (json!({}), StatusCode::BAD_GATEWAY),
        (
            json!({"status":401,"approved":true}),
            StatusCode::BAD_GATEWAY,
        ),
        (
            json!({"status":500,"approved":true}),
            StatusCode::BAD_GATEWAY,
        ),
    ] {
        *approval.lock().unwrap() = answer;
        assert_eq!(claim("p", &ids[0], ops[0]).await.unwrap().status(), refusal);
    }
    *approval.lock().unwrap() = json!({"approved":true});
    grant.lock().unwrap()["free_slots"] = json!(0);
    assert_eq!(
        claim("p", &ids[0], ops[0])
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap(),
        Value::Null
    );
    *grant.lock().unwrap() = candidate.clone();
    let (left, right) = tokio::join!(claim("p", &ids[0], ops[0]), claim("p", &ids[1], ops[1]));
    let claims = [
        left.unwrap().json::<Value>().await.unwrap(),
        right.unwrap().json::<Value>().await.unwrap(),
    ];
    assert_eq!(claims.iter().filter(|c| !c.is_null()).count(), 1);
    let i = usize::from(claims[0].is_null());
    let id = &ids[i];
    let op = ops[i];
    let token = claims[i]["token"].as_str().unwrap();
    let url = format!("{base}/p/builds/{id}");
    let post = |action: &str, body: Value| {
        client
            .post(format!("{url}/{action}"))
            .bearer_auth(&auth)
            .header("x-release-execution", &binding)
            .header("x-release-claim", token)
            .json(&body)
            .send()
    };
    let renew = || post("renew", json!({"token":token,"lease_seconds":180}));
    let poll = || post("runner", json!({"type":"poll"}));
    grant.lock().unwrap()["free_slots"] = json!(0);
    let resumed = claim("p", id, op)
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(resumed["token"] == token && resumed["expires_at"] == claims[i]["expires_at"]);
    let renewed = renew().await.unwrap().status();
    assert_eq!(renewed, StatusCode::NO_CONTENT);
    let job = poll().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(job["operation_id"], op.to_string());
    assert_eq!(job["binding"], binding);
    assert_eq!(job["build_id"], *id);
    assert_eq!(job["source"], claims[i]["build"]["source"]["commit_sha"]);
    assert!(job["expires_at"].as_i64() > resumed["expires_at"].as_i64());
    assert!(!job.to_string().contains(token));
    let digest = hex::encode(Sha384::digest(b"mac"));
    let upload = |hash: &str, data: &'static str| {
        client
            .put(format!("{url}/artifacts/{hash}"))
            .bearer_auth(&auth)
            .header("x-release-claim", token)
            .header("x-release-execution", &binding)
            .body(data)
            .send()
    };
    assert_eq!(
        upload(&"a".repeat(64), "mac").await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    let tampered = upload(&digest, "bad").await.unwrap().status();
    assert_eq!(tampered, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        upload(&digest, "mac").await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    let result = json!({"build_id":id,"outcome":{"status":"succeeded","artifacts":[{"name":"mac","size":3,"sha384":digest}],
        "checks":[{"name":"build","passed":true,"evidence_sha384":digest}]},"logs":[{"name":"log","size":3,"sha384":digest}]});
    let mut mixed = result.clone();
    mixed["logs"][0]["sha256"] = json!("a".repeat(64));
    assert!(
        post("complete", mixed)
            .await
            .unwrap()
            .status()
            .is_client_error()
    );
    *approval.lock().unwrap() = json!({"approved":false});
    assert_eq!(
        claim("p", id, op).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(poll().await.unwrap().status(), StatusCode::FORBIDDEN);
    assert_eq!(renew().await.unwrap().status(), StatusCode::FORBIDDEN);
    assert_eq!(
        post("complete", result.clone()).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    *approval.lock().unwrap() = json!({"approved":true});
    for (field, bad) in [
        ("allow_releases", json!(false)),
        ("binding", json!(format!("runner:{runner}:2"))),
        ("capacity_key", json!("other")),
        ("runner_id", json!(Uuid::new_v4().to_string())),
        ("platforms", json!(["linux/amd64"])),
        ("transport", json!("tailcat")),
    ] {
        let mut changed = candidate.clone();
        changed[field] = bad;
        changed["native"] = json!({"port":22});
        *grant.lock().unwrap() = changed;
        assert_eq!(
            claim("p", id, op).await.unwrap().status(),
            StatusCode::CONFLICT
        );
        assert_eq!(renew().await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(poll().await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(
            post("complete", result.clone()).await.unwrap().status(),
            StatusCode::CONFLICT
        );
    }
    *grant.lock().unwrap() = candidate;
    let expire = |id: &str| {
        rusqlite::Connection::open(&database)
            .unwrap()
            .execute(
                "UPDATE managed_build_leases SET expires_at=0 WHERE build_id=?1",
                [id],
            )
            .unwrap()
    };
    assert_eq!(expire(id), 1);
    assert_eq!(renew().await.unwrap().status(), StatusCode::CONFLICT);
    let expired = post("complete", result.clone()).await.unwrap().status();
    assert_eq!(expired, StatusCode::CONFLICT);
    assert!(
        claim("p", id, op)
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
            .is_null()
    );
    assert!(
        store
            .claim_build("t", "p", id, "local", chrono::Utc::now().timestamp(), 60)
            .unwrap()
            .is_none()
    );
    let fresh = claim("p", id, Uuid::new_v4())
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let new_token = fresh["token"].as_str().unwrap();
    assert!(new_token != token);
    assert_eq!(
        post("complete", result.clone()).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    let complete = || {
        client
            .post(format!("{url}/complete"))
            .bearer_auth(&auth)
            .header("x-release-claim", new_token)
            .json(&result)
    };
    assert_eq!(
        complete().send().await.unwrap().status(),
        StatusCode::CONFLICT
    );
    let receipt = complete()
        .header("x-release-execution", &binding)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(receipt["outcome"], result["outcome"]);
    let spool = releases::managed::ArtifactStore::open(root.join("artifacts"), 1024).unwrap();
    store.prune_unreceipted_artifacts("t", "p", &spool).unwrap();
    let download = client
        .get(format!("{url}/artifacts/{digest}"))
        .bearer_auth(&auth)
        .send()
        .await
        .unwrap();
    assert_eq!(download.headers()["x-content-sha384"], digest);
    println!(
        "renew {renewed}, tampered upload {tampered}, expired completion {expired}, download {} with x-content-sha384 {}",
        download.status(),
        digest
    );
    assert_eq!(download.bytes().await.unwrap().as_ref(), b"mac");

    // The broker has no source-credential route, so source observation fails.
    // This must not prevent the same pass from reconciling existing Mac leases.
    let second = &ids[1 - i];
    let lease = claim("p", second, Uuid::new_v4())
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let live = || {
        store
            .has_live_build_claim(
                "t",
                "p",
                second,
                lease["token"].as_str().unwrap(),
                chrono::Utc::now().timestamp(),
            )
            .unwrap()
    };
    let reconcile = || {
        client
            .post(format!("{base}/p/reconcile"))
            .bearer_auth(&auth)
            .send()
    };
    reconcile().await.unwrap();
    assert!(live(), "offline runner still has access");
    *health.lock().unwrap() = json!({"state":"online","runners":[]});
    reconcile().await.unwrap();
    assert!(live(), "inconsistent health is not a revocation");
    *health.lock().unwrap() = json!({"state":"unconfigured","runners":[]});
    reconcile().await.unwrap();
    assert!(!live());
    assert_eq!(
        store
            .build_result("t", "p", second)
            .unwrap()
            .unwrap()
            .outcome,
        releases::managed::Outcome::Failed {
            code: "runner_access_revoked".into()
        }
    );

    // New project settings end a Mac build too, and the Mac is free at once.
    *health.lock().unwrap() =
        json!({"state":"offline","runners":[{"id":runner.to_string(),"online":false}]});
    let id = enqueue(&store, "p", "our_git", Value::Null, '4');
    let op = Uuid::new_v4();
    let held = claim("p", &id, op).await.unwrap();
    assert!(!held.json::<Value>().await.unwrap().is_null());
    reconcile().await.unwrap();
    assert!(store.build_result("t", "p", &id).unwrap().is_none());
    replace_settings(&store, "p");
    let refused = claim("p", &id, op).await.unwrap().status();
    assert_eq!(refused, StatusCode::FORBIDDEN);
    reconcile().await.unwrap();
    assert_eq!(
        store.build_result("t", "p", &id).unwrap().unwrap().outcome,
        releases::managed::Outcome::Failed {
            code: "expired_settings_changed".into()
        }
    );
    let next = enqueue_with(&store, "user", "our_git", Value::Null, '6', inputs);
    let held = claim("user", &next, Uuid::new_v4()).await.unwrap();
    assert_eq!(held.json::<Value>().await.unwrap()["build"]["id"], next);
}

#[test]
fn replaced_settings_free_the_mac_at_once_and_leave_other_work_alone() {
    use releases::managed::{ExecutionCapacity, Outcome, State};
    let store = Store::open(":memory:").unwrap();
    let mac = Uuid::new_v4();
    let capacity = ExecutionCapacity {
        binding: format!("runner:{mac}:1"),
        capacity_key: format!("runner:{mac}"),
        concurrency: 1,
    };
    let claim = |project: &str, id: &str, execution| {
        let worker = format!("dispatch:{}", Uuid::new_v4());
        store
            .claim_build_with_execution("t", project, id, &worker, 20, 3600, execution)
            .unwrap()
    };
    let first = enqueue(&store, "p", "our_git", json!("studio"), 'c');
    let waiting = enqueue(&store, "other", "our_git", json!("studio"), 'd');
    let local = enqueue(&store, "local", "our_git", json!("studio"), 'e');
    claim("p", &first, Some(&capacity)).unwrap();
    claim("local", &local, None).unwrap();
    assert!(claim("other", &waiting, Some(&capacity)).is_none());
    let close = |project: &str| {
        store
            .close_replaced_runner_builds("t", project, 30)
            .unwrap()
    };
    assert!(close("p").is_empty(), "its settings still hold");

    replace_settings(&store, "p");
    replace_settings(&store, "local");
    assert!(close("other").is_empty(), "another project's settings");
    assert!(close("local").is_empty(), "not a registered Mac");
    let closed = close("p");
    assert_eq!(closed.len(), 1);
    assert_eq!(
        (closed[0].id.as_str(), closed[0].code),
        (first.as_str(), "expired_settings_changed")
    );
    assert!(close("p").is_empty(), "only once");

    let build = store.find_build("t", "p", &first).unwrap().unwrap();
    assert_eq!(build.state, State::Failed);
    let receipt = store.build_result("t", "p", &first).unwrap().unwrap();
    assert_eq!(receipt.worker, "releases");
    assert_eq!(
        receipt.outcome,
        Outcome::Failed {
            code: "expired_settings_changed".into()
        }
    );
    assert!(claim("other", &waiting, Some(&capacity)).is_some());

    replace_mode(&store, "other", "disabled");
    let closed = close("other");
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].code, "expired_project_disabled");
}

#[test]
fn a_grant_snapshot_cannot_end_a_new_lease_but_expiry_does() {
    use releases::managed::{ExecutionCapacity, Outcome, State};
    let store = Store::open(":memory:").unwrap();
    let mac = Uuid::new_v4();
    let capacity = ExecutionCapacity {
        binding: format!("runner:{mac}:1"),
        capacity_key: format!("runner:{mac}"),
        concurrency: 1,
    };
    let claim = |id: &str, now| {
        store
            .claim_build_with_execution(
                "t",
                "p",
                id,
                &format!("dispatch:{}", Uuid::new_v4()),
                now,
                60,
                Some(&capacity),
            )
            .unwrap()
            .unwrap()
    };
    // A fresh claim can win while the broker lookup is in flight.
    let next = enqueue(&store, "p", "our_git", json!("studio"), 'c');
    claim(&next, 20);
    let closed = store
        .close_revoked_runner_builds("t", "p", 21, || {
            claim(&next, 80);
            Ok(Default::default())
        })
        .unwrap();
    assert!(closed.is_empty());
    assert!(
        store
            .close_unfinishable_builds("t", "p", 139)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .close_unfinishable_builds("t", "p", 140)
            .unwrap()
            .len(),
        1
    );
    let build = store.find_build("t", "p", &next).unwrap().unwrap();
    assert_eq!(build.state, State::Failed);
    let receipt = store.build_result("t", "p", &next).unwrap().unwrap();
    assert_eq!(receipt.worker, "releases");
    assert_eq!(
        receipt.outcome,
        Outcome::Failed {
            code: "runner_lease_expired".into()
        }
    );
    assert_eq!(
        store
            .execution_assignment("build", &next)
            .unwrap()
            .unwrap()
            .expires_at,
        0
    );
    assert!(store.pending_builds("t", "p", 100).unwrap().is_empty());
    assert!(
        store
            .close_unfinishable_builds("t", "p", 141)
            .unwrap()
            .is_empty()
    );
}
