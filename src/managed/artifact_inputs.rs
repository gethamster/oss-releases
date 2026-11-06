//! Frozen successful-build references, resolved within the assembling tenant.
use super::{Artifact, MAX_ARTIFACT_BYTES, Outcome, State};
use crate::store::Store;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    path::{Component, Path},
};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
/// Exact retained outputs and their immutable controller receipt.
pub struct ArtifactInput {
    pub project_id: String,
    pub build_id: String,
    pub receipt_sha256: String,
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
            || !digest(&input.receipt_sha256)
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
            if self.preparation_artifacts_retired(&input.build_id)? {
                return Err("dependency cache artifacts have been retired".into());
            }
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
            if hex::encode(sha2::Sha256::digest(artifact_input_receipt(
                &build, &receipt,
            )?)) != input.receipt_sha256
            {
                return Err("artifact input receipt differs from the retained result".into());
            }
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

/// Canonical receipt bytes used by the controller and frozen input declaration.
pub fn artifact_input_receipt(
    build: &super::Build,
    result: &super::Receipt,
) -> Result<Vec<u8>, Box<dyn Error>> {
    fn ordered(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(entries) => {
                let entries: BTreeMap<_, _> = entries
                    .into_iter()
                    .map(|(key, value)| (key, ordered(value)))
                    .collect();
                serde_json::Value::Object(entries.into_iter().collect())
            }
            serde_json::Value::Array(entries) => {
                serde_json::Value::Array(entries.into_iter().map(ordered).collect())
            }
            value => value,
        }
    }
    Ok(serde_json::to_vec(&ordered(
        serde_json::json!({"build": build, "result": result}),
    ))?)
}

pub(super) fn stage(
    build: &super::Build,
    directory: &Path,
) -> Result<tempfile::TempDir, Box<dyn Error>> {
    use std::{
        fs,
        io::{Read, Write},
    };
    build.configuration.validate(&build.source)?;
    let root = directory.canonicalize()?;
    let staged = tempfile::tempdir()?;
    for (name, input) in &build.configuration.artifact_inputs {
        let receipt_path = root.join(name).join("receipt.json");
        if receipt_path.canonicalize()? != receipt_path
            || !fs::symlink_metadata(&receipt_path)?.is_file()
        {
            return Err("artifact receipt is not a regular input file".into());
        }
        let mut bytes = Vec::new();
        fs::File::open(&receipt_path)?
            .take(8 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 8 * 1024 * 1024
            || hex::encode(sha2::Sha256::digest(&bytes)) != input.receipt_sha256
        {
            return Err("artifact receipt differs from its frozen digest".into());
        }
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        let owner: super::Build =
            serde_json::from_value(value.get("build").ok_or("missing input build")?.clone())?;
        let receipt: super::Receipt =
            serde_json::from_value(value.get("result").ok_or("missing input result")?.clone())?;
        if owner.id != input.build_id
            || owner.source.project_id != input.project_id
            || owner.source.tenant_id != build.source.tenant_id
            || owner.state != State::Succeeded
        {
            return Err("artifact receipt belongs to another build or tenant".into());
        }
        receipt.outcome.validate(&owner)?;
        let Outcome::Succeeded { artifacts, .. } = &receipt.outcome else {
            return Err("artifact input did not succeed".into());
        };
        if input.artifacts.iter().any(|item| !artifacts.contains(item)) {
            return Err("artifact input differs from its receipt".into());
        }
        let destination = staged.path().join(name);
        fs::create_dir(&destination)?;
        fs::write(destination.join("receipt.json"), &bytes)?;
        for artifact in &input.artifacts {
            let source = root.join(name).join("artifacts").join(&artifact.name);
            if source.canonicalize()? != source
                || !fs::symlink_metadata(&source)?.is_file()
                || fs::metadata(&source)?.len() != artifact.size
            {
                return Err("artifact input is linked or has the wrong size".into());
            }
            let target = destination.join("artifacts").join(&artifact.name);
            fs::create_dir_all(target.parent().ok_or("missing artifact parent")?)?;
            let mut incoming = fs::File::open(source)?;
            let mut outgoing = fs::File::create(target)?;
            let mut hash = sha2::Sha256::new();
            let mut total = 0u64;
            let mut buffer = [0; 65_536];
            loop {
                let count = incoming.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                total = total
                    .checked_add(count as u64)
                    .ok_or("artifact length overflow")?;
                if total > artifact.size {
                    return Err("artifact input grew during staging".into());
                }
                hash.update(&buffer[..count]);
                outgoing.write_all(&buffer[..count])?;
            }
            if total != artifact.size || hex::encode(hash.finalize()) != artifact.sha256 {
                return Err("artifact input bytes differ from their frozen digest".into());
            }
        }
    }
    Ok(staged)
}
