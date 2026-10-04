//! Local deployment consumes an already published immutable image. It never builds.
use crate::{
    cloudrun::{Deployer, GcloudDeployer},
    config::{DockerComposeConfig, ProjectConfig},
    git::GitRepo,
    model::{Checkpoint, PreviewRecord, PreviewState},
    store::Store,
};
use serde_json::{Value, json};
use std::{error::Error, process::Command, time::Duration};

pub struct TargetDeployer;
fn runtime_environment(
    target: &DockerComposeConfig,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    if target
        .runtime_env
        .keys()
        .any(|key| !crate::config::application_env_key(key))
    {
        return Err("application environment cannot override release identity".into());
    }
    target
        .runtime_env
        .iter()
        .map(|(key, source)| {
            lookup(source)
                .filter(|value| !value.is_empty())
                .map(|value| (key.clone(), value))
                .ok_or_else(|| "configured application environment is unavailable".into())
        })
        .collect()
}

impl Deployer for TargetDeployer {
    fn deploy(&self, project: &ProjectConfig, digest: &str) -> Result<(), String> {
        if project.native_process.is_some() {
            return Err("native deployment requires signed native artifact identity".into());
        }
        match &project.docker_compose {
            Some(_) => Err("local deployment requires signed checkpoint identity".into()),
            None => GcloudDeployer.deploy(project, digest),
        }
    }
    fn verify_checkpoint(
        &self,
        project: &ProjectConfig,
        digest: &str,
        commit: &str,
        tree: &str,
    ) -> Result<(), String> {
        if project.native_process.is_some() {
            return Err("native verification requires the typed signed artifact".into());
        }
        if let Some(target) = &project.docker_compose {
            runtime_environment(target, &|name| std::env::var(name).ok())?;
            verified_image(target, digest, commit, tree, &|args| docker(target, args))?;
        }
        Ok(())
    }
    fn deploy_checkpoint(
        &self,
        project: &ProjectConfig,
        digest: &str,
        commit: &str,
        tree: &str,
    ) -> Result<(), String> {
        if project.native_process.is_some() {
            return Err("native deployment requires the typed signed artifact".into());
        }
        match &project.docker_compose {
            Some(target) => deploy(target, digest, commit, tree),
            None => GcloudDeployer.deploy(project, digest),
        }
    }
}

fn docker(target: &DockerComposeConfig, args: &[&str]) -> Result<String, String> {
    let output = Command::new("docker")
        .args(["--host", &target.daemon_url])
        .args(args)
        .env_remove("DOCKER_CONTEXT")
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err("Docker deployment command failed".into());
    }
    String::from_utf8(output.stdout).map_err(|e| e.to_string())
}

pub fn manifest(target: &DockerComposeConfig, digest: &str) -> Value {
    let mut service = json!({"image":digest,"ports":[if target.daemon_url.starts_with("unix://") {format!("127.0.0.1:{}:{}",target.port,target.container_port)} else {format!("{}:{}",target.port,target.container_port)}],"restart":"unless-stopped","environment":{"IMAGE_DIGEST":digest}});
    let mut result = json!({"services":{target.service.clone():service.clone()}});
    if let Some(volume) = &target.volume_name {
        service["volumes"] = json!([format!("{volume}:/data")]);
        result["services"][&target.service] = service;
        result["volumes"] = json!({volume.clone():{}});
    }
    result
}

fn deploy(
    target: &DockerComposeConfig,
    digest: &str,
    commit: &str,
    tree: &str,
) -> Result<(), String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|e| e.to_string())?;
    deploy_with(
        target,
        digest,
        commit,
        tree,
        &|args| docker(target, args),
        &|url| {
            client
                .get(url)
                .send()
                .is_ok_and(|response| response.status().is_success())
        },
    )
}

