//! Commit verified worker output under its original controller fence.
use super::Api;
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use releases::{
    managed::{ArtifactStore, Execution, Receipt},
    store::Store,
};

pub(super) async fn complete(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
    Json(execution): Json<Execution>,
) -> Result<Json<Receipt>, StatusCode> {
    api.authorize_build(&headers, &(tenant.clone(), project.clone()), &id)?;
    let token = headers
        .get("x-release-claim")
        .and_then(|h| h.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let token = uuid::Uuid::parse_str(token)
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .to_string();
    let root = api
        .artifact_spool
        .clone()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let receipt = tokio::task::spawn_blocking(move || {
        let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let spool = ArtifactStore::open(root, releases::managed::MAX_ARTIFACT_BYTES)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        store
            .finish_dispatched_execution(&tenant, &project, &id, &token, execution, &spool, || {
                super::runner::revalidate(
                    &api,
                    &store,
                    &headers,
                    &tenant,
                    &project,
                    &id,
                    Some(&token),
                )
                .map(|job| job.map(|j| j.binding))
                .map_err(|_| "runner authorization failed".into())
            })
            .map_err(|_| StatusCode::CONFLICT)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Ok(Json(receipt))
}
