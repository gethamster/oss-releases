//! Reconcile enrolled projects with bounded parallelism and authoritative readback.
use super::{Api, Scope};
use futures_util::{StreamExt, stream};
use releases::{
    managed::Build,
    store::{InvalidRecord, Store},
};
use std::time::Duration;

/// Why a reconcile pass failed, for the journal line that reports it. Errors
/// here carry no upstream output (Git runs with its stderr discarded), and the
/// text is bounded to one short line.
fn reason(step: &str, error: &dyn std::error::Error) -> String {
    let text: String = error
        .to_string()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(300)
        .collect();
    format!("{step}: {text}")
}

pub(super) async fn once(api: &Api, scope: &Scope) -> Result<Option<Build>, String> {
    let path = api.database.clone();
    let token = api.token.clone();
    let api_spool = api.artifact_spool.clone();
    let scope = scope.clone();
    tokio::task::spawn_blocking(move || {
        let store = Store::open(path).map_err(|e| reason("opening the store", e.as_ref()))?;
        close_unfinishable(&store, &scope, &token);
        if let Some(root) = &api_spool {
            let spool =
                releases::managed::ArtifactStore::open(root, releases::managed::MAX_ARTIFACT_BYTES)
                    .map_err(|e| reason("opening the artifact spool", e.as_ref()))?;
            let collected = (|| -> Result<(), Box<dyn std::error::Error>> {
                store.prune_preparation_artifacts(
                    &scope.tenant_id,
                    &scope.project_id,
                    &spool,
                    chrono::Utc::now().timestamp(),
                )?;
                store.retire_superseded_builds(&scope.tenant_id, &scope.project_id, &spool)?;
                store.prune_unreceipted_artifacts(&scope.tenant_id, &scope.project_id, &spool)?;
                Ok(())
            })();
            // Collection deletes only what no project references. While one
            // project record cannot be read it deletes nothing in its tenant,
            // and every other project still reconciles.
            if let Err(error) = collected {
                let invalid = error
                    .downcast::<InvalidRecord>()
                    .map_err(|e| reason("collecting artifacts", e.as_ref()))?;
                invalid.alert();
            }
        }
        let project = match store.managed_project(&scope.tenant_id, &scope.project_id) {
            Ok(Some(project)) => project,
            Ok(None) => return Ok(None),
            Err(error) => {
                let text = reason("reading the project", error.as_ref());
                if let Ok(invalid) = error.downcast::<InvalidRecord>() {
                    invalid.alert();
                }
                return Err(text);
            }
        };
        match project.reconcile(&store) {
            Ok(build) => Ok(build),
            // A refused input is recorded as the project's hold and logged once
            // there. It is not a failed pass, and the next pass asks again.
            Err(error) if error.is::<releases::managed::Refused>() => Ok(None),
            Err(error) => Err(reason("reconciling", error.as_ref())),
        }
    })
    .await
    .map_err(|e| reason("running the pass", &e))?
}

/// Fail running builds that can no longer finish, so they free their place in
/// the queue and say why. A failure here never stops this project's reconcile.
fn close_unfinishable(store: &Store, scope: &Scope, token: &str) {
    let (tenant, project) = (&scope.tenant_id, &scope.project_id);
    let now = chrono::Utc::now().timestamp();
    for result in [
        store.close_unfinishable_builds(tenant, project, now),
        store.close_replaced_runner_builds(tenant, project, now),
        store.close_revoked_runner_builds(tenant, project, now, || {
            super::runner::grants(tenant, project, token)
        }),
    ] {
        match result {
            Ok(closed) => {
                for build in closed {
                    eprintln!(
                        "managed build closed out: {tenant}/{project}/{}: {}",
                        build.id, build.code
                    );
                }
            }
            Err(error) => match error.downcast::<InvalidRecord>() {
                Ok(invalid) => invalid.alert(),
                Err(_) => eprintln!("managed build close-out failed for {tenant}/{project}"),
            },
        }
    }
}

