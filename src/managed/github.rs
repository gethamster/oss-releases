//! GitHub Release assets consume the same verified files as other destinations.
use super::{Artifact, ArtifactStore, Outcome, Publication, PublicationState, PublishedArtifact};
use crate::store::Store;
use reqwest::{Client, StatusCode, header};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{error::Error, time::Duration};
use url::Url;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// A preselected GitHub release. Creating or advancing a release track is a
/// separate operation; uploading assets never creates a tag or changes a head.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GithubDestination {
    pub repository: String,
    pub release_id: u64,
    pub token_env: String,
}

pub struct GithubPublisher {
    client: Client,
    api: Url,
    uploads: Url,
    repository: String,
    release_id: u64,
    id: String,
}

#[derive(Deserialize)]
struct Asset {
    id: u64,
    name: String,
    size: u64,
    state: String,
    digest: Option<String>,
}

impl GithubDestination {
    pub fn connect(&self) -> Result<GithubPublisher> {
        let token = crate::github_credential::resolve(&self.token_env)
            .map_err(|_| "GitHub publication credential unavailable")?;
        self.connect_at(
            "https://api.github.com/",
            "https://uploads.github.com/",
            &token,
        )
    }

    fn connect_at(&self, api: &str, uploads: &str, token: &str) -> Result<GithubPublisher> {
        let parts: Vec<_> = self.repository.split('/').collect();
        if parts.len() != 2
            || parts.iter().any(|part| {
                part.is_empty()
                    || *part == "."
                    || *part == ".."
                    || part.len() > 100
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            })
            || self.release_id == 0
            || self.token_env.is_empty()
            || !self
                .token_env
                .bytes()
                .enumerate()
                .all(|(i, b)| b.is_ascii_uppercase() || b == b'_' || (i > 0 && b.is_ascii_digit()))
        {
            return Err("invalid GitHub release destination".into());
        }
        let mut authorization = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| "invalid GitHub publication credential")?;
        authorization.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, authorization);
        headers.insert(
            "x-github-api-version",
            header::HeaderValue::from_static("2022-11-28"),
        );
        let client = Client::builder()
            .default_headers(headers)
            .user_agent("hamster-managed-releases")
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(300))
            .build()
            .map_err(|_| "cannot configure GitHub publisher")?;
        let id = hex::encode(Sha256::digest(serde_json::to_vec(&(
            "github_release_assets",
            &self.repository,
            self.release_id,
        ))?));
        Ok(GithubPublisher {
            client,
            api: Url::parse(api)?,
            uploads: Url::parse(uploads)?,
            repository: self.repository.clone(),
            release_id: self.release_id,
            id,
        })
    }
}

impl GithubPublisher {
    pub fn destination_id(&self) -> &str {
        &self.id
    }

    /// Resume a durable destination operation without invoking the build worker.
    pub async fn publish_build(
        &self,
        store: &Store,
        spool: &ArtifactStore,
        tenant: &str,
        project: &str,
        build_id: &str,
    ) -> Result<Publication> {
        let operation = store.begin_publication(tenant, project, build_id, &self.id)?;
        if operation.state == PublicationState::Succeeded {
            return Ok(operation);
        }
        let receipt = store
            .build_result(tenant, project, build_id)?
            .ok_or("build evidence missing")?;
        let Outcome::Succeeded { artifacts, .. } = receipt.outcome else {
            return Err("build did not succeed".into());
        };
        let mut published = Vec::new();
        for artifact in artifacts {
            match self.publish(tenant, project, &artifact, spool).await {
                Ok(result) => published.push(result),
                Err(error) => {
                    store.fail_publication(
                        tenant,
                        project,
                        &operation.id,
                        "artifact_upload_failed",
                    )?;
                    return Err(error);
                }
            }
        }
        store.complete_publication(tenant, project, &operation.id, published)
    }

    fn path(&self) -> String {
        format!(
            "repos/{}/releases/{}/assets",
            self.repository, self.release_id
        )
    }

