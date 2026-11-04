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