pub(super) async fn run(api: Api, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(Duration::from_secs(30));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _=stop.changed()=>return,
            _=interval.tick()=>{}
        }
        let scopes = match api.configured_scopes() {
            Ok(scopes) => scopes,
            Err(_) => {
                eprintln!("managed project discovery failed");
                continue;
            }
        };
        let batch = stream::iter(scopes.iter()).for_each_concurrent(4, |scope| async {
            if let Err(reason) = once(&api, scope).await {
                eprintln!(
                    "managed source reconciliation failed for {}/{}: {reason}",
                    scope.tenant_id, scope.project_id
                );
            }
        });
        tokio::select! {
            _=stop.changed()=>return,
            _=batch=>{}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use releases::{
        managed::{Mode, Project},
        source::{Provider, Source},
    };
    use std::{collections::BTreeSet, path::Path, process::Command, sync::Arc};

    fn git(path: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
            ])
            .args(args)
            .current_dir(path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn polling_observes_only_merged_branches_and_deduplicates() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        std::fs::create_dir(&source).unwrap();
        git(&source, &["init", "--quiet", "-b", "main"]);
        std::fs::write(
            source.join("release.json"),
            r#"{"schema_version":1,"module":".","build":"build","checks":{"test":"test"}}"#,
        )
        .unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "merged fixture"]);
        let scope = Scope {
            tenant_id: "tenant".into(),
            project_id: "project".into(),
        };
        let api = Api {
            preparation_token: None,
            publication_scopes: Arc::default(),
            database: root.path().join("releases.db"),
            artifact_spool: None,
            scopes: Arc::new(BTreeSet::from([scope.clone()])),
            enrollment_tenants: Arc::default(),
            token: Arc::new("unused".into()),
        };
        let store = Store::open(&api.database).unwrap();
        let mut project = Project {
            source: Source {
                provider: Provider::OurGit,
                tenant_id: scope.tenant_id.clone(),
                project_id: scope.project_id.clone(),
                repository_id: "repo".into(),
                remote: source.to_str().unwrap().into(),
                branch: "main".into(),
                credential_env: None,
                credential_broker: None,
                aliases: Vec::new(),
            },
            mode: Mode::BuildOnly,
            revision: 1,
            recipe: "release.json".into(),
            platform: "linux/amd64".into(),
            required_checks: vec!["test".into()],
            environment: String::new(),
            variables: Default::default(),
            source_inputs: Default::default(),
            follow_source_inputs: false,
            follow_approved_source: false,
            follow_artifact_inputs: false,
            artifact_inputs: Default::default(),
            secrets: Default::default(),
            publication: None,
            deployment: None,
        };
        store.configure_project(&project).unwrap();
        let (stop, receive) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run(api.clone(), receive));
        tokio::time::timeout(Duration::from_secs(5), async {
            while store
                .recent_builds("tenant", "project", 20)
                .unwrap()
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        stop.send(true).unwrap();
        task.await.unwrap();
        let first = once(&api, &scope).await.unwrap().unwrap();
        assert_eq!(
            store.recent_builds("tenant", "project", 20).unwrap().len(),
            1
        );
        git(&source, &["checkout", "--quiet", "-b", "thread/work"]);
        std::fs::write(source.join("unmerged.txt"), "unmerged").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "thread work"]);
        assert_eq!(once(&api, &scope).await.unwrap().unwrap().id, first.id);
        git(&source, &["checkout", "--quiet", "main"]);
        git(&source, &["merge", "--quiet", "--ff-only", "thread/work"]);
        let next = once(&api, &scope).await.unwrap().unwrap();
        assert_ne!(next.id, first.id);
        std::fs::write(
            source.join("release.json"),
            r#"{"schema_version":1,"module":".","build":"build","checks":{"test":"test"},"source_paths":["component.txt"]}"#,
        )
        .unwrap();
        git(&source, &["add", "."]);
        git(
            &source,
            &["commit", "--quiet", "-m", "select component inputs"],
        );
        let selected = once(&api, &scope).await.unwrap().unwrap();
        std::fs::write(source.join("README.md"), "unrelated documentation").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "documentation"]);
        assert_eq!(once(&api, &scope).await.unwrap().unwrap().id, selected.id);
        std::fs::write(source.join("component.txt"), "changed component").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "component change"]);
        let changed = once(&api, &scope).await.unwrap().unwrap();
        assert_ne!(changed.id, selected.id);
        git(&source, &["revert", "--no-edit", "HEAD"]);
        let reverted = once(&api, &scope).await.unwrap().unwrap();
        assert_ne!(reverted.id, selected.id);
        assert_ne!(reverted.id, changed.id);
        std::fs::write(source.join("README.md"), "more documentation").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "more documentation"]);
        assert_eq!(once(&api, &scope).await.unwrap().unwrap().id, reverted.id);
        // A recipe over the source path limit holds the project with the
        // reason, instead of failing every pass without one.
        let recipe = std::fs::read_to_string(source.join("release.json")).unwrap();
        let too_many: Vec<String> = (0..33).map(|n| format!("input-{n}.txt")).collect();
        std::fs::write(
            source.join("release.json"),
            recipe.replace(
                r#"["component.txt"]"#,
                &serde_json::to_string(&too_many).unwrap(),
            ),
        )
        .unwrap();
        git(&source, &["add", "."]);
        git(
            &source,
            &["commit", "--quiet", "-m", "too many source paths"],
        );
        assert!(once(&api, &scope).await.unwrap().is_none());
        let hold = store
            .reconciliation_hold("tenant", "project")
            .unwrap()
            .unwrap();
        assert!(hold.reason.contains("lists 33 entries"), "{}", hold.reason);
        std::fs::write(source.join("release.json"), &recipe).unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "--quiet", "-m", "fewer source paths"]);
        assert_eq!(once(&api, &scope).await.unwrap().unwrap().id, reverted.id);
        assert!(
            store
                .reconciliation_hold("tenant", "project")
                .unwrap()
                .is_none()
        );
        project.mode = Mode::Disabled;
        project.revision = 2;
        store.configure_project(&project).unwrap();
        assert!(once(&api, &scope).await.unwrap().is_none());
        assert_eq!(
            store.recent_builds("tenant", "project", 20).unwrap().len(),
            5
        );
    }
}
