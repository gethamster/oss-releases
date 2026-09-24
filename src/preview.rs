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
    let output = command.output()?;
    if !output.status.success() {
        return Err(format!(
            "{operation} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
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
        let url = run_command(
            Command::new("gcloud")
                .args(["run", "services", "describe", service_name])
                .arg(format!("--project={}", project.cloud_run.project))
                .arg(format!("--region={}", project.cloud_run.region))
                .arg(format!(
                    "--impersonate-service-account={}",
                    project.cloud_run.deployer_service_account
                ))
                .arg("--format=value(status.url)"),
            "Cloud Run preview URL lookup",
        )?;
        if !url.starts_with("https://") {
            return Err("Cloud Run did not return an HTTPS preview URL".into());
        }
        Ok(url)
    }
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

fn save_failure(store: &Store, record: &mut PreviewRecord, error: &dyn Error) -> PreviewResult<()> {
    record.state = PreviewState::RetryableFailure;
    record.reason = Some(error.to_string());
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
            .is_none_or(|digest| !valid_digest(digest))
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
            Err(error) => {
                save_failure(store, &mut record, error.as_ref())?;
                return Err(error);
            }
        };
        let tag = image_tag(project, checkpoint, preview_id)?;
        let build = match ops.build_push(source.path(), &tag, project) {
            Ok(build) => build,
            Err(error) => {
                save_failure(store, &mut record, error.as_ref())?;
                return Err(error);
            }
        };
        if !valid_digest(&build.digest) || build.build_id.is_empty() {
            record.state = PreviewState::Held;
            record.reason = Some("trusted builder returned incomplete provenance".into());
            record.updated_at = chrono::Utc::now().to_rfc3339();
            store.put_preview(&record)?;
            return Err("trusted builder returned incomplete provenance".into());
        }
        record.artifact_digest = Some(build.digest);
        record.build_id = Some(build.build_id);
        record.state = PreviewState::Built;
        record.reason = None;
        record.updated_at = chrono::Utc::now().to_rfc3339();
        store.put_preview(&record)?;
    }

    let digest = record
        .artifact_digest
        .as_deref()
        .ok_or("built preview has no digest")?;
    if !valid_digest(digest) || record.build_id.as_deref().is_none_or(str::is_empty) {
        return Err("stored preview has incomplete build provenance".into());
    }
    let image_ref = format!("{}@{digest}", project.allowed_image_prefix);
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
    let url = match ops.deploy(&service, &image_ref, project) {
        Ok(url) => url,
        Err(error) => {
            save_failure(store, &mut record, error.as_ref())?;
            return Err(error);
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
