//! Walgit notifications wake canonical source reconciliation after committed ref updates.
use super::{Api, Scope, observer};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::post,
};
use hmac::{Hmac, Mac};
use releases::{source::Provider, store::Store};
use serde::Deserialize;
use sha2::Sha256;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

#[derive(Clone)]
struct Webhook {
    api: Api,
    secret: Option<Arc<String>>,
    wakes: Wakes,
}

/// Background reconciles started by notifications: one per project at a time.
/// A wake for a project that is already reconciling asks for one more pass
/// after it, so a change committed during a pass is never missed.
#[derive(Clone, Default)]
struct Wakes(Arc<Mutex<BTreeMap<Scope, bool>>>);

impl Wakes {
    /// Start a reconcile of `scope`, or ask the running one for another pass.
    fn wake(&self, api: &Api, scope: Scope) {
        {
            let mut running = self.0.lock().unwrap_or_else(|poison| poison.into_inner());
            if let Some(again) = running.get_mut(&scope) {
                *again = true;
                return;
            }
            running.insert(scope.clone(), false);
        }
        let (wakes, api) = (self.clone(), api.clone());
        tokio::spawn(async move {
            loop {
                if let Err(reason) = observer::once(&api, &scope).await {
                    eprintln!(
                        "managed source reconciliation failed for {}/{} after a source event; \
                         the observer retries it: {reason}",
                        scope.tenant_id, scope.project_id
                    );
                }
                let mut running = wakes.0.lock().unwrap_or_else(|poison| poison.into_inner());
                match running.get_mut(&scope) {
                    Some(again) if *again => *again = false,
                    _ => {
                        running.remove(&scope);
                        return;
                    }
                }
            }
        });
    }

    #[cfg(test)]
    fn idle(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_empty()
    }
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
    routes(api, secret, Wakes::default())
}

