//! Authenticated loopback forwarder for `transport: "build_access"` (Hosted Dagger Builds).
use clap::Args;
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::{CertificateDer, ServerName, pem::PemObject};
use serde::Deserialize;
use std::{
    error::Error,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::TlsConnector;
use url::Url;

const POLL_INTERVAL: Duration = Duration::from_secs(2);

trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

#[derive(Args, Clone, Debug)]
pub struct ForwardArgs {
    /// Canonical HTTPS origin of the build-access gateway (or loopback HTTP for tests).
    #[arg(long)]
    pub url: String,
    /// Expected JWT audience bound into the tenant token.
    #[arg(long, default_value = "build-access")]
    pub audience: String,
    /// Path to the short-lived tenant JWT projected for build-access authentication.
    #[arg(long)]
    pub token_file: Option<PathBuf>,
    /// Requested build compute tier (standard, performance, or large).
    #[arg(long, default_value = "standard")]
    pub tier: String,
    /// Optional CA certificate PEM file verifying build-access TLS.
    #[arg(long)]
    pub ca_file: Option<PathBuf>,
    /// Maximum seconds to wait for a scaled-to-zero engine to warm up.
    #[arg(long, default_value_t = 150)]
    pub wake_timeout_seconds: u64,
}

#[derive(Debug, Clone)]
struct Endpoint {
    base_url: String,
    scheme: String,
    host: String,
    port: u16,
    audience: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionResponse {
    session_id: Option<String>,
    state: String,
    connect_token: Option<String>,
}

fn validate_endpoint(raw_url: &str, audience: &str) -> Result<Endpoint, Box<dyn Error>> {
    if audience.is_empty() || audience.len() > 128 || audience.chars().any(char::is_control) {
        return Err("invalid build-access audience".into());
    }
    let parsed = Url::parse(raw_url.trim())?;
    let allowed = parsed.scheme() == "https"
        || (parsed.scheme() == "http"
            && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")));
    let Some(host) = parsed.host_str() else {
        return Err("build-access url requires a host".into());
    };
    if !allowed
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !matches!(parsed.path(), "" | "/")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("build-access url must be a canonical HTTPS origin (or loopback HTTP)".into());
    }
    let port = parsed
        .port_or_known_default()
        .ok_or("build-access url missing port")?;
    Ok(Endpoint {
        base_url: raw_url.trim().trim_end_matches('/').to_owned(),
        scheme: parsed.scheme().to_owned(),
        host: host.to_owned(),
        port,
        audience: audience.to_owned(),
    })
}

fn read_token(path: &Path) -> Result<String, Box<dyn Error>> {
    let token = std::fs::read_to_string(path)?.trim().to_owned();
    if token.is_empty() || token.chars().any(char::is_control) {
        return Err("invalid build-access tenant token".into());
    }
    Ok(token)
}

fn build_http_client(ca_file: Option<&Path>) -> Result<reqwest::Client, Box<dyn Error>> {
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30));
    if let Some(ca_path) = ca_file {
        let pem = std::fs::read(ca_path)?;
        builder = builder.add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
    }
    Ok(builder.build()?)
}

