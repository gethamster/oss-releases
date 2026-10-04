//! One-shot startup gate: an application cannot run before its durable ownership receipt.
use super::archive::hash_file;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::unix::{
        fs::MetadataExt,
        io::{AsRawFd, FromRawFd},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};
#[derive(Serialize, Deserialize)]
pub(super) struct Launch {
    pub executable: PathBuf,
    pub executable_hash: String,
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
}
pub(super) fn prepare(directory: &Path, launch: &Launch) -> Result<PathBuf, String> {
    let mut file = tempfile::NamedTempFile::new_in(directory)
        .map_err(|_| "native startup intent unavailable")?;
    serde_json::to_writer(&mut file, launch)
        .map_err(|_| "native startup intent serialization failed")?;
    file.flush()
        .map_err(|_| "native startup intent persistence failed")?;
    file.as_file()
        .sync_all()
        .map_err(|_| "native startup intent persistence failed")?;
    let path = directory.join("launch.json");
    file.persist(&path)
        .map_err(|_| "native startup intent persistence failed")?;
    Ok(path)
}
pub(super) fn spawn(
    launcher: &Path,
    request: &Path,
    stdout: fs::File,
    stderr: fs::File,
) -> Result<(Child, fs::File), String> {
    let mut fds = [-1; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err("native startup gate unavailable".into());
    }
    // Both ends are RAII-owned immediately; only the child's read end survives helper exec.
    let read = unsafe { fs::File::from_raw_fd(fds[0]) };
    let write = unsafe { fs::File::from_raw_fd(fds[1]) };
    for fd in fds {
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err("native startup gate protection failed".into());
        }
    }
    let reader = read.as_raw_fd();
    let mut cmd = Command::new(launcher);
    cmd.args(["native-exec", "--request"])
        .arg(request)
        .arg("--gate-fd")
        .arg(reader.to_string())
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    // fcntl is async-signal-safe; no allocation, lock, or user code runs after fork.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(reader, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(|_| "native startup helper failed")?;
    drop(read);
    Ok((child, write))
}
pub fn execute(request: &Path, gate_fd: i32) -> Result<(), String> {
    if gate_fd < 3 {
        return Err("invalid native startup gate".into());
    }
    let mut gate = unsafe { fs::File::from_raw_fd(gate_fd) };
    let meta = fs::symlink_metadata(request).map_err(|_| "native startup intent unavailable")?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || meta.len() > 1024 * 1024
    {
        return Err("native startup intent is not privately owned".into());
    }
    let launch: Launch = serde_json::from_slice(
        &fs::read(request).map_err(|_| "native startup intent unavailable")?,
    )
    .map_err(|_| "invalid native startup intent")?;
    let mut poll = libc::pollfd {
        fd: gate_fd,
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut poll, 1, 10000) } != 1 {
        return Err("native startup gate expired".into());
    }
    let mut permission = [0];
    gate.read_exact(&mut permission)
        .map_err(|_| "native controller exited before committed startup")?;
    drop(gate);
    if permission != [1] || hash_file(&launch.executable)? != launch.executable_hash {
        return Err("native startup identity changed".into());
    }
    super::process::committed_start(
        request.parent().ok_or("native startup slot unavailable")?,
        &launch,
    )?;
    let error = Command::new(&launch.executable)
        .args(&launch.arguments)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .envs(&launch.environment)
        .current_dir(
            launch
                .executable
                .parent()
                .ok_or("native executable directory unavailable")?,
        )
        .exec();
    let _ = error;
    Err("verified native entrypoint failed to execute".into())
}
