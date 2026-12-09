//! Transfer Git objects while excluding repository configuration and credentials.
use super::{MAX_SOURCE_BYTES, MergedRevision, Provider, Snapshot, Source, git, spawn};
use std::{
    error::Error,
    fs::File,
    io::{Seek, SeekFrom},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

impl Snapshot {
    /// Restore the original commit identity from a standalone Git bundle.
    pub fn from_bundle(revision: MergedRevision, bundle: &Path) -> Result<Self, Box<dyn Error>> {
        revision.validate()?;
        let metadata = std::fs::symlink_metadata(bundle)?;
        if !bundle.is_absolute() || !metadata.is_file() || metadata.len() > MAX_SOURCE_BYTES {
            return Err("invalid or oversized source bundle".into());
        }
        let directory = tempfile::tempdir()?;
        let source = Source {
            provider: Provider::OurGit,
            tenant_id: revision.tenant_id.clone(),
            project_id: revision.project_id.clone(),
            repository_id: revision.repository_id.clone(),
            remote: bundle.to_str().ok_or("invalid bundle path")?.into(),
            branch: revision
                .branch_ref
                .strip_prefix("refs/heads/")
                .ok_or("invalid bundle branch")?
                .into(),
            credential_env: None,
            credential_broker: None,
            aliases: Vec::new(),
        };
        git(
            directory.path(),
            &["clone", "--quiet", "--no-checkout", &source.remote, "."],
            &source,
            false,
        )?;
        git(
            directory.path(),
            &[
                "fsck",
                "--connectivity-only",
                "--no-reflogs",
                "--no-dangling",
            ],
            &source,
            false,
        )?;
        let commit = git(
            directory.path(),
            &["rev-parse", "HEAD^{commit}"],
            &source,
            false,
        )?;
        let tree = git(
            directory.path(),
            &["rev-parse", "HEAD^{tree}"],
            &source,
            false,
        )?;
        if commit != revision.commit_sha || tree != revision.tree_sha {
            return Err("source bundle differs from the frozen revision".into());
        }
        git(
            directory.path(),
            &["checkout", "--quiet", "--detach", &commit],
            &source,
            false,
        )?;
        Ok(Self {
            directory,
            revision,
        })
    }

    /// Export the exact checked-out commit and its reachable history.
    pub fn bundle(&self) -> Result<File, Box<dyn Error>> {
        let local = Source {
            provider: Provider::OurGit,
            tenant_id: self.revision.tenant_id.clone(),
            project_id: self.revision.project_id.clone(),
            repository_id: self.revision.repository_id.clone(),
            remote: self.path().to_string_lossy().into(),
            branch: "main".into(),
            credential_env: None,
            credential_broker: None,
            aliases: Vec::new(),
        };
        if git(
            self.path(),
            &["rev-parse", "--is-shallow-repository"],
            &local,
            false,
        )? != "false"
        {
            return Err("standalone source bundles require complete reachable history".into());
        }
        let mut output = tempfile::tempfile()?;
        // An absolute program keeps posix_spawn: no copy of this process (spawn.rs).
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut command = Command::new(spawn::executable("git", Some(&path)));
        command
            .env_clear()
            .env("PATH", &path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "bundle",
                "create",
                "-",
                "HEAD",
            ])
            .current_dir(self.path())
            .stdin(Stdio::null())
            .stdout(Stdio::from(output.try_clone()?))
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let _slot = spawn::git_slot();
        let mut child = command.spawn()?;
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            let size = output.metadata()?.len();
            if size > MAX_SOURCE_BYTES || Instant::now() >= deadline {
                #[cfg(unix)]
                // SAFETY: this child owns a new process group.
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err("source bundle exceeds its transfer allowance".into());
            }
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    return Err("cannot export source bundle".into());
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        output.seek(SeekFrom::Start(0))?;
        Ok(output)
    }
}