#[allow(deprecated)]
fn build_tls_config(ca_file: Option<&Path>) -> Result<Arc<ClientConfig>, Box<dyn Error>> {
    let mut roots = RootCertStore::empty();
    if let Some(ca_path) = ca_file {
        for cert in CertificateDer::pem_file_iter(ca_path)? {
            roots.add(cert?)?;
        }
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    let cfg =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(Arc::new(cfg))
}

async fn ensure_session(
    http: &reqwest::Client,
    endpoint: &Endpoint,
    token: &str,
    tier: &str,
    wake_timeout: Duration,
) -> Result<(String, String), Box<dyn Error>> {
    let deadline = Instant::now() + wake_timeout;
    let mut session_id: Option<String> = None;

    loop {
        let resp = match &session_id {
            None => {
                http.post(format!("{}/v1/sessions", endpoint.base_url))
                    .bearer_auth(token)
                    .json(&serde_json::json!({
                        "audience": endpoint.audience,
                        "tier": tier,
                    }))
                    .send()
                    .await?
            }
            Some(id) => {
                http.get(format!("{}/v1/sessions/{id}", endpoint.base_url))
                    .bearer_auth(token)
                    .send()
                    .await?
            }
        };
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err("build-access refused tenant authentication".into());
        }
        if status == reqwest::StatusCode::PAYMENT_REQUIRED
            || status == reqwest::StatusCode::CONFLICT
        {
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("build-access billing admission refused: {text}").into());
        }
        if !status.is_success() {
            return Err(format!("build-access session request failed with HTTP {status}").into());
        }

        let body: SessionResponse = resp.json().await?;
        if let Some(id) = body.session_id {
            session_id = Some(id);
        }
        match body.state.as_str() {
            "ready" => {
                let id = session_id.ok_or("build-access ready response missing sessionId")?;
                let connect = body
                    .connect_token
                    .ok_or("build-access ready response missing connectToken")?;
                return Ok((id, connect));
            }
            "warming" | "sleeping" => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err("Hosted Dagger Builds engine did not become ready in time".into());
                }
                tokio::time::sleep(POLL_INTERVAL.min(remaining)).await;
            }
            other => {
                return Err(format!("unexpected build-access session state: {other}").into());
            }
        }
    }
}

