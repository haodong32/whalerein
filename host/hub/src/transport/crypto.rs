//! Host identity storage adapter and shared v1 channel framing.

use std::sync::Arc;

use whalerein_crypto::{
    ChannelRole, HybridIdentity, HybridPublicKey, HybridSignature, IdentitySeed, LocalSealKey,
    HYBRID_PUBLIC_KEY_LEN, HYBRID_SIGNATURE_LEN,
};
use whalerein_proto::EncryptedFrame;
use zeroize::ZeroizeOnDrop;

pub use whalerein_crypto::{
    channel_prologue, event_aad, pairing_prologue, request_aad, ChannelKeys, CryptoError, EventAad,
    RequestAad,
};

/// Host handles share the seed and its derived keys until the last handle drops.
#[derive(Clone)]
pub struct HostIdentity {
    seed: Arc<IdentitySeed>,
    signing: Arc<HybridIdentity>,
    public: HybridPublicKey,
    local_seal: Arc<LocalSealKey>,
}

impl ZeroizeOnDrop for HostIdentity {}

impl HostIdentity {
    pub fn from_private(seed: [u8; 32]) -> Result<Self, CryptoError> {
        let seed = zeroize::Zeroizing::new(seed);
        Ok(Self::from_seed(IdentitySeed::try_from(seed.as_slice())?))
    }

    pub fn generate() -> Self {
        Self::from_seed(IdentitySeed::generate().expect("operating system randomness"))
    }

    fn from_seed(seed: IdentitySeed) -> Self {
        let signing = Arc::new(seed.signing_identity());
        let public = signing.public_key();
        let local_seal = Arc::new(seed.local_seal_key());
        Self {
            seed: Arc::new(seed),
            signing,
            public,
            local_seal,
        }
    }

    pub fn public_key(&self) -> &[u8; HYBRID_PUBLIC_KEY_LEN] {
        self.public.as_bytes()
    }

    pub fn pq_public_key(&self) -> &[u8] {
        self.public.ml_dsa65()
    }

    pub fn private_key(&self) -> &[u8; 32] {
        self.seed.as_bytes()
    }

    pub fn local_seal_key(&self) -> &[u8; 32] {
        self.local_seal.as_bytes()
    }

    pub fn fingerprint(&self) -> String {
        self.public.fingerprint()
    }

    pub fn authorization_public_key(&self) -> [u8; 32] {
        self.public
            .ed25519()
            .try_into()
            .expect("fixed Ed25519 public key length")
    }

    pub fn signing(&self) -> &HybridIdentity {
        &self.signing
    }

    pub fn dual_signature(&self, message: &[u8]) -> HybridSignature {
        self.signing.sign(message)
    }

    pub fn sign_authorization(&self, message: &[u8]) -> [u8; HYBRID_SIGNATURE_LEN] {
        *self.dual_signature(message).as_bytes()
    }

    /// The external account enrollment contract uses an Ed25519 proof with
    /// the Ed25519 component of the enrolled hybrid identity.
    pub fn sign_external_proof(&self, message: &[u8]) -> [u8; 64] {
        self.signing.sign_ed25519(message)
    }
}

pub struct SecureChannel(whalerein_crypto::SecureChannel);

impl ZeroizeOnDrop for SecureChannel {}

impl SecureChannel {
    pub fn new(channel_id: impl Into<String>, keys: ChannelKeys) -> Self {
        Self(whalerein_crypto::SecureChannel::new(
            ChannelRole::Host,
            channel_id.into(),
            keys,
        ))
    }

    pub fn channel_id(&self) -> &str {
        self.0.channel_id()
    }

    pub fn rotation_required(&self) -> bool {
        self.0.rotation_required()
    }

    pub fn open_request(&self, frame: &EncryptedFrame, aad: &[u8]) -> Result<Vec<u8>, CryptoError> {
        self.0.open(aad, frame)
    }

    pub fn seal_response(
        &self,
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<EncryptedFrame, CryptoError> {
        self.0.seal(aad, plaintext)
    }

    pub fn seal_event(&self, aad: &[u8], plaintext: &[u8]) -> Result<EncryptedFrame, CryptoError> {
        self.0.seal(aad, plaintext)
    }
}
