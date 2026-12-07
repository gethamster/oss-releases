//! A release check reports its result on the build it checked (`releases-check-results`).
//!
//! `PUT /v1/managed/{tenant}/{project}/builds/{id}/check-results/{target}` takes one run's
//! report and answers the build's one record for that deployment target, level 1 of
//! `contracts/v1/release-check-result.schema.json` (oss-system). The caller holds the scope's
//! managed credential, as a controller does. The record is a fact about the build: it changes
//! neither the build nor anything that follows it.
use super::*;
use releases::managed::{CheckReport, valid_target};

pub(super) async fn record(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((tenant, project, id, target)): Path<(String, String, String, String)>,
    Json(report): Json<CheckReport>,
) -> Result<Json<releases::managed::CheckResult>, StatusCode> {
    api.authorize(&headers, &(tenant.clone(), project.clone()))?;
    if !valid_target(&target) || !report.valid() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let store = Store::open(&api.database).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let build = store
        .find_build(&tenant, &project, &id)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    store
        .record_check_result((&tenant, &project), &build, &target, &report)
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A release check reports a failed run and then a rerun that passes: the build read shows
    /// one record for the target, updated as a rerun. Only the scope's own credential may
    /// report, a report that is not level 1 changes nothing, and a build no check reported on
    /// reads as before.
    #[tokio::test]
    async fn a_check_reports_on_a_build_and_the_build_read_returns_one_record_per_target() {
        let root = tempfile::tempdir().unwrap();
        let api = Api {
            publication_scopes: Arc::default(),
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::new(BTreeSet::from([Scope {
                tenant_id: "tenant".into(),
                project_id: "project".into(),
            }])),
            enrollment_tenants: Arc::default(),
            token: Arc::new("t".repeat(40)),
            preparation_token: Some(Arc::new("p".repeat(40))),
        };
        let store = Store::open(&api.database).unwrap();
        let source_id = store
            .record_source(&releases::source::MergedRevision {
                schema_version: 1,
                tenant_id: "tenant".into(),
                project_id: "project".into(),
                repository_id: "repo".into(),
                branch_ref: "refs/heads/main".into(),
                commit_sha: "a".repeat(40),
                tree_sha: "b".repeat(40),
            })
            .unwrap();
        let build = store
            .enqueue_build(
                "tenant",
                "project",
                &source_id,
                releases::managed::Configuration {
                    preparation: None,
                    mode: releases::managed::Mode::BuildOnly,
                    revision: 1,
                    repository_id: "repo".into(),
                    branch: "main".into(),
                    recipe: "release.json".into(),
                    recipe_sha256: "c".repeat(64),
                    platform: "linux/amd64".into(),
                    required_checks: vec![],
                    environment: String::new(),
                    variables: Default::default(),
                    source_inputs: Default::default(),
                    declared_source_inputs: Default::default(),
                    artifact_inputs: Default::default(),
                    secrets: Default::default(),
                    publication: None,
                    deployment: None,
                },
            )
            .unwrap();
        drop(store);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router(api)).await.unwrap() });
        let client = reqwest::Client::new();
        let operator = "t".repeat(40);
        let target = "standalone-linux-x86_64";
        let report =
            |scope: &str, id: &str, target: &str, token: Option<&str>, body: serde_json::Value| {
                let request = client
                    .put(format!(
                        "{url}/v1/managed/{scope}/builds/{id}/check-results/{target}"
                    ))
                    .json(&body);
                match token {
                    Some(token) => request.header("authorization", format!("Bearer {token}")),
                    None => request,
                }
                .send()
            };
        let detail = || async {
            client
                .get(format!(
                    "{url}/v1/managed/tenant/project/builds/{}",
                    build.id
                ))
                .header("authorization", format!("Bearer {operator}"))
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        };
        let body = |run: &str, status: &str, step: Option<&str>| json!({"schema_version": 1, "run_id": run, "status": status, "step": step, "checker": "release-check"});

        // A build no check reported on reads exactly as before: no check_results at all.
        let before = detail().await;
        assert!(before["build"].get("check_results").is_none(), "{before}");

        // Only the scope's own managed credential reports.
        let failed = body("run-1", "failed", Some("native install: first start"));
        assert_eq!(
            report("tenant/project", &build.id, target, None, failed.clone())
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let preparation = "p".repeat(40);
        assert_eq!(
            report(
                "tenant/project",
                &build.id,
                target,
                Some(&preparation),
                failed.clone()
            )
            .await
            .unwrap()
            .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            report(
                "tenant/other",
                &build.id,
                target,
                Some(&operator),
                failed.clone()
            )
            .await
            .unwrap()
            .status(),
            StatusCode::FORBIDDEN
        );
        // A build the scope does not have, and a report that is not level 1, change nothing.
        assert_eq!(
            report(
                "tenant/project",
                &"0".repeat(64),
                target,
                Some(&operator),
                failed.clone()
            )
            .await
            .unwrap()
            .status(),
            StatusCode::NOT_FOUND
        );
        for bad in [
            body("run-1", "failed", None),
            body("run-1", "passed", Some("a step")),
            json!({"schema_version": 2, "run_id": "run-1", "status": "running", "checker": "release-check"}),
        ] {
            assert_eq!(
                report("tenant/project", &build.id, target, Some(&operator), bad)
                    .await
                    .unwrap()
                    .status(),
                StatusCode::BAD_REQUEST
            );
        }
        // A run_id of only spaces, or such a deployment target, names nothing.
        assert_eq!(
            report(
                "tenant/project",
                &build.id,
                target,
                Some(&operator),
                body("   ", "running", None)
            )
            .await
            .unwrap()
            .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            report(
                "tenant/project",
                &build.id,
                "%20%20",
                Some(&operator),
                body("run-1", "running", None)
            )
            .await
            .unwrap()
            .status(),
            StatusCode::BAD_REQUEST
        );
        let unknown = json!({"schema_version": 1, "run_id": "run-1", "status": "running", "checker": "c", "verdict": "ok"});
        assert!(
            report(
                "tenant/project",
                &build.id,
                target,
                Some(&operator),
                unknown
            )
            .await
            .unwrap()
            .status()
            .is_client_error()
        );
        assert!(detail().await["build"].get("check_results").is_none());

        // The first run starts and fails.
        let running = report(
            "tenant/project",
            &build.id,
            target,
            Some(&operator),
            body("run-1", "running", None),
        )
        .await
        .unwrap();
        assert_eq!(running.status(), StatusCode::OK);
        let recorded = report(
            "tenant/project",
            &build.id,
            target,
            Some(&operator),
            failed.clone(),
        )
        .await
        .unwrap();
        assert_eq!(recorded.status(), StatusCode::OK);
        let recorded: serde_json::Value = recorded.json().await.unwrap();
        assert_eq!(recorded["schema_version"], 1);
        assert_eq!(recorded["tenant_id"], "tenant");
        assert_eq!(recorded["project_id"], "project");
        assert_eq!(recorded["build_id"], build.id);
        assert_eq!(recorded["deployment_target"], target);
        assert_eq!(recorded["status"], "failed");
        assert_eq!(recorded["step"], "native install: first start");
        assert_eq!(recorded["runs"], 1);
        assert_eq!(recorded["checker"], "release-check");
        let read = detail().await;
        assert_eq!(read["build"]["check_results"], json!([recorded]));
        assert_eq!(
            read["build"]["id"], build.id,
            "the build is otherwise as it was"
        );
        assert_eq!(read["build"]["state"], before["build"]["state"]);

        // A second run on the same build and target is a rerun of that record.
        report(
            "tenant/project",
            &build.id,
            target,
            Some(&operator),
            body("run-2", "running", None),
        )
        .await
        .unwrap();
        let passed: serde_json::Value = report(
            "tenant/project",
            &build.id,
            target,
            Some(&operator),
            body("run-2", "passed", None),
        )
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(passed["status"], "passed");
        assert!(passed["step"].is_null());
        assert_eq!(passed["runs"], 2);
        let read = detail().await;
        assert_eq!(
            read["build"]["check_results"],
            json!([passed]),
            "one record, never a second verdict"
        );
        // A delayed retry of the first run's failure, and a late `running` of the second run,
        // answer 200 with the record as it stands and change nothing.
        for late in [failed.clone(), body("run-2", "running", None)] {
            let answered = report("tenant/project", &build.id, target, Some(&operator), late)
                .await
                .unwrap();
            assert_eq!(answered.status(), StatusCode::OK);
            assert_eq!(answered.json::<serde_json::Value>().await.unwrap(), passed);
        }
        assert_eq!(detail().await["build"]["check_results"], json!([passed]));
        server.abort();
    }
}
