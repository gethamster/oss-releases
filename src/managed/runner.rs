use super::{Artifact, ArtifactStore, Build, Check, DaggerRecipe, Outcome, State};
use crate::source::Snapshot;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// Runs inside an already isolated execution sandbox. The sandbox must expose
/// only this project's source, spool, and dedicated Dagger engine. This wrapper
/// is not an isolation boundary and is not an untrusted-workload host launcher.
pub struct DaggerRunner {
    executable: PathBuf,
    engine: String,
    timeout: Duration,
    max_artifact_bytes: u64,
    source_inputs: Option<tempfile::TempDir>,
    preparation_module: Option<tempfile::TempDir>,
    preparation_base_image: Option<PathBuf>,
    artifact_inputs: Option<tempfile::TempDir>,
    transfer: Option<super::BuildTransfer>,
}

struct OwnedSession {
    child: Child,
    running: bool,
}

impl OwnedSession {
    fn new(child: Child) -> Self {
        Self {
            child,
            running: true,
        }
    }

    fn terminate(&mut self) {
        if !self.running {
            return;
        }
        #[cfg(unix)]
        // SAFETY: the session child was placed in its own process group.
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.running = false;
    }
}

impl Drop for OwnedSession {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn run_session(
    command: &mut Command,
    request: &[u8],
    log: &fs::File,
    deadline: Instant,
) -> Result<std::process::ExitStatus, Box<dyn Error>> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut session = OwnedSession::new(command.spawn()?);
    session
        .child
        .stdin
        .take()
        .ok_or("SDK request pipe missing")?
        .write_all(request)?;
    loop {
        if let Some(status) = session.child.try_wait()? {
            // The SDK can exit while its CLI still holds the session open.
            session.terminate();
            return Ok(status);
        }
        if Instant::now() >= deadline || log.metadata()?.len() > 4 * 1024 * 1024 {
            session.terminate();
            return Err("Dagger execution exceeded its time or log allowance".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The session's own last line in LOG, which says how it ended. A step's output is in the same
/// log, so only the few fixed words of that line are passed on.
fn session_ended(log: &mut fs::File) -> Result<String, Box<dyn Error>> {
    const UNAVAILABLE: &str = "Dagger session unavailable";
    const RETRY: &str = "; retry the same managed operation";
    let size = log.metadata()?.len();
    log.seek(SeekFrom::Start(size.saturating_sub(4096)))?;
    let mut bytes = Vec::new();
    log.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let words = text
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(UNAVAILABLE)?.strip_suffix(RETRY))
        .filter(|words| {
            words.len() <= 80
                && words
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b" ()".contains(&b))
        })
        .unwrap_or_default();
    Ok(format!("{UNAVAILABLE}{words}{RETRY}"))
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Execution {
    pub build_id: String,
    pub outcome: Outcome,
    pub logs: Vec<Artifact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<crate::telemetry::managed::Diagnostic>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub timings: crate::telemetry::managed::Timings,
}

impl Execution {
    /// Check a worker response against its requested inputs and retained bytes.
    pub fn verify(&self, build: &Build, spool: &ArtifactStore) -> Result<(), Box<dyn Error>> {
        self.verify_metadata(build)?;
        let mut artifacts = self.logs.iter().collect::<Vec<_>>();
        if let Outcome::Succeeded {
            artifacts: outputs, ..
        } = &self.outcome
        {
            artifacts.extend(outputs);
        }
        for artifact in artifacts {
            spool.verify(&build.source.tenant_id, &build.source.project_id, artifact)?;
        }
        Ok(())
    }

    pub fn verify_metadata(&self, build: &Build) -> Result<(), Box<dyn Error>> {
        build.configuration.validate(&build.source)?;
        if self.diagnostics.as_ref().is_some_and(|d| !d.valid())
            || !crate::telemetry::managed::validate_timings(&self.timings)
        {
            return Err("invalid execution timings".into());
        }
        if self.build_id != build.id {
            return Err("worker result belongs to another build".into());
        }
        self.outcome.validate(build)?;
        if self.logs.len() > 65
            || self.logs.iter().any(|log| {
                log.name.is_empty()
                    || log.name.len() > 1024
                    || log.name.chars().any(char::is_control)
                    || log.size > 4 * 1024 * 1024
            })
        {
            return Err("worker logs exceed the execution allowance".into());
        }
        if let Outcome::Succeeded {
            checks,
            artifacts: outputs,
        } = &self.outcome
        {
            if outputs
                .iter()
                .try_fold(0u64, |size, artifact| size.checked_add(artifact.size))
                .is_none_or(|size| size > crate::managed::MAX_ARTIFACT_BYTES)
            {
                return Err("worker artifacts exceed the execution allowance".into());
            }
            if checks
                .iter()
                .any(|check| !self.logs.iter().any(|log| log.digest == check.evidence))
            {
                return Err("worker check evidence is missing".into());
            }
        }
        Ok(())
    }
}

impl DaggerRunner {
    /// Settings are supplied by the sandbox operator, not by the source recipe.
    pub fn new(
        executable: PathBuf,
        engine: String,
        timeout: Duration,
        max_artifact_bytes: u64,
    ) -> Result<Self, Box<dyn Error>> {
        if !executable.is_absolute()
            || !executable.is_file()
            || !valid_engine(&engine)
            || engine.chars().any(char::is_control)
            || timeout.is_zero()
            || timeout > Duration::from_secs(3600)
            || max_artifact_bytes == 0
        {
            return Err("invalid sandbox Dagger runner configuration".into());
        }
        Ok(Self {
            executable,
            engine,
            timeout,
            max_artifact_bytes,
            source_inputs: None,
            preparation_module: None,
            preparation_base_image: None,
            artifact_inputs: None,
            transfer: None,
        })
    }

    pub fn with_transfer(mut self, transfer: super::BuildTransfer) -> Self {
        self.transfer = Some(transfer);
        self
    }

    /// Verify and extract the operator-installed preparation archive outside customer source.
    pub fn with_preparation_module(
        mut self,
        build: &Build,
        archive: &Path,
    ) -> Result<Self, Box<dyn Error>> {
        let preparation = build
            .configuration
            .preparation
            .as_ref()
            .ok_or("build is not a preparation")?;
        self.preparation_module = Some(super::preparation::extract_module(
            archive,
            &preparation.implementation_sha256,
        )?);
        Ok(self)
    }

    /// Verify the immutable controller-owned base image without duplicating its layers.
    pub fn with_preparation_base_image(
        mut self,
        build: &Build,
        path: &Path,
    ) -> Result<Self, Box<dyn Error>> {
        let expected = build
            .configuration
            .preparation
            .as_ref()
            .and_then(|p| p.runtime.get("base_archive_sha256"))
            .and_then(|v| v.as_str())
            .ok_or("preparation base archive digest missing")?;
        let mut source = std::fs::File::open(path)?;
        let mut hash = Sha256::new();
        let mut total = 0_u64;
        let mut buffer = [0; 65536];
        loop {
            let count = source.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            total = total
                .checked_add(count as u64)
                .ok_or("base archive size overflow")?;
            if total > 24 * 1024 * 1024 * 1024 {
                return Err("base archive exceeds transfer allowance".into());
            }
            hash.update(&buffer[..count]);
        }
        if hex::encode(hash.finalize()) != expected {
            return Err("preparation base archive digest mismatch".into());
        }
        self.preparation_base_image = Some(path.canonicalize()?);
        Ok(self)
    }

    /// Verify original commits and trees before exposing bundles to a recipe.
    pub fn with_source_inputs(
        mut self,
        build: &Build,
        inputs: &Path,
    ) -> Result<Self, Box<dyn Error>> {
        self.source_inputs = Some(super::source_inputs::stage(build, inputs)?);
        Ok(self)
    }

    /// Verify and retain completed component outputs before invoking the recipe.
    pub fn with_artifact_inputs(
        mut self,
        build: &Build,
        inputs: &Path,
    ) -> Result<Self, Box<dyn Error>> {
        self.artifact_inputs = Some(super::artifact_inputs::stage(build, inputs)?);
        Ok(self)
    }

    pub fn execute(
        &self,
        snapshot: &Snapshot,
        build: &Build,
        spool: &ArtifactStore,
    ) -> Result<Execution, Box<dyn Error>> {
        if build.state != State::Running {
            return Err("managed build has no active execution".into());
        }
        self.execute_with_secrets(snapshot, build, spool, &BTreeMap::new())
    }

    /// The trusted controller supplies values in memory, separately from durable inputs.
    pub fn execute_with_secrets(
        &self,
        snapshot: &Snapshot,
        build: &Build,
        spool: &ArtifactStore,
        secrets: &BTreeMap<String, String>,
    ) -> Result<Execution, Box<dyn Error>> {
        if build.state != State::Running {
            return Err("managed build has no active execution".into());
        }
        if secrets.keys().ne(build.configuration.secrets.keys())
            || secrets
                .values()
                .any(|value| value.is_empty() || value.contains('\0'))
            || secrets.values().map(String::len).sum::<usize>() > 65_536
        {
            return Err("resolved build secrets differ from their authorized bindings".into());
        }
        let recipe = if build.configuration.preparation.is_some() {
            if self.preparation_module.is_none() {
                return Err("installed preparation module is missing".into());
            }
            if build
                .configuration
                .preparation
                .as_ref()
                .is_some_and(|p| p.runtime.get("base_archive_sha256").is_some())
                && self.preparation_base_image.is_none()
            {
                return Err("verified preparation base archive missing".into());
            }
            DaggerRecipe::preparation(build)?
        } else {
            DaggerRecipe::load(snapshot, build)?
        };
        let work = tempfile::tempdir()?;
        let deadline = Instant::now() + self.timeout;
        let mut checks = Vec::new();
        let mut logs = Vec::new();
        for (name, function) in recipe
            .checks()
            .iter()
            .filter(|(name, _)| build.configuration.required_checks.contains(name))
        {
            let (passed, log) = self.call(
                snapshot,
                build,
                &recipe,
                function,
                None,
                work.path(),
                deadline,
                spool,
                secrets,
                None,
            )?;
            checks.push(Check {
                name: name.clone(),
                passed,
                evidence: log.digest.clone(),
            });
            logs.push(log);
            if !passed {
                return Ok(Execution {
                    diagnostics: None,
                    timings: Default::default(),
                    build_id: build.id.clone(),
                    outcome: Outcome::Failed {
                        code: "check_failed".into(),
                    },
                    logs,
                });
            }
        }
        let output = work.path().join("output");
        let (passed, log) = self.call(
            snapshot,
            build,
            &recipe,
            recipe.build_function(),
            Some(&output),
            work.path(),
            deadline,
            spool,
            secrets,
            None,
        )?;
        logs.push(log);
        if !passed {
            return Ok(Execution {
                diagnostics: None,
                timings: Default::default(),
                build_id: build.id.clone(),
                outcome: Outcome::Failed {
                    code: "build_failed".into(),
                },
                logs,
            });
        }
        if self.transfer.is_some() {
            let artifacts: Vec<Artifact> = serde_json::from_slice(&fs::read(output)?)?;
            return Ok(Execution {
                diagnostics: None,
                timings: Default::default(),
                build_id: build.id.clone(),
                outcome: Outcome::Succeeded { checks, artifacts },
                logs,
            });
        }
        let mut files = Vec::new();
        collect(&output, &output, &mut files, 0, &mut 0)?;
        files.sort();
        let mut size = 0u64;
        let mut artifacts = Vec::new();
        for path in files {
            let bytes = fs::metadata(&path)?.len();
            size = size.checked_add(bytes).ok_or("artifact size overflow")?;
            if size > self.max_artifact_bytes {
                return Err("build artifacts exceed sandbox allowance".into());
            }
            let mut input = fs::File::open(&path)?;
            let mut hash = Sha256::new();
            let mut buffer = [0; 65536];
            loop {
                let count = input.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hash.update(&buffer[..count]);
            }
            input.seek(SeekFrom::Start(0))?;
            let artifact = Artifact {
                name: path
                    .strip_prefix(&output)?
                    .to_str()
                    .ok_or("artifact path is not UTF-8")?
                    .into(),
                size: bytes,
                digest: crate::managed::ContentDigest::Sha256(hex::encode(hash.finalize())),
            };
            spool.retain(
                &build.source.tenant_id,
                &build.source.project_id,
                &artifact,
                input,
            )?;
            artifacts.push(artifact);
        }
        Ok(Execution {
            diagnostics: None,
            timings: Default::default(),
            build_id: build.id.clone(),
            outcome: Outcome::Succeeded { checks, artifacts },
            logs,
        })
    }

    /// Execute one publication or deployment attempt over already verified artifacts.
    pub fn execute_action(
        &self,
        snapshot: &Snapshot,
        build: &Build,
        action: &super::Action,
        artifacts: &Path,
        spool: &ArtifactStore,
        secrets: &BTreeMap<String, String>,
    ) -> Result<super::Action, Box<dyn Error>> {
        if build.state != State::Succeeded
            || action.build_id != build.id
            || action.id != super::Action::identity(&build.id, action.phase)
            || action.state != super::ActionState::Running
            || action.attempt == 0
        {
            return Err("invalid post-build execution identity".into());
        }
        let bindings = action
            .phase
            .bindings(build)
            .ok_or("post-build step not configured")?;
        if secrets.keys().ne(bindings.secrets.keys())
            || secrets.values().any(|v| v.is_empty() || v.contains('\0'))
            || secrets.values().map(String::len).sum::<usize>() > 65_536
        {
            return Err("resolved secrets differ from the post-build binding".into());
        }
        let recipe = DaggerRecipe::load(snapshot, build)?;
        let step = recipe
            .step(action.phase)
            .ok_or("post-build function missing")?;
        let home = tempfile::tempdir()?;
        let (passed, log) = self.call(
            snapshot,
            build,
            &recipe,
            &step.function,
            None,
            home.path(),
            Instant::now() + self.timeout,
            spool,
            secrets,
            Some((action, artifacts)),
        )?;
        let mut result = action.clone();
        result.state = if passed {
            super::ActionState::Succeeded
        } else {
            super::ActionState::Failed
        };
        result.failure_code = if passed {
            None
        } else {
            Some("execution_failed".into())
        };
        result.logs = vec![log];
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)] // One execution has one fixed identity and sandbox context.
    fn call(
        &self,
        snapshot: &Snapshot,
        build: &Build,
        recipe: &DaggerRecipe,
        function: &str,
        output: Option<&Path>,
        home: &Path,
        deadline: Instant,
        spool: &ArtifactStore,
        secrets: &BTreeMap<String, String>,
        action: Option<(&super::Action, &Path)>,
    ) -> Result<(bool, Artifact), Box<dyn Error>> {
        let mut log =
            super::secret_input::log_file(!secrets.is_empty() || self.transfer.is_some())?;
        let step = action.and_then(|(action, _)| recipe.step(action.phase));
        let bindings = action.and_then(|(action, _)| action.phase.bindings(build));
        let mut arguments = BTreeMap::new();
        let mut directories = BTreeMap::new();
        let mut secret_arguments = BTreeMap::new();
        arguments.insert("platform".to_owned(), build.configuration.platform.clone());
        if action.is_none() {
            if let Some(argument) = recipe.inputs_argument()
                && self.transfer.is_none()
            {
                directories.insert(
                    argument.to_owned(),
                    self.source_inputs
                        .as_ref()
                        .ok_or("verified source inputs are missing")?
                        .path()
                        .to_path_buf(),
                );
            }
            if let Some(argument) = recipe.artifact_inputs_argument() {
                directories.insert(
                    argument.to_owned(),
                    self.artifact_inputs
                        .as_ref()
                        .ok_or("verified artifact inputs are missing")?
                        .path()
                        .to_path_buf(),
                );
            }
            if let Some(argument) = recipe.source_argument() {
                arguments.insert(argument.to_owned(), serde_json::to_string(&build.source)?);
            }
        }
        let variables_argument = step
            .and_then(|s| s.variables_argument.as_deref())
            .or_else(|| {
                action
                    .is_none()
                    .then(|| recipe.variables_argument())
                    .flatten()
            });
        if let Some(argument) = variables_argument {
            arguments.insert(
                argument.to_owned(),
                serde_json::to_string(
                    bindings
                        .map(|b| &b.variables)
                        .unwrap_or(&build.configuration.variables),
                )?,
            );
        }
        for (name, argument) in step
            .map(|s| &s.secret_arguments)
            .unwrap_or_else(|| recipe.secret_arguments())
        {
            secret_arguments.insert(argument.to_owned(), &secrets[name]);
        }
        let versions_argument = step
            .and_then(|s| s.secret_versions_argument.as_deref())
            .or_else(|| {
                action
                    .is_none()
                    .then(|| recipe.secret_versions_argument())
                    .flatten()
            });
        if let Some(argument) = versions_argument {
            arguments.insert(
                argument.to_owned(),
                serde_json::to_string(
                    bindings
                        .map(|b| &b.secrets)
                        .unwrap_or(&build.configuration.secrets),
                )?,
            );
        }
        if let Some((action, artifacts)) = action {
            if self.transfer.is_none() {
                directories.insert("artifacts".into(), artifacts.to_path_buf());
            }
            arguments.insert(
                "execution".into(),
                serde_json::to_string(&serde_json::json!({
                "operation_id":action.id,"attempt":action.attempt,"build_id":build.id,
                "source":build.source,"artifacts":action.artifacts}))?,
            );
        }
        let mut files = BTreeMap::new();
        if let Some(preparation) = &build.configuration.preparation {
            directories.insert("source".to_owned(), snapshot.path().to_path_buf());
            arguments.insert(
                "preparation".to_owned(),
                serde_json::to_string(preparation)?,
            );
            if let Some(base) = &self.preparation_base_image {
                files.insert("base-image".to_owned(), base.clone());
            }
        }
        preparation_transfer_inputs(
            build.configuration.preparation.is_some(),
            function,
            &mut directories,
            &mut files,
        );
        let module = self
            .preparation_module
            .as_ref()
            .map(|module| module.path().to_path_buf())
            .unwrap_or_else(|| snapshot.path().join(recipe.module()));
        // The child owns one Rust SDK session. Its environment and lifetime remain
        // confined to this worker; secrets travel over stdin, never argv or disk.
        let request = serde_json::to_vec(&serde_json::json!({
            "cli": self.executable, "module": module,
            "function": function, "arguments": arguments, "directories": directories, "files": files,
            "secrets": secret_arguments, "output": output,
            "transfer": self.transfer,
            "source_inputs_argument": action.is_none().then(|| recipe.inputs_argument()).flatten(),
            "timeout_ms": deadline.saturating_duration_since(Instant::now()).as_millis() as u64,
            "cache_scope": {"tenant_id": build.source.tenant_id, "project_id": build.source.project_id,
                            "branch_ref": build.source.branch_ref}
        }))?;
        let native = self.engine.starts_with("native://");
        if native && (!secrets.is_empty() || action.is_some() || !files.is_empty()) {
            return Err("native execution supports secret-free builds only".into());
        }
        let mut command = if native {
            let mut command = Command::new(&self.executable);
            command.args(["--progress", "plain", "-m", ".", "call", function]);
            for (name, value) in &arguments {
                command.arg(format!("--{name}")).arg(value);
            }
            for (name, path) in &directories {
                command.arg(format!("--{name}")).arg(path);
            }
            if let Some(path) = output {
                command.args(["export", "--path"]).arg(path);
            }
            command
        } else {
            let mut command = Command::new(std::env::current_exe()?);
            command.arg("dagger-session");
            command
        };
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", home)
            .env("DAGGER_NO_NAG", "1")
            .env("_EXPERIMENTAL_DAGGER_RUNNER_HOST", &self.engine)
            .current_dir(snapshot.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log.try_clone()?));
        let status = run_session(
            &mut command,
            if native { &[] } else { &request },
            &log,
            deadline,
        )?;
        if !native && status.code() == Some(75) {
            return Err(session_ended(&mut log)?.into());
        }
        if log.metadata()?.len() > 4 * 1024 * 1024 {
            return Err("Dagger log exceeds its allowance".into());
        }
        log.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        log.read_to_end(&mut bytes)?;
        for secret in secrets.values() {
            bytes = super::secret_input::redact(&bytes, secret.as_bytes());
        }
        if let Some(transfer) = &self.transfer {
            bytes = super::secret_input::redact(&bytes, transfer.token.as_bytes());
            for source in transfer.sources.values() {
                if let Some(token) = &source.token {
                    bytes = super::secret_input::redact(&bytes, token.as_bytes());
                }
            }
        }
        let artifact = Artifact {
            name: format!("logs/{function}.log"),
            size: bytes.len() as u64,
            digest: crate::managed::ContentDigest::Sha256(hex::encode(Sha256::digest(&bytes))),
        };
        spool.retain(
            &build.source.tenant_id,
            &build.source.project_id,
            &artifact,
            bytes.as_slice(),
        )?;
        Ok((status.success(), artifact))
    }
}

fn collect(
    root: &Path,
    directory: &Path,
    files: &mut Vec<PathBuf>,
    depth: usize,
    entries: &mut usize,
) -> Result<(), Box<dyn Error>> {
    if depth > 32 {
        return Err("artifact directories exceed nesting limit".into());
    }
    if !fs::symlink_metadata(directory)?.is_dir() {
        return Err("artifact output is not a directory".into());
    }
    for entry in fs::read_dir(directory)? {
        *entries += 1;
        if *entries > 4096 {
            return Err("artifact directory entry count exceeds allowance".into());
        }
        let path = entry?.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            collect(root, &path, files, depth + 1, entries)?;
        } else if metadata.is_file() && path.starts_with(root) {
            files.push(path);
        } else {
            return Err("artifact output contains a nonregular file".into());
        }
        if files.len() > 1024 {
            return Err("artifact count exceeds allowance".into());
        }
    }
    Ok(())
}

