//! Private controller leases never enter the untrusted worker request.
use super::Api;
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use releases::store::Store;
use serde::Deserialize;
use uuid::Uuid;

fn duration() -> u32 {
    3600
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ClaimInput {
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

pub(super) async fn claim(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
    Json(input): Json<ClaimInput>,
) -> Result<Response, StatusCode> {
    let stored = match api.authorize_build(&headers, &(tenant.clone(), project.clone()), &id) {
        // The preparation service listed this build and its slot was then replaced
        // or retired, which removes a build that has no result. Like any build
        // that cannot be claimed, the answer is no claim, not an error.
        Err(StatusCode::NOT_FOUND) => false,
        authorized => authorized.map(|()| true)?,
    };
    if !(1..=3600).contains(&input.lease_seconds) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let operation = Uuid::parse_str(&input.operation_id).map_err(|_| StatusCode::BAD_REQUEST)?;
    let result = tokio::task::spawn_blocking(move || {
        if !stored {
            return Ok(None);
        }
        super::execution::authorize_claim(&api, &headers, &tenant, &project)?;
        let store = Store::open(api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        store
            .claim_build(
                &tenant,
                &project,
                &id,
                &format!("dispatch:{operation}"),
                chrono::Utc::now().timestamp(),
                i64::from(input.lease_seconds),
            )
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    let mut response = Json(result).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

pub(super) async fn renew(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
    Json(input): Json<RenewInput>,
) -> Result<StatusCode, StatusCode> {
    api.authorize_build(&headers, &(tenant.clone(), project.clone()), &id)?;
    if !(1..=3600).contains(&input.lease_seconds) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let token = Uuid::parse_str(&input.token)
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .to_string();
    let renewed = tokio::task::spawn_blocking(move || {
        let store = Store::open(api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        store
            .renew_build(
                &tenant,
                &project,
                &id,
                &token,
                chrono::Utc::now().timestamp(),
                i64::from(input.lease_seconds),
            )
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    if renewed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::CONFLICT)
    }
}