async fn open_tunnel(
    endpoint: &Endpoint,
    tls_config: Option<Arc<ClientConfig>>,
    session_id: &str,
    connect_token: &str,
) -> Result<(Box<dyn AsyncStream>, Vec<u8>), Box<dyn Error + Send + Sync>> {
    let tcp = TcpStream::connect((endpoint.host.as_str(), endpoint.port)).await?;
    let _ = tcp.set_nodelay(true);
    let mut stream: Box<dyn AsyncStream> = if endpoint.scheme == "https" {
        let cfg = tls_config.ok_or("missing TLS configuration for https build-access")?;
        let connector = TlsConnector::from(cfg);
        let server_name = ServerName::try_from(endpoint.host.clone())?;
        Box::new(connector.connect(server_name, tcp).await?)
    } else {
        Box::new(tcp)
    };

    let req = format!(
        "POST /v1/sessions/{session_id}/tunnel HTTP/1.1\r\n\
         Host: {}:{}\r\n\
         Authorization: Bearer {connect_token}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: dagger-tunnel\r\n\r\n",
        endpoint.host, endpoint.port
    );
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err("build-access closed before tunnel upgrade".into());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 8192 {
            return Err("build-access upgrade response exceeded 8 KiB".into());
        }
    };

    let status_line = std::str::from_utf8(&buf[..header_end])
        .ok()
        .and_then(|s| s.lines().next())
        .unwrap_or("");
    if !status_line.contains(" 101 ") {
        return Err(format!("build-access tunnel upgrade refused: {status_line}").into());
    }
    let leftover = buf[header_end + 4..].to_vec();
    Ok((stream, leftover))
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sigint = signal(SignalKind::interrupt()).ok();
        tokio::select! {
            _ = async {
                if let Some(s) = sigterm.as_mut() {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            _ = async {
                if let Some(s) = sigint.as_mut() {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub async fn run(args: ForwardArgs) -> Result<(), Box<dyn Error>> {
    let endpoint = validate_endpoint(&args.url, &args.audience)?;
    let token_path = args
        .token_file
        .or_else(|| std::env::var_os("BUILD_ACCESS_TOKEN_FILE").map(PathBuf::from))
        .ok_or("missing --token-file or BUILD_ACCESS_TOKEN_FILE")?;
    let ca_path = args
        .ca_file
        .or_else(|| std::env::var_os("BUILD_ACCESS_CA_FILE").map(PathBuf::from));
    let token = read_token(&token_path)?;
    let http = build_http_client(ca_path.as_deref())?;
    let tls_config = if endpoint.scheme == "https" {
        Some(build_tls_config(ca_path.as_deref())?)
    } else {
        None
    };

    let (session_id, connect_token) = ensure_session(
        &http,
        &endpoint,
        &token,
        &args.tier,
        Duration::from_secs(args.wake_timeout_seconds),
    )
    .await?;

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let local_port = listener.local_addr()?.port();
    eprintln!("# forwarding 127.0.0.1:{local_port} -> build-access {session_id}");
    let _ = std::io::stderr().flush();

    let endpoint = Arc::new(endpoint);
    let session_id = Arc::new(session_id);
    let connect_token = Arc::new(connect_token);

    tokio::select! {
        _ = shutdown_signal() => {}
        _ = async {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    break;
                };
                let _ = client.set_nodelay(true);
                let ep = Arc::clone(&endpoint);
                let tls = tls_config.clone();
                let sid = Arc::clone(&session_id);
                let ctok = Arc::clone(&connect_token);
                tokio::spawn(async move {
                    let Ok((mut upstream, leftover)) = open_tunnel(&ep, tls, &sid, &ctok).await else {
                        return;
                    };
                    if !leftover.is_empty() && client.write_all(&leftover).await.is_err() {
                        return;
                    }
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        } => {}
    }

    let _ = http
        .delete(format!("{}/v1/sessions/{session_id}", endpoint.base_url))
        .bearer_auth(&token)
        .timeout(Duration::from_secs(5))
        .send()
        .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        body::Body,
        extract::Request,
        http::{Response, StatusCode, header},
        routing::{get, post},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn endpoint_validation_rejects_remote_plaintext_and_paths() {
        assert!(
            validate_endpoint("https://build-access.internal.example.test", "build-access").is_ok()
        );
        assert!(validate_endpoint("http://127.0.0.1:8443", "build-access").is_ok());
        assert!(
            validate_endpoint("http://build-access.internal.example.test", "build-access").is_err()
        );
        assert!(
            validate_endpoint(
                "https://build-access.internal.example.test/extra",
                "build-access"
            )
            .is_err()
        );
        assert!(validate_endpoint("https://build-access.internal.example.test", "").is_err());
    }

    #[tokio::test]
    async fn ensure_session_polls_warming_to_ready_and_splices_tcp() {
        let polls = Arc::new(AtomicUsize::new(0));
        let polls_get = Arc::clone(&polls);
        let app = Router::new()
            .route(
                "/v1/sessions",
                post(|| async {
                    (
                        StatusCode::ACCEPTED,
                        Json(serde_json::json!({"sessionId":"s-1","state":"warming"})),
                    )
                }),
            )
            .route(
                "/v1/sessions/s-1",
                get(move || {
                    let polls = Arc::clone(&polls_get);
                    async move {
                        polls.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::OK,
                            Json(serde_json::json!({"sessionId":"s-1","state":"ready","connectToken":"tok-1"})),
                        )
                    }
                }),
            )
            .route(
                "/v1/sessions/s-1/tunnel",
                post(|req: Request| async move {
                    let on_upgrade = hyper::upgrade::on(req);
                    tokio::spawn(async move {
                        if let Ok(upgraded) = on_upgrade.await {
                            let mut io = hyper_util::rt::TokioIo::new(upgraded);
                            let mut buf = [0u8; 64];
                            if let Ok(n) = io.read(&mut buf).await {
                                let mut out = b"rust-ok:".to_vec();
                                out.extend_from_slice(&buf[..n]);
                                let _ = io.write_all(&out).await;
                            }
                        }
                    });
                    Response::builder()
                        .status(StatusCode::SWITCHING_PROTOCOLS)
                        .header(header::CONNECTION, "upgrade")
                        .header(header::UPGRADE, "dagger-tunnel")
                        .body(Body::empty())
                        .unwrap()
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let endpoint = validate_endpoint(&format!("http://{addr}"), "build-access").unwrap();
        let http = build_http_client(None).unwrap();
        let (sid, ctok) =
            ensure_session(&http, &endpoint, "jwt", "standard", Duration::from_secs(10))
                .await
                .unwrap();
        assert_eq!(sid, "s-1");
        assert_eq!(ctok, "tok-1");
        assert!(polls.load(Ordering::SeqCst) >= 1);

        let (mut stream, _) = open_tunnel(&endpoint, None, &sid, &ctok).await.unwrap();
        stream.write_all(b"ping").await.unwrap();
        let mut reply = [0u8; 32];
        let n = stream.read(&mut reply).await.unwrap();
        assert_eq!(&reply[..n], b"rust-ok:ping");
    }
}
