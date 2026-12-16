//! Operator-only source synchronization, independent of deployment targets.
use clap::Args;
use releases::{
    store::Store,
    sync::{self, ManagedMirror},
};
use std::{error::Error, path::PathBuf, time::Duration};

/// Pause between synchronization cycles. Each cycle lists refs on the source
/// host and on GitHub for every mirror, so a short pause multiplies remote
/// requests without publishing sooner than a person would notice.
const CYCLE_PAUSE: Duration = Duration::from_secs(60);

#[derive(Args, Clone)]
pub struct Sync {
    #[arg(long)]
    config: PathBuf,
    #[arg(long)]
    database: PathBuf,
    /// Run one live synchronization cycle, including eligible GitHub pushes, then exit.
    #[arg(long)]
    once: bool,
}

impl Sync {
    pub fn run(&self) -> Result<(), Box<dyn Error>> {
        let mirrors: Vec<ManagedMirror> = crate::managed_worker::read_json(&self.config)?;
        let store = Store::open(&self.database)?;
        sync::configure_managed(&store, &mirrors)?;
        loop {
            let result = sync::tick_managed(&store, &mirrors);
            if self.once {
                result?;
                println!("{}", serde_json::json!({"checked_projects":mirrors.len()}));
                return Ok(());
            }
            if result.is_err() {
                eprintln!("some source mirrors need reconciliation; continuing other repositories");
            }
            std::thread::sleep(CYCLE_PAUSE);
        }
    }
}

/// Record a renamed or transferred GitHub repository for one mirrored project.
/// Run it while synchronization is stopped, before its config names the new one.
#[derive(Args, Clone)]
pub struct Migrate {
    #[arg(long)]
    database: PathBuf,
    #[arg(long)]
    tenant: String,
    #[arg(long)]
    project: String,
    /// The repository recorded now, as `owner/name`.
    #[arg(long)]
    from: String,
    /// The repository to record, as `owner/name`.
    #[arg(long)]
    to: String,
}

impl Migrate {
    pub fn run(&self) -> Result<(), Box<dyn Error>> {
        let store = Store::open(&self.database)?;
        sync::migrate_identity(&store, &self.tenant, &self.project, &self.from, &self.to)?;
        println!(
            "{}",
            serde_json::json!({"tenant_id":self.tenant,"project_id":self.project,"github_repository":self.to})
        );
        Ok(())
    }
}
