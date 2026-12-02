//! Hybrid signature primitives for the Quip protocol (`sp`-free core).
//!
//! This crate contains pure, `no_std`, fixed-buffer adapters for the four
//! stateless suites implemented by the pinned `pqhybridsign` library:
//! - [`Ed25519MlDsa44`]
//! - [`Sr25519MlDsa44`]
//! - [`Ed25519FnDsa512`]
//! - [`Sr25519FnDsa512`]
//!
//! It deliberately has no `sp-core`/`sp-io` dependency, so it can be reused by
//! both the Substrate runtime wrappers (in `quip-crypto-primitives`) and by
//! `no_std`/wasm signers that cannot link Substrate host functions.
//!
//! H1/H3 use `pqhybridsign::composite`; H2/H4 use
//! `pqhybridsign::composite_delta` for v1. [`HybridSignatureSchemeV2`] uses
//! `pqhybridsign::composite_v2` for all four suites. The local code adapts their wire
//! encodings to fixed-size Rust types and performs semantic key parsing needed
//! by the Substrate-facing API. The former in-tree component, seed-expansion,
//! message-binding, and composition engine has been removed.
//!
//! The library-backed H1/H3 derivation is intentionally incompatible with the
//! former fork engine: `pqhybridsign` includes the null-terminated suite label
//! in its suite-separated HKDF `info`, while the fork used one fixed `pq` info
//! value. The same master seed therefore derives different H1/H3 keys.
//!
//! The public API is centered around [`HybridSignatureScheme`], which exposes
//! generation, serialization, signing, and verification for a concrete hybrid
//! suite.

#![cfg_attr(not(feature = "std"), no_std)]

mod error;
pub mod suite;

pub use error::{HybridSignatureError, Result};
/// Errors from fallible signing and composite key derivation.
pub use pqhybridsign::error::Error as SigningError;
pub use suite::ed25519_fndsa512::Ed25519FnDsa512;
pub use suite::ed25519_fndsa512::{
    PublicKey as Ed25519FnDsa512PublicKey, SecretKey as Ed25519FnDsa512SecretKey,
    Signature as Ed25519FnDsa512Signature,
};
pub use suite::ed25519_mldsa44::Ed25519MlDsa44;
pub use suite::ed25519_mldsa44::{
    PublicKey as Ed25519MlDsa44PublicKey, SecretKey as Ed25519MlDsa44SecretKey,
    Signature as Ed25519MlDsa44Signature,
};
pub use suite::sr25519_mldsa44::Sr25519MlDsa44;
pub use suite::sr25519_mldsa44::{
    PublicKey as Sr25519MlDsa44PublicKey, SecretKey as Sr25519MlDsa44SecretKey,
    Signature as Sr25519MlDsa44Signature,
};
pub use suite::sr25519_fndsa512::Sr25519FnDsa512;
pub use suite::sr25519_fndsa512::{
    PublicKey as Sr25519FnDsa512PublicKey, SecretKey as Sr25519FnDsa512SecretKey,
    Signature as Sr25519FnDsa512Signature,
};

use rand_core::CryptoRngCore;
use zeroize::Zeroize;

/// Length in bytes of a hybrid suite master seed.
pub const MASTER_SEED_LEN: usize = 32;

/// Common interface for hybrid signature constructions.
///
/// Signing has two modes:
/// - [`TryHybridSignatureScheme::try_sign`] adds fresh randomness for hedged v1 signing.
/// - `sign_deterministic` — deterministic from a network-derived nonce (consensus use).
///
/// Verification has two modes:
/// - `verify` — works for signatures produced by either signing function.
/// - `verify_deterministic` — currently equivalent to `verify`. The external
///   nonce influences deterministic signing where supported, but no current
///   suite exposes enough information for a verifier to prove which nonce was
///   used.
pub trait HybridSignatureScheme {
    /// Serialized public-key type for the suite.
    type PublicKey: AsRef<[u8]> + Clone;
    /// Serialized secret-key type for the suite.
    type SecretKey: Zeroize;
    /// Serialized signature type for the suite.
    type Signature: AsRef<[u8]>;

    /// Returns the serialized public-key length in bytes.
    fn public_key_len() -> usize;
    /// Returns the serialized secret-key length in bytes.
    fn secret_key_len() -> usize;
    /// Returns the maximum serialized signature length in bytes.
    fn signature_max_len() -> usize;

    /// Generates a fresh keypair.
    fn generate(rng: &mut impl CryptoRngCore) -> (Self::SecretKey, Self::PublicKey);

    /// Derives a deterministic keypair from a 32-byte master seed.
    fn from_seed_slice(seed: &[u8]) -> Result<(Self::SecretKey, Self::PublicKey)>;

    /// Parses and validates a serialized public key.
    fn public_key_from_bytes(bytes: &[u8]) -> Result<Self::PublicKey>;

    /// Parses and validates a serialized secret key.
    fn secret_key_from_bytes(bytes: &[u8]) -> Result<Self::SecretKey>;

    /// Parses and validates a serialized signature.
    fn signature_from_bytes(bytes: &[u8]) -> Result<Self::Signature>;

    /// Derives the public key from a secret key.
    fn public(sk: &Self::SecretKey) -> Self::PublicKey;

