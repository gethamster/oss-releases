//! Private command-line boundary between the controller and a build sandbox.
use clap::Args;
use releases::{
    managed::{ArtifactStore, Build, DaggerRunner, Execution, Project},
    source::Snapshot,
    store::Store,
};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Args, Clone)]
pub struct Archive {
    #[arg(long)]
    config: PathBuf,
    #[arg(long)]
    database: PathBuf,
    #[arg(long)]
    tenant: String,
    #[arg(long)]
    project: String,
    #[arg(long)]
    build: String,
    #[arg(long)]
    output: PathBuf,
}

#[derive(Args)]
pub struct Execute {
    #[arg(long)]
    build: PathBuf,
    #[arg(long)]
    source_archive: PathBuf,
    /// Operator-installed uncompressed tar archive for dependency preparation.
    #[arg(long)]
    preparation_module: Option<PathBuf>,
    /// Verified archive of the target thread image, supplied by the controller.
    #[arg(long)]
    preparation_base_image: Option<PathBuf>,
    #[arg(long)]
    source_inputs: Option<PathBuf>,
    #[arg(long)]
    artifact_inputs: Option<PathBuf>,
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
    /// Read resolved secrets from stdin; never from argv or a control file.
    #[arg(long)]
    secrets_stdin: bool,
    /// Read source access and upload capabilities together with build secrets.
    #[arg(long)]
    transfer_stdin: bool,
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, Box<dyn Error>> {
    let mut data = Vec::new();
    fs::File::open(path)?
        .take(8 * 1024 * 1024 + 1)
        .read_to_end(&mut data)?;
    if data.len() > 8 * 1024 * 1024 {
        return Err("worker control file exceeds its limit".into());
    }
    Ok(serde_json::from_slice(&data)?)
}

fn stage(path: &Path) -> Result<tempfile::NamedTempFile, Box<dyn Error>> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Ok(tempfile::NamedTempFile::new_in(parent)?)
}

impl Archive {
    pub fn run(&self) -> Result<(), Box<dyn Error>> {
        let project: Project = read_json(&self.config)?;
        let store = Store::open(&self.database)?;
        let build = store
            .find_build(&self.tenant, &self.project, &self.build)?
            .ok_or("build not found in project")?;
        if project.source.tenant_id != build.source.tenant_id
            || project.source.project_id != build.source.project_id
            || project.source.repository_id != build.source.repository_id
            || format!("refs/heads/{}", project.source.branch) != build.source.branch_ref
        {
            return Err("source configuration differs from the queued build".into());
        }
        if self.output.try_exists()? {
            Snapshot::from_archive(build.source.clone(), fs::File::open(&self.output)?)?;
        } else {
            let snapshot = store.checkout_source(&project.source, &build.source, false)?;
            let mut output = stage(&self.output)?;
            snapshot.archive(output.as_file_mut())?;
            output.as_file().sync_all()?;
            if let Err(error) = output.persist_noclobber(&self.output) {
                if error.error.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(error.error.into());
                }
                Snapshot::from_archive(build.source.clone(), fs::File::open(&self.output)?)?;
            }
        }
        let mut input = fs::File::open(&self.output)?;
        let mut hash = Sha256::new();
        let mut buffer = [0; 65536];
        loop {
            let n = input.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
        println!(
            "{}",
            serde_json::json!({"buildId":build.id,"sha256":hex::encode(hash.finalize()),"bytes":input.metadata()?.len()})
        );
        Ok(())
    }
}

