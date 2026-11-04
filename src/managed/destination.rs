//! Operator-selected destinations share durable publication evidence.
use super::{
    ArtifactStore, GithubDestination, GithubPublisher, Publication, S3Destination, S3Publisher,
};
use crate::store::Store;
use serde::Deserialize;
use std::error::Error;

/// Each destination shape is explicit and rejects unknown fields. Existing S3
/// configuration remains valid when an installation adds GitHub publication.
#[derive(Deserialize)]
#[serde(untagged)]
pub enum Destination {
    S3(S3Destination),
    Github(GithubDestination),
}

pub enum Publisher {
    S3(S3Publisher),
    Github(GithubPublisher),
}

impl Destination {
    pub fn connect(&self) -> Result<Publisher, Box<dyn Error>> {
        match self {
            Self::S3(destination) => Ok(Publisher::S3(destination.connect()?)),
            Self::Github(destination) => Ok(Publisher::Github(destination.connect()?)),
        }
    }
}

impl Publisher {
    pub fn destination_id(&self) -> &str {
        match self {
            Self::S3(publisher) => publisher.destination_id(),
            Self::Github(publisher) => publisher.destination_id(),
        }
    }

    pub async fn publish_build(
        &self,
        store: &Store,
        spool: &ArtifactStore,
        tenant: &str,
        project: &str,
        build: &str,
    ) -> Result<Publication, Box<dyn Error>> {
        match self {
            Self::S3(publisher) => {
                publisher
                    .publish_build(store, spool, tenant, project, build)
                    .await
            }
            Self::Github(publisher) => {
                publisher
                    .publish_build(store, spool, tenant, project, build)
                    .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destinations_preserve_s3_configuration_and_reject_mixed_credentials() {
        let s3 = serde_json::json!({"endpoint":"https://s3.example.com", "bucket":"artifacts", "region":"auto", "access_key_env":"S3_KEY", "secret_key_env":"S3_SECRET"});
        assert!(matches!(
            serde_json::from_value::<Destination>(s3).unwrap(),
            Destination::S3(_)
        ));
        let github = serde_json::json!({"repository":"owner/repo", "release_id":12, "token_env":"GITHUB_TOKEN"});
        assert!(matches!(
            serde_json::from_value::<Destination>(github.clone()).unwrap(),
            Destination::Github(_)
        ));
        let mut mixed = github;
        mixed["secret_key_env"] = "S3_SECRET".into();
        assert!(serde_json::from_value::<Destination>(mixed).is_err());
    }
}
