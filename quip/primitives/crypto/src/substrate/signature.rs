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

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::{fmt, marker::PhantomData};

use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use scale_info::{build::Fields, Path, Type, TypeInfo};
use sp_application_crypto::RuntimePublic;
use sp_core::{
	crypto::{
		ByteArray, CryptoType, CryptoTypeId, Derive, DeriveError, DeriveJunction, PublicBytes,
		SecretStringError, SignatureBytes,
	},
	proof_of_possession::{NonAggregatable, ProofOfPossessionVerifier},
	Pair as _,
};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{HybridSignatureScheme, MASTER_SEED_LEN};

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
	type Suite: HybridSignatureScheme;

	/// Substrate crypto identifier for the wrapped scheme.
	const CRYPTO_ID: CryptoTypeId;

	/// The suite whose QUIP HD level and classical scheme a recovery phrase
	/// uses.
	const HD_SUITE: pqhybridsign::mnemonic::HybridSuite;
}

/// Length in bytes of a hybrid pair's seed: the 32-byte classical seed, then
/// the 32-byte post-quantum seed.
pub const COMPONENT_SEEDS_LEN: usize = 64;

/// A hybrid pair's seed: the classical seed, then the post-quantum seed.
///
/// `Pair::Seed` must implement `Default`, which a 64-byte array does not.
#[derive(Clone, Copy, PartialEq, Eq, Zeroize)]
pub struct ComponentSeeds(pub [u8; COMPONENT_SEEDS_LEN]);

impl Default for ComponentSeeds {
	fn default() -> Self {
		Self([0u8; COMPONENT_SEEDS_LEN])
	}
}

impl AsRef<[u8]> for ComponentSeeds {
	fn as_ref(&self) -> &[u8] {
		&self.0
	}
}

impl AsMut<[u8]> for ComponentSeeds {
	fn as_mut(&mut self) -> &mut [u8] {
		&mut self.0
	}
}

/// The QUIP HD index a phrase's junction path selects.
///
/// No junction is index 0. One hard junction written as a canonical decimal
/// below `2^31` is that index, so `phrase//1` pairs the classical account
/// `//1` with the post-quantum leaf at index 1. Any other path, such as
/// `//Alice` or `//polkadot//0`, is the low 31 bits of the little-endian
/// `blake2_256` of its junction chain codes.
fn quip_hd_index(paths: &[&str]) -> u32 {
	const HARDENED: u32 = 1 << 31;
	match paths {
		[] => 0,
		[one] => {
			let text = one.strip_prefix('/').unwrap_or(one);
			match text.parse::<u32>() {
				Ok(n) if n < HARDENED && n.to_string() == text => n,
				_ => hashed_index(paths),
			}
		},
		_ => hashed_index(paths),
	}
}

fn hashed_index(paths: &[&str]) -> u32 {
	let mut codes = Vec::with_capacity(paths.len() * 32);
	for path in paths {
		codes.extend_from_slice(DeriveJunction::from(*path).unwrap_inner().as_ref());
	}
	let digest = sp_crypto_hashing::blake2_256(&codes);
	u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]) & ((1 << 31) - 1)
}

/// The input-free error for an `AddressUri` parse error (GregoAI wp-2
/// G-001, design v2.1 item 2).
///
/// `AddressUriError` keeps a full copy of the secret URI, phrase and
/// password included, and `SecretStringError::InvalidFormat` carries it into
/// `Display` and `Debug`. Only the kind of error is kept, so a caller that
/// logs or prints a rejected secret URI shows none of it.
fn input_free(error: &sp_core::crypto::AddressUriError) -> SecretStringError {
	use sp_core::crypto::AddressUriError;
	match error {
		AddressUriError::InvalidCharacterInPhrase(_) => SecretStringError::InvalidPhrase,
		AddressUriError::InvalidCharacterInPass(_) => SecretStringError::InvalidPassword,
		AddressUriError::MissingCharacterInHardPath(_) |
		AddressUriError::MissingCharacterInSoftPath(_) => SecretStringError::InvalidPath,
	}
}

