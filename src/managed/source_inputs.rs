//! Verify and stage credential-free source bundles before invoking a recipe.
use super::Build;
use crate::source::{MAX_SOURCE_BYTES, Provider, Source};
use std::{error::Error, fs, path::Path};

pub(super) fn stage(build: &Build, inputs: &Path) -> Result<tempfile::TempDir, Box<dyn Error>> {
    build.configuration.validate(&build.source)?;
    if build.configuration.source_inputs.is_empty() {
        return Err("this build declares no source inputs".into());
    }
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
        let source = Source {
            provider: Provider::OurGit,
            tenant_id: revision.tenant_id.clone(),
            project_id: revision.project_id.clone(),
            repository_id: revision.repository_id.clone(),
            remote: target.to_str().ok_or("invalid source input path")?.into(),
            branch: revision
                .branch_ref
                .strip_prefix("refs/heads/")
                .ok_or("invalid source input branch")?
                .into(),
            credential_env: None,
            credential_broker: None,
        };
        source.checkout(revision)?;
    }
    Ok(staged)
}
