use std::fmt;

use ed25519_dalek::Signer as _;
use ed25519_dalek::{Signature as EdSignature, SigningKey as EdSigningKey, VerifyingKey as EdKey};
use hkdf::Hkdf;
use ml_dsa::signature::{Keypair as _, SignatureEncoding as _, Verifier as _};
use ml_dsa::{
    MlDsa65, Signature as PqSignature, SigningKey as PqSigningKey, VerifyingKey as PqKey,
};
use sha2::{Digest, Sha256};
use zeroize::{ZeroizeOnDrop, Zeroizing};

use crate::CryptoError;

const ED_PUBLIC_LEN: usize = 32;
const ED_SIGNATURE_LEN: usize = 64;
pub const HYBRID_PUBLIC_KEY_LEN: usize = ED_PUBLIC_LEN + 1952;
pub const HYBRID_SIGNATURE_LEN: usize = ED_SIGNATURE_LEN + 3309;

const IDENTITY_SALT: &[u8] = b"whalerein/identity/v1";
const ED_LABEL: &[u8] = b"whalerein/id/ed25519/v1";
const PQ_LABEL: &[u8] = b"whalerein/id/mldsa65/v1";
const LOCAL_SEAL_LABEL: &[u8] = b"whalerein/id/local-seal/v1";

#[derive(ZeroizeOnDrop)]
pub struct IdentitySeed([u8; 32]);

impl fmt::Debug for IdentitySeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IdentitySeed(..)")
    }
}

impl TryFrom<&[u8]> for IdentitySeed {
    type Error = CryptoError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Ok(Self(bytes.try_into().map_err(|_| CryptoError::InvalidKey)?))
    }
}

impl IdentitySeed {
    pub fn generate() -> Result<Self, CryptoError> {
        let mut seed = Self([0; 32]);
        getrandom::fill(&mut seed.0).map_err(|_| CryptoError::Randomness)?;
        Ok(seed)
    }

    /// Borrow the seed for persistence in a secret store.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn signing_identity(&self) -> HybridIdentity {
        let ed_seed = self.derive(ED_LABEL);
        let pq_seed = Zeroizing::new((*self.derive(PQ_LABEL)).into());
        HybridIdentity {
            ed: EdSigningKey::from_bytes(&ed_seed),
            pq: crate::HeapSecret::new(PqSigningKey::from_seed(&pq_seed)),
        }
    }

    pub fn local_seal_key(&self) -> LocalSealKey {
        LocalSealKey(self.derive(LOCAL_SEAL_LABEL))
    }

    fn derive(&self, label: &[u8]) -> Zeroizing<[u8; 32]> {
        let mut output = Zeroizing::new([0; 32]);
        Hkdf::<Sha256>::new(Some(IDENTITY_SALT), &self.0)
            .expand(label, &mut *output)
            .expect("32-byte HKDF output is within the limit");
        output
    }
}

#[derive(ZeroizeOnDrop)]
pub struct LocalSealKey(Zeroizing<[u8; 32]>);

impl LocalSealKey {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for LocalSealKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LocalSealKey(..)")
    }
}

#[derive(ZeroizeOnDrop)]
pub struct HybridIdentity {
    ed: EdSigningKey,
    pq: crate::HeapSecret<PqSigningKey<MlDsa65>>,
}

impl fmt::Debug for HybridIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HybridIdentity(..)")
    }
}

impl HybridIdentity {
    pub fn public_key(&self) -> HybridPublicKey {
        let mut bytes = [0; HYBRID_PUBLIC_KEY_LEN];
        bytes[..ED_PUBLIC_LEN].copy_from_slice(self.ed.verifying_key().as_bytes());
        bytes[ED_PUBLIC_LEN..].copy_from_slice(&self.pq.verifying_key().encode());
        HybridPublicKey(bytes)
    }

    pub fn sign_ed25519(&self, message: &[u8]) -> [u8; ED_SIGNATURE_LEN] {
        self.ed.sign(message).to_bytes()
    }

