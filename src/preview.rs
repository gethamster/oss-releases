//! Build a signed Horde checkpoint and run its immutable image in a per-Run preview.
//!
//! The caller verifies the checkpoint signature before calling this module. This module checks
//! the configured project and the fetched Git head again, and never accepts an image digest from
//! the request. The preview record is saved before each external side effect so a retry resumes
//! with the same image digest after a successful build.

use std::{error::Error, path::Path, process::Command};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::{
    config::ProjectConfig,
    git::{valid_ref, valid_sha},
    model::{Checkpoint, PreviewRecord, PreviewState},
    store::Store,
};

type PreviewResult<T> = Result<T, Box<dyn Error>>;

#[derive(Debug, Clone)]
pub struct BuildEvidence {
    /// The registry's immutable image digest, including its `sha256:` prefix.
    pub digest: String,
    /// The trusted builder's invocation identity.
    pub build_id: String,
}

/// Narrow side-effect seam: production uses Cloud Build and Cloud Run; tests use mocks.
pub trait PreviewOperations {
    fn build_push(
        &self,
        source: &Path,
        image_tag: &str,
        project: &ProjectConfig,
    ) -> PreviewResult<BuildEvidence>;
    fn deploy(
        &self,
        service_name: &str,
        image_ref: &str,
        project: &ProjectConfig,
    ) -> PreviewResult<String>;
}

pub struct GcloudPreviewOperations;