    async fn assets(&self) -> Result<Vec<Asset>> {
        let mut assets = Vec::new();
        for page in 1..=100 {
            let mut url = self.api.join(&self.path())?;
            url.query_pairs_mut()
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            let response = self
                .client
                .get(url)
                .header(header::ACCEPT, "application/vnd.github+json")
                .send()
                .await
                .map_err(|_| "cannot list GitHub release assets")?;
            if !response.status().is_success() {
                return Err("cannot list GitHub release assets".into());
            }
            let bytes = bounded(response, 2 * 1024 * 1024).await?;
            let batch: Vec<Asset> =
                serde_json::from_slice(&bytes).map_err(|_| "invalid GitHub asset listing")?;
            let finished = batch.len() < 100;
            assets.extend(batch);
            if finished {
                return Ok(assets);
            }
        }
        Err("GitHub release asset listing exceeds its limit".into())
    }

    /// Immutable content-addressed names make a lost upload response recoverable.
    /// A conflicting or incomplete existing asset fails closed; it is never deleted.
    pub async fn publish(
        &self,
        tenant: &str,
        project: &str,
        artifact: &Artifact,
        spool: &ArtifactStore,
    ) -> Result<PublishedArtifact> {
        let file = spool.verify(tenant, project, artifact)?;
        if artifact.size > 256 * 1024 * 1024 {
            return Err("GitHub artifact exceeds upload allowance".into());
        }
        let suffix = artifact.name.rsplit('/').next().unwrap_or("artifact");
        let suffix: String = suffix
            .chars()
            .take(100)
            .map(|c| {
                if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let name = format!("{}-{suffix}", artifact.digest.hex());
        let mut existing = self
            .assets()
            .await?
            .into_iter()
            .filter(|asset| asset.name == name);
        if let Some(asset) = existing.next() {
            if existing.next().is_some() {
                return Err("GitHub asset identity is ambiguous".into());
            }
            return self.verified(artifact, asset).await;
        }
        let mut url = self.uploads.join(&self.path())?;
        url.query_pairs_mut().append_pair("name", &name);
        let response = self
            .client
            .post(url)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(std::fs::read(file)?)
            .send()
            .await
            .map_err(|_| "GitHub upload incomplete; reconcile the same artifact")?;
        if response.status() != StatusCode::CREATED {
            // Another publisher may have committed this exact name while our
            // request was in flight. Read back its identity on the next retry.
            return Err("GitHub upload incomplete; reconcile the same artifact".into());
        }
        let bytes = bounded(response, 1024 * 1024).await?;
        let asset: Asset =
            serde_json::from_slice(&bytes).map_err(|_| "invalid GitHub upload response")?;
        if asset.name != name {
            return Err("GitHub upload returned another asset".into());
        }
        self.verified(artifact, asset).await
    }

    async fn verified(&self, artifact: &Artifact, asset: Asset) -> Result<PublishedArtifact> {
        if asset.id == 0
            || asset.state != "uploaded"
            || asset.size != artifact.size
            || asset.digest.as_deref().is_some_and(|digest| {
                matches!(artifact.digest, super::ContentDigest::Sha256(_))
                    && digest != format!("sha256:{}", artifact.digest.hex())
            })
        {
            return Err("GitHub asset conflicts with expected artifact".into());
        }
        let url = self.api.join(&format!(
            "repos/{}/releases/assets/{}",
            self.repository, asset.id
        ))?;
        let response = self
            .client
            .get(url)
            .header(header::ACCEPT, "application/octet-stream")
            .send()
            .await
            .map_err(|_| "cannot verify GitHub asset")?;
        let response = if response.status() == StatusCode::FOUND {
            let location = response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or("GitHub download has no location")?;
            let url = Url::parse(location).map_err(|_| "invalid GitHub download location")?;
            if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
                return Err("invalid GitHub download location".into());
            }
            // A signed asset URL receives no GitHub bearer, cookies or proxy
            // configuration. Do not follow any further redirects.
            Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .timeout(Duration::from_secs(300))
                .build()?
                .get(url)
                .send()
                .await
                .map_err(|_| "cannot verify redirected GitHub asset")?
        } else {
            response
        };
        if response.status() != StatusCode::OK {
            return Err("cannot download GitHub asset for verification".into());
        }
        let bytes = bounded(response, artifact.size).await?;
        let mut hash = artifact.digest.hasher();
        hash.update(&bytes);
        if bytes.len() as u64 != artifact.size
            || hex::encode(hash.finish()) != artifact.digest.hex()
        {
            return Err("GitHub asset bytes differ from expected artifact".into());
        }
        Ok(PublishedArtifact {
            destination_id: self.id.clone(),
            key: format!("{}/{}", self.path(), asset.id),
            digest: artifact.digest.clone(),
            size: artifact.size,
            etag: format!("{}:{}", artifact.digest.algorithm(), artifact.digest.hex()),
            version: Some(asset.id.to_string()),
        })
    }
}

async fn bounded(mut response: reqwest::Response, limit: u64) -> Result<Vec<u8>> {
    if response.content_length().is_some_and(|size| size > limit) {
        return Err("GitHub response exceeds its allowance".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "cannot read GitHub response")?
    {
        if bytes.len() as u64 + chunk.len() as u64 > limit {
            return Err("GitHub response exceeds its allowance".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        extract::{Query, State},
        response::IntoResponse,
        routing::any,
    };
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    #[derive(Default)]
    struct Fixture {
        bytes: Vec<u8>,
        name: String,
        posts: usize,
    }

    async fn assets(
        State(state): State<Arc<Mutex<Fixture>>>,
        Query(query): Query<HashMap<String, String>>,
        headers: header::HeaderMap,
        method: axum::http::Method,
        body: axum::body::Bytes,
    ) -> axum::response::Response {
        assert_eq!(headers[header::AUTHORIZATION], "Bearer fixture-only-token");
        let mut state = state.lock().unwrap();
        if method == axum::http::Method::POST {
            state.posts += 1;
            state.name = query["name"].clone();
            state.bytes = body.to_vec();
            // Commit the bytes, then lose the successful response.
            return StatusCode::BAD_GATEWAY.into_response();
        }
        if state.posts == 0 {
            return Json(serde_json::json!([])).into_response();
        }
        Json(serde_json::json!([{"id":12,"name":state.name,"size":state.bytes.len(),"state":"uploaded","digest":null}])).into_response()
    }

    async fn download(State(state): State<Arc<Mutex<Fixture>>>) -> Vec<u8> {
        state.lock().unwrap().bytes.clone()
    }

    #[tokio::test]
    async fn lost_upload_reuses_verified_bytes_and_conflicts_are_never_overwritten() {
        let state = Arc::new(Mutex::new(Fixture::default()));
        let app = Router::new()
            .route("/repos/owner/repo/releases/7/assets", any(assets))
            .route("/repos/owner/repo/releases/assets/12", any(download))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let destination = GithubDestination {
            repository: "owner/repo".into(),
            release_id: 7,
            token_env: "FIXTURE_TOKEN".into(),
        };
        let publisher = destination
            .connect_at(&endpoint, &endpoint, "fixture-only-token")
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let spool = ArtifactStore::open(directory.path(), 1024).unwrap();
        let artifact = Artifact {
            name: "dist/example.bin".into(),
            size: 3,
            digest: crate::managed::ContentDigest::Sha256(hex::encode(Sha256::digest(b"abc"))),
        };
        spool
            .retain("tenant", "project", &artifact, &b"abc"[..])
            .unwrap();
        assert!(
            publisher
                .publish("tenant", "project", &artifact, &spool)
                .await
                .is_err()
        );
        let result = publisher
            .publish("tenant", "project", &artifact, &spool)
            .await
            .unwrap();
        assert_eq!(result.digest.hex(), artifact.digest.hex());
        assert_eq!(result.version.as_deref(), Some("12"));
        assert_eq!(state.lock().unwrap().posts, 1);
        state.lock().unwrap().bytes = b"bad".to_vec();
        assert!(
            publisher
                .publish("tenant", "project", &artifact, &spool)
                .await
                .is_err()
        );
        assert_eq!(state.lock().unwrap().posts, 1);
        assert_eq!(state.lock().unwrap().bytes, b"bad");

        let database = directory.path().join("publications.db");
        let store = Store::open(&database).unwrap();
        let source = crate::source::MergedRevision {
            schema_version: 1,
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            repository_id: "repo".into(),
            branch_ref: "refs/heads/main".into(),
            commit_sha: "a".repeat(40),
            tree_sha: "b".repeat(40),
        };
        let source_id = store.record_source(&source).unwrap();
        let build = store
            .enqueue_build(
                "tenant",
                "project",
                &source_id,
                super::super::Configuration {
                    preparation: None,
                    mode: super::super::Mode::Publish,
                    revision: 1,
                    repository_id: "repo".into(),
                    branch: "main".into(),
                    recipe: "release.json".into(),
                    recipe_sha256: "c".repeat(64),
                    platform: "linux/amd64".into(),
                    required_checks: vec!["unit".into()],
                    environment: String::new(),
                    variables: Default::default(),
                    source_inputs: Default::default(),
                    declared_source_inputs: Default::default(),
                    artifact_inputs: Default::default(),
                    secrets: Default::default(),
                    publication: None,
                    deployment: None,
                },
            )
            .unwrap();
        let claim = store
            .claim_build("tenant", "project", &build.id, "fixture", 100, 30)
            .unwrap()
            .unwrap();
        store
            .finish_build(
                "tenant",
                "project",
                &build.id,
                &claim.token,
                101,
                Outcome::Succeeded {
                    checks: vec![super::super::Check {
                        name: "unit".into(),
                        passed: true,
                        evidence: crate::managed::ContentDigest::Sha256("d".repeat(64)),
                    }],
                    artifacts: vec![artifact.clone()],
                },
            )
            .unwrap();
        let original_build = store
            .find_build("tenant", "project", &build.id)
            .unwrap()
            .unwrap();
        assert!(
            publisher
                .publish_build(&store, &spool, "tenant", "project", &build.id)
                .await
                .is_err()
        );
        let failed = store
            .build_publications("tenant", "project", &build.id)
            .unwrap()
            .remove(0);
        assert_eq!(failed.state, PublicationState::Failed);
        drop(store);
        let store = Store::open(&database).unwrap();
        state.lock().unwrap().bytes = b"abc".to_vec();
        let complete = publisher
            .publish_build(&store, &spool, "tenant", "project", &build.id)
            .await
            .unwrap();
        assert_eq!(complete.id, failed.id);
        assert_eq!(complete.state, PublicationState::Succeeded);
        assert_eq!(
            store
                .find_build("tenant", "project", &build.id)
                .unwrap()
                .unwrap(),
            original_build
        );
        assert_eq!(
            publisher
                .publish_build(&store, &spool, "tenant", "project", &build.id)
                .await
                .unwrap(),
            complete
        );
        assert!(
            publisher
                .publish_build(&store, &spool, "other", "project", &build.id)
                .await
                .is_err()
        );
        assert_eq!(state.lock().unwrap().posts, 1);
        server.abort();
    }

    #[test]
    fn invalid_destination_cannot_form_an_upload_url() {
        for repository in [
            "owner/repo/extra",
            "../repo",
            "owner/..",
            "owner/repo?token=x",
            "owner/",
        ] {
            let destination = GithubDestination {
                repository: repository.into(),
                release_id: 7,
                token_env: "FIXTURE_TOKEN".into(),
            };
            assert!(
                destination
                    .connect_at(
                        "https://api.github.com/",
                        "https://uploads.github.com/",
                        "fixture"
                    )
                    .is_err()
            );
        }
    }
}
