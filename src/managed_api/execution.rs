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
    broker_get(&base, tenant, project, "execution", token, 131_072)
}

/// One read of the owning Studio's managed-releases `action` for this scope, through the
/// source broker at `base` with the given credential, as JSON of at most `limit` bytes.
pub(super) fn broker_get(
    base: &str,
    tenant: &str,
    project: &str,
    action: &str,
    token: &str,
    limit: usize,
) -> Result<serde_json::Value, StatusCode> {
    let response = broker_request(base, tenant, project, action, token, reqwest::Method::GET)?
        .send()
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    broker_json(response, limit)
}

pub(super) fn broker_request(
    base: &str,
    tenant: &str,
    project: &str,
    action: &str,
    token: &str,
    method: reqwest::Method,
) -> Result<reqwest::blocking::RequestBuilder, StatusCode> {
    let mut url = url::Url::parse(base).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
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
        .extend([tenant, project, action]);
    Ok(reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .request(method, url)
        .bearer_auth(token))
}

pub(super) fn broker_json(
    response: reqwest::blocking::Response,
    limit: usize,
) -> Result<serde_json::Value, StatusCode> {
    if !response.status().is_success() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let mut bytes = Vec::new();
    response
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if bytes.len() > limit {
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
    selected_capacity(headers, &selected, platform, false)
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

pub(super) fn selected_capacity(
    headers: &HeaderMap,
    selected: &serde_json::Value,
    platform: &str,
    resuming: bool,
) -> Result<Option<releases::managed::ExecutionCapacity>, StatusCode> {
    let supplied = headers
        .get("x-release-execution")
        .and_then(|v| v.to_str().ok());
    if headers.get_all("x-release-execution").iter().count() != usize::from(supplied.is_some()) {
        return Err(StatusCode::CONFLICT);
    }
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
    let mut matching = candidates.iter().copied().filter(|candidate| {
        candidate
            .get("binding")
            .and_then(|v| v.as_str())
            .is_some_and(|binding| Some(binding) == supplied)
    });
    let candidate = matching.next().ok_or(StatusCode::CONFLICT)?;
    if matching.next().is_some() || !compatible(candidate, platform) {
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
    if candidate["transport"] == "registered_runner" {
        let free = candidate["free_slots"]
            .as_u64()
            .filter(|v| *v <= u64::from(concurrency))
            .ok_or(StatusCode::BAD_GATEWAY)?;
        if !resuming && free == 0 {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
    }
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
    // The runner namespace cannot be interpreted as a tunnel, even if a
    // malformed broker entry also advertises a native port.
    if candidate["transport"] == "registered_runner"
        || candidate.get("runner_id").is_some()
        || ["binding", "capacity_key"].iter().any(|field| {
            candidate[*field]
                .as_str()
                .is_some_and(|v| v.starts_with("runner:"))
        })
    {
        return super::runner::compatible(candidate, platform);
    }
    let platform_supported = candidate.get("platforms").map_or(
        platform == "linux/amd64" || platform == "darwin/arm64",
        |platforms| {
            platforms
                .as_array()
                .is_some_and(|values| values.iter().any(|value| value.as_str() == Some(platform)))
        },
    );
    if !platform_supported {
        return false;
    }
    match candidate.get("transport").and_then(|value| value.as_str()) {
        Some("build_access") => valid_build_access(candidate, platform),
        None | Some("tailcat") => {
            let endpoint = if platform.starts_with("darwin/") {
                "native"
            } else {
                "dagger"
            };
            candidate
                .get(endpoint)
                .and_then(|value| value.get("port"))
                .and_then(|port| port.as_u64())
                .is_some_and(|port| (1..=65535).contains(&port))
        }
        Some(_) => false,
    }
}

fn valid_build_access(candidate: &serde_json::Value, platform: &str) -> bool {
    if !matches!(platform, "linux/amd64" | "linux/arm64") {
        return false;
    }
    let Some(access) = candidate.get("build_access").and_then(|v| v.as_object()) else {
        return false;
    };
    let Some(raw_url) = access.get("url").and_then(|v| v.as_str()) else {
        return false;
    };
    let Ok(url) = url::Url::parse(raw_url) else {
        return false;
    };
    let allowed_origin = url.scheme() == "https"
        || (url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")));
    if !allowed_origin
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || !matches!(url.path(), "" | "/")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    let audience_ok = access
        .get("audience")
        .and_then(|v| v.as_str())
        .is_some_and(|aud| {
            !aud.is_empty() && aud.len() <= 128 && !aud.chars().any(char::is_control)
        });
    let port_ok = candidate.get("dagger").is_none_or(|dagger| {
        dagger
            .get("port")
            .and_then(|port| port.as_u64())
            .is_some_and(|port| (1..=65535).contains(&port))
    });
    audience_ok && port_ok
}

pub(super) fn broker_token<'a>(api: &'a Api, headers: &HeaderMap) -> &'a str {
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
    fn selected_capacity(
        headers: &HeaderMap,
        selected: &serde_json::Value,
        platform: &str,
    ) -> Result<Option<releases::managed::ExecutionCapacity>, StatusCode> {
        super::selected_capacity(headers, selected, platform, false)
    }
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

    #[test]
    fn build_access_candidate_validates_transport_and_platform() {
        let connection = serde_json::json!({"connections":[
            {
                "binding": "hosted-dagger-builds:tenant-1:1",
                "capacity_key": "hosted-dagger-builds:hash-1",
                "concurrency": 4,
                "platforms": ["linux/amd64"],
                "transport": "build_access",
                "build_access": {
                    "url": "https://build-access.internal.tryhamster.io",
                    "audience": "build-access",
                    "tier": "standard"
                },
                "dagger": {"port": 1234}
            },
            {
                "binding": "hosted-bad-scheme",
                "platforms": ["linux/amd64"],
                "transport": "build_access",
                "build_access": {
                    "url": "http://build-access.internal.tryhamster.io",
                    "audience": "build-access"
                }
            },
            {
                "binding": "hosted-bad-path",
                "platforms": ["linux/amd64"],
                "transport": "build_access",
                "build_access": {
                    "url": "https://build-access.internal.tryhamster.io/v1",
                    "audience": "build-access"
                }
            },
            {
                "binding": "hosted-darwin",
                "platforms": ["darwin/arm64"],
                "transport": "build_access",
                "build_access": {
                    "url": "https://build-access.internal.tryhamster.io",
                    "audience": "build-access"
                }
            },
            {
                "binding": "unknown-transport",
                "platforms": ["linux/amd64"],
                "transport": "wireguard",
                "dagger": {"port": 1234}
            }
        ]});

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-release-execution",
            "hosted-dagger-builds:tenant-1:1".parse().unwrap(),
        );
        let capacity = selected_capacity(&headers, &connection, "linux/amd64")
            .unwrap()
            .unwrap();
        assert_eq!(capacity.binding, "hosted-dagger-builds:tenant-1:1");
        assert_eq!(capacity.capacity_key, "hosted-dagger-builds:hash-1");
        assert_eq!(capacity.concurrency, 4);
        assert!(selected_capacity(&headers, &connection, "linux/arm64").is_err());

        for rejected in ["hosted-bad-scheme", "hosted-bad-path", "unknown-transport"] {
            headers.insert("x-release-execution", rejected.parse().unwrap());
            assert!(
                selected_capacity(&headers, &connection, "linux/amd64").is_err(),
                "{rejected}"
            );
        }
        headers.insert("x-release-execution", "hosted-darwin".parse().unwrap());
        assert!(selected_capacity(&headers, &connection, "darwin/arm64").is_err());
    }
}
