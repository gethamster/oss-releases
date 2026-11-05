//! Reuse the GitHub outbox for independently managed, published source builds.
use super::*;
use crate::{
    config::GitHubConfig,
    managed::{Build, Mode},
    source::Provider,
};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedMirror {
    pub tenant_id: String,
    pub project_id: String,
    pub github: GitHubConfig,
}

fn projects(store: &Store, mirrors: &[ManagedMirror]) -> Result<Config> {
    let mut projects = Vec::new();
    let mut scopes = std::collections::BTreeSet::new();
    for mirror in mirrors {
        if !scopes.insert((&mirror.tenant_id, &mirror.project_id)) {
            return Err("duplicate managed source mirror".into());
        }
        mirror.github.validate()?;
        let project = store
            .managed_project(&mirror.tenant_id, &mirror.project_id)?
            .ok_or("managed source mirror has no registered project")?;
        project.source.validate()?;
        if !matches!(project.source.provider, Provider::OurGit)
            || project.source.credential_env.is_none()
        {
            return Err("managed source mirror requires an Our Git source".into());
        }
        // The existing transport uses only these source fields. No deployment
        // target is constructed or invoked by source synchronization.
        projects.push(ProjectConfig {
            tenant_id: mirror.tenant_id.clone(),
            project_id: mirror.project_id.clone(),
            git_remote: project.source.remote,
            github: Some(mirror.github.clone()),
            atomic_git_http: true,
            git_bearer_token_env: project.source.credential_env,
            main_branch: project.source.branch,
            required_checks: Vec::new(),
            allowed_image_prefix: String::new(),
            cloud_run: Default::default(),
            docker_compose: None,
            native_process: None,
        });
    }
    Ok(Config { projects })
}

pub fn configure_managed(store: &Store, mirrors: &[ManagedMirror]) -> Result<()> {
    configure(store, &projects(store, mirrors)?)
}

pub fn tick_managed(store: &Store, mirrors: &[ManagedMirror]) -> Result<()> {
    let config = projects(store, mirrors)?;
    for project in &config.projects {
        if !project.github.as_ref().is_some_and(|github| github.enabled) {
            continue;
        }
        let selected = store
            .managed_project(&project.tenant_id, &project.project_id)?
            .ok_or("managed source project disappeared")?;
        if !matches!(selected.mode, Mode::Publish | Mode::Deploy) {
            continue;
        }
        let mut statement = store.conn.prepare(
            "SELECT DISTINCT b.record_json FROM managed_builds b JOIN managed_publications p
             ON p.tenant_id=b.tenant_id AND p.project_id=b.project_id
             AND json_extract(p.record_json,'$.build_id')=b.id
             WHERE b.tenant_id=?1 AND b.project_id=?2
             AND json_extract(b.record_json,'$.state')='succeeded'
             AND json_extract(p.record_json,'$.state')='succeeded'",
        )?;
        let rows = statement.query_map(params![project.tenant_id, project.project_id], |r| {
            r.get::<_, String>(0)
        })?;
        for row in rows {
            let build: Build = serde_json::from_str(&row?)?;
            if selected.accepts_build(&build) {
                store.conn.execute(
                    "INSERT OR IGNORE INTO github_publications(tenant,project,id,sha) VALUES(?1,?2,?3,?4)",
                    params![project.tenant_id, project.project_id, build.id, build.source.commit_sha],
                )?;
            }
        }
    }
    tick(store, &config)
}
