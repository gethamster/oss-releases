//! Trusted controller to Studio. A saved runner binding identifies a grant,
//! but never authorizes it. All broker calls run outside SQLite transactions.
use super::*;
use releases::managed::{Build, Mode};
use serde_json::Value;
use uuid::Uuid;

pub(super) const LIMIT: usize = 8 * 1024 * 1024;
/// Limits for the approval of one job: how many builds may stand behind its retained
/// inputs, and how long Studio may take for all answers. Past either, the claim is refused.
const INPUT_BUILDS: usize = 16;
const APPROVALS: std::time::Duration = std::time::Duration::from_secs(60);

/// The execution list omits offline Macs. Project health includes all active
/// release grants, even while a runner reconnects.
pub(super) fn grants(
    tenant: &str,
    project: &str,
    token: &str,
) -> Result<BTreeSet<String>, Box<dyn Error>> {
    #[derive(Deserialize)]
    struct Health {
        state: String,
        runners: Vec<Runner>,
    }
    #[derive(Deserialize)]
    struct Runner {
        id: String,
        online: bool,
    }
    let base = std::env::var("RELEASES_SOURCE_BROKER_URL")?;
    let value = execution::broker_get(&base, tenant, project, "runner-health", token, 131_072)
        .map_err(|_| "runner health unavailable")?;
    let health: Health = serde_json::from_value(value)?;
    let expected = if health.runners.is_empty() {
        "unconfigured"
    } else if health.runners.iter().any(|r| r.online) {
        "online"
    } else {
        "offline"
    };
    if health.state != expected {
        return Err("inconsistent runner health".into());
    }
    let mut keys = BTreeSet::new();
    for runner in health.runners {
        let id = Uuid::parse_str(&runner.id)?;
        if id.is_nil() || !keys.insert(format!("runner:{id}")) {
            return Err("invalid runner health identity".into());
        }
    }
    Ok(keys)
}

pub(super) fn compatible(candidate: &Value, platform: &str) -> bool {
    let Some(id) = candidate["runner_id"]
        .as_str()
        .and_then(|v| Uuid::parse_str(v).ok())
    else {
        return false;
    };
    let key = format!("runner:{id}");
    !id.is_nil()
        && candidate["runner_id"] == id.to_string()
        && candidate["transport"] == "registered_runner"
        && candidate["allow_releases"] == true
        && candidate["capacity_key"] == key
        && candidate["binding"]
            .as_str()
            .and_then(|v| v.strip_prefix(&format!("{key}:")))
            .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_graphic() && b != b':'))
        && candidate["concurrency"]
            .as_u64()
            .is_some_and(|v| (1..=32).contains(&v))
        && matches!(platform, "darwin/arm64" | "darwin/amd64")
        && candidate["platforms"]
            .as_array()
            .is_some_and(|ps| ps.iter().all(Value::is_string) && ps.iter().any(|p| p == platform))
}

pub(super) fn authorize_sources(api: &Api, store: &Store, build: &Build) -> Result<(), StatusCode> {
    let source = &build.source;
    let deadline = std::time::Instant::now() + APPROVALS;
    if build.configuration.preparation.is_some()
        || !store
            .accepts_managed_build(build)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        return Err(StatusCode::FORBIDDEN);
    }
    authorize_revisions(api, store, build, deadline)?;
    // A retained input is code from another build: it needs the same approval, with
    // everything that build was made from. The references are frozen, so they end.
    // Its project's settings may have changed since, so they are not compared here.
    let references = |build: &Build| -> Vec<(String, String)> {
        let inputs = build.configuration.artifact_inputs.values();
        inputs
            .map(|input| (input.project_id.clone(), input.build_id.clone()))
            .collect()
    };
    let mut waiting = references(build);
    let mut seen = BTreeSet::new();
    while let Some((project, id)) = waiting.pop() {
        if !seen.insert((project.clone(), id.clone())) {
            continue;
        }
        if seen.len() > INPUT_BUILDS {
            return Err(StatusCode::FORBIDDEN);
        }
        let owner = store
            .find_build(&source.tenant_id, &project, &id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .filter(|owner| owner.configuration.preparation.is_none())
            .ok_or(StatusCode::FORBIDDEN)?;
        authorize_revisions(api, store, &owner, deadline)?;
        waiting.extend(references(&owner));
    }
    Ok(())
}

