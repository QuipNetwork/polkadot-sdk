//! Shared Substrate-facing wrapper core for fixed-size hybrid signature suites.
//!
//! This module contains the reusable `sp_core`/`sp_application_crypto`
//! integration for hybrid suites that only need normal public-key and signature
//! functionality:
//! - `Public`
//! - `Signature`
//! - `Pair`
//! - `RuntimePublic`
//! - proof-of-possession helpers
//!
//! BABE-specific VRF types and helpers stay in the concrete H3 wrapper.

use alloc::vec::Vec;
use core::{fmt, marker::PhantomData};

use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use scale_info::{build::Fields, Path, Type, TypeInfo};
use sp_application_crypto::RuntimePublic;
use sp_core::crypto::{
    ByteArray, CryptoType, CryptoTypeId, Derive, DeriveError, DeriveJunction, PublicBytes,
    SecretStringError, SignatureBytes,
};
use sp_core::proof_of_possession::{NonAggregatable, ProofOfPossessionVerifier};
use sp_core::Pair as _;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::MASTER_SEED_LEN;
use crate::{HybridSignatureScheme, HybridSignatureSchemeV2};

/// Domain separator for Substrate's ordinary `Pair::sign` surface.
///
/// Hybrid VRF bindings use pqhybridsign's suite label and binding-message
/// construction instead. Keeping this context non-empty and distinct makes
/// an ordinary signature unusable as a VRF binding even when a caller signs
/// the binding digest verbatim.
pub(crate) const PAIR_SIGNATURE_CONTEXT: &[u8] = b"quip/substrate-pair-signature/v1";

/// Wrapper-specific behavior needed by the shared Substrate glue.
pub trait SubstrateSignatureScheme {
    /// Hybrid suite exposed through this wrapper.
    type Suite: HybridSignatureSchemeV2;

    /// Substrate crypto identifier for the wrapped scheme.
    const CRYPTO_ID: CryptoTypeId;

    /// The suite's QUIP HD algorithm level, for keys derived from a phrase
    /// (design note v2.2 §2: H1 `0x100` to H4 `0x400`).
    const QUIP_HD_SUITE: pqhybridsign::quip_hd::HybridSuite;
}

/// The suite's QUIP HD leaf for `phrase` at `account`/`index`: the master
/// seed of the phrase-derived key, held in a `Zeroizing` so the caller's copy
/// is wiped. Any QUIP HD failure is `InvalidPhrase` (an invalid mnemonic; the
/// levels are checked before this is called).
fn quip_hd_leaf<W: SubstrateSignatureScheme>(
    phrase: &str,
    passphrase: Option<&str>,
    account: u32,
    index: u32,
) -> Result<Zeroizing<[u8; MASTER_SEED_LEN]>, SecretStringError> {
    pqhybridsign::quip_hd::hybrid_leaf(
        W::QUIP_HD_SUITE,
        phrase,
        passphrase.unwrap_or(""),
        account,
        index,
    )
    .map_err(|_| SecretStringError::InvalidPhrase)
}

/// Applies pqhybridsign's HKDF hard junction (design note v2 §4) to a
/// 32-byte master seed, for every suite alike.
///
/// This replaced sr25519 and ed25519 hard derivation (HDKD), which ran the
/// classical scheme's own derivation over the master seed (GregoAI wp-2
/// G-003). The chain code is upstream's `DeriveJunction` chain code. A soft
/// junction is refused: a hybrid key has no public derivation.
pub(crate) fn derive_master_seed<Iter: Iterator<Item = DeriveJunction>>(
    seed: &[u8; MASTER_SEED_LEN],
    path: Iter,
    out: &mut [u8; MASTER_SEED_LEN],
) -> Result<(), DeriveError> {
    out.copy_from_slice(seed);
    let mut child = Zeroizing::new([0u8; MASTER_SEED_LEN]);
    for junction in path {
        let DeriveJunction::Hard(chain_code) = junction else {
            out.zeroize();
            return Err(DeriveError::SoftKeyInPath);
        };
        if pqhybridsign::derive::derive_hard_junction_into(out, &chain_code, &mut child).is_err() {
            out.zeroize();
            return Err(DeriveError::SoftKeyInPath);
        }
        out.zeroize();
        out.copy_from_slice(&child[..]);
        child.zeroize();
    }
    Ok(())
}