impl Execute {
    pub fn run(&self) -> Result<(), Box<dyn Error>> {
        let build: Build = read_json(&self.build)?;
        // Keep the lock inode for the lifetime of this result directory. Removing it
        // would allow a retry to lock a new inode while another process still owns it.
        let _lock = lock_result(&self.result)?;
        let spool =
            ArtifactStore::open(&self.artifact_spool, releases::managed::MAX_ARTIFACT_BYTES)?;
        if self.result.try_exists()? {
            let execution: Execution = read_json(&self.result)?;
            if self.transfer_stdin {
                execution.verify_metadata(&build)?;
            } else {
                execution.verify(&build, &spool)?;
            }
            println!("{}", serde_json::to_string(&execution)?);
            return Ok(());
        }
        let snapshot =
            Snapshot::from_archive(build.source.clone(), fs::File::open(&self.source_archive)?)?;
        let runner = DaggerRunner::new(
            self.dagger.clone(),
            self.engine.clone(),
            Duration::from_secs(self.timeout_seconds),
            releases::managed::MAX_ARTIFACT_BYTES,
        )?;
        let runner = if build.configuration.preparation.is_some() {
            runner.with_preparation_module(
                &build,
                self.preparation_module
                    .as_deref()
                    .ok_or("preparation module required")?,
            )?
        } else {
            runner
        };
        let runner = if let Some(base) = &self.preparation_base_image {
            runner.with_preparation_base_image(&build, base)?
        } else {
            runner
        };
        let runner = if let Some(inputs) = &self.source_inputs
            && !self.transfer_stdin
        {
            runner.with_source_inputs(&build, inputs)?
        } else {
            runner
        };
        let runner = if let Some(inputs) = &self.artifact_inputs {
            runner.with_artifact_inputs(&build, inputs)?
        } else {
            runner
        };
        let (secrets, transfer) = if self.secrets_stdin || self.transfer_stdin {
            let mut bytes = Vec::new();
            std::io::stdin()
                .take(512 * 1024 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > 512 * 1024 {
                return Err("secret input exceeds its limit".into());
            }
            if self.transfer_stdin {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Input {
                    secrets: std::collections::BTreeMap<String, String>,
                    transfer: releases::managed::BuildTransfer,
                }
                let input: Input =
                    serde_json::from_slice(&bytes).map_err(|_| "invalid transfer input")?;
                (input.secrets, Some(input.transfer))
            } else {
                (
                    serde_json::from_slice(&bytes).map_err(|_| "invalid secret input")?,
                    None,
                )
            }
        } else {
            (std::collections::BTreeMap::new(), None)
        };
        let runner = match transfer {
            Some(transfer) => runner.with_transfer(transfer),
            None => runner,
        };
        let execution = runner.execute_with_secrets(&snapshot, &build, &spool, &secrets)?;
        if self.transfer_stdin {
            execution.verify_metadata(&build)?;
        } else {
            execution.verify(&build, &spool)?;
        }
        let mut output = stage(&self.result)?;
        serde_json::to_writer(output.as_file_mut(), &execution)?;
        output.as_file().sync_all()?;
        let execution = match output.persist_noclobber(&self.result) {
            Ok(_) => execution,
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                let prior: Execution = read_json(&self.result)?;
                if self.transfer_stdin {
                    prior.verify_metadata(&build)?;
                } else {
                    prior.verify(&build, &spool)?;
                }
                prior
            }
            Err(error) => return Err(error.error.into()),
        };
        println!("{}", serde_json::to_string(&execution)?);
        Ok(())
    }
}

pub(crate) struct ResultLock(fs::File);

impl Drop for ResultLock {
    fn drop(&mut self) {
        // A concurrent fork may inherit the descriptor before exec. Unlock
        // explicitly so that child cannot prolong a finished execution's claim.
        let _ = self.0.unlock();
    }
}

pub(crate) fn lock_result(result: &Path) -> Result<ResultLock, Box<dyn Error>> {
    let mut name = result.as_os_str().to_os_string();
    name.push(".lock");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(PathBuf::from(name))?;
    lock.try_lock()?;
    Ok(ResultLock(lock))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_retry_cannot_overlap_and_recovers_after_exit() {
        let root = tempfile::tempdir().unwrap();
        let result = root.path().join("result.json");
        let active = lock_result(&result).unwrap();
        assert!(lock_result(&result).is_err());
        drop(active);
        assert!(lock_result(&result).is_ok());
    }
}
