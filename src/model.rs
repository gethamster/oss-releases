use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Checkpoint {
    pub tenant_id: String,
    pub project_id: String,
    pub thread_id: Option<String>,
    pub brief_id: Option<String>,
    pub run_id: String,
    pub branch_ref: String,
    pub commit_sha: String,
    pub validation_id: String,
    pub passed_checks: Vec<Vec<String>>,
    #[serde(default)]
    pub tree_sha: Option<String>,
    #[serde(default)]
    pub expected_main_head: Option<String>,
    #[serde(default)]
    pub artifact_digest: Option<String>,
    #[serde(default)]
    pub build_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_protocol_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<NativeArtifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseRequest {
    pub idempotency_key: String,
    pub expected_main_head: String,
    pub checkpoint_payload_b64: String,
    pub checkpoint_signature_hex: String,
    pub preview_id: String,
    pub artifact_digest: String,
    pub acceptance_payload_b64: String,
    pub acceptance_signature_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Acceptance {
    pub tenant_id: String,
    pub project_id: String,
    pub thread_id: String,
    pub brief_id: String,
    pub run_id: String,
    pub branch_ref: String,
    pub commit_sha: String,
    pub validation_id: String,
    pub preview_id: String,
    pub artifact_digest: String,
    pub decision: String,
    pub actor_id: String,
    pub accepted_at: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseState {
    Pending,
    GitPromoted,
    Deployed,
    Succeeded,
    Held,
    RetryableFailure,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseRecord {
    pub schema_version: u32,
    pub idempotency_key: String,
    pub tenant_id: String,
    pub project_id: String,
    pub thread_id: String,
    pub brief_id: String,
    pub run_id: String,
    pub branch_ref: String,
    pub validation_id: String,
    pub preview_id: String,
    pub actor_id: String,
    pub state: ReleaseState,
    #[serde(default)]
    pub validated_tree_sha: Option<String>,
    #[serde(default)]
    pub expected_main_head: Option<String>,
    #[serde(default)]
    pub merge_commit_sha: Option<String>,
    pub commit_sha: String,
    pub artifact_digest: String,
    pub reason: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseEvent {
    pub schema_version: u32,
    pub event_id: String,
    pub event_type: String,
    pub occurred_at: String,
    pub tenant_id: String,
    pub project_id: String,
    pub thread_id: String,
    pub brief_id: String,
    pub run_id: String,
    pub idempotency_key: String,
    pub release_id: String,
    pub branch_ref: String,
    pub commit_sha: String,
    pub artifact_digest: String,
    pub payload: ReleaseEventPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseEventPayload {
    #[serde(default)]
    pub validated_tree_sha: Option<String>,
    #[serde(default)]
    pub expected_main_head: Option<String>,
    #[serde(default)]
    pub merge_commit_sha: Option<String>,
    pub branch_ref: String,
    pub commit_sha: String,
    pub artifact_digest: String,
    pub validation_id: String,
    pub preview_id: String,
    pub actor_id: String,
    pub state: ReleaseState,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseEventPage {
    pub events: Vec<ReleaseEvent>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreviewRequest {
    pub checkpoint_payload_b64: String,
    pub checkpoint_signature_hex: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreviewState {
    Pending,
    Built,
    Deploying,
    Ready,
    RetryableFailure,
    Held,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewRecord {
    pub schema_version: u32,
    pub preview_id: String,
    pub tenant_id: String,
    pub project_id: String,
    pub thread_id: String,
    pub brief_id: String,
    pub run_id: String,
    pub branch_ref: String,
    pub commit_sha: String,
    pub validation_id: String,
    pub artifact_digest: Option<String>,
    pub build_id: Option<String>,
    pub url: Option<String>,
    pub state: PreviewState,
    pub reason: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NativeArtifact {
    pub kind: String,
    pub digest: String,
    pub bytes: u64,
    pub platform: NativePlatform,
    pub entrypoint: Vec<String>,
    pub build_id: String,
    pub source: NativeSource,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NativePlatform {
    pub os: String,
    pub architecture: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NativeSource {
    pub commit: String,
    pub tree: String,
    pub recipe_digest: String,
}
