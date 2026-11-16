//! Private worker entrypoint for a fenced publication or deployment attempt.
use clap::Args;
use releases::{
    managed::{Action, ActionState, ArtifactStore, Build, DaggerRunner},
    source::Snapshot,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    io::Read,
    path::{Component, PathBuf},
    time::Duration,
};

#[derive(Args)]
pub struct Execute {
    #[arg(long)]
    build: PathBuf,
    #[arg(long)]
    action: PathBuf,
    #[arg(long)]
    source_archive: PathBuf,
    #[arg(long)]
    inputs: PathBuf,
    #[arg(long)]
    artifact_spool: PathBuf,
    #[arg(long)]
    dagger: PathBuf,
    #[arg(long)]
    engine: String,
    #[arg(long)]
    result: PathBuf,
    #[arg(long,default_value_t=900,value_parser=clap::value_parser!(u64).range(1..=3540))]
    timeout_seconds: u64,
    #[arg(long)]
    transfer_stdin: bool,
}
impl Execute {
    pub fn run(&self) -> Result<(), Box<dyn Error>> {
        let build: Build = crate::managed_worker::read_json(&self.build)?;
        let action: Action = crate::managed_worker::read_json(&self.action)?;
        let _lock = crate::managed_worker::lock_result(&self.result)?;
        let spool =
            ArtifactStore::open(&self.artifact_spool, releases::managed::MAX_ARTIFACT_BYTES)?;
        if self.result.try_exists()? {
            let result: Action = crate::managed_worker::read_json(&self.result)?;
            if result.id != action.id
                || result.attempt != action.attempt
                || result.artifacts != action.artifacts
                || !matches!(result.state, ActionState::Succeeded | ActionState::Failed)
            {
                return Err("post-build result identity differs".into());
            }
            for log in &result.logs {
                spool.verify(&build.source.tenant_id, &build.source.project_id, log)?;
            }
            println!("{}", serde_json::to_string(&result)?);
            return Ok(());
        }
        let snapshot =
            Snapshot::from_archive(build.source.clone(), fs::File::open(&self.source_archive)?)?;
        let verified = tempfile::tempdir()?;
        let root = self.inputs.canonicalize()?;
        let mut total = 0u64;
        if action.artifacts.len() > 1024 {
            return Err("too many input artifacts".into());
        }
        for artifact in action.artifacts.iter().filter(|_| !self.transfer_stdin) {
            let relative = std::path::Path::new(&artifact.name);
            if relative.is_absolute()
                || relative
                    .components()
                    .any(|p| !matches!(p, Component::Normal(_)))
            {
                return Err("invalid input artifact path".into());
            }
            let path = root.join(relative);
            if !fs::symlink_metadata(&path)?.is_file() || !path.canonicalize()?.starts_with(&root) {
                return Err("input artifact escapes its directory".into());
            }
            let mut input = fs::File::open(&path)?;
            total = total
                .checked_add(input.metadata()?.len())
                .ok_or("artifact size overflow")?;
            if input.metadata()?.len() != artifact.size
                || total > releases::managed::MAX_ARTIFACT_BYTES
            {
                return Err("input artifact size differs".into());
            }
            let mut hash = Sha256::new();
            let mut buffer = [0; 65536];
            loop {
                let count = input.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hash.update(&buffer[..count]);
            }
            if hex::encode(hash.finalize()) != artifact.sha256 {
                return Err("input artifact digest differs".into());
            }
            let target = verified.path().join(relative);
            fs::create_dir_all(target.parent().ok_or("artifact has no parent")?)?;
            fs::copy(path, target)?;
        }
        let mut bytes = Vec::new();
        std::io::stdin()
            .take(512 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 512 * 1024 {
            return Err("post-build secret input exceeds limit".into());
        }
        let (secrets, transfer) = if self.transfer_stdin {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Input {
                secrets: BTreeMap<String, String>,
                transfer: releases::managed::BuildTransfer,
            }
            let input: Input =
                serde_json::from_slice(&bytes).map_err(|_| "invalid action transfer input")?;
            let expected: BTreeMap<_, _> = action.artifacts.iter().map(|a| (&a.name, a)).collect();
            let actual: BTreeMap<_, _> = input
                .transfer
                .artifacts
                .values()
                .map(|a| (&a.artifact.name, &a.artifact))
                .collect();
            if expected != actual {
                return Err("action transfer artifacts differ".into());
            }
            (input.secrets, Some(input.transfer))
        } else {
            (
                serde_json::from_slice(&bytes).map_err(|_| "invalid post-build secret input")?,
                None,
            )
        };
        let runner = DaggerRunner::new(
            self.dagger.clone(),
            self.engine.clone(),
            Duration::from_secs(self.timeout_seconds),
            releases::managed::MAX_ARTIFACT_BYTES,
        )?;
        let runner = match transfer {
            Some(transfer) => runner.with_transfer(transfer),
            None => runner,
        };
        let result = runner.execute_action(
            &snapshot,
            &build,
            &action,
            verified.path(),
            &spool,
            &secrets,
        )?;
        let parent = self.result.parent().ok_or("result has no parent")?;
        let mut output = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(output.as_file_mut(), &result)?;
        output.as_file().sync_all()?;
        output.persist_noclobber(&self.result)?;
        println!("{}", serde_json::to_string(&result)?);
        Ok(())
    }
}
