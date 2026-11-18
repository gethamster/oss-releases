use super::Build;
use crate::source::Snapshot;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    path::{Component, Path},
};

/// A source-controlled Dagger module with named checks and a directory result.
/// Each function takes a `platform` argument; the build returns a Directory.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DaggerRecipe {
    schema_version: u32,
    module: String,
    build: String,
    checks: BTreeMap<String, String>,
    /// Complete source files and directory trees that affect this component.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) source_paths: Vec<String>,
    #[serde(default)]
    variables_argument: Option<String>,
    #[serde(default)]
    source_argument: Option<String>,
    #[serde(default)]
    inputs_argument: Option<String>,
    /// Other repositories this source builds against, each with the file that
    /// holds its commit. Releases resolves them at the build's own commit.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    source_inputs: BTreeMap<String, super::DeclaredInput>,
    #[serde(default)]
    artifact_inputs_argument: Option<String>,
    #[serde(default)]
    secret_arguments: BTreeMap<String, String>,
    #[serde(default)]
    secret_versions_argument: Option<String>,
    #[serde(default)]
    publication: Option<StepRecipe>,
    #[serde(default)]
    deployment: Option<StepRecipe>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StepRecipe {
    pub function: String,
    #[serde(default)]
    pub variables_argument: Option<String>,
    #[serde(default)]
    pub secret_arguments: BTreeMap<String, String>,
    #[serde(default)]
    pub secret_versions_argument: Option<String>,
}
impl StepRecipe {
    fn validate(&self) -> Result<(), Box<dyn Error>> {
        let name = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s.as_bytes()[0].is_ascii_lowercase()
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        let arguments = self
            .variables_argument
            .iter()
            .chain(self.secret_arguments.values())
            .chain(self.secret_versions_argument.iter())
            .collect::<Vec<_>>();
        if !name(&self.function)
            || arguments.iter().any(|arg| {
                !name(arg)
                    || ["platform", "source", "artifacts", "execution"].contains(&arg.as_str())
            })
            || arguments.iter().copied().collect::<BTreeSet<_>>().len() != arguments.len()
            || (!self.secret_arguments.is_empty() && self.secret_versions_argument.is_none())
        {
            return Err("invalid post-build function or arguments".into());
        }
        Ok(())
    }
}

impl DaggerRecipe {
    pub(super) fn preparation(build: &Build) -> Result<Self, Box<dyn Error>> {
        build.configuration.validate(&build.source)?;
        let mut recipe: Self = serde_json::from_value(serde_json::json!({
            "schema_version":1,"module":".","build":"build","checks":{"dependencies":"verify"}
        }))?;
        if !build.configuration.source_inputs.is_empty() {
            recipe.inputs_argument = Some("source-inputs".into());
        }
        Ok(recipe)
    }

