use super::{
    NativeProcessConfig,
    archive::{artifact, hash_file, verify},
};
use crate::model::Checkpoint;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    net::{Ipv4Addr, SocketAddrV4, TcpListener},
    os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
struct OwnedProcess {
    pid: u32,
    uid: u32,
    started: String,
    executable: PathBuf,
    executable_hash: String,
    artifact_digest: String,
    configuration_digest: String,
    port: u16,
}
fn command(program: &str, args: &[String]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .map_err(|_| "native process inspection is unavailable")?;
    if !output.status.success() {
        return Err("native process inspection failed".into());
    }
    String::from_utf8(output.stdout)
        .map(|s| s.trim().to_owned())
        .map_err(|_| "invalid process inspection".into())
}
fn started(pid: u32) -> Result<String, String> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = fs::metadata(format!("/proc/{pid}"))
            .map_err(|_| "native process is absent")?
            .uid();
        if uid != unsafe { libc::geteuid() } {
            return Err("native process belongs to another account".into());
        }
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"))
            .map_err(|_| "native process is absent")?;
        let tick = stat
            .rsplit_once(')')
            .and_then(|(_, v)| v.split_whitespace().nth(19))
            .ok_or("native process start identity unavailable")?;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map_err(|_| "host boot identity unavailable")?;
        Ok(format!("{}:{tick}:{uid}", boot.trim()))
    }
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = std::mem::size_of::<libc::proc_bsdinfo>();
        // proc_pidinfo fills the complete fixed-size OS structure; read it only on exact success.
        let actual = unsafe {
            libc::proc_pidinfo(
                pid as i32,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size as i32,
            )
        };
        if actual != size as i32 {
            return Err("native process start identity unavailable".into());
        }
        let info = unsafe { info.assume_init() };
        if info.pbi_pid != pid || info.pbi_uid != unsafe { libc::geteuid() } {
            return Err("native process belongs to another account".into());
        }
        Ok(format!(
            "{}:{}:{}",
            info.pbi_start_tvsec, info.pbi_start_tvusec, info.pbi_uid
        ))
    }
}
fn executable_owned(state: &OwnedProcess) -> Result<(), String> {
    if state.pid == 0
        || state.pid > i32::MAX as u32
        || state.uid != unsafe { libc::geteuid() }
        || started(state.pid)? != state.started
        || hash_file(&state.executable)? != state.executable_hash
    {
        return Err("native PID or immutable executable identity changed".into());
    }
    #[cfg(target_os = "linux")]
    if fs::read_link(format!("/proc/{}/exe", state.pid))
        .map_err(|_| "native executable inspection failed")?
        != state.executable
    {
        return Err("native PID belongs to another executable".into());
    }
    #[cfg(not(target_os = "linux"))]
    {
        let files = command(
            "lsof",
            &[
                "-a".into(),
                "-p".into(),
                state.pid.to_string(),
                "-d".into(),
                "txt".into(),
                "-Fn".into(),
            ],
        )?;
        if !files.lines().any(|line| {
            line.strip_prefix('n')
                .is_some_and(|p| Path::new(p) == state.executable)
        }) {
            return Err("native PID belongs to another executable".into());
        }
    }
    Ok(())
}
fn ready(state: &OwnedProcess, health_path: &str) -> bool {
    if executable_owned(state).is_err() {
        return false;
    }
    let sockets = command(
        "lsof",
        &[
            "-nP".into(),
            "-a".into(),
            "-p".into(),
            state.pid.to_string(),
            format!("-iTCP:{}", state.port),
            "-sTCP:LISTEN".into(),
            "-Fn".into(),
        ],
    );
    if !sockets.is_ok_and(|s| {
        s.lines()
            .any(|line| line == format!("n127.0.0.1:{}", state.port))
            && !s
                .lines()
                .any(|line| line.starts_with("n*:") || line.starts_with("n[::]:"))
    }) {
        return false;
    }
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(1))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
        .and_then(|c| {
            c.get(format!("http://127.0.0.1:{}{}", state.port, health_path))
                .send()
                .ok()
        })
        .is_some_and(|r| r.status().is_success())
}
fn state_path(target: &NativeProcessConfig, preview: bool) -> PathBuf {
    target
        .runtime_root
        .join(if preview { "preview" } else { "accepted" })
}
fn lock(directory: &Path) -> Result<fs::File, String> {
    fs::create_dir_all(directory).map_err(|_| "native state directory unavailable")?;
    if !fs::symlink_metadata(directory)
        .map_err(|_| "native state directory unavailable")?
        .is_dir()
    {
        return Err("native state directory cannot be a symlink".into());
    }
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
        .map_err(|_| "native state permissions unavailable")?;
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join(".deployment.lock"))
        .map_err(|_| "native deployment lock unavailable")?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("native deployment is already running".into());
    }
    Ok(file)
}
fn read_state(directory: &Path) -> Result<Option<OwnedProcess>, String> {
    let path = directory.join("process.json");
    if !path.exists() {
        return Ok(None);
    }
    let meta = fs::symlink_metadata(&path).map_err(|_| "native process state unavailable")?;
    if !meta.is_file() || meta.len() > 16384 {
        return Err("invalid native process state".into());
    }
    serde_json::from_slice(&fs::read(path).map_err(|_| "native process state unavailable")?)
        .map(Some)
        .map_err(|_| "invalid native process state".into())
}
#[cfg(target_os = "linux")]
fn owned_zombie(state: &OwnedProcess) -> Result<bool, String> {
    if state.uid != unsafe { libc::geteuid() } || started(state.pid)? != state.started {
        return Err("native PID identity changed".into());
    }
    let stat = fs::read_to_string(format!("/proc/{}/stat", state.pid))
        .map_err(|_| "native process inspection failed")?;
    Ok(stat
        .rsplit_once(')')
        .and_then(|(_, fields)| fields.split_whitespace().next())
        == Some("Z"))
}
fn stop_owned(state: &OwnedProcess) -> Result<(), String> {
    if state.pid == 0 || state.pid > i32::MAX as u32 || state.uid != unsafe { libc::geteuid() } {
        return Err("native PID identity changed".into());
    }
    if unsafe { libc::kill(state.pid as i32, 0) } != 0 {
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err("native process ownership is unavailable".into());
    }
    // A zombie has exited and has no executable link. Verify its recorded birth
    // and account before treating it as stopped; never signal or adopt it.
    #[cfg(target_os = "linux")]
    if owned_zombie(state)? {
        return Ok(());
    }
    executable_owned(state)?;
    unsafe { libc::kill(state.pid as i32, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if started(state.pid).is_err() {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if owned_zombie(state)? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    executable_owned(state)?;
    if unsafe { libc::kill(state.pid as i32, libc::SIGKILL) } != 0 {
        return Err("native process shutdown failed".into());
    }
    Ok(())
}
pub fn stop(target: &NativeProcessConfig, preview: bool) -> Result<(), String> {
    let directory = state_path(target, preview);
    let _lease = lock(&directory)?;
    if let Some(state) = read_state(&directory)? {
        stop_owned(&state)?;
        fs::remove_file(directory.join("process.json"))
            .map_err(|_| "native process state removal failed")?;
    }
    Ok(())
}
pub fn deploy(
    target: &NativeProcessConfig,
    checkpoint: &Checkpoint,
    preview: bool,
) -> Result<(), String> {
    let executable = verify(target, checkpoint)?;
    let artifact = artifact(checkpoint)?;
    let directory = state_path(target, preview);
    let _lease = lock(&directory)?;
    let port = if preview {
        target.preview_port
    } else {
        target.port
    };
    let appstate = directory.join("state");
    fs::create_dir_all(&appstate).map_err(|_| "native application state unavailable")?;
    if !fs::symlink_metadata(&appstate)
        .map_err(|_| "native application state unavailable")?
        .is_dir()
    {
        return Err("native application state cannot be a symlink".into());
    }
    let arguments: Vec<_> = artifact.entrypoint[1..]
        .iter()
        .map(|a| {
            a.replace("{port}", &port.to_string())
                .replace("{state_dir}", &appstate.to_string_lossy())
        })
        .collect();
    let mut environment = std::collections::BTreeMap::from([
        ("PORT".to_owned(), port.to_string()),
        ("LISTEN_ADDR".into(), format!("127.0.0.1:{port}")),
        (
            "DATABASE_PATH".into(),
            appstate
                .join("database.sqlite")
                .to_string_lossy()
                .into_owned(),
        ),
        ("SYSTEM_RELEASE_PORT".into(), port.to_string()),
        (
            "SYSTEM_RELEASE_STATE_DIR".into(),
            appstate.to_string_lossy().into_owned(),
        ),
        (
            "SYSTEM_RELEASE_ARTIFACT_DIGEST".into(),
            artifact.digest.clone(),
        ),
        (
            "SYSTEM_RELEASE_SOURCE_COMMIT".into(),
            artifact.source.commit.clone(),
        ),
        (
            "SYSTEM_RELEASE_SOURCE_TREE".into(),
            artifact.source.tree.clone(),
        ),
        ("SYSTEM_RELEASE_BUILD_ID".into(), artifact.build_id.clone()),
    ]);
    for (key, source) in &target.runtime_env {
        let value = std::env::var(source)
            .map_err(|_| "configured application environment unavailable")?
            .replace("{port}", &port.to_string())
            .replace("{state_dir}", &appstate.to_string_lossy());
        if value.is_empty() {
            return Err("configured application environment unavailable".into());
        }
        if matches!(key.as_str(), "PORT" | "LISTEN_ADDR") && environment.get(key) != Some(&value) {
            return Err("native environment cannot change the target loopback listener".into());
        }
        if matches!(key.as_str(), "DATABASE_PATH" | "SQLITE_PATH") {
            let path = Path::new(&value);
            if !path.is_absolute()
                || fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
                || !path.starts_with(&appstate)
                || path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(
                    "native database must stay in its preview or accepted state directory".into(),
                );
            }
        }
        environment.insert(key.clone(), value);
    }
    use sha2::{Digest, Sha256};
    let configuration_digest = hex::encode(Sha256::digest(
        serde_json::to_vec(&(&environment, &arguments))
            .map_err(|_| "native configuration identity failed")?,
    ));
    if let Some(prior) = read_state(&directory)? {
        if prior.artifact_digest == artifact.digest
            && prior.configuration_digest == configuration_digest
            && prior.port == port
            && ready(&prior, &target.health_path)
        {
            return Ok(());
        }
        stop_owned(&prior)?;
    }
    TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
        .map_err(|_| "native target port is already occupied")?;
    let executable_hash = hash_file(&executable)?;
    let launch = super::launch::Launch {
        executable: executable.clone(),
        executable_hash: executable_hash.clone(),
        arguments,
        environment,
    };
    let request = super::launch::prepare(&directory, &launch)?;
    let launcher = target
        .launcher
        .clone()
        .map(Ok)
        .unwrap_or_else(std::env::current_exe)
        .map_err(|_| "native launcher unavailable")?;
    let log = |name: &str| {
        fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory.join(name))
            .map_err(|_| "native private log unavailable")
    };
    let (mut child, mut permission) =
        super::launch::spawn(&launcher, &request, log("stdout.log")?, log("stderr.log")?)?;
    let result = (|| {
        let state = OwnedProcess {
            pid: child.id(),
            uid: unsafe { libc::geteuid() },
            started: started(child.id())?,
            executable_hash,
            executable,
            artifact_digest: artifact.digest.clone(),
            configuration_digest,
            port,
        };
        let mut file = tempfile::NamedTempFile::new_in(&directory)
            .map_err(|_| "native process state unavailable")?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| "native process permissions failed")?;
        serde_json::to_writer(&mut file, &state)
            .map_err(|_| "native process state serialization failed")?;
        file.flush()
            .map_err(|_| "native process state persistence failed")?;
        file.as_file()
            .sync_all()
            .map_err(|_| "native process state persistence failed")?;
        file.persist(directory.join("process.json"))
            .map_err(|_| "native process state persistence failed")?;
        fs::File::open(&directory)
            .and_then(|f| f.sync_all())
            .map_err(|_| "native ownership receipt durability failed")?;
        // Only a durably owned PID may become the application and open its listener.
        permission
            .write_all(&[1])
            .map_err(|_| "native startup gate failed")?;
        drop(permission);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if child
                .try_wait()
                .map_err(|_| "native process status unavailable")?
                .is_some()
            {
                return Err("native entrypoint exited before readiness".into());
            }
            if ready(&state, &target.health_path) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err("owned native process did not become ready on its loopback port".into())
    })();
    let _ = fs::remove_file(&request);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_file(directory.join("process.json"));
    } else {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    result
}

