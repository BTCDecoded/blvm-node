//! Module signature verification
//!
//! Provides cryptographic signature verification for module manifests and binaries
//! using blvm-secp256k1 (pure-Rust, no C FFI).

use crate::module::traits::ModuleError;
use blvm_secp256k1::ecdsa::{
    ecdsa_sig_parse_compact, ecdsa_sig_parse_der, ecdsa_sig_verify, ge_from_pubkey_bytes,
};
use blvm_secp256k1::scalar::Scalar;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

/// Module signature verifier.
pub struct ModuleSigner;

impl ModuleSigner {
    pub fn new() -> Self {
        Self
    }

    /// Verify module manifest signatures against a threshold (e.g. 2-of-3).
    pub fn verify_manifest(
        &self,
        manifest_content: &[u8],
        signatures: &[(String, String)],
        public_keys: &HashMap<String, String>,
        threshold: (usize, usize),
    ) -> Result<bool, ModuleError> {
        let hash: [u8; 32] = Sha256::digest(manifest_content).into();
        self.verify_threshold(&hash, signatures, public_keys, threshold)
    }

    /// Verify binary signatures (same logic as manifest).
    pub fn verify_binary(
        &self,
        binary_content: &[u8],
        signatures: &[(String, String)],
        public_keys: &HashMap<String, String>,
        threshold: (usize, usize),
    ) -> Result<bool, ModuleError> {
        self.verify_manifest(binary_content, signatures, public_keys, threshold)
    }

