use crate::config::ProjectConfig;
use std::{process::Command, time::Duration};

pub trait Deployer: Send + Sync {
    fn deploy(&self, project: &ProjectConfig, digest: &str) -> Result<(), String>;
    fn verify_checkpoint(
        &self,
        _project: &ProjectConfig,
        _digest: &str,
        _commit: &str,
        _tree: &str,
    ) -> Result<(), String> {
        Ok(())
    }
    fn deploy_checkpoint(
        &self,
        project: &ProjectConfig,
        digest: &str,
        _commit: &str,
        _tree: &str,
    ) -> Result<(), String> {
        self.deploy(project, digest)
    }
}

pub struct GcloudDeployer;

fn ready_revision(service: &serde_json::Value, health_url: &str) -> Result<String, String> {
    let status = service
        .get("status")
        .ok_or("Cloud Run service has no status")?;
    let ready = status
        .get("latestReadyRevisionName")
        .and_then(|v| v.as_str())
        .filter(|value| !value.is_empty())
        .ok_or("Cloud Run has no ready revision")?;
    let created = status
        .get("latestCreatedRevisionName")
        .and_then(|v| v.as_str())
        .ok_or("Cloud Run has no latest created revision")?;
    if created != ready {
        return Err("latest Cloud Run revision is not ready".into());
    }
    let traffic = status
        .get("traffic")
        .and_then(|v| v.as_array())
        .ok_or("Cloud Run traffic status missing")?;
    if traffic.len() != 1
        || traffic[0].get("revisionName").and_then(|v| v.as_str()) != Some(ready)
        || traffic[0].get("percent").and_then(|v| v.as_i64()) != Some(100)
    {
        return Err("Cloud Run traffic is not entirely on the ready revision".into());
    }
    let service_url = status
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or("Cloud Run service URL missing")?;
    let actual = url::Url::parse(service_url).map_err(|_| "invalid Cloud Run service URL")?;
    let configured = url::Url::parse(health_url).map_err(|_| "invalid health URL")?;
    if actual.scheme() != "https"
        || configured.scheme() != "https"
        || actual.host_str() != configured.host_str()
        || actual.port() != configured.port()
    {
        return Err("health URL does not belong to the deployed Cloud Run service".into());
    }
    Ok(ready.into())
}

fn revision_has_image(revision: &serde_json::Value, digest: &str) -> Result<(), String> {
    let image = revision
        .pointer("/spec/containers/0/image")
        .or_else(|| revision.pointer("/spec/template/spec/containers/0/image"))
        .and_then(|v| v.as_str())
        .ok_or("Cloud Run revision image missing")?;
    if image != digest {
        return Err("ready revision image differs from accepted digest".into());
    }
    Ok(())
}

fn gcloud(args: &[&str]) -> Result<String, String> {
    let output = Command::new("gcloud")
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "gcloud failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout).map_err(|e| e.to_string())
}

impl Deployer for GcloudDeployer {
    fn deploy(&self, project: &ProjectConfig, digest: &str) -> Result<(), String> {
        let target = &project.cloud_run;
        let impersonate = format!(
            "--impersonate-service-account={}",
            target.deployer_service_account
        );
        gcloud(&[
            "run",
            "deploy",
            &target.service,
            "--project",
            &target.project,
            "--region",
            &target.region,
            "--image",
            digest,
            "--service-account",
            &target.runtime_service_account,
            "--quiet",
            &impersonate,
        ])?;
        let raw = gcloud(&[
            "run",
            "services",
            "describe",
            &target.service,
            "--project",
            &target.project,
            "--region",
            &target.region,
            "--format=json",
            &impersonate,
        ])?;
        let service: serde_json::Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let revision = ready_revision(&service, &target.health_url)?;
        let service_url = service
            .pointer("/status/url")
            .and_then(|v| v.as_str())
            .ok_or("Cloud Run service URL missing")?;
        let raw_revision = gcloud(&[
            "run",
            "revisions",
            "describe",
            &revision,
            "--project",
            &target.project,
            "--region",
            &target.region,
            "--format=json",
            &impersonate,
        ])?;
        let revision_json: serde_json::Value =
            serde_json::from_str(&raw_revision).map_err(|e| e.to_string())?;
        revision_has_image(&revision_json, digest)?;
        let audience = format!("--audiences={service_url}");
        let identity_token = gcloud(&["auth", "print-identity-token", &audience, &impersonate])?
            .trim()
            .to_owned();
        if identity_token.is_empty() {
            return Err("Cloud Run identity token missing".into());
        }
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| e.to_string())?;
        let mut last = String::new();
        for attempt in 0..5 {
            match client
                .get(&target.health_url)
                .bearer_auth(&identity_token)
                .send()
            {
                Ok(resp) if resp.status().is_success() => return Ok(()),
                Ok(resp) => last = format!("health returned {}", resp.status()),
                Err(err) => last = err.to_string(),
            }
            if attempt < 4 {
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        Err(format!("Cloud Run health check failed: {last}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{ready_revision, revision_has_image};
    use serde_json::json;

    #[test]
    fn requires_ready_revision_full_traffic_and_matching_health_origin() {
        let service = json!({"status":{"latestCreatedRevisionName":"app-00002",
            "latestReadyRevisionName":"app-00002","url":"https://app-xyz.a.run.app",
            "traffic":[{"revisionName":"app-00002","percent":100}]}});
        assert_eq!(
            ready_revision(&service, "https://app-xyz.a.run.app/health").unwrap(),
            "app-00002"
        );
        assert!(ready_revision(&service, "https://different.a.run.app/health").is_err());
        let mut split = service.clone();
        split["status"]["traffic"][0]["percent"] = json!(90);
        assert!(ready_revision(&split, "https://app-xyz.a.run.app/health").is_err());
    }

    #[test]
    fn requires_exact_revision_digest() {
        let revision = json!({"spec":{"containers":[{"image":"repo/app@sha256:abc"}]}});
        assert!(revision_has_image(&revision, "repo/app@sha256:abc").is_ok());
        assert!(revision_has_image(&revision, "repo/app@sha256:def").is_err());
    }
}