    /// Legacy hedged v1 signing.
    ///
    /// `ctx` is an optional application-specific context that is folded into
    /// the domain-separated message before the component signatures are
    /// produced.
    /// # Panics
    ///
    /// The built-in suites panic if the RNG or signing operation fails.
    #[deprecated(note = "use TryHybridSignatureScheme::try_sign to handle signing failures")]
    fn sign(
        sk: &Self::SecretKey,
        msg: &[u8],
        ctx: &[u8],
        rng: &mut impl CryptoRngCore,
    ) -> Self::Signature;

    /// Deterministic signing with a network-derived nonce.
    ///
    /// `ctx` is an optional application-specific context that is folded into
    /// the domain-separated message before signing.
    ///
    /// `nonce` MUST be unique per `(key, msg)` pair — typically
    /// `H(state_root || block_number || msg)`.
    ///
    /// This legacy interface may panic for an unsupported transcript length.
    /// For caller-supplied messages use [`TryDeterministicSignatureScheme`].
    fn sign_deterministic(
        sk: &Self::SecretKey,
        msg: &[u8],
        ctx: &[u8],
        nonce: &[u8],
    ) -> Self::Signature;

    /// Standard verification. Works for signatures from both signing functions.
    ///
    /// `ctx` must exactly match the context used during signing.
    fn verify(pk: &Self::PublicKey, msg: &[u8], ctx: &[u8], sig: &Self::Signature) -> bool;

    /// Verification with nonce check.
    ///
    /// `ctx` must exactly match the context used during signing.
    ///
    /// The current H1-H4 wire encodings do not let a verifier recompute or
    /// recover the external signing nonce, so this defaults to [`verify`](Self::verify).
    fn verify_deterministic(
        pk: &Self::PublicKey,
        msg: &[u8],
        ctx: &[u8],
        sig: &Self::Signature,
        _expected_nonce: &[u8],
    ) -> bool {
        Self::verify(pk, msg, ctx, sig)
    }
}

/// Fallible hedged v1 signing for the four lattice suites.
pub trait TryHybridSignatureScheme: HybridSignatureScheme {
    /// Sign the v1 transcript. Reported entropy failures return [`SigningError::ComponentFailure`].
    fn try_sign(
        sk: &Self::SecretKey,
        msg: &[u8],
        ctx: &[u8],
        rng: &mut impl CryptoRngCore,
    ) -> core::result::Result<Self::Signature, SigningError>;
}

/// Fallible v1 deterministic signing for caller-supplied messages and contexts.
pub trait TryDeterministicSignatureScheme: HybridSignatureScheme {
    /// Reject unsupported frame lengths before constructing the signature.
    fn try_sign_deterministic(
        sk: &Self::SecretKey,
        msg: &[u8],
        ctx: &[u8],
        nonce: &[u8],
    ) -> core::result::Result<Self::Signature, SigningError>;
}

/// Opt-in identity-bound signatures for the four lattice suites.
///
/// V2 binds both components to the complete public key derived from the signing secret.
/// It uses the same key and signature encodings as v1. Select the verifier from trusted
/// protocol state. Existing [`HybridSignatureScheme`] operations select v1.
pub trait HybridSignatureSchemeV2: HybridSignatureScheme {
    /// Sign the v2 transcript with fresh randomness. Contexts may contain up to 255 bytes.
    fn sign_v2(
        sk: &Self::SecretKey,
        msg: &[u8],
        ctx: &[u8],
        rng: &mut impl CryptoRngCore,
    ) -> core::result::Result<Self::Signature, SigningError>;

    /// Sign the v2 transcript deterministically with the supplied nonce.
    fn sign_deterministic_v2(
        sk: &Self::SecretKey,
        msg: &[u8],
        ctx: &[u8],
        nonce: &[u8],
    ) -> core::result::Result<Self::Signature, SigningError>;

    /// Verify a hedged or deterministic v2 signature under the complete public key.
    fn verify_v2(pk: &Self::PublicKey, msg: &[u8], ctx: &[u8], sig: &Self::Signature) -> bool;
}

/// Common interface for hybrid VRF constructions.
///
/// This trait is intentionally smaller than the eventual BABE crypto interface.
/// It captures the minimum operations needed to build BABE-facing helpers and
/// proof types around a concrete hybrid VRF implementation:
/// - derive the consensus-facing hybrid VRF output from an input
/// - produce a hybrid VRF proof
/// - derive bytes from the hybrid output
/// - verify a proof against a public key
///
/// The infallible proving and output methods require inputs within the component's
/// transcript bounds. For H3/H4, use the substrate module's `try_vrf_sign` and
/// `try_pair_make_bytes` for caller-controlled inputs or output contexts.
pub trait HybridVrf {
    /// Public-key type used to verify VRF proofs.
    type PublicKey;
    /// VRF input type.
    type VrfInput;
    /// VRF signing data type.
    type VrfSignData;
    /// Consensus-facing VRF output type.
    type VrfOutput;
    /// VRF proof / signature type.
    type VrfSignature;

    /// Derives the consensus-facing hybrid VRF output for the given input.
    fn vrf_output(&self, input: &Self::VrfInput) -> Self::VrfOutput;

    /// Produces a hybrid VRF proof for the given sign data.
    fn vrf_sign(&self, data: &Self::VrfSignData) -> Self::VrfSignature;

    /// Expands the hybrid VRF output into `N` bytes for protocol use.
    fn make_bytes<const N: usize>(&self, context: &[u8], input: &Self::VrfInput) -> [u8; N]
    where
        [u8; N]: Default;

    /// Verifies a hybrid VRF proof.
    fn vrf_verify(
        public: &Self::PublicKey,
        data: &Self::VrfSignData,
        signature: &Self::VrfSignature,
    ) -> bool;
}
