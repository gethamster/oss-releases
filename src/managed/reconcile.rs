use super::{Build, Configuration, Mode};
use crate::{source::Source, store::Store};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    fs,
    io::Read,
    path::{Component, Path},
};

/// Authorized project settings; recipe identity is resolved from merged source.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub source: Source,
    #[serde(default)]
    pub mode: Mode,
    pub revision: u64,
    pub recipe: String,
    pub platform: String,
    pub required_checks: Vec<String>,
}

impl Project {
    /// Reconcile authoritative source readback. Webhooks are only wake-up hints;
    /// repeating this operation after restart retains the same build identity.
    pub fn reconcile(&self, store: &Store) -> Result<Option<Build>, Box<dyn Error>> {
        if self.mode == Mode::Disabled {
            return Ok(None);
        }
        if self.recipe.is_empty()
            || self.recipe.len() > 1024
            || self.recipe.chars().any(char::is_control)
            || !Path::new(&self.recipe)
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err("recipe must be a relative source-controlled file".into());
        }
        let snapshot = self.source.observe()?;
        let root = snapshot.path().canonicalize()?;
        let path = snapshot.path().join(&self.recipe).canonicalize()?;
        if !path.starts_with(&root)
            || !path.is_file()
            || path
                .strip_prefix(&root)?
                .components()
                .any(|part| part.as_os_str() == ".git")
        {
            return Err("recipe escapes the observed source".into());
        }
        let mut bytes = Vec::new();
        fs::File::open(path)?.take(65_537).read_to_end(&mut bytes)?;
        if bytes.len() > 65_536 {
            return Err("recipe exceeds size limit".into());
        }
        let configuration = Configuration {
            mode: self.mode.clone(),
            revision: self.revision,
            repository_id: self.source.repository_id.clone(),
            branch: self.source.branch.clone(),
            recipe: self.recipe.clone(),
            recipe_sha256: hex::encode(Sha256::digest(bytes)),
            platform: self.platform.clone(),
            required_checks: self.required_checks.clone(),
        };
        configuration.validate(&snapshot.revision)?;
        let id = store.record_source(&snapshot.revision)?;
        Ok(Some(store.enqueue_build(
            &self.source.tenant_id,
            &self.source.project_id,
            &id,
            configuration,
        )?))
    }
}
