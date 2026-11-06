//! Only the private trusted System service may request dependency preparation.
use super::Api;
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use releases::{
    managed::{Build, PreparationRequest, PreparationStatus},
    source::CredentialBroker,
    store::Store,
};

pub(super) async fn enqueue(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
    Json(input): Json<PreparationRequest>,
) -> Result<Json<Build>, StatusCode> {
    api.authorize(&headers, &scope)?;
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
        return Err(StatusCode::BAD_REQUEST);
    }
    tokio::task::spawn_blocking(move || {
        input.verify_source().map_err(|_| StatusCode::BAD_GATEWAY)?;
        Store::open(api.database)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .enqueue_preparation(&input)
            .map(Json)
            .map_err(|_| StatusCode::BAD_REQUEST)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
}

pub(super) async fn current(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
) -> Result<Json<Vec<PreparationStatus>>, StatusCode> {
    api.authorize(&headers, &scope)?;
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
}

pub(super) async fn remove(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
    axum::extract::Query(input): axum::extract::Query<Removal>,
) -> Result<StatusCode, StatusCode> {
    api.authorize(&headers, &scope)?;
    Store::open(api.database)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .remove_preparations(&scope.0, &scope.1, input.repository_id.as_deref())
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(StatusCode::NO_CONTENT)
}