    /// Verify payment address signatures.
    pub fn verify_payment_addresses(
        &self,
        author_address: &str,
        commons_address: &str,
        price_sats: u64,
        signature_hex: &str,
        public_keys: &HashMap<String, String>,
        threshold: (usize, usize),
    ) -> Result<bool, ModuleError> {
        let msg = format!("{author_address}||{commons_address}||{price_sats}");
        let hash: [u8; 32] = Sha256::digest(msg.as_bytes()).into();
        let sig_bytes = hex::decode(signature_hex)
            .map_err(|e| ModuleError::CryptoError(format!("Invalid signature hex: {e}")))?;
        if threshold.0 == 0 || threshold.0 > 1 {
            return Ok(false);
        }
        let mut seen = HashSet::new();
        for pubkey_hex in public_keys.values() {
            let Ok(pubkey_bytes) = hex::decode(pubkey_hex) else {
                continue;
            };
            if !seen.insert(pubkey_bytes.clone()) {
                continue;
            }
            if verify_one(&hash, &sig_bytes, &pubkey_bytes) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn verify_threshold(
        &self,
        hash: &[u8; 32],
        signatures: &[(String, String)],
        public_keys: &HashMap<String, String>,
        threshold: (usize, usize),
    ) -> Result<bool, ModuleError> {
        if threshold.0 == 0 {
            return Ok(false);
        }
        let mut valid_signatures = 0;
        let mut verified_signers = HashSet::new();
        let mut verified_pubkeys = HashSet::new();
        for (maintainer, sig_hex) in signatures {
            if verified_signers.contains(maintainer) {
                continue;
            }
            let sig_bytes = hex::decode(sig_hex)
                .map_err(|e| ModuleError::CryptoError(format!("Invalid signature hex: {e}")))?;
            if let Some(pubkey_hex) = public_keys.get(maintainer) {
                let pubkey_bytes = hex::decode(pubkey_hex)
                    .map_err(|e| ModuleError::CryptoError(format!("Invalid pubkey hex: {e}")))?;
                if verified_pubkeys.contains(&pubkey_bytes) {
                    continue;
                }
                if verify_one(hash, &sig_bytes, &pubkey_bytes) {
                    valid_signatures += 1;
                    verified_signers.insert(maintainer.clone());
                    verified_pubkeys.insert(pubkey_bytes);
                }
            }
        }
        Ok(valid_signatures >= threshold.0)
    }
}

/// Verify a single compact (64-byte) or DER signature against `hash` and `pubkey`.
fn verify_one(hash: &[u8; 32], sig_bytes: &[u8], pubkey_bytes: &[u8]) -> bool {
    let pk = match ge_from_pubkey_bytes(pubkey_bytes) {
        Some(p) => p,
        None => return false,
    };
    let mut msg = Scalar::zero();
    let _ = msg.set_b32(hash);
    let parsed = if sig_bytes.len() == 64 {
        let compact: &[u8; 64] = match sig_bytes.try_into() {
            Ok(a) => a,
            Err(_) => return false,
        };
        ecdsa_sig_parse_compact(compact)
    } else {
        ecdsa_sig_parse_der(sig_bytes)
    };
    match parsed {
        Some((sigr, sigs)) => ecdsa_sig_verify(&sigr, &sigs, &pk, &msg),
        None => false,
    }
}

impl Default for ModuleSigner {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blvm_secp256k1::ecdsa::{ecdsa_sign_compact_rfc6979, ge_to_compressed, pubkey_from_secret};
    use blvm_secp256k1::scalar::Scalar;

    fn secret(byte: u8) -> [u8; 32] {
        let mut key = [byte; 32];
        key[0] = byte.max(1);
        key
    }

    fn pubkey_hex(seckey: &[u8; 32]) -> String {
        let mut scalar = Scalar::zero();
        let _ = scalar.set_b32(seckey);
        assert!(!scalar.is_zero());
        hex::encode(ge_to_compressed(&pubkey_from_secret(&scalar)))
    }

    fn sign_hex(content: &[u8], seckey: &[u8; 32]) -> String {
        let hash: [u8; 32] = Sha256::digest(content).into();
        hex::encode(ecdsa_sign_compact_rfc6979(&hash, seckey).unwrap())
    }

    #[test]
    fn two_maintainers_sharing_one_pubkey_count_once() {
        let signer = ModuleSigner::new();
        let key = secret(3);
        let pubkey = pubkey_hex(&key);
        let content = b"manifest";
        let sig = sign_hex(content, &key);
        let mut keys = HashMap::new();
        keys.insert("alice".to_string(), pubkey.clone());
        keys.insert("bob".to_string(), pubkey);
        let signatures = vec![("alice".to_string(), sig)];
        assert!(
            signer
                .verify_manifest(content, &signatures, &keys, (1, 2))
                .unwrap()
        );
        assert!(
            !signer
                .verify_manifest(content, &signatures, &keys, (2, 2))
                .unwrap()
        );
    }

    #[test]
    fn distinct_two_of_three_needs_two_signatures() {
        let signer = ModuleSigner::new();
        let a = secret(4);
        let b = secret(5);
        let c = secret(6);
        let content = b"manifest";
        let mut keys = HashMap::new();
        keys.insert("a".to_string(), pubkey_hex(&a));
        keys.insert("b".to_string(), pubkey_hex(&b));
        keys.insert("c".to_string(), pubkey_hex(&c));
        let one = vec![("a".to_string(), sign_hex(content, &a))];
        assert!(
            !signer
                .verify_manifest(content, &one, &keys, (2, 3))
                .unwrap()
        );
        let two = vec![
            ("a".to_string(), sign_hex(content, &a)),
            ("b".to_string(), sign_hex(content, &b)),
        ];
        assert!(
            signer
                .verify_manifest(content, &two, &keys, (2, 3))
                .unwrap()
        );
    }

    #[test]
    fn payment_threshold_above_one_fails_closed() {
        let signer = ModuleSigner::new();
        let key = secret(7);
        let mut keys = HashMap::new();
        keys.insert("a".to_string(), pubkey_hex(&key));
        let msg = "author||commons||1";
        let sig = sign_hex(msg.as_bytes(), &key);
        assert!(
            !signer
                .verify_payment_addresses("author", "commons", 1, &sig, &keys, (2, 3))
                .unwrap()
        );
        assert!(
            signer
                .verify_payment_addresses("author", "commons", 1, &sig, &keys, (1, 1))
                .unwrap()
        );
    }
}