    pub fn sign(&self, message: &[u8]) -> HybridSignature {
        let mut bytes = [0; HYBRID_SIGNATURE_LEN];
        bytes[..ED_SIGNATURE_LEN].copy_from_slice(&self.sign_ed25519(message));
        bytes[ED_SIGNATURE_LEN..]
            .copy_from_slice(&ml_dsa::signature::Signer::sign(&*self.pq, message).to_bytes());
        HybridSignature(bytes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridPublicKey([u8; HYBRID_PUBLIC_KEY_LEN]);

impl TryFrom<&[u8]> for HybridPublicKey {
    type Error = CryptoError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Ok(Self(bytes.try_into().map_err(|_| CryptoError::InvalidKey)?))
    }
}

impl HybridPublicKey {
    pub fn as_bytes(&self) -> &[u8; HYBRID_PUBLIC_KEY_LEN] {
        &self.0
    }

    pub fn ed25519(&self) -> &[u8] {
        &self.0[..ED_PUBLIC_LEN]
    }

    pub fn ml_dsa65(&self) -> &[u8] {
        &self.0[ED_PUBLIC_LEN..]
    }

    pub fn fingerprint(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(b"whalerein/fingerprint/v1");
        hash.update(self.0);
        hex::encode(hash.finalize())
    }

    pub fn verify(&self, message: &[u8], signature: &HybridSignature) -> Result<(), CryptoError> {
        // A peer-supplied identity that cannot even be parsed is an
        // authentication failure, not a local key error: the verification path
        // reports one uniform class so a peer cannot steer a different error
        // taxonomy (or learn which half failed). `InvalidKey` stays reserved for
        // parsing/construction at this crate's boundary.
        let ed_key =
            EdKey::from_bytes(self.ed25519().try_into().expect("fixed Ed25519 key length"))
                .map_err(|_| CryptoError::Authentication)?;
        let ed_sig = EdSignature::from_slice(signature.ed25519())
            .map_err(|_| CryptoError::Authentication)?;
        ed_key
            .verify_strict(message, &ed_sig)
            .map_err(|_| CryptoError::Authentication)?;

        let pq_key = PqKey::<MlDsa65>::decode(
            &self
                .ml_dsa65()
                .try_into()
                .expect("fixed ML-DSA-65 key length"),
        );
        let pq_sig = PqSignature::<MlDsa65>::try_from(signature.ml_dsa65())
            .map_err(|_| CryptoError::Authentication)?;
        pq_key
            .verify(message, &pq_sig)
            .map_err(|_| CryptoError::Authentication)
    }
}

pub struct HybridSignature([u8; HYBRID_SIGNATURE_LEN]);

impl TryFrom<&[u8]> for HybridSignature {
    type Error = CryptoError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Ok(Self(
            bytes.try_into().map_err(|_| CryptoError::Authentication)?,
        ))
    }
}

impl HybridSignature {
    pub fn as_bytes(&self) -> &[u8; HYBRID_SIGNATURE_LEN] {
        &self.0
    }

    pub fn ed25519(&self) -> &[u8] {
        &self.0[..ED_SIGNATURE_LEN]
    }

