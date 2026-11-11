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
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, oneshot};

/// Queue depth shared by request spans and acknowledged report exports.
const QUEUE_CAPACITY: usize = 1024;
/// Most queued exports the exporter takes in one receive; request spans among
/// them are sent in a single OTLP request.
const BATCH_LIMIT: usize = 128;
const DROP_REPORT_SECONDS: u64 = 60;

enum Export {
    /// One request span, sent with the other spans queued at the same time.
    Span(Value),
    /// A complete OTLP body whose sender waits for its own acceptance.
    Report {
        body: Value,
        acknowledgement: oneshot::Sender<bool>,
    },
}

/// Counts request spans dropped on a full queue and releases the count at
/// most once per interval, so a backlog produces one log line, not one per span.
struct Drops {
    count: AtomicU64,
    reported_at: AtomicU64,
}

impl Drops {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            reported_at: AtomicU64::new(0),
        }
    }

    fn record(&self, now: u64) -> Option<u64> {
        self.count.fetch_add(1, Ordering::Relaxed);
        self.take(now)
    }

    /// Returns the drops since the last report when the interval has passed.
    fn take(&self, now: u64) -> Option<u64> {
        let last = self.reported_at.load(Ordering::Relaxed);
        if now.saturating_sub(last) < DROP_REPORT_SECONDS || self.count.load(Ordering::Relaxed) == 0
        {
            return None;
        }
        self.reported_at
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .ok()?;
        Some(self.count.swap(0, Ordering::Relaxed)).filter(|dropped| *dropped > 0)
    }
}

static DROPS: Drops = Drops::new();

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn report_drops(dropped: Option<u64>) {
    if let Some(dropped) = dropped {
        eprintln!(
            "Releases telemetry queue full; {dropped} request samples dropped in the last {DROP_REPORT_SECONDS}s or more"
        );
    }
}

/// One OTLP body holding every given request span.
fn span_batch(spans: Vec<Value>) -> Value {
    json!({"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"releases"}}]},"scopeSpans":[{"scope":{"name":"releases"},"spans":spans}]}]})
}

async fn post(client: &reqwest::Client, endpoint: &str, token: &str, body: &Value) -> bool {
    let result = client
        .post(format!("{}/v1/traces", endpoint.trim_end_matches('/')))
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .json(body)
        .send()
        .await;
    let accepted = match result {
        Ok(response) if response.status().is_success() => {
            response.json::<Value>().await.is_ok_and(|body| {
                body.is_object()
                    && body
                        .pointer("/partialSuccess/rejectedSpans")
                        .or_else(|| body.pointer("/partial_success/rejected_spans"))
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
    accepted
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
                let (send, mut receive) = mpsc::channel::<Export>(QUEUE_CAPACITY);
                tokio::spawn(async move {
                    let mut received = Vec::with_capacity(BATCH_LIMIT);
                    while receive.recv_many(&mut received, BATCH_LIMIT).await > 0 {
                        let mut spans = vec![];
                        let mut reports = vec![];
                        for export in received.drain(..) {
                            match export {
                                Export::Span(span) => spans.push(span),
                                Export::Report {
                                    body,
                                    acknowledgement,
                                } => reports.push((body, acknowledgement)),
                            }
                        }
                        if !spans.is_empty() {
                            post(&client, &endpoint, &token, &span_batch(spans)).await;
                        }
                        for (body, acknowledgement) in reports {
                            let accepted = post(&client, &endpoint, &token, &body).await;
                            let _ = acknowledgement.send(accepted);
                        }
                        report_drops(DROPS.take(now_seconds()));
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
        if send.try_send(Export::Span(span)).is_err() {
            report_drops(DROPS.record(now_seconds()));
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
        .try_send(Export::Report {
            body,
            acknowledgement,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_are_reported_once_per_interval() {
        let drops = Drops::new();
        let start = 1_000_000;
        assert_eq!(drops.record(start), Some(1));
        for second in 0..59 {
            assert_eq!(drops.record(start + second), None);
        }
        assert_eq!(drops.take(start + 59), None);
        assert_eq!(drops.take(start + 60), Some(59));
        assert_eq!(drops.take(start + 200), None);
        assert_eq!(drops.record(start + 200), Some(1));
    }

    #[test]
    fn request_spans_share_one_otlp_body() {
        let body = span_batch(vec![json!({"spanId":"a"}), json!({"spanId":"b"})]);
        let resource = &body["resourceSpans"];
        assert_eq!(resource.as_array().map(Vec::len), Some(1));
        assert_eq!(
            resource[0]["resource"]["attributes"][0]["value"]["stringValue"],
            "releases"
        );
        let spans = resource[0]["scopeSpans"][0]["spans"].as_array().unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[1]["spanId"], "b");
    }
}
