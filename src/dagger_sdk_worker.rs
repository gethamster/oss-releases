//! One bounded Rust SDK session inside the already isolated release worker.
use dagger_sdk::{
    Config, Directory, GitRefTreeOpts, Query, QueryGitOpts, Selection,
    core::{cli_session::CliSession, graphql_client::DefaultGraphQLClient},
    logging::StdLogger,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    collections::BTreeMap,
    error::Error,
    fmt, fs,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
const HEALTH_INTERVAL: Duration = Duration::from_secs(15);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(10);
const GIT_IMAGE: &str =
    "alpine/git@sha256:062a01ad7a0eb17cff382bc5e26086b4d710e56dfdfdf001109a49b6d9bd378c";

/// How a session ended without a result of the build. The build's log is dropped when the
/// operation runs again, so this is all that stays of it. The words are fixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionUnavailable {
    NotConnected,
    /// The engine did not answer for this long.
    Silent(Duration),
    /// The connection broke this long after the engine last answered.
    Broken(Duration),
    /// Releases did not take the finished artifacts.
    TransferUnavailable,
}

impl fmt::Display for SessionUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Dagger session unavailable (")?;
        match self {
            Self::NotConnected => formatter.write_str("it did not connect")?,
            Self::Silent(time) => write!(formatter, "no answer for {} s", time.as_secs())?,
            Self::Broken(time) => write!(
                formatter,
                "connection broke {} s after the last answer",
                time.as_secs()
            )?,
            Self::TransferUnavailable => formatter.write_str("artifact transfer unavailable")?,
        }
        formatter.write_str("); retry the same managed operation")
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
    #[serde(default)]
    transfer: Option<releases::managed::BuildTransfer>,
    #[serde(default)]
    source_inputs_argument: Option<String>,
    cache_scope: crate::recipe_context::CacheScope,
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
    .map_err(|_| SessionUnavailable::NotConnected)?
    .map_err(|_| SessionUnavailable::NotConnected)?;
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
    let health_config = health_config(HEALTH_TIMEOUT);
    let health = Query {
        proc: Some(process.clone()),
        selection: Selection::default(),
        graphql_client: Arc::new(DefaultGraphQLClient::new(&connection, &health_config)),
    };
    let answered = Cell::new(Instant::now());
    let result = tokio::select! {
        biased;
        result = invoke(&client, request) => result,
        result = watch_session(&health, HEALTH_INTERVAL, HEALTH_TIMEOUT, &answered) => result,
    };
    let result = result.map_err(|error| {
        if transport_error(error.as_ref()) {
            Box::new(SessionUnavailable::Broken(answered.get().elapsed())) as Box<dyn Error>
        } else {
            error
        }
    });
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

fn transport_error(error: &(dyn Error + 'static)) -> bool {
    use dagger_sdk::{core::graphql_client::GraphQLError, errors::DaggerError};
    let query = error.downcast_ref::<GraphQLError>().or_else(|| {
        match error.downcast_ref::<DaggerError>() {
            Some(DaggerError::Query(query)) => Some(query),
            _ => None,
        }
    });
    matches!(query, Some(GraphQLError::HttpError(message))
        // The SDK also calls an undecodable GraphQL response an HTTP error.
        // Retrying it as a lost connection can repeat a failed function forever.
        if !message.starts_with("Failed to parse response:"))
}

/// The query's own limit is longer than the TIMEOUT of the watch: otherwise it ends first, and
/// a silent engine looks like a broken connection.
fn health_config(timeout: Duration) -> Config {
    Config::builder()
        .execute_timeout_ms(timeout.as_millis() as u64 * 2)
        .build()
}

async fn watch_session(
    client: &Query,
    interval: Duration,
    timeout: Duration,
    answered: &Cell<Instant>,
) -> Result<(), Box<dyn Error>> {
    // A saturated transfer can delay one health request. Confirm the failure
    // before cancelling an invocation that is still making progress.
    let mut failed = false;
    loop {
        tokio::time::sleep(interval).await;
        let answer = tokio::time::timeout(timeout, client.version()).await;
        let since = answered.get().elapsed();
        if matches!(answer, Ok(Ok(_))) {
            if failed {
                // Kept in the build's log: how long an engine can be silent and still go on.
                eprintln!(
                    "Dagger session answered again after {} s without an answer",
                    since.as_secs()
                );
            }
            failed = false;
            answered.set(Instant::now());
        } else if failed {
            eprintln!("Dagger health query failed again; retrying the managed operation");
            return Err(match answer {
                Err(_) => SessionUnavailable::Silent(since),
                Ok(_) => SessionUnavailable::Broken(since),
            }
            .into());
        } else {
            eprintln!("Dagger health query failed; checking the session again");
            failed = true;
        }
    }
}

async fn invoke(client: &Query, request: Request) -> Result<(), Box<dyn Error>> {
    let selection = prepare(client, &request).await?;
    if let Some(path) = request.output {
        if let Some(transfer) = &request.transfer {
            let directory = Directory {
                proc: client.proc.clone(),
                selection,
                graphql_client: client.graphql_client.clone(),
            };
            let artifacts = upload_artifacts(client, directory, transfer).await?;
            fs::write(path, serde_json::to_vec(&artifacts)?)?;
            return Ok(());
        }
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
    let workdir = std::env::current_dir()?;
    let module_path = request.module.canonicalize()?;
    // A module in the build's source is loaded from its recipe files, so its cache
    // volumes persist across commits within the build's cache scope.
    let recipe = match (module_path.strip_prefix(&workdir), &request.transfer) {
        (Ok(relative), transfer) => {
            let relative = relative.to_str().ok_or("module path is not UTF-8")?;
            let source = match transfer {
                Some(transfer) => git_directory(
                    client,
                    transfer
                        .sources
                        .get("source")
                        .ok_or("build source is missing")?,
                )
                .await?
                .without_directory(".git"),
                None => import_directory(client, &workdir).await?,
            };
            Some(crate::recipe_context::load(
                client,
                source,
                &workdir,
                &module_path,
                relative,
                &request.cache_scope,
            )?)
        }
        (Err(error), Some(_)) => return Err(error.into()),
        (Err(_), None) => None,
    };
    let module = match &recipe {
        Some(recipe) => recipe.module.clone(),
        None => import_directory(client, &module_path).await?.as_module(),
    };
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
        let directory = import_directory(client, path).await?.id().await?;
        selection = selection.arg(&camel(name), directory);
    }
    if let Some(transfer) = &request.transfer
        && let Some(name) = &request.source_inputs_argument
    {
        let inputs = git_inputs(client, transfer).await?.id().await?;
        selection = selection.arg(&camel(name), inputs);
    }
    if let Some(transfer) = &request.transfer
        && !transfer.artifacts.is_empty()
    {
        let verified = client
            .container()
            .from("docker.io/library/python:3.12-alpine@sha256:5789aa194f757888f41fa3d48e14b6feaa1b57c0af0b56fcb1372d6474d3bff0")
            // Secret plaintext does not invalidate Dagger exec caches. Bind the
            // download result to its public contents, independently of signed URLs.
            .with_env_variable("ARTIFACT_INPUTS_ID", artifact_inputs_identity(&transfer.artifacts)?)
            .with_secret_variable("ARTIFACT_INPUTS", client.set_secret("artifact-inputs", serde_json::to_string(&transfer.artifacts)?))
            .with_exec(vec!["python3", "-c", r#"import hashlib,json,pathlib
import os,urllib.request,shutil
for entry in json.loads(os.environ['ARTIFACT_INPUTS']).values():
 artifact=entry['artifact']
 path=pathlib.Path('/artifacts')/artifact['name']
 path.parent.mkdir(parents=True,exist_ok=True)
 with urllib.request.urlopen(entry['url'],timeout=300) as response, path.open('wb') as target: shutil.copyfileobj(response,target)
 if path.stat().st_size != artifact['size']: raise ValueError('artifact size differs')
 algorithm, = {'sha256', 'sha384'}.intersection(artifact)
 with path.open('rb') as stream: digest=hashlib.file_digest(stream,algorithm).hexdigest()
 if digest != artifact[algorithm]: raise ValueError('artifact digest differs')
"#])
            .directory("/artifacts");
        selection = selection.arg("artifacts", verified.id().await?);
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
    if let Some(recipe) = &recipe {
        let given = crate::recipe_context::given_names(
            request
                .arguments
                .keys()
                .chain(request.directories.keys())
                .chain(request.files.keys())
                .chain(request.secrets.keys())
                .chain(request.source_inputs_argument.iter())
                .chain(std::iter::once(&"artifacts".to_owned())),
        );
        for (name, id) in recipe
            .default_arguments(client, &request.function, &given)
            .await?
        {
            selection = selection.arg(&camel(&name), id);
        }
    }
    Ok(selection)
}

fn artifact_inputs_identity(
    artifacts: &BTreeMap<String, releases::managed::RemoteArtifact>,
) -> Result<String, serde_json::Error> {
    let mut inputs: Vec<_> = artifacts
        .values()
        .map(|entry| {
            (
                &entry.artifact.name,
                entry.artifact.digest.hex(),
                entry.artifact.size,
            )
        })
        .collect();
    inputs.sort_unstable();
    serde_json::to_vec(&inputs).map(|bytes| hex::encode(Sha256::digest(bytes)))
}

async fn git_directory(
    client: &Query,
    source: &releases::managed::GitSource,
) -> Result<Directory, Box<dyn Error>> {
    let token = match &source.token {
        Some(token) => Some(
            client
                .set_secret(
                    format!("git-{}", source.revision.repository_id),
                    format!("Bearer {token}"),
                )
                .id()
                .await?,
        ),
        None => None,
    };
    let reference = client
        .git_opts(
            &source.remote,
            QueryGitOpts {
                http_auth_header: token,
                http_auth_token: None,
                http_auth_username: None,
                experimental_service_host: None,
                keep_git_dir: Some(true),
                ssh_auth_socket: None,
                ssh_known_hosts: None,
            },
        )
        .commit(&source.revision.commit_sha);
    let tree = reference.tree_opts(GitRefTreeOpts {
        depth: Some(0),
        discard_git_dir: Some(false),
        include_tags: None,
    });
    let checked = client.container().from(GIT_IMAGE).with_directory("/source", tree).with_workdir("/source")
        .with_exec(vec!["sh", "-ec", "test \"$(git rev-parse HEAD)\" = \"$1\" && test \"$(git rev-parse HEAD^{tree})\" = \"$2\"", "verify", &source.revision.commit_sha, &source.revision.tree_sha]);
    let id = checked.directory("/source").id().await?;
    Ok(client.load_directory_from_id(id))
}

async fn git_inputs(
    client: &Query,
    transfer: &releases::managed::BuildTransfer,
) -> Result<Directory, Box<dyn Error>> {
    let mut inputs = client.directory();
    for (name, source) in &transfer.sources {
        let tree = git_directory(client, source).await?;
        let bundle = client
            .container()
            .from(GIT_IMAGE)
            .with_directory("/source", tree)
            .with_workdir("/source")
            .with_exec(vec!["git", "bundle", "create", "/source.bundle", "HEAD"])
            .file("/source.bundle");
        inputs = inputs
            .with_file(format!("{name}.bundle"), bundle)
            .with_new_file(
                format!("{name}.json"),
                serde_json::to_string(&source.revision)?,
            );
    }
    Ok(inputs)
}

async fn upload_artifacts(
    client: &Query,
    directory: Directory,
    transfer: &releases::managed::BuildTransfer,
) -> Result<Vec<releases::managed::Artifact>, Box<dyn Error>> {
    const SCRIPT: &str = r#"import hashlib,json,os,pathlib,time,urllib.error,urllib.request
root=pathlib.Path('/output')
artifacts=[]
for path in sorted(root.rglob('*')):
 if path.is_symlink() or not (path.is_file() or path.is_dir()): raise ValueError('invalid artifact type')
 if not path.is_file(): continue
 with path.open('rb') as stream: digest=hashlib.file_digest(stream,'sha256').hexdigest()
 artifacts.append({'name':str(path.relative_to(root)),'sha256':digest,'size':path.stat().st_size})
if len(artifacts)>1024 or sum(a['size'] for a in artifacts)>2147483648: raise ValueError('artifact limit exceeded')
base=os.environ['TRANSFER_ENDPOINT']
headers={'Authorization':'Bearer '+os.environ['TRANSFER_TOKEN'],'Content-Type':'application/json','User-Agent':'Releases/1'}
def request_json(path, artifact):
 request=urllib.request.Request(base+path,data=json.dumps(artifact).encode(),headers=headers,method='POST')
 with urllib.request.urlopen(request,timeout=300) as response:
  body=response.read()
  return json.loads(body) if body else None
def retry(operation):
 for attempt in range(3):
  try:
   return operation()
  except (OSError, urllib.error.URLError) as error:
   if isinstance(error,urllib.error.HTTPError) and error.code < 500 and error.code not in (401,408,409,429): raise
   if attempt == 2: raise RuntimeError('remote artifact transfer unavailable') from None
   time.sleep(2 ** attempt)
def put(artifact, url):
 with (root/artifact['name']).open('rb') as stream:
  request=urllib.request.Request(url,data=stream,headers={'Content-Length':str(artifact['size']),'User-Agent':'Releases/1'},method='PUT')
  with urllib.request.urlopen(request,timeout=300) as response: response.read()
for artifact in artifacts:
 upload=retry(lambda: request_json('/upload',artifact))
 retry(lambda: put(artifact,upload['url']))
 retry(lambda: request_json('/retain',artifact))
print(json.dumps(artifacts))
"#;
    let value = client.container().from("docker.io/library/python:3.12-alpine@sha256:5789aa194f757888f41fa3d48e14b6feaa1b57c0af0b56fcb1372d6474d3bff0")
        .with_directory("/output", directory)
        .with_env_variable("TRANSFER_ENDPOINT", &transfer.endpoint)
        .with_secret_variable("TRANSFER_TOKEN", client.set_secret("build-transfer", &transfer.token))
        .with_exec(vec!["python3", "-c", SCRIPT]).stdout().await
        .map_err(|error| -> Box<dyn Error> {
            if transfer_unavailable(&error) {
                Box::new(SessionUnavailable::TransferUnavailable)
            } else {
                Box::new(error)
            }
        })?;
    Ok(serde_json::from_str(&value)?)
}

/// True when the upload script gave up on Releases' transfer endpoint. The
/// engine reports the script's stderr only in the exec error's extensions; the
/// error's message is just "exit code: 1".
fn transfer_unavailable(error: &dagger_sdk::errors::DaggerError) -> bool {
    use dagger_sdk::{
        core::{gql_client::GraphQlExtension, graphql_client::GraphQLError},
        errors::DaggerError,
    };
    const MARKER: &str = "RuntimeError: remote artifact transfer unavailable";
    let DaggerError::Query(GraphQLError::DomainError { fields, .. }) = error else {
        return false;
    };
    fields.iter().any(|field| {
        matches!(&field.extensions,
            Some(GraphQlExtension::ExecError { stderr, .. }) if stderr.contains(MARKER))
    })
}

async fn import_directory(client: &Query, path: &Path) -> Result<Directory, Box<dyn Error>> {
    // Dagger's multi-file diffcopy can deadlock across a high-latency connection
    // when its file request queue and HTTP/2 send window fill together. Send one
    // archive through the standard host API, then unpack it on the engine.
    let transfer = tempfile::tempdir()?;
    let file = fs::File::create(transfer.path().join("source.tar.gz"))?;
    let compressed = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
    let mut archive = tar::Builder::new(compressed);
    archive.follow_symlinks(false);
    archive.append_dir_all(".", path)?;
    archive.into_inner()?.finish()?;
    let archive = client
        .host()
        .directory(transfer.path().to_string_lossy())
        .file("source.tar.gz");
    let directory = client
        .container()
        .from("ubuntu@sha256:076e7bf82319619f28dd0aa9c02ab34b055ad37100395b4f49a2ffba04fb5e11")
        .with_file("/source.tar.gz", archive)
        .with_exec(vec![
            "sh",
            "-ec",
            "mkdir /source && tar -xzf /source.tar.gz -C /source",
        ])
        .directory("/source");
    let id = directory.id().await?;
    Ok(client.load_directory_from_id(id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dagger_sdk::core::connect_params::ConnectParams;

    fn artifact(
        name: &str,
        digest: &str,
        size: u64,
        url: &str,
    ) -> releases::managed::RemoteArtifact {
        releases::managed::RemoteArtifact {
            artifact: releases::managed::Artifact {
                name: name.into(),
                digest: releases::managed::ContentDigest::Sha256(digest.into()),
                size,
            },
            url: url.into(),
        }
    }

    #[test]
    fn artifact_download_cache_uses_contents_instead_of_transfer_credentials() {
        let first = BTreeMap::from([
            (
                "first".into(),
                artifact("agent.oci.tar", "aaa", 10, "https://storage/a?token=old"),
            ),
            (
                "second".into(),
                artifact("agent.tar.gz", "bbb", 20, "https://storage/b?token=old"),
            ),
        ]);
        let refreshed = BTreeMap::from([
            (
                "first".into(),
                artifact("agent.tar.gz", "bbb", 20, "https://storage/b?token=new"),
            ),
            (
                "second".into(),
                artifact("agent.oci.tar", "aaa", 10, "https://storage/a?token=new"),
            ),
        ]);
        assert_eq!(
            artifact_inputs_identity(&first).unwrap(),
            artifact_inputs_identity(&refreshed).unwrap()
        );
    }

    #[test]
    fn artifact_download_cache_changes_for_every_content_identity_field() {
        let original = BTreeMap::from([(
            "artifact".into(),
            artifact("agent.oci.tar", "aaa", 10, "url"),
        )]);
        let expected = artifact_inputs_identity(&original).unwrap();
        for changed in [
            artifact("studio.oci.tar", "aaa", 10, "url"),
            artifact("agent.oci.tar", "bbb", 10, "url"),
            artifact("agent.oci.tar", "aaa", 20, "url"),
        ] {
            assert_ne!(
                expected,
                artifact_inputs_identity(&BTreeMap::from([("artifact".into(), changed)])).unwrap()
            );
        }
    }

    #[test]
    fn artifact_transfer_outage_retries_the_managed_operation() {
        use dagger_sdk::{
            core::{
                gql_client::{GraphQLErrorMessage, GraphQlExtension},
                graphql_client::GraphQLError,
            },
            errors::DaggerError,
        };
        let exec_error = |stderr: &str| {
            DaggerError::Query(GraphQLError::DomainError {
                message: "exit code: 1".into(),
                fields: vec![GraphQLErrorMessage {
                    message: "exit code: 1".into(),
                    locations: None,
                    extensions: Some(GraphQlExtension::ExecError {
                        cmd: vec!["python3".into()],
                        exit_code: 1,
                        stderr: stderr.into(),
                        stdout: String::new(),
                    }),
                    path: None,
                }],
            })
        };
        // The engine's message omits stderr, as in the failed build on 2026-12-02.
        let outage = exec_error(
            "Traceback (most recent call last):\n  File \"<string>\", line 32, in <module>\n\
             RuntimeError: remote artifact transfer unavailable",
        );
        assert!(!outage.to_string().contains("transfer unavailable"));
        assert!(transfer_unavailable(&outage));
        assert!(!transfer_unavailable(&exec_error(
            "ValueError: artifact limit exceeded"
        )));
        assert!(!transfer_unavailable(&DaggerError::Query(
            GraphQLError::HttpError("remote artifact transfer unavailable".into())
        )));
    }

    #[test]
    fn transport_failures_retry_and_build_failures_remain_failed() {
        use dagger_sdk::{core::graphql_client::GraphQLError, errors::DaggerError};
        assert!(transport_error(&GraphQLError::HttpError(
            "connection closed".into()
        )));
        assert!(transport_error(&DaggerError::Query(
            GraphQLError::HttpError("connection closed".into())
        )));
        assert!(!transport_error(&GraphQLError::DomainError {
            message: "compile failed".into(),
            fields: vec![],
        }));
    }

    async fn client(router: axum::Router) -> (Query, tokio::task::JoinHandle<()>) {
        client_with(router, &Config::builder().build()).await
    }

    async fn client_with(
        router: axum::Router,
        config: &Config,
    ) -> (Query, tokio::task::JoinHandle<()>) {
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
            graphql_client: Arc::new(DefaultGraphQLClient::new(&connection, config)),
        };
        (client, server)
    }

    #[tokio::test]
    async fn undecodable_function_failure_is_not_a_lost_session() {
        let router = axum::Router::new().route(
            "/query",
            axum::routing::post(|| async {
                // A newer engine can return an execution extension the pinned
                // SDK cannot deserialize. Its response is still a function failure.
                axum::Json(serde_json::json!({"errors": [{
                    "message": "FunctionError: 'coroutine' object has no attribute 'strip'",
                    "extensions": {"_type": "EXEC_ERROR", "exitCode": 2}
                }]}))
            }),
        );
        let (client, server) = client(router).await;
        let error = client.version().await.unwrap_err();
        assert!(error.to_string().contains("Failed to parse response:"));
        assert!(!transport_error(&error));
        server.abort();
    }

    #[tokio::test]
    async fn unresponsive_session_releases_waiting_invocation() {
        let router = axum::Router::new().route(
            "/query",
            axum::routing::post(|| async {
                std::future::pending::<axum::Json<serde_json::Value>>().await
            }),
        );
        let silence = Duration::from_millis(100);
        let (client, server) = client_with(router, &health_config(silence)).await;
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            watch_session(
                &client,
                Duration::from_millis(5),
                silence,
                &Cell::new(Instant::now()),
            ),
        )
        .await
        .unwrap();
        let ended = *result
            .unwrap_err()
            .downcast::<SessionUnavailable>()
            .unwrap();
        assert!(matches!(ended, SessionUnavailable::Silent(time) if time >= silence * 2));
        server.abort();
    }

    #[tokio::test]
    async fn a_refused_health_query_is_a_broken_connection_and_not_a_silence() {
        let router = axum::Router::new().route(
            "/query",
            axum::routing::post(|| async { axum::http::StatusCode::SERVICE_UNAVAILABLE }),
        );
        let (client, server) = client(router).await;
        let answered = Cell::new(Instant::now());
        let ended = tokio::time::timeout(
            Duration::from_secs(5),
            watch_session(
                &client,
                Duration::from_millis(5),
                Duration::from_secs(2),
                &answered,
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(matches!(
            *ended.downcast::<SessionUnavailable>().unwrap(),
            SessionUnavailable::Broken(_)
        ));
        server.abort();
    }

    #[test]
    fn a_lost_session_says_how_it_ended() {
        for (ended, words) in [
            (SessionUnavailable::NotConnected, "it did not connect"),
            (
                SessionUnavailable::Silent(Duration::from_millis(50_900)),
                "no answer for 50 s",
            ),
            (
                SessionUnavailable::Broken(Duration::from_secs(4)),
                "connection broke 4 s after the last answer",
            ),
            (
                SessionUnavailable::TransferUnavailable,
                "artifact transfer unavailable",
            ),
        ] {
            assert_eq!(
                ended.to_string(),
                format!("Dagger session unavailable ({words}); retry the same managed operation")
            );
        }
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
                Duration::from_millis(250),
                watch_session(
                    &client,
                    Duration::from_millis(5),
                    Duration::from_secs(2),
                    &Cell::new(Instant::now()),
                ),
            )
            .await
            .is_err()
        );
        server.abort();
    }

    #[tokio::test]
    async fn one_failed_health_response_keeps_the_session_running() {
        use axum::response::IntoResponse;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let router = axum::Router::new().route(
            "/query",
            axum::routing::post(move || {
                let first = count.fetch_add(1, Ordering::SeqCst) == 0;
                async move {
                    if first {
                        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    axum::Json(serde_json::json!({"data": {"version": "v0.21.10"}})).into_response()
                }
            }),
        );
        let (client, server) = client(router).await;
        assert!(
            tokio::time::timeout(
                Duration::from_millis(250),
                watch_session(
                    &client,
                    Duration::from_millis(5),
                    Duration::from_secs(2),
                    &Cell::new(Instant::now()),
                ),
            )
            .await
            .is_err()
        );
        assert!(requests.load(Ordering::SeqCst) > 2);
        server.abort();
    }
}
