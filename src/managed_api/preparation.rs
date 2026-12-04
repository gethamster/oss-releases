//! Only the private trusted System service may request dependency preparation.
use super::Api;
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use releases::{
    managed::{Build, PreparationRequest, PreparationStatus},
    source::CredentialBroker,
    store::Store,
};

/// Largest body of a preparation request: the preparation and the source
/// identities around it. A larger body is refused with 413 before it is read.
pub(super) const MAX_REQUEST_BYTES: usize = 2 * releases::managed::MAX_PREPARATION_BYTES;

/// A store failure is never the caller's error: 503 while another writer holds
/// the database, 500 for anything else. The text is bounded and comes from
/// SQLite or record decoding, never from request headers.
fn store_failure(error: &(dyn std::error::Error + 'static)) -> StatusCode {
    let busy = matches!(
        error.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(failure, _)) if matches!(
            failure.code,
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
        )
    );
    eprintln!(
        "Releases preparation request was not stored: {}",
        bounded(error)
    );
    if busy {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// Bounded, single-line text of an error for a log line or a response body.
/// Source errors are fixed reasons, broker statuses and request paths; none
/// carries a credential or a URL query.
fn bounded(error: &(dyn std::error::Error + 'static)) -> String {
    error
        .to_string()
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect()
}

/// A request that is not taken: a bare status, or a source that could not be
/// verified now, which carries a JSON body naming why.
pub(super) enum Refusal {
    Status(StatusCode),
    Source(serde_json::Value),
}

impl From<StatusCode> for Refusal {
    fn from(status: StatusCode) -> Self {
        Self::Status(status)
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        match self {
            Self::Status(status) => status.into_response(),
            Self::Source(body) => (StatusCode::BAD_GATEWAY, Json(body)).into_response(),
        }
    }
}

/// The branch tip could not be read now. The reason is logged and returned,
/// so an operator can tell an unrouted broker scope from a moved branch.
fn source_failure(scope: &(String, String), error: &(dyn std::error::Error + 'static)) -> Refusal {
    let reason = bounded(error);
    eprintln!(
        "Releases preparation for {}/{} could not verify its source: {reason}",
        scope.0, scope.1
    );
    let broker_status = error
        .downcast_ref::<releases::source::BrokerFailure>()
        .and_then(|failure| failure.status);
    Refusal::Source(serde_json::json!({
        "error": "source_unverified",
        "message": "The branch tip could not be verified now: the source or its credential broker was not reachable, or the branch has moved. The same request can be sent again later.",
        "reason": reason,
        "broker_status": broker_status,
    }))
}

/// The status says whether the same request can be taken later.
/// Never as sent: 400 (scope or credential binding), 413 (body too large) and
/// 422 (unknown field, or a request that is not valid, decided before any
/// source is read). Later: 502 (a source or its credential was not reachable,
/// or the branch has moved, with a JSON body naming why), 503 (the store is
/// busy) and 500 (the store failed).
pub(super) async fn enqueue(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<Build>, Refusal> {
    api.authorize_preparation(&headers, &scope)?;
    let input: PreparationRequest =
        releases::managed::strict(body).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    if input.source.tenant_id != scope.0
        || input.source.project_id != scope.1
        || input.source.credential_env.is_some()
        || !matches!(
            input.source.credential_broker,
            Some(CredentialBroker::Studio)
        )
        || input
            .source_inputs
            .values()
            .any(|s| s.source.credential_env.is_some() || s.source.credential_broker.is_none())
    {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    tokio::task::spawn_blocking(move || {
        input
            .validate()
            .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
        input
            .verify_source()
            .map_err(|error| source_failure(&scope, error.as_ref()))?;
        Store::open(api.database)
            .and_then(|store| store.enqueue_preparation(&input))
            .map(Json)
            .map_err(|error| store_failure(error.as_ref()).into())
    })
    .await
    .map_err(|_| Refusal::from(StatusCode::INTERNAL_SERVER_ERROR))?
}

pub(super) async fn current(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
) -> Result<Json<Vec<PreparationStatus>>, StatusCode> {
    api.authorize_preparation(&headers, &scope)?;
    Store::open(api.database)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .current_preparations(&scope.0, &scope.1)
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Removal {
    repository_id: Option<String>,
    workspace: Option<String>,
    ecosystem: Option<String>,
    platform: Option<String>,
}

pub(super) async fn remove(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
    axum::extract::Query(input): axum::extract::Query<Removal>,
) -> Result<StatusCode, StatusCode> {
    api.authorize_preparation(&headers, &scope)?;
    let store = Store::open(api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match (
        &input.repository_id,
        &input.workspace,
        &input.ecosystem,
        &input.platform,
    ) {
        (Some(repository), Some(workspace), Some(ecosystem), Some(platform)) => store
            .remove_preparation_slot(
                &scope.0, &scope.1, repository, workspace, ecosystem, platform,
            ),
        (repository, None, None, None) => {
            store.remove_preparations(&scope.0, &scope.1, repository.as_deref())
        }
        _ => return Err(StatusCode::BAD_REQUEST),
    }
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    /// A valid request for a source that cannot be read here: the remote does
    /// not exist and no credential broker is configured.
    fn request(input_files: usize) -> serde_json::Value {
        let image = format!("registry.test/thread@sha256:{}", "d".repeat(64));
        let inputs: serde_json::Map<String, serde_json::Value> = (0..input_files)
            .map(|n| {
                (
                    format!("crates/member-{n:05}/Cargo.toml"),
                    json!("a".repeat(64)),
                )
            })
            .collect();
        json!({
            "source": {"provider":"our_git","tenant_id":"tenant","project_id":"project",
                "repository_id":"repo","remote":"/no-such-repository","branch":"main",
                "credential_env":null,"credential_broker":"studio"},
            "revision": {"schema_version":1,"tenant_id":"tenant","project_id":"project",
                "repository_id":"repo","branch_ref":"refs/heads/main",
                "commit_sha":"a".repeat(40),"tree_sha":"b".repeat(40)},
            "platform": "linux/amd64",
            "preparation": {"workspace":".","ecosystem":"rust","fingerprint":"c".repeat(64),
                "base_image":image,"implementation_sha256":"e".repeat(64),
                "selection":{"workspace":".","ecosystem":"rust","fingerprint":"c".repeat(64),
                    "inputs":inputs},
                "runtime":{"platform":"linux/amd64","base_image":image}},
        })
    }

    #[test]
    fn a_busy_store_is_unavailable_and_any_other_store_failure_is_internal() {
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("db");
        let writer = rusqlite::Connection::open(&database).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let reader = rusqlite::Connection::open(&database).unwrap();
        reader.busy_timeout(std::time::Duration::ZERO).unwrap();
        let busy: Box<dyn std::error::Error> =
            reader.execute_batch("BEGIN IMMEDIATE").unwrap_err().into();
        assert_eq!(
            store_failure(busy.as_ref()),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let missing: Box<dyn std::error::Error> = "preparation build missing".into();
        assert_eq!(
            store_failure(missing.as_ref()),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[tokio::test]
    async fn a_broker_refusal_is_returned_with_its_status_and_reason() {
        let failure = releases::source::BrokerFailure {
            status: Some(404),
            path: "/org-uuid/project-uuid/source-credential".into(),
            reason: "source credential broker denied this source",
        };
        let scope = ("org-uuid".to_owned(), "project-uuid".to_owned());
        let response = source_failure(&scope, &failure).into_response();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "source_unverified");
        assert_eq!(body["broker_status"], 404);
        assert_eq!(
            body["reason"],
            "source credential broker denied this source \
             (HTTP 404 from /org-uuid/project-uuid/source-credential)"
        );
    }

    #[tokio::test]
    async fn the_status_says_whether_the_same_request_can_be_taken_later() {
        let root = tempfile::tempdir().unwrap();
        let token = "p".repeat(40);
        let api = Api {
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::default(),
            publication_scopes: Arc::default(),
            enrollment_tenants: Arc::default(),
            token: Arc::new("a".repeat(40)),
            preparation_token: Some(Arc::new(token.clone())),
        };
        Store::open(&api.database).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/managed/tenant/project/preparations",
            listener.local_addr().unwrap()
        );
        let app = super::super::router(api.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        let post = |body: serde_json::Value| {
            let request = client
                .post(&url)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(body.to_string());
            async move { request.send().await.unwrap().status() }
        };

        // The size of a real Rust workspace, above the old 64 KiB body limit and
        // the old 48 KiB preparation limit: taken as far as the source read.
        let workspace = request(900);
        assert!(workspace.to_string().len() > 80 * 1024);
        assert_eq!(post(workspace).await, StatusCode::BAD_GATEWAY);
        let refused = client
            .post(&url)
            .header("authorization", format!("Bearer {token}"))
            .json(&request(1))
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), StatusCode::BAD_GATEWAY);
        let refused: serde_json::Value = refused.json().await.unwrap();
        assert_eq!(refused["error"], "source_unverified");
        assert!(!refused["reason"].as_str().unwrap().is_empty());
        assert!(!refused.to_string().contains(&token));

        // Never taken as sent. The source is the same unreadable one, so each
        // of these was decided before any source was read.
        let mut too_large = request(3000);
        assert!(too_large.to_string().len() < MAX_REQUEST_BYTES);
        assert_eq!(
            post(too_large.clone()).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        too_large["preparation"]["selection"]["inputs"]["pad"] =
            json!("p".repeat(MAX_REQUEST_BYTES));
        assert_eq!(post(too_large).await, StatusCode::PAYLOAD_TOO_LARGE);
        let mut platform = request(1);
        platform["platform"] = json!("linux/arm64");
        assert_eq!(post(platform).await, StatusCode::UNPROCESSABLE_ENTITY);
        let mut revision = request(1);
        revision["revision"]["repository_id"] = json!("other");
        assert_eq!(post(revision).await, StatusCode::UNPROCESSABLE_ENTITY);
        let mut unknown = request(1);
        unknown["added_later"] = json!(true);
        assert_eq!(post(unknown).await, StatusCode::UNPROCESSABLE_ENTITY);
        let mut inline = request(1);
        inline["source"]["credential_broker"] = json!(null);
        assert_eq!(post(inline).await, StatusCode::BAD_REQUEST);
        let mut foreign = request(1);
        foreign["source"]["project_id"] = json!("other");
        assert_eq!(post(foreign).await, StatusCode::BAD_REQUEST);

        assert_eq!(
            client
                .post(&url)
                .json(&request(1))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let store = Store::open(&api.database).unwrap();
        assert!(
            store
                .current_preparations("tenant", "project")
                .unwrap()
                .is_empty(),
            "no refused request reached the store"
        );

        // A controller that claims a build Releases removed after listing it
        // gets no claim, as for any build that cannot be claimed.
        let claim = client
            .post(url.replace("preparations", &format!("builds/{}/claim", "b".repeat(64))))
            .header("authorization", format!("Bearer {token}"))
            .json(&json!({"operation_id": uuid::Uuid::new_v4().to_string()}))
            .send()
            .await
            .unwrap();
        assert_eq!(claim.status(), StatusCode::OK);
        assert_eq!(claim.text().await.unwrap(), "null");
        server.abort();
    }
}
