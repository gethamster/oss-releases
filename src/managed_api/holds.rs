//! Thread holds, relayed from the Studio that owns the project (`releases-release-holds`).
//!
//! Controllers and followers read a project's holds here, beside the settings they already
//! read. Releases does not keep or decide holds: it reads them from the owning Studio through
//! the source broker, with the managed credential the broker holds for this scope, and returns
//! the body unchanged after checking it is level 1 of
//! `contracts/v1/release-holds-read.schema.json` (oss-system) for this very scope. A request body
//! never carries a hold.
//!
//! Only Releases' own service token reads holds, and for any project: a project that places
//! holds need not be one Releases builds, and adding it to `--scopes` for this read would open
//! every other route for it. The broker's routes and the owning Studio decide which projects
//! have a read, so any other one is a bad gateway. An install whose operator has not switched
//! the relay on (`RELEASES_THREAD_HOLDS=true`) answers 404, so its controllers keep their
//! earlier behaviour.
use super::*;

const LIMIT: usize = 262_144;

pub(super) async fn read(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project)): Path<(String, String)>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    let relay = Relay {
        enabled: std::env::var("RELEASES_THREAD_HOLDS").as_deref() == Ok("true"),
        broker: std::env::var("RELEASES_SOURCE_BROKER_URL").ok(),
    };
    relayed(&api, &headers, tenant, project, relay).await
}

/// The operator's settings for the relay: whether it is on, and the broker it reads through.
struct Relay {
    enabled: bool,
    broker: Option<String>,
}

