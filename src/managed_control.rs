//! Trusted controller commands; lease capabilities never enter worker requests.
use crate::managed_worker::read_json;
use clap::Args;
use releases::{
    managed::{ArtifactStore, Build, Claim, Execution, Mode, Project, State},
    store::Store,
};
use std::{error::Error, path::PathBuf};

#[derive(Args)]
pub struct ClaimArgs {
    #[arg(long)]
    config: PathBuf,
    #[arg(long)]
    database: PathBuf,
    #[arg(long)]
    build: String,
    #[arg(long)]
    worker: String,
    #[arg(long)]
    output: PathBuf,
    #[arg(long, default_value_t = 3600, value_parser = clap::value_parser!(i64).range(1..=3600))]
    lease_seconds: i64,
}

#[derive(Args)]
pub struct Complete {
    #[arg(long)]
    database: PathBuf,
    #[arg(long)]
    claim: PathBuf,
    #[arg(long)]
    result: PathBuf,
    #[arg(long)]
    artifact_spool: PathBuf,
}

fn configured(project: &Project, build: &Build) -> bool {
    let config = &build.configuration;
    let source = &build.source;
    project.mode == config.mode
        && project.revision == config.revision
        && project.source.tenant_id == source.tenant_id
        && project.source.project_id == source.project_id
        && project.source.repository_id == config.repository_id
        && project.source.branch == config.branch
        && project.recipe == config.recipe
        && project.platform == config.platform
        && project.required_checks == config.required_checks
}

impl ClaimArgs {
    pub fn run(&self) -> Result<(), Box<dyn Error>> {
        let project: Project = read_json(&self.config)?;
        if project.mode == Mode::Disabled {
            println!("null");
            return Ok(());
        }
        let store = Store::open(&self.database)?;
        let source = &project.source;
        let build = store
            .find_build(&source.tenant_id, &source.project_id, &self.build)?
            .ok_or("build not found in project")?;
        if !configured(&project, &build) {
            return Err("queued build no longer matches the project configuration".into());
        }
        if !matches!(build.state, State::Queued | State::Running) {
            println!("null");
            return Ok(());
        }
        let now = chrono::Utc::now().timestamp();
        if self.output.try_exists()? {
            let claim: Claim = read_json(&self.output)?;
            if claim.build != build
                || !store.renew_build(
                    &source.tenant_id,
                    &source.project_id,
                    &self.build,
                    &claim.token,
                    now,
                    self.lease_seconds,
                )?
            {
                return Err("saved controller lease expired or belongs to different work".into());
            }
            println!("{}", serde_json::to_string(&build)?);
            return Ok(());
        }
        let parent = self
            .output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let mut output = tempfile::NamedTempFile::new_in(parent)?;
        let Some(claim) = store.claim_build(
            &source.tenant_id,
            &source.project_id,
            &self.build,
            &self.worker,
            now,
            self.lease_seconds,
        )?
        else {
            println!("null");
            return Ok(());
        };
        serde_json::to_writer(output.as_file_mut(), &claim)?;
        output.as_file().sync_all()?;
        output.persist_noclobber(&self.output)?;
        println!("{}", serde_json::to_string(&claim.build)?);
        Ok(())
    }
}

impl Complete {
    pub fn run(&self) -> Result<(), Box<dyn Error>> {
        let claim: Claim = read_json(&self.claim)?;
        let result: Execution = read_json(&self.result)?;
        let spool = ArtifactStore::open(&self.artifact_spool, 256 * 1024 * 1024)?;
        let receipt = Store::open(&self.database)?.finish_execution(&claim, result, &spool)?;
        println!("{}", serde_json::to_string(&receipt)?);
        Ok(())
    }
}
