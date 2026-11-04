//! Private settings boundary for independently managed release projects.
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use clap::Args;
use releases::{managed::Project, store::Store};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, error::Error, net::SocketAddr, path::PathBuf, sync::Arc};

#[derive(Args)]
pub struct Serve {
    #[arg(long)]
    database: PathBuf,
    #[arg(long)]
    scopes: PathBuf,
    #[arg(long, default_value = "127.0.0.1:8083")]
    bind: SocketAddr,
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
    scopes: Arc<BTreeSet<Scope>>,
    token: Arc<String>,
}

impl Api {
    fn authorize(&self, headers: &HeaderMap, scope: &(String, String)) -> Result<(), StatusCode> {
        if !crate::authorized(headers, &self.token) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        if !self.scopes.contains(&Scope {
            tenant_id: scope.0.clone(),
            project_id: scope.1.clone(),
        }) {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(())
    }
}

fn router(api: Api) -> Router {
    Router::new()
        .route(
            "/v1/managed/{tenant}/{project}/configuration",
            get(configuration).put(configure),
        )
        .layer(DefaultBodyLimit::max(65_536))
        .with_state(api)
}

async fn configuration(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
) -> Result<Json<Option<Project>>, StatusCode> {
    api.authorize(&headers, &scope)?;
    let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(
        store
            .managed_project(&scope.0, &scope.1)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    ))
}

async fn configure(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(scope): Path<(String, String)>,
    Json(project): Json<Project>,
) -> Result<StatusCode, StatusCode> {
    api.authorize(&headers, &scope)?;
    if project.source.tenant_id != scope.0 || project.source.project_id != scope.1 {
        return Err(StatusCode::FORBIDDEN);
    }
    let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    store
        .configure_project(&project)
        .map_err(|_| StatusCode::CONFLICT)?;
    Ok(StatusCode::NO_CONTENT)
}

impl Serve {
    pub async fn run(&self) -> Result<(), Box<dyn Error>> {
        let scopes: BTreeSet<Scope> = crate::managed_worker::read_json(&self.scopes)?;
        if scopes.is_empty()
            || scopes.len() > 1024
            || scopes.iter().any(|s| {
                [&s.tenant_id, &s.project_id]
                    .iter()
                    .any(|v| v.is_empty() || v.len() > 256 || v.chars().any(char::is_control))
            })
        {
            return Err("provide explicit valid tenant/project scopes for the managed API".into());
        }
        let token = std::env::var("RELEASES_API_TOKEN")?;
        if token.len() < 32 {
            return Err("RELEASES_API_TOKEN must contain at least 32 bytes".into());
        }
        Store::open(&self.database)?;
        let listener = tokio::net::TcpListener::bind(self.bind).await?;
        axum::serve(
            listener,
            router(Api {
                database: self.database.clone(),
                scopes: Arc::new(scopes),
                token: Arc::new(token),
            }),
        )
        .await?;
        Ok(())
    }
}
