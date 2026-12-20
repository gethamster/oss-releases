//! A live build lease is required before the credential owner releases bytes.
use super::*;
use std::{collections::BTreeMap, io::Read, time::Duration};

pub(super) async fn resolve(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    api.authorize_build(&headers, &(tenant.clone(), project.clone()), &id)?;
    let claim = headers
        .get("x-release-claim")
        .and_then(|value| value.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?
        .to_owned();
    let values = tokio::task::spawn_blocking(move || {
        let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if !store
            .has_live_build_claim(
                &tenant,
                &project,
                &id,
                &claim,
                chrono::Utc::now().timestamp(),
            )
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            return Err(StatusCode::FORBIDDEN);
        }
        if store
            .execution_assignment("build", &id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .is_some_and(|a| a.registered_runner())
        {
            return Err(StatusCode::FORBIDDEN);
        }
        let build = store
            .find_build(&tenant, &project, &id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::NOT_FOUND)?;
        if !store
            .accepts_managed_build(&build)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            || build.state != releases::managed::State::Running
        {
            return Err(StatusCode::FORBIDDEN);
        }
        if build.configuration.secrets.is_empty() {
            return Ok(BTreeMap::new());
        }
        drop(store);
        request(&build, &api.token, None)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Ok(([("cache-control", "no-store")], Json(values)))
}

pub(super) fn request(
    build: &releases::managed::Build,
    token: &str,
    action: Option<&releases::managed::Action>,
) -> Result<BTreeMap<String, String>, StatusCode> {
    let base =
        std::env::var("RELEASES_SOURCE_BROKER_URL").map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut url = url::Url::parse(&base).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if !(url.scheme() == "https"
        || url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let bindings = action.and_then(|a| a.phase.bindings(build));
    let references = bindings
        .map(|b| &b.secrets)
        .unwrap_or(&build.configuration.secrets);
    let endpoint = if action.is_some() {
        "action-secrets"
    } else {
        "build-secrets"
    };
    url.path_segments_mut()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .pop_if_empty()
        .extend([&build.source.tenant_id, &build.source.project_id, endpoint]);
    let mut authorization = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    authorization.set_sensitive(true);
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(150))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let response = client
        .post(url)
        .header(reqwest::header::AUTHORIZATION, authorization)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(
            action
                .map(|a| serde_json::json!({"action_id":a.id}))
                .unwrap_or_else(|| serde_json::json!({"build_id":build.id}))
                .to_string(),
        )
        .send()
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if !response.status().is_success() {
        return Err(StatusCode::BAD_GATEWAY);
    }
    let mut bytes = Vec::new();
    response
        .take(512 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if bytes.len() > 512 * 1024 {
        return Err(StatusCode::BAD_GATEWAY);
    }
    let values: BTreeMap<String, String> =
        serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_GATEWAY)?;
    if values.keys().ne(references.keys())
        || values
            .values()
            .any(|value| value.is_empty() || value.contains('\0'))
        || values.values().map(String::len).sum::<usize>() > 65_536
    {
        return Err(StatusCode::BAD_GATEWAY);
    }
    Ok(values)
}
