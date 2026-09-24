use crate::{
    attest,
    cloudrun::{Deployer, GcloudDeployer},
    config::{Config, ProjectConfig},
    git::{GitRepo, valid_ref, valid_sha},
    model::{
        Acceptance, Checkpoint, PreviewRecord, PreviewRequest, PreviewState, ReleaseRecord,
        ReleaseRequest, ReleaseState,
    },
    preview::{build_preview, preview_id_for},
    store::Store,
};
use std::error::Error;

pub struct Engine {
    config: Config,
    store: Store,
    attestation_key: Vec<u8>,
    acceptance_key: Vec<u8>,
    deployer: Box<dyn Deployer>,
}

fn validate_id(value: &str) -> bool {
    (8..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_digest(value: &str, prefix: &str) -> bool {
    let Some((image, sha)) = value.rsplit_once("@sha256:") else {
        return false;
    };
    image == prefix && sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Engine {
    pub fn new(
        config: Config,
        store: Store,
        attestation_key: Vec<u8>,
        acceptance_key: Vec<u8>,
    ) -> Self {
        Self {
            config,
            store,
            attestation_key,
            acceptance_key,
            deployer: Box::new(GcloudDeployer),
        }
    }

    pub fn with_deployer(
        config: Config,
        store: Store,
        attestation_key: Vec<u8>,
        acceptance_key: Vec<u8>,
        deployer: Box<dyn Deployer>,
    ) -> Self {
        Self {
            config,
            store,
            attestation_key,
            acceptance_key,
            deployer,
        }
    }

    pub fn status(
        &self,
        tenant: &str,
        project: &str,
        key: &str,
    ) -> Result<Option<ReleaseRecord>, Box<dyn Error>> {
        Ok(self
            .store
            .find_release(tenant, project, key)?
            .map(|(_, r)| r))
    }

    pub fn preview_status(&self, id: &str) -> Result<Option<PreviewRecord>, Box<dyn Error>> {
        self.store.get_preview(id)
    }

    pub fn preview(&self, req: PreviewRequest) -> Result<PreviewRecord, Box<dyn Error>> {
        let checkpoint = attest::verify(
            &req.checkpoint_payload_b64,
            &req.checkpoint_signature_hex,
            &self.attestation_key,
        )?;
        let project = self
            .config
            .project(&checkpoint.tenant_id, &checkpoint.project_id)
            .ok_or("tenant/project is not configured for preview")?;
        if checkpoint.thread_id.as_deref().is_none_or(str::is_empty)
            || checkpoint.brief_id.as_deref().is_none_or(str::is_empty)
        {
            return Err("native preview requires Thread and Brief identities".into());
        }
        let preview_id = preview_id_for(&checkpoint);
        build_preview(&checkpoint, project, &self.store, &preview_id)
    }

    pub fn promote(&self, req: ReleaseRequest) -> Result<ReleaseRecord, Box<dyn Error>> {
        let checkpoint = attest::verify(
            &req.checkpoint_payload_b64,
            &req.checkpoint_signature_hex,
            &self.attestation_key,
        )?;
        let acceptance = attest::verify_acceptance(
            &req.acceptance_payload_b64,
            &req.acceptance_signature_hex,
            &self.acceptance_key,
        )?;
        self.validate_acceptance(&req, &checkpoint, &acceptance)?;
        let hash = Store::hash_request(&req)?;
        let existing = self.store.find_release(
            &checkpoint.tenant_id,
            &checkpoint.project_id,
            &req.idempotency_key,
        )?;
        let (project, preview_state) = self.validate(&req, &checkpoint)?;
        let mut record = if let Some((prior_hash, prior)) = existing.as_ref() {
            if *prior_hash != hash {
                return Err("idempotency key already used for a different release".into());
            }
            if matches!(prior.state, ReleaseState::Succeeded | ReleaseState::Held) {
                return Ok(prior.clone());
            }
            prior.clone()
        } else {
            let record = ReleaseRecord {
                schema_version: 1,
                idempotency_key: req.idempotency_key.clone(),
                tenant_id: checkpoint.tenant_id.clone(),
                project_id: checkpoint.project_id.clone(),
                thread_id: checkpoint.thread_id.clone().unwrap_or_default(),
                brief_id: checkpoint.brief_id.clone().unwrap_or_default(),
                run_id: checkpoint.run_id.clone(),
                branch_ref: checkpoint.branch_ref.clone(),
                validation_id: checkpoint.validation_id.clone(),
                preview_id: req.preview_id.clone(),
                actor_id: acceptance.actor_id.clone(),
                state: ReleaseState::Pending,
                commit_sha: checkpoint.commit_sha.clone(),
                artifact_digest: req.artifact_digest.clone(),
                reason: None,
                updated_at: chrono::Utc::now().to_rfc3339(),
            };
            self.store.put_release(&req, &record)?;
            record
        };
        let repo = match GitRepo::open(
            &project.git_remote,
            &project.main_branch,
            &checkpoint.branch_ref,
        ) {
            Ok(repo) => repo,
            Err(_) => {
                return self.update(
                    &req,
                    &mut record,
                    ReleaseState::RetryableFailure,
                    Some("Git source unavailable".into()),
                );
            }
        };
        let (main, branch) = match repo.refresh_heads() {
            Ok(heads) => heads,
            Err(_) => {
                return self.update(
                    &req,
                    &mut record,
                    ReleaseState::RetryableFailure,
                    Some("Git source unavailable".into()),
                );
            }
        };
        if preview_state != PreviewState::Ready
            && !(existing.is_some()
                && main == checkpoint.commit_sha
                && main != req.expected_main_head)
        {
            return self.update(
                &req,
                &mut record,
                ReleaseState::Held,
                Some("preview was superseded before Git promotion".into()),
            );
        }
        let already_promoted =
            existing.is_some() && main == checkpoint.commit_sha && main != req.expected_main_head;
        if !already_promoted && branch != checkpoint.commit_sha {
            return self.update(
                &req,
                &mut record,
                ReleaseState::Held,
                Some("Run branch moved after checkpoint validation".into()),
            );
        }
        if main == checkpoint.commit_sha && main != req.expected_main_head && existing.is_none() {
            return self.update(
                &req,
                &mut record,
                ReleaseState::Held,
                Some("main already moved before this release intent".into()),
            );
        }
        if main != req.expected_main_head && main != checkpoint.commit_sha {
            return self.update(
                &req,
                &mut record,
                ReleaseState::Held,
                Some("main moved after release intent".into()),
            );
        }
        if main == req.expected_main_head {
            if !repo.is_descendant(&main, &checkpoint.commit_sha) {
                return self.update(
                    &req,
                    &mut record,
                    ReleaseState::Held,
                    Some("checkpoint is not a fast-forward of main".into()),
                );
            }
            if repo
                .push_main(&checkpoint.commit_sha, &req.expected_main_head)
                .is_err()
            {
                match repo.refresh_heads() {
                    Ok((observed, _)) if observed == checkpoint.commit_sha => {},
                    Ok((observed, _)) if observed != req.expected_main_head => {
                        return self.update(&req, &mut record, ReleaseState::Held, Some("main changed or Git policy blocked promotion".into()));
                    }
                    Ok(_) => return self.update(&req, &mut record, ReleaseState::Held,
                        Some("Git host rejected direct promotion; check branch policy or permissions".into())),
                    Err(_) => return self.update(&req, &mut record, ReleaseState::RetryableFailure,
                        Some("push result uncertain and remote state unavailable".into())),
                }
            }
        }
        self.update(&req, &mut record, ReleaseState::GitPromoted, None)?;
        let (main_after, _) = match repo.refresh_heads() {
            Ok(heads) => heads,
            Err(_) => {
                return self.update(
                    &req,
                    &mut record,
                    ReleaseState::RetryableFailure,
                    Some("Git source unavailable after promotion".into()),
                );
            }
        };
        if main_after != checkpoint.commit_sha {
            return self.update(
                &req,
                &mut record,
                ReleaseState::Held,
                Some("main changed before deployment".into()),
            );
        }
        if self.deployer.deploy(project, &req.artifact_digest).is_err() {
            return self.update(
                &req,
                &mut record,
                ReleaseState::RetryableFailure,
                Some("deployment or health verification failed".into()),
            );
        }
        self.update(&req, &mut record, ReleaseState::Succeeded, None)
    }

    fn validate<'a>(
        &'a self,
        req: &ReleaseRequest,
        checkpoint: &Checkpoint,
    ) -> Result<(&'a ProjectConfig, PreviewState), Box<dyn Error>> {
        if !validate_id(&req.idempotency_key)
            || !valid_sha(&req.expected_main_head)
            || !valid_sha(&checkpoint.commit_sha)
            || !valid_ref(&checkpoint.branch_ref)
            || checkpoint.thread_id.as_deref().is_none_or(str::is_empty)
            || checkpoint.brief_id.as_deref().is_none_or(str::is_empty)
            || checkpoint.run_id.is_empty()
            || checkpoint.validation_id.is_empty()
        {
            return Err("invalid release identity or Git reference".into());
        }
        let project = self
            .config
            .project(&checkpoint.tenant_id, &checkpoint.project_id)
            .ok_or("tenant/project is not configured for promotion")?;
        if checkpoint.branch_ref == format!("refs/heads/{}", project.main_branch) {
            return Err("Run branch cannot be main".into());
        }
        if !project
            .required_checks
            .iter()
            .all(|check| checkpoint.passed_checks.contains(check))
        {
            return Err("checkpoint lacks a required validated check".into());
        }
        if !valid_digest(&req.artifact_digest, &project.allowed_image_prefix) {
            return Err("artifact digest is outside the configured registry or malformed".into());
        }
        let preview = self
            .store
            .get_preview(&req.preview_id)?
            .ok_or("preview record not found")?;
        if !matches!(preview.state, PreviewState::Ready | PreviewState::Held)
            || preview.tenant_id != checkpoint.tenant_id
            || preview.project_id != checkpoint.project_id
            || preview.run_id != checkpoint.run_id
            || Some(preview.thread_id.as_str()) != checkpoint.thread_id.as_deref()
            || Some(preview.brief_id.as_str()) != checkpoint.brief_id.as_deref()
            || preview.branch_ref != checkpoint.branch_ref
            || preview.commit_sha != checkpoint.commit_sha
            || preview.validation_id != checkpoint.validation_id
            || preview.artifact_digest.as_deref() != Some(req.artifact_digest.as_str())
        {
            return Err("accepted digest does not match a ready preview of this checkpoint".into());
        }
        Ok((project, preview.state))
    }

    fn validate_acceptance(
        &self,
        req: &ReleaseRequest,
        checkpoint: &Checkpoint,
        acceptance: &Acceptance,
    ) -> Result<(), Box<dyn Error>> {
        if acceptance.decision != "accept"
            || acceptance.actor_id.is_empty()
            || chrono::DateTime::parse_from_rfc3339(&acceptance.accepted_at).is_err()
            || acceptance.tenant_id != checkpoint.tenant_id
            || acceptance.project_id != checkpoint.project_id
            || Some(acceptance.thread_id.as_str()) != checkpoint.thread_id.as_deref()
            || Some(acceptance.brief_id.as_str()) != checkpoint.brief_id.as_deref()
            || acceptance.run_id != checkpoint.run_id
            || acceptance.branch_ref != checkpoint.branch_ref
            || acceptance.commit_sha != checkpoint.commit_sha
            || acceptance.validation_id != checkpoint.validation_id
            || acceptance.preview_id != req.preview_id
            || acceptance.artifact_digest != req.artifact_digest
        {
            return Err(
                "Adam acceptance does not authorize this exact checkpoint and preview".into(),
            );
        }
        Ok(())
    }

    fn update(
        &self,
        req: &ReleaseRequest,
        record: &mut ReleaseRecord,
        state: ReleaseState,
        reason: Option<String>,
    ) -> Result<ReleaseRecord, Box<dyn Error>> {
        record.state = state;
        record.reason = reason;
        record.updated_at = chrono::Utc::now().to_rfc3339();
        self.store.put_release(req, record)?;
        Ok(record.clone())
    }
}