    pub fn load(snapshot: &Snapshot, build: &Build) -> Result<Self, Box<dyn Error>> {
        if snapshot.revision != build.source {
            return Err("worker source differs from queued build".into());
        }
        build.configuration.validate(&snapshot.revision)?;
        let bytes = snapshot.source_file(&build.configuration.recipe)?;
        if hex::encode(Sha256::digest(&bytes)) != build.configuration.recipe_sha256 {
            return Err("worker recipe differs from queued build".into());
        }
        let recipe: Self = serde_json::from_slice(&bytes)?;
        recipe.validate(&build.configuration.required_checks)?;
        if !build.configuration.variables.is_empty() && recipe.variables_argument.is_none() {
            return Err(
                "recipe must declare variables_argument to receive configured build variables"
                    .into(),
            );
        }
        if recipe.secret_arguments.keys().collect::<BTreeSet<_>>()
            != build.configuration.secrets.keys().collect::<BTreeSet<_>>()
        {
            return Err("recipe secret arguments differ from configured build bindings".into());
        }
        for phase in [super::Phase::Publication, super::Phase::Deployment] {
            if let Some(bindings) = phase.bindings(build) {
                let step = recipe
                    .step(phase)
                    .ok_or("recipe does not declare the configured post-build step")?;
                if step.secret_arguments.keys().ne(bindings.secrets.keys())
                    || (!bindings.variables.is_empty() && step.variables_argument.is_none())
                {
                    return Err(
                        "post-build recipe arguments differ from configured bindings".into(),
                    );
                }
            }
        }
        if !build.configuration.source_inputs.is_empty() && recipe.inputs_argument.is_none() {
            return Err("recipe must declare inputs_argument for configured source inputs".into());
        }
        if !recipe
            .source_inputs
            .keys()
            .eq(build.configuration.declared_source_inputs.iter())
        {
            return Err("recipe source inputs differ from the queued build".into());
        }
        if !build.configuration.artifact_inputs.is_empty()
            && recipe.artifact_inputs_argument.is_none()
        {
            return Err("recipe must declare artifact_inputs_argument for retained inputs".into());
        }
        let root = snapshot.path().canonicalize()?;
        let module = snapshot.path().join(&recipe.module).canonicalize()?;
        if !module.starts_with(&root)
            || !module.is_dir()
            || module
                .strip_prefix(&root)?
                .components()
                .any(|part| part.as_os_str() == ".git")
        {
            return Err("Dagger module escapes the checked-out source".into());
        }
        Ok(recipe)
    }

    fn validate(&self, required: &[String]) -> Result<(), Box<dyn Error>> {
        let function = |name: &str| {
            !name.is_empty()
                && name.len() <= 128
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && name.as_bytes()[0].is_ascii_lowercase()
        };
        for step in self.publication.iter().chain(self.deployment.iter()) {
            step.validate()?;
        }
        super::declared_inputs::validate(&self.source_inputs)?;
        if !self.source_inputs.is_empty() && self.inputs_argument.is_none() {
            return Err("recipe must declare inputs_argument for its source inputs".into());
        }
        if let Some(argument) = &self.inputs_argument
            && (!function(argument)
                || ["platform", "source"].contains(&argument.as_str())
                || Some(argument) == self.variables_argument.as_ref()
                || Some(argument) == self.source_argument.as_ref()
                || Some(argument) == self.secret_versions_argument.as_ref()
                || self
                    .secret_arguments
                    .values()
                    .any(|other| other == argument))
        {
            return Err("invalid source inputs argument".into());
        }
        if let Some(argument) = &self.artifact_inputs_argument
            && (!function(argument)
                || ["platform", "source"].contains(&argument.as_str())
                || Some(argument) == self.inputs_argument.as_ref()
                || Some(argument) == self.variables_argument.as_ref()
                || Some(argument) == self.source_argument.as_ref()
                || Some(argument) == self.secret_versions_argument.as_ref()
                || self
                    .secret_arguments
                    .values()
                    .any(|other| other == argument))
        {
            return Err("invalid artifact inputs argument".into());
        }
        let expected: BTreeSet<_> = required.iter().collect();
        if self.schema_version != 1
            || self.source_argument.as_ref().is_some_and(|arg| {
                !function(arg)
                    || ["platform", "source"].contains(&arg.as_str())
                    || Some(arg) == self.variables_argument.as_ref()
                    || Some(arg) == self.secret_versions_argument.as_ref()
                    || self.secret_arguments.values().any(|other| other == arg)
            })
            || self.variables_argument.as_ref().is_some_and(|argument| {
                !function(argument) || ["platform", "source"].contains(&argument.as_str())
            })
            || self.secret_arguments.values().any(|arg| {
                !function(arg)
                    || ["source", "platform"].contains(&arg.as_str())
                    || Some(arg) == self.variables_argument.as_ref()
            })
            || self
                .secret_arguments
                .values()
                .collect::<BTreeSet<_>>()
                .len()
                != self.secret_arguments.len()
            || (!self.secret_arguments.is_empty() && self.secret_versions_argument.is_none())
            || self.secret_versions_argument.as_ref().is_some_and(|arg| {
                !function(arg)
                    || ["source", "platform"].contains(&arg.as_str())
                    || Some(arg) == self.variables_argument.as_ref()
                    || self.secret_arguments.values().any(|other| other == arg)
            })
            || !function(&self.build)
            || self.module.is_empty()
            || self.module.len() > 1024
            || !Path::new(&self.module)
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
            || !expected.is_subset(&self.checks.keys().collect::<BTreeSet<_>>())
            || expected.len() != required.len()
            || self.checks.values().any(|name| !function(name))
        {
            return Err("invalid Dagger recipe or required-check mapping".into());
        }
        Ok(())
    }

