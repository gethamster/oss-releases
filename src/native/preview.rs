use super::{artifact, deploy};
use crate::{
    config::ProjectConfig,
    git::GitRepo,
    model::{Checkpoint, PreviewRecord, PreviewState},
    store::Store,
};
use std::error::Error;
pub fn preview(
    c: &Checkpoint,
    p: &ProjectConfig,
    store: &Store,
    id: &str,
) -> Result<PreviewRecord, Box<dyn Error>> {
    let target = p.native_process.as_ref().ok_or("native target missing")?;
    let a = artifact(c)?;
    if c.thread_id.as_deref().is_none_or(str::is_empty)
        || c.brief_id.as_deref().is_none_or(str::is_empty)
        || c.expected_main_head
            .as_deref()
            .is_none_or(|v| !crate::git::valid_sha(v))
        || !p
            .required_checks
            .iter()
            .all(|check| c.passed_checks.contains(check))
    {
        return Err("native preview lacks source, conversation, or required checks".into());
    }
    let repo = GitRepo::open_with_auth(
        &p.git_remote,
        &p.main_branch,
        &c.branch_ref,
        p.git_bearer_token_env.as_deref(),
    )?;
    let (main, branch) = repo.refresh_heads()?;
    if branch != c.commit_sha
        || c.expected_main_head.as_deref() != Some(main.as_str())
        || a.source.tree != repo.tree(&branch)?
        || !repo.is_descendant(&main, &branch)
    {
        return Err("native preview source moved or did not integrate main".into());
    }
    if let Some(prior) = store.get_preview(id)? {
        if prior.artifact_digest.as_deref() != Some(a.digest.as_str())
            || prior.build_id != c.build_id
        {
            return Err("preview already bound to another native artifact".into());
        }
        if prior.state == PreviewState::Held {
            return Err("preview is held".into());
        }
    }
    if store.has_other_active_preview_run(&c.tenant_id, &c.project_id, &c.run_id)? {
        return Err("project preview slot is occupied by another open Run".into());
    }
    let mut record = PreviewRecord {
        schema_version: 1,
        preview_id: id.into(),
        tenant_id: c.tenant_id.clone(),
        project_id: c.project_id.clone(),
        thread_id: c.thread_id.clone().unwrap_or_default(),
        brief_id: c.brief_id.clone().unwrap_or_default(),
        run_id: c.run_id.clone(),
        branch_ref: c.branch_ref.clone(),
        commit_sha: c.commit_sha.clone(),
        validation_id: c.validation_id.clone(),
        artifact_digest: Some(a.digest.clone()),
        build_id: c.build_id.clone(),
        url: None,
        state: PreviewState::Deploying,
        reason: None,
        updated_at: chrono::Utc::now().to_rfc3339(),
    };
    store.put_preview(&record)?;
    store.hold_other_project_previews(&c.tenant_id, &c.project_id, id)?;
    match deploy(target, c, true) {
        Ok(()) => {
            record.state = PreviewState::Ready;
            record.url = Some(format!("http://127.0.0.1:{}", target.preview_port));
        }
        Err(_) => {
            record.state = PreviewState::RetryableFailure;
            record.reason = Some("native preview deployment or identity/readiness failed".into());
        }
    }
    record.updated_at = chrono::Utc::now().to_rfc3339();
    store.put_preview(&record)?;
    Ok(record)
}