// The installation-owned verify function only inspects checkout inputs. Optional
// base-image/source-inputs arguments would otherwise transfer gigabytes into a
// separate SDK session before build imports them. Worker-side hash verification
// still happens before either invocation; build retains its complete arguments.
fn preparation_transfer_inputs(
    owned_preparation: bool,
    function: &str,
    directories: &mut BTreeMap<String, PathBuf>,
    files: &mut BTreeMap<String, PathBuf>,
) {
    if owned_preparation && function == "verify" {
        directories.remove("source-inputs");
        files.remove("base-image");
    }
}

// Remote TCP is accepted only on loopback: an operator-owned authenticated
// tunnel supplies the remote transport without exposing a plaintext engine.
fn valid_engine(engine: &str) -> bool {
    let Ok(url) = url::Url::parse(engine) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return false;
    }
    match url.scheme() {
        "tcp" => {
            url.host_str().is_some_and(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
            }) && url.port().is_some()
                && matches!(url.path(), "" | "/")
                && url.query().is_none()
        }
        "unix" | "native" => {
            url.host_str().is_none()
                && url.path().starts_with('/')
                && url.path().len() > 1
                && url.query().is_none()
        }
        "docker-container" => url.host_str().is_some() && url.query().is_none(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_engine_requires_an_operator_tunnel() {
        for engine in [
            "tcp://127.0.0.1:2345",
            "tcp://[::1]:2345",
            "unix:///run/dagger.sock",
            "native:///private/cache",
            "docker-container://engine",
        ] {
            assert!(valid_engine(engine), "{engine}");
        }
        for engine in [
            "tcp://example.com:2345",
            "tcp://127.0.0.1",
            "tcp://user@127.0.0.1:2345",
            "tcp://127.0.0.1:2345/path",
            "native://remote/cache",
            "unix:///socket?x=1",
        ] {
            assert!(!valid_engine(engine), "{engine}");
        }
    }

    #[test]
    fn the_worker_passes_on_only_the_fixed_words_of_how_a_session_ended() {
        let ended = |text: &str| {
            let mut log = tempfile::tempfile().unwrap();
            log.write_all(text.as_bytes()).unwrap();
            session_ended(&mut log).unwrap()
        };
        let plain = "Dagger session unavailable; retry the same managed operation";
        let silent =
            "Dagger session unavailable (no answer for 50 s); retry the same managed operation";
        let long = "x".repeat(9000);
        assert_eq!(ended(&format!("{long}\n{silent}\n")), silent);
        assert_eq!(ended(plain), plain);
        assert_eq!(ended("a step's output\n"), plain);
        assert_eq!(
            ended("Dagger session unavailable (key=abc/+); retry the same managed operation\n"),
            plain
        );
    }

    #[cfg(unix)]
    fn session_command(pid_file: &Path, script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", script, "session-proof"])
            .arg(pid_file)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    #[cfg(unix)]
    fn assert_session_reaped(pid_file: &Path) {
        let pid = fs::read_to_string(pid_file)
            .unwrap()
            .parse::<libc::pid_t>()
            .unwrap();
        let mut status = 0;
        // SAFETY: the fixture records this test's direct child's PID.
        let observed = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        let error = std::io::Error::last_os_error();
        if observed == 0 {
            // SAFETY: an unreaped direct child still owns this PID and group.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
            }
        }
        assert_eq!(observed, -1, "session was not reaped before returning");
        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
    }

    #[cfg(unix)]
    #[test]
    fn post_spawn_write_failure_reaps_the_live_session() {
        let root = tempfile::tempdir().unwrap();
        let pid_file = root.path().join("pid");
        let mut command = session_command(
            &pid_file,
            "printf '%s' \"$$\" > \"$1\"; exec 0<&-; exec sleep 60",
        );
        let log = tempfile::tempfile().unwrap();
        let error = run_session(
            &mut command,
            &vec![0; 256 * 1024],
            &log,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap_err();
        assert_session_reaped(&pid_file);
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::BrokenPipe
        );
    }

    #[cfg(unix)]
    #[test]
    fn session_timeout_reuses_owned_group_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let pid_file = root.path().join("pid");
        let mut command = session_command(&pid_file, "printf '%s' \"$$\" > \"$1\"; exec sleep 60");
        let log = tempfile::tempfile().unwrap();
        run_session(
            &mut command,
            &[],
            &log,
            Instant::now() + Duration::from_millis(500),
        )
        .unwrap_err();
        assert_session_reaped(&pid_file);
    }

    #[cfg(unix)]
    #[test]
    fn completed_session_preserves_its_exit_status() {
        let root = tempfile::tempdir().unwrap();
        let mut command = session_command(&root.path().join("unused"), "cat >/dev/null; exit 7");
        let log = tempfile::tempfile().unwrap();
        let status = run_session(
            &mut command,
            b"request",
            &log,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(status.code(), Some(7));
    }

    #[cfg(unix)]
    #[test]
    fn completed_session_terminates_its_remaining_cli() {
        let root = tempfile::tempdir().unwrap();
        let child_file = root.path().join("child");
        let mut command = session_command(
            &child_file,
            "sleep 60 & child=$!; printf '%s' \"$child\" > \"$1\"; exit 0",
        );
        let log = tempfile::tempfile().unwrap();
        let status = run_session(
            &mut command,
            b"",
            &log,
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert!(status.success());
        let child = fs::read_to_string(child_file).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let output = Command::new("ps")
                .args(["-o", "stat=", "-p", child.trim()])
                .output()
                .unwrap();
            let state = String::from_utf8_lossy(&output.stdout);
            if !output.status.success() || state.trim().starts_with('Z') {
                break;
            }
            assert!(Instant::now() < deadline, "session CLI remains live");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn only_owned_preparation_verify_omits_unused_transfers() {
        let directories = BTreeMap::from([
            ("source".into(), PathBuf::from("/verified/source")),
            ("source-inputs".into(), PathBuf::from("/verified/bundles")),
        ]);
        let files = BTreeMap::from([("base-image".into(), PathBuf::from("/verified/base.tar"))]);
        for (owned, function) in [(false, "verify"), (true, "build")] {
            let (mut actual_directories, mut actual_files) = (directories.clone(), files.clone());
            preparation_transfer_inputs(
                owned,
                function,
                &mut actual_directories,
                &mut actual_files,
            );
            assert_eq!(actual_directories, directories);
            assert_eq!(actual_files, files);
        }
        let (mut actual_directories, mut actual_files) = (directories, files);
        preparation_transfer_inputs(true, "verify", &mut actual_directories, &mut actual_files);
        assert_eq!(
            actual_directories,
            BTreeMap::from([("source".into(), PathBuf::from("/verified/source"))])
        );
        assert!(actual_files.is_empty());
    }
}
