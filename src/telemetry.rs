pub mod managed;
mod reports;

pub fn start_managed(database: std::path::PathBuf) {
    reports::start(database);
}

// Bounded metadata-only OTLP export; release operations do not wait for telemetry.
use axum::{extract::Request, middleware::Next, response::Response};
use serde_json::{Value, json};
use std::{
    io::Read,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    sync::OnceLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, oneshot};

struct Export {
    body: Value,
    acknowledgement: Option<oneshot::Sender<bool>>,
}

static EXPORTER: OnceLock<Option<mpsc::Sender<Export>>> = OnceLock::new();
fn exporter() -> Option<mpsc::Sender<Export>> {
    EXPORTER
        .get_or_init(|| {
            let configure = || -> Result<mpsc::Sender<Export>, Box<dyn std::error::Error>> {
                let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")?;
                let url = url::Url::parse(&endpoint)?;
                if !matches!(url.scheme(), "http" | "https")
                    || url.host_str().is_none()
                    || url.username() != ""
                    || url.password().is_some()
                    || url.query().is_some()
                    || url.fragment().is_some()
                {
                    return Err("invalid telemetry endpoint".into());
                }
                let token = private_token(std::path::Path::new(&std::env::var(
                    "SYSTEM_TELEMETRY_TOKEN_FILE",
                )?))?;
                if token.len() != 43 {
                    return Err("invalid telemetry token".into());
                }
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_secs(5))
                    .build()?;
                let (send, mut receive) = mpsc::channel::<Export>(256);
                tokio::spawn(async move {
                    while let Some(export) = receive.recv().await {
                        let result = client
                            .post(format!("{}/v1/traces", endpoint.trim_end_matches('/')))
                            .bearer_auth(&token)
                            .header("Content-Type", "application/json")
                            .json(&export.body)
                            .send()
                            .await;
                        let accepted = match result {
                            Ok(response) if response.status().is_success() => {
                                response.json::<Value>().await.is_ok_and(|body| {
                                    body.is_object()
                                        && body
                                            .pointer("/partialSuccess/rejectedSpans")
                                            .or_else(|| {
                                                body.pointer("/partial_success/rejected_spans")
                                            })
                                            .is_none_or(|rejected| {
                                                rejected
                                                    .as_u64()
                                                    .or_else(|| rejected.as_str()?.parse().ok())
                                                    == Some(0)
                                            })
                                })
                            }
                            _ => false,
                        };
                        if !accepted {
                            eprintln!("Releases telemetry export unavailable");
                        }
                        if let Some(acknowledgement) = export.acknowledgement {
                            let _ = acknowledgement.send(accepted);
                        }
                    }
                });
                Ok(send)
            };
            configure().ok()
        })
        .clone()
}

fn private_token(path: &std::path::Path) -> Result<String, Box<dyn std::error::Error>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o777 != 0o600 || metadata.len() > 512
    {
        return Err("telemetry token must be a bounded private file".into());
    }
    let mut token = String::new();
    file.take(512).read_to_string(&mut token)?;
    Ok(token.trim().to_owned())
}

fn release() -> String {
    static FORMAT: OnceLock<regex::Regex> = OnceLock::new();
    let value = std::env::var("PLATFORM_TELEMETRY_RELEASE")
        .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").into());
    let format = FORMAT.get_or_init(|| {
        regex::Regex::new(
            r"^(v?[0-9]+\.[0-9]+\.[0-9]+(?:[-+][A-Za-z0-9.+-]+)?|[a-f0-9]{64}|dev|unknown)$",
        )
        .expect("release format is valid")
    });
    if value.len() <= 100 && format.is_match(&value) {
        value
    } else {
        env!("CARGO_PKG_VERSION").into()
    }
}

fn track() -> String {
    match std::env::var("PLATFORM_TELEMETRY_TRACK").as_deref() {
        Ok(
            value @ ("preview" | "early" | "stable" | "dev" | "unknown" | "developer-preview"
            | "early-release" | "general-release"),
        ) => value.into(),
        _ => "unknown".into(),
    }
}

pub async fn observe(request: Request, next: Next) -> Response {
    let send = exporter();
    let started = Instant::now();
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let method = request.method().as_str().to_owned();
    let route = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_else(|| "unmatched".into());
    let response = next.run(request).await;
    if let Some(send) = send {
        let trace = uuid::Uuid::new_v4().simple().to_string();
        let span = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
        let attributes = vec![
            json!({"key":"http.request.method","value":{"stringValue":method}}),
            json!({"key":"http.route","value":{"stringValue":route}}),
            json!({"key":"http.response.status_code","value":{"intValue":response.status().as_u16().to_string()}}),
        ];
        let span = json!({"traceId":trace,"spanId":span,"name":"releases.http.request","kind":2,"startTimeUnixNano":epoch.to_string(),"endTimeUnixNano":(epoch+started.elapsed().as_nanos()).to_string(),"attributes":attributes,"status":{"code":if response.status().is_server_error(){2}else{1}}});
        let batch = json!({"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"releases"}}]},"scopeSpans":[{"scope":{"name":"releases"},"spans":[span]}]}]});
        if send
            .try_send(Export {
                body: batch,
                acknowledgement: None,
            })
            .is_err()
        {
            eprintln!("Releases telemetry queue full; sample dropped");
        }
    }
    response
}

async fn export(body: Value) -> bool {
    let Some(send) = exporter() else {
        return false;
    };
    let (acknowledgement, accepted) = oneshot::channel();
    if send
        .try_send(Export {
            body,
            acknowledgement: Some(acknowledgement),
        })
        .is_err()
    {
        return false;
    }
    tokio::time::timeout(Duration::from_secs(10), accepted)
        .await
        .is_ok_and(|result| result.unwrap_or(false))
}

fn sanitize(message: &str) -> String {
    static PATTERNS: OnceLock<Vec<regex::Regex>> = OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        [
            r"(?i)bearer\s+[^\s,;]+",
            r#"(?i)(?:password|passwd|secret|token|api[_-]?key|authorization)["']?\s*[=:]\s*["']?[^\s,;"'}]+"#,
            r"https?://[^\s]+",
            r"[A-Za-z0-9_./+=-]{40,}",
            r"[\w.+-]+@[\w.-]+\.[A-Za-z]{2,}",
        ]
        .iter()
        .filter_map(|pattern| regex::Regex::new(pattern).ok())
        .collect()
    });
    let mut result: String = message
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(4096)
        .collect();
    for pattern in patterns {
        result = pattern.replace_all(&result, "[redacted]").into_owned();
    }
    result.chars().take(2048).collect()
}
