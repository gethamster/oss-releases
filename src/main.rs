use std::{net::SocketAddr, path::PathBuf, sync::Arc};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::{Parser, Subcommand};
use releases::{
    Config, Engine, ReleaseRecord, ReleaseRequest,
    model::{PreviewRecord, PreviewRequest, ReleaseEventPage},
    store::Store,
};
use tokio::sync::Mutex;

mod build_access;
mod dagger_sdk_worker;
mod managed_action_worker;
mod managed_api;
mod managed_control;
mod managed_project;
mod managed_sync;
mod managed_worker;
mod recipe_context;
mod setup_only;

#[derive(Parser)]
#[command(version, about = "Build and publish approved source revisions")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Serve,
    #[command(hide = true)]
    DaggerSession,
    /// Serve private managed-release settings without the legacy promotion runtime.
    ManagedServe(managed_api::Serve),
    /// Change one project's stored configuration through the managed API.
    #[command(subcommand)]
    ManagedProject(managed_project::ProjectCommand),
    /// Mirror published managed source using the existing GitHub outbox.
    ManagedSync(managed_sync::Sync),
    /// Record a renamed or transferred GitHub repository for a mirrored project.
    ManagedSyncMigrate(managed_sync::Migrate),
    /// Export a retained source revision without repository control files.
    ManagedArchive(managed_worker::Archive),
    /// Execute an already-approved source archive inside an isolated worker.
    ManagedExecute(managed_worker::Execute),
    ManagedAction(managed_action_worker::Execute),
    /// Claim queued work and retain the private controller lease.
    ManagedClaim(managed_control::ClaimArgs),
    /// Verify transferred artifacts and commit the current worker's result.
    ManagedComplete(managed_control::Complete),
    /// Reconcile one trusted project without enabling legacy delivery or promotion.
    ManagedReconcile {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        database: PathBuf,
    },
    /// Publish retained build artifacts without executing source code.
    ManagedPublish {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        artifact_spool: PathBuf,
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        project: String,
        #[arg(long)]
        build: String,
    },
    /// Internal one-shot exec gate; it never listens or supervises a service.
    NativeExec {
        #[arg(long)]
        request: PathBuf,
        #[arg(long)]
        gate_fd: i32,
    },
    /// Open an authenticated loopback tunnel to build-access for Hosted Dagger Builds.
    BuildAccessForward(build_access::ForwardArgs),
    Promote {
        request: PathBuf,
    },
}

#[derive(Clone)]
struct AppState {
    engine: Arc<Mutex<Engine>>,
    token: String,
    db_path: String,
    config: Config,
}

/// glibc gives each thread its own malloc arena (up to eight per core) and keeps
/// freed memory inside it. On 9 December 2026 the service held 3.2 GB in 105
/// arenas of 64 MiB, one per thread, and every fork had to copy those page
/// tables. A few shared arenas are plenty for this I/O-bound server. Set before
/// the runtime starts its threads, so none of them creates an arena of its own.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const MALLOC_ARENAS: i32 = 4;

