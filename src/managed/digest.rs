//! Retain the algorithm with the content, including through publication and
//! reuse as an input. The assignment, never digest length, chooses the algorithm.
use ring::digest::{Context, SHA256, SHA384};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum ContentDigest {
    Sha256(String),
    Sha384(String),
}

impl ContentDigest {
    pub fn hex(&self) -> &str {
        match self {
            Self::Sha256(v) | Self::Sha384(v) => v,
        }
    }

    pub fn into_hex(self) -> String {
        match self {
            Self::Sha256(v) | Self::Sha384(v) => v,
        }
    }

    pub fn algorithm(&self) -> &'static str {
        match self {
            Self::Sha256(_) => "sha256",
            Self::Sha384(_) => "sha384",
        }
    }

    pub fn valid(&self) -> bool {
        let length = match self {
            Self::Sha256(_) => 64,
            Self::Sha384(_) => 96,
        };
        self.hex().len() == length
            && self
                .hex()
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }

    pub fn hasher(&self) -> Context {
        Context::new(match self {
            Self::Sha256(_) => &SHA256,
            Self::Sha384(_) => &SHA384,
        })
    }
}

// Check evidence is the digest of a retained log. Its JSON keys distinguish
// it from the content of the check itself.
pub(super) mod evidence {
    use super::*;
    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Evidence {
        EvidenceSha256(String),
        EvidenceSha384(String),
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<ContentDigest, D::Error> {
        Ok(match Evidence::deserialize(d)? {
            Evidence::EvidenceSha256(v) => ContentDigest::Sha256(v),
            Evidence::EvidenceSha384(v) => ContentDigest::Sha384(v),
        })
    }
    pub fn serialize<S: serde::Serializer>(
        digest: &ContentDigest,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        match digest {
            ContentDigest::Sha256(v) => {
                s.serialize_newtype_variant("Evidence", 0, "evidence_sha256", v)
            }
            ContentDigest::Sha384(v) => {
                s.serialize_newtype_variant("Evidence", 1, "evidence_sha384", v)
            }
        }
    }
}