fn run_command(command: &mut Command, operation: &str) -> PreviewResult<String> {
    let output = command
        .output()
        .map_err(|_| format!("{operation} could not start"))?;
    if !output.status.success() {
        return Err(format!("{operation} failed with status {}", output.status).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

impl PreviewOperations for GcloudPreviewOperations {
    fn build_push(
        &self,
        source: &Path,
        image_tag: &str,
        project: &ProjectConfig,
    ) -> PreviewResult<BuildEvidence> {
        let output = run_command(
            Command::new("gcloud")
                .arg("builds")
                .arg("submit")
                .arg(source)
                .arg(format!("--tag={image_tag}"))
                .arg(format!("--project={}", project.cloud_run.project))
                .arg(format!(
                    "--service-account={}",
                    project.cloud_run.builder_service_account
                ))
                .arg("--format=json")
                .arg("--quiet"),
            "Cloud Build preview build",
        )?;
        let build: Value = serde_json::from_str(&output)?;
        if build.get("status").and_then(Value::as_str) != Some("SUCCESS") {
            return Err("Cloud Build did not report SUCCESS".into());
        }
        let build_id = build
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or("Cloud Build response has no build ID")?
            .to_owned();
        let digest = build
            .pointer("/results/images")
            .and_then(Value::as_array)
            .and_then(|images| {
                images
                    .iter()
                    .find(|image| image.get("name").and_then(Value::as_str) == Some(image_tag))
            })
            .and_then(|image| image.get("digest"))
            .and_then(Value::as_str)
            .filter(|digest| valid_digest(digest))
            .ok_or("Cloud Build response has no valid digest for the requested image")?
            .to_owned();
        Ok(BuildEvidence { digest, build_id })
    }

    fn deploy(
        &self,
        service_name: &str,
        image_ref: &str,
        project: &ProjectConfig,
    ) -> PreviewResult<String> {
        run_command(
            Command::new("gcloud")
                .args(["run", "deploy", service_name])
                .arg(format!("--image={image_ref}"))
                .arg(format!("--project={}", project.cloud_run.project))
                .arg(format!("--region={}", project.cloud_run.region))
                .arg(format!(
                    "--impersonate-service-account={}",
                    project.cloud_run.deployer_service_account
                ))
                .arg(format!(
                    "--service-account={}",
                    project.cloud_run.preview_runtime_service_account
                ))
                .arg("--no-allow-unauthenticated")
                .arg("--quiet"),
            "Cloud Run preview deploy",
        )?;
        let service_before = describe_preview_service(service_name, project)?;
        let revision_name = ready_revision(&service_before, service_name)?.name;
        let revision = run_command(
            Command::new("gcloud")
                .args(["run", "revisions", "describe", &revision_name])
                .arg(format!("--project={}", project.cloud_run.project))
                .arg(format!("--region={}", project.cloud_run.region))
                .arg(format!(
                    "--impersonate-service-account={}",
                    project.cloud_run.deployer_service_account
                ))
                .arg("--format=json"),
            "Cloud Run preview revision readback",
        )?;
        let revision: Value = serde_json::from_str(&revision)?;
        let service_after = describe_preview_service(service_name, project)?;
        verify_cloud_run_deployment(
            &service_before,
            &revision,
            &service_after,
            service_name,
            image_ref,
        )
    }
}

fn describe_preview_service(service_name: &str, project: &ProjectConfig) -> PreviewResult<Value> {
    let output = run_command(
        Command::new("gcloud")
            .args(["run", "services", "describe", service_name])
            .arg(format!("--project={}", project.cloud_run.project))
            .arg(format!("--region={}", project.cloud_run.region))
            .arg(format!(
                "--impersonate-service-account={}",
                project.cloud_run.deployer_service_account
            ))
            .arg("--format=json"),
        "Cloud Run preview service readback",
    )?;
    Ok(serde_json::from_str(&output)?)
}

#[derive(PartialEq, Eq)]
struct ReadyRevision {
    name: String,
    url: String,
}

fn ready_revision(service: &Value, service_name: &str) -> PreviewResult<ReadyRevision> {
    if service.pointer("/metadata/name").and_then(Value::as_str) != Some(service_name) {
        return Err("Cloud Run returned a different preview service".into());
    }
    let status = service
        .get("status")
        .ok_or("Cloud Run service has no status")?;
    let service_ready = status
        .get("conditions")
        .and_then(Value::as_array)
        .is_some_and(|conditions| {
            conditions.iter().any(|condition| {
                condition.get("type").and_then(Value::as_str) == Some("Ready")
                    && condition.get("status").and_then(Value::as_str) == Some("True")
            })
        });
    if !service_ready {
        return Err("Cloud Run preview service is not Ready".into());
    }
    let name = status
        .get("latestReadyRevisionName")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or("Cloud Run has no latest ready preview revision")?;
    let url = status
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| url.starts_with("https://"))
        .ok_or("Cloud Run did not return an HTTPS preview URL")?;
    let traffic = status
        .get("traffic")
        .and_then(Value::as_array)
        .ok_or("Cloud Run returned no preview traffic status")?;
    let serving: Vec<&Value> = traffic
        .iter()
        .filter(|target| {
            target
                .get("percent")
                .and_then(Value::as_u64)
                .is_some_and(|percent| percent > 0)
        })
        .collect();
    if serving.len() != 1
        || serving[0].get("percent").and_then(Value::as_u64) != Some(100)
        || serving[0].get("revisionName").and_then(Value::as_str) != Some(name)
    {
        return Err(
            "Cloud Run is not sending all preview traffic to the latest ready revision".into(),
        );
    }
    Ok(ReadyRevision {
        name: name.into(),
        url: url.into(),
    })
}

fn verify_cloud_run_deployment(
    service_before: &Value,
    revision: &Value,
    service_after: &Value,
    service_name: &str,
    image_ref: &str,
) -> PreviewResult<String> {
    let before = ready_revision(service_before, service_name)?;
    let after = ready_revision(service_after, service_name)?;
    if before != after {
        return Err("Cloud Run preview traffic changed during readback".into());
    }
    if revision.pointer("/metadata/name").and_then(Value::as_str) != Some(before.name.as_str()) {
        return Err("Cloud Run returned a different preview revision".into());
    }
    if revision
        .pointer("/status/imageDigest")
        .and_then(Value::as_str)
        != Some(image_ref)
    {
        return Err("Cloud Run preview revision image digest differs from built artifact".into());
    }
    let ready = revision
        .pointer("/status/conditions")
        .and_then(Value::as_array)
        .is_some_and(|conditions| {
            conditions.iter().any(|condition| {
                condition.get("type").and_then(Value::as_str) == Some("Ready")
                    && condition.get("status").and_then(Value::as_str) == Some("True")
            })
        });
    if !ready {
        return Err("Cloud Run preview revision is not Ready".into());
    }
    Ok(after.url)
}

pub fn preview_id_for(checkpoint: &Checkpoint) -> String {
    let mut hasher = Sha256::new();
    for part in [
        &checkpoint.tenant_id,
        &checkpoint.project_id,
        &checkpoint.run_id,
        &checkpoint.commit_sha,
    ] {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    hasher.update(checkpoint.validation_id.as_bytes());
    hex::encode(hasher.finalize())
}

fn valid_digest(digest: &str) -> bool {
    digest
        .strip_prefix("sha256:")
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn valid_image_ref(image_ref: &str, project: &ProjectConfig) -> bool {
    image_ref
        .strip_prefix(&format!("{}@", project.allowed_image_prefix))
        .is_some_and(valid_digest)
}

fn preview_service_name(project: &ProjectConfig, checkpoint: &Checkpoint) -> PreviewResult<String> {
    let prefix = &project.cloud_run.preview_service_prefix;
    if prefix.len() > 40
        || !prefix
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase())
        || !prefix
            .bytes()
            .last()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        || !prefix
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err("invalid Cloud Run preview service prefix".into());
    }
    let key = format!(
        "{}\0{}\0{}",
        checkpoint.tenant_id, checkpoint.project_id, checkpoint.run_id
    );
    let hash = hex::encode(Sha256::digest(key.as_bytes()));
    Ok(format!("{prefix}-{}", &hash[..20]))
}

fn image_tag(
    project: &ProjectConfig,
    checkpoint: &Checkpoint,
    preview_id: &str,
) -> PreviewResult<String> {
    let image = &project.allowed_image_prefix;
    if !image.contains("-docker.pkg.dev/")
        || image.contains('@')
        || image.contains(':')
        || image.bytes().any(|b| b.is_ascii_whitespace())
    {
        return Err("configured preview image must be an untagged Artifact Registry path".into());
    }
    Ok(format!(
        "{image}:preview-{}-{}",
        &preview_id[..20],
        &checkpoint.commit_sha[..20]
    ))
}

fn validate_checkpoint(
    checkpoint: &Checkpoint,
    project: &ProjectConfig,
    preview_id: &str,
) -> PreviewResult<()> {
    if checkpoint.tenant_id != project.tenant_id || checkpoint.project_id != project.project_id {
        return Err("checkpoint belongs to a different tenant or project".into());
    }
    if checkpoint.run_id.is_empty()
        || checkpoint.validation_id.is_empty()
        || checkpoint.thread_id.as_deref().is_none_or(str::is_empty)
        || checkpoint.brief_id.as_deref().is_none_or(str::is_empty)
        || !valid_sha(&checkpoint.commit_sha)
        || !valid_ref(&checkpoint.branch_ref)
        || preview_id != preview_id_for(checkpoint)
    {
        return Err("invalid checkpoint identity or preview ID".into());
    }
    if !project
        .required_checks
        .iter()
        .all(|check| checkpoint.passed_checks.contains(check))
    {
        return Err("checkpoint lacks required validation checks".into());
    }
    preview_service_name(project, checkpoint)?;
    image_tag(project, checkpoint, preview_id)?;
    Ok(())
}

fn fetch_exact_commit(
    project: &ProjectConfig,
    checkpoint: &Checkpoint,
) -> PreviewResult<Option<TempDir>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path();
    run_command(
        Command::new("git")
            .current_dir(path)
            .args(["init", "--quiet"]),
        "Git init",
    )?;
    run_command(
        Command::new("git").current_dir(path).args([
            "remote",
            "add",
            "origin",
            &project.git_remote,
        ]),
        "Git remote",
    )?;
    let refspec = format!("+{}:refs/remotes/origin/run", checkpoint.branch_ref);
    run_command(
        Command::new("git")
            .current_dir(path)
            .args(["fetch", "--no-tags", "origin", &refspec]),
        "Git fetch",
    )?;
    let head = run_command(
        Command::new("git")
            .current_dir(path)
            .args(["rev-parse", "refs/remotes/origin/run"]),
        "Git revision check",
    )?;
    if head != checkpoint.commit_sha {
        return Ok(None);
    }
    run_command(
        Command::new("git").current_dir(path).args([
            "checkout",
            "--quiet",
            "--detach",
            &checkpoint.commit_sha,
        ]),
        "Git checkout",
    )?;
    Ok(Some(dir))
}

fn save_failure(
    store: &Store,
    record: &mut PreviewRecord,
    reason: &'static str,
) -> PreviewResult<()> {
    record.state = PreviewState::RetryableFailure;
    record.reason = Some(reason.into());
    record.updated_at = chrono::Utc::now().to_rfc3339();
    store.put_preview(record)
}

/// Called only after the service verifies Horde's checkpoint signature.
pub fn build_preview(
    checkpoint: &Checkpoint,
    project: &ProjectConfig,
    store: &Store,
    preview_id: &str,
) -> PreviewResult<PreviewRecord> {
    build_preview_with_ops(
        checkpoint,
        project,
        store,
        preview_id,
        &GcloudPreviewOperations,
    )
}

/// Same durable preview flow with replaceable external build/deploy operations for tests.
pub fn build_preview_with_ops(
    checkpoint: &Checkpoint,
    project: &ProjectConfig,
    store: &Store,
    preview_id: &str,
    ops: &dyn PreviewOperations,
) -> PreviewResult<PreviewRecord> {
    validate_checkpoint(checkpoint, project, preview_id)?;
    let mut record = match store.get_preview(preview_id)? {
        Some(record) => {
            if record.tenant_id != checkpoint.tenant_id
                || record.project_id != checkpoint.project_id
                || record.run_id != checkpoint.run_id
                || record.branch_ref != checkpoint.branch_ref
                || record.commit_sha != checkpoint.commit_sha
                || record.validation_id != checkpoint.validation_id
                || record.thread_id != checkpoint.thread_id.as_deref().unwrap_or("")
                || record.brief_id != checkpoint.brief_id.as_deref().unwrap_or("")
            {
                return Err("preview ID is already bound to another checkpoint".into());
            }
            record
        }
        None => {
            let record = PreviewRecord {
                schema_version: 1,
                preview_id: preview_id.into(),
                tenant_id: checkpoint.tenant_id.clone(),
                project_id: checkpoint.project_id.clone(),
                thread_id: checkpoint.thread_id.clone().unwrap_or_default(),
                brief_id: checkpoint.brief_id.clone().unwrap_or_default(),
                run_id: checkpoint.run_id.clone(),
                branch_ref: checkpoint.branch_ref.clone(),
                commit_sha: checkpoint.commit_sha.clone(),
                validation_id: checkpoint.validation_id.clone(),
                artifact_digest: None,
                build_id: None,
                url: None,
                state: PreviewState::Pending,
                reason: None,
                updated_at: chrono::Utc::now().to_rfc3339(),
            };
            store.put_preview(&record)?;
            record
        }
    };

    if record.state == PreviewState::Ready {
        if record
            .artifact_digest
            .as_deref()
            .is_none_or(|digest| !valid_image_ref(digest, project))
            || record.build_id.as_deref().is_none_or(str::is_empty)
            || record
                .url
                .as_deref()
                .is_none_or(|url| !url.starts_with("https://"))
        {
            return Err("ready preview has incomplete provenance or URL".into());
        }
        return Ok(record);
    }
    if record.state == PreviewState::Held {
        return Err("preview is held for inspection".into());
    }

    if record.artifact_digest.is_none() {
        let source = match fetch_exact_commit(project, checkpoint) {
            Ok(Some(source)) => source,
            Ok(None) => {
                record.state = PreviewState::Held;
                record.reason =
                    Some("Run branch head differs from signed validated checkpoint".into());
                record.updated_at = chrono::Utc::now().to_rfc3339();
                store.put_preview(&record)?;
                return Err("Run branch head differs from signed validated checkpoint".into());
            }
            Err(_) => {
                save_failure(store, &mut record, "preview source unavailable")?;
                return Err("preview source unavailable".into());
            }
        };
        let tag = image_tag(project, checkpoint, preview_id)?;
        let build = match ops.build_push(source.path(), &tag, project) {
            Ok(build) => build,
            Err(_) => {
                save_failure(store, &mut record, "preview build failed")?;
                return Err("preview build failed".into());
            }
        };
        if !valid_digest(&build.digest) || build.build_id.is_empty() {
            record.state = PreviewState::Held;
            record.reason = Some("trusted builder returned incomplete provenance".into());
            record.updated_at = chrono::Utc::now().to_rfc3339();
            store.put_preview(&record)?;
            return Err("trusted builder returned incomplete provenance".into());
        }
        record.artifact_digest = Some(format!("{}@{}", project.allowed_image_prefix, build.digest));
        record.build_id = Some(build.build_id);
        record.state = PreviewState::Built;
        record.reason = None;
        record.updated_at = chrono::Utc::now().to_rfc3339();
        store.put_preview(&record)?;
    }

    let image_ref = record
        .artifact_digest
        .as_deref()
        .ok_or("built preview has no digest")?;
    if !valid_image_ref(image_ref, project) || record.build_id.as_deref().is_none_or(str::is_empty)
    {
        return Err("stored preview has incomplete build provenance".into());
    }
    let service = preview_service_name(project, checkpoint)?;
    record.state = PreviewState::Deploying;
    record.reason = None;
    record.updated_at = chrono::Utc::now().to_rfc3339();
    store.put_preview(&record)?;
    // The service URL is stable per Run. Hold an older Ready checkpoint before changing that
    // service, so a crash during deployment cannot leave the old digest falsely promotable.
    store.hold_other_previews(
        &checkpoint.tenant_id,
        &checkpoint.project_id,
        &checkpoint.run_id,
        preview_id,
    )?;
    let url = match ops.deploy(&service, image_ref, project) {
        Ok(url) => url,
        Err(_) => {
            save_failure(store, &mut record, "preview deployment or readback failed")?;
            return Err("preview deployment or readback failed".into());
        }
    };
    if !url.starts_with("https://") {
        record.state = PreviewState::Held;
        record.reason = Some("deployer returned a non-HTTPS preview URL".into());
        record.updated_at = chrono::Utc::now().to_rfc3339();
        store.put_preview(&record)?;
        return Err("deployer returned a non-HTTPS preview URL".into());
    }
    record.url = Some(url);
    record.state = PreviewState::Ready;
    record.updated_at = chrono::Utc::now().to_rfc3339();
    store.put_preview(&record)?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::verify_cloud_run_deployment;

    const IMAGE: &str = "us-docker.pkg.dev/tenant/builds/app@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn service() -> Value {
        json!({
            "metadata": {"name": "preview-run"},
            "status": {
                "url": "https://preview-run-abc.a.run.app",
                "latestReadyRevisionName": "preview-run-00002-abc",
                "conditions": [{"type": "Ready", "status": "True"}],
                "traffic": [{"revisionName": "preview-run-00002-abc", "percent": 100}]
            }
        })
    }

    fn revision() -> Value {
        json!({
            "metadata": {"name": "preview-run-00002-abc"},
            "status": {
                "imageDigest": IMAGE,
                "conditions": [{"type": "Ready", "status": "True"}]
            }
        })
    }

    #[test]
    fn accepts_exact_digest_on_ready_revision_with_all_traffic() {
        let service = service();
        assert_eq!(
            verify_cloud_run_deployment(&service, &revision(), &service, "preview-run", IMAGE)
                .unwrap(),
            "https://preview-run-abc.a.run.app"
        );
    }

    #[test]
    fn rejects_ready_revision_with_different_digest() {
        let service = service();
        let mut revision = revision();
        revision["status"]["imageDigest"] = json!(
            "us-docker.pkg.dev/tenant/builds/app@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        );
        assert!(
            verify_cloud_run_deployment(&service, &revision, &service, "preview-run", IMAGE)
                .is_err()
        );
    }

    #[test]
    fn rejects_split_or_changed_traffic() {
        let service = service();
        let mut split = service.clone();
        split["status"]["traffic"] = json!([
            {"revisionName": "preview-run-00002-abc", "percent": 50},
            {"revisionName": "preview-run-00001-xyz", "percent": 50}
        ]);
        assert!(
            verify_cloud_run_deployment(&split, &revision(), &split, "preview-run", IMAGE).is_err()
        );
        assert!(
            verify_cloud_run_deployment(&service, &revision(), &split, "preview-run", IMAGE)
                .is_err()
        );
    }

    #[test]
    fn rejects_service_without_ready_condition() {
        let mut service = service();
        service["status"]["conditions"] = json!([{"type": "Ready", "status": "False"}]);
        assert!(
            verify_cloud_run_deployment(&service, &revision(), &service, "preview-run", IMAGE)
                .is_err()
        );
    }
}