fn limit_malloc_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt only sets an allocator parameter; it is called before any
    // other thread of this process exists.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, MALLOC_ARENAS);
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    limit_malloc_arenas();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run())
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    if let Command::BuildAccessForward(args) = cli.command {
        return build_access::run(args).await;
    }
    if matches!(cli.command, Command::DaggerSession) {
        let result = dagger_sdk_worker::run().await;
        if result
            .as_ref()
            .err()
            .is_some_and(|error| error.is::<dagger_sdk_worker::SessionUnavailable>())
        {
            eprintln!("{}", dagger_sdk_worker::SessionUnavailable);
            std::process::exit(75);
        }
        return result;
    }
    if setup_only::enabled_from_env()? {
        if !matches!(cli.command, Command::Serve) {
            return Err("work is unavailable until tenant setup is complete".into());
        }
        setup_only::serve().await?;
        return Ok(());
    }
    if let Command::NativeExec { request, gate_fd } = &cli.command {
        return releases::native::execute(request, *gate_fd).map_err(Into::into);
    }
    if let Command::ManagedSync(args) = &cli.command {
        let args = args.clone();
        tokio::task::spawn_blocking(move || args.run().map_err(|error| error.to_string()))
            .await??;
        return Ok(());
    }
    if let Command::ManagedSyncMigrate(args) = &cli.command {
        return args.run();
    }
    if let Command::ManagedProject(args) = &cli.command {
        let args = args.clone();
        tokio::task::spawn_blocking(move || args.run().map_err(|error| error.to_string()))
            .await??;
        return Ok(());
    }
    if let Command::ManagedArchive(args) = &cli.command {
        let args = args.clone();
        tokio::task::spawn_blocking(move || args.run().map_err(|error| error.to_string()))
            .await??;
        return Ok(());
    }
    if let Command::ManagedAction(args) = &cli.command {
        return args.run();
    }
    if let Command::ManagedExecute(args) = &cli.command {
        return args.run();
    }
    if let Command::ManagedClaim(args) = &cli.command {
        return args.run();
    }
    if let Command::ManagedComplete(args) = &cli.command {
        return args.run();
    }
    if let Command::ManagedServe(args) = &cli.command {
        return args.run().await;
    }
    if let Command::ManagedReconcile { config, database } = &cli.command {
        let project: releases::managed::Project =
            releases::managed::strict(serde_json::from_slice(&std::fs::read(config)?)?)?;
        let database = database.clone();
        let build = tokio::task::spawn_blocking(move || {
            Store::open(database)
                .and_then(|store| project.reconcile(&store))
                .map_err(|error| error.to_string())
        })
        .await??;
        println!("{}", serde_json::to_string(&build)?);
        return Ok(());
    }
    if let Command::ManagedPublish {
        config,
        database,
        artifact_spool,
        tenant,
        project,
        build,
    } = &cli.command
    {
        let destination: releases::managed::Destination =
            serde_json::from_slice(&std::fs::read(config)?)?;
        let publisher = destination.connect()?;
        let store = Store::open(database)?;
        let spool = releases::managed::ArtifactStore::open(
            artifact_spool,
            releases::managed::MAX_ARTIFACT_BYTES,
        )?;
        let publication = publisher
            .publish_build(&store, &spool, tenant, project, build)
            .await?;
        println!("{}", serde_json::to_string(&publication)?);
        return Ok(());
    }
    let config = Config::load(&std::env::var("RELEASES_CONFIG")?)?;
    let db_path = std::env::var("RELEASES_DB")?;
    let attestation_key = STANDARD.decode(std::env::var("RELEASES_HORDE_ATTESTATION_KEY")?)?;
    if attestation_key.len() != 32 {
        return Err("RELEASES_HORDE_ATTESTATION_KEY must decode to 32 bytes".into());
    }
    let acceptance_key = STANDARD.decode(std::env::var("RELEASES_ADAM_ACCEPTANCE_KEY")?)?;
    if acceptance_key.len() != 32 {
        return Err("RELEASES_ADAM_ACCEPTANCE_KEY must decode to 32 bytes".into());
    }
    releases::sync::configure(&Store::open(&db_path)?, &config)?;
    let sync_config = config.clone();
    let mut engine = Engine::new(
        config,
        Store::open(&db_path)?,
        attestation_key,
        acceptance_key,
    );
    match (
        std::env::var("RELEASES_STUDIO_ACCEPTANCE_KEY").ok(),
        std::env::var("RELEASES_STUDIO_PROJECTS_JSON").ok(),
    ) {
        (Some(key), Some(projects)) => {
            let key = STANDARD.decode(key)?;
            let projects: Vec<(String, String)> = serde_json::from_str(&projects)?;
            engine = engine.with_studio_acceptance(key, projects)?;
        }
        (None, None) => {}
        _ => {
            return Err(
                "Studio acceptance key and project scope must be configured together".into(),
            );
        }
    }
    match cli.command {
        Command::DaggerSession | Command::BuildAccessForward(_) => {
            unreachable!("session/tunnel command exits before service configuration")
        }
        Command::NativeExec { .. } => {
            unreachable!("native exec exits before service configuration")
        }
        Command::ManagedReconcile { .. } => {
            unreachable!("managed reconciliation exits before legacy configuration")
        }
        Command::ManagedPublish { .. } => {
            unreachable!("managed publication exits before legacy configuration")
        }
        Command::ManagedArchive(_)
        | Command::ManagedAction(_)
        | Command::ManagedExecute(_)
        | Command::ManagedClaim(_)
        | Command::ManagedComplete(_) => {
            unreachable!("worker commands exit before legacy configuration")
        }
        Command::ManagedServe(_)
        | Command::ManagedSync(_)
        | Command::ManagedSyncMigrate(_)
        | Command::ManagedProject(_) => {
            unreachable!("managed commands exit before legacy configuration")
        }
        Command::Promote { request } => {
            let req = serde_json::from_slice(&std::fs::read(request)?)?;
            println!("{}", serde_json::to_string_pretty(&engine.promote(req)?)?);
        }
        Command::Serve => {
            let token = std::env::var("RELEASES_API_TOKEN")?;
            if token.len() < 32 {
                return Err("RELEASES_API_TOKEN must contain at least 32 bytes".into());
            }
            let state = AppState {
                engine: Arc::new(Mutex::new(engine)),
                token,
                db_path: db_path.clone(),
                config: sync_config.clone(),
            };
            for project in sync_config
                .projects
                .iter()
                .filter(|p| p.github.as_ref().is_some_and(|g| g.enabled))
            {
                let worker_config = Config {
                    projects: vec![project.clone()],
                };
                let worker_db = db_path.clone();
                std::thread::spawn(move || {
                    loop {
                        let started = std::time::Instant::now();
                        match Store::open(&worker_db)
                            .and_then(|store| releases::sync::tick(&store, &worker_config))
                        {
                            Ok(()) => (),
                            Err(_) => eprintln!("GitHub synchronization worker failed"),
                        }
                        std::thread::sleep(
                            std::time::Duration::from_secs(60).saturating_sub(started.elapsed()),
                        );
                    }
                });
            }
            let app = Router::new()
                .route("/healthz", get(|| async { StatusCode::OK }))
                .route("/v1/capabilities", get(capabilities))
                .route("/v1/releases", post(promote))
                .route("/v1/releases/{key}", get(status))
                .route("/v1/releases/{key}/recover", post(recover_held))
                .route("/v1/previews", post(preview))
                .route("/v1/previews/{id}", get(preview_status))
                .route("/v1/events", get(events))
                .route("/v1/sync", get(sync_status))
                .route("/v1/sync/{release_id}/retry", post(sync_retry))
                .with_state(state)
                .layer(axum::middleware::from_fn(releases::telemetry::observe));
            let bind: SocketAddr = std::env::var("RELEASES_BIND")
                .unwrap_or_else(|_| "127.0.0.1:8082".into())
                .parse()?;
            let listener = tokio::net::TcpListener::bind(bind).await?;
            axum::serve(listener, app).await?;
        }
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct EventQuery {
    tenant_id: String,
    project_id: String,
    cursor: Option<String>,
    limit: Option<u32>,
}

async fn events(
    State(state): State<AppState>,
    Query(query): Query<EventQuery>,
    headers: HeaderMap,
) -> Result<Json<ReleaseEventPage>, (StatusCode, String)> {
    if !authorized(&headers, &state.token) {
        return Err((StatusCode::UNAUTHORIZED, "unauthorized".into()));
    }
    let after = query
        .cursor
        .as_deref()
        .unwrap_or("0")
        .parse::<u64>()
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid event cursor".into()))?;
    let page = Store::open(&state.db_path)
        .and_then(|store| {
            store.list_events(
                &query.tenant_id,
                &query.project_id,
                after,
                query.limit.unwrap_or(50),
            )
        })
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid event query".into()))?;
    Ok(Json(page))
}

async fn preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<PreviewRequest>,
) -> Result<Json<PreviewRecord>, (StatusCode, String)> {
    if !authorized(&headers, &state.token) {
        return Err((StatusCode::UNAUTHORIZED, "unauthorized".into()));
    }
    let engine = state.engine.lock().await;
    let result = tokio::task::block_in_place(|| engine.preview(req));
    result
        .map(Json)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))
}

