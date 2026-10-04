//! Verified native archives and owned local processes. No build or shell execution.
mod archive;
mod launch;
pub use launch::execute;
mod preview;
mod process;
pub use archive::{artifact, verify};
pub use preview::preview;
pub use process::{deploy, stop};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeProcessConfig {
    #[serde(default)]
    pub launcher: Option<PathBuf>,
    pub store_root: PathBuf,
    pub runtime_root: PathBuf,
    pub port: u16,
    pub preview_port: u16,
    pub health_path: String,
    #[serde(default)]
    pub runtime_env: BTreeMap<String, String>,
}
impl NativeProcessConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.launcher.as_ref().is_some_and(|p| !p.is_absolute())
            || !self.store_root.is_absolute()
            || !self.runtime_root.is_absolute()
            || self.port == 0
            || self.preview_port == 0
            || self.port == self.preview_port
            || !self.health_path.starts_with('/')
            || self.health_path.contains(['?', '#', '\n', '\r'])
            || self.store_root.starts_with(&self.runtime_root)
            || self.runtime_root.starts_with(&self.store_root)
            || [&self.store_root, &self.runtime_root].iter().any(|p| {
                p.components().any(|c| {
                    matches!(
                        c,
                        std::path::Component::ParentDir | std::path::Component::CurDir
                    )
                })
            })
            || self.runtime_env.iter().any(|(k, v)| {
                !crate::config::application_env_key(k)
                    || v.is_empty()
                    || !v
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            })
        {
            return Err("invalid native process target".into());
        }
        Ok(())
    }
}