    pub fn ml_dsa65(&self) -> &[u8] {
        &self.0[ED_SIGNATURE_LEN..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_domain_separation_and_redaction() {
        let seed = IdentitySeed::try_from([42; 32].as_slice()).unwrap();
        for size in [0, 31, 33] {
            assert_eq!(
                IdentitySeed::try_from(vec![0; size].as_slice()).unwrap_err(),
                CryptoError::InvalidKey
            );
        }
        let ed = seed.derive(ED_LABEL);
        let pq = seed.derive(PQ_LABEL);
        let local = seed.local_seal_key();
        assert!(ed.as_slice() != pq.as_slice());
        assert!(ed.as_slice() != local.as_bytes());
        assert!(pq.as_slice() != local.as_bytes());
        assert!(seed.derive(ED_LABEL).as_slice() == ed.as_slice());
        let identity = seed.signing_identity();
        assert_eq!(identity.public_key(), seed.signing_identity().public_key());
        assert_eq!(
            format!("{seed:?}, {identity:?}, {local:?}"),
            "IdentitySeed(..), HybridIdentity(..), LocalSealKey(..)"
        );
        assert!(
            IdentitySeed::generate().unwrap().as_bytes()
                != IdentitySeed::generate().unwrap().as_bytes()
        );
    }

    #[test]
    fn verify_path_reports_uniform_authentication_errors() {
        // Parsing/construction keeps `InvalidKey`: only a wrong length is a
        // construction error, and key material of the right length is accepted
        // so the caller can fingerprint or pin it before verification.
        assert_eq!(
            HybridPublicKey::try_from(vec![0u8; HYBRID_PUBLIC_KEY_LEN - 1].as_slice()).unwrap_err(),
            CryptoError::InvalidKey
        );

        let identity = IdentitySeed::try_from([12; 32].as_slice())
            .unwrap()
            .signing_identity();
        let key = identity.public_key();
        let message = b"AC-08";
        let signature = identity.sign(message);
        key.verify(message, &signature).unwrap();

        // A bad signature is an authentication failure.
        let mut altered = *signature.as_bytes();
        altered[0] ^= 1;
        let altered = HybridSignature::try_from(altered.as_slice()).unwrap();
        assert_eq!(
            key.verify(message, &altered),
            Err(CryptoError::Authentication)
        );

        // A peer key whose Ed25519 half is not a valid point is also an
        // authentication failure on the verification path: the verifier must
        // not classify a peer-controlled identity differently from a bad
        // signature, and must not expose which half failed.
        let mut bytes = *key.as_bytes();
        bytes[..ED_PUBLIC_LEN].copy_from_slice(&invalid_ed25519_encoding());
        let hostile =
            HybridPublicKey::try_from(bytes.as_slice()).expect("length-valid key constructs");
        assert_eq!(
            hostile.verify(message, &signature),
            Err(CryptoError::Authentication)
        );
    }

    /// A deterministic 32-byte encoding that the Ed25519 parser rejects.
    fn invalid_ed25519_encoding() -> [u8; ED_PUBLIC_LEN] {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..1_000 {
            let mut bytes = [0u8; ED_PUBLIC_LEN];
            for byte in &mut bytes {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                *byte = (state >> 24) as u8;
            }
            if EdKey::from_bytes(&bytes).is_err() {
                return bytes;
            }
        }
        panic!("no invalid Ed25519 encoding found in 1000 deterministic candidates");
    }

    #[test]
    fn verification_requires_both_signatures_and_fingerprint_binds_both_keys() {
        let identity = IdentitySeed::try_from([11; 32].as_slice())
            .unwrap()
            .signing_identity();
        let key = identity.public_key();
        let signature = identity.sign(b"AC-07");
        key.verify(b"AC-07", &signature).unwrap();
        for offset in [0, ED_SIGNATURE_LEN] {
            let mut altered = *signature.as_bytes();
            altered[offset] ^= 1;
            let altered = HybridSignature::try_from(altered.as_slice()).unwrap();
            assert_eq!(
                key.verify(b"AC-07", &altered),
                Err(CryptoError::Authentication)
            );
        }
        for offset in [0, ED_PUBLIC_LEN] {
            let mut altered = *key.as_bytes();
            altered[offset] ^= 1;
            let altered = HybridPublicKey::try_from(altered.as_slice()).unwrap();
            assert_ne!(key.fingerprint(), altered.fingerprint());
            assert!(altered.verify(b"AC-07", &signature).is_err());
        }
        assert!(HybridSignature::try_from(signature.ed25519()).is_err());
        assert!(HybridPublicKey::try_from(key.ed25519()).is_err());
    }
}
