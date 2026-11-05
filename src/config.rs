pub use crate::native::NativeProcessConfig;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    error::Error,
    path::Path,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub projects: Vec<ProjectConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectConfig {
    pub tenant_id: String,
    pub project_id: String,
    pub git_remote: String,
    #[serde(default)]
    pub github: Option<GitHubConfig>,
    #[serde(default)]
    pub atomic_git_http: bool,
    #[serde(default)]
    pub git_bearer_token_env: Option<String>,
    #[serde(default = "default_main")]
    pub main_branch: String,
    pub required_checks: Vec<Vec<String>>,
    #[serde(default)]
    pub allowed_image_prefix: String,
    #[serde(default)]
    pub cloud_run: CloudRunConfig,
    #[serde(default)]
    pub docker_compose: Option<DockerComposeConfig>,
    #[serde(default)]
    pub native_process: Option<NativeProcessConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHubConfig {
    pub repository: String,
    pub base_branch: String,
    pub credential_env: String,
    #[serde(default)]
    pub enabled: bool,
}

impl GitHubConfig {
    pub fn remote(&self) -> String {
        format!("https://github.com/{}.git", self.repository)
    }
    pub(crate) fn validate(&self) -> Result<(), Box<dyn Error>> {
        let parts: Vec<_> = self.repository.split('/').collect();
        if parts.len() != 2
            || parts.iter().any(|p| {
                p.is_empty()
                    || *p == "."
                    || *p == ".."
                    || !p
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            })
            || self.base_branch.starts_with(['-'])
            || self.base_branch.starts_with("refs/")
            || !crate::git::valid_ref(&format!("refs/heads/{}", self.base_branch))
            || self.credential_env.is_empty()
            || self
                .credential_env
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_digit)
            || !self
                .credential_env
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err("invalid GitHub connection".into());
        }
        if self.enabled {
            let token = std::env::var(&self.credential_env)
                .map_err(|_| "enabled GitHub connection credential missing")?;
            if token.is_empty() || token.contains(['\n', '\r']) {
                return Err("invalid GitHub credential".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DockerComposeConfig {
    pub daemon_url: String,
    #[serde(default)]
    pub registry_transport: Option<String>,
    pub project_name: String,
    pub service: String,
    pub port: u16,
    pub preview_port: u16,
    pub container_port: u16,
    pub health_host: String,
    pub preview_url: String,
    pub health_path: String,
    #[serde(default)]
    pub volume_name: Option<String>,
    #[serde(default)]
    pub runtime_env: BTreeMap<String, String>,
}

pub(crate) fn application_env_key(key: &str) -> bool {
    matches!(
        key,
        "TENANT_TOKENS_JSON"
            | "CLICKHOUSE_URL"
            | "DATABASE_PATH"
            | "SQLITE_PATH"
            | "LISTEN_ADDR"
            | "PORT"
    )
}

fn safe_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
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
        let mut docker_projects = HashSet::new();
        let mut docker_ports = HashSet::new();
        let mut native_roots = HashSet::<std::path::PathBuf>::new();
        for project in &result.projects {
            if let Some(github) = &project.github {
                github.validate()?;
            }
            if !seen.insert((&project.tenant_id, &project.project_id)) {
                return Err("duplicate tenant/project mapping".into());
            }
            if project.tenant_id.is_empty()
                || project.project_id.is_empty()
                || project.git_remote.is_empty()
                || project.required_checks.is_empty()
                || (project.native_process.is_none() && project.allowed_image_prefix.is_empty())
            {
                return Err(
                    "project identity, Git remote, required checks and image prefix are required"
                        .into(),
                );
            }
            if project.atomic_git_http
                && !(project.git_remote.starts_with("http://")
                    || project.git_remote.starts_with("https://"))
            {
                return Err("atomic Git promotion requires a smart HTTP remote".into());
            }
            if project.git_bearer_token_env.as_ref().is_some_and(|name| {
                name.is_empty()
                    || !name
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            }) {
                return Err("invalid Git token environment name".into());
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
            if project.native_process.is_some()
                && (project.docker_compose.is_some() || !project.cloud_run.project.is_empty())
            {
                return Err("deployment targets are mutually exclusive".into());
            }
            if let Some(target) = &project.native_process {
                target.validate()?;
                let root = target
                    .runtime_root
                    .canonicalize()
                    .unwrap_or_else(|_| target.runtime_root.clone());
                if native_roots
                    .iter()
                    .any(|prior| prior.starts_with(&root) || root.starts_with(prior))
                    || !native_roots.insert(root)
                {
                    return Err("native runtime roots must be exclusive".into());
                }
                for port in [target.port, target.preview_port] {
                    if !docker_ports.insert((String::from("host-loopback"), port)) {
                        return Err("native ports must be exclusive".into());
                    }
                }
                continue;
            }
            if let Some(target) = &project.docker_compose {
                if let Some(transport) = &target.registry_transport {
                    let u = url::Url::parse(&format!("http://{transport}"))?;
                    if u.host_str().is_none()
                        || u.port().is_none()
                        || u.path() != "/"
                        || !u.username().is_empty()
                        || u.password().is_some()
                        || u.query().is_some()
                        || u.fragment().is_some()
                    {
                        return Err("invalid registry transport authority".into());
                    }
                }
                let port_namespace = if target.daemon_url.starts_with("unix:") {
                    String::from("host-loopback")
                } else {
                    target.daemon_url.clone()
                };
                if !docker_projects.insert((&target.daemon_url, &target.project_name))
                    || !docker_ports.insert((port_namespace.clone(), target.port))
                    || !docker_ports.insert((port_namespace.clone(), target.preview_port))
                {
                    return Err(
                        "Docker project names and ports must be exclusive per daemon".into(),
                    );
                }
                if target.runtime_env.iter().any(|(key, source)| {
                    !application_env_key(key)
                        || source.is_empty()
                        || !source.bytes().all(|byte| {
                            byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'
                        })
                }) {
                    return Err(
                        "runtime environment is outside the configured application allowlist"
                            .into(),
                    );
                }
                let preview = url::Url::parse(&target.preview_url)?;
                if preview.scheme() != "http"
                    || !matches!(preview.host_str(), Some("localhost" | "127.0.0.1"))
                    || !preview.username().is_empty()
                    || preview.password().is_some()
                    || preview.query().is_some()
                    || preview.fragment().is_some()
                    || preview.path() != "/"
                {
                    return Err("local preview_url must be a loopback HTTP origin".into());
                }
                let daemon = url::Url::parse(&target.daemon_url)?;
                if !((daemon.scheme() == "tcp"
                    && daemon.host_str().is_some()
                    && daemon.port().is_some())
                    || (daemon.scheme() == "unix"
                        && daemon.host_str().is_none()
                        && daemon.path().starts_with('/')
                        && daemon.path() != "/"))
                    || !daemon.username().is_empty()
                    || daemon.password().is_some()
                    || daemon.query().is_some()
                    || daemon.fragment().is_some()
                    || !safe_name(&target.project_name)
                    || !safe_name(&target.service)
                    || target.health_host.is_empty()
                    || !target
                        .health_host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
                    || target.port == 0
                    || target.preview_port == 0
                    || target.container_port == 0
                    || target.port == target.preview_port
                    || !target.health_path.starts_with('/')
                    || target.health_path.contains(['?', '#', '\n', '\r'])
                    || target
                        .volume_name
                        .as_ref()
                        .is_some_and(|name| !safe_name(name))
                    || !project.cloud_run.project.is_empty()
                {
                    return Err("invalid or ambiguous Docker Compose target".into());
                }
                continue;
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
    #[test]
    fn docker_target_accepts_explicit_host_socket_and_rejects_malformed_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut config: serde_json::Value =
            serde_json::from_str(include_str!("../config.example.json")).unwrap();
        config["projects"][0]
            .as_object_mut()
            .unwrap()
            .remove("cloud_run");
        config["projects"][0]["docker_compose"] = serde_json::json!({"daemon_url":"tcp://sandbox-docker:2375","project_name":"local-hello","service":"app","port":17420,"preview_port":17430,"container_port":8080,"health_host":"sandbox-docker","preview_url":"http://localhost:17430","health_path":"/health"});
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        assert!(Config::load(&path).is_ok());
        config["projects"][0]["docker_compose"]["daemon_url"] =
            serde_json::json!("unix:///var/run/docker.sock");
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        assert!(Config::load(&path).is_ok());
        config["projects"][0]["docker_compose"]["daemon_url"] =
            serde_json::json!("unix://malicious-host/var/run/docker.sock");
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
        assert!(Config::load(&path).is_err());
    }
}

#[cfg(test)]
mod github_tests {
    use super::*;
    #[test]
    fn validates_optional_connection_identity_without_inline_secrets() {
        let good = GitHubConfig {
            repository: "owner/repo".into(),
            base_branch: "main".into(),
            credential_env: "GITHUB_TOKEN".into(),
            enabled: false,
        };
        assert!(good.validate().is_ok());
        for repository in [
            "https://github.com/owner/repo",
            "owner/../repo",
            "owner/token@repo",
            "",
        ] {
            assert!(
                GitHubConfig {
                    repository: repository.into(),
                    ..good.clone()
                }
                .validate()
                .is_err()
            );
        }
        for base_branch in ["refs/heads/main", "-main", "main..next", "main\n"] {
            assert!(
                GitHubConfig {
                    base_branch: base_branch.into(),
                    ..good.clone()
                }
                .validate()
                .is_err()
            );
        }
        for credential_env in ["123TOKEN", "token", "TOKEN-NAME", ""] {
            assert!(
                GitHubConfig {
                    credential_env: credential_env.into(),
                    ..good.clone()
                }
                .validate()
                .is_err()
            );
        }
        assert!(serde_json::from_value::<GitHubConfig>(serde_json::json!({"repository":"owner/repo","base_branch":"main","credential_env":"TOKEN","token":"secret"})).is_err());
        assert!(
            GitHubConfig {
                enabled: true,
                credential_env: "ABSENT_RELEASES_GITHUB_TOKEN_FOR_TEST".into(),
                ..good
            }
            .validate()
            .is_err()
        );
    }
}
