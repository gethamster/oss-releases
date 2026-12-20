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
        let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let worker = format!("dispatch:{operation}");
        let now = chrono::Utc::now().timestamp();
        if let Some(claim) = store
            .recover_build_claim(&tenant, &project, &id, &worker, now)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            && (claim.execution.is_some()
                || super::execution::matches_assignment(&headers, claim.execution.as_ref()))
        {
            if !super::execution::matches_assignment(&headers, claim.execution.as_ref()) {
                return Err(StatusCode::CONFLICT);
            }
            if claim
                .execution
                .as_ref()
                .is_some_and(|a| a.registered_runner())
            {
                super::runner::revalidate(
                    &api,
                    &store,
                    &headers,
                    &tenant,
                    &project,
                    &id,
                    Some(&claim.token),
                )?;
            }
            return Ok(Some(claim));
        }
        // A pre-allocation lease has no provider identity. Authorize and
        // reserve its selected provider below without rotating its token.
        let Some(build) = store
            .find_build(&tenant, &project, &id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        else {
            return Ok(None);
        };
        if headers
            .get("x-release-execution")
            .is_some_and(|v| v.as_bytes().starts_with(b"runner:"))
        {
            super::runner::authorize_sources(&api, &store, &build)?;
        }
        let execution = match super::execution::authorize_claim(
            &api,
            &headers,
            &tenant,
            &project,
            &build.configuration.platform,
        ) {
            Err(StatusCode::TOO_MANY_REQUESTS) => return Ok(None),
            result => result?,
        };
        store
            .claim_build_with_execution(
                &tenant,
                &project,
                &id,
                &worker,
                chrono::Utc::now().timestamp(),
                i64::from(input.lease_seconds),
                execution.as_ref(),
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
        let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let job = super::runner::revalidate(
            &api,
            &store,
            &headers,
            &tenant,
            &project,
            &id,
            Some(&token),
        )?;
        store
            .renew_dispatched_build(
                &tenant,
                &project,
                &id,
                &token,
                chrono::Utc::now().timestamp(),
                i64::from(input.lease_seconds),
                job.as_ref().map(|j| j.binding.as_str()),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeSet, sync::Arc};

    #[tokio::test]
    async fn replay_recovers_the_original_assignment_without_resolving_connections() {
        let root = tempfile::tempdir().unwrap();
        let api = Api {
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::new(BTreeSet::from([super::super::Scope {
                tenant_id: "tenant".into(),
                project_id: "project".into(),
            }])),
            publication_scopes: Arc::default(),
            enrollment_tenants: Arc::default(),
            token: Arc::new("isolated-claim-test".into()),
            preparation_token: None,
        };
        let store = Store::open(&api.database).unwrap();
        let source = releases::source::MergedRevision {
            schema_version: 1,
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            repository_id: "repo".into(),
            branch_ref: "refs/heads/main".into(),
            commit_sha: "a".repeat(40),
            tree_sha: "b".repeat(40),
        };
        let config=serde_json::from_value(serde_json::json!({"mode":"build_only","revision":1,"repository_id":"repo","branch":"main","recipe":"recipe.json","recipe_sha256":"c".repeat(64),"platform":"linux/amd64","required_checks":[]})).unwrap();
        let source_id = store.record_source(&source).unwrap();
        let build = store
            .enqueue_build("tenant", "project", &source_id, config)
            .unwrap();
        let operation = Uuid::new_v4();
        let expected = store
            .claim_build_with_execution(
                "tenant",
                "project",
                &build.id,
                &format!("dispatch:{operation}"),
                chrono::Utc::now().timestamp(),
                60,
                Some(&releases::managed::ExecutionCapacity {
                    binding: "removed-provider".into(),
                    capacity_key: "host".into(),
                    concurrency: 1,
                }),
            )
            .unwrap()
            .unwrap();
        drop(store);
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            "Bearer isolated-claim-test".parse().unwrap(),
        );
        headers.insert("x-release-execution", "removed-provider".parse().unwrap());
        let response = claim(
            State(api.clone()),
            headers.clone(),
            Path(("tenant".into(), "project".into(), build.id.clone())),
            Json(ClaimInput {
                operation_id: operation.to_string(),
                lease_seconds: 3600,
            }),
        )
        .await
        .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let actual: releases::managed::Claim = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(actual.token, expected.token);
        assert_eq!(actual.execution, expected.execution);
        assert_eq!(actual.expires_at, expected.expires_at);
        headers.insert("x-release-execution", "different-provider".parse().unwrap());
        let result = claim(
            State(api),
            headers,
            Path(("tenant".into(), "project".into(), build.id)),
            Json(ClaimInput {
                operation_id: operation.to_string(),
                lease_seconds: 60,
            }),
        )
        .await;
        assert_eq!(result.unwrap_err(), StatusCode::CONFLICT);
    }
}
