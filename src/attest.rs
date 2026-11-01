use crate::model::{Acceptance, Checkpoint};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;
const NATIVE_DOMAIN: &[u8] = b"horde-native-checkpoint-v1\0";
const DOMAIN: &[u8] = b"horde-run-checkpoint-v1\0";
const ACCEPTANCE_DOMAIN: &[u8] = b"adam-run-acceptance-v1\0";
const STUDIO_ACCEPTANCE_DOMAIN: &[u8] = b"studio-run-acceptance-v2\0";

#[cfg(test)]
fn sign(payload: &[u8], key: &[u8]) -> Result<String, Box<dyn std::error::Error>> {
    let mut mac = HmacSha256::new_from_slice(key)?;
    mac.update(DOMAIN);
    mac.update(payload);
    Ok(hex::encode(mac.finalize().into_bytes()))
}

pub fn verify(payload_b64: &str, signature: &str, key: &[u8]) -> Result<Checkpoint, String> {
    let payload = STANDARD
        .decode(payload_b64)
        .map_err(|_| "invalid checkpoint base64")?;
    if payload.len() > 1024 * 1024 {
        return Err("checkpoint is too large".into());
    }
    let checkpoint: Checkpoint =
        serde_json::from_slice(&payload).map_err(|_| "invalid checkpoint payload")?;
    let native = checkpoint.artifact_protocol_version.is_some() || checkpoint.artifact.is_some();
    if native {
        crate::native::artifact(&checkpoint)?;
    }
    let bytes = hex::decode(signature).map_err(|_| "invalid checkpoint signature encoding")?;
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| "invalid attestation key")?;
    mac.update(if native { NATIVE_DOMAIN } else { DOMAIN });
    mac.update(&payload);
    mac.verify_slice(&bytes)
        .map_err(|_| "invalid checkpoint signature")?;
    Ok(checkpoint)
}

pub fn verify_acceptance(
    payload_b64: &str,
    signature: &str,
    key: &[u8],
) -> Result<Acceptance, String> {
    let payload = STANDARD
        .decode(payload_b64)
        .map_err(|_| "invalid acceptance base64")?;
    let bytes = hex::decode(signature).map_err(|_| "invalid acceptance signature encoding")?;
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| "invalid acceptance key")?;
    mac.update(ACCEPTANCE_DOMAIN);
    mac.update(&payload);
    mac.verify_slice(&bytes)
        .map_err(|_| "invalid acceptance signature")?;
    serde_json::from_slice(&payload).map_err(|_| "invalid acceptance payload".into())
}

pub fn verify_studio_acceptance(
    payload_b64: &str,
    signature: &str,
    key: &[u8],
    expected_main_head: &str,
) -> Result<Acceptance, String> {
    let payload = STANDARD
        .decode(payload_b64)
        .map_err(|_| "invalid Studio acceptance base64")?;
    if payload.len() > 1024 * 1024 {
        return Err("Studio acceptance is too large".into());
    }
    let signature = hex::decode(signature).map_err(|_| "invalid Studio acceptance signature")?;
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| "invalid Studio signing key")?;
    mac.update(STUDIO_ACCEPTANCE_DOMAIN);
    mac.update(&payload);
    mac.verify_slice(&signature)
        .map_err(|_| "invalid Studio acceptance signature")?;
    let proof: serde_json::Value =
        serde_json::from_slice(&payload).map_err(|_| "invalid Studio acceptance payload")?;
    let nonempty = |field: &str| {
        proof[field]
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.len() <= 128)
    };
    if proof["schema_version"] != 2
        || proof["issuer"] != "studio"
        || !nonempty("organization_id")
        || proof["policy_revision"].as_i64().is_none_or(|r| r <= 0)
        || proof["expected_main_head"] != expected_main_head
        || proof["approval_decisions"].as_array().is_none()
    {
        return Err(
            "Studio acceptance lacks required version, policy, or main-head bindings".into(),
        );
    }
    let versions = proof["artifact_versions"]
        .as_array()
        .ok_or("Studio artifact versions are missing")?;
    if versions.is_empty()
        || versions.iter().any(|v| {
            v["documentId"].as_str().is_none_or(str::is_empty)
                || v["checkpointId"].as_str().is_none_or(str::is_empty)
                || v["version"].as_i64().is_none_or(|n| n < 1)
        })
    {
        return Err("Studio immutable artifact version bindings are invalid".into());
    }
    serde_json::from_value(proof).map_err(|_| "invalid Studio acceptance core".into())
}

#[cfg(test)]
mod tests {
    use super::sign;
    use hmac::Mac;

    #[test]
    fn studio_proof_binds_issuer_main_and_immutable_versions() {
        use base64::Engine;
        let key = [7; 32];
        let proof = serde_json::json!({"schema_version":2,"issuer":"studio","organization_id":"org","policy_revision":5,
            "expected_main_head":"main","artifact_versions":[{"documentId":"doc","checkpointId":"snapshot","version":1}],"approval_decisions":[],
            "tenant_id":"tenant","project_id":"project","thread_id":"thread","brief_id":"brief","run_id":"run","branch_ref":"run/branch",
            "commit_sha":"sha","validation_id":"validation","preview_id":"preview","artifact_digest":"digest","decision":"accept","actor_id":"person","accepted_at":"2026-10-02T00:00:00Z"});
        let bytes = serde_json::to_vec(&proof).unwrap();
        let payload = super::STANDARD.encode(&bytes);
        let mut mac = super::HmacSha256::new_from_slice(&key).unwrap();
        mac.update(super::STUDIO_ACCEPTANCE_DOMAIN);
        mac.update(&bytes);
        let signature = hex::encode(mac.finalize().into_bytes());
        assert!(super::verify_studio_acceptance(&payload, &signature, &key, "main").is_ok());
        assert!(super::verify_studio_acceptance(&payload, &signature, &key, "other-main").is_err());
        assert!(super::verify_acceptance(&payload, &signature, &key).is_err());
        let mut wrong_issuer = proof;
        wrong_issuer["issuer"] = "other-service".into();
        let bytes = serde_json::to_vec(&wrong_issuer).unwrap();
        let mut mac = super::HmacSha256::new_from_slice(&key).unwrap();
        mac.update(super::STUDIO_ACCEPTANCE_DOMAIN);
        mac.update(&bytes);
        let signature = hex::encode(mac.finalize().into_bytes());
        assert!(
            super::verify_studio_acceptance(
                &super::STANDARD.encode(bytes),
                &signature,
                &key,
                "main"
            )
            .is_err()
        );
    }

    #[test]
    fn matches_horde_checkpoint_signature_vector() {
        assert_eq!(
            sign(br#"{"run_id":"run-1"}"#, &[0x42; 32]).unwrap(),
            "e15cecc20555668b8f23e261159e379e8a9c34b144e425826e528a1a77eda5c5"
        );
    }

    #[test]
    fn matches_adam_acceptance_signature_vector() {
        let mut mac = super::HmacSha256::new_from_slice(&(0u8..32).collect::<Vec<_>>()).unwrap();
        mac.update(super::ACCEPTANCE_DOMAIN);
        mac.update(br#"{"decision":"accept","run_id":"run-a"}"#);
        assert_eq!(
            hex::encode(mac.finalize().into_bytes()),
            "3224d7b3265902dcb4065fd79550f9e0375e3fa821b229ce8234b0bc06081984"
        );
    }
}
