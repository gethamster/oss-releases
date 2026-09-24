use crate::model::{Acceptance, Checkpoint};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;
const DOMAIN: &[u8] = b"horde-run-checkpoint-v1\0";
const ACCEPTANCE_DOMAIN: &[u8] = b"adam-run-acceptance-v1\0";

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
    let bytes = hex::decode(signature).map_err(|_| "invalid checkpoint signature encoding")?;
    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| "invalid attestation key")?;
    mac.update(DOMAIN);
    mac.update(&payload);
    mac.verify_slice(&bytes)
        .map_err(|_| "invalid checkpoint signature")?;
    serde_json::from_slice(&payload).map_err(|_| "invalid checkpoint payload".into())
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

#[cfg(test)]
mod tests {
    use super::sign;
    use hmac::Mac;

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
