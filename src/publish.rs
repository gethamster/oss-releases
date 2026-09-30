//! Explicit, operator-invoked self-release to immutable Artifact Registry tags.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    error::Error,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Debug, Clone)]
pub struct PublishRequest {
    pub source: PathBuf,
    pub commit_sha: String,
    pub version: String,
    pub image: String,
    pub project: String,
    pub location: String,
    pub repository: String,
    pub build_bucket: String,
    pub builder_service_account: String,
    pub submitter_service_account: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishReceipt {
    pub schema_version: u32,
    pub commit_sha: String,
    pub version: String,
    pub image_ref: String,
    pub build_id: String,
    pub published_at: String,
}

pub trait PublishOperations {
    fn gcloud(&self, args: &[String]) -> Result<Value, Box<dyn Error>>;
}

pub struct CliOperations;

impl PublishOperations for CliOperations {
    fn gcloud(&self, args: &[String]) -> Result<Value, Box<dyn Error>> {
        let output = Command::new("gcloud").args(args).output()?;
        if !output.status.success() {
            return Err(format!(
                "gcloud operation failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        if output.stdout.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    }
}

fn git(source: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .args(args)
        .current_dir(source)
        .output()?;
    if !output.status.success() {
        return Err(format!("git {} failed", args[0]).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().into())
}

fn valid_version(version: &str) -> bool {
    let Some(rest) = version.strip_prefix('v') else {
        return false;
    };
    rest.split('.').count() == 3
        && rest
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
}

fn valid_sha(sha: &str) -> bool {
    (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn tag_present(tags: &Value, version: &str) -> Result<bool, Box<dyn Error>> {
    let tags = tags
        .as_array()
        .ok_or("Artifact Registry tag listing was not an array")?;
    Ok(tags.iter().any(|tag| {
        tag.get("tag")
            .and_then(Value::as_str)
            .is_some_and(|name| name.ends_with(&format!("/tags/{version}")))
    }))
}

fn tag_points_to(tags: &Value, version: &str, digest: &str) -> Result<bool, Box<dyn Error>> {
    let tags = tags
        .as_array()
        .ok_or("Artifact Registry tag listing was not an array")?;
    Ok(tags.iter().any(|tag| {
        tag.get("tag")
            .and_then(Value::as_str)
            .is_some_and(|name| name.ends_with(&format!("/tags/{version}")))
            && tag
                .get("version")
                .and_then(Value::as_str)
                .is_some_and(|value| {
                    let tail = value.rsplit('/').next().unwrap_or("");
                    let hash = digest.strip_prefix("sha256:").unwrap_or("");
                    tail == digest
                        || tail == hash
                        || tail.eq_ignore_ascii_case(&format!("sha256%3A{hash}"))
                })
    }))
}

fn archive_exact_commit(source: &Path, commit: &str) -> Result<tempfile::TempDir, Box<dyn Error>> {
    let output = Command::new("git")
        .args(["archive", "--format=tar", commit])
        .current_dir(source)
        .output()?;
    if !output.status.success() {
        return Err("failed to archive exact commit".into());
    }
    let dir = tempfile::tempdir()?;
    let mut child = Command::new("tar")
        .args(["-xf", "-", "-C"])
        .arg(dir.path())
        .stdin(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("tar stdin unavailable")?
        .write_all(&output.stdout)?;
    if !child.wait()?.success() {
        return Err("failed to unpack exact commit".into());
    }
    if !dir.path().join("Dockerfile").is_file() {
        return Err("release commit has no Dockerfile".into());
    }
    Ok(dir)
}

// Resolved through Google Cloud CLI; pin the builder independently of the published image.
const DOCKER_BUILDER: &str = "gcr.io/cloud-builders/docker@sha256:bbb3d633c5c2813b2ce5245852979e1d637768f4acfc504d8ece288f91e9b60f";

pub fn publish(
    req: &PublishRequest,
    ops: &dyn PublishOperations,
) -> Result<PublishReceipt, Box<dyn Error>> {
    if !valid_sha(&req.commit_sha) || !valid_version(&req.version) {
        return Err("commit SHA or version is invalid; version must be vMAJOR.MINOR.PATCH".into());
    }
    if [
        req.project.as_str(),
        req.location.as_str(),
        req.repository.as_str(),
        req.builder_service_account.as_str(),
        req.submitter_service_account.as_str(),
    ]
    .iter()
    .any(|s| s.is_empty() || s.bytes().any(|b| b.is_ascii_whitespace()))
    {
        return Err(
            "publisher project, location, repository and service accounts are required".into(),
        );
    }
    if !(3..=63).contains(&req.build_bucket.len())
        || !req.build_bucket.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_.".contains(&byte)
        })
        || !req
            .build_bucket
            .starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        || !req
            .build_bucket
            .ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        || req.build_bucket.contains("..")
    {
        return Err("build bucket must be a valid GCS bucket name".into());
    }
    let builder_prefix = format!("projects/{}/serviceAccounts/", req.project);
    let builder_suffix = format!("@{}.iam.gserviceaccount.com", req.project);
    let builder_id = req
        .builder_service_account
        .strip_prefix(&builder_prefix)
        .and_then(|email| email.strip_suffix(&builder_suffix))
        .ok_or(
            "builder service account must be a full Cloud Build resource name in this project",
        )?;
    if builder_id.is_empty()
        || !builder_id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err("builder service account resource name is invalid".into());
    }
    let image_prefix = format!(
        "{}-docker.pkg.dev/{}/{}/",
        req.location, req.project, req.repository
    );
    if !req.image.starts_with(&image_prefix)
        || req.image == image_prefix
        || req.image.contains('@')
        || req.image.contains(':')
        || req.image.bytes().any(|b| b.is_ascii_whitespace())
    {
        return Err(
            "image must be an untagged Artifact Registry image in the configured repository".into(),
        );
    }
    if git(&req.source, &["rev-parse", "HEAD"])? != req.commit_sha {
        return Err("checkout HEAD differs from requested release commit".into());
    }
    if !git(&req.source, &["status", "--porcelain"])?.is_empty() {
        return Err("release checkout must be clean".into());
    }
    let remote_main = git(&req.source, &["ls-remote", "origin", "refs/heads/main"])?;
    if remote_main.split_whitespace().next() != Some(req.commit_sha.as_str()) {
        return Err("remote main differs from requested release commit".into());
    }
    let impersonate = format!(
        "--impersonate-service-account={}",
        req.submitter_service_account
    );
    let common = [
        format!("--project={}", req.project),
        impersonate.clone(),
        "--format=json".into(),
    ];
    let repository = ops.gcloud(&[
        "artifacts".into(),
        "repositories".into(),
        "describe".into(),
        req.repository.clone(),
        format!("--location={}", req.location),
        common[0].clone(),
        common[1].clone(),
        common[2].clone(),
    ])?;
    if repository
        .pointer("/dockerConfig/immutableTags")
        .and_then(Value::as_bool)
        != Some(true)
    {
        return Err("Artifact Registry repository must enforce immutable tags".into());
    }
    let tag_args = vec![
        "artifacts".into(),
        "docker".into(),
        "tags".into(),
        "list".into(),
        req.image.clone(),
        common[0].clone(),
        common[1].clone(),
        common[2].clone(),
    ];
    let images = ops.gcloud(&[
        "artifacts".into(),
        "docker".into(),
        "images".into(),
        "list".into(),
        req.image.clone(),
        common[0].clone(),
        common[1].clone(),
        common[2].clone(),
    ])?;
    let images = images
        .as_array()
        .ok_or("Artifact Registry image listing was not an array")?;
    let tags = if images.is_empty() {
        Value::Array(Vec::new())
    } else {
        ops.gcloud(&tag_args)?
    };
    if tag_present(&tags, &req.version)? {
        return Err("release version already exists in Artifact Registry".into());
    }
    let candidate = format!("build-{}-{}", req.version, &req.commit_sha[..20]);
    if tag_present(&tags, &candidate)? {
        return Err(
            "candidate image already exists; inspect the prior Cloud Build before retrying".into(),
        );
    }
    let archive = archive_exact_commit(&req.source, &req.commit_sha)?;
    let tag = format!("{}:{candidate}", req.image);
    // Keep the generated build configuration outside the exact source archive.
    // BuildKit is required by this repository's Dockerfile cache mounts.
    let mut build_config = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(
        &mut build_config,
        &serde_json::json!({
            "steps": [{"name": DOCKER_BUILDER, "env": ["DOCKER_BUILDKIT=1"], "args": ["build", "--tag", tag, "."]}],
            "images": [tag]
        }),
    )?;
    build_config.flush()?;
    let build = ops.gcloud(&[
        "builds".into(),
        "submit".into(),
        archive.path().to_string_lossy().into_owned(),
        format!("--config={}", build_config.path().display()),
        common[0].clone(),
        format!("--region={}", req.location),
        format!("--service-account={}", req.builder_service_account),
        format!("--gcs-source-staging-dir=gs://{}/source", req.build_bucket),
        format!("--gcs-log-dir=gs://{}/logs", req.build_bucket),
        common[1].clone(),
        common[2].clone(),
        "--suppress-logs".into(),
        "--quiet".into(),
    ])?;
    if build.get("status").and_then(Value::as_str) != Some("SUCCESS") {
        return Err("Cloud Build did not report success".into());
    }
    let build_id = build
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or("Cloud Build ID missing")?;
    let digest = build
        .pointer("/results/images")
        .and_then(Value::as_array)
        .and_then(|images| {
            images
                .iter()
                .find(|image| image.get("name").and_then(Value::as_str) == Some(tag.as_str()))
        })
        .and_then(|image| image.get("digest"))
        .and_then(Value::as_str)
        .filter(|value| {
            value
                .strip_prefix("sha256:")
                .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .ok_or("Cloud Build did not return the requested image digest")?;
    if git(&req.source, &["ls-remote", "origin", "refs/heads/main"])?
        .split_whitespace()
        .next()
        != Some(req.commit_sha.as_str())
    {
        return Err(
            "remote main moved while the image was building; version tag was not published".into(),
        );
    }
    let version_tag = format!("{}:{}", req.image, req.version);
    ops.gcloud(&[
        "artifacts".into(),
        "docker".into(),
        "tags".into(),
        "add".into(),
        format!("{}@{digest}", req.image),
        version_tag,
        common[0].clone(),
        common[1].clone(),
        common[2].clone(),
        "--quiet".into(),
    ])?;
    if !tag_points_to(&ops.gcloud(&tag_args)?, &req.version, digest)? {
        return Err("published Artifact Registry tag does not point to the built digest".into());
    }
    Ok(PublishReceipt {
        schema_version: 1,
        commit_sha: req.commit_sha.clone(),
        version: req.version.clone(),
        image_ref: format!("{}@{digest}", req.image),
        build_id: build_id.into(),
        published_at: chrono::Utc::now().to_rfc3339(),
    })
}
