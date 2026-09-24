use serde::{Deserialize, Serialize};
use std::{collections::HashSet, error::Error, path::Path};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub projects: Vec<ProjectConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectConfig {
    pub tenant_id: String,
    pub project_id: String,
    pub git_remote: String,
    #[serde(default = "default_main")]
    pub main_branch: String,
    pub required_checks: Vec<Vec<String>>,
    pub allowed_image_prefix: String,
    pub cloud_run: CloudRunConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudRunConfig {
    pub project: String,
    pub region: String,
    pub service: String,
    pub preview_service_prefix: String,
    pub deployer_service_account: String,
    pub builder_service_account: String,
    pub runtime_service_account: String,
    pub preview_runtime_service_account: String,
    pub health_url: String,
}

fn default_main() -> String {
    "main".into()
}

impl Config {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, Box<dyn Error>> {
        let result: Self = serde_json::from_slice(&std::fs::read(path)?)?;
        if result.projects.is_empty() {
            return Err("at least one project is required".into());
        }
        let mut seen = HashSet::new();
        for project in &result.projects {
            if !seen.insert((&project.tenant_id, &project.project_id)) {
                return Err("duplicate tenant/project mapping".into());
            }
            if project.tenant_id.is_empty()
                || project.project_id.is_empty()
                || project.git_remote.is_empty()
                || project.required_checks.is_empty()
                || project.allowed_image_prefix.is_empty()
            {
                return Err(
                    "project identity, Git remote, required checks and image prefix are required"
                        .into(),
                );
            }
            if project.git_remote.starts_with('-') {
                return Err("Git remote cannot begin with an option".into());
            }
            if project.git_remote.contains("://") {
                let remote = url::Url::parse(&project.git_remote)?;
                if !remote.username().is_empty()
                    || remote.password().is_some()
                    || remote.query().is_some()
                    || remote.fragment().is_some()
                {
                    return Err("Git remote must not embed credentials, query, or fragment".into());
                }
            }
            if !project.cloud_run.health_url.starts_with("https://") {
                return Err("Cloud Run health_url must use HTTPS".into());
            }
            if project.cloud_run.deployer_service_account.is_empty()
                || project.cloud_run.builder_service_account.is_empty()
                || project.cloud_run.runtime_service_account.is_empty()
                || project.cloud_run.preview_runtime_service_account.is_empty()
            {
                return Err(
                    "Cloud Run deployer, builder and runtime service accounts are required".into(),
                );
            }
            if project.cloud_run.preview_service_prefix.is_empty() {
                return Err("Cloud Run preview service prefix is required".into());
            }
        }
        Ok(result)
    }

    pub fn project(&self, tenant: &str, project: &str) -> Option<&ProjectConfig> {
        self.projects
            .iter()
            .find(|p| p.tenant_id == tenant && p.project_id == project)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_duplicate_projects_and_credential_bearing_remotes() {
        let mut config: Config =
            serde_json::from_str(include_str!("../config.example.json")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        config.projects.push(config.projects[0].clone());
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        assert!(Config::load(&path).is_err());
        config.projects.pop();
        config.projects[0].git_remote = "https://user:token@git.example.com/repo.git".into();
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        assert!(Config::load(&path).is_err());
    }
}
