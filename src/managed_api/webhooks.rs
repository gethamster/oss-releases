//! Walgit notifications wake canonical source reconciliation after committed ref updates.
use super::{Api, Scope, observer};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use futures_util::{StreamExt, stream};
use hmac::{Hmac, Mac};
use releases::{source::Provider, store::Store};
use serde::Deserialize;
use sha2::Sha256;
use std::{collections::BTreeSet, sync::Arc};

#[derive(Clone)]
struct Webhook {
    api: Api,
    secret: Option<Arc<String>>,
}

#[derive(Deserialize)]
struct RefEvent {
    action: String,
    ref_type: String,
    ref_name: String,
    repo: String,
    #[serde(rename = "_walgit")]
    metadata: Metadata,
}

#[derive(Deserialize)]
struct Metadata {
    schema_version: u32,
}

pub(super) fn router(api: Api, secret: Option<String>) -> Router {
    Router::new()
        .route("/v1/source/events", post(receive))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .with_state(Webhook {
            api,
            secret: secret.map(Arc::new),
        })
}

fn authenticate(secret: &str, headers: &HeaderMap, body: &[u8]) -> Result<(), StatusCode> {
    let signature = headers
        .get("x-walgit-signature")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("sha256="))
        .and_then(|value| hex::decode(value).ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).map_err(|_| StatusCode::UNAUTHORIZED)?;
    mac.update(body);
    mac.verify_slice(&signature)
        .map_err(|_| StatusCode::UNAUTHORIZED)
}

fn matches(remote: &str, branch: &str, refs: &BTreeSet<(String, String)>) -> bool {
    let Ok(url) = url::Url::parse(remote) else {
        return false;
    };
    let path = url.path().trim_end_matches('/').trim_end_matches(".git");
    refs.iter().any(|(repo, reference)| {
        path.ends_with(&format!("/{repo}")) && reference == &format!("refs/heads/{branch}")
    })
}

async fn receive(
    State(webhook): State<Webhook>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let secret = webhook
        .secret
        .as_deref()
        .filter(|secret| secret.len() >= 32)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    authenticate(secret, &headers, &body)?;
    let events: Vec<RefEvent> =
        serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if events
        .iter()
        .any(|event| event.metadata.schema_version != 1)
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let refs: BTreeSet<_> = events
        .into_iter()
        .filter(|event| {
            event.ref_type == "branch" && matches!(event.action.as_str(), "create" | "update")
        })
        .map(|event| (event.repo, event.ref_name))
        .collect();
    let store =
        Store::open(&webhook.api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut scopes = Vec::<Scope>::new();
    for scope in webhook.api.configured_scopes()? {
        let project = store
            .managed_project(&scope.tenant_id, &scope.project_id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if project.is_some_and(|project| {
            matches!(project.source.provider, Provider::OurGit)
                && matches(&project.source.remote, &project.source.branch, &refs)
        }) {
            scopes.push(scope);
        }
    }
    drop(store);
    // Events select work only. Reconciliation reads current canonical refs and
    // uses the existing admission and build-identity checks, including on retries.
    let count = scopes.len();
    let results = stream::iter(scopes)
        .map(|scope| {
            let api = webhook.api.clone();
            async move { observer::once(&api, &scope).await }
        })
        .buffer_unordered(4)
        .collect::<Vec<_>>()
        .await;
    if results.iter().any(Result::is_err) {
        return Err(StatusCode::BAD_GATEWAY);
    }
    Ok(Json(serde_json::json!({"reconciled_projects": count})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_bind_the_complete_body() {
        let secret = "test-key".repeat(8);
        let body = b"[]";
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-walgit-signature",
            format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
                .parse()
                .unwrap(),
        );
        assert!(authenticate(&secret, &headers, body).is_ok());
        assert!(authenticate(&secret, &headers, b"[{}]").is_err());
        assert!(authenticate("another-key", &headers, body).is_err());
        assert!(authenticate(&secret, &HeaderMap::new(), body).is_err());
    }

    #[test]
    fn notifications_select_only_the_configured_repository_and_branch() {
        let refs = BTreeSet::from([("team/app".into(), "refs/heads/main".into())]);
        assert!(matches(
            "https://git.example.test/git/team/app.git",
            "main",
            &refs
        ));
        assert!(!matches(
            "https://git.example.test/git/team/other.git",
            "main",
            &refs
        ));
        assert!(!matches(
            "https://git.example.test/git/team/app.git",
            "preview",
            &refs
        ));
        assert!(!matches(
            "https://git.example.test/git/anotherteam/app.git",
            "main",
            &refs
        ));
    }
}