async fn preview_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<PreviewRecord>, (StatusCode, String)> {
    if !authorized(&headers, &state.token) {
        return Err((StatusCode::UNAUTHORIZED, "unauthorized".into()));
    }
    Store::open(&state.db_path)
        .and_then(|store| store.get_preview(&id))
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()))?
        .map(Json)
        .ok_or((StatusCode::NOT_FOUND, "preview not found".into()))
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    use subtle::ConstantTimeEq;
    let expected = format!("Bearer {token}");
    headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .is_some_and(|actual| actual.as_bytes().ct_eq(expected.as_bytes()).into())
}

async fn promote(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ReleaseRequest>,
) -> Result<Json<ReleaseRecord>, (StatusCode, String)> {
    if !authorized(&headers, &state.token) {
        return Err((StatusCode::UNAUTHORIZED, "unauthorized".into()));
    }
    let engine = state.engine.lock().await;
    let result = tokio::task::block_in_place(|| engine.promote(req));
    result
        .map(Json)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))
}

async fn recover_held(
    State(state): State<AppState>,
    Path(key): Path<String>,
    headers: HeaderMap,
    Json(req): Json<ReleaseRequest>,
) -> Result<Json<ReleaseRecord>, (StatusCode, String)> {
    if !authorized(&headers, &state.token) {
        return Err((StatusCode::UNAUTHORIZED, "unauthorized".into()));
    }
    if key != req.idempotency_key {
        return Err((
            StatusCode::BAD_REQUEST,
            "recovery key must match the original request".into(),
        ));
    }
    let engine = state.engine.lock().await;
    tokio::task::block_in_place(|| engine.recover_held(req))
        .map(Json)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))
}

