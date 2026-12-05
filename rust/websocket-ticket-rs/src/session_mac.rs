use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

#[cfg(feature = "node")]
use napi::{Result, bindgen_prelude::Uint8Array};
#[cfg(feature = "node")]
use napi_derive::napi;

// The session key is imported once, has no export API and stays in the auth process.
#[cfg_attr(feature = "node", napi)]
pub struct SessionMac(Hmac<Sha256>);

#[cfg_attr(feature = "node", napi(string_enum))]
pub enum EnvelopeStatus {
    Verified,
    Malformed,
    InvalidSignature,
    Compatibility,
}

#[cfg_attr(feature = "node", napi(object))]
pub struct CheckedEnvelope {
    pub status: EnvelopeStatus,
    pub payload: Option<String>,
}

impl SessionMac {
    pub fn from_key(secret: &[u8]) -> Option<Self> {
        if secret.is_empty() {
            return None;
        }
        Hmac::new_from_slice(secret).ok().map(Self)
    }

    pub fn sign_bytes(&self, payload: &[u8]) -> String {
        let mut mac = self.0.clone();
        mac.update(payload);
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }

    pub fn verify_bytes(&self, payload: &[u8], tag: &[u8]) -> bool {
        let mut mac = self.0.clone();
        mac.update(payload);
        mac.verify_slice(tag).is_ok()
    }

    pub fn check_envelope(&self, token: &str) -> CheckedEnvelope {
        // The original verifier consumes only the first two segments.
        let mut segments = token.split('.');
        let payload = segments.next().unwrap_or_default();
        let signature = segments.next().unwrap_or_default();
        let status = if payload.is_empty() || signature.is_empty() {
            EnvelopeStatus::Malformed
        } else if !payload.is_ascii() || signature.len() != 43 {
            EnvelopeStatus::Compatibility
        } else {
            let mut tag = [0u8; 32];
            match URL_SAFE_NO_PAD.decode_slice(signature, &mut tag) {
                Ok(32) if self.verify_bytes(payload.as_bytes(), &tag) => EnvelopeStatus::Verified,
                Ok(32) => EnvelopeStatus::InvalidSignature,
                _ => EnvelopeStatus::Compatibility,
            }
        };
        CheckedEnvelope {
            payload: matches!(status, EnvelopeStatus::Verified).then(|| payload.to_owned()),
            status,
        }
    }
}

#[cfg(feature = "node")]
#[napi]
impl SessionMac {
    #[napi(constructor)]
    pub fn new(secret: Uint8Array) -> Result<Self> {
        Self::from_key(&secret)
            .ok_or_else(|| napi::Error::from_reason("Invalid session signing key"))
    }
    #[napi]
    pub fn sign(&self, payload: Uint8Array) -> String {
        self.sign_bytes(&payload)
    }
    #[napi]
    pub fn verify(&self, payload: Uint8Array, tag: Uint8Array) -> bool {
        self.verify_bytes(&payload, &tag)
    }
    #[napi]
    pub fn open_token(&self, token: String) -> CheckedEnvelope {
        self.check_envelope(&token)
    }
}