    pub fn variables_argument(&self) -> Option<&str> {
        self.variables_argument.as_deref()
    }

    pub fn inputs_argument(&self) -> Option<&str> {
        self.inputs_argument.as_deref()
    }

    pub fn artifact_inputs_argument(&self) -> Option<&str> {
        self.artifact_inputs_argument.as_deref()
    }

    pub fn source_argument(&self) -> Option<&str> {
        self.source_argument.as_deref()
    }

    pub fn secret_arguments(&self) -> &BTreeMap<String, String> {
        &self.secret_arguments
    }
    pub fn secret_versions_argument(&self) -> Option<&str> {
        self.secret_versions_argument.as_deref()
    }

    pub fn step(&self, phase: super::Phase) -> Option<&StepRecipe> {
        match phase {
            super::Phase::Publication => self.publication.as_ref(),
            super::Phase::Deployment => self.deployment.as_ref(),
        }
    }

    pub fn module(&self) -> &str {
        &self.module
    }
    pub fn build_function(&self) -> &str {
        &self.build
    }
    pub fn checks(&self) -> &BTreeMap<String, String> {
        &self.checks
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recipes_map_exact_required_checks_without_shell_commands_or_escaping_paths() {
        let mut recipe: DaggerRecipe = serde_json::from_str(
            r#"{"schema_version":1,"module":".","build":"build","checks":{"unit":"test"}}"#,
        )
        .unwrap();
        assert!(recipe.validate(&["unit".into()]).is_ok());
        assert!(recipe.validate(&["integration".into()]).is_err());
        assert!(recipe.validate(&["unit".into(), "unit".into()]).is_err());
        recipe.variables_argument = Some("platform".into());
        assert!(recipe.validate(&["unit".into()]).is_err());
        recipe.variables_argument = Some("variables".into());
        assert!(recipe.validate(&["unit".into()]).is_ok());
        recipe.source_argument = Some("variables".into());
        assert!(recipe.validate(&["unit".into()]).is_err());
        recipe.source_argument = Some("source".into());
        assert!(recipe.validate(&["unit".into()]).is_err());
        recipe.source_argument = Some("source-identity".into());
        assert!(recipe.validate(&["unit".into()]).is_ok());
        // Declared source inputs reach the build through the inputs argument.
        let declared: DaggerRecipe = serde_json::from_str(
            r#"{"schema_version":1,"module":".","build":"build","checks":{"unit":"test"},
                "source_inputs":{"sdk":{"repository":"https://code.example.test/team/sdk.git","lock":"Cargo.lock"}}}"#,
        )
        .unwrap();
        assert!(declared.validate(&["unit".into()]).is_err());
        let declared = DaggerRecipe {
            inputs_argument: Some("source-inputs".into()),
            ..declared
        };
        assert!(declared.validate(&["unit".into()]).is_ok());
        recipe.module = "../outside".into();
        assert!(recipe.validate(&["unit".into()]).is_err());
        recipe.module = ".".into();
        recipe.build = "build; upload-secret".into();
        assert!(recipe.validate(&["unit".into()]).is_err());
    }
}
