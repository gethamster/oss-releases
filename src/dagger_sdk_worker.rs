//! One bounded Rust SDK session inside the already isolated release worker.
use dagger_sdk::{
    Config, Query, Selection,
    core::{cli_session::CliSession, graphql_client::DefaultGraphQLClient},
    logging::StdLogger,
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    error::Error,
    fmt,
    io::Read,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);
const HEALTH_INTERVAL: Duration = Duration::from_secs(15);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub struct SessionUnavailable;

impl fmt::Display for SessionUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Dagger session unavailable; retry the same managed operation")
    }
}

impl Error for SessionUnavailable {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    cli: PathBuf,
    module: PathBuf,
    function: String,
    arguments: BTreeMap<String, String>,
    directories: BTreeMap<String, PathBuf>,
    #[serde(default)]
    files: BTreeMap<String, PathBuf>,
    secrets: BTreeMap<String, String>,
    output: Option<PathBuf>,
    timeout_ms: u64,
}

fn camel(name: &str) -> String {
    let mut uppercase = false;
    name.chars()
        .filter_map(|c| {
            if c == '-' || c == '_' {
                uppercase = true;
                None
            } else {
                let result = if uppercase { c.to_ascii_uppercase() } else { c };
                uppercase = false;
                Some(result)
            }
        })
        .collect()
}

pub async fn run() -> Result<(), Box<dyn Error>> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 {
        return Err("SDK request exceeds its allowance".into());
    }
    let request: Request = serde_json::from_slice(&bytes)?;
    let config = Config::builder()
        .workdir_path(std::env::current_dir()?)
        .execute_timeout_ms(request.timeout_ms)
        .logger(Arc::new(StdLogger::default()))
        .build();
    let (connection, process) = tokio::time::timeout(
        CONNECT_TIMEOUT,
        CliSession::new().connect(&config, &request.cli),
    )
    .await
    .map_err(|_| SessionUnavailable)?
    .map_err(|_| SessionUnavailable)?;
    let process = Arc::new(process);
    let client = Query {
        proc: Some(process.clone()),
        selection: Selection::default(),
        graphql_client: Arc::new(DefaultGraphQLClient::new(&connection, &config)),
    };
    let started = Instant::now();
    let function = request.function.clone();
    // The CLI can keep its local HTTP request open after losing its engine.
    // A separate bounded query detects that loss while an invocation is waiting.
    let health_config = Config::builder()
        .execute_timeout_ms(HEALTH_TIMEOUT.as_millis() as u64)
        .build();
    let health = Query {
        proc: Some(process.clone()),
        selection: Selection::default(),
        graphql_client: Arc::new(DefaultGraphQLClient::new(&connection, &health_config)),
    };
    let result = tokio::select! {
        biased;
        result = invoke(&client, request) => result,
        result = watch_session(&health, HEALTH_INTERVAL, HEALTH_TIMEOUT) => result,
    };
    eprintln!(
        "{}",
        serde_json::json!({"phase":"dagger", "function":function, "elapsed_ms":started.elapsed().as_millis(), "succeeded":result.is_ok()})
    );
    let closed = tokio::time::timeout(Duration::from_secs(10), process.shutdown()).await;
    result?;
    if let Ok(closed) = closed {
        closed?;
    }
    Ok(())
}

async fn watch_session(
    client: &Query,
    interval: Duration,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    loop {
        tokio::time::sleep(interval).await;
        tokio::time::timeout(timeout, client.version())
            .await
            .map_err(|_| SessionUnavailable)?
            .map_err(|_| SessionUnavailable)?;
    }
}

async fn invoke(client: &Query, request: Request) -> Result<(), Box<dyn Error>> {
    let selection = tokio::time::timeout(TRANSFER_TIMEOUT, prepare(client, &request))
        .await
        .map_err(|_| SessionUnavailable)??;
    if let Some(path) = request.output {
        let _: String = selection
            .select("export")
            .arg("path", path.to_string_lossy())
            .execute(client.graphql_client.clone())
            .await?;
    } else {
        let value: serde_json::Value = selection.execute(client.graphql_client.clone()).await?;
        println!("{value}");
    }
    Ok(())
}

async fn prepare(client: &Query, request: &Request) -> Result<Selection, Box<dyn Error>> {
    let module = client
        .module_source(request.module.to_string_lossy())
        .as_module();
    let name = module.name().await?;
    // The pinned SDK models Void as String, but the engine correctly returns
    // null for this side effect. Keep the SDK query and accept its JSON result.
    let _: serde_json::Value = module
        .selection
        .select("serve")
        .execute(client.graphql_client.clone())
        .await?;
    let mut selection = client
        .selection
        .select(&camel(&name))
        .select(&camel(&request.function));
    for (name, value) in &request.arguments {
        selection = selection.arg(&camel(name), value);
    }
    for (name, path) in &request.directories {
        let directory = client.host().directory(path.to_string_lossy()).id().await?;
        selection = selection.arg(&camel(name), directory);
    }
    for (name, path) in &request.files {
        let file = client.host().file(path.to_string_lossy()).id().await?;
        selection = selection.arg(&camel(name), file);
    }
    for (name, value) in &request.secrets {
        let secret = client
            .set_secret(format!("release-{name}"), value)
            .id()
            .await?;
        selection = selection.arg(&camel(name), secret);
    }
    Ok(selection)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dagger_sdk::core::connect_params::ConnectParams;

    async fn client(router: axum::Router) -> (Query, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let connection = ConnectParams {
            port: u64::from(listener.local_addr().unwrap().port()),
            session_token: "test".into(),
        };
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let client = Query {
            proc: None,
            selection: Selection::default(),
            graphql_client: Arc::new(DefaultGraphQLClient::new(
                &connection,
                &Config::builder().build(),
            )),
        };
        (client, server)
    }

    #[tokio::test]
    async fn unresponsive_session_releases_waiting_invocation() {
        let router = axum::Router::new().route(
            "/query",
            axum::routing::post(|| async {
                std::future::pending::<axum::Json<serde_json::Value>>().await
            }),
        );
        let (client, server) = client(router).await;
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            watch_session(&client, Duration::from_millis(5), Duration::from_millis(20)),
        )
        .await
        .unwrap();
        assert!(result.unwrap_err().is::<SessionUnavailable>());
        server.abort();
    }

    #[tokio::test]
    async fn responsive_session_keeps_long_build_running() {
        let router = axum::Router::new().route(
            "/query",
            axum::routing::post(|| async {
                axum::Json(serde_json::json!({"data": {"version": "v0.21.10"}}))
            }),
        );
        let (client, server) = client(router).await;
        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                watch_session(&client, Duration::from_millis(5), Duration::from_millis(50)),
            )
            .await
            .is_err()
        );
        server.abort();
    }
}
