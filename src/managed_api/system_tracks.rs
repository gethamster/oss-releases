//! Read-only projection of the owning SRE inspector, with separate operator access.
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path as FilePath, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{RwLock, Semaphore, watch},
    time::{Instant, MissedTickBehavior},
};

const OUTPUT_LIMIT: u64 = 2 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);
const REFRESH_INTERVAL: Duration = Duration::from_secs(10);
const MAX_SNAPSHOT_AGE: Duration = Duration::from_secs(15);

#[cfg(unix)]
struct ProcessGroup(Option<u32>);

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // Only the child created below owns this process group. Also runs if
            // an HTTP request is cancelled while its inspector is still alive.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    command: Vec<PathBuf>,
    public_key: PathBuf,
    status_file: Option<PathBuf>,
}

pub(super) struct Inspector {
    config: Config,
    token: String,
    permits: Semaphore,
    timeout: Duration,
    overview: RwLock<Option<(Instant, Arc<Overview>)>>,
}

pub(super) fn configured(
    path: Option<&FilePath>,
    managed_token: &str,
) -> Result<Option<Arc<Inspector>>, Box<dyn std::error::Error>> {
    let Some(path) = path else { return Ok(None) };
    let token = std::env::var("RELEASES_SYSTEM_TOKEN")
        .map_err(|_| "System tracks require RELEASES_SYSTEM_TOKEN")?;
    Ok(Some(Arc::new(load(path, token, managed_token)?)))
}

fn load(
    path: &FilePath,
    token: String,
    managed_token: &str,
) -> Result<Inspector, Box<dyn std::error::Error>> {
    if !path.is_absolute() || std::fs::metadata(path)?.len() > 16_384 {
        return Err("System track configuration must be an absolute file of at most 16 KiB".into());
    }
    if token.len() < 32 || token == managed_token || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(
            "RELEASES_SYSTEM_TOKEN must be a distinct printable token of at least 32 bytes".into(),
        );
    }
    let config: Config = serde_json::from_slice(&std::fs::read(path)?)?;
    if config.command.is_empty()
        || config.command.len() > 2
        || config
            .command
            .iter()
            .any(|p| !p.is_absolute() || !p.is_file())
        || !config.public_key.is_absolute()
        || !config.public_key.is_file()
        || config
            .status_file
            .as_ref()
            .is_some_and(|p| !p.is_absolute())
    {
        return Err(
            "System track command, public key, and optional status file require absolute paths"
                .into(),
        );
    }
    Ok(Inspector {
        config,
        token,
        permits: Semaphore::new(2),
        timeout: TIMEOUT,
        overview: RwLock::new(None),
    })
}

type Connection = Option<Arc<Inspector>>;

pub(super) fn router(connection: Connection) -> Router {
    Router::new()
        .route("/v1/system/releases", get(overview))
        .route("/v1/system/releases/candidates/{digest}", get(candidate))
        .with_state(connection)
}

pub(super) async fn refresh(connection: Connection, mut stop: watch::Receiver<bool>) {
    let Some(inspector) = connection else { return };
    let mut interval = tokio::time::interval(REFRESH_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.changed() => return,
            _ = interval.tick() => {}
        }
        tokio::select! {
            _ = stop.changed() => return,
            _ = inspector.refresh_overview() => {}
        }
    }
}

async fn overview(
    State(connection): State<Connection>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    respond(connection, headers, None).await
}

async fn candidate(
    State(connection): State<Connection>,
    headers: HeaderMap,
    Path(digest): Path<String>,
) -> Result<Response, StatusCode> {
    respond(connection, headers, Some(digest)).await
}

async fn respond(
    connection: Connection,
    headers: HeaderMap,
    digest: Option<String>,
) -> Result<Response, StatusCode> {
    let inspector = connection.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    if !crate::authorized(&headers, &inspector.token) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if digest.as_deref().is_some_and(|value| !sha(value)) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let result = inspector.read(digest.as_deref()).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(result.as_ref())).into_response())
}

impl Inspector {
    async fn refresh_overview(&self) {
        let started = Instant::now();
        match self.inspect(None).await {
            Ok(overview) => *self.overview.write().await = Some((started, Arc::new(overview))),
            Err(status) => eprintln!("System track snapshot refresh failed: {status}"),
        }
    }

    async fn read(&self, digest: Option<&str>) -> Result<Arc<Overview>, StatusCode> {
        if digest.is_none()
            && let Some((started, overview)) = self.overview.read().await.as_ref()
            && started.elapsed() < MAX_SNAPSHOT_AGE
        {
            return Ok(Arc::clone(overview));
        }
        self.inspect(digest).await.map(Arc::new)
    }

