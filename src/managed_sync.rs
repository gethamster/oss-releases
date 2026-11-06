//! Operator-only source synchronization, independent of deployment targets.
use clap::Args;
use releases::{
    store::Store,
    sync::{self, ManagedMirror},
};
use std::{error::Error, path::PathBuf, time::Duration};

#[derive(Args, Clone)]
pub struct Sync {
    #[arg(long)]
    config: PathBuf,
    #[arg(long)]
    database: PathBuf,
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
            std::thread::sleep(Duration::from_secs(10));
        }
    }
}
