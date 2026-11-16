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
    io::Read,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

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
    let (connection, process) = CliSession::new().connect(&config, &request.cli).await?;
    let process = Arc::new(process);
    let client = Query {
        proc: Some(process.clone()),
        selection: Selection::default(),
        graphql_client: Arc::new(DefaultGraphQLClient::new(&connection, &config)),
    };
    let started = Instant::now();
    let function = request.function.clone();
    let result = invoke(&client, request).await;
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

async fn invoke(client: &Query, request: Request) -> Result<(), Box<dyn Error>> {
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
    for (name, value) in request.arguments {
        selection = selection.arg(&camel(&name), value);
    }
    for (name, path) in request.directories {
        let directory = client.host().directory(path.to_string_lossy()).id().await?;
        selection = selection.arg(&camel(&name), directory);
    }
    for (name, path) in request.files {
        let file = client.host().file(path.to_string_lossy()).id().await?;
        selection = selection.arg(&camel(&name), file);
    }
    for (name, value) in request.secrets {
        let secret = client
            .set_secret(format!("release-{name}"), value)
            .id()
            .await?;
        selection = selection.arg(&camel(&name), secret);
    }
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
