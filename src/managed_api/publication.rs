//! Trusted destination configuration stays on the service side of the worker boundary.
use super::{Api, Scope};
use futures_util::{StreamExt, stream};
use releases::{
    managed::{ArtifactStore, Destination, Publisher},
    store::Store,
};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    error::Error,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Configuration {
    tenant_id: String,
    project_id: String,
    destination: Destination,
    #[serde(default)]
    publish_artifacts_with_step: bool,
}

pub(super) struct Target {
    pub(super) scope: Scope,
    publisher: Publisher,
    publish_artifacts_with_step: bool,
}

pub(super) fn load(
    path: Option<&Path>,
    scopes: &BTreeSet<Scope>,
) -> Result<Vec<Arc<Target>>, Box<dyn Error>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let configured: Vec<Configuration> = crate::managed_worker::read_json(path)?;
    let mut seen = BTreeSet::new();
    let mut targets = Vec::new();
    for configuration in configured {
        let scope = Scope {
            tenant_id: configuration.tenant_id,
            project_id: configuration.project_id,
        };
        if !scopes.contains(&scope) || !seen.insert(scope.clone()) {
            return Err("publication destinations must have unique enrolled project scopes".into());
        }
        targets.push(Arc::new(Target {
            scope,
            publisher: configuration.destination.connect()?,
            publish_artifacts_with_step: configuration.publish_artifacts_with_step,
        }));
    }
    Ok(targets)
}

async fn once(api: &Api, target: Arc<Target>) -> Result<(), ()> {
    let database = api.database.clone();
    let spool = api.artifact_spool.clone().ok_or(())?;
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let store = Store::open(database).map_err(|_| ())?;
        let spool =
            ArtifactStore::open(spool, releases::managed::MAX_ARTIFACT_BYTES).map_err(|_| ())?;
        let scope = &target.scope;
        let builds = store
            .pending_publications(
                &scope.tenant_id,
                &scope.project_id,
                target.publisher.destination_id(),
                1,
                target.publish_artifacts_with_step,
            )
            .map_err(|_| ())?;
        if let Some(build) = builds.first() {
            // A timed-out upload may have committed. The retained publication ID
            // and conditional, verified uploads reconcile it on the next tick.
            let started = Instant::now();
            runtime.block_on(async {
                tokio::time::timeout(
                    Duration::from_secs(300),
                    target.publisher.publish_build(
                        &store,
                        &spool,
                        &scope.tenant_id,
                        &scope.project_id,
                        &build.id,
                    ),
                )
                .await
                .map_err(|_| ())?
                .map_err(|_| ())?;
                Ok(())
            })?;
            eprintln!(
                "{}",
                serde_json::json!({
                    "phase": "publication", "build_id": build.id,
                    "project_id": scope.project_id,
                    "elapsed_ms": started.elapsed().as_millis(), "succeeded": true
                })
            );
        }
        Ok(())
    })
    .await
    .map_err(|_| ())?
}

pub(super) async fn run(
    api: Api,
    targets: Vec<Arc<Target>>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! { _ = stop.changed() => return, _ = interval.tick() => {} }
        stream::iter(targets.iter())
            .for_each_concurrent(4, |target| async {
                if once(&api, target.clone()).await.is_err() {
                    eprintln!(
                        "managed publication reconciliation failed for {}/{}",
                        target.scope.tenant_id, target.scope.project_id
                    );
                }
            })
            .await;
        if *stop.borrow() {
            return;
        }
    }
}
