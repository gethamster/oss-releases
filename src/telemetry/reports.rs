use super::managed::{Diagnostic, Record, attributes};
use crate::store::Store;
use base64::Engine as _;
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};

struct Config {
    client: reqwest::Client,
    origin: Option<String>,
    key: Option<String>,
    release: String,
    track: String,
}

impl Config {
    fn load() -> Result<Self, Box<dyn std::error::Error>> {
        let origin = std::env::var("PLATFORM_TELEMETRY_ORIGIN").ok();
        if let Some(origin) = &origin {
            let url = url::Url::parse(origin)?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err("invalid platform telemetry origin".into());
            }
        }
        let key = std::env::var_os("PLATFORM_TELEMETRY_WRITE_KEY_FILE")
            .map(|path| super::private_token(std::path::Path::new(&path)))
            .transpose()?;
        if origin.is_some()
            && key.as_ref().is_none_or(|key| {
                key.len() != 43
                    || !base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .decode(key)
                        .is_ok_and(|bytes| bytes.len() == 32)
            })
        {
            return Err("platform telemetry write key missing".into());
        }
        let mut client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10));
        if let Some(path) = std::env::var_os("PLATFORM_TELEMETRY_CA_FILE") {
            for certificate in reqwest::Certificate::from_pem_bundle(&std::fs::read(path)?)? {
                client = client.add_root_certificate(certificate);
            }
        }
        Ok(Self {
            client: client.build()?,
            origin,
            key,
            release: super::release(),
            track: super::track(),
        })
    }
}

pub(super) fn start(database: PathBuf) {
    let config = match Config::load() {
        Ok(config) => config,
        Err(_) => {
            eprintln!("Releases platform telemetry configuration unavailable");
            return;
        }
    };
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        loop {
            tick.tick().await;
            if flush(&database, &config).await.is_err() {
                eprintln!(
                    "Releases semantic telemetry export unavailable; pending observations retained"
                );
            }
        }
    });
}

struct Pending {
    window: i64,
    payload: String,
}

fn expire(
    connection: &rusqlite::Connection,
    now: i64,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // The receiver's report window is 24 hours. Leave one minute for transport
    // instead of allowing an expired head to hold every later report forever.
    let cutoff = now - 86_400 + 60;
    let windows = {
        let mut query = connection.prepare(
            "SELECT DISTINCT window_start FROM managed_telemetry
             WHERE reported IN (0,2) AND window_start<?1 ORDER BY window_start",
        )?;
        query
            .query_map([cutoff], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    for window in windows {
        let record: String = connection.query_row(
            "SELECT record_json FROM managed_telemetry WHERE window_start=?1 LIMIT 1",
            [window],
            |row| row.get(0),
        )?;
        let mut event: Record = serde_json::from_str(&record)?;
        event.id = hex::encode(Sha256::digest(format!("expired-report:{window}")));
        event.operation = "telemetry.report_expired".into();
        event.release = super::release();
        event.track = super::track();
        event.attempt = 0;
        event.observed_at = now;
        event.started_at = window;
        event.duration_ms = (now - window) as f64 * 1000.0;
        event.outcome = "platform_error".into();
        event.timings.clear();
        event.diagnostics = Some(Diagnostic {
            code: "report_expired".into(),
            error_type: "telemetry_export".into(),
            message: "A retained telemetry report expired before acknowledgement".into(),
            source_file: None,
            source_line: None,
            cause: None,
        });
        connection.execute(
            "UPDATE managed_telemetry SET reported=3 WHERE window_start=?1 AND reported IN (0,2)",
            [window],
        )?;
        super::managed::insert(connection, &event)?;
    }
    connection.execute(
        "UPDATE managed_telemetry_reports SET delivered=2 WHERE window_start<?1 AND delivered=0",
        [cutoff],
    )?;
    Ok(())
}

fn pending(
    database: &PathBuf,
    config: &Config,
) -> Result<Option<Pending>, Box<dyn std::error::Error + Send + Sync>> {
    let store = Store::open(database).map_err(|_| "telemetry database unavailable")?;
    let tx = rusqlite::Transaction::new_unchecked(
        &store.conn,
        rusqlite::TransactionBehavior::Immediate,
    )?;
    let now = chrono::Utc::now().timestamp();
    let minute = now - now.rem_euclid(60);
    expire(&tx, now)?;
    let sealed = tx
        .query_row(
            "SELECT window_start,payload FROM managed_telemetry_reports WHERE delivered=0 ORDER BY window_start LIMIT 1",
            [],
            |row| Ok(Pending { window: row.get(0)?, payload: row.get(1)? }),
        )
        .optional()?;
    if let Some(sealed) = sealed {
        tx.commit()?;
        return Ok(Some(sealed));
    }
    let window: Option<i64> = tx.query_row(
        "SELECT min(window_start) FROM managed_telemetry WHERE reported IN (0,2) AND window_start<?1",
        [minute],
        |row| row.get(0),
    )?;
    let window = window.unwrap_or(minute - 60);
    let delivered: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM managed_telemetry_reports WHERE window_start=?1)",
        [window],
        |row| row.get(0),
    )?;
    if delivered {
        tx.commit()?;
        return Ok(None);
    }
    tx.execute(
        "UPDATE managed_telemetry SET reported=2 WHERE reported=0 AND window_start=?1",
        [window],
    )?;
    let records = {
        let mut query = tx.prepare("SELECT record_json FROM managed_telemetry WHERE reported=2 AND window_start=?1 ORDER BY id")?;
        let values = query.query_map([window], |row| row.get::<_, String>(0))?;
        values
            .map(|value| Ok(serde_json::from_str(&value?)?))
            .collect::<Result<Vec<Record>, Box<dyn std::error::Error + Send + Sync>>>()?
    };
    let body = if records.is_empty() {
        json!({"schema_version":1,"window_start":timestamp(window),
            "release":config.release,"track":config.track,"rows":[],"errors":[]})
    } else {
        report(&records)
    };
    let payload = serde_json::to_string(&body)?;
    tx.execute(
        "INSERT INTO managed_telemetry_reports(window_start,payload) VALUES(?1,?2)",
        rusqlite::params![window, payload],
    )?;
    tx.commit()?;
    Ok(Some(Pending { window, payload }))
}

