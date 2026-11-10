//! Secret values belong to the credential owner, never the durable build record.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, error::Error};

/// A frozen, opaque reference to one project secret version.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SecretBinding {
    pub id: String,
    pub revision: u64,
}

/// Values and references available to one explicitly authorized release phase.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Bindings {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variables: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, SecretBinding>,
}
impl Bindings {
    pub(super) fn validate(&self) -> Result<(), Box<dyn Error>> {
        super::validate_variables("", &self.variables)?;
        validate(&self.variables, &self.secrets)
    }
}

pub(super) fn validate(
    variables: &BTreeMap<String, String>,
    secrets: &BTreeMap<String, SecretBinding>,
) -> Result<(), Box<dyn Error>> {
    if secrets.len() > 64 || variables.keys().any(|name| secrets.contains_key(name)) {
        return Err("build secret names must be distinct from variables (maximum 64)".into());
    }
    // Reuse the same name contract without admitting values into this record.
    super::validate_variables(
        "",
        &secrets
            .keys()
            .map(|name| (name.clone(), String::new()))
            .collect(),
    )?;
    if secrets
        .values()
        .any(|binding| uuid::Uuid::parse_str(&binding.id).is_err() || binding.revision == 0)
    {
        return Err("build secrets require an opaque ID and positive revision".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindings_are_versioned_references_and_cannot_shadow_variables() {
        let binding = SecretBinding {
            id: uuid::Uuid::new_v4().to_string(),
            revision: 1,
        };
        let mut secrets = BTreeMap::from([("BUILD_TOKEN".into(), binding)]);
        assert!(validate(&BTreeMap::new(), &secrets).is_ok());
        assert!(
            validate(
                &BTreeMap::from([("BUILD_TOKEN".into(), "value".into())]),
                &secrets
            )
            .is_err()
        );
        let first = serde_json::to_string(&secrets).unwrap();
        secrets.get_mut("BUILD_TOKEN").unwrap().revision = 2;
        assert_ne!(first, serde_json::to_string(&secrets).unwrap());
        secrets.get_mut("BUILD_TOKEN").unwrap().revision = 0;
        assert!(validate(&BTreeMap::new(), &secrets).is_err());
        // A request cannot carry a value; a stored binding that names a field
        // from a newer binary is read without it.
        let extra = serde_json::json!({"id":"opaque","revision":1,"value":"forbidden"});
        assert!(crate::managed::strict::<SecretBinding>(extra.clone()).is_err());
        let stored: SecretBinding = serde_json::from_value(extra).unwrap();
        assert_eq!(
            serde_json::to_string(&stored).unwrap(),
            r#"{"id":"opaque","revision":1}"#
        );
    }
}
