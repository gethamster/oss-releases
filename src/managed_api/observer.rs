//! Reconcile enrolled projects with bounded parallelism and authoritative readback.
use super::{Api, Scope};
use futures_util::{StreamExt, stream};
use releases::{managed::Build, store::Store};
use std::time::Duration;

pub(super) async fn once(api: &Api, scope: &Scope) -> Result<Option<Build>, ()> {
    let path = api.database.clone();
    let scope = scope.clone();
    tokio::task::spawn_blocking(move || {
        let store = Store::open(path).map_err(|_| ())?;
        let Some(project) = store
            .managed_project(&scope.tenant_id, &scope.project_id)
            .map_err(|_| ())?
        else {
            return Ok(None);
        };
        project.reconcile(&store).map_err(|_| ())
    })
    .await
    .map_err(|_| ())?
}

pub(super) async fn run(api: Api, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(Duration::from_secs(30));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _=stop.changed()=>return,
            _=interval.tick()=>{}
        }
        let batch = stream::iter(api.scopes.iter()).for_each_concurrent(4, |scope| async {
            if once(&api, scope).await.is_err() {
                eprintln!(
                    "managed source reconciliation failed for {}/{}",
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
