//! Bounded metadata-only OTLP export; release operations do not wait for telemetry.
use axum::{extract::Request, middleware::Next, response::Response};
use serde_json::{Value, json};
use std::{
    io::Read,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    sync::OnceLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;
static EXPORTER: OnceLock<Option<mpsc::Sender<Value>>> = OnceLock::new();
fn exporter() -> Option<mpsc::Sender<Value>> {
    EXPORTER
        .get_or_init(|| {
            let configure = || -> Result<mpsc::Sender<Value>, Box<dyn std::error::Error>> {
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
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(std::env::var("SYSTEM_TELEMETRY_TOKEN_FILE")?)?;
                if !file.metadata()?.is_file()
                    || file.metadata()?.permissions().mode() & 0o777 != 0o600
                {
                    return Err("telemetry token must be private".into());
                }
                let mut token = String::new();
                file.take(512).read_to_string(&mut token)?;
                let token = token.trim().to_owned();
                if token.len() != 43 {
                    return Err("invalid telemetry token".into());
                }
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_secs(5))
                    .build()?;
                let (send, mut receive) = mpsc::channel::<Value>(256);
                tokio::spawn(async move {
                    while let Some(body) = receive.recv().await {
                        let result = client
                            .post(format!("{}/v1/traces", endpoint.trim_end_matches('/')))
                            .bearer_auth(&token)
                            .header("Content-Type", "application/json")
                            .body(body.to_string())
                            .send()
                            .await;
                        if !result.is_ok_and(|response| response.status().is_success()) {
                            eprintln!("Releases telemetry export unavailable");
                        }
                    }
                });
                Ok(send)
            };
            configure().ok()
        })
        .clone()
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
        if send.try_send(batch).is_err() {
            eprintln!("Releases telemetry queue full; sample dropped");
        }
    }
    response
}