fn authorize_revisions(
    api: &Api,
    store: &Store,
    build: &Build,
    deadline: std::time::Instant,
) -> Result<(), StatusCode> {
    let source = &build.source;
    if store
        .find_source(&source.tenant_id, &source.project_id, &build.source_id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .as_ref()
        != Some(source)
    {
        return Err(StatusCode::FORBIDDEN);
    }
    for revision in std::iter::once(source).chain(build.configuration.source_inputs.values()) {
        if std::time::Instant::now() >= deadline {
            return Err(StatusCode::BAD_GATEWAY);
        }
        if revision.tenant_id != source.tenant_id
            || !api.allows(&(revision.tenant_id.clone(), revision.project_id.clone()))
        {
            return Err(StatusCode::FORBIDDEN);
        }
        let enrolled = store
            .managed_project(&revision.tenant_id, &revision.project_id)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::FORBIDDEN)?;
        // Independently configured sources can normally authorize themselves.
        // Only Studio's explicit approval of this exact tree suffices here.
        if enrolled.mode == Mode::Disabled
            || !enrolled
                .source
                .permits_registered_runner(revision)
                .map_err(|_| StatusCode::BAD_GATEWAY)?
        {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    Ok(())
}

#[derive(Serialize)]
pub(super) struct Job {
    build_id: String,
    pub(super) binding: String,
    operation_id: String,
    expires_at: i64,
    source: String,
}

/// Only a registered assignment needs the additional checks. Look it up by
/// stored identity so omitting the header cannot select the ordinary path.
pub(super) fn revalidate(
    api: &Api,
    store: &Store,
    headers: &HeaderMap,
    tenant: &str,
    project: &str,
    id: &str,
    token: Option<&str>,
) -> Result<Option<Job>, StatusCode> {
    let assignment = store
        .execution_assignment("build", id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let Some(assignment) = assignment.filter(|a| a.registered_runner()) else {
        if headers
            .get("x-release-execution")
            .is_some_and(|v| v.as_bytes().starts_with(b"runner:"))
        {
            return Err(StatusCode::CONFLICT);
        }
        return Ok(None);
    };
    if !execution::matches_assignment(headers, Some(&assignment)) {
        return Err(StatusCode::CONFLICT);
    }
    let token = token
        .or_else(|| headers.get("x-release-claim")?.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let live = || {
        store
            .build_dispatch(tenant, project, id, token, chrono::Utc::now().timestamp())
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .ok_or(StatusCode::CONFLICT)
    };
    live()?;
    let build = store
        .find_build(tenant, project, id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::CONFLICT)?;
    authorize_sources(api, store, &build)?;
    let selected = execution::resolve(tenant, project, &api.token)?;
    let current =
        execution::selected_capacity(headers, &selected, &build.configuration.platform, true)?
            .ok_or(StatusCode::CONFLICT)?;
    if current.binding != assignment.binding || current.capacity_key != assignment.capacity_key {
        return Err(StatusCode::CONFLICT);
    }
    let (worker, expires_at) = live()?;
    let operation = worker
        .strip_prefix("dispatch:")
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or(StatusCode::CONFLICT)?;
    Ok(Some(Job {
        build_id: build.id,
        binding: current.binding,
        operation_id: operation.to_string(),
        expires_at,
        source: build.source.commit_sha,
    }))
}

pub(super) async fn dispatch(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id)): Path<(String, String, String)>,
    Json(request): Json<Value>,
) -> Result<impl IntoResponse, StatusCode> {
    api.authorize(&headers, &(tenant.clone(), project.clone()))?;
    if !matches!(
        request["type"].as_str(),
        Some("offer" | "input" | "poll" | "output" | "cancel")
    ) {
        return Err(StatusCode::BAD_REQUEST);
    }
    #[derive(Serialize)]
    struct Dispatch {
        #[serde(flatten)]
        job: Job,
        request: Value,
    }
    let result = tokio::task::spawn_blocking(move || {
        let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let job = revalidate(&api, &store, &headers, &tenant, &project, &id, None)?
            .ok_or(StatusCode::CONFLICT)?;
        let base = std::env::var("RELEASES_SOURCE_BROKER_URL")
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let body = Dispatch { job, request };
        let response = execution::broker_request(
            &base,
            &tenant,
            &project,
            "runner",
            &api.token,
            reqwest::Method::POST,
        )?
        .json(&body)
        .send()
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
        if response.status().is_client_error() {
            return Err(response.status());
        }
        let value = execution::broker_json(response, LIMIT)?;
        // The operation can be abandoned while Studio handles a poll.
        let now = chrono::Utc::now().timestamp();
        let token = headers
            .get("x-release-claim")
            .and_then(|v| v.to_str().ok())
            .ok_or(StatusCode::UNAUTHORIZED)?;
        if body.job.expires_at <= now
            || !store
                .has_live_build_claim(&tenant, &project, &id, token, now)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        {
            return Err(StatusCode::CONFLICT);
        }
        Ok(value)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)??;
    Ok(([("cache-control", "no-store")], Json(result)))
}
