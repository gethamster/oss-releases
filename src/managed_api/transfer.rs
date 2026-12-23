//! Scoped remote build access. Git stays read-only and storage grants name one object.
use super::*;
use axum::{
    body::{Body, Bytes},
    extract::OriginalUri,
    http::Method,
    response::Response,
};
use hmac::{Hmac, Mac};
use releases::managed::{Artifact, ArtifactStore, BuildTransfer, GitSource, S3Destination};
use releases::managed::{FetchError, FetchReport};
use request_log::TransferLog;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, time::Duration};

mod request_log;

/// A storage read that delivers no bytes for this long is started again.
const STORAGE_STALL: Duration = Duration::from_secs(15);
/// Reading an upload back must end well inside the edge's cut of a waiting
/// request (Cloudflare answers 524 after 100 seconds), leaving time to retain
/// the bytes and reply. A stall past it answers 503, which the build retries.
const STORAGE_BUDGET: Duration = Duration::from_secs(60);
/// The JSON artifact identity these endpoints take.
const ARTIFACT_REQUEST_BYTES: usize = 64 * 1024;

pub(super) fn capability(api: &Api, tenant: &str, project: &str, id: &str, claim: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(api.token.as_bytes()).expect("HMAC key");
    mac.update(
        &serde_json::to_vec(&("build-transfer-v1", tenant, project, id, claim)).expect("scope"),
    );
    hex::encode(mac.finalize().into_bytes())
}

fn authorize(
    api: &Api,
    headers: &HeaderMap,
    tenant: &str,
    project: &str,
    id: &str,
) -> Result<Store, StatusCode> {
    let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let claim = store
        .transfer_claim(tenant, project, id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::CONFLICT)?;
    if !crate::authorized(headers, &capability(api, tenant, project, id, &claim)) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let build = resource_build(&store, tenant, project, id)?;
    if !store
        .accepts_managed_build(&build)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        return Err(StatusCode::CONFLICT);
    }
    if let Some(action) = store
        .find_action(tenant, project, id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        if !store
            .has_live_action_claim(tenant, project, id, &claim, chrono::Utc::now().timestamp())
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            || action.state != releases::managed::ActionState::Running
        {
            return Err(StatusCode::CONFLICT);
        }
    } else if build.state != releases::managed::State::Running {
        return Err(StatusCode::CONFLICT);
    }
    Ok(store)
}

