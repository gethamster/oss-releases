//! One journal line per build transfer request: which build and artifact, how
//! long each phase took and how the request ended. A request the client
//! abandons (the edge cutting a slow reply) still logs, naming the phase it
//! was in. Credentials and request headers other than the edge's ray id are
//! never recorded.
use axum::http::{HeaderMap, StatusCode};
use releases::managed::Artifact;
use serde_json::{Map, Value, json};
use std::time::{Duration, Instant};

pub(super) struct TransferLog {
    id: String,
    edge: Option<String>,
    route: &'static str,
    scope: [String; 3],
    started: Instant,
    open: Option<(&'static str, Instant)>,
    phases: Map<String, Value>,
    details: Map<String, Value>,
    outcome: Option<u16>,
}

impl TransferLog {
    pub(super) fn start(
        route: &'static str,
        headers: &HeaderMap,
        tenant: &str,
        project: &str,
        build: &str,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            edge: edge_ray(headers),
            route,
            scope: [tenant.into(), project.into(), build.into()],
            started: Instant::now(),
            open: None,
            phases: Map::new(),
            details: Map::new(),
            outcome: None,
        }
    }

    /// Close the current phase and start `name`.
    pub(super) fn phase(&mut self, name: &'static str) {
        self.close();
        self.open = Some((name, Instant::now()));
    }

    /// Record time measured elsewhere as a phase of its own.
    pub(super) fn measured(&mut self, name: &'static str, elapsed: Duration) {
        self.phases.insert(name.into(), millis(elapsed).into());
    }

    pub(super) fn detail(&mut self, key: &'static str, value: impl Into<Value>) {
        self.details.insert(key.into(), value.into());
    }

    pub(super) fn artifact(&mut self, artifact: &Artifact) {
        self.detail(
            "artifact",
            artifact.name.chars().take(256).collect::<String>(),
        );
        self.detail("size", artifact.size);
        self.detail(
            artifact.digest.algorithm(),
            artifact.digest.hex().chars().take(96).collect::<String>(),
        );
    }

    /// Record how the request ended and pass its result through.
    pub(super) fn finish<T>(
        mut self,
        result: Result<T, StatusCode>,
        success: StatusCode,
    ) -> Result<T, StatusCode> {
        self.outcome = Some(match &result {
            Ok(_) => success.as_u16(),
            Err(status) => status.as_u16(),
        });
        result
    }

    fn close(&mut self) {
        if let Some((name, started)) = self.open.take() {
            self.phases
                .insert(name.into(), millis(started.elapsed()).into());
        }
    }

    fn record(&self, interrupted: Option<&'static str>) -> Value {
        let [tenant, project, build] = &self.scope;
        let mut fields = Map::new();
        fields.insert("event".into(), "build_transfer".into());
        fields.insert("request_id".into(), self.id.clone().into());
        fields.insert("edge_ray".into(), json!(self.edge));
        fields.insert("route".into(), self.route.into());
        fields.insert("tenant".into(), tenant.clone().into());
        fields.insert("project".into(), project.clone().into());
        fields.insert("build".into(), build.clone().into());
        fields.extend(self.details.clone());
        fields.insert("phases_ms".into(), Value::Object(self.phases.clone()));
        fields.insert("total_ms".into(), millis(self.started.elapsed()).into());
        fields.insert(
            "outcome".into(),
            self.outcome
                .map_or_else(|| "interrupted".into(), Value::from),
        );
        if let Some(phase) = interrupted {
            fields.insert("interrupted_in".into(), phase.into());
        }
        Value::Object(fields)
    }
}

impl Drop for TransferLog {
    fn drop(&mut self) {
        let interrupted = match (self.outcome, &self.open) {
            (None, Some((name, _))) => Some(*name),
            _ => None,
        };
        self.close();
        eprintln!("{}", self.record(interrupted));
    }
}

fn millis(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// Cloudflare's ray id, so a cut request can be found at the edge too.
fn edge_ray(headers: &HeaderMap) -> Option<String> {
    headers
        .get("cf-ray")
        .and_then(|value| value.to_str().ok())
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_phases_outcome_and_interruption_without_credentials() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer secret-value".parse().unwrap());
        headers.insert("cf-ray", "8f00aa11bb22cc33-ORD".parse().unwrap());
        let mut log = TransferLog::start("retain", &headers, "t", "p", "b");
        log.artifact(&Artifact {
            name: "image.tar".into(),
            digest: releases::managed::ContentDigest::Sha256("a".repeat(64)),
            size: 7,
        });
        log.phase("auth");
        log.phase("fetch");
        let record = log.record(Some("fetch"));
        assert!(!record.to_string().contains("secret-value"));
        assert_eq!(record["edge_ray"], "8f00aa11bb22cc33-ORD");
        assert_eq!(record["outcome"], "interrupted");
        assert_eq!(record["interrupted_in"], "fetch");
        assert_eq!(record["size"], 7);
        assert!(record["phases_ms"].get("auth").is_some());

        let mut log = TransferLog::start("retain", &HeaderMap::new(), "t", "p", "b");
        log.phase("auth");
        log.outcome = Some(204);
        let record = log.record(None);
        assert_eq!(record["outcome"], 204);
        assert!(record.get("interrupted_in").is_none());
        assert!(record["edge_ray"].is_null());
    }
}
