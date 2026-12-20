//! Controller-only post-build leases and evidence. Values are resolved per phase.
use super::*;
use axum::body::Bytes;
use releases::managed::{Action, Artifact, ArtifactStore};
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LeaseInput {
    operation_id: String,
    #[serde(default = "duration")]
    lease_seconds: u32,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RenewInput {
    token: String,
    #[serde(default = "duration")]
    lease_seconds: u32,
}
fn duration() -> u32 {
    3600
}
/// Maps a store or task failure to 500 and logs it once with its route. Errors
/// here come from SQLite, the filesystem, or record decoding; the text is
/// bounded and never includes request headers or claim tokens.
fn internal<E: std::fmt::Display>(route: &'static str) -> impl FnOnce(E) -> StatusCode {
    move |error| {
        let message: String = error
            .to_string()
            .chars()
            .filter(|c| !c.is_control())
            .take(300)
            .collect();
        eprintln!("Releases {route} failed: {message}");
        StatusCode::INTERNAL_SERVER_ERROR
    }
}
fn token(headers: &HeaderMap) -> Result<String, StatusCode> {
    headers
        .get("x-release-claim")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .ok_or(StatusCode::UNAUTHORIZED)
}

pub(super) async fn pending(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project)): Path<(String, String)>,
) -> Result<Json<Vec<Action>>, StatusCode> {
    api.authorize(&headers, &(tenant.clone(), project.clone()))?;
    tokio::task::spawn_blocking(move || {
        Store::open(api.database)
            .map_err(internal("actions.pending"))?
            .pending_actions(&tenant, &project, 1)
            .map(Json)
            .map_err(internal("actions.pending"))
    })
    .await
    .map_err(internal("actions.pending"))?
}
pub(super) async fn detail(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    api.authorize(&headers, &(tenant.clone(), project.clone()))?;
    let store = Store::open(api.database).map_err(internal("actions.detail"))?;
    let action = store
        .find_action(&tenant, &project, &id)
        .map_err(internal("actions.detail"))?
        .ok_or(StatusCode::NOT_FOUND)?;
    let build = store
        .find_build(&tenant, &project, &action.build_id)
        .map_err(internal("actions.detail"))?
        .ok_or(StatusCode::NOT_FOUND)?;
    let execution = store
        .execution_assignment("action", &id)
        .map_err(internal("actions.detail"))?;
    Ok(Json(
        serde_json::json!({"action":action,"build":build,"execution":execution}),
    ))
}
pub(super) async fn claim(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
    Json(input): Json<LeaseInput>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    api.authorize(&headers, &(tenant.clone(), project.clone()))?;
    let worker = uuid::Uuid::parse_str(&input.operation_id)
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .to_string();
    if !(1..=3600).contains(&input.lease_seconds) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let result = tokio::task::spawn_blocking(move || {
        let store = Store::open(&api.database).map_err(internal("actions.claim"))?;
        let now = chrono::Utc::now().timestamp();
        if let Some(claim) = store
            .recover_action_claim(&tenant, &project, &id, &worker, now)
            .map_err(internal("actions.claim"))?
            && (claim.execution.is_some()
                || super::execution::matches_assignment(&headers, claim.execution.as_ref()))
        {
            return if super::execution::matches_assignment(&headers, claim.execution.as_ref()) {
                Ok(Some(claim))
            } else {
                Err(StatusCode::CONFLICT)
            };
        }
        // A pre-allocation lease has no provider identity. Authorize and
        // reserve its selected provider below without rotating its token.
        let execution =
            super::execution::authorize_claim(&api, &headers, &tenant, &project, "linux/amd64")?;
        store
            .claim_action_with_execution(
                &tenant,
                &project,
                &id,
                &worker,
                chrono::Utc::now().timestamp(),
                input.lease_seconds.into(),
                execution.as_ref(),
            )
            .map_err(internal("actions.claim"))
    })
    .await
    .map_err(internal("actions.claim"))??;
    Ok(([("cache-control", "no-store")], Json(result)))
}
pub(super) async fn renew(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
    Json(input): Json<RenewInput>,
) -> Result<StatusCode, StatusCode> {
    api.authorize(&headers, &(tenant.clone(), project.clone()))?;
    Store::open(api.database)
        .map_err(internal("actions.renew"))?
        .renew_action(
            &tenant,
            &project,
            &id,
            &input.token,
            chrono::Utc::now().timestamp(),
            input.lease_seconds.into(),
        )
        .map_err(|error| {
            // The controller drops a lease on 409. A busy database is not a lost lease: answer
            // 503 so the controller retries the renewal.
            if database_busy(error.as_ref()) {
                internal("actions.renew")(error);
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::CONFLICT
            }
        })?;
    Ok(StatusCode::NO_CONTENT)
}
pub(super) async fn secrets(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    api.authorize(&headers, &(tenant.clone(), project.clone()))?;
    let token = token(&headers)?;
    let values = tokio::task::spawn_blocking(move || {
        let store = Store::open(api.database).map_err(internal("actions.secrets"))?;
        if !store
            .has_live_action_claim(
                &tenant,
                &project,
                &id,
                &token,
                chrono::Utc::now().timestamp(),
            )
            .map_err(internal("actions.secrets"))?
        {
            return Err(StatusCode::FORBIDDEN);
        }
        let action = store
            .find_action(&tenant, &project, &id)
            .map_err(internal("actions.secrets"))?
            .ok_or(StatusCode::NOT_FOUND)?;
        let build = store
            .find_build(&tenant, &project, &action.build_id)
            .map_err(internal("actions.secrets"))?
            .ok_or(StatusCode::NOT_FOUND)?;
        let bindings = action.phase.bindings(&build).ok_or(StatusCode::FORBIDDEN)?;
        if bindings.secrets.is_empty() {
            return Ok(std::collections::BTreeMap::new());
        }
        drop(store);
        super::secrets::request(&build, &api.token, Some(&action))
    })
    .await
    .map_err(internal("actions.secrets"))??;
    Ok(([("cache-control", "no-store")], Json(values)))
}
pub(super) async fn upload(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id, digest)): Path<(String, String, String, String)>,
    body: Bytes,
) -> Result<StatusCode, StatusCode> {
    api.authorize(&headers, &(tenant.clone(), project.clone()))?;
    let token = token(&headers)?;
    let store = Store::open(api.database).map_err(internal("actions.upload"))?;
    if !store
        .has_live_action_claim(
            &tenant,
            &project,
            &id,
            &token,
            chrono::Utc::now().timestamp(),
        )
        .map_err(internal("actions.upload"))?
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let spool = ArtifactStore::open(
        api.artifact_spool.ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        256 * 1024 * 1024,
    )
    .map_err(internal("actions.upload"))?;
    let artifact = Artifact {
        name: "action.log".into(),
        digest: releases::managed::ContentDigest::Sha256(digest),
        size: body.len() as u64,
    };
    spool
        .retain(&tenant, &project, &artifact, body.as_ref())
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    Ok(StatusCode::NO_CONTENT)
}
pub(super) async fn complete(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
    Json(result): Json<Action>,
) -> Result<Json<Action>, StatusCode> {
    api.authorize(&headers, &(tenant.clone(), project.clone()))?;
    let token = token(&headers)?;
    let store = Store::open(api.database).map_err(internal("actions.complete"))?;
    let spool = ArtifactStore::open(
        api.artifact_spool.ok_or(StatusCode::SERVICE_UNAVAILABLE)?,
        256 * 1024 * 1024,
    )
    .map_err(internal("actions.complete"))?;
    for log in &result.logs {
        spool
            .verify(&tenant, &project, log)
            .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    }
    store
        .complete_action(
            &tenant,
            &project,
            &id,
            &token,
            chrono::Utc::now().timestamp(),
            &result,
        )
        .map(Json)
        .map_err(|_| StatusCode::CONFLICT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeSet, sync::Arc};

    #[tokio::test]
    async fn completion_accepts_large_valid_manifests_and_bounds_oversized_requests() {
        let root = tempfile::tempdir().unwrap();
        let api = Api {
            preparation_token: None,
            database: root.path().join("releases.db"),
            artifact_spool: Some(root.path().join("artifacts")),
            scopes: Arc::new(BTreeSet::from([Scope {
                tenant_id: "tenant".into(),
                project_id: "project".into(),
            }])),
            publication_scopes: Arc::default(),
            enrollment_tenants: Arc::default(),
            token: Arc::new("isolated-action-http-fixture".into()),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, super::super::router(api))
                .await
                .unwrap()
        });
        let client = reqwest::Client::new();
        let action = serde_json::json!({"id":"a".repeat(64),"build_id":"b".repeat(64),"phase":"publication","artifacts":[],"attempt":1,"state":"succeeded","logs":[],"failure_code":null});
        let url = format!(
            "http://{address}/v1/managed/tenant/project/actions/{}/complete",
            "a".repeat(64)
        );
        for (padding, expected) in [
            (70_000, StatusCode::CONFLICT),
            (8 * 1024 * 1024, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let response = client
                .post(&url)
                .header("authorization", "Bearer isolated-action-http-fixture")
                .header("x-release-claim", "synthetic")
                .header("content-type", "application/json")
                .body(action.to_string() + &" ".repeat(padding))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_busy_database_answers_renew_with_503_and_a_dead_lease_stays_409() {
        let root = tempfile::tempdir().unwrap();
        let api = Api {
            preparation_token: None,
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::new(BTreeSet::from([Scope {
                tenant_id: "tenant".into(),
                project_id: "project".into(),
            }])),
            publication_scopes: Arc::default(),
            enrollment_tenants: Arc::default(),
            token: Arc::new("isolated-action-http-fixture".into()),
        };
        Store::open(&api.database).unwrap();
        let database = api.database.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, super::super::router(api))
                .await
                .unwrap()
        });
        let client = reqwest::Client::new();
        let renew = || {
            client
                .post(format!(
                    "http://{address}/v1/managed/tenant/project/actions/{}/renew",
                    "a".repeat(64)
                ))
                .header("authorization", "Bearer isolated-action-http-fixture")
                .json(&serde_json::json!({"token": "synthetic"}))
                .send()
        };
        let holder = rusqlite::Connection::open(&database).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert_eq!(
            renew().await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        holder.execute_batch("ROLLBACK").unwrap();
        assert_eq!(renew().await.unwrap().status(), StatusCode::CONFLICT);
        server.abort();
    }
}