/// The component seeds of the key that `phrase` and its hard-junction `paths`
/// select. The classical seed is the Substrate secret URI `phrase//...`, as
/// `subkey` and polkadot.js derive it. The post-quantum seed is the QUIP HD
/// leaf at account 0 and [`quip_hd_index`]. `password` is both the Substrate
/// password and the BIP-39 passphrase.
fn phrase_component_seeds<W: SubstrateSignatureScheme>(
	phrase: &str,
	password: &str,
	paths: &[&str],
) -> Result<zeroize::Zeroizing<[u8; COMPONENT_SEEDS_LEN]>, SecretStringError> {
	use pqhybridsign::mnemonic::{self, HybridSuite};
	let mut path = String::new();
	for p in paths {
		if !p.starts_with('/') {
			return Err(SecretStringError::InvalidPath);
		}
		path.push('/');
		path.push_str(p);
	}
	let classical = match W::HD_SUITE {
		HybridSuite::EdMl44 | HybridSuite::EdFn512 => {
			mnemonic::substrate_ed25519_seed(phrase, password, &path)
		},
		HybridSuite::SrMl44 | HybridSuite::SrFn512 => {
			mnemonic::substrate_sr25519_seed(phrase, password, &path)
		},
	}
	.map_err(|e| match e {
		pqhybridsign::error::Error::InvalidMnemonic => SecretStringError::InvalidPhrase,
		_ => SecretStringError::InvalidPath,
	})?;
	let root = mnemonic::bip39_root_seed_from_mnemonic(phrase, password)
		.map_err(|_| SecretStringError::InvalidPhrase)?;
	let pq = mnemonic::pq_seed(&root, W::HD_SUITE, 0, quip_hd_index(paths))
		.map_err(|_| SecretStringError::InvalidPath)?;
	let mut seed = zeroize::Zeroizing::new([0u8; COMPONENT_SEEDS_LEN]);
	seed[..32].copy_from_slice(&classical[..]);
	seed[32..].copy_from_slice(&pq[..]);
	Ok(seed)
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

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize>
	From<Public<W, PUBLIC_LEN, SIGNATURE_LEN>> for InnerPublic<W, PUBLIC_LEN>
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
		f.debug_tuple("Public").field(&<Self as AsRef<[u8]>>::as_ref(self)).finish()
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

		Type::builder().path(Path::new("Signature", module_path!())).composite(fields)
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

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> AsRef<InnerSignature<W, SIGNATURE_LEN>>
	for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
{
	fn as_ref(&self) -> &InnerSignature<W, SIGNATURE_LEN> {
		&self.0
	}
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> AsMut<InnerSignature<W, SIGNATURE_LEN>>
	for Signature<W, PUBLIC_LEN, SIGNATURE_LEN>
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
		f.debug_tuple("Signature").field(&<Self as AsRef<[u8]>>::as_ref(self)).finish()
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

/// Generic hybrid keypair backed by its classical and post-quantum seeds.
///
/// A pair made from a 32-byte root seed also keeps that root, so hard
/// junctions can derive from it. A pair made from a recovery phrase has no
/// root: its junctions are part of the secret URI.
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
	seed: [u8; COMPONENT_SEEDS_LEN],
	root: Option<[u8; MASTER_SEED_LEN]>,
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
			root: self.root,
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
	/// Constructs the pair from a 32-byte root seed, split into its
	/// component seeds by the library's suite-separated HKDF.
	pub(crate) fn from_root_seed(root: &[u8; MASTER_SEED_LEN]) -> Result<Self, SecretStringError> {
		let (classical, pq) = W::Suite::component_seeds_from_root(root)
			.map_err(|_| SecretStringError::InvalidSeed)?;
		let mut pair = Self::from_component_seeds(&classical, &pq)?;
		pair.root = Some(*root);
		Ok(pair)
	}

	/// Constructs the pair from its classical and post-quantum seeds.
	pub(crate) fn from_component_seeds(
		classical: &[u8; 32],
		pq: &[u8; 32],
	) -> Result<Self, SecretStringError> {
		let (secret, public) = W::Suite::from_component_seeds(classical, pq)
			.map_err(|_| SecretStringError::InvalidSeed)?;
		let mut seed = [0u8; COMPONENT_SEEDS_LEN];
		seed[..32].copy_from_slice(classical);
		seed[32..].copy_from_slice(pq);
		Ok(Self { seed, root: None, secret, public: Public::from_suite_public(public) })
	}

	/// Signs `message` as `Pair::sign` does, and returns a signing failure
	/// instead of panicking (QPA-09).
	#[cfg(any(feature = "std", feature = "full_crypto"))]
	pub fn try_sign(
		&self,
		message: &[u8],
	) -> Result<Signature<W, PUBLIC_LEN, SIGNATURE_LEN>, crate::SigningError> {
		W::Suite::sign_deterministic(self.secret(), message, PAIR_SIGNATURE_CONTEXT, b"")
			.map(Signature::from_suite_signature)
	}

	/// Returns the cached suite secret key, expanded once at construction.
	#[cfg(any(feature = "std", feature = "full_crypto"))]
	pub(crate) fn secret(&self) -> &<W::Suite as HybridSignatureScheme>::SecretKey {
		&self.secret
	}
}

impl<W, const PUBLIC_LEN: usize, const SIGNATURE_LEN: usize> sp_core::crypto::Pair
	for Pair<W, PUBLIC_LEN, SIGNATURE_LEN>
where
	W: SubstrateSignatureScheme,
{
	type Public = Public<W, PUBLIC_LEN, SIGNATURE_LEN>;
	type Seed = ComponentSeeds;
	type Signature = Signature<W, PUBLIC_LEN, SIGNATURE_LEN>;
	type ProofOfPossession = Signature<W, PUBLIC_LEN, SIGNATURE_LEN>;

	/// Applies pqhybridsign's HKDF hard junctions to the pair's root seed.
	///
	/// Only a pair made from a root seed can derive. A phrase pair, or a
	/// soft junction, gives [`DeriveError::SoftKeyInPath`], the only error
	/// the trait has. The `seed` argument is not used: the root is the
	/// pair's own.
	fn derive<Iter: Iterator<Item = DeriveJunction>>(
		&self,
		path: Iter,
		_seed: Option<Self::Seed>,
	) -> Result<(Self, Option<Self::Seed>), DeriveError> {
		let mut codes = Vec::new();
		for junction in path {
			let DeriveJunction::Hard(code) = junction else {
				return Err(DeriveError::SoftKeyInPath);
			};
			codes.push(code);
		}
		if codes.is_empty() {
			let pair = Self::from_seed_slice(&self.to_raw_vec())
				.map_err(|_| DeriveError::SoftKeyInPath)?;
			return Ok((pair, Some(ComponentSeeds(self.seed))));
		}
		let root = self.root.as_ref().ok_or(DeriveError::SoftKeyInPath)?;
		let child = pqhybridsign::derive::derive_hard_junction_path(root, &codes)
			.map_err(|_| DeriveError::SoftKeyInPath)?;
		let pair = Self::from_root_seed(&child).map_err(|_| DeriveError::SoftKeyInPath)?;
		let seed = ComponentSeeds(pair.seed);
		Ok((pair, Some(seed)))
	}

	/// A 32-byte slice is a root seed, and a 64-byte slice is the classical
	/// and post-quantum seeds.
	fn from_seed_slice(seed: &[u8]) -> Result<Self, SecretStringError> {
		match seed.len() {
			MASTER_SEED_LEN => Self::from_root_seed(seed.try_into().expect("length checked; qed")),
			COMPONENT_SEEDS_LEN => Self::from_component_seeds(
				seed[..32].try_into().expect("length checked; qed"),
				seed[32..].try_into().expect("length checked; qed"),
			),
			_ => Err(SecretStringError::InvalidSeedLength),
		}
	}

	/// The key for an English BIP-39 phrase: the classical half as the
	/// Substrate account of the bare phrase, and the post-quantum half as
	/// QUIP HD account 0, index 0.
	fn from_phrase(
		phrase: &str,
		password: Option<&str>,
	) -> Result<(Self, Self::Seed), SecretStringError> {
		let seed = phrase_component_seeds::<W>(phrase, password.unwrap_or(""), &[])?;
		let pair = Self::from_seed_slice(&seed[..])?;
		Ok((pair, ComponentSeeds(*seed)))
	}

	/// The key a secret URI selects.
	///
	/// - A phrase (an empty one is `DEV_PHRASE`) gives the component seeds of
	///   [`phrase_component_seeds`] for its hard junctions. The keystore's `password_override`
	///   takes precedence over the URI's `///` password.
	/// - `0x` and 64 hex digits is a root seed, and its hard junctions apply pqhybridsign's HKDF
	///   junction.
	/// - `0x` and 128 hex digits is the two component seeds, with no junctions.
	fn from_string_with_seed(
		s: &str,
		password_override: Option<&str>,
	) -> Result<(Self, Option<Self::Seed>), SecretStringError> {
		let uri = sp_core::crypto::AddressUri::parse(s).map_err(|e| input_free(&e))?;
		let phrase = uri.phrase.unwrap_or(sp_core::crypto::DEV_PHRASE);
		if let Some(hex) = phrase.strip_prefix("0x") {
			if uri.pass.is_some() {
				return Err(SecretStringError::InvalidPassword);
			}
			let bytes = zeroize::Zeroizing::new(
				array_bytes::hex2bytes(hex).map_err(|_| SecretStringError::InvalidSeed)?,
			);
			let pair = Self::from_seed_slice(&bytes)?;
			let path = uri.paths.iter().map(|p| DeriveJunction::from(*p));
			return pair.derive(path, None).map_err(|_| SecretStringError::InvalidPath);
		}
		let password = password_override.or(uri.pass).unwrap_or("");
		let seed = phrase_component_seeds::<W>(phrase, password, &uri.paths)?;
		let pair = Self::from_seed_slice(&seed[..])?;
		Ok((pair, Some(ComponentSeeds(*seed))))
	}

	#[cfg(any(feature = "std", feature = "full_crypto"))]
	fn sign(&self, message: &[u8]) -> Self::Signature {
		// The context is fixed and short, and sr25519 accepts transcripts up
		// to u32::MAX bytes, so only a message the node cannot hold fails.
		// Callers that sign caller-chosen messages use `try_sign`.
		self.try_sign(message)
			.expect("a validated key signs any in-memory message; qed")
	}

	fn verify<M: AsRef<[u8]>>(sig: &Self::Signature, message: M, pubkey: &Self::Public) -> bool {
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

	/// The root seed of a pair made from one, or else the two component
	/// seeds. [`from_seed_slice`](Self::from_seed_slice) takes either.
	fn to_raw_vec(&self) -> Vec<u8> {
		match &self.root {
			Some(root) => root.to_vec(),
			None => self.seed.to_vec(),
		}
	}
}