async fn flush(
    database: &PathBuf,
    config: &Config,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let store = Store::open(database).map_err(|_| "telemetry database unavailable")?;
    let untraced = {
        let mut query = store.conn.prepare(
            "SELECT record_json FROM managed_telemetry WHERE traced=0 ORDER BY rowid LIMIT 256",
        )?;
        query
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    drop(store);
    if !untraced.is_empty() {
        let events = untraced
            .iter()
            .map(|value| serde_json::from_str::<Record>(value))
            .collect::<Result<Vec<_>, _>>()?;
        let resource_spans = events
            .iter()
            .flat_map(|event| {
                trace(event)["resourceSpans"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();
        if super::export(json!({"resourceSpans": resource_spans})).await {
            let store = Store::open(database).map_err(|_| "telemetry database unavailable")?;
            let tx = rusqlite::Transaction::new_unchecked(
                &store.conn,
                rusqlite::TransactionBehavior::Immediate,
            )?;
            for event in events {
                tx.execute(
                    "UPDATE managed_telemetry SET traced=1 WHERE id=?1",
                    [&event.id],
                )?;
            }
            tx.commit()?;
        }
    }
    let (Some(origin), Some(key)) = (&config.origin, &config.key) else {
        return Ok(());
    };
    let Some(pending) = pending(database, config)? else {
        return Ok(());
    };
    let result = config
        .client
        .post(format!("{}/v1/metrics", origin.trim_end_matches('/')))
        .bearer_auth(key)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(pending.payload)
        .send()
        .await?;
    if !result.status().is_success() {
        return Err("platform rejected telemetry window".into());
    }
    let store = Store::open(database).map_err(|_| "telemetry database unavailable")?;
    let tx = rusqlite::Transaction::new_unchecked(
        &store.conn,
        rusqlite::TransactionBehavior::Immediate,
    )?;
    tx.execute(
        "UPDATE managed_telemetry_reports SET delivered=1 WHERE window_start=?1",
        [pending.window],
    )?;
    tx.execute(
        "UPDATE managed_telemetry SET reported=1 WHERE reported=2 AND window_start=?1",
        [pending.window],
    )?;
    tx.commit()?;
    Ok(())
}

fn timestamp(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn fingerprint(event: &Record) -> String {
    let error = event.diagnostics.as_ref();
    hex::encode(Sha256::digest(format!(
        "releases/{}/{}/{}/{}",
        event.operation,
        error.map_or("", |d| d.code.as_str()),
        error.map_or("", |d| d.error_type.as_str()),
        error.map_or_else(String::new, central_message)
    )))
}

fn trace_id(event: &Record) -> String {
    hex::encode(Sha256::digest(&event.build_id))[..32].to_owned()
}

fn report(events: &[Record]) -> Value {
    let mut rows = BTreeMap::<String, Value>::new();
    let mut errors = BTreeMap::<String, Value>::new();
    for event in events {
        let code = event.diagnostics.as_ref().map_or("", |d| d.code.as_str());
        let key = format!(
            "{}/{}/{}/{}/{}",
            event.operation, event.outcome, code, event.release, event.track
        );
        let row = rows.entry(key).or_insert_with(|| json!({"component":"releases","operation":event.operation,
            "outcome":event.outcome,"error_code":code,"count":0,"latency_ms_buckets":[0,0,0,0,0,0,0],
            "release":event.release,"track":event.track}));
        row["count"] = json!(row["count"].as_u64().unwrap_or(0) + 1);
        let bucket = [10.0, 50.0, 100.0, 500.0, 1000.0, 5000.0]
            .partition_point(|limit| event.duration_ms > *limit);
        row["latency_ms_buckets"][bucket] =
            json!(row["latency_ms_buckets"][bucket].as_u64().unwrap_or(0) + 1);
        if let Some(diagnostic) = &event.diagnostics {
            let fingerprint = fingerprint(event);
            let key = format!("{fingerprint}/{}/{}", event.source_revision, event.release);
            let error = errors.entry(key).or_insert_with(|| {
                let mut error = json!({"component":"releases","operation":event.operation,"error_code":diagnostic.code,
                    "error_type":diagnostic.error_type,"fingerprint":fingerprint,"message":central_message(diagnostic),
                    "count":0,"first_seen":timestamp(event.observed_at),"last_seen":timestamp(event.observed_at),
                    "trace_id":trace_id(event),"source_revision":event.source_revision,"release":event.release,"track":event.track});
                if let Some(path) = &diagnostic.source_file {
                    error["stacktrace"] = json!(format!("{}:{}", path, diagnostic.source_line.unwrap_or(0)));
                }
                error
            });
            error["count"] = json!(error["count"].as_u64().unwrap_or(0) + 1);
            let time = timestamp(event.observed_at);
            if time.as_str() < error["first_seen"].as_str().unwrap_or("") {
                error["first_seen"] = json!(time.clone());
            }
            if time.as_str() > error["last_seen"].as_str().unwrap_or("") {
                error["last_seen"] = json!(time);
            }
        }
    }
    let first = &events[0];
    json!({"schema_version":1,"window_start":timestamp(first.observed_at-first.observed_at.rem_euclid(60)),
        "release":first.release,"track":first.track,"rows":rows.into_values().collect::<Vec<_>>(),
        "errors":errors.into_values().collect::<Vec<_>>()})
}

fn trace(event: &Record) -> Value {
    let mut attrs = attributes(event);
    for (key, value) in [
        ("operation", event.operation.as_str()),
        ("outcome", event.outcome.as_str()),
        ("tenant.id", event.tenant.as_str()),
        ("project.id", event.project.as_str()),
    ] {
        attrs.push(json!({"key":key,"value":{"stringValue":value}}));
    }
    if let Some(error) = &event.diagnostics {
        for (key, value) in [
            ("exception.type", error.error_type.as_str()),
            ("error.code", error.code.as_str()),
            ("exception.message", error.message.as_str()),
        ] {
            attrs.push(json!({"key":key,"value":{"stringValue":value}}));
        }
        if let Some(file) = &error.source_file {
            attrs.push(json!({"key":"code.file.path","value":{"stringValue":file}}));
        }
        if let Some(line) = error.source_line {
            attrs.push(json!({"key":"code.line.number","value":{"intValue":line.to_string()}}));
        }
        if let Some(cause) = &error.cause {
            attrs.push(json!({"key":"exception.cause","value":{"stringValue":cause}}));
        }
    }
    for (key, value) in &event.timings {
        attrs.push(json!({"key":format!("release.{key}"),"value":{"doubleValue":value}}));
    }
    let start = (event.started_at as i128 * 1_000_000_000).max(0);
    let end = start + (event.duration_ms * 1_000_000.0) as i128;
    let span = hex::encode(Sha256::digest(&event.id));
    json!({"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"releases"}},
        {"key":"service.version","value":{"stringValue":event.release}}]},"scopeSpans":[{"scope":{"name":"releases.managed"},
        "spans":[{"traceId":trace_id(event),"spanId":&span[..16],"name":format!("releases.{}",event.operation),
            "startTimeUnixNano":start.to_string(),"endTimeUnixNano":end.to_string(),"attributes":attrs,
            "status":{"code":if event.outcome=="success" {1}else{2}}}]}]}]})
}

fn central_message(diagnostic: &super::managed::Diagnostic) -> String {
    match &diagnostic.cause {
        Some(cause) => format!("{}; cause: {}", diagnostic.message, cause)
            .chars()
            .take(2048)
            .collect(),
        None => diagnostic.message.clone(),
    }
}
