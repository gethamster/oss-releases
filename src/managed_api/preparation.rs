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
    Json(body): Json<serde_json::Value>,
) -> Result<Json<Build>, StatusCode> {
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
