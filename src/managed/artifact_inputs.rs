//! Frozen successful-build references, resolved within the assembling tenant.
use super::{Artifact, MAX_ARTIFACT_BYTES, Outcome, State};
use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    path::{Component, Path},
};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ArtifactInput {
    pub project_id: String,
    pub build_id: String,
    pub artifacts: Vec<Artifact>,
}

pub(super) fn validate(inputs: &BTreeMap<String, ArtifactInput>) -> Result<(), Box<dyn Error>> {
    let digest = |s: &str| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    if inputs.len() > 16 {
        return Err("too many artifact inputs".into());
    }
    let mut total = 0u64;
    for (name, input) in inputs {
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || input.project_id.is_empty()
            || input.project_id.len() > 256
            || input.project_id.chars().any(char::is_control)
            || !digest(&input.build_id)
            || input.artifacts.is_empty()
            || input.artifacts.len() > 1024
        {
            return Err("invalid retained artifact input".into());
        }
        let mut names = BTreeSet::new();
        for artifact in &input.artifacts {
            total = total
                .checked_add(artifact.size)
                .ok_or("artifact input size overflow")?;
            if artifact.name.is_empty()
                || artifact.name.len() > 1024
                || artifact.name.chars().any(char::is_control)
                || !Path::new(&artifact.name)
                    .components()
                    .all(|p| matches!(p, Component::Normal(_)))
                || !names.insert(&artifact.name)
                || !digest(&artifact.sha256)
                || total > MAX_ARTIFACT_BYTES
            {
                return Err("invalid, duplicate, or oversized retained artifact".into());
            }
        }
    }
    Ok(())
}

impl Store {
    /// A reference never grants access outside the assembling tenant, or to unfinished output.
    pub fn validate_artifact_inputs(
        &self,
        tenant: &str,
        inputs: &BTreeMap<String, ArtifactInput>,
    ) -> Result<(), Box<dyn Error>> {
        validate(inputs)?;
        for input in inputs.values() {
            let build = self
                .find_build(tenant, &input.project_id, &input.build_id)?
                .ok_or("artifact input build is outside this tenant or missing")?;
            let receipt = self
                .build_result(tenant, &input.project_id, &input.build_id)?
                .ok_or("artifact input has no completed receipt")?;
            if build.state != State::Succeeded {
                return Err("artifact input build did not succeed".into());
            }
            receipt.outcome.validate(&build)?;
            let Outcome::Succeeded { artifacts, .. } = receipt.outcome else {
                return Err("artifact input build failed".into());
            };
            if input.artifacts.iter().any(|item| !artifacts.contains(item)) {
                return Err("artifact input differs from the retained output".into());
            }
        }
        Ok(())
    }
}