async fn status(
    State(state): State<AppState>,
    Path(key): Path<String>,
    Query(scope): Query<ReleaseScope>,
    headers: HeaderMap,
) -> Result<Json<ReleaseRecord>, (StatusCode, String)> {
    if !authorized(&headers, &state.token) {
        return Err((StatusCode::UNAUTHORIZED, "unauthorized".into()));
    }
    Store::open(&state.db_path)
        .and_then(|store| {
            Ok(store
                .find_release(&scope.tenant_id, &scope.project_id, &key)?
                .map(|(_, record)| record))
        })
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()))?
        .map(Json)
        .ok_or((StatusCode::NOT_FOUND, "release not found".into()))
}

#[derive(serde::Deserialize)]
struct ReleaseScope {
    tenant_id: String,
    project_id: String,
}

fn sync_scope(
    state: &AppState,
    headers: &HeaderMap,
    scope: &ReleaseScope,
) -> Result<(), (StatusCode, String)> {
    if !authorized(headers, &state.token) {
        return Err((StatusCode::UNAUTHORIZED, "unauthorized".into()));
    }
    if state
        .config
        .project(&scope.tenant_id, &scope.project_id)
        .is_none()
    {
        return Err((StatusCode::NOT_FOUND, "project not found".into()));
    }
    Ok(())
}
async fn sync_status(
    State(state): State<AppState>,
    Query(scope): Query<ReleaseScope>,
    headers: HeaderMap,
) -> Result<Json<releases::sync::SyncStatus>, (StatusCode, String)> {
    sync_scope(&state, &headers, &scope)?;
    Store::open(&state.db_path)
        .and_then(|store| releases::sync::status(&store, &scope.tenant_id, &scope.project_id))
        .map(Json)
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "synchronization read failed".into(),
            )
        })
}
async fn sync_retry(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(scope): Query<ReleaseScope>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<releases::sync::SyncStatus>), (StatusCode, String)> {
    sync_scope(&state, &headers, &scope)?;
    Store::open(&state.db_path)
        .and_then(|store| {
            releases::sync::retry(&store, &scope.tenant_id, &scope.project_id, &id)?;
            releases::sync::status(&store, &scope.tenant_id, &scope.project_id)
        })
        .map(|status| (StatusCode::ACCEPTED, Json(status)))
        .map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                "publication not retryable or not found".into(),
            )
        })
}

