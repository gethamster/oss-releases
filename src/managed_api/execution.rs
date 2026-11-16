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
    platform: &str,
) -> Result<Option<releases::managed::ExecutionCapacity>, StatusCode> {
    let selected = resolve(tenant, project, broker_token(api, headers))?;
    selected_capacity(headers, &selected, platform)
}

pub(super) fn matches_assignment(
    headers: &HeaderMap,
    assignment: Option<&releases::managed::ExecutionAssignment>,
) -> bool {
    let supplied = headers
        .get("x-release-execution")
        .and_then(|v| v.to_str().ok());
    supplied == assignment.map(|a| a.binding.as_str())
}

fn selected_capacity(
    headers: &HeaderMap,
    selected: &serde_json::Value,
    platform: &str,
) -> Result<Option<releases::managed::ExecutionCapacity>, StatusCode> {
    let supplied = headers
        .get("x-release-execution")
        .and_then(|v| v.to_str().ok());
    if selected.is_null() && supplied.is_none() {
        return Ok(None);
    }
    let candidates: Vec<&serde_json::Value> = match selected.get("connections") {
        Some(value) => value
            .as_array()
            .ok_or(StatusCode::BAD_GATEWAY)?
            .iter()
            .collect(),
        None => vec![selected],
    };
    let candidate = candidates
        .iter()
        .copied()
        .find(|candidate| {
            candidate
                .get("binding")
                .and_then(|v| v.as_str())
                .is_some_and(|binding| Some(binding) == supplied)
        })
        .ok_or(StatusCode::CONFLICT)?;
    if !compatible(candidate, platform) {
        return Err(StatusCode::CONFLICT);
    }
    let binding = candidate["binding"]
        .as_str()
        .ok_or(StatusCode::BAD_GATEWAY)?;
    let key = candidate
        .get("capacity_key")
        .and_then(|v| v.as_str())
        .unwrap_or(binding);
    let concurrency = match candidate.get("concurrency") {
        None => 1,
        Some(value) => value
            .as_u64()
            .filter(|value| (1..=32).contains(value))
            .ok_or(StatusCode::BAD_GATEWAY)? as u32,
    };
    let concurrency = candidates
        .iter()
        .filter(|other| other.get("capacity_key").and_then(|value| value.as_str()) == Some(key))
        .try_fold(concurrency, |limit, other| {
            let slots = other
                .get("concurrency")
                .map_or(Some(1), |value| value.as_u64())
                .filter(|value| (1..=32).contains(value))
                .ok_or(StatusCode::BAD_GATEWAY)?;
            Ok::<_, StatusCode>(limit.min(slots as u32))
        })?;
    if [binding, key]
        .iter()
        .any(|value| value.is_empty() || value.len() > 1024 || value.chars().any(char::is_control))
    {
        return Err(StatusCode::BAD_GATEWAY);
    }
    Ok(Some(releases::managed::ExecutionCapacity {
        binding: binding.into(),
        capacity_key: key.into(),
        concurrency,
    }))
}

fn compatible(candidate: &serde_json::Value, platform: &str) -> bool {
    let platform_supported = candidate.get("platforms").map_or(
        platform == "linux/amd64" || platform == "darwin/arm64",
        |platforms| {
            platforms
                .as_array()
                .is_some_and(|values| values.iter().any(|value| value.as_str() == Some(platform)))
        },
    );
    let endpoint = if platform.starts_with("darwin/") {
        "native"
    } else {
        "dagger"
    };
    platform_supported
        && candidate
            .get(endpoint)
            .and_then(|value| value.get("port"))
            .and_then(|port| port.as_u64())
            .is_some_and(|port| (1..=65535).contains(&port))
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
    fn selection_requires_membership_and_compatible_runtime() {
        let mut headers = HeaderMap::new();
        let connection = serde_json::json!({"connections":[
            {"binding":"linux","capacity_key":"host","platforms":["linux/amd64"],"dagger":{"port":2345}},
            {"binding":"mac","capacity_key":"mac","platforms":["darwin/arm64"],"native":{"port":22}}
        ]});
        assert!(
            selected_capacity(&headers, &serde_json::Value::Null, "linux/amd64")
                .unwrap()
                .is_none()
        );
        assert!(selected_capacity(&headers, &connection, "linux/amd64").is_err());
        headers.insert("x-release-execution", "linux".parse().unwrap());
        let capacity = selected_capacity(&headers, &connection, "linux/amd64")
            .unwrap()
            .unwrap();
        assert_eq!(capacity.capacity_key, "host");
        assert_eq!(capacity.concurrency, 1);
        assert!(selected_capacity(&headers, &connection, "darwin/arm64").is_err());
        headers.insert("x-release-execution", "mac".parse().unwrap());
        assert!(selected_capacity(&headers, &connection, "darwin/arm64").is_ok());
        assert!(
            selected_capacity(
                &headers,
                &serde_json::json!({"connections":[]}),
                "darwin/arm64"
            )
            .is_err()
        );
    }
}
