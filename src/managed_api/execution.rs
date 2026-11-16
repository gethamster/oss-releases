//! Operator-selected execution is resolved independently of immutable build content.
use super::*;
use std::io::Read;

pub(super) fn resolve(
    tenant: &str,
    project: &str,
    token: &str,
) -> Result<serde_json::Value, StatusCode> {
    if std::env::var("RELEASES_BUILD_CONNECTIONS").as_deref() != Ok("true") {
        return Ok(serde_json::Value::Null);
    }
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
    url.path_segments_mut()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .pop_if_empty()
        .extend([tenant, project, "execution"]);
    let response = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .get(url)
        .bearer_auth(token)
        .send()
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if !response.status().is_success() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let mut bytes = Vec::new();
    response
        .take(131_073)
        .read_to_end(&mut bytes)
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if bytes.len() > 131_072 {
        return Err(StatusCode::BAD_GATEWAY);
    }
    serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_GATEWAY)
}

pub(super) fn authorize_claim(
    api: &Api,
    headers: &HeaderMap,
    tenant: &str,
    project: &str,
) -> Result<(), StatusCode> {
    let selected = resolve(tenant, project, broker_token(api, headers))?;
    check_binding(headers, &selected)
}

fn broker_token<'a>(api: &'a Api, headers: &HeaderMap) -> &'a str {
    if api.is_preparation_service(headers) {
        api.preparation_token
            .as_deref()
            .expect("verified preparation token")
    } else {
        &api.token
    }
}

fn check_binding(headers: &HeaderMap, selected: &serde_json::Value) -> Result<(), StatusCode> {
    let supplied = headers
        .get("x-release-execution")
        .and_then(|v| v.to_str().ok());
    match selected.get("binding").and_then(|v| v.as_str()) {
        Some(binding) if supplied == Some(binding) => Ok(()),
        None if selected.is_null() && supplied.is_none() => Ok(()),
        _ => Err(StatusCode::CONFLICT),
    }
}

pub(super) async fn connection(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project)): Path<(String, String)>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    api.authorize_preparation(&headers, &(tenant.clone(), project.clone()))?;
    let token = broker_token(&api, &headers).to_owned();
    let value = tokio::task::spawn_blocking(move || resolve(&tenant, &project, &token))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Ok(([("cache-control", "no-store")], Json(value)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_claim_cannot_take_selected_external_work() {
        let mut headers = HeaderMap::new();
        let connection = serde_json::json!({"binding":"selected:1:network:2"});
        assert!(check_binding(&headers, &serde_json::Value::Null).is_ok());
        assert_eq!(
            check_binding(&headers, &connection),
            Err(StatusCode::CONFLICT)
        );
        headers.insert(
            "x-release-execution",
            "selected:1:network:1".parse().unwrap(),
        );
        assert_eq!(
            check_binding(&headers, &connection),
            Err(StatusCode::CONFLICT)
        );
        headers.insert(
            "x-release-execution",
            "selected:1:network:2".parse().unwrap(),
        );
        assert!(check_binding(&headers, &connection).is_ok());
        assert_eq!(
            check_binding(&headers, &serde_json::Value::Null),
            Err(StatusCode::CONFLICT)
        );
    }
}