pub(super) fn committed_start(
    directory: &Path,
    launch: &super::launch::Launch,
) -> Result<(), String> {
    use sha2::Digest;
    let state = read_state(directory)?.ok_or("native ownership receipt missing")?;
    let digest = hex::encode(sha2::Sha256::digest(
        serde_json::to_vec(&(&launch.environment, &launch.arguments))
            .map_err(|_| "native startup configuration invalid")?,
    ));
    if state.pid != std::process::id()
        || state.started != started(state.pid)?
        || state.executable != launch.executable
        || state.executable_hash != launch.executable_hash
        || state.configuration_digest != digest
        || state.uid != unsafe { libc::geteuid() }
    {
        return Err("native startup receipt does not own this exact process".into());
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn stopping_owned_zombie_requires_exact_birth_and_uid() {
        let mut child = Command::new("/bin/sleep").arg("0.1").spawn().unwrap();
        let executable = fs::read_link(format!("/proc/{}/exe", child.id())).unwrap();
        let executable_hash = hash_file(&executable).unwrap();
        let state = OwnedProcess {
            pid: child.id(),
            uid: unsafe { libc::geteuid() },
            started: started(child.id()).unwrap(),
            executable,
            executable_hash,
            artifact_digest: String::new(),
            configuration_digest: String::new(),
            port: 0,
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while !fs::read_to_string(format!("/proc/{}/stat", child.id()))
            .unwrap()
            .rsplit_once(')')
            .unwrap()
            .1
            .trim_start()
            .starts_with("Z ")
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(fs::read_link(format!("/proc/{}/exe", child.id())).is_err());
        let mismatched = OwnedProcess {
            started: "different birth".into(),
            ..state
        };
        assert!(stop_owned(&mismatched).is_err());
        let state = OwnedProcess {
            started: started(child.id()).unwrap(),
            ..mismatched
        };
        let foreign = OwnedProcess {
            uid: state.uid.wrapping_add(1),
            ..state
        };
        assert!(stop_owned(&foreign).is_err());
        let state = OwnedProcess {
            uid: unsafe { libc::geteuid() },
            ..foreign
        };
        let result = stop_owned(&state);
        child.wait().unwrap();
        assert!(
            result.is_ok(),
            "matching dead process should be stopped: {result:?}"
        );
    }
}
