//! Download verified output without requiring a publication destination.
use super::Api;
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use releases::{
    managed::{Action, Artifact, ArtifactStore, Outcome, Receipt},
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
        let actions = store
            .build_actions(&tenant, &project, &id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let artifact = match action_log(actions, &digest) {
            Some(log) => log,
            None => build_record(&store, &tenant, &project, &id, &digest)?,
        };
        let spool = ArtifactStore::open(root, releases::managed::MAX_ARTIFACT_BYTES)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let path = spool
            .verify(&tenant, &project, &artifact)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let file = std::fs::File::open(path).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok::<_, StatusCode>((file, artifact))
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

fn build_record(
    store: &Store,
    tenant: &str,
    project: &str,
    id: &str,
    digest: &str,
) -> Result<Artifact, StatusCode> {
    let retired = store
        .preparation_artifacts_retired(id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let result = store
        .build_result(tenant, project, id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::CONFLICT)?;
    download_record(result, digest, retired)
}

// Publication and deployment logs belong to the build, so its download route
// serves them; each action keeps the logs of its latest finished attempt.
fn action_log(actions: Vec<Action>, digest: &str) -> Option<Artifact> {
    actions
        .into_iter()
        .flat_map(|action| action.logs)
        .find(|log| log.sha256 == digest)
}

fn download_record(receipt: Receipt, digest: &str, retired: bool) -> Result<Artifact, StatusCode> {
    // Logs remain immutable evidence for either outcome; they never authorize
    // dependency restoration or publication of a failed build's outputs.
    if let Some(log) = receipt.logs.into_iter().find(|log| log.sha256 == digest) {
        return Ok(log);
    }
    if retired {
        return Err(StatusCode::GONE);
    }
    let Outcome::Succeeded { artifacts, .. } = receipt.outcome else {
        return Err(StatusCode::CONFLICT);
    };
    artifacts
        .into_iter()
        .find(|artifact| artifact.sha256 == digest)
        .ok_or(StatusCode::NOT_FOUND)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_and_retired_jobs_expose_only_their_verified_logs() {
        let log = Artifact {
            name: "logs/build.log".into(),
            sha256: "a".repeat(64),
            size: 3,
        };
        let receipt = Receipt {
            worker: "worker".into(),
            completed_at: 1,
            outcome: Outcome::Failed {
                code: "build_failed".into(),
            },
            logs: vec![log.clone()],
        };
        assert_eq!(
            download_record(receipt.clone(), &log.sha256, false).unwrap(),
            log
        );
        assert_eq!(
            download_record(receipt.clone(), &log.sha256, true).unwrap(),
            log
        );
        assert_eq!(
            download_record(receipt, &"b".repeat(64), false),
            Err(StatusCode::CONFLICT)
        );
        let success = Receipt {
            worker: "worker".into(),
            completed_at: 1,
            outcome: Outcome::Succeeded {
                checks: vec![],
                artifacts: vec![],
            },
            logs: vec![log.clone()],
        };
        assert_eq!(download_record(success, &log.sha256, false).unwrap(), log);
    }

    #[test]
    fn publication_and_deployment_logs_download_through_their_build() {
        let action = |phase: &str, log: &str| -> Action {
            serde_json::from_value(serde_json::json!({
                "id": "a".repeat(64), "build_id": "b".repeat(64), "phase": phase,
                "artifacts": [], "attempt": 8, "state": "failed", "failure_code": "execution_failed",
                "logs": [{"name": format!("logs/{phase}.log"), "sha256": log, "size": 3}],
            }))
            .unwrap()
        };
        let actions = vec![
            action("publication", &"c".repeat(64)),
            action("deployment", &"d".repeat(64)),
        ];
        let found = action_log(actions.clone(), &"d".repeat(64)).unwrap();
        assert_eq!(found.name, "logs/deployment.log");
        assert_eq!(action_log(actions, &"e".repeat(64)), None);
    }
}