async fn capabilities(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if !authorized(&headers, &state.token) {
        return Err((StatusCode::UNAUTHORIZED, "unauthorized".into()));
    }
    Ok(Json(
        serde_json::json!({"schema_version":1,"native_artifact_protocol_version":1,"native_checkpoint_domain":"horde-native-checkpoint-v1","native_archive_format":"tar","native_artifact_store":"installation-owned"}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(flavor = "multi_thread")]
    async fn recovery_requires_bearer_and_matching_original_key_before_engine() {
        let config: Config = serde_json::from_str(include_str!("../config.example.json")).unwrap();
        let state = AppState {
            engine: Arc::new(Mutex::new(Engine::new(
                config.clone(),
                Store::open(":memory:").unwrap(),
                vec![0; 32],
                vec![0; 32],
            ))),
            token: "t".repeat(32),
            db_path: ":memory:".into(),
            config,
        };
        let request = ReleaseRequest {
            idempotency_key: "original".into(),
            expected_main_head: "invalid".into(),
            checkpoint_payload_b64: "invalid".into(),
            checkpoint_signature_hex: "invalid".into(),
            preview_id: "invalid".into(),
            artifact_digest: "invalid".into(),
            acceptance_payload_b64: "invalid".into(),
            acceptance_signature_hex: "invalid".into(),
        };
        let mut headers = HeaderMap::new();
        assert_eq!(
            recover_held(
                State(state.clone()),
                Path("original".into()),
                headers.clone(),
                Json(request.clone())
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::UNAUTHORIZED
        );
        headers.insert(
            "authorization",
            format!("Bearer {}", state.token).parse().unwrap(),
        );
        let error = recover_held(
            State(state),
            Path("replacement".into()),
            headers,
            Json(request),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            (
                StatusCode::BAD_REQUEST,
                "recovery key must match the original request".into()
            )
        );
    }

    #[test]
    fn synchronization_requires_bearer_and_registered_exact_scope() {
        let config: Config = serde_json::from_str(include_str!("../config.example.json")).unwrap();
        let project = &config.projects[0];
        let scope = ReleaseScope {
            tenant_id: project.tenant_id.clone(),
            project_id: project.project_id.clone(),
        };
        let state = AppState {
            engine: Arc::new(Mutex::new(Engine::new(
                config.clone(),
                Store::open(":memory:").unwrap(),
                vec![0; 32],
                vec![0; 32],
            ))),
            token: "t".repeat(32),
            db_path: ":memory:".into(),
            config,
        };
        let mut headers = HeaderMap::new();
        assert_eq!(
            sync_scope(&state, &headers, &scope).unwrap_err().0,
            StatusCode::UNAUTHORIZED
        );
        headers.insert(
            "authorization",
            format!("Bearer {}", state.token).parse().unwrap(),
        );
        assert!(sync_scope(&state, &headers, &scope).is_ok());
        let unknown = ReleaseScope {
            tenant_id: "other-tenant".into(),
            project_id: scope.project_id,
        };
        assert_eq!(
            sync_scope(&state, &headers, &unknown).unwrap_err().0,
            StatusCode::NOT_FOUND
        );
    }
}