fn routes(api: Api, secret: Option<String>, wakes: Wakes) -> Router {
    Router::new()
        .route("/v1/source/events", post(receive))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .with_state(Webhook {
            api,
            secret: secret.map(Arc::new),
            wakes,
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
) -> Result<(StatusCode, Json<serde_json::Value>), StatusCode> {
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
    // uses the existing admission and build-identity checks. It runs after the
    // acknowledgement: Walgit's sink waits 10 seconds, and a repository with
    // many projects takes longer than that to reconcile. A timed-out delivery
    // is redelivered without end and later dropped from the bridge, so a slow
    // reconcile must not hold the response. A failed pass is logged and the
    // 30-second observer retries it.
    let count = scopes.len();
    for scope in scopes {
        webhook.wakes.wake(&webhook.api, scope);
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({"scheduled_projects": count})),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    mod http_git {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/http_git.rs"
        ));
    }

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

    #[tokio::test]
    async fn signed_delivery_reads_canonical_main_and_deduplicates() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let result = Command::new("git")
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.test",
                ])
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            String::from_utf8(result.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "--quiet", "-b", "main"]);
        std::fs::write(
            repo.join("release.json"),
            r#"{"schema_version":1,"module":".","build":"build","checks":{}}"#,
        )
        .unwrap();
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "initial source"]);
        let first = git(&["rev-parse", "HEAD"]);
        let source = http_git::GitHttp::new(&repo);
        let api = Api {
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::new(BTreeSet::from([Scope {
                tenant_id: "tenant".into(),
                project_id: "project".into(),
            }])),
            publication_scopes: Arc::default(),
            enrollment_tenants: Arc::default(),
            token: Arc::new("unused".into()),
            preparation_token: None,
        };
        let store = Store::open(&api.database).unwrap();
        let project = serde_json::from_value(serde_json::json!({
            "source": {"provider":"our_git", "tenant_id":"tenant", "project_id":"project",
                "repository_id":"repository", "remote":source.url.replace("/repo.git", "/team/repo.git"),
                "branch":"main", "credential_env":null},
            "mode":"build_only", "revision":1, "recipe":"release.json",
            "platform":"linux/amd64", "required_checks":[]
        })).unwrap();
        store.configure_project(&project).unwrap();
        let secret = "fixture-webhook-key".repeat(3);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1/source/events", listener.local_addr().unwrap());
        let wakes = Wakes::default();
        let app = routes(api, Some(secret.clone()), wakes.clone());
        let settled = || async {
            for _ in 0..500 {
                if wakes.idle() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            panic!("background reconcile did not finish");
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let body = serde_json::json!([{"action":"update", "ref_type":"branch",
            "ref_name":"refs/heads/main", "repo":"team/repo", "new":"untrusted-hint",
            "_walgit":{"schema_version":1,"seq":"7"}}])
        .to_string();
        let client = reqwest::Client::new();
        assert_eq!(
            client
                .post(&endpoint)
                .body(body.clone())
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(
            store
                .recent_builds("tenant", "project", 10)
                .unwrap()
                .is_empty()
        );
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body.as_bytes());
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        let deliveries = (0..4).map(|_| {
            client
                .post(&endpoint)
                .header("x-walgit-signature", &signature)
                .body(body.clone())
                .send()
        });
        for response in futures_util::future::join_all(deliveries).await {
            assert_eq!(response.unwrap().status(), StatusCode::ACCEPTED);
        }
        settled().await;
        let builds = store.recent_builds("tenant", "project", 10).unwrap();
        assert_eq!(builds.len(), 1);
        assert_eq!(builds[0].source.commit_sha, first);
        std::fs::write(repo.join("changed.txt"), "new canonical source").unwrap();
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "new source"]);
        let latest = git(&["rev-parse", "HEAD"]);
        let response = client
            .post(&endpoint)
            .header("x-walgit-signature", &signature)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        settled().await;
        let builds = store.recent_builds("tenant", "project", 10).unwrap();
        assert_eq!(builds.len(), 2);
        assert_eq!(builds[0].source.commit_sha, latest);
        server.abort();
    }

    /// Walgit's sink gives up after 10 seconds and redelivers the same range
    /// until it is dropped. A source that does not answer must not hold the
    /// acknowledgement.
    #[tokio::test]
    async fn slow_reconciles_do_not_hold_the_acknowledgement() {
        let root = tempfile::tempdir().unwrap();
        // Accepts connections into its backlog and never answers.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let remote = format!("http://{}/team/repo.git", silent.local_addr().unwrap());
        let api = Api {
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::new(BTreeSet::from([Scope {
                tenant_id: "tenant".into(),
                project_id: "project".into(),
            }])),
            publication_scopes: Arc::default(),
            enrollment_tenants: Arc::default(),
            token: Arc::new("unused".into()),
            preparation_token: None,
        };
        let store = Store::open(&api.database).unwrap();
        let project = serde_json::from_value(serde_json::json!({
            "source": {"provider":"our_git", "tenant_id":"tenant", "project_id":"project",
                "repository_id":"repository", "remote":remote, "branch":"main",
                "credential_env":null},
            "mode":"build_only", "revision":1, "recipe":"release.json",
            "platform":"linux/amd64", "required_checks":[]
        }))
        .unwrap();
        store.configure_project(&project).unwrap();
        let secret = "fixture-webhook-key".repeat(3);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/v1/source/events", listener.local_addr().unwrap());
        let wakes = Wakes::default();
        let app = routes(api, Some(secret.clone()), wakes.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let body = serde_json::json!([{"action":"update", "ref_type":"branch",
            "ref_name":"refs/heads/main", "repo":"team/repo",
            "_walgit":{"schema_version":1,"seq":"7"}}])
        .to_string();
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body.as_bytes());
        let signature = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .unwrap();
        for _ in 0..2 {
            let response = client
                .post(&endpoint)
                .header("x-walgit-signature", &signature)
                .body(body.clone())
                .send()
                .await
                .expect("the acknowledgement does not wait for the reconcile");
            assert_eq!(response.status(), StatusCode::ACCEPTED);
        }
        assert!(
            !wakes.idle(),
            "the reconcile runs after the acknowledgement"
        );
        // Closing the silent source fails the pending read, which ends the pass.
        drop(silent);
        for _ in 0..1500 {
            if wakes.idle() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            wakes.idle(),
            "the background reconcile ends once the source fails"
        );
        server.abort();
    }
}