async fn relayed(
    api: &Api,
    headers: &HeaderMap,
    tenant: String,
    project: String,
    relay: Relay,
) -> Result<impl axum::response::IntoResponse + use<>, StatusCode> {
    if !crate::authorized(headers, &api.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if ![&tenant, &project].into_iter().all(|value| named(value)) {
        return Err(StatusCode::FORBIDDEN);
    }
    if !relay.enabled {
        return Err(StatusCode::NOT_FOUND);
    }
    // Any failure to read the owning Studio is a bad gateway, never a 404 a controller could
    // take for "relay off" and drop the holds of its last good read.
    let broker = relay.broker.ok_or(StatusCode::BAD_GATEWAY)?;
    let token = api.token.to_string();
    let value = tokio::task::spawn_blocking(move || {
        let read = execution::broker_get(&broker, &tenant, &project, "holds", &token, LIMIT)
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        checked(read, &tenant, &project)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Ok(([("cache-control", "no-store")], Json(value)))
}

/// Whether a scope name can be one segment of the broker's address, and no way out of it.
fn named(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value.len() <= 256
        && !value.contains(['/', '\\'])
        && !value.chars().any(char::is_control)
}

/// The read, when it is level 1 for exactly this scope; anything else is a bad gateway, so a
/// controller keeps the holds of its last good read.
fn checked(
    read: serde_json::Value,
    tenant: &str,
    project: &str,
) -> Result<serde_json::Value, StatusCode> {
    let scoped =
        |value: &serde_json::Value| value["tenant_id"] == tenant && value["project_id"] == project;
    let holds = read["holds"].as_array().ok_or(StatusCode::BAD_GATEWAY)?;
    let valid = read["schema_version"] == 1
        && scoped(&read)
        && read["read_at"].is_string()
        && holds.len() <= 200
        && holds.iter().all(|hold| {
            hold["schema_version"] == 1
                && scoped(hold)
                && hold["hold_id"].is_string()
                && ["track", "release", "rollout"]
                    .iter()
                    .any(|kind| hold["target"]["kind"] == *kind)
                && hold["expires_at"].is_string()
        });
    if valid {
        Ok(read)
    } else {
        Err(StatusCode::BAD_GATEWAY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scope_read(holds: serde_json::Value) -> serde_json::Value {
        json!({"schema_version": 1, "tenant_id": "t", "project_id": "p", "read_at": "2026-12-07T08:03:00Z", "holds": holds})
    }

    fn hold(tenant: &str) -> serde_json::Value {
        json!({"schema_version": 1, "hold_id": "5f0c8a5e-2a3b-4c1d-9e8f-0a1b2c3d4e5f", "tenant_id": tenant, "project_id": "p",
            "target": {"kind": "track", "track": "general-release"}, "expires_at": "2026-12-07T12:02:00Z"})
    }

    /// The relay reads the owning Studio through the broker with Releases' own credential for
    /// this scope, and refuses a caller without one; it is off until the operator turns it on.
    #[tokio::test]
    async fn the_relay_reads_the_owning_studio_through_the_broker() {
        use axum::response::IntoResponse;
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded = seen.clone();
        let broker = Router::new().route(
            "/{tenant}/{project}/holds",
            get(
                move |Path((tenant, project)): Path<(String, String)>, headers: HeaderMap| {
                    let recorded = recorded.clone();
                    async move {
                        let auth = headers["authorization"].to_str().unwrap().to_owned();
                        recorded
                            .lock()
                            .unwrap()
                            .push(format!("{tenant}/{project} {auth}"));
                        let mut held = hold(&tenant);
                        held["project_id"] = json!(project);
                        Json(
                            json!({"schema_version": 1, "tenant_id": tenant, "project_id": project,
                        "read_at": "2026-12-07T08:03:00Z", "holds": [held]}),
                        )
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, broker).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let api = Api {
            publication_scopes: Arc::default(),
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::new(BTreeSet::from([Scope {
                tenant_id: "tenant".into(),
                project_id: "p".into(),
            }])),
            enrollment_tenants: Arc::default(),
            token: Arc::new("t".repeat(40)),
            preparation_token: None,
        };
        let broker_url = format!("http://{address}");
        let call = |token: &str, project: &str, enabled: bool, broker: Option<String>| {
            let mut headers = HeaderMap::new();
            headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
            let api = api.clone();
            let relay = Relay { enabled, broker };
            let project = project.to_owned();
            async move { relayed(&api, &headers, "tenant".into(), project, relay).await }
        };
        let on = Some(broker_url.clone());
        let token = "t".repeat(40);
        assert_eq!(
            call(&token, "p", false, on.clone()).await.err(),
            Some(StatusCode::NOT_FOUND)
        );
        assert_eq!(
            call(&"x".repeat(40), "p", true, on.clone()).await.err(),
            Some(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            call(&token, "..", true, on.clone()).await.err(),
            Some(StatusCode::FORBIDDEN)
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "no refused read reaches the broker"
        );
        let response = call(&token, "p", true, on.clone())
            .await
            .unwrap()
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), LIMIT)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["holds"][0]["target"]["track"], "general-release");
        assert_eq!(
            *seen.lock().unwrap(),
            [format!("tenant/p Bearer {token}")],
            "one broker read, with Releases' own credential"
        );
        // A project outside the scopes list is read too. Studio decides about it.
        let outside = call(&token, "outside", true, on.clone()).await.unwrap();
        assert_eq!(outside.into_response().status(), StatusCode::OK);
        // A broker without the holds route, or none at all, is a bad gateway, never "off".
        let missing = Some(format!("http://{address}/missing"));
        assert_eq!(
            call(&token, "p", true, missing).await.err(),
            Some(StatusCode::BAD_GATEWAY)
        );
        assert_eq!(
            call(&token, "p", true, None).await.err(),
            Some(StatusCode::BAD_GATEWAY)
        );
    }

    /// The holds read is the only route the service token opens for a project outside the list,
    /// only as GET, and no other credential reads holds, in the list or outside it.
    #[tokio::test]
    async fn only_the_holds_read_opens_for_a_project_outside_the_list() {
        let root = tempfile::tempdir().unwrap();
        let (service, preparation) = ("s".repeat(40), "p".repeat(40));
        let api = Api {
            publication_scopes: Arc::default(),
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::new(BTreeSet::from([Scope {
                tenant_id: "tenant".into(),
                project_id: "listed".into(),
            }])),
            enrollment_tenants: Arc::default(),
            token: Arc::new(service.clone()),
            preparation_token: Some(Arc::new(preparation.clone())),
        };
        let _ = Store::open(&api.database).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let id = "a".repeat(64);
        // The credential a running build carries, for the listed project and the other one.
        let build = |project| transfer::capability(&api, "tenant", project, &id, "claim");
        let builds = [build("listed"), build("outside")];
        let app = super::super::router(api);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = reqwest::Client::new();
        let send = |method: &str, token: &str, path: String, body: serde_json::Value| {
            let request = http
                .request(method.parse().unwrap(), origin.clone() + &path)
                .bearer_auth(token)
                .json(&body);
            async move { request.send().await.unwrap().status().as_u16() }
        };
        let lease = json!({"operation_id": "one"});
        let renew = json!({"token": "one"});
        let observation = json!({"operation_id": uuid::Uuid::new_v4().to_string(),
            "phase": "build", "attempt": 1, "outcome": "success"});
        let failed =
            json!({"build_id": id, "outcome": {"status": "failed", "code": "x"}, "logs": []});
        let action = json!({"id": id, "build_id": id, "phase": "publication", "artifacts": [],
            "attempt": 1, "state": "failed", "logs": [], "failure_code": "x"});
        let report =
            json!({"schema_version": 1, "run_id": "r", "status": "running", "checker": "c"});
        let routes = [
            ("GET", "configuration".to_owned(), json!({})),
            ("PUT", "configuration".to_owned(), json!({})),
            ("GET", "configuration/events".to_owned(), json!({})),
            ("GET", "capabilities".to_owned(), json!({})),
            ("GET", "execution".to_owned(), json!({})),
            ("GET", "hold".to_owned(), json!({})),
            ("GET", "builds".to_owned(), json!({})),
            ("GET", "actions".to_owned(), json!({})),
            ("GET", "preparations".to_owned(), json!({})),
            ("POST", "preparations".to_owned(), json!({})),
            ("DELETE", "preparations".to_owned(), json!({})),
            ("POST", "reconcile".to_owned(), json!({})),
            ("GET", format!("builds/{id}"), json!({})),
            ("POST", format!("builds/{id}/abandon"), json!({})),
            ("GET", format!("builds/{id}/source"), json!({})),
            (
                "GET",
                format!("builds/{id}/source-bundles/source"),
                json!({}),
            ),
            ("POST", format!("builds/{id}/claim"), lease.clone()),
            ("POST", format!("builds/{id}/renew"), renew.clone()),
            (
                "POST",
                format!("builds/{id}/runner"),
                json!({"type": "poll"}),
            ),
            ("POST", format!("builds/{id}/secrets"), json!({})),
            ("GET", format!("builds/{id}/artifacts/{id}"), json!({})),
            ("PUT", format!("builds/{id}/artifacts/{id}"), json!({})),
            ("PUT", format!("builds/{id}/check-results/local"), report),
            ("POST", format!("builds/{id}/transfer"), json!({})),
            ("POST", format!("builds/{id}/observations"), observation),
            ("POST", format!("builds/{id}/complete"), failed),
            ("GET", format!("actions/{id}"), json!({})),
            ("POST", format!("actions/{id}/claim"), lease),
            ("POST", format!("actions/{id}/renew"), renew),
            ("POST", format!("actions/{id}/secrets"), json!({})),
            ("PUT", format!("actions/{id}/logs/{id}"), json!({})),
            ("POST", format!("actions/{id}/transfer"), json!({})),
            ("POST", format!("actions/{id}/complete"), action),
        ];
        for (method, route, body) in routes {
            let path = format!("/v1/managed/tenant/outside/{route}");
            assert_eq!(
                send(method, &service, path, body).await,
                403,
                "{method} {route}"
            );
        }
        // These take only a running build's own credential, never the service token.
        for (method, kind, route) in [
            ("GET", "builds", "git/source/info/refs"),
            ("POST", "builds", "git/source/git-upload-pack"),
            ("GET", "actions", "git/source/info/refs"),
            ("POST", "actions", "git/source/git-upload-pack"),
            ("POST", "builds", "upload"),
            ("POST", "builds", "retain"),
            ("POST", "builds", "download"),
        ] {
            let path = format!("/v1/managed/tenant/outside/{kind}/{id}/transfer/{route}");
            let body = json!({"name": "x", "sha256": id, "size": 1});
            let answer = send(method, &service, path, body).await;
            assert_eq!(answer, 409, "{method} {kind} {route}");
        }
        // The relay is off here, so a caller past the check reads 404.
        for project in ["listed", "outside"] {
            let path = format!("/v1/managed/tenant/{project}/holds");
            assert_eq!(send("GET", &service, path.clone(), json!({})).await, 404);
            for method in ["POST", "PUT", "PATCH", "DELETE"] {
                let answer = send(method, &service, path.clone(), json!({})).await;
                assert_eq!(answer, 405, "{method}");
            }
            for other in [&preparation, &builds[0], &builds[1], "claim", ""] {
                let answer = send("GET", other, path.clone(), json!({})).await;
                assert_eq!(answer, 401, "{project}");
            }
        }
    }

    #[test]
    fn only_a_level_one_read_of_this_scope_passes_through() {
        assert_eq!(
            checked(scope_read(json!([])), "t", "p"),
            Ok(scope_read(json!([])))
        );
        assert!(checked(scope_read(json!([hold("t")])), "t", "p").is_ok());
        assert_eq!(
            checked(scope_read(json!([hold("other")])), "t", "p"),
            Err(StatusCode::BAD_GATEWAY),
            "a hold of another tenant is never relayed"
        );
        assert_eq!(
            checked(scope_read(json!([])), "t", "other"),
            Err(StatusCode::BAD_GATEWAY)
        );
        let mut newer = scope_read(json!([]));
        newer["schema_version"] = json!(2);
        assert_eq!(checked(newer, "t", "p"), Err(StatusCode::BAD_GATEWAY));
        let mut odd = hold("t");
        odd["target"]["kind"] = json!("project");
        assert_eq!(
            checked(scope_read(json!([odd])), "t", "p"),
            Err(StatusCode::BAD_GATEWAY)
        );
    }
}