fn verified_image(
    target: &DockerComposeConfig,
    digest: &str,
    commit: &str,
    tree: &str,
    run: &dyn Fn(&[&str]) -> Result<String, String>,
) -> Result<Value, String> {
    if !crate::git::valid_sha(commit) || !crate::git::valid_sha(tree) {
        return Err("invalid signed source identity".into());
    }
    let pull_ref = if let Some(authority) = &target.registry_transport {
        let (_, rest) = digest
            .split_once('/')
            .ok_or("invalid canonical registry image")?;
        format!("{authority}/{rest}")
    } else {
        digest.into()
    };
    run(&["pull", &pull_ref])?;
    let image_raw = run(&["image", "inspect", &pull_ref])?;
    let image: Value = serde_json::from_str(&image_raw).map_err(|e| e.to_string())?;
    if image
        .pointer("/0/Id")
        .and_then(Value::as_str)
        .is_none_or(|id| {
            !id.strip_prefix("sha256:").is_some_and(|h| {
                h.len() == 64
                    && h.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        })
        || !image
            .pointer("/0/RepoDigests")
            .and_then(Value::as_array)
            .is_some_and(|digests| {
                digests.iter().any(|value| {
                    value.as_str().is_some_and(|v| {
                        v == pull_ref
                            && v.rsplit_once("@sha256:").map(|(_, hash)| hash)
                                == digest.rsplit_once("@sha256:").map(|(_, hash)| hash)
                    })
                })
            })
        || image
            .pointer("/0/Config/Labels/org.opencontainers.image.revision")
            .and_then(Value::as_str)
            != Some(commit)
        || image
            .pointer("/0/Config/Labels/sh.horde.tree")
            .and_then(Value::as_str)
            != Some(tree)
    {
        return Err("container image lacks matching immutable source provenance".into());
    }
    Ok(image)
}

fn deploy_with(
    target: &DockerComposeConfig,
    digest: &str,
    commit: &str,
    tree: &str,
    run: &dyn Fn(&[&str]) -> Result<String, String>,
    healthy: &dyn Fn(&str) -> bool,
) -> Result<(), String> {
    let file = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    let image = verified_image(target, digest, commit, tree, run)?;
    let image_id = image
        .pointer("/0/Id")
        .and_then(Value::as_str)
        .ok_or("verified image ID missing")?;
    let mut compose = manifest(target, image_id);
    compose["services"][&target.service]["environment"]["IMAGE_DIGEST"] = json!(digest);
    let env = runtime_environment(target, &|name| std::env::var(name).ok())?;
    let environment = compose["services"][&target.service]["environment"]
        .as_object_mut()
        .ok_or("deployment environment missing")?;
    environment.insert("BUILT_COMMIT".into(), Value::String(commit.into()));
    for (key, value) in env {
        environment.insert(key, Value::String(value.replace('$', "$$")));
    }
    serde_json::to_writer(&file, &compose).map_err(|e| e.to_string())?;
    let path = file
        .path()
        .to_str()
        .ok_or("invalid Compose manifest path")?;
    // --no-build is intentional even though the generated manifest has no build key.
    run(&[
        "compose",
        "--project-name",
        &target.project_name,
        "--file",
        path,
        "up",
        "--detach",
        "--no-build",
        "--pull",
        "never",
        &target.service,
    ])?;
    let id = run(&[
        "compose",
        "--project-name",
        &target.project_name,
        "--file",
        path,
        "ps",
        "--quiet",
        &target.service,
    ])?;
    if id.trim().is_empty() || id.lines().count() != 1 {
        return Err("deployment container missing or ambiguous".into());
    }
    let raw = run(&["inspect", id.trim()])?;
    let info: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    if info.pointer("/0/Config/Image").and_then(Value::as_str) != Some(image_id)
        || info.pointer("/0/State/Running").and_then(Value::as_bool) != Some(true)
    {
        return Err("running container differs from reviewed digest".into());
    }
    if info.pointer("/0/Image") != image.pointer("/0/Id") {
        return Err("running container image differs from verified image".into());
    }
    let url = format!(
        "http://{}:{}{}",
        target.health_host, target.port, target.health_path
    );
    for attempt in 0..10 {
        if healthy(&url) {
            return Ok(());
        }
        if attempt < 9 {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    Err("Docker deployment health check failed".into())
}

fn preview_target(target: &DockerComposeConfig) -> DockerComposeConfig {
    let mut preview_target = target.clone();
    preview_target.project_name = format!("{}-preview", target.project_name);
    preview_target.port = target.preview_port;
    preview_target.volume_name = target
        .volume_name
        .as_ref()
        .map(|name| format!("{name}-preview"));
    preview_target
}

pub fn preview(
    checkpoint: &Checkpoint,
    project: &ProjectConfig,
    store: &Store,
    id: &str,
) -> Result<PreviewRecord, Box<dyn Error>> {
    let target = project
        .docker_compose
        .as_ref()
        .ok_or("Docker target missing")?;
    let digest = checkpoint
        .artifact_digest
        .as_deref()
        .ok_or("signed artifact missing")?;
    let sha = digest
        .strip_prefix(&format!("{}@sha256:", project.allowed_image_prefix))
        .ok_or("artifact outside configured registry")?;
    if sha.len() != 64
        || !sha.bytes().all(|b| b.is_ascii_hexdigit())
        || checkpoint
            .tree_sha
            .as_deref()
            .is_none_or(|tree| !crate::git::valid_sha(tree))
        || checkpoint
            .expected_main_head
            .as_deref()
            .is_none_or(|head| !crate::git::valid_sha(head))
        || checkpoint.build_id.as_deref().is_none_or(str::is_empty)
        || checkpoint.thread_id.as_deref().is_none_or(str::is_empty)
        || checkpoint.brief_id.as_deref().is_none_or(str::is_empty)
        || !project
            .required_checks
            .iter()
            .all(|check| checkpoint.passed_checks.contains(check))
    {
        return Err("preview requires signed source, build identity and required checks".into());
    }
    let repo = GitRepo::open_with_auth(
        &project.git_remote,
        &project.main_branch,
        &checkpoint.branch_ref,
        project.git_bearer_token_env.as_deref(),
    )?;
    let (main, branch) = repo.refresh_heads()?;
    if branch != checkpoint.commit_sha
        || checkpoint.expected_main_head.as_deref() != Some(main.as_str())
        || checkpoint.tree_sha.as_deref() != Some(repo.tree(&branch)?.as_str())
        || !repo.is_descendant(&main, &branch)
    {
        return Err("preview source moved or did not integrate main".into());
    }
    if let Some(prior) = store.get_preview(id)? {
        if prior.artifact_digest.as_deref() != Some(digest) || prior.build_id != checkpoint.build_id
        {
            return Err("checkpoint preview already bound to another artifact".into());
        }
        if prior.state == PreviewState::Ready {
            return Ok(prior);
        }
        if prior.state == PreviewState::Held {
            return Err("preview is held".into());
        }
    }
    if store.has_other_active_preview_run(
        &checkpoint.tenant_id,
        &checkpoint.project_id,
        &checkpoint.run_id,
    )? {
        return Err("project preview slot is occupied by another open Run".into());
    }
    let mut record = PreviewRecord {
        schema_version: 1,
        preview_id: id.into(),
        tenant_id: checkpoint.tenant_id.clone(),
        project_id: checkpoint.project_id.clone(),
        thread_id: checkpoint.thread_id.clone().unwrap_or_default(),
        brief_id: checkpoint.brief_id.clone().unwrap_or_default(),
        run_id: checkpoint.run_id.clone(),
        branch_ref: checkpoint.branch_ref.clone(),
        commit_sha: checkpoint.commit_sha.clone(),
        validation_id: checkpoint.validation_id.clone(),
        artifact_digest: Some(digest.into()),
        build_id: checkpoint.build_id.clone(),
        url: None,
        state: PreviewState::Deploying,
        reason: None,
        updated_at: chrono::Utc::now().to_rfc3339(),
    };
    store.put_preview(&record)?;
    // A single active Run per configured local project uses this stable preview slot.
    // Hold all older project previews before changing its deployment.
    store.hold_other_project_previews(&checkpoint.tenant_id, &checkpoint.project_id, id)?;
    let preview_target = preview_target(target);
    match deploy(
        &preview_target,
        digest,
        &checkpoint.commit_sha,
        checkpoint.tree_sha.as_deref().unwrap_or(""),
    ) {
        Ok(()) => {
            record.state = PreviewState::Ready;
            record.url = Some(target.preview_url.clone());
        }
        Err(_) => {
            record.state = PreviewState::RetryableFailure;
            record.reason = Some("preview deployment or health failed".into());
        }
    }
    record.updated_at = chrono::Utc::now().to_rfc3339();
    store.put_preview(&record)?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn manifest_only_references_existing_digest_and_scoped_volume() {
        let target = DockerComposeConfig {
            registry_transport: None,
            daemon_url: "tcp://docker:2375".into(),
            project_name: "local-notes".into(),
            service: "app".into(),
            port: 17422,
            preview_port: 17432,
            container_port: 8080,
            health_host: "docker".into(),
            preview_url: "http://localhost:17430".into(),
            health_path: "/health".into(),
            volume_name: Some("notes".into()),
            runtime_env: Default::default(),
        };
        let manifest = manifest(&target, "registry:5000/notes@sha256:abc");
        assert!(manifest["services"]["app"].get("build").is_none());
        assert_eq!(
            manifest["services"]["app"]["image"],
            "registry:5000/notes@sha256:abc"
        );
        assert_eq!(manifest["services"]["app"]["volumes"][0], "notes:/data");
    }
    #[test]
    fn deployment_never_builds_and_rejects_wrong_image_provenance() {
        use std::cell::RefCell;
        let target = DockerComposeConfig {
            registry_transport: None,
            daemon_url: "tcp://docker:2375".into(),
            project_name: "local-hello".into(),
            service: "app".into(),
            port: 17420,
            preview_port: 17430,
            container_port: 8080,
            health_host: "docker".into(),
            preview_url: "http://localhost:17430".into(),
            health_path: "/health".into(),
            volume_name: None,
            runtime_env: Default::default(),
        };
        let calls = RefCell::new(Vec::<Vec<String>>::new());
        let digest = format!("registry:5000/hello@sha256:{}", "a".repeat(64));
        let commit = "b".repeat(40);
        let tree = "c".repeat(40);
        let runner = |args: &[&str]| -> Result<String, String> {
            calls
                .borrow_mut()
                .push(args.iter().map(|s| s.to_string()).collect());
            if args.first() == Some(&"pull") {
                return Ok(String::new());
            }
            if args.contains(&"up") {
                return Ok(String::new());
            }
            if args.contains(&"ps") {
                return Ok("container-id".into());
            }
            if args.first() == Some(&"image") {
                return Ok(json!([{"Id":"sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd","RepoDigests":[digest],"Config":{"Labels":{"org.opencontainers.image.revision":commit,"sh.horde.tree":tree}}}]).to_string());
            }
            Ok(
                json!([{"Image":"sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd","Config":{"Image":"sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd"},"State":{"Running":true}}])
                    .to_string(),
            )
        };
        deploy_with(&target, &digest, &commit, &tree, &runner, &|_| true).unwrap();
        assert!(
            calls
                .borrow()
                .iter()
                .all(|args| !args.iter().any(|arg| arg == "build"))
        );
        assert!(
            calls
                .borrow()
                .iter()
                .any(|args| args.iter().any(|arg| arg == "--no-build"))
        );
        assert!(deploy_with(&target, &digest, "wrong-commit", &tree, &runner, &|_| true).is_err());
    }
    #[test]
    fn notes_preview_writes_cannot_reuse_the_production_volume() {
        let production = DockerComposeConfig {
            registry_transport: None,
            daemon_url: "tcp://docker:2375".into(),
            project_name: "local-notes".into(),
            service: "app".into(),
            port: 17422,
            preview_port: 17432,
            container_port: 8080,
            health_host: "docker".into(),
            preview_url: "http://localhost:17432".into(),
            health_path: "/health".into(),
            volume_name: Some("notes".into()),
            runtime_env: Default::default(),
        };
        let preview = preview_target(&production);
        let production_manifest = manifest(&production, "registry:5000/notes@sha256:abc");
        let preview_manifest = manifest(&preview, "registry:5000/notes@sha256:abc");
        assert_ne!(preview.project_name, production.project_name);
        assert_eq!(
            preview_manifest["services"]["app"]["volumes"][0],
            "notes-preview:/data"
        );
        assert_eq!(
            production_manifest["services"]["app"]["volumes"][0],
            "notes:/data"
        );
        assert!(
            preview_manifest["volumes"]["notes-preview"]
                .get("external")
                .is_none()
        );
        assert!(
            preview_manifest["volumes"]["notes-preview"]
                .get("name")
                .is_none()
        );
        assert_ne!(preview.port, production.port);
        // Compose prefixes these non-external volume keys with each project.
        // Exercise independent SQLite files at those resulting storage roots.
        let dir = tempfile::tempdir().unwrap();
        let prod_root = dir.path().join(format!(
            "{}_{}",
            production.project_name,
            production.volume_name.unwrap()
        ));
        let preview_root = dir.path().join(format!(
            "{}_{}",
            preview.project_name,
            preview.volume_name.unwrap()
        ));
        std::fs::create_dir_all(&prod_root).unwrap();
        std::fs::create_dir_all(&preview_root).unwrap();
        let prod = rusqlite::Connection::open(prod_root.join("notes.db")).unwrap();
        let preview_db = rusqlite::Connection::open(preview_root.join("notes.db")).unwrap();
        prod.execute_batch("CREATE TABLE notes(body TEXT); INSERT INTO notes VALUES ('released');")
            .unwrap();
        preview_db
            .execute_batch(
                "CREATE TABLE notes(body TEXT); INSERT INTO notes VALUES ('preview edit');",
            )
            .unwrap();
        assert_eq!(
            prod.query_row("SELECT body FROM notes", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "released"
        );
    }
    #[test]
    fn application_environment_is_explicit_and_missing_values_fail_before_deploy() {
        let target = DockerComposeConfig {
            registry_transport: None,
            daemon_url: "tcp://docker:2375".into(),
            project_name: "foundry-system".into(),
            service: "app".into(),
            port: 17320,
            preview_port: 17330,
            container_port: 8080,
            health_host: "docker".into(),
            preview_url: "http://localhost:17330".into(),
            health_path: "/healthz".into(),
            volume_name: Some("signals-preview".into()),
            runtime_env: std::collections::BTreeMap::from([(
                "TENANT_TOKENS_JSON".into(),
                "SIGNALS_PREVIEW_TENANT_TOKENS_JSON".into(),
            )]),
        };
        let values = runtime_environment(&target, &|name| match name {
            "SIGNALS_PREVIEW_TENANT_TOKENS_JSON" => Some("private configured value".into()),
            "RELEASES_API_TOKEN" => Some("must not forward".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(values.len(), 1);
        assert!(values.contains_key("TENANT_TOKENS_JSON"));
        assert!(!values.contains_key("RELEASES_API_TOKEN"));
        assert!(runtime_environment(&target, &|_| None).is_err());
    }
    #[test]
    fn deployment_identity_is_automatic_and_not_configurable() {
        let mut target = DockerComposeConfig {
            registry_transport: None,
            daemon_url: "tcp://docker:2375".into(),
            project_name: "local-hello".into(),
            service: "app".into(),
            port: 17420,
            preview_port: 17430,
            container_port: 8080,
            health_host: "docker".into(),
            preview_url: "http://localhost:17430".into(),
            health_path: "/healthz".into(),
            volume_name: None,
            runtime_env: Default::default(),
        };
        assert_eq!(
            manifest(&target, "registry:5000/hello@sha256:accepted")["services"]["app"]["environment"]
                ["IMAGE_DIGEST"],
            "registry:5000/hello@sha256:accepted"
        );
        target
            .runtime_env
            .insert("IMAGE_DIGEST".into(), "FORGED".into());
        assert!(runtime_environment(&target, &|_| Some("forged".into())).is_err());
    }
    #[test]
    fn host_registry_transport_verifies_the_signed_digest_and_deploys_only_image_id() {
        use std::cell::RefCell;
        let target = DockerComposeConfig {
            daemon_url: "unix:///var/run/docker.sock".into(),
            registry_transport: Some("127.0.0.1:17450".into()),
            project_name: "local-nativehost".into(),
            service: "app".into(),
            port: 17420,
            preview_port: 17430,
            container_port: 8080,
            health_host: "127.0.0.1".into(),
            preview_url: "http://127.0.0.1:17430".into(),
            health_path: "/healthz".into(),
            volume_name: None,
            runtime_env: Default::default(),
        };
        let digest = format!("registry:5000/local/app@sha256:{}", "a".repeat(64));
        let pull = format!("127.0.0.1:17450/local/app@sha256:{}", "a".repeat(64));
        let image_id = format!("sha256:{}", "d".repeat(64));
        let commit = "b".repeat(40);
        let tree = "c".repeat(40);
        let captured = RefCell::new(None);
        let runner = |a: &[&str]| -> Result<String, String> {
            if a[0] == "pull" {
                assert_eq!(a[1], pull);
                return Ok(String::new());
            }
            if a[0] == "image" {
                return Ok(json!([{"Id":image_id,"RepoDigests":[pull],"Config":{"Labels":{"org.opencontainers.image.revision":commit,"sh.horde.tree":tree}}}]).to_string());
            }
            if a.contains(&"up") {
                assert!(a.windows(2).any(|p| p == ["--pull", "never"]));
                let path = a.iter().position(|v| *v == "--file").unwrap() + 1;
                *captured.borrow_mut() = Some(
                    serde_json::from_reader::<_, Value>(std::fs::File::open(a[path]).unwrap())
                        .unwrap(),
                );
                return Ok(String::new());
            }
            if a.contains(&"ps") {
                return Ok("container-id".into());
            }
            Ok(
                json!([{"Image":image_id,"Config":{"Image":image_id},"State":{"Running":true}}])
                    .to_string(),
            )
        };
        deploy_with(&target, &digest, &commit, &tree, &runner, &|_| true).unwrap();
        let compose = captured.borrow();
        let compose = compose.as_ref().unwrap();
        assert_eq!(compose["services"]["app"]["image"], image_id);
        assert_eq!(
            compose["services"]["app"]["environment"]["IMAGE_DIGEST"],
            digest
        );
        assert_eq!(
            compose["services"]["app"]["ports"][0],
            "127.0.0.1:17420:8080"
        );
        let wrong = |a: &[&str]| -> Result<String, String> {
            if a[0] == "pull" {
                Ok(String::new())
            } else {
                Ok(json!([{"Id":image_id,"RepoDigests":[format!("127.0.0.1:17450/local/app@sha256:{}","e".repeat(64))],"Config":{"Labels":{"org.opencontainers.image.revision":commit,"sh.horde.tree":tree}}}]).to_string())
            }
        };
        assert!(verified_image(&target, &digest, &commit, &tree, &wrong).is_err());
    }
}
