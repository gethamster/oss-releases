//! Export only an observed build revision; repository credentials stay here.
use super::{Api, artifacts::file_body};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use releases::store::Store;
use std::io::{self, Seek, Write};

struct Bounded {
    file: std::fs::File,
    remaining: usize,
    exhausted: bool,
}

impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            self.exhausted = true;
            return Err(io::Error::other(
                "source archive exceeds transfer allowance",
            ));
        }
        let written = self.file.write(bytes)?;
        self.remaining -= written;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub(super) async fn download(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
) -> Result<Response, StatusCode> {
    api.authorize(&headers, &(tenant.clone(), project.clone()))?;
    let (file, size, revision) = tokio::task::spawn_blocking(move || {
        let store = Store::open(api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let build = store
            .find_build(&tenant, &project, &id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::NOT_FOUND)?;
        let configured = store
            .managed_project(&tenant, &project)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::NOT_FOUND)?;
        let snapshot = configured
            .source
            .checkout(&build.source)
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let mut output = Bounded {
            file: tempfile::tempfile().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
            remaining: 256 * 1024 * 1024,
            exhausted: false,
        };
        if snapshot.archive(&mut output).is_err() {
            return Err(if output.exhausted {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            });
        }
        let size = output
            .file
            .metadata()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .len();
        output
            .file
            .rewind()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok((output.file, size, build.source))
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/x-tar")
        .header("content-length", size.to_string())
        .header("cache-control", "no-store")
        .header("x-source-commit", revision.commit_sha)
        .header("x-source-tree", revision.tree_sha)
        .body(file_body(file))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}
