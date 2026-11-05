//! Transfer Git objects while excluding repository configuration and credentials.
use super::{MAX_SOURCE_BYTES, Snapshot};
use std::{
    error::Error,
    fs::File,
    io::{Seek, SeekFrom},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

impl Snapshot {
    /// Export the exact checked-out commit as a self-contained shallow bundle.
    pub fn bundle(&self) -> Result<File, Box<dyn Error>> {
        let mut output = tempfile::tempfile()?;
        let mut command = Command::new("git");
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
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
