//! Download verified output without requiring a publication destination.
use super::Api;
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use releases::{
    managed::{ArtifactStore, Outcome},
    store::Store,
};
use tokio::io::AsyncReadExt;

pub(super) async fn download(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id, digest)): Path<(String, String, String, String)>,
) -> Result<Response, StatusCode> {
    api.authorize_build(&headers, &(tenant.clone(), project.clone()), &id)?;
    let root = api
        .artifact_spool
        .clone()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let path = api.database.clone();
    let (file, artifact) = tokio::task::spawn_blocking(move || {
        let store = Store::open(path).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        store
            .find_build(&tenant, &project, &id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::NOT_FOUND)?;
        if store
            .preparation_artifacts_retired(&id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            return Err(StatusCode::GONE);
        }
        let result = store
            .build_result(&tenant, &project, &id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::CONFLICT)?;
        let Outcome::Succeeded { artifacts, .. } = result.outcome else {
            return Err(StatusCode::CONFLICT);
        };
        let artifact = artifacts
            .into_iter()
            .find(|a| a.sha256 == digest)
            .ok_or(StatusCode::NOT_FOUND)?;
        let spool = ArtifactStore::open(root, releases::managed::MAX_ARTIFACT_BYTES)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let path = spool
            .verify(&tenant, &project, &artifact)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let file = std::fs::File::open(path).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok((file, artifact))
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/octet-stream")
        .header("content-length", artifact.size.to_string())
        .header("etag", format!("\"{}\"", artifact.sha256))
        .header("x-content-sha256", artifact.sha256)
        .body(file_body(file))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

pub(super) fn file_body(file: std::fs::File) -> Body {
    let stream =
        futures_util::stream::try_unfold(tokio::fs::File::from_std(file), |mut file| async move {
            let mut chunk = vec![0; 65536];
            let read = file.read(&mut chunk).await?;
            if read == 0 {
                Ok::<_, std::io::Error>(None)
            } else {
                chunk.truncate(read);
                Ok(Some((chunk, file)))
            }
        });
    Body::from_stream(stream)
}
