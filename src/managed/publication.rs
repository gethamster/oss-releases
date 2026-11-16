use super::{Artifact, ArtifactStore, Outcome, Publication, PublicationState};
use crate::store::Store;
use futures_util::StreamExt;
use object_store::{
    ClientOptions, ObjectMeta, ObjectStore,
    aws::{AmazonS3, AmazonS3Builder, AwsAuthorizer, S3ConditionalPut},
    multipart::MultipartStore,
    path::Path,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::error::Error;

/// Authorized destination metadata. Credential values stay in the publisher's
/// environment; recipes and build sandboxes never receive them.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct S3Destination {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    #[serde(default)]
    pub prefix: String,
    pub access_key_env: String,
    pub secret_key_env: String,
}

pub struct S3Publisher {
    store: AmazonS3,
    id: String,
    prefix: String,
    endpoint: url::Url,
    region: String,
    client: reqwest::Client,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PublishedArtifact {
    pub destination_id: String,
    pub key: String,
    pub sha256: String,
    pub size: u64,
    pub etag: String,
    pub version: Option<String>,
}

impl S3Destination {
    pub fn connect(&self) -> Result<S3Publisher, Box<dyn Error>> {
        let endpoint = url::Url::parse(&self.endpoint)?;
        let local = endpoint.scheme() == "http"
            && matches!(
                endpoint.host_str(),
                Some("127.0.0.1" | "localhost" | "[::1]")
            );
        if (!local && endpoint.scheme() != "https")
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || endpoint.path() != "/"
            || self.bucket.is_empty()
            || self.bucket.len() > 63
            || !self
                .bucket
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.".contains(&b))
            || self.region.is_empty()
            || self.region.len() > 64
            || !self
                .region
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || (!self.prefix.is_empty()
                && self.prefix.split('/').any(|part| {
                    part.is_empty()
                        || part == "."
                        || part == ".."
                        || !part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                }))
        {
            return Err("invalid S3 destination".into());
        }
        let credential = |name: &str| -> Result<String, Box<dyn Error>> {
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            {
                return Err("invalid destination credential reference".into());
            }
            std::env::var(name)
                .ok()
                .filter(|v| !v.is_empty())
                .ok_or_else(|| "destination credential unavailable".into())
        };
        let store = AmazonS3Builder::new()
            .with_endpoint(endpoint.as_str())
            .with_bucket_name(&self.bucket)
            .with_region(&self.region)
            .with_virtual_hosted_style_request(false)
            .with_conditional_put(S3ConditionalPut::ETagMatch)
            .with_client_options(
                ClientOptions::new().with_timeout(std::time::Duration::from_secs(300)),
            )
            .with_allow_http(local)
            .with_access_key_id(credential(&self.access_key_env)?)
            .with_secret_access_key(credential(&self.secret_key_env)?)
            .build()
            .map_err(|_| "cannot configure S3 publisher")?;
        let id = hex::encode(Sha256::digest(serde_json::to_vec(&(
            endpoint.as_str(),
            &self.bucket,
            &self.region,
            &self.prefix,
        ))?));
        Ok(S3Publisher {
            store,
            id,
            prefix: self.prefix.clone(),
            endpoint: endpoint.join(&format!("{}/", self.bucket))?,
            region: self.region.clone(),
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(300))
                .build()?,
        })
    }
}

impl S3Publisher {
    pub async fn upload_url(&self, key: &str) -> Result<String, Box<dyn Error>> {
        use object_store::signer::Signer;
        Ok(self
            .store
            .signed_url(
                reqwest::Method::PUT,
                &Path::from(key),
                std::time::Duration::from_secs(3600),
            )
            .await?
            .to_string())
    }

    pub async fn download_url(&self, key: &str) -> Result<String, Box<dyn Error>> {
        use object_store::signer::Signer;
        Ok(self
            .store
            .signed_url(
                reqwest::Method::GET,
                &Path::from(key),
                std::time::Duration::from_secs(3600),
            )
            .await?
            .to_string())
    }

