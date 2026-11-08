use super::*;
use serde_json::{Value, json};

fn overview() -> Value {
    let tracks = ["developer-preview", "early-release", "general-release"].map(|id| {
        json!({
            "id":id,"digest":"a".repeat(64),"releaseId":"release-1","generation":1,
            "components":[{"id":"studio","version":"1.0","sourceCommit":"b".repeat(40),
                "artifacts":[{"target":"linux","sha256":"c".repeat(64)}]}],
            "targets":["linux"],"featureFlags":{"example":true}
        })
    });
    json!({
        "available":true, "policy":"automatic", "observedAt":"2026-11-05T12:00:00Z",
        "tracks":tracks,
        "candidates":[{"id":"d".repeat(64),"source":"early-release","destination":"general-release","state":"pending"}],
        "history":[]
    })
}

fn fixture(script: &str) -> (tempfile::TempDir, Inspector) {
    let root = tempfile::tempdir().unwrap();
    let command = root.path().join("inspect.sh");
    let key = root.path().join("key.pem");
    let config = root.path().join("config.json");
    std::fs::write(&command, script).unwrap();
    std::fs::write(&key, "fixture").unwrap();
    std::fs::write(
        &config,
        json!({"command":["/bin/sh",command],"public_key":key}).to_string(),
    )
    .unwrap();
    let inspector = load(&config, "s".repeat(32), &"p".repeat(32)).unwrap();
    (root, inspector)
}

#[tokio::test]
async fn projection_is_bounded_and_discards_unrecognized_fields() {
    let mut output = overview();
    output["privateToken"] = json!("never returned");
    output["tracks"][0]["privateUri"] = json!("gs://private-bucket");
    output["tracks"][0]["components"][0]["artifacts"][0]["version"] = json!("1.1");
    output["tracks"][0]["components"][0]["artifacts"][0]["sourceCommit"] = json!("e".repeat(40));
    output["history"] = json!([{"id":"f".repeat(64),"source":"developer-preview","destination":"early-release","state":"published","at":"2026-11-05T11:00:00Z"}]);
    let script = format!("printf '%s' '{}'", output);
    let (_root, inspector) = fixture(&script);
    let result = serde_json::to_value(inspector.inspect(None).await.unwrap()).unwrap();
    assert_eq!(result["tracks"].as_array().unwrap().len(), 3);
    assert!(result.get("privateToken").is_none());
    assert!(result["tracks"][0].get("privateUri").is_none());
    assert_eq!(
        result["tracks"][0]["components"][0]["artifacts"][0]["version"],
        "1.1"
    );
    assert!(inspector.inspect(Some(&"d".repeat(64))).await.is_ok());
    assert!(inspector.inspect(Some(&"f".repeat(64))).await.is_ok());
    assert!(matches!(
        inspector.inspect(Some(&"e".repeat(64))).await,
        Err(StatusCode::NOT_FOUND)
    ));
}

#[tokio::test]
async fn verified_overview_is_reused_only_while_fresh() {
    let script = format!("printf '%s' '{}'", overview());
    let (root, inspector) = fixture(&script);
    inspector.refresh_overview().await;
    std::fs::write(root.path().join("inspect.sh"), "exit 1").unwrap();

    assert_eq!(inspector.read(None).await.unwrap().tracks.len(), 3);
    assert!(matches!(
        inspector.read(Some(&"d".repeat(64))).await,
        Err(StatusCode::BAD_GATEWAY)
    ));
    inspector.overview.write().await.as_mut().unwrap().0 = Instant::now() - MAX_SNAPSHOT_AGE;
    assert!(matches!(
        inspector.read(None).await,
        Err(StatusCode::BAD_GATEWAY)
    ));
}

#[tokio::test]
async fn inspector_failures_never_return_command_output() {
    for script in [
        "echo private-credential; exit 1".to_owned(),
        "printf invalid-json".to_owned(),
        "head -c 2097153 /dev/zero".to_owned(),
        format!("printf '%s' '{}'", json!({"available":true})),
    ] {
        let (_root, inspector) = fixture(&script);
        assert!(matches!(
            inspector.inspect(None).await,
            Err(StatusCode::BAD_GATEWAY)
        ));
    }
    let (_root, mut inspector) = fixture("sleep 10");
    inspector.timeout = Duration::from_millis(25);
    assert!(matches!(
        inspector.inspect(None).await,
        Err(StatusCode::GATEWAY_TIMEOUT)
    ));
}

#[tokio::test]
async fn concurrent_inspections_are_bounded() {
    let (_root, inspector) = fixture("sleep 10");
    let _one = inspector.permits.acquire().await.unwrap();
    let _two = inspector.permits.acquire().await.unwrap();
    assert!(matches!(
        inspector.inspect(None).await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    ));
}

#[test]
fn operator_config_and_token_are_explicit() {
    assert!(configured(None, &"p".repeat(32)).unwrap().is_none());
    let (root, _) = fixture("exit 0");
    let path = root.path().join("config.json");
    assert!(load(&path, "p".repeat(32), &"p".repeat(32)).is_err());
    assert!(load(&path, "short".into(), &"p".repeat(32)).is_err());
    let key = root.path().join("key.pem");
    for config in [
        json!({"command":["relative/script"],"public_key":key}),
        json!({"command":["/bin/sh"],"public_key":"key.pem"}),
        json!({"command":["/bin/sh"],"public_key":key,"status_file":"relative/status.json"}),
        json!({"command":["/bin/sh"],"public_key":key,"url":"https://arbitrary.invalid"}),
    ] {
        std::fs::write(&path, config.to_string()).unwrap();
        assert!(load(&path, "s".repeat(32), &"p".repeat(32)).is_err());
    }
}

#[tokio::test]
async fn routes_require_system_token_and_preserve_project_auth() {
    use super::super::{Api, Scope};
    let script = format!("printf '%s' '{}'", overview());
    let (root, inspector) = fixture(&script);
    let api = Api {
        database: root.path().join("releases.db"),
        artifact_spool: None,
        scopes: Arc::new(
            [Scope {
                tenant_id: "tenant".into(),
                project_id: "project".into(),
            }]
            .into(),
        ),
        publication_scopes: Arc::new(Default::default()),
        enrollment_tenants: Arc::new(Default::default()),
        token: Arc::new("p".repeat(32)),
        preparation_token: Some(Arc::new("d".repeat(32))),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = super::super::router(api).merge(router(Some(Arc::new(inspector))));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::new();
    let request =
        |path: &str, token: &str| client.get(format!("{url}{path}")).bearer_auth(token).send();
    for path in [
        "/v1/system/releases",
        "/v1/managed/tenant/project/capabilities",
    ] {
        assert_eq!(
            request(path, &"d".repeat(32)).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert_eq!(
        request("/v1/system/releases", &"p".repeat(32))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request("/v1/managed/tenant/project/capabilities", &"s".repeat(32))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request("/v1/managed/tenant/project/capabilities", &"p".repeat(32))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let response = request("/v1/system/releases", &"s".repeat(32))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        request("/v1/system/releases/candidates/invalid", &"s".repeat(32))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        request(
            &format!("/v1/system/releases/candidates/{}", "d".repeat(64)),
            &"s".repeat(32)
        )
        .await
        .unwrap()
        .status(),
        StatusCode::OK
    );
    server.abort();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/system/releases",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move { axum::serve(listener, router(None)).await.unwrap() });
    assert_eq!(
        client.get(url).send().await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    server.abort();
}
