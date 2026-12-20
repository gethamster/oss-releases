//! Private settings boundary for independently managed release projects.
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use clap::Args;
use releases::{
    managed::Project,
    store::{InvalidRecord, Store},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, error::Error, net::SocketAddr, path::PathBuf, sync::Arc};
mod actions;
mod artifacts;
mod check_results;
mod claims;
mod completion;
mod execution;
mod holds;
mod observations;
mod observer;
mod preparation;
mod publication;
mod receiving;
mod runner;
mod secrets;
mod source;
mod system_tracks;
mod transfer;
mod webhooks;

#[derive(Args)]
pub struct Serve {
    #[arg(long)]
    database: PathBuf,
    #[arg(long)]
    scopes: PathBuf,
    #[arg(long)]
    artifact_spool: Option<PathBuf>,
    /// JSON array of enrolled Studio organization UUIDs; new project UUIDs may configure themselves.
    #[arg(long)]
    enrollment_tenants: Option<PathBuf>,
    #[arg(long)]
    publications: Option<PathBuf>,
    /// Private configuration for the separately authorized System track inspector.
    #[arg(long)]
    system_tracks_config: Option<PathBuf>,
    #[arg(long, default_value = "127.0.0.1:8083")]
    bind: SocketAddr,
    /// Read what the service reads when it starts and say whether this binary can serve
    /// with it; change nothing and open no port.
    #[arg(long)]
    check: bool,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct Scope {
    tenant_id: String,
    project_id: String,
}

#[derive(Clone)]
struct Api {
    database: PathBuf,
    artifact_spool: Option<PathBuf>,
    scopes: Arc<BTreeSet<Scope>>,
    publication_scopes: Arc<BTreeSet<Scope>>,
    enrollment_tenants: Arc<BTreeSet<String>>,
    token: Arc<String>,
    preparation_token: Option<Arc<String>>,
}

impl Api {
    fn authorize(&self, headers: &HeaderMap, scope: &(String, String)) -> Result<(), StatusCode> {
        if !crate::authorized(headers, &self.token) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        if !self.allows(scope) {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(())
    }
    fn is_preparation_service(&self, headers: &HeaderMap) -> bool {
        self.preparation_token
            .as_ref()
            .is_some_and(|token| crate::authorized(headers, token))
    }

    fn authorize_preparation(
        &self,
        headers: &HeaderMap,
        scope: &(String, String),
    ) -> Result<(), StatusCode> {
        if self.is_preparation_service(headers)
            && [&scope.0, &scope.1].iter().all(|value| {
                !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
            })
        {
            return Ok(());
        }
        self.authorize(headers, scope)
    }

    fn authorize_build(
        &self,
        headers: &HeaderMap,
        scope: &(String, String),
        id: &str,
    ) -> Result<(), StatusCode> {
        if self.authorize(headers, scope).is_ok() {
            return Ok(());
        }
        self.authorize_preparation(headers, scope)?;
        let store = Store::open(&self.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let build = store
            .find_build(&scope.0, &scope.1, id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::NOT_FOUND)?;
        if build.configuration.preparation.is_none() {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(())
    }

    fn allows(&self, scope: &(String, String)) -> bool {
        self.scopes.contains(&Scope {
            tenant_id: scope.0.clone(),
            project_id: scope.1.clone(),
        }) || (self.enrollment_tenants.contains(&scope.0)
            && uuid::Uuid::parse_str(&scope.1).is_ok())
    }

    fn configured_scopes(&self) -> Result<Vec<Scope>, StatusCode> {
        let store = Store::open(&self.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(store
            .managed_project_scopes()
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .into_iter()
            .filter(|scope| {
                self.allows(scope)
                    || self.preparation_token.is_some()
                        && store
                            .has_preparation_scope(&scope.0, &scope.1)
                            .unwrap_or(false)
            })
            .map(|(tenant_id, project_id)| Scope {
                tenant_id,
                project_id,
            })
            .collect())
    }
}

fn router(api: Api) -> Router {
    let webhook = webhooks::router(
        api.clone(),
        std::env::var("RELEASES_SOURCE_WEBHOOK_SECRET").ok(),
    );
    Router::new()
        .route(
            "/v1/managed/{tenant}/{project}/actions/{id}/transfer",
            axum::routing::post(transfer::access),
        )
        .route(
            "/v1/managed/{tenant}/{project}/actions/{id}/transfer/git/{name}/{*path}",
            axum::routing::get(transfer::git)
                .post(transfer::git)
                .layer(DefaultBodyLimit::max(1024 * 1024)),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/transfer/git/{name}/{*path}",
            axum::routing::get(transfer::git)
                .post(transfer::git)
                .layer(DefaultBodyLimit::max(1024 * 1024)),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/transfer",
            axum::routing::post(transfer::access),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/transfer/upload",
            axum::routing::post(transfer::upload),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/transfer/retain",
            axum::routing::post(transfer::retain),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/transfer/download",
            axum::routing::post(transfer::download),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/observations",
            axum::routing::post(observations::record),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/check-results/{target}",
            axum::routing::put(check_results::record),
        )
        .route(
            "/v1/managed/{tenant}/{project}/preparations",
            get(preparation::current)
                .post(preparation::enqueue)
                .delete(preparation::remove)
                .layer(DefaultBodyLimit::max(preparation::MAX_REQUEST_BYTES)),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/source-bundles/{name}",
            get(source::bundle),
        )
        .route(
            "/v1/managed/{tenant}/{project}/actions",
            get(actions::pending),
        )
        .route(
            "/v1/managed/{tenant}/{project}/actions/{id}",
            get(actions::detail),
        )
        .route(
            "/v1/managed/{tenant}/{project}/actions/{id}/claim",
            axum::routing::post(actions::claim),
        )
        .route(
            "/v1/managed/{tenant}/{project}/actions/{id}/renew",
            axum::routing::post(actions::renew),
        )
        .route(
            "/v1/managed/{tenant}/{project}/actions/{id}/secrets",
            axum::routing::post(actions::secrets),
        )
        .route(
            "/v1/managed/{tenant}/{project}/actions/{id}/complete",
            axum::routing::post(actions::complete).layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/v1/managed/{tenant}/{project}/actions/{id}/logs/{digest}",
            axum::routing::put(actions::upload).layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/secrets",
            axum::routing::post(secrets::resolve),
        )
        .route("/v1/managed/projects", get(projects))
        .route(
            "/v1/managed/{tenant}/{project}/execution",
            get(execution::connection),
        )
        .route("/v1/managed/{tenant}/{project}/holds", get(holds::read))
        .route(
            "/v1/managed/{tenant}/{project}/capabilities",
            get(capabilities),
        )
        .route(
            "/v1/managed/{tenant}/{project}/configuration",
            get(configuration).put(configure),
        )
        .route(
            "/v1/managed/{tenant}/{project}/configuration/events",
            get(configuration_events),
        )
        .route("/v1/managed/{tenant}/{project}/hold", get(hold))
        .route("/v1/managed/{tenant}/{project}/builds", get(builds))
        .route("/v1/managed/{tenant}/{project}/builds/{id}", get(build))
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/abandon",
            axum::routing::post(abandon),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/source",
            get(source::download),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/claim",
            axum::routing::post(claims::claim),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/runner",
            axum::routing::post(runner::dispatch).layer(DefaultBodyLimit::max(runner::LIMIT)),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/renew",
            axum::routing::post(claims::renew),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/complete",
            axum::routing::post(completion::complete).layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route(
            "/v1/managed/{tenant}/{project}/builds/{id}/artifacts/{digest}",
            get(artifacts::download).put(receiving::upload),
        )
        .route(
            "/v1/managed/{tenant}/{project}/reconcile",
            axum::routing::post(reconcile),
        )
        .layer(DefaultBodyLimit::max(65_536))
        .with_state(api)
        .merge(webhook)
}

async fn capabilities(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    api.authorize(&headers, &scope)?;
    let publication = api.publication_scopes.contains(&Scope {
        tenant_id: scope.0,
        project_id: scope.1,
    });
    Ok(Json(
        serde_json::json!({"publication":publication,"post_build":true,"direct_transfer":std::env::var_os("RELEASES_BUILD_TRANSFER_URL").is_some() && std::env::var_os("RELEASES_BUILD_STORAGE").is_some()}),
    ))
}

async fn projects(
    State(api): State<Api>,
    headers: HeaderMap,
) -> Result<Json<Vec<Scope>>, StatusCode> {
    if !crate::authorized(&headers, &api.token) && !api.is_preparation_service(&headers) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let mut scopes = api.configured_scopes()?;
    if api.is_preparation_service(&headers) {
        let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        scopes.retain(|s| {
            store
                .current_preparations(&s.tenant_id, &s.project_id)
                .is_ok_and(|v| !v.is_empty())
        });
    }
    Ok(Json(scopes))
}

async fn reconcile(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
) -> Result<Json<Option<releases::managed::Build>>, StatusCode> {
    api.authorize(&headers, &scope)?;
    let scope = Scope {
        tenant_id: scope.0,
        project_id: scope.1,
    };
    observer::once(&api, &scope)
        .await
        .map(Json)
        .map_err(|_| StatusCode::BAD_GATEWAY)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    #[serde(default = "default_limit")]
    limit: u32,
    #[serde(default)]
    pending: bool,
    source_commit: Option<String>,
    environment: Option<String>,
}

fn default_limit() -> u32 {
    20
}

async fn builds(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<releases::managed::Build>>, StatusCode> {
    api.authorize_preparation(&headers, &scope)?;
    if !(1..=100).contains(&page.limit) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut builds = match (
        page.source_commit.as_deref(),
        page.environment.as_deref(),
        page.pending,
    ) {
        (None, None, true) => store.pending_builds(&scope.0, &scope.1, page.limit),
        (None, None, false) => store.recent_builds(&scope.0, &scope.1, page.limit),
        (Some(commit), Some(environment), false)
            if releases::git::valid_sha(commit)
                && environment.len() <= 128
                && environment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)) =>
        {
            store.builds_for_source_commit(&scope.0, &scope.1, commit, environment, page.limit)
        }
        _ => return Err(StatusCode::BAD_REQUEST),
    }
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if api.is_preparation_service(&headers) {
        builds.retain(|b| b.configuration.preparation.is_some());
    }
    // Finished builds recorded before finished_at existed still have it on the receipt.
    for build in &mut builds {
        // Pending builds are outstanding by definition and keep their stored state.
        if !page.pending {
            build.state = store
                .reported_state(&scope.0, &scope.1, build)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        }
        if build.finished_at.is_none()
            && matches!(
                build.state,
                releases::managed::State::Succeeded | releases::managed::State::Failed
            )
            && let Some(receipt) = store
                .build_result(&scope.0, &scope.1, &build.id)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            build.finished_at = Some(receipt.completed_at);
        }
    }
    Ok(Json(builds))
}

/// An operator ends a queued or running build as failed and frees its provider.
async fn abandon(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
) -> Result<Json<releases::managed::Receipt>, StatusCode> {
    // The operator token only: build workers and the preparation service cannot.
    api.authorize(&headers, &(tenant.clone(), project.clone()))?;
    tokio::task::spawn_blocking(move || {
        let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        match store.abandon_build(&tenant, &project, &id, chrono::Utc::now().timestamp()) {
            Ok(releases::managed::Abandon::Abandoned(receipt)) => {
                eprintln!("managed build abandoned by operator: {tenant}/{project}/{id}");
                Ok(Json(receipt))
            }
            Ok(releases::managed::Abandon::AlreadyFinished) => Err(StatusCode::CONFLICT),
            Ok(releases::managed::Abandon::NotFound) => Err(StatusCode::NOT_FOUND),
            Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
        }
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
}

async fn build(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    api.authorize_build(&headers, &(tenant.clone(), project.clone()), &id)?;
    let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut build = store
        .find_build(&tenant, &project, &id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    build.state = store
        .reported_state(&tenant, &project, &build)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let result = store
        .build_result(&tenant, &project, &id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    // Report the same build record as the list: older finished builds take
    // finished_at from their receipt.
    if build.finished_at.is_none()
        && matches!(
            build.state,
            releases::managed::State::Succeeded | releases::managed::State::Failed
        )
        && let Some(receipt) = &result
    {
        build.finished_at = Some(receipt.completed_at);
    }
    let publications = store
        .build_publications(&tenant, &project, &id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let actions = store
        .build_actions(&tenant, &project, &id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let execution = store
        .execution_assignment("build", &id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    // A release check's results on this build, one per deployment target
    // (`releases-check-results`). A build no check reported on reads as it did before.
    let checks = store
        .build_check_results(&tenant, &project, &id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut build = serde_json::to_value(build).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if !checks.is_empty() {
        build["check_results"] = serde_json::json!(checks);
    }
    Ok(Json(
        serde_json::json!({"build":build,"result":result,"publications":publications,"actions":actions,"execution":execution}),
    ))
}

/// The project's configuration, or `null`. A stored configuration this binary
/// cannot read is 422 with its revision, so an operator can replace it with a
/// complete configuration at a higher revision.
async fn configuration(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
) -> Result<Response, StatusCode> {
    api.authorize(&headers, &scope)?;
    let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match store.managed_project(&scope.0, &scope.1) {
        Ok(project) => Ok(Json(project).into_response()),
        Err(error) => {
            let invalid = error
                .downcast::<InvalidRecord>()
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            invalid.alert();
            let revision = store
                .managed_project_revision(&scope.0, &scope.1)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(serde_json::json!({
                    "error": "invalid_configuration",
                    "revision": revision,
                    "message": format!("{invalid}. Replace it with a complete configuration at a higher revision."),
                })),
            )
                .into_response())
        }
    }
}

/// Why the project's newest source commit has no build, or `null`.
async fn hold(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
) -> Result<Json<Option<releases::managed::Hold>>, StatusCode> {
    api.authorize(&headers, &scope)?;
    let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(
        store
            .reconciliation_hold(&scope.0, &scope.1)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    ))
}

/// True when SQLite refused because another writer held the database past the busy
/// timeout. A store helper may wrap that error, so this looks through the whole cause chain.
fn database_busy(error: &(dyn std::error::Error + 'static)) -> bool {
    std::iter::successors(Some(error), |&error| error.source()).any(|error| {
        matches!(
            error.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(failure, _)) if matches!(
                failure.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
        )
    })
}

/// A configuration the store did not save. A newer stored revision or a project it
/// refuses stays the caller's conflict (409), as before. A database another writer
/// held past the busy timeout is not: 503 with the reason, so a caller can tell a
/// busy service from a conflict and try again (9 Dec 2026: the Mac release check
/// read a locked database as a conflict). Every refusal is logged with its reason.
fn configuration_not_stored(
    scope: &(String, String),
    error: &(dyn std::error::Error + 'static),
) -> (StatusCode, String) {
    let busy = database_busy(error);
    let reason: String = error
        .to_string()
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect();
    eprintln!(
        "managed configuration of {}/{} was not stored ({}): {reason}",
        scope.0,
        scope.1,
        if busy { "database busy" } else { "refused" }
    );
    if busy {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("the Releases database is busy; try the configuration again: {reason}"),
        )
    } else {
        (StatusCode::CONFLICT, reason)
    }
}

async fn configure(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
    Json(body): Json<serde_json::Value>,
) -> Result<StatusCode, (StatusCode, String)> {
    let plain = |status: StatusCode| (status, String::new());
    api.authorize(&headers, &scope).map_err(plain)?;
    let project: Project =
        releases::managed::strict(body).map_err(|_| plain(StatusCode::UNPROCESSABLE_ENTITY))?;
    if matches!(
        project.mode,
        releases::managed::Mode::Publish | releases::managed::Mode::Deploy
    ) && project.publication.is_none()
        && !api.publication_scopes.contains(&Scope {
            tenant_id: scope.0.clone(),
            project_id: scope.1.clone(),
        })
    {
        return Err(plain(StatusCode::CONFLICT));
    }
    if project.source.tenant_id != scope.0 || project.source.project_id != scope.1 {
        return Err(plain(StatusCode::FORBIDDEN));
    }
    let store = Store::open(&api.database).map_err(|_| plain(StatusCode::INTERNAL_SERVER_ERROR))?;
    let name = headers
        .get(ACTOR_HEADER)
        .and_then(|value| value.to_str().ok());
    store
        .configure_project_by(
            &project,
            &releases::managed::Actor::api_token(&api.token, name),
        )
        .map_err(|error| configuration_not_stored(&scope, error.as_ref()))?;
    Ok(StatusCode::NO_CONTENT)
}

/// A caller of the configuration API may name itself (an operator, a tool) in
/// this header; the change is recorded with that name next to its token.
pub(crate) const ACTOR_HEADER: &str = "x-releases-actor";

#[derive(serde::Deserialize)]
struct EventsQuery {
    limit: Option<u32>,
}

/// The project's newest configuration changes (at most 100), newest first: who
/// wrote each revision, when, and every changed field before and after.
async fn configuration_events(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
    axum::extract::Query(query): axum::extract::Query<EventsQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    api.authorize(&headers, &scope)?;
    let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let events = store
        .configuration_events(&scope.0, &scope.1, query.limit.unwrap_or(20))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({ "events": events })))
}

/// A settings file of the service. Its error names the file: an install that asks
/// `--check` shows that line as the reason it does not move to this binary.
fn settings_file<T: serde::de::DeserializeOwned>(
    path: &std::path::Path,
) -> Result<T, Box<dyn Error>> {
    crate::managed_worker::read_json(path)
        .map_err(|error| format!("{} cannot be read: {error}", path.display()).into())
}

impl Serve {
    pub async fn run(&self) -> Result<(), Box<dyn Error>> {
        let scopes: BTreeSet<Scope> = settings_file(&self.scopes)?;
        let enrollment_tenants: BTreeSet<String> = self
            .enrollment_tenants
            .as_deref()
            .map(settings_file)
            .transpose()?
            .unwrap_or_default();
        if enrollment_tenants.len() > 1024
            || enrollment_tenants
                .iter()
                .any(|id| uuid::Uuid::parse_str(id).is_err())
        {
            return Err("enrolled tenants must be Studio organization UUIDs".into());
        }
        let preparation_token = std::env::var("RELEASES_PREPARATION_TOKEN")
            .ok()
            .map(|token| {
                if token.len() < 32 {
                    Err("RELEASES_PREPARATION_TOKEN must contain at least 32 bytes")
                } else {
                    Ok(Arc::new(token))
                }
            })
            .transpose()?;
        if (scopes.is_empty() && enrollment_tenants.is_empty() && preparation_token.is_none())
            || scopes.len() > 1024
            || scopes.iter().any(|s| {
                [&s.tenant_id, &s.project_id]
                    .iter()
                    .any(|v| v.is_empty() || v.len() > 256 || v.chars().any(char::is_control))
            })
        {
            return Err("provide explicit valid tenant/project scopes for the managed API".into());
        }
        let token =
            std::env::var("RELEASES_API_TOKEN").map_err(|_| "RELEASES_API_TOKEN is not set")?;
        if token.len() < 32 {
            return Err("RELEASES_API_TOKEN must contain at least 32 bytes".into());
        }
        let system_tracks =
            system_tracks::configured(self.system_tracks_config.as_deref(), &token)?;
        let publications = publication::load(self.publications.as_deref(), &scopes)?;
        if !publications.is_empty() && self.artifact_spool.is_none() {
            return Err("automatic publication requires an artifact spool".into());
        }
        if self.check {
            // For an install that is about to move its service to this binary: every
            // file and setting above was read as the service reads it. The database
            // is not opened for writing; `Store::check` says what it does prove.
            Store::check(&self.database)?;
            println!("this binary can serve with these settings and this database");
            return Ok(());
        }
        // Rows stored before slots removed their own superseded builds, and
        // projects with no slot left. A failure here must not stop the service.
        match Store::open(&self.database)?
            .discard_unnamed_preparations(chrono::Utc::now().timestamp())
        {
            Ok(0) => {}
            Ok(removed) => eprintln!(
                "removed {removed} dependency preparation builds that have no result and no slot"
            ),
            Err(error) => {
                eprintln!("dependency preparation builds without a slot were not removed: {error}")
            }
        }
        releases::telemetry::start_managed(self.database.clone());
        let listener = tokio::net::TcpListener::bind(self.bind).await?;
        let publication_scopes = publications
            .iter()
            .map(|target| target.scope.clone())
            .collect();
        let api = Api {
            publication_scopes: Arc::new(publication_scopes),
            database: self.database.clone(),
            artifact_spool: self.artifact_spool.clone(),
            scopes: Arc::new(scopes),
            enrollment_tenants: Arc::new(enrollment_tenants),
            token: Arc::new(token),
            preparation_token,
        };
        let (stop, receiver) = tokio::sync::watch::channel(false);
        let observer = tokio::spawn(observer::run(api.clone(), receiver.clone()));
        let tracks = tokio::spawn(system_tracks::refresh(
            system_tracks.clone(),
            receiver.clone(),
        ));
        let publisher = tokio::spawn(publication::run(api.clone(), publications, receiver));
        let result = axum::serve(
            listener,
            router(api)
                .merge(system_tracks::router(system_tracks))
                .layer(axum::middleware::from_fn(releases::telemetry::observe)),
        )
        .with_graceful_shutdown(shutdown())
        .await;
        let _ = stop.send(true);
        observer.await?;
        publisher.await?;
        tracks.await?;
        result.map_err(Into::into)
    }
}

async fn shutdown() {
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! { _=tokio::signal::ctrl_c()=>{}, _=term.recv()=>{} }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preparation_authority_does_not_enroll_application_releases() {
        let root = tempfile::tempdir().unwrap();
        let token = "p".repeat(40);
        let api = Api {
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::default(),
            publication_scopes: Arc::default(),
            enrollment_tenants: Arc::default(),
            token: Arc::new("a".repeat(40)),
            preparation_token: Some(Arc::new(token.clone())),
        };
        Store::open(&api.database).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        let scope = (
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        );
        assert!(api.authorize_preparation(&headers, &scope).is_ok());
        assert_eq!(
            api.authorize(&headers, &scope),
            Err(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            api.authorize_build(&headers, &scope, "missing"),
            Err(StatusCode::NOT_FOUND)
        );
        assert!(
            api.authorize_preparation(&headers, &("".into(), scope.1))
                .is_err()
        );
    }

    #[test]
    fn organization_enrollment_admits_only_its_project_ids() {
        let root = tempfile::tempdir().unwrap();
        let tenant = uuid::Uuid::new_v4().to_string();
        let project = uuid::Uuid::new_v4().to_string();
        let api = Api {
            publication_scopes: Arc::default(),
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::default(),
            token: Arc::new("t".repeat(40)),
            preparation_token: None,
            enrollment_tenants: Arc::new(BTreeSet::from([tenant.clone()])),
        };
        assert!(api.allows(&(tenant.clone(), project.clone())));
        assert!(!api.allows(&("other".into(), project)));
        assert!(!api.allows(&(tenant, "not-a-project-id".into())));
        assert!(api.configured_scopes().unwrap().is_empty());
    }

    #[tokio::test]
    async fn private_settings_enforce_scope_versions_and_survive_service_restart() {
        let root = tempfile::tempdir().unwrap();
        let api = Api {
            publication_scopes: Arc::default(),
            database: root.path().join("releases.db"),
            artifact_spool: Some(root.path().join("artifacts")),
            scopes: Arc::new(BTreeSet::from([Scope {
                tenant_id: "tenant".into(),
                project_id: "project".into(),
            }])),
            enrollment_tenants: Arc::default(),
            token: Arc::new("t".repeat(40)),
            preparation_token: None,
        };
        Store::open(&api.database).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = router(api.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let path = format!("{url}/v1/managed/tenant/project/configuration");
        let client = reqwest::Client::new();
        assert_eq!(
            client.get(&path).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let auth = format!("Bearer {}", api.token);
        let empty = client
            .get(&path)
            .header("authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(empty.status(), StatusCode::OK);
        assert_eq!(empty.text().await.unwrap(), "null");
        let wake = format!("{url}/v1/managed/tenant/project/reconcile");
        assert_eq!(
            client.post(&wake).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            client
                .post(&wake)
                .header("authorization", &auth)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "null"
        );
        let mut project = json!({"source":{
            "provider":"our_git","tenant_id":"tenant","project_id":"project","repository_id":"repo",
            "remote":"/not-read-by-settings","branch":"main","credential_env":null
        },"mode":"disabled","revision":1,"recipe":"release.json","platform":"linux/amd64","required_checks":["test"]});
        let save = |body: serde_json::Value| {
            client
                .put(&path)
                .header("authorization", &auth)
                .header("content-type", "application/json")
                .body(body.to_string())
                .send()
        };
        let mut foreign = project.clone();
        foreign["source"]["project_id"] = "other".into();
        assert_eq!(save(foreign).await.unwrap().status(), StatusCode::FORBIDDEN);
        assert_eq!(
            save(project.clone()).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        let mut secret = project.clone();
        secret["source"]["secret_value"] = "must-not-be-stored".into();
        assert_eq!(
            save(secret).await.unwrap().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // Stored settings tolerate fields from a newer binary; requests do not.
        let mut unknown = project.clone();
        unknown["added_later"] = true.into();
        assert_eq!(
            save(unknown).await.unwrap().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        project["mode"] = "build_only".into();
        assert_eq!(
            save(project.clone()).await.unwrap().status(),
            StatusCode::CONFLICT
        );
        project["revision"] = 2.into();
        assert_eq!(
            save(project.clone()).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        let store = Store::open(&api.database).unwrap();
        let source = releases::source::MergedRevision {
            schema_version: 1,
            tenant_id: "tenant".into(),
            project_id: "project".into(),
            repository_id: "repo".into(),
            branch_ref: "refs/heads/main".into(),
            commit_sha: "a".repeat(40),
            tree_sha: "b".repeat(40),
        };
        let source_id = store.record_source(&source).unwrap();
        let queued = store
            .enqueue_build(
                "tenant",
                "project",
                &source_id,
                releases::managed::Configuration {
                    preparation: None,
                    mode: releases::managed::Mode::BuildOnly,
                    revision: 2,
                    repository_id: "repo".into(),
                    branch: "main".into(),
                    recipe: "release.json".into(),
                    recipe_sha256: "c".repeat(64),
                    platform: "linux/amd64".into(),
                    required_checks: vec!["test".into()],
                    environment: String::new(),
                    variables: Default::default(),
                    source_inputs: Default::default(),
                    declared_source_inputs: Default::default(),
                    artifact_inputs: Default::default(),
                    secrets: Default::default(),
                    publication: None,
                    deployment: None,
                },
            )
            .unwrap();
        let builds_url = format!("{url}/v1/managed/tenant/project/builds");
        assert_eq!(
            client.get(&builds_url).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let listed = client
            .get(&builds_url)
            .header("authorization", &auth)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<releases::managed::Build>>(&listed).unwrap(),
            vec![queued.clone()]
        );
        let other_commit = releases::source::MergedRevision {
            commit_sha: "d".repeat(40),
            ..source.clone()
        };
        let newer = store.record_source(&other_commit).unwrap();
        store
            .enqueue_build("tenant", "project", &newer, queued.configuration.clone())
            .unwrap();
        store
            .enqueue_build(
                "tenant",
                "project",
                &source_id,
                releases::managed::Configuration {
                    environment: "production".into(),
                    ..queued.configuration.clone()
                },
            )
            .unwrap();
        let other_project = releases::source::MergedRevision {
            project_id: "other".into(),
            ..source.clone()
        };
        let foreign = store.record_source(&other_project).unwrap();
        store
            .enqueue_build("tenant", "other", &foreign, queued.configuration.clone())
            .unwrap();
        let filtered = client
            .get(format!(
                "{builds_url}?limit=1&environment=&source_commit={}",
                source.commit_sha
            ))
            .header("authorization", &auth)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Vec<releases::managed::Build>>()
            .await
            .unwrap();
        // The newer commit of the branch is now the one to build; the list and
        // detail say so, and the stored record stays queued for a later claim.
        assert_eq!(
            filtered,
            vec![releases::managed::Build {
                state: releases::managed::State::Superseded,
                ..queued.clone()
            }]
        );
        let pending = client
            .get(format!("{builds_url}?pending=true"))
            .header("authorization", &auth)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Vec<releases::managed::Build>>()
            .await
            .unwrap();
        assert!(
            pending
                .iter()
                .all(|build| build.id != queued.id
                    && build.state == releases::managed::State::Queued)
        );
        assert_eq!(
            store
                .find_build("tenant", "project", &queued.id)
                .unwrap()
                .unwrap(),
            queued
        );
        assert_eq!(
            client
                .get(format!("{builds_url}?limit=101"))
                .header("authorization", &auth)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        let detail = client
            .get(format!("{builds_url}/{}", queued.id))
            .header("authorization", &auth)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let detail: serde_json::Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(detail["publications"], serde_json::json!([]));
        assert_eq!(detail["build"]["id"], queued.id);
        assert_eq!(detail["build"]["state"], "superseded");
        assert!(detail["result"].is_null());
        use sha2::Digest;
        let bytes = b"verified build-only artifact";
        let artifact = releases::managed::Artifact {
            name: "build.txt".into(),
            digest: releases::managed::ContentDigest::Sha256(hex::encode(sha2::Sha256::digest(
                bytes,
            ))),
            size: bytes.len() as u64,
        };
        let spool =
            releases::managed::ArtifactStore::open(api.artifact_spool.as_ref().unwrap(), 1024)
                .unwrap();
        let download = format!(
            "{builds_url}/{}/artifacts/{}",
            queued.id,
            artifact.digest.hex()
        );
        assert_eq!(
            client
                .get(&download)
                .header("authorization", &auth)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        let claim_url = format!("{builds_url}/{}/claim", queued.id);
        let operation = uuid::Uuid::new_v4();
        let request = json!({"operation_id":operation.to_string(),"lease_seconds":60});
        let claim_request = |body: serde_json::Value| {
            client
                .post(&claim_url)
                .header("authorization", &auth)
                .header("content-type", "application/json")
                .body(body.to_string())
                .send()
        };
        let response = claim_request(request.clone()).await.unwrap();
        assert_eq!(response.headers()["cache-control"], "no-store");
        let claim: releases::managed::Claim =
            serde_json::from_str(&response.text().await.unwrap()).unwrap();
        let replay: releases::managed::Claim =
            serde_json::from_str(&claim_request(request).await.unwrap().text().await.unwrap())
                .unwrap();
        assert_eq!(claim.token, replay.token);
        assert_eq!(claim.expires_at, replay.expires_at);
        assert_eq!(
            claim_request(json!({"operation_id":uuid::Uuid::new_v4().to_string()}))
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "null"
        );
        let secret_url = format!("{builds_url}/{}/secrets", queued.id);
        let rejected = client
            .post(&secret_url)
            .header("authorization", &auth)
            .header("x-release-claim", uuid::Uuid::nil().to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
        let allowed = client
            .post(&secret_url)
            .header("authorization", &auth)
            .header("x-release-claim", &claim.token)
            .send()
            .await
            .unwrap();
        assert_eq!(allowed.headers()["cache-control"], "no-store");
        assert_eq!(allowed.status(), StatusCode::OK);
        assert_eq!(allowed.text().await.unwrap(), "{}");
        let renew_url = format!("{builds_url}/{}/renew", queued.id);
        let renew = |token: &str| {
            client
                .post(&renew_url)
                .header("authorization", &auth)
                .header("content-type", "application/json")
                .body(json!({"token":token,"lease_seconds":60}).to_string())
                .send()
        };
        assert_eq!(
            renew(&claim.token).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            renew(&uuid::Uuid::nil().to_string())
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        let upload = |data: Vec<u8>, token: &str| {
            client
                .put(&download)
                .header("authorization", &auth)
                .header("x-release-claim", token)
                .body(data)
                .send()
        };
        assert_eq!(
            client
                .put(&download)
                .header("authorization", &auth)
                .body(bytes.to_vec())
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            upload(bytes.to_vec(), &uuid::Uuid::nil().to_string())
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            upload(b"wrong bytes".to_vec(), &claim.token)
                .await
                .unwrap()
                .status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            upload(bytes.to_vec(), &claim.token).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            upload(bytes.to_vec(), &claim.token).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        let file = spool.verify("tenant", "project", &artifact).unwrap();
        let mut log = artifact.clone();
        log.name = "logs/test.log".into();
        let execution = releases::managed::Execution {
            diagnostics: None,
            timings: Default::default(),
            build_id: queued.id.clone(),
            outcome: releases::managed::Outcome::Succeeded {
                checks: vec![releases::managed::Check {
                    name: "test".into(),
                    passed: true,
                    evidence: artifact.digest.clone(),
                }],
                artifacts: vec![artifact.clone()],
            },
            logs: vec![log.clone()],
        };
        let complete_url = format!("{builds_url}/{}/complete", queued.id);
        let complete = |execution: &releases::managed::Execution, token: &str| {
            client
                .post(&complete_url)
                .header("authorization", &auth)
                .header("x-release-claim", token)
                .header("content-type", "application/json")
                .body(serde_json::to_vec(execution).unwrap())
                .send()
        };
        let mut invalid = execution.clone();
        invalid.logs.clear();
        assert_eq!(
            complete(&invalid, &claim.token).await.unwrap().status(),
            StatusCode::CONFLICT
        );
        invalid.logs = vec![log; 66];
        assert_eq!(
            complete(&invalid, &claim.token).await.unwrap().status(),
            StatusCode::CONFLICT
        );
        assert_eq!(
            complete(&execution, &uuid::Uuid::nil().to_string())
                .await
                .unwrap()
                .status(),
            StatusCode::CONFLICT
        );
        let response = complete(&execution, &claim.token).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let receipt: releases::managed::Receipt =
            serde_json::from_str(&response.text().await.unwrap()).unwrap();
        let replay: releases::managed::Receipt = serde_json::from_str(
            &complete(&execution, &claim.token)
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(replay, receipt);
        assert_eq!(
            client.get(&download).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        let response = client
            .get(&download)
            .header("authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()["x-content-sha256"],
            artifact.digest.hex()
        );
        assert_eq!(response.bytes().await.unwrap().as_ref(), bytes);
        assert_eq!(
            client
                .get(download.replace("/tenant/", "/other/"))
                .header("authorization", &auth)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            client
                .get(format!(
                    "{builds_url}/{}/artifacts/{}",
                    queued.id,
                    "f".repeat(64)
                ))
                .header("authorization", &auth)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        std::fs::write(file, b"tampered").unwrap();
        assert_eq!(
            client
                .get(&download)
                .header("authorization", &auth)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            client
                .get(format!("{url}/v1/managed/other/project/configuration"))
                .header("authorization", &auth)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            client
                .get(format!("{url}/v1/releases/promote"))
                .header("authorization", &auth)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        server.abort();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v1/managed/tenant/project/configuration",
            listener.local_addr().unwrap()
        );
        let app = router(api);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let read = client
            .get(url)
            .header("authorization", auth)
            .send()
            .await
            .unwrap();
        let persisted: serde_json::Value =
            serde_json::from_str(&read.text().await.unwrap()).unwrap();
        assert_eq!(persisted, project);
        server.abort();
    }

    #[test]
    fn a_busy_error_wrapped_by_another_error_is_still_busy() {
        #[derive(Debug)]
        struct Wrapped(rusqlite::Error);
        impl std::fmt::Display for Wrapped {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "storing the project: {}", self.0)
            }
        }
        impl std::error::Error for Wrapped {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let locked = || {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some("database is locked".into()),
            )
        };
        let scope = ("tenant".to_string(), "project".to_string());
        let (direct, _) = configuration_not_stored(&scope, &locked());
        let (wrapped, reason) = configuration_not_stored(&scope, &Wrapped(locked()));
        assert_eq!(direct, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(wrapped, StatusCode::SERVICE_UNAVAILABLE);
        assert!(reason.contains("storing the project"), "{reason}");
        let refused: Box<dyn std::error::Error> =
            "project configuration changed; use a newer revision".into();
        assert_eq!(
            configuration_not_stored(&scope, refused.as_ref()).0,
            StatusCode::CONFLICT
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_configuration_change_is_kept_with_its_actor_time_and_fields() {
        let root = tempfile::tempdir().unwrap();
        let api = Api {
            publication_scopes: Arc::default(),
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::new(BTreeSet::from([Scope {
                tenant_id: "tenant".into(),
                project_id: "project".into(),
            }])),
            enrollment_tenants: Arc::default(),
            token: Arc::new("t".repeat(40)),
            preparation_token: None,
        };
        Store::open(&api.database).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let path = format!(
            "http://{}/v1/managed/tenant/project/configuration",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(axum::serve(listener, router(api.clone())).into_future());
        let client = reqwest::Client::new();
        let auth = format!("Bearer {}", api.token);
        let project = |revision: u64, mode: &str| {
            json!({"source":{
                "provider":"our_git","tenant_id":"tenant","project_id":"project","repository_id":"repo",
                "remote":"/not-read-by-settings","branch":"main","credential_env":null
            },"mode":mode,"revision":revision,"recipe":"release.json","platform":"linux/amd64",
              "required_checks":["test"],"publication":{"variables":{"TARGET":"r2"},
              "secrets":{"PUBLISH_KEY":{"id":"7f0c3a52-5d1e-4c1b-9a43-2f1b8e0d6a10","revision":3}}}})
        };
        let put = |body: serde_json::Value, name: Option<&'static str>| {
            let request = client.put(&path).header("authorization", &auth).json(&body);
            match name {
                Some(name) => request.header(ACTOR_HEADER, name),
                None => request,
            }
            .send()
        };
        assert_eq!(
            put(project(1, "publish"), None).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        // The same revision again is no change and is not recorded.
        assert_eq!(
            put(project(1, "publish"), None).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        let mut second = project(2, "build_only");
        second["publication"]["secrets"]["PUBLISH_KEY"]["revision"] = json!(4);
        assert_eq!(
            put(second, Some("operator@host")).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        // A refused write is not a change.
        assert_eq!(
            put(project(1, "deploy"), None).await.unwrap().status(),
            StatusCode::CONFLICT
        );
        let events: serde_json::Value = client
            .get(format!("{path}/events"))
            .header("authorization", &auth)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let events = events["events"].as_array().unwrap();
        assert_eq!(events.len(), 2, "{events:?}");
        let (newest, first) = (&events[0], &events[1]);
        let token = releases::managed::Actor::api_token(&api.token, None);
        let releases::managed::Actor::ApiToken { token, .. } = token else {
            unreachable!()
        };
        assert_eq!(
            newest["actor"],
            json!({"kind":"api_token","token":token,"name":"operator@host"})
        );
        assert_eq!(newest["old_revision"], 1);
        assert_eq!(newest["new_revision"], 2);
        assert_eq!(newest["old_mode"], "publish");
        assert_eq!(newest["configuration"]["mode"], "build_only");
        assert_eq!(
            newest["configuration"]["publication"]["secrets"]["PUBLISH_KEY"],
            json!({"id":"7f0c3a52-5d1e-4c1b-9a43-2f1b8e0d6a10","revision":4})
        );
        assert_eq!(
            newest["changes"],
            json!([
                {"path":"/mode","before":"publish","after":"build_only"},
                {"path":"/publication/secrets/PUBLISH_KEY/revision","before":3,"after":4},
                {"path":"/revision","before":1,"after":2},
            ])
        );
        assert!(
            chrono::DateTime::parse_from_rfc3339(newest["recorded_at"].as_str().unwrap()).is_ok()
        );
        assert_eq!(first["old_revision"], serde_json::Value::Null);
        assert_eq!(first["new_revision"], 1);
        assert_eq!(first["actor"]["name"], serde_json::Value::Null);
        assert!(
            !serde_json::to_string(&events)
                .unwrap()
                .contains(api.token.as_str())
        );
        // Another project's changes are not listed, and the list needs the token.
        let other = client
            .get(format!("{path}/events").replace("/project/", "/other/"))
            .header("authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(other.status(), StatusCode::FORBIDDEN);
        let anonymous = client.get(format!("{path}/events")).send().await.unwrap();
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_busy_database_is_503_with_its_reason_and_a_stale_revision_stays_409() {
        let root = tempfile::tempdir().unwrap();
        let api = Api {
            publication_scopes: Arc::default(),
            database: root.path().join("releases.db"),
            artifact_spool: Some(root.path().join("artifacts")),
            scopes: Arc::new(BTreeSet::from([Scope {
                tenant_id: "tenant".into(),
                project_id: "project".into(),
            }])),
            enrollment_tenants: Arc::default(),
            token: Arc::new("t".repeat(40)),
            preparation_token: None,
        };
        Store::open(&api.database).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let path = format!(
            "http://{}/v1/managed/tenant/project/configuration",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(axum::serve(listener, router(api.clone())).into_future());
        let client = reqwest::Client::new();
        let auth = format!("Bearer {}", api.token);
        let project = |revision: u64| {
            json!({"source":{
                "provider":"our_git","tenant_id":"tenant","project_id":"project","repository_id":"repo",
                "remote":"/not-read-by-settings","branch":"main","credential_env":null
            },"mode":"disabled","revision":revision,"recipe":"release.json","platform":"linux/amd64","required_checks":["test"]})
        };
        let put = |revision: u64| {
            client
                .put(&path)
                .header("authorization", &auth)
                .json(&project(revision))
                .send()
        };
        assert_eq!(put(1).await.unwrap().status(), StatusCode::NO_CONTENT);
        // Another writer holds the database past the store's busy timeout.
        let holder = rusqlite::Connection::open(&api.database).unwrap();
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        let busy = put(2).await.unwrap();
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        let reason = busy.text().await.unwrap();
        assert!(
            reason.starts_with("the Releases database is busy"),
            "{reason}"
        );
        assert!(reason.contains("database is locked"), "{reason}");
        holder.execute_batch("ROLLBACK").unwrap();
        // Once it is free the same write is stored, and an older revision is still a conflict.
        assert_eq!(put(2).await.unwrap().status(), StatusCode::NO_CONTENT);
        let stale = put(1).await.unwrap();
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        assert!(stale.text().await.unwrap().contains("use a newer revision"));
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unreadable_project_record_fails_only_that_project() {
        let root = tempfile::tempdir().unwrap();
        let scope = |project: &str| Scope {
            tenant_id: "tenant".into(),
            project_id: project.into(),
        };
        let api = Api {
            publication_scopes: Arc::default(),
            database: root.path().join("releases.db"),
            artifact_spool: Some(root.path().join("artifacts")),
            scopes: Arc::new(BTreeSet::from([scope("good"), scope("bad")])),
            enrollment_tenants: Arc::default(),
            token: Arc::new("t".repeat(40)),
            preparation_token: None,
        };
        Store::open(&api.database).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(axum::serve(listener, router(api.clone())).into_future());
        let client = reqwest::Client::new();
        let auth = format!("Bearer {}", api.token);
        let configuration =
            |project: &str| format!("{url}/v1/managed/tenant/{project}/configuration");
        let project = |id: &str, revision: u64| {
            json!({"source":{
                "provider":"our_git","tenant_id":"tenant","project_id":id,"repository_id":"repo",
                "remote":"/not-read-by-settings","branch":"main","credential_env":null
            },"mode":"disabled","revision":revision,"recipe":"release.json","platform":"linux/amd64","required_checks":["test"]})
        };
        for id in ["good", "bad"] {
            let saved = client
                .put(configuration(id))
                .header("authorization", &auth)
                .json(&project(id, 1))
                .send()
                .await
                .unwrap();
            assert_eq!(saved.status(), StatusCode::NO_CONTENT);
        }
        // What the 1 December incident stored: the record as a BLOB.
        rusqlite::Connection::open(&api.database)
            .unwrap()
            .execute_batch(
                "PRAGMA ignore_check_constraints=ON;
                 UPDATE managed_projects SET record_json=CAST(record_json AS BLOB) WHERE project_id='bad';",
            )
            .unwrap();
        let get = |path: String| client.get(path).header("authorization", &auth).send();
        let bad = get(configuration("bad")).await.unwrap();
        assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: serde_json::Value = bad.json().await.unwrap();
        assert_eq!(body["error"], "invalid_configuration");
        assert_eq!(body["revision"], 1);
        assert_eq!(
            get(configuration("good")).await.unwrap().status(),
            StatusCode::OK
        );
        let listed = get(format!("{url}/v1/managed/projects")).await.unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        let reconciled = client
            .post(format!("{url}/v1/managed/tenant/good/reconcile"))
            .header("authorization", &auth)
            .send()
            .await
            .unwrap();
        assert_eq!(reconciled.status(), StatusCode::OK);

        // The supported path changes a mode and refuses an unreadable record.
        let (api_url, token) = (url.clone(), api.token.to_string());
        let changed = tokio::task::spawn_blocking(move || {
            let changed = crate::managed_project::set_mode(
                &api_url,
                &token,
                "tenant",
                "good",
                crate::managed_project::Mode::BuildOnly,
            )
            .unwrap();
            let refused = crate::managed_project::set_mode(
                &api_url,
                &token,
                "tenant",
                "bad",
                crate::managed_project::Mode::BuildOnly,
            )
            .unwrap_err();
            (changed, refused.to_string())
        })
        .await
        .unwrap();
        assert_eq!(changed.0["from_mode"], "disabled");
        assert_eq!(changed.0["revision"], 2);
        assert!(changed.1.contains("422"), "{}", changed.1);
        let stored: serde_json::Value = get(configuration("good"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(stored["mode"], "build_only");
        assert_eq!(stored["revision"], 2);

        // A complete configuration at a higher revision replaces the unreadable one.
        let replaced = client
            .put(configuration("bad"))
            .header("authorization", &auth)
            .json(&project("bad", 2))
            .send()
            .await
            .unwrap();
        assert_eq!(replaced.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            get(configuration("bad")).await.unwrap().status(),
            StatusCode::OK
        );
        server.abort();
    }

    #[tokio::test]
    async fn only_the_operator_abandons_a_build_and_repeating_it_is_harmless() {
        let root = tempfile::tempdir().unwrap();
        let api = Api {
            publication_scopes: Arc::default(),
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::new(BTreeSet::from([Scope {
                tenant_id: "tenant".into(),
                project_id: "project".into(),
            }])),
            enrollment_tenants: Arc::default(),
            token: Arc::new("t".repeat(40)),
            preparation_token: Some(Arc::new("p".repeat(40))),
        };
        let store = Store::open(&api.database).unwrap();
        let source_id = store
            .record_source(&releases::source::MergedRevision {
                schema_version: 1,
                tenant_id: "tenant".into(),
                project_id: "project".into(),
                repository_id: "repo".into(),
                branch_ref: "refs/heads/main".into(),
                commit_sha: "a".repeat(40),
                tree_sha: "b".repeat(40),
            })
            .unwrap();
        let build = store
            .enqueue_build(
                "tenant",
                "project",
                &source_id,
                releases::managed::Configuration {
                    preparation: None,
                    mode: releases::managed::Mode::BuildOnly,
                    revision: 1,
                    repository_id: "repo".into(),
                    branch: "main".into(),
                    recipe: "release.json".into(),
                    recipe_sha256: "c".repeat(64),
                    platform: "linux/amd64".into(),
                    required_checks: vec![],
                    environment: String::new(),
                    variables: Default::default(),
                    source_inputs: Default::default(),
                    declared_source_inputs: Default::default(),
                    artifact_inputs: Default::default(),
                    secrets: Default::default(),
                    publication: None,
                    deployment: None,
                },
            )
            .unwrap();
        store
            .claim_build("tenant", "project", &build.id, "worker", 1, 60)
            .unwrap()
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router(api)).await.unwrap() });
        let client = reqwest::Client::new();
        let abandon = |scope: &str, id: &str, token: Option<&str>| {
            let request = client.post(format!("{url}/v1/managed/{scope}/builds/{id}/abandon"));
            match token {
                Some(token) => request.header("authorization", format!("Bearer {token}")),
                None => request,
            }
            .send()
        };
        let operator = "t".repeat(40);
        assert_eq!(
            abandon("tenant/project", &build.id, None)
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let preparation = "p".repeat(40);
        assert_eq!(
            abandon("tenant/project", &build.id, Some(&preparation))
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            abandon("tenant/other", &build.id, Some(&operator))
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        let first = abandon("tenant/project", &build.id, Some(&operator))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first: serde_json::Value = first.json().await.unwrap();
        assert_eq!(
            first["outcome"],
            json!({"status": "failed", "code": releases::managed::ABANDONED})
        );
        let again: serde_json::Value = abandon("tenant/project", &build.id, Some(&operator))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(again, first);
        assert_eq!(
            abandon("tenant/project", &"0".repeat(64), Some(&operator))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        let detail: serde_json::Value = client
            .get(format!(
                "{url}/v1/managed/tenant/project/builds/{}",
                build.id
            ))
            .header("authorization", format!("Bearer {operator}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["build"]["state"], "failed");
        server.abort();
    }
}