    pub async fn retain_upload(
        &self,
        key: &str,
        tenant: &str,
        project: &str,
        artifact: &Artifact,
        spool: &ArtifactStore,
    ) -> Result<(), Box<dyn Error>> {
        let result = self.store.get(&Path::from(key)).await?;
        if result.meta.size as u64 != artifact.size {
            return Err("uploaded artifact size differs".into());
        }
        let mut file = tempfile::tempfile()?;
        let mut stream = result.into_stream();
        let mut size = 0u64;
        while let Some(chunk) = stream.next().await {
            use std::io::Write;
            let chunk = chunk?;
            size += chunk.len() as u64;
            if size > artifact.size {
                return Err("uploaded artifact exceeds declared size".into());
            }
            file.write_all(&chunk)?;
        }
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(0))?;
        spool.retain(tenant, project, artifact, file)?;
        Ok(())
    }

    pub fn destination_id(&self) -> &str {
        &self.id
    }

    /// Resume publication of a successful build. Destination retries never
    /// invoke the build runner and cannot replace a successful build outcome.
    pub async fn publish_build(
        &self,
        store: &Store,
        spool: &ArtifactStore,
        tenant: &str,
        project: &str,
        build_id: &str,
    ) -> Result<Publication, Box<dyn Error>> {
        let operation = store.begin_publication(tenant, project, build_id, &self.id)?;
        if operation.state == PublicationState::Succeeded {
            return Ok(operation);
        }
        let receipt = store
            .build_result(tenant, project, build_id)?
            .ok_or("build evidence missing")?;
        let Outcome::Succeeded { artifacts, .. } = receipt.outcome else {
            return Err("build did not succeed".into());
        };
        let mut published = Vec::new();
        for artifact in artifacts {
            match self.publish(tenant, project, &artifact, spool).await {
                Ok(result) => published.push(result),
                Err(error) => {
                    store.fail_publication(
                        tenant,
                        project,
                        &operation.id,
                        "artifact_upload_failed",
                    )?;
                    return Err(error);
                }
            }
        }
        store.complete_publication(tenant, project, &operation.id, published)
    }

    /// Publish a bounded file with an atomic create precondition. Reconciliation
    /// reads and hashes committed bytes before accepting any existing object.
    pub async fn publish(
        &self,
        tenant: &str,
        project: &str,
        artifact: &Artifact,
        spool: &ArtifactStore,
    ) -> Result<PublishedArtifact, Box<dyn Error>> {
        let file = spool.verify(tenant, project, artifact)?;
        // All upload paths preserve atomic create-only publication.
        if artifact.size > crate::managed::MAX_ARTIFACT_BYTES {
            return Err("artifact exceeds managed output limit".into());
        }
        let scope = hex::encode(Sha256::digest(serde_json::to_vec(&(tenant, project))?));
        let key = format!("{scope}/{}", artifact.sha256);
        let key = if self.prefix.is_empty() {
            key
        } else {
            format!("{}/{key}", self.prefix)
        };
        let path = Path::from(key.as_str());
        match self.store.get(&path).await {
            Ok(result) => return self.verified(key, artifact, result).await,
            Err(object_store::Error::NotFound { .. }) => (),
            Err(_) => return Err("cannot inspect S3 artifact".into()),
        }
        if artifact.size > 16 * 1024 * 1024 {
            self.multipart(&path, &file, artifact).await?;
        } else {
            // Stream fixed-size buffers; the source is already verified and the
            // conditional write remains atomic even after an uncertain response.
            let input = tokio::fs::File::open(file).await?;
            let stream = futures_util::stream::try_unfold(input, |mut input| async move {
                use tokio::io::AsyncReadExt;
                let mut buffer = vec![0; 64 * 1024];
                let count = input.read(&mut buffer).await?;
                if count == 0 {
                    Ok::<_, std::io::Error>(None)
                } else {
                    buffer.truncate(count);
                    Ok(Some((buffer, input)))
                }
            });
            let mut request = self
                .client
                .put(self.endpoint.join(&key)?)
                .header(reqwest::header::CONTENT_LENGTH, artifact.size)
                .header(reqwest::header::IF_NONE_MATCH, "*")
                .body(reqwest::Body::wrap_stream(stream))
                .build()?;
            let credential = self
                .store
                .credentials()
                .get_credential()
                .await
                .map_err(|_| "S3 publication credentials unavailable")?;
            AwsAuthorizer::new(&credential, "s3", &self.region)
                .with_sign_payload(false)
                .authorize(&mut request, None);
            let response = self
                .client
                .execute(request)
                .await
                .map_err(|_| "S3 publication incomplete; reconcile the same artifact")?;
            if !response.status().is_success()
                && response.status() != reqwest::StatusCode::PRECONDITION_FAILED
            {
                return Err("S3 publication incomplete; reconcile the same artifact".into());
            }
        }
        let result = self
            .store
            .get(&path)
            .await
            .map_err(|_| "cannot verify uploaded artifact")?;
        self.verified(key, artifact, result).await
    }

    /// Upload fixed-size parts and conditionally commit them. The object_store
    /// multipart helper overwrites at completion, so sign this request ourselves.
    async fn multipart(
        &self,
        path: &Path,
        file: &std::path::Path,
        artifact: &Artifact,
    ) -> Result<(), Box<dyn Error>> {
        use tokio::io::AsyncReadExt;
        let upload_id = self
            .store
            .create_multipart(path)
            .await
            .map_err(|_| "cannot start S3 multipart publication")?;
        let result: Result<bool, Box<dyn Error>> = async {
            let mut input = tokio::fs::File::open(file).await?;
            let mut remaining = artifact.size;
            let mut hash = Sha256::new();
            let mut parts = String::new();
            let mut index = 0;
            while remaining > 0 {
                let size = remaining.min(8 * 1024 * 1024) as usize;
                let mut bytes = vec![0; size];
                input.read_exact(&mut bytes).await?;
                hash.update(&bytes);
                let part = self
                    .store
                    .put_part(path, &upload_id, index, bytes.into())
                    .await
                    .map_err(|_| "cannot upload S3 artifact part")?;
                let etag = part
                    .content_id
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('\"', "&quot;")
                    .replace('\'', "&apos;");
                parts.push_str(&format!(
                    "<Part><PartNumber>{}</PartNumber><ETag>{etag}</ETag></Part>",
                    index + 1
                ));
                index += 1;
                remaining -= size as u64;
            }
            if input.read(&mut [0; 1]).await? != 0
                || hex::encode(hash.finalize()) != artifact.sha256
            {
                return Err("artifact changed during multipart publication".into());
            }
            let mut url = self.endpoint.join(path.as_ref())?;
            url.query_pairs_mut().append_pair("uploadId", &upload_id);
            let mut request = self
                .client
                .post(url)
                .header(reqwest::header::IF_NONE_MATCH, "*")
                .header(reqwest::header::CONTENT_TYPE, "application/xml")
                .body(format!(
                    "<CompleteMultipartUpload>{parts}</CompleteMultipartUpload>"
                ))
                .build()?;
            let credential = self
                .store
                .credentials()
                .get_credential()
                .await
                .map_err(|_| "S3 publication credentials unavailable")?;
            AwsAuthorizer::new(&credential, "s3", &self.region).authorize(&mut request, None);
            let mut response = self
                .client
                .execute(request)
                .await
                .map_err(|_| "S3 completion uncertain; reconcile the same artifact")?;
            if response.status() == reqwest::StatusCode::PRECONDITION_FAILED {
                return Ok(false);
            }
            if !response.status().is_success() {
                return Err("S3 multipart publication incomplete".into());
            }
            // S3 may return HTTP 200 with an error document during completion.
            let mut receipt = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| "S3 completion response incomplete")?
            {
                if receipt.len() + chunk.len() > 65536 {
                    return Err("S3 completion response exceeds its allowance".into());
                }
                receipt.extend_from_slice(&chunk);
            }
            if !std::str::from_utf8(&receipt)
                .is_ok_and(|xml| xml.contains("<CompleteMultipartUploadResult"))
            {
                return Err("S3 completion did not return a success receipt".into());
            }
            Ok(true)
        }
        .await;
        // A failed or losing attempt must not leave uploaded parts behind.
        // An uncertain completion is reconciled by the normal object readback.
        if !matches!(&result, Ok(true)) {
            let _ = self.store.abort_multipart(path, &upload_id).await;
        }
        result.map(|_| ())
    }

    async fn verified(
        &self,
        key: String,
        artifact: &Artifact,
        result: object_store::GetResult,
    ) -> Result<PublishedArtifact, Box<dyn Error>> {
        let ObjectMeta {
            size,
            e_tag,
            version,
            ..
        } = result.meta.clone();
        if size as u64 != artifact.size {
            return Err("S3 artifact size conflicts with expected bytes".into());
        }
        let mut stream = result.into_stream();
        let mut hash = Sha256::new();
        let mut received = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| "cannot read S3 artifact")?;
            received = received
                .checked_add(chunk.len() as u64)
                .ok_or("artifact size overflow")?;
            if received > artifact.size {
                return Err("S3 artifact exceeds expected size".into());
            }
            hash.update(&chunk);
        }
        if received != artifact.size || hex::encode(hash.finalize()) != artifact.sha256 {
            return Err("S3 artifact digest conflicts with expected bytes".into());
        }
        Ok(PublishedArtifact {
            destination_id: self.id.clone(),
            key,
            sha256: artifact.sha256.clone(),
            size: artifact.size,
            etag: e_tag.ok_or("S3 object has no entity identity")?,
            version,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires an isolated S3 endpoint and bucket"]
    async fn publication_replays_verified_objects_and_preserves_conflicting_bytes() {
        let destination = S3Destination {
            endpoint: std::env::var("SYSTEM_KNOWLEDGE_S3_ENDPOINT").unwrap(),
            bucket: std::env::var("SYSTEM_KNOWLEDGE_S3_BUCKET").unwrap(),
            region: "us-east-1".into(),
            prefix: format!("managed-test-{}", uuid::Uuid::new_v4()),
            access_key_env: "SYSTEM_KNOWLEDGE_S3_ACCESS_KEY".into(),
            secret_key_env: "SYSTEM_KNOWLEDGE_S3_SECRET_KEY".into(),
        };
        println!("isolated publication prefix: {}", destination.prefix);
        let publisher = destination.connect().unwrap();
        let directory = tempfile::tempdir().unwrap();
        // Cross the former 256 MiB ceiling without constructing a large Vec.
        use std::io::Read;
        let size = 257 * 1024 * 1024;
        let chunk = [b'x'; 65536];
        let mut hash = Sha256::new();
        for _ in 0..size / chunk.len() as u64 {
            hash.update(chunk);
        }
        let artifact = Artifact {
            name: "fixture.bin".into(),
            sha256: hex::encode(hash.finalize()),
            size,
        };
        let spool =
            ArtifactStore::open(directory.path(), crate::managed::MAX_ARTIFACT_BYTES).unwrap();
        spool
            .retain(
                "tenant",
                "project",
                &artifact,
                std::io::repeat(b'x').take(size),
            )
            .unwrap();
        let first = publisher
            .publish("tenant", "project", &artifact, &spool)
            .await
            .unwrap();
        assert_eq!(
            publisher
                .publish("tenant", "project", &artifact, &spool)
                .await
                .unwrap(),
            first
        );
        let path = Path::from(first.key.as_str());
        let replacement = Artifact {
            name: "replacement".into(),
            sha256: hex::encode(Sha256::digest(b"replace")),
            size: 7,
        };
        let replacement_file = spool
            .retain("tenant", "project", &replacement, &b"replace"[..])
            .unwrap();
        publisher
            .multipart(&path, &replacement_file, &replacement)
            .await
            .unwrap();
        assert_eq!(
            publisher.store.head(&path).await.unwrap().size as u64,
            artifact.size
        );
        publisher
            .store
            .put(&path, b"corrupt fixture\n".to_vec().into())
            .await
            .unwrap();
        assert!(
            publisher
                .publish("tenant", "project", &artifact, &spool)
                .await
                .is_err()
        );
        assert_eq!(
            &publisher
                .store
                .get(&path)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()[..],
            b"corrupt fixture\n"
        );
        publisher.store.delete(&path).await.unwrap();
    }
}
