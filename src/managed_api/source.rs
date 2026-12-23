//! Export only an observed build revision; repository credentials stay here.
use super::{Api, artifacts::file_body};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use releases::source::MAX_SOURCE_BYTES;
use releases::store::Store;
use std::io::{self, Seek, Write};

struct Bounded {
    file: std::fs::File,
    remaining: u64,
    exhausted: bool,
}

impl Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            self.exhausted = true;
            return Err(io::Error::other(
                "source archive exceeds transfer allowance",
            ));
        }
        let written = self.file.write(bytes)?;
        self.remaining -= written as u64;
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
    api.authorize_build(&headers, &(tenant.clone(), project.clone()), &id)?;
    let (file, size, revision) = tokio::task::spawn_blocking(move || {
        let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        super::runner::revalidate(&api, &store, &headers, &tenant, &project, &id, None)?;
        let build = store
            .find_build(&tenant, &project, &id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::NOT_FOUND)?;
        if build.configuration.preparation.is_some()
            && !store
                .accepts_managed_build(&build)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            return Err(StatusCode::CONFLICT);
        }
        let source = if let Some(preparation) = store
            .preparation_request(&build)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            preparation.source
        } else {
            store
                .managed_project(&tenant, &project)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                .ok_or(StatusCode::NOT_FOUND)?
                .source
        };
        let snapshot = store
            .checkout_source(&source, &build.source, false)
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let mut output = Bounded {
            file: tempfile::tempfile().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
            remaining: MAX_SOURCE_BYTES,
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

/// Bundle names resolve only through the frozen build and enrolled sources.
pub(super) async fn bundle(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id, name)): Path<(String, String, String, String)>,
) -> Result<Response, StatusCode> {
    api.authorize_build(&headers, &(tenant.clone(), project.clone()), &id)?;
    let (file, revision) = tokio::task::spawn_blocking(move || {
        let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        super::runner::revalidate(&api, &store, &headers, &tenant, &project, &id, None)?;
        let build = store
            .find_build(&tenant, &project, &id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::NOT_FOUND)?;
        if !store
            .accepts_managed_build(&build)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            return Err(StatusCode::CONFLICT);
        }
        let revision = if name == "source" {
            build.source.clone()
        } else {
            build
                .configuration
                .source_inputs
                .get(&name)
                .cloned()
                .ok_or(StatusCode::NOT_FOUND)?
        };
        if build.configuration.preparation.is_none() {
            api.authorize(
                &headers,
                &(revision.tenant_id.clone(), revision.project_id.clone()),
            )?;
        } else if revision.tenant_id != tenant || revision.project_id != project {
            return Err(StatusCode::FORBIDDEN);
        }
        let source = if let Some(preparation) = store
            .preparation_request(&build)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            if name == "source" {
                preparation.source
            } else {
                preparation
                    .source_inputs
                    .get(&name)
                    .ok_or(StatusCode::NOT_FOUND)?
                    .source
                    .clone()
            }
        } else {
            let configured = store
                .managed_project(&revision.tenant_id, &revision.project_id)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                .ok_or(StatusCode::NOT_FOUND)?;
            if configured.mode == releases::managed::Mode::Disabled
                || !configured
                    .source
                    .permits_revision(&store, &revision)
                    .map_err(|_| StatusCode::BAD_GATEWAY)?
            {
                return Err(StatusCode::FORBIDDEN);
            }
            configured.source
        };
        let snapshot = store
            .checkout_source(&source, &revision, true)
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let file = snapshot.bundle().map_err(|_| StatusCode::BAD_GATEWAY)?;
        Ok((file, revision))
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    let size = file
        .metadata()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .len();
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/x-git-bundle")
        .header("content-length", size.to_string())
        .header("cache-control", "no-store")
        .header("x-source-commit", revision.commit_sha)
        .header("x-source-tree", revision.tree_sha)
        .body(file_body(file))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed_api::Scope;
    use releases::{
        managed::{Mode, Project},
        source::{Provider, Snapshot, Source},
    };
    use std::{collections::BTreeSet, process::Command, sync::Arc};

    #[tokio::test]
    async fn approved_source_is_scoped_and_round_trips_without_git_credentials() {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repo");
        std::fs::create_dir(&repository).unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.test",
                ])
                .args(args)
                .current_dir(&repository)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "--quiet", "-b", "main"]);
        std::fs::write(repository.join("release.json"), "{}").unwrap();
        std::fs::write(repository.join("approved.txt"), "approved").unwrap();
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "Approved"]);
        let api = Api {
            preparation_token: None,
            publication_scopes: Arc::default(),
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::new(BTreeSet::from([Scope {
                tenant_id: "tenant".into(),
                project_id: "project".into(),
            }])),
            enrollment_tenants: Arc::default(),
            token: Arc::new("fixture-token".into()),
        };
        let store = Store::open(&api.database).unwrap();
        let project = Project {
            source: Source {
                provider: Provider::OurGit,
                tenant_id: "tenant".into(),
                project_id: "project".into(),
                repository_id: "repo".into(),
                remote: repository.to_str().unwrap().into(),
                branch: "main".into(),
                credential_env: None,
                credential_broker: None,
                aliases: Vec::new(),
            },
            mode: Mode::BuildOnly,
            revision: 1,
            recipe: "release.json".into(),
            platform: "linux/amd64".into(),
            required_checks: vec!["test".into()],
            environment: String::new(),
            variables: Default::default(),
            source_inputs: Default::default(),
            follow_source_inputs: false,
            follow_approved_source: false,
            follow_artifact_inputs: false,
            artifact_inputs: Default::default(),
            secrets: Default::default(),
            publication: None,
            deployment: None,
        };
        let build = project.reconcile(&store).unwrap().unwrap();
        git(&["checkout", "--quiet", "-b", "thread/work"]);
        std::fs::write(repository.join("pending.txt"), "unmerged").unwrap();
        git(&["add", "."]);
        git(&["commit", "--quiet", "-m", "Unmerged"]);
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer fixture-token".parse().unwrap());
        let response = download(
            State(api.clone()),
            headers.clone(),
            Path(("tenant".into(), "project".into(), build.id.clone())),
        )
        .await
        .unwrap();
        assert_eq!(
            response.headers()["x-source-commit"],
            build.source.commit_sha
        );
        assert_eq!(response.headers()["cache-control"], "no-store");
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .unwrap();
        let bundle_response = bundle(
            State(api.clone()),
            headers.clone(),
            Path((
                "tenant".into(),
                "project".into(),
                build.id.clone(),
                "source".into(),
            )),
        )
        .await
        .unwrap();
        assert_eq!(
            bundle_response.headers()["x-source-commit"],
            build.source.commit_sha
        );
        let bundle_bytes = axum::body::to_bytes(bundle_response.into_body(), 65536)
            .await
            .unwrap();
        assert!(
            bundle_bytes.starts_with(b"# v2 git bundle\n")
                || bundle_bytes.starts_with(b"# v3 git bundle\n")
        );
        assert_eq!(
            bundle(
                State(api.clone()),
                headers.clone(),
                Path((
                    "tenant".into(),
                    "project".into(),
                    build.id.clone(),
                    "unconfigured".into()
                ))
            )
            .await
            .unwrap_err(),
            StatusCode::NOT_FOUND
        );
        let restored = Snapshot::from_archive(build.source, bytes.as_ref()).unwrap();
        assert_eq!(
            std::fs::read(restored.path().join("approved.txt")).unwrap(),
            b"approved"
        );
        assert!(!restored.path().join("pending.txt").exists());
        assert_eq!(
            download(
                State(api.clone()),
                HeaderMap::new(),
                Path(("tenant".into(), "project".into(), build.id.clone()))
            )
            .await
            .unwrap_err(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            download(
                State(api),
                headers,
                Path(("other".into(), "project".into(), build.id))
            )
            .await
            .unwrap_err(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn transfer_limit_rejects_overflow_before_writing_it() {
        let mut output = Bounded {
            file: tempfile::tempfile().unwrap(),
            remaining: 3,
            exhausted: false,
        };
        output.write_all(b"abc").unwrap();
        assert!(output.write_all(b"d").is_err());
        assert!(output.exhausted);
        assert_eq!(output.file.metadata().unwrap().len(), 3);
    }
}
