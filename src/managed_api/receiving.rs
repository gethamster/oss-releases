//! Receive bounded artifact bytes under the current controller fence.
use super::Api;
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use futures_util::StreamExt;
use releases::{
    managed::{Artifact, ArtifactStore, ContentDigest},
    store::Store,
};
use std::{
    io::{Seek, SeekFrom},
    time::Duration,
};
use tokio::io::AsyncWriteExt;

pub(super) async fn upload(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id, digest)): Path<(String, String, String, String)>,
    body: Body,
) -> Result<StatusCode, StatusCode> {
    api.authorize_build(&headers, &(tenant.clone(), project.clone()), &id)?;
    let root = api
        .artifact_spool
        .clone()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let token = headers
        .get("x-release-claim")
        .and_then(|h| h.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?
        .to_owned();
    let size = headers
        .get("content-length")
        .and_then(|h| h.to_str().ok())
        .ok_or(StatusCode::LENGTH_REQUIRED)?
        .parse::<u64>()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if size > releases::managed::MAX_ARTIFACT_BYTES {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let registered = store
        .execution_assignment("build", &id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .is_some_and(|a| a.registered_runner());
    let digest = if registered {
        ContentDigest::Sha384(digest)
    } else {
        ContentDigest::Sha256(digest)
    };
    if !digest.valid() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if !store
        .has_live_build_claim(
            &tenant,
            &project,
            &id,
            &token,
            chrono::Utc::now().timestamp(),
        )
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        return Err(StatusCode::CONFLICT);
    }
    drop(store);
    let (file, _temporary) = tempfile::NamedTempFile::new()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .into_parts();
    let mut file = tokio::fs::File::from_std(file);
    let receive = async {
        let mut stream = body.into_data_stream();
        let mut count = 0u64;
        let mut hash = digest.hasher();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
            count = count
                .checked_add(chunk.len() as u64)
                .ok_or(StatusCode::PAYLOAD_TOO_LARGE)?;
            if count > size {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            hash.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        }
        if count != size || hex::encode(hash.finish()) != digest.hex() {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        }
        file.flush()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    };
    tokio::time::timeout(Duration::from_secs(300), receive)
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)??;
    let mut file = file.into_std().await;
    tokio::task::spawn_blocking(move || {
        let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if !store
            .has_live_build_claim(
                &tenant,
                &project,
                &id,
                &token,
                chrono::Utc::now().timestamp(),
            )
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            return Err(StatusCode::CONFLICT);
        }
        super::runner::revalidate(&api, &store, &headers, &tenant, &project, &id, Some(&token))?;
        file.seek(SeekFrom::Start(0))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let artifact = Artifact {
            name: digest.hex().to_owned(),
            digest,
            size,
        };
        ArtifactStore::open(root, releases::managed::MAX_ARTIFACT_BYTES)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .retain(&tenant, &project, &artifact, file)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
}