#[doc(hidden)]
pub struct PublicTag<W>(PhantomData<fn() -> W>);

#[doc(hidden)]
pub struct SignatureTag<W>(PhantomData<fn() -> W>);

type InnerPublic<W, const LEN: usize> = PublicBytes<LEN, PublicTag<W>>;
type InnerSignature<W, const LEN: usize> = SignatureBytes<LEN, SignatureTag<W>>;

/// Generic Substrate-style encoded hybrid public key.
#[derive(Encode, Decode, DecodeWithMemTracking, MaxEncodedLen, TypeInfo)]
#[scale_info(skip_type_params(W))]
pub struct Public<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize>(
    InnerPublic<W, PUBLIC_LEN>,
);

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> Clone
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn clone(&self) -> Self {
        Self(self.0)
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> PartialEq
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> Eq
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> PartialOrd
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        self.0.partial_cmp(&other.0)
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> Ord
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.0.cmp(&other.0)
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> core::hash::Hash
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state)
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> CryptoType
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
where
    W: SubstrateSignatureScheme,
{
    type Pair = Pair<W, PUBLIC_LEN, SIGNATURE_LEN>;
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> AsRef<[u8]>
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> AsMut<[u8]>
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn as_mut(&mut self) -> &mut [u8] {
        self.0.as_mut()
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> sp_core::crypto::Wraps
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    type Inner = InnerPublic<W, PUBLIC_LEN>;
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> From<InnerPublic<W, PUBLIC_LEN>>
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn from(inner: InnerPublic<W, PUBLIC_LEN>) -> Self {
        Self(inner)
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> From<Public<W, PUBLIC_LEN, SIGNATURE_LEN>>
    for InnerPublic<W, PUBLIC_LEN>
{
    fn from(outer: Public<W, PUBLIC_LEN, SIGNATURE_LEN>) -> Self {
        outer.0
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> AsRef<InnerPublic<W, PUBLIC_LEN>>
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn as_ref(&self) -> &InnerPublic<W, PUBLIC_LEN> {
        &self.0
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> AsMut<InnerPublic<W, PUBLIC_LEN>>
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn as_mut(&mut self) -> &mut InnerPublic<W, PUBLIC_LEN> {
        &mut self.0
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> sp_core::crypto::ByteArray
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    const LEN: usize = <InnerPublic<W, PUBLIC_LEN> as sp_core::crypto::ByteArray>::LEN;
}

impl<'a, W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> TryFrom<&'a [u8]>
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    type Error = ();

    fn try_from(data: &'a [u8]) -> Result<Self, Self::Error> {
        InnerPublic::<W, PUBLIC_LEN>::try_from(data).map(Self)
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> Derive
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> sp_core::crypto::Public
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
where
    W: SubstrateSignatureScheme,
{
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> fmt::Debug
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Public")
            .field(&<Self as AsRef<[u8]>>::as_ref(self))
            .finish()
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> Public<W, PUBLIC_LEN, SIGNATURE_LEN>
where
    W: SubstrateSignatureScheme,
{
    /// Wraps a validated suite public key into the Substrate-facing type.
    pub fn from_suite_public(public: <W::Suite as HybridSignatureScheme>::PublicKey) -> Self {
        let mut bytes = [0u8; PUBLIC_LEN];
        bytes.copy_from_slice(public.as_ref());
        Self(InnerPublic::from(bytes))
    }

    /// Parses the wrapper bytes back into the suite public key type.
    pub fn to_suite_public(&self) -> Result<<W::Suite as HybridSignatureScheme>::PublicKey, ()> {
        W::Suite::public_key_from_bytes(<Self as AsRef<[u8]>>::as_ref(self)).map_err(|_| ())
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> RuntimePublic
    for Public<W, PUBLIC_LEN, SIGNATURE_LEN>
where
    W: SubstrateSignatureScheme,
{
    type Signature = Signature<W, PUBLIC_LEN, SIGNATURE_LEN>;
    type ProofOfPossession = Signature<W, PUBLIC_LEN, SIGNATURE_LEN>;

    fn all(key_type: sp_application_crypto::KeyTypeId) -> alloc::vec::Vec<Self> {
        sp_io::crypto::crypto_public_keys(key_type, W::CRYPTO_ID.0)
            .into_iter()
            .filter_map(|public| <Self as ByteArray>::from_slice(&public).ok())
            .collect()
    }

    fn generate_pair(
        key_type: sp_application_crypto::KeyTypeId,
        seed: Option<alloc::vec::Vec<u8>>,
    ) -> Self {
        let public = sp_io::crypto::crypto_generate(key_type, W::CRYPTO_ID.0, seed);
        <Self as ByteArray>::from_slice(&public)
            .expect("crypto host returned a valid hybrid public key")
    }

    fn sign<M: AsRef<[u8]>>(
        &self,
        key_type: sp_application_crypto::KeyTypeId,
        msg: &M,
    ) -> Option<Self::Signature> {
        sp_io::crypto::crypto_sign_with(
            key_type,
            W::CRYPTO_ID.0,
            <Self as AsRef<[u8]>>::as_ref(self),
            msg.as_ref(),
        )
        .and_then(|signature| <Self::Signature as ByteArray>::from_slice(&signature).ok())
    }

    fn verify<M: AsRef<[u8]>>(&self, msg: &M, signature: &Self::Signature) -> bool {
        Pair::<W, PUBLIC_LEN, SIGNATURE_LEN>::verify(signature, msg, self)
    }

    fn generate_proof_of_possession(
        &mut self,
        key_type: sp_application_crypto::KeyTypeId,
        owner: &[u8],
    ) -> Option<Self::ProofOfPossession> {
        let statement =
            <Pair<W, PUBLIC_LEN, SIGNATURE_LEN> as NonAggregatable>::proof_of_possession_statement(
                owner,
            );
        sp_io::crypto::crypto_sign_with(
            key_type,
            W::CRYPTO_ID.0,
            <Self as AsRef<[u8]>>::as_ref(self),
            &statement,
        )
        .and_then(|signature| <Self::Signature as ByteArray>::from_slice(&signature).ok())
    }

    fn verify_proof_of_possession(&self, owner: &[u8], pop: &Self::ProofOfPossession) -> bool {
        Pair::<W, PUBLIC_LEN, SIGNATURE_LEN>::verify_proof_of_possession(owner, pop, self)
    }

    fn to_raw_vec(&self) -> alloc::vec::Vec<u8> {
        sp_core::crypto::ByteArray::to_raw_vec(self)
    }
}

#[derive(TypeInfo)]
#[allow(dead_code)]
struct SignatureMetadata2484([u8; 2048], [u8; 436]);

#[derive(TypeInfo)]
#[allow(dead_code)]
struct SignatureMetadata731([u8; 512], [u8; 219]);

/// Generic Substrate-style encoded hybrid signature.
#[derive(Encode, Decode, DecodeWithMemTracking)]
pub struct Signature<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize>(
    InnerSignature<W, SIGNATURE_LEN>,
);

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> Clone
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn clone(&self) -> Self {
        Self(self.0)
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> PartialEq
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> Eq
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> core::hash::Hash
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state)
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> CryptoType
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
where
    W: SubstrateSignatureScheme,
{
    type Pair = Pair<W, PUBLIC_LEN, SIGNATURE_LEN>;
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> TypeInfo
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
where
    W: SubstrateSignatureScheme + 'static,
{
    type Identity = Self;

    fn type_info() -> Type {
        let fields = match SIGNATURE_LEN {
            2484 => Fields::unnamed().field(|f| f.ty::<SignatureMetadata2484>()),
            731 => Fields::unnamed().field(|f| f.ty::<SignatureMetadata731>()),
            _ => Fields::unnamed().field(|f| f.ty::<InnerSignature<W, SIGNATURE_LEN>>()),
        };

        Type::builder()
            .path(Path::new("Signature", module_path!()))
            .composite(fields)
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> AsRef<[u8]>
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> AsMut<[u8]>
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn as_mut(&mut self) -> &mut [u8] {
        self.0.as_mut()
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> sp_core::crypto::Wraps
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    type Inner = InnerSignature<W, SIGNATURE_LEN>;
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> From<InnerSignature<W, SIGNATURE_LEN>>
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn from(inner: InnerSignature<W, SIGNATURE_LEN>) -> Self {
        Self(inner)
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize>
    From<Signature<W, PUBLIC_LEN, SIGNATURE_LEN>> for InnerSignature<W, SIGNATURE_LEN>
{
    fn from(outer: Signature<W, PUBLIC_LEN, SIGNATURE_LEN>) -> Self {
        outer.0
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize>
    AsRef<InnerSignature<W, SIGNATURE_LEN>> for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn as_ref(&self) -> &InnerSignature<W, SIGNATURE_LEN> {
        &self.0
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize>
    AsMut<InnerSignature<W, SIGNATURE_LEN>> for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn as_mut(&mut self) -> &mut InnerSignature<W, SIGNATURE_LEN> {
        &mut self.0
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> sp_core::crypto::ByteArray
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    const LEN: usize = <InnerSignature<W, SIGNATURE_LEN> as sp_core::crypto::ByteArray>::LEN;
}

impl<'a, W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> TryFrom<&'a [u8]>
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    type Error = ();

    fn try_from(data: &'a [u8]) -> Result<Self, Self::Error> {
        InnerSignature::<W, SIGNATURE_LEN>::try_from(data).map(Self)
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> sp_core::crypto::Signature
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
where
    W: SubstrateSignatureScheme,
{
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> fmt::Debug
    for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Signature")
            .field(&<Self as AsRef<[u8]>>::as_ref(self))
            .finish()
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
where
    W: SubstrateSignatureScheme,
{
    /// Wraps a validated suite signature into the Substrate-facing type.
    pub fn from_suite_signature(signature: <W::Suite as HybridSignatureScheme>::Signature) -> Self {
        let mut bytes = [0u8; SIGNATURE_LEN];
        bytes.copy_from_slice(signature.as_ref());
        Self(InnerSignature::from(bytes))
    }

    /// Parses the wrapper bytes back into the suite signature type.
    pub fn to_suite_signature(&self) -> Result<<W::Suite as HybridSignatureScheme>::Signature, ()> {
        W::Suite::signature_from_bytes(<Self as AsRef<[u8]>>::as_ref(self)).map_err(|_| ())
    }
}

/// Generic hybrid keypair backed by the suite master seed.
///
/// The expanded suite secret key is computed once at construction and cached:
/// re-deriving it from the seed costs a full post-quantum keygen (~7x the
/// price of a signature), which is unacceptable on the BABE/GRANDPA signing
/// hot paths.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct Pair<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize>
where
    W: SubstrateSignatureScheme,
{
    seed: [u8; MASTER_SEED_LEN],
    secret: <W::Suite as HybridSignatureScheme>::SecretKey,
    #[zeroize(skip)]
    public: Public<W, PUBLIC_LEN, SIGNATURE_LEN>,
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> Clone
    for Pair<W, PUBLIC_LEN, SIGNATURE_LEN>
where
    W: SubstrateSignatureScheme,
    <W::Suite as HybridSignatureScheme>::SecretKey: Clone,
{
    fn clone(&self) -> Self {
        Self {
            seed: self.seed,
            secret: self.secret.clone(),
            public: self.public.clone(),
        }
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> CryptoType
    for Pair<W, PUBLIC_LEN, SIGNATURE_LEN>
where
    W: SubstrateSignatureScheme,
{
    type Pair = Self;
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> NonAggregatable
    for Pair<W, PUBLIC_LEN, SIGNATURE_LEN>
where
    W: SubstrateSignatureScheme,
{
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> Pair<W, PUBLIC_LEN, SIGNATURE_LEN>
where
    W: SubstrateSignatureScheme,
{
    /// Constructs the pair from a validated master seed.
    pub(crate) fn from_master_seed(seed: &[u8; MASTER_SEED_LEN]) -> Result<Self, SecretStringError> {
        let (secret, public) =
            W::Suite::from_seed_slice(seed).map_err(|_| SecretStringError::InvalidSeed)?;

        Ok(Self {
            seed: *seed,
            secret,
            public: Public::from_suite_public(public),
        })
    }

    /// Returns the cached suite secret key, expanded once at construction.
    #[cfg(any(feature = "std", feature = "full_crypto"))]
    pub(crate) fn secret(&self) -> &<W::Suite as HybridSignatureScheme>::SecretKey {
        &self.secret
    }

    /// Sign using the chain's selected transcript and propagate length or signing errors.
    #[cfg(any(feature = "std", feature = "full_crypto"))]
    pub fn try_sign(
        &self,
        message: &[u8],
    ) -> Result<Signature<W, PUBLIC_LEN, SIGNATURE_LEN>, crate::SigningError>
    where
        W::Suite: crate::TryDeterministicSignatureScheme,
    {
        use crate::TryDeterministicSignatureScheme;
        if super::LOCAL_V2_GENESIS {
            return self.sign_v2(message);
        }
        W::Suite::try_sign_deterministic(self.secret(), message, PAIR_SIGNATURE_CONTEXT, b"")
            .map(Signature::from_suite_signature)
    }

    /// Sign an ordinary Substrate message when the chain's authorization rules select v2.
    #[cfg(any(feature = "std", feature = "full_crypto"))]
    pub fn sign_v2(
        &self,
        message: &[u8],
    ) -> Result<Signature<W, PUBLIC_LEN, SIGNATURE_LEN>, crate::SigningError> {
        W::Suite::sign_deterministic_v2(self.secret(), message, PAIR_SIGNATURE_CONTEXT, b"")
            .map(Signature::from_suite_signature)
    }

    /// Require a v2 signature in the Substrate signing context.
    pub fn verify_v2(
        sig: &Signature<W, PUBLIC_LEN, SIGNATURE_LEN>,
        message: &[u8],
        pubkey: &Public<W, PUBLIC_LEN, SIGNATURE_LEN>,
    ) -> bool {
        let Ok(public) = pubkey.to_suite_public() else {
            return false;
        };
        let Ok(signature) = sig.to_suite_signature() else {
            return false;
        };
        W::Suite::verify_v2(&public, message, PAIR_SIGNATURE_CONTEXT, &signature)
    }
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> sp_core::crypto::Pair
    for Pair<W, PUBLIC_LEN, SIGNATURE_LEN>
where
    W: SubstrateSignatureScheme,
{
    type Public = Public<W, PUBLIC_LEN, SIGNATURE_LEN>;
    type Seed = [u8; MASTER_SEED_LEN];
    type Signature = Signature<W, PUBLIC_LEN, SIGNATURE_LEN>;
    type ProofOfPossession = Signature<W, PUBLIC_LEN, SIGNATURE_LEN>;

    fn derive<Iter: Iterator<Item = DeriveJunction>>(
        &self,
        path: Iter,
        seed: Option<Self::Seed>,
    ) -> Result<(Self, Option<Self::Seed>), DeriveError> {
        // An optional caller-supplied seed is wiped on return; the returned
        // `Seed` is the API's own copy.
        let seed = Zeroizing::new(seed);
        let base_seed = seed.as_ref().unwrap_or(&self.seed);
        let mut derived_seed = Zeroizing::new([0u8; MASTER_SEED_LEN]);
        derive_master_seed(base_seed, path, &mut derived_seed)?;
        let pair =
            Self::from_master_seed(&derived_seed).map_err(|_| DeriveError::SoftKeyInPath)?;
        Ok((pair, Some(*derived_seed)))
    }

    /// The key for an English BIP-39 phrase, by QUIP HD v1 at account 0,
    /// index 0 (design note v2.2 §5). The returned seed is the QUIP HD leaf,
    /// so `from_seed(&seed)` gives the same pair.
    ///
    /// Upstream's default derives a Substrate seed from the phrase's entropy;
    /// that is not used for hybrid keys. `generate_with_phrase` keeps its
    /// default (a fresh 12-word phrase, then this function).
    fn from_phrase(
        phrase: &str,
        password: Option<&str>,
    ) -> Result<(Self, Self::Seed), SecretStringError> {
        let leaf = quip_hd_leaf::<W>(phrase, password, 0, 0)?;
        Ok((Self::from_master_seed(&leaf)?, *leaf))
    }

    /// The key a secret URI selects under the Quip Substrate profile
    /// ([`super::suri`], design note v2.2 §3-§4). The returned seed is the
    /// key's master seed, so `from_seed(&seed)` gives the same pair.
    ///
    /// - A phrase (empty is `DEV_PHRASE`) is the QUIP HD leaf at
    ///   `account`/`index` from its junctions. `password_override` (the
    ///   keystore's password) takes precedence over the SURI's `///`.
    /// - `0x` + 64 hex digits is a raw seed, and its hard junctions apply the
    ///   HKDF junction. `password_override` does not apply, as upstream, so a
    ///   keystore opened with a password still loads raw-seed keys.
    ///
    /// Unlike upstream, a phrase's junctions are not `Pair::derive`:
    /// `from_phrase(p).derive(//1)` is not `from_string("p//1")`. Every
    /// error is an input-free variant, never `InvalidFormat`.
    fn from_string_with_seed(
        s: &str,
        password_override: Option<&str>,
    ) -> Result<(Self, Option<Self::Seed>), SecretStringError> {
        match super::suri::parse(s)? {
            super::suri::Suri::Phrase { phrase, passphrase, account, index } => {
                let leaf = quip_hd_leaf::<W>(
                    phrase,
                    password_override.or(passphrase),
                    account,
                    index,
                )?;
                Ok((Self::from_master_seed(&leaf)?, Some(*leaf)))
            }
            super::suri::Suri::Raw { seed, chain_codes } => {
                let path = chain_codes.into_iter().map(DeriveJunction::Hard);
                let mut derived_seed = Zeroizing::new([0u8; MASTER_SEED_LEN]);
                derive_master_seed(&seed, path, &mut derived_seed)
                    .map_err(|_| SecretStringError::InvalidPath)?;
                Ok((Self::from_master_seed(&derived_seed)?, Some(*derived_seed)))
            }
        }
    }

    fn from_seed_slice(seed: &[u8]) -> Result<Self, SecretStringError> {
        let seed = seed.try_into().map_err(|_| SecretStringError::InvalidSeedLength)?;
        Self::from_master_seed(seed)
    }

    #[cfg(any(feature = "std", feature = "full_crypto"))]
    fn sign(&self, message: &[u8]) -> Self::Signature {
        if super::LOCAL_V2_GENESIS {
            return self.sign_v2(message).expect("legacy Pair::sign requires a supported framed message length");
        }
        Signature::from_suite_signature(W::Suite::sign_deterministic(
            self.secret(),
            message,
            PAIR_SIGNATURE_CONTEXT,
            b"",
        ))
    }

    fn verify<M: AsRef<[u8]>>(sig: &Self::Signature, message: M, pubkey: &Self::Public) -> bool {
        if super::LOCAL_V2_GENESIS {
            return Self::verify_v2(sig, message.as_ref(), pubkey);
        }
        let Ok(public) = pubkey.to_suite_public() else {
            return false;
        };
        let Ok(signature) = sig.to_suite_signature() else {
            return false;
        };

        W::Suite::verify(&public, message.as_ref(), PAIR_SIGNATURE_CONTEXT, &signature)
    }

    fn public(&self) -> Self::Public {
        self.public.clone()
    }

    fn to_raw_vec(&self) -> Vec<u8> {
        self.seed.to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::substrate::{ed25519_fndsa512, ed25519_mldsa44, sr25519_fndsa512, sr25519_mldsa44};

    fn check_pair_versions<W, const PK: usize, const SIG: usize>(pair: Pair<W, PK, SIG>)
    where
        W: SubstrateSignatureScheme,
    {
        let message = b"authorization";
        let public = pair.public();
        let v1 = Signature::from_suite_signature(W::Suite::sign_deterministic(
            pair.secret(), message, PAIR_SIGNATURE_CONTEXT, b"",
        ));
        let v2 = pair.sign_v2(message).unwrap();

        assert_eq!(Pair::verify(&v1, message, &public), !cfg!(quip_local_v2_genesis));
        assert!(!Pair::verify_v2(&v1, message, &public));
        assert!(Pair::verify_v2(&v2, message, &public));
        assert_eq!(Pair::verify(&v2, message, &public), cfg!(quip_local_v2_genesis));
        assert_eq!(Pair::verify_v2(&pair.sign(message), message, &public), cfg!(quip_local_v2_genesis));
        assert!(!Pair::verify_v2(&v2, b"different message", &public));
        let pk = public.to_suite_public().unwrap();
        let signature = v2.to_suite_signature().unwrap();
        assert!(W::Suite::verify_v2(&pk, message, PAIR_SIGNATURE_CONTEXT, &signature));
        assert!(!W::Suite::verify_v2(&pk, message, b"", &signature));
    }

    #[test]
    fn substrate_pairs_require_the_selected_signature_version() {
        let seed = [37; MASTER_SEED_LEN];
        check_pair_versions(ed25519_mldsa44::Pair::from_seed(&seed));
        check_pair_versions(ed25519_fndsa512::Pair::from_seed(&seed));
        check_pair_versions(sr25519_mldsa44::Pair::from_seed(&seed));
        check_pair_versions(sr25519_fndsa512::Pair::from_seed(&seed));
    }
}
