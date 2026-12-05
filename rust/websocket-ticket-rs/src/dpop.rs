use p256::ecdsa::{Signature, VerifyingKey, signature::hazmat::PrehashVerifier};

/// Verify the JOSE compact (r || s) ES256 signature against the request's validated public JWK.
/// Returning None for malformed inputs leaves legacy error classification to the caller.
pub fn verify(signature: &[u8], digest: &[u8], public_key: &[u8]) -> Option<bool> {
    if digest.len() != 32 || public_key.len() != 65 || public_key[0] != 4 {
        return None;
    }
    let signature = Signature::from_slice(signature).ok()?;
    let key = VerifyingKey::from_sec1_bytes(public_key).ok()?;
    Some(key.verify_prehash(digest, &signature).is_ok())
}

#[cfg(feature = "node")]
#[napi_derive::napi]
pub fn verify_dpop_signature(signature: &[u8], digest: &[u8], public_key: &[u8]) -> Option<bool> {
    verify(signature, digest, public_key)
}