fn resource_build(
    store: &Store,
    tenant: &str,
    project: &str,
    id: &str,
) -> Result<releases::managed::Build, StatusCode> {
    if let Some(build) = store
        .find_build(tenant, project, id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        return Ok(build);
    }
    let action = store
        .find_action(tenant, project, id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    store
        .find_build(tenant, project, &action.build_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)
}

fn storage() -> Result<releases::managed::S3Publisher, StatusCode> {
    let configuration =
        std::env::var("RELEASES_BUILD_STORAGE").map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let destination: S3Destination =
        serde_json::from_str(&configuration).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    destination
        .connect()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
}

fn object_key(
    tenant: &str,
    project: &str,
    id: &str,
    artifact: &Artifact,
) -> Result<String, StatusCode> {
    if artifact.size > releases::managed::MAX_ARTIFACT_BYTES || !artifact.digest.valid() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let scope = hex::encode(Sha256::digest(
        serde_json::to_vec(&(tenant, project)).map_err(|_| StatusCode::BAD_REQUEST)?,
    ));
    Ok(format!(
        "build-transfers/{scope}/{id}/{}",
        artifact.digest.hex()
    ))
}

pub(super) async fn access(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    let mut log = TransferLog::start("access", &headers, &tenant, &project, &id);
    let result = grant(api, &headers, tenant, project, id, &mut log).await;
    log.finish(result, StatusCode::OK)
        .map(|response| ([("cache-control", "no-store")], Json(response)))
}

async fn grant(
    api: Api,
    headers: &HeaderMap,
    tenant: String,
    project: String,
    id: String,
    log: &mut TransferLog,
) -> Result<BuildTransfer, StatusCode> {
    log.phase("auth");
    api.authorize(headers, &(tenant.clone(), project.clone()))?;
    let claim = headers
        .get("x-release-claim")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?
        .to_owned();
    let endpoint = std::env::var("RELEASES_BUILD_TRANSFER_URL")
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let parsed = url::Url::parse(&endpoint).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let storage_scope = (tenant.clone(), project.clone(), id.clone());
    let storage_root = api.artifact_spool.clone();
    let database = api.database.clone();
    log.phase("resolve");
    let mut response = tokio::task::spawn_blocking(move || {
        let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if store
            .transfer_claim(&tenant, &project, &id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .as_deref()
            != Some(&claim)
        {
            return Err(StatusCode::CONFLICT);
        }
        if store
            .execution_assignment("build", &id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .is_some_and(|a| a.registered_runner())
        {
            return Err(StatusCode::FORBIDDEN);
        }
        let build = resource_build(&store, &tenant, &project, &id)?;
        if !store
            .accepts_managed_build(&build)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            || build.configuration.preparation.is_some()
        {
            return Err(StatusCode::CONFLICT);
        }
        let mut sources = BTreeMap::new();
        for (name, revision) in std::iter::once(("source", &build.source)).chain(
            build
                .configuration
                .source_inputs
                .iter()
                .map(|(name, revision)| (name.as_str(), revision)),
        ) {
            let selected = store
                .managed_project(&revision.tenant_id, &revision.project_id)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                .ok_or(StatusCode::NOT_FOUND)?;
            if revision.tenant_id != tenant
                || !selected
                    .source
                    .permits_revision(&store, revision)
                    .map_err(|_| StatusCode::BAD_GATEWAY)?
            {
                return Err(StatusCode::FORBIDDEN);
            }
            sources.insert(
                name.to_owned(),
                GitSource {
                    remote: format!(
                        "{}/v1/managed/{tenant}/{project}/builds/{id}/transfer/git/{name}",
                        endpoint.trim_end_matches('/')
                    ),
                    revision: revision.clone(),
                    token: Some(capability(&api, &tenant, &project, &id, &claim)),
                },
            );
        }
        let token = capability(&api, &tenant, &project, &id, &claim);
        let base = format!(
            "{}/v1/managed/{tenant}/{project}/{}s/{id}/transfer",
            endpoint.trim_end_matches('/'),
            if store
                .find_action(&tenant, &project, &id)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                .is_some()
            {
                "action"
            } else {
                "build"
            }
        );
        for (name, source) in &mut sources {
            source.remote = format!("{base}/git/{name}");
        }
        Ok(BuildTransfer {
            sources,
            artifacts: BTreeMap::new(),
            endpoint: base,
            token,
        })
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    let (tenant, project, id) = storage_scope;
    let action = {
        let store = Store::open(database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        store
            .find_action(&tenant, &project, &id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    };
    if let Some(action) = action {
        log.phase("publish");
        log.detail("artifacts", action.artifacts.len());
        let root = storage_root.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        for artifact in action.artifacts {
            let runtime = tokio::runtime::Handle::current();
            let (tenant, project, root, upload_artifact) = (
                tenant.clone(),
                project.clone(),
                root.clone(),
                artifact.clone(),
            );
            let url = tokio::task::spawn_blocking(move || {
                let spool = ArtifactStore::open(root, releases::managed::MAX_ARTIFACT_BYTES)
                    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                let storage = storage()?;
                runtime.block_on(async {
                    let published = storage
                        .publish(&tenant, &project, &upload_artifact, &spool)
                        .await
                        .map_err(|_| StatusCode::BAD_GATEWAY)?;
                    storage
                        .download_url(&published.key)
                        .await
                        .map_err(|_| StatusCode::BAD_GATEWAY)
                })
            })
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
            response.artifacts.insert(
                artifact.name.clone(),
                releases::managed::RemoteArtifact { artifact, url },
            );
        }
    }
    Ok(response)
}

pub(super) async fn git(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id, name, path)): Path<(String, String, String, String, String)>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    body: Bytes,
) -> Result<Response, StatusCode> {
    let mut log = TransferLog::start("git", &headers, &tenant, &project, &id);
    log.detail("source", name.chars().take(128).collect::<String>());
    log.detail("path", path.chars().take(128).collect::<String>());
    log.detail("request_bytes", body.len());
    let request = GitRequest {
        name,
        path,
        uri,
        method,
        body,
    };
    let result = proxy_git(&api, &headers, &tenant, &project, &id, request, &mut log).await;
    log.finish(result, StatusCode::OK)
}

struct GitRequest {
    name: String,
    path: String,
    uri: axum::http::Uri,
    method: Method,
    body: Bytes,
}

async fn proxy_git(
    api: &Api,
    headers: &HeaderMap,
    tenant: &str,
    project: &str,
    id: &str,
    request: GitRequest,
    log: &mut TransferLog,
) -> Result<Response, StatusCode> {
    let GitRequest {
        name,
        path,
        uri,
        method,
        body,
    } = request;
    log.phase("auth");
    let store = authorize(api, headers, tenant, project, id)?;
    if !((method == Method::GET
        && path == "info/refs"
        && uri.query() == Some("service=git-upload-pack"))
        || (method == Method::POST && path == "git-upload-pack" && uri.query().is_none()))
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let build = resource_build(&store, tenant, project, id)?;
    let revision = if name == "source" {
        &build.source
    } else {
        build
            .configuration
            .source_inputs
            .get(&name)
            .ok_or(StatusCode::NOT_FOUND)?
    };
    let source = store
        .managed_project(&revision.tenant_id, &revision.project_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?
        .source;
    log.phase("credential");
    let credential = tokio::task::spawn_blocking({
        let source = source.clone();
        move || {
            source
                .build_credential()
                .map_err(|_| StatusCode::BAD_GATEWAY)
        }
    })
    .await
    .map_err(|_| StatusCode::BAD_GATEWAY)??;
    log.phase("upstream");
    let mut url = url::Url::parse(&format!("{}/{path}", source.remote.trim_end_matches('/')))
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    url.set_query(uri.query());
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let mut request = client.request(method, url).body(body);
    if let Some(token) = credential {
        request = request.bearer_auth(token);
    }
    for name in ["content-type", "git-protocol"] {
        if let Some(value) = headers.get(name) {
            request = request.header(name, value);
        }
    }
    let (upstream, route) = git_upstream(
        &client,
        request.build().map_err(|_| StatusCode::BAD_GATEWAY)?,
        source.local_read_route(),
        &path,
    )
    .await?;
    log.detail("git_route", route);
    log.detail("upstream_status", upstream.status().as_u16());
    let mut response = Response::builder()
        .status(upstream.status())
        .header("cache-control", "no-store");
    if let Some(value) = upstream.headers().get("content-type") {
        response = response.header("content-type", value);
    }
    // Smart HTTP carries protocol framing, so count response bytes separately
    // from Git's pack payload metric. Keep streaming without buffering a pack.
    use futures_util::StreamExt;
    let mut counter = GitResponseBytes {
        route,
        request: if path == "info/refs" {
            "worker_refs"
        } else {
            "worker_upload_pack"
        },
        bytes: 0,
    };
    let stream = upstream
        .bytes_stream()
        .inspect(move |chunk| counter.add(chunk));
    response
        .body(Body::from_stream(stream))
        .map_err(|_| StatusCode::BAD_GATEWAY)
}

struct GitResponseBytes {
    route: &'static str,
    request: &'static str,
    bytes: u64,
}

impl GitResponseBytes {
    fn add(&mut self, chunk: &Result<Bytes, reqwest::Error>) {
        if let Ok(chunk) = chunk {
            self.bytes += chunk.len() as u64;
        }
    }
}

impl Drop for GitResponseBytes {
    fn drop(&mut self) {
        eprintln!(
            "source_transfer request={} route={} response_bytes={}",
            self.request, self.route, self.bytes
        );
    }
}

async fn git_upstream(
    client: &reqwest::Client,
    request: reqwest::Request,
    local: Option<String>,
    path: &str,
) -> Result<(reqwest::Response, &'static str), StatusCode> {
    // Clone only the bounded upload-pack negotiation. Both attempts carry
    // the same scoped credential. Never replay a partially delivered stream.
    if let Some(base) = local
        && request.headers().contains_key("authorization")
        && let Some(mut routed) = request.try_clone()
    {
        let mut url =
            url::Url::parse(&format!("{base}/{path}")).map_err(|_| StatusCode::BAD_GATEWAY)?;
        url.set_query(request.url().query());
        *routed.url_mut() = url;
        if let Ok(response) = client.execute(routed).await
            && !response.status().is_server_error()
        {
            return Ok((response, "loopback"));
        }
        eprintln!("source_cache request=worker_git result=route_fallback");
    }
    client
        .execute(request)
        .await
        .map(|response| (response, "remote"))
        .map_err(|_| StatusCode::BAD_GATEWAY)
}

pub(super) async fn upload(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
    body: Body,
) -> Result<impl axum::response::IntoResponse, StatusCode> {
    let mut log = TransferLog::start("upload", &headers, &tenant, &project, &id);
    let result = async {
        log.phase("body");
        let artifact = read_artifact(body).await?;
        log.artifact(&artifact);
        log.phase("auth");
        authorize_blocking(&api, &headers, &tenant, &project, &id).await?;
        let key = object_key(&tenant, &project, &id, &artifact)?;
        log.phase("sign");
        let url = storage()?
            .upload_url(&key)
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        Ok(releases::managed::Upload { artifact, url })
    }
    .await;
    log.finish(result, StatusCode::OK)
        .map(|upload| ([("cache-control", "no-store")], Json(upload)))
}

pub(super) async fn retain(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
    body: Body,
) -> Result<StatusCode, StatusCode> {
    let mut log = TransferLog::start("retain", &headers, &tenant, &project, &id);
    let result = retain_artifact(&api, &headers, [&tenant, &project, &id], body, &mut log).await;
    log.finish(
        result.map(|()| StatusCode::NO_CONTENT),
        StatusCode::NO_CONTENT,
    )
}

/// Copy an uploaded artifact from build storage into the service spool. A
/// retry finds bytes an earlier, abandoned attempt already retained.
async fn retain_artifact(
    api: &Api,
    headers: &HeaderMap,
    [tenant, project, id]: [&str; 3],
    body: Body,
    log: &mut TransferLog,
) -> Result<(), StatusCode> {
    log.phase("body");
    let artifact = read_artifact(body).await?;
    log.artifact(&artifact);
    log.phase("auth");
    authorize_blocking(api, headers, tenant, project, id).await?;
    let key = object_key(tenant, project, id, &artifact)?;
    let root = api
        .artifact_spool
        .clone()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let scope = (tenant.to_owned(), project.to_owned(), artifact.clone());
    log.phase("reuse_check");
    let held = blocking({
        let (root, (tenant, project, artifact)) = (root.clone(), scope.clone());
        move || {
            Ok(open_spool(root)?
                .verify(&tenant, &project, &artifact)
                .is_ok())
        }
    })
    .await?;
    log.detail("reused", held);
    if !held {
        log.phase("fetch");
        let mut report = FetchReport::default();
        let fetched = storage()?
            .fetch_upload(&key, &artifact, STORAGE_STALL, STORAGE_BUDGET, &mut report)
            .await;
        log.detail("fetch_attempts", report.attempts);
        log.detail("fetch_stalls", report.stalls);
        let file = match fetched {
            Ok(file) => file,
            Err(error) => {
                log.detail("fetch_error", error.to_string());
                return Err(match error {
                    FetchError::Stalled => StatusCode::SERVICE_UNAVAILABLE,
                    FetchError::Local(_) => StatusCode::INTERNAL_SERVER_ERROR,
                    FetchError::Unavailable | FetchError::Invalid(_) => StatusCode::BAD_GATEWAY,
                });
            }
        };
        log.phase("spool");
        let (tenant, project, artifact) = scope;
        let timings = blocking(move || {
            open_spool(root)?
                .retain_timed(&tenant, &project, &artifact, file)
                .map(|(_, timings)| timings)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
        })
        .await?;
        log.detail("reused", timings.reused);
        log.measured("spool_reading", timings.reading);
        log.measured("spool_hashing", timings.hashing);
        log.measured("spool_writing", timings.writing);
        log.measured("spool_syncing", timings.syncing);
    }
    log.phase("recheck");
    authorize_blocking(api, headers, tenant, project, id).await
}

pub(super) async fn download(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
    body: Body,
) -> Result<Response, StatusCode> {
    let mut log = TransferLog::start("download", &headers, &tenant, &project, &id);
    let result = async {
        log.phase("body");
        let artifact = read_artifact(body).await?;
        log.artifact(&artifact);
        log.phase("auth");
        authorize_blocking(&api, &headers, &tenant, &project, &id).await?;
        object_key(&tenant, &project, &id, &artifact)?;
        log.phase("verify");
        let root = api
            .artifact_spool
            .clone()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let (tenant, project, held) = (tenant.clone(), project.clone(), artifact.clone());
        let file = blocking(move || {
            let path = open_spool(root)?
                .verify(&tenant, &project, &held)
                .map_err(|_| StatusCode::NOT_FOUND)?;
            std::fs::File::open(path).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
        })
        .await?;
        Response::builder()
            .header("content-length", artifact.size)
            .body(super::artifacts::file_body(file))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }
    .await;
    log.finish(result, StatusCode::OK)
}

async fn read_artifact(body: Body) -> Result<Artifact, StatusCode> {
    let bytes = axum::body::to_bytes(body, ARTIFACT_REQUEST_BYTES)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    serde_json::from_slice(&bytes).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)
}

async fn authorize_blocking(
    api: &Api,
    headers: &HeaderMap,
    tenant: &str,
    project: &str,
    id: &str,
) -> Result<(), StatusCode> {
    let (api, headers) = (api.clone(), headers.clone());
    let (tenant, project, id) = (tenant.to_owned(), project.to_owned(), id.to_owned());
    blocking(move || authorize(&api, &headers, &tenant, &project, &id).map(drop)).await
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, StatusCode> + Send + 'static,
) -> Result<T, StatusCode> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
}

fn open_spool(root: PathBuf) -> Result<ArtifactStore, StatusCode> {
    ArtifactStore::open(root, releases::managed::MAX_ARTIFACT_BYTES)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn worker_git_preserves_auth_and_never_retries_a_denial() {
        use axum::{Router, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new()
            .route(
                "/repo/git-upload-pack",
                post(|headers: HeaderMap, body: Bytes| async move {
                    assert_eq!(headers["authorization"], "Bearer fixture");
                    assert_eq!(headers["git-protocol"], "version=2");
                    assert_eq!(body.as_ref(), b"want");
                    StatusCode::FORBIDDEN
                }),
            )
            .route(
                "/down/git-upload-pack",
                post(|| async { StatusCode::BAD_GATEWAY }),
            )
            .route(
                "/canonical/git-upload-pack",
                post(|body: Bytes| async move {
                    assert_eq!(body.as_ref(), b"want");
                    StatusCode::OK
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let request = || {
            client
                .post(format!("{base}/canonical/git-upload-pack"))
                .bearer_auth("fixture")
                .header("git-protocol", "version=2")
                .body("want")
                .build()
                .unwrap()
        };
        for (repo, expected, route) in [
            ("repo", StatusCode::FORBIDDEN, "loopback"),
            ("down", StatusCode::OK, "remote"),
        ] {
            let (result, selected) = git_upstream(
                &client,
                request(),
                Some(format!("{base}/{repo}")),
                "git-upload-pack",
            )
            .await
            .unwrap();
            assert_eq!((result.status(), selected), (expected, route));
        }
        server.abort();
    }

    #[test]
    fn transfer_tokens_are_bound_to_scope_job_and_claim() {
        let api = Api {
            database: PathBuf::new(),
            artifact_spool: None,
            scopes: Arc::default(),
            publication_scopes: Arc::default(),
            enrollment_tenants: Arc::default(),
            token: Arc::new("service".into()),
            preparation_token: None,
        };
        let token = capability(&api, "t", "p", "build", "claim");
        assert_ne!(token, capability(&api, "other", "p", "build", "claim"));
        assert_ne!(token, capability(&api, "t", "p", "other", "claim"));
        assert_ne!(token, capability(&api, "t", "p", "build", "new-claim"));
        let artifact = Artifact {
            name: "../ignored-name".into(),
            digest: releases::managed::ContentDigest::Sha256("a".repeat(64)),
            size: 1,
        };
        let key = object_key("t", "p", "build", &artifact).unwrap();
        assert!(key.ends_with(&format!("/build/{}", artifact.digest.hex())));
        assert!(!key.contains("ignored-name"));
        assert!(
            object_key(
                "t",
                "p",
                "build",
                &Artifact {
                    digest: releases::managed::ContentDigest::Sha256("../bad".into()),
                    ..artifact
                }
            )
            .is_err()
        );
    }
}