    async fn inspect(&self, digest: Option<&str>) -> Result<Overview, StatusCode> {
        let _permit = self
            .permits
            .try_acquire()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let mut command = Command::new(&self.config.command[0]);
        command
            .args(&self.config.command[1..])
            .arg("--public-key")
            .arg(&self.config.public_key);
        if let Some(path) = &self.config.status_file {
            command.arg("--status-file").arg(path);
        }
        if let Some(value) = digest {
            command.arg("--candidate").arg(value);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_remove("RELEASES_SYSTEM_TOKEN")
            .env_remove("RELEASES_API_TOKEN")
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|_| StatusCode::BAD_GATEWAY)?;
        #[cfg(unix)]
        let mut group = ProcessGroup(child.id());
        let output = child.stdout.take().ok_or(StatusCode::BAD_GATEWAY)?;
        let result = tokio::time::timeout(self.timeout, async {
            let mut bytes = Vec::new();
            output
                .take(OUTPUT_LIMIT + 1)
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| StatusCode::BAD_GATEWAY)?;
            if bytes.len() as u64 > OUTPUT_LIMIT {
                return Err(StatusCode::BAD_GATEWAY);
            }
            let status = child.wait().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
            #[cfg(unix)]
            {
                group.0 = None;
            }
            if !status.success() {
                return Err(StatusCode::BAD_GATEWAY);
            }
            let result: Overview =
                serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_GATEWAY)?;
            if !result.valid() {
                return Err(StatusCode::BAD_GATEWAY);
            }
            if digest.is_some_and(|id| {
                !result
                    .candidates
                    .iter()
                    .chain(&result.history)
                    .any(|c| c.id == id)
            }) {
                return Err(StatusCode::NOT_FOUND);
            }
            Ok(result)
        })
        .await
        .unwrap_or(Err(StatusCode::GATEWAY_TIMEOUT));
        if result.is_err() {
            #[cfg(unix)]
            drop(group);
            let _ = child.kill().await;
        }
        result
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Overview {
    available: bool,
    policy: String,
    observed_at: String,
    tracks: Vec<Track>,
    candidates: Vec<Progress>,
    history: Vec<Progress>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Track {
    id: String,
    digest: String,
    release_id: String,
    generation: u64,
    components: Vec<Component>,
    targets: Vec<String>,
    feature_flags: BTreeMap<String, bool>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Component {
    id: String,
    version: String,
    source_commit: String,
    artifacts: Vec<Artifact>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Artifact {
    target: String,
    sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_commit: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    id: String,
    source: String,
    destination: String,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    at: Option<String>,
}

fn sha(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn text(value: &str) -> bool {
    !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
}
fn track(value: &str) -> bool {
    matches!(
        value,
        "developer-preview" | "early-release" | "general-release"
    )
}

impl Overview {
    fn valid(&self) -> bool {
        self.available
            && self.policy == "automatic"
            && chrono::DateTime::parse_from_rfc3339(&self.observed_at).is_ok()
            && self.tracks.len() == 3
            && self
                .tracks
                .iter()
                .map(|v| &v.id)
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                == 3
            && self.tracks.iter().all(|v| {
                track(&v.id)
                    && sha(&v.digest)
                    && text(&v.release_id)
                    && v.components.len() <= 128
                    && v.targets.len() <= 32
                    && v.targets.iter().all(|s| text(s))
                    && v.feature_flags.len() <= 128
                    && v.feature_flags.keys().all(|s| text(s))
                    && v.components.iter().all(|c| {
                        text(&c.id)
                            && text(&c.version)
                            && c.source_commit.len() <= 256
                            && !c.source_commit.chars().any(char::is_control)
                            && c.artifacts.len() <= 32
                            && c.artifacts.iter().all(|a| {
                                text(&a.target)
                                    && sha(&a.sha256)
                                    && a.version.as_deref().is_none_or(text)
                                    && a.source_commit.as_deref().is_none_or(text)
                            })
                    })
            })
            && self.candidates.len() <= 100
            && self.history.len() <= 100
            && self.candidates.iter().chain(&self.history).all(|v| {
                sha(&v.id)
                    && track(&v.source)
                    && track(&v.destination)
                    && text(&v.state)
                    && v.reason.as_deref().is_none_or(text)
                    && [&v.updated_at, &v.at].into_iter().all(|v| {
                        v.as_deref()
                            .is_none_or(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
                    })
            })
    }
}

#[cfg(test)]
mod tests;
