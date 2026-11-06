//! Verify and stage credential-free source bundles before invoking a recipe.
use super::Build;
use crate::source::{MAX_SOURCE_BYTES, Snapshot};
use std::{error::Error, fs, path::Path};

pub(super) fn stage(build: &Build, inputs: &Path) -> Result<tempfile::TempDir, Box<dyn Error>> {
    build.configuration.validate(&build.source)?;
    let root = inputs.canonicalize()?;
    let staged = tempfile::tempdir()?;
    let mut size = 0u64;
    for (name, revision) in std::iter::once(("source", &build.source)).chain(
        build
            .configuration
            .source_inputs
            .iter()
            .map(|(name, revision)| (name.as_str(), revision)),
    ) {
        let path = root.join(format!("{name}.bundle"));
        let metadata = fs::symlink_metadata(&path)?;
        size = size
            .checked_add(metadata.len())
            .ok_or("source input size overflow")?;
        if !metadata.is_file() || size > MAX_SOURCE_BYTES {
            return Err("source inputs exceed their allowance or contain a link".into());
        }
        let target = staged.path().join(format!("{name}.bundle"));
        fs::copy(path, &target)?;
        Snapshot::from_bundle(revision.clone(), &target)?;
        if build.configuration.preparation.is_some() {
            fs::write(
                staged.path().join(format!("{name}.json")),
                serde_json::to_vec(revision)?,
            )?;
        }
    }
    Ok(staged)
}
