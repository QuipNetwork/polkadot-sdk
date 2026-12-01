// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// 	http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Primitives for BABE.
#![deny(warnings)]
#![forbid(unsafe_code, missing_docs, unused_variables, unused_imports)]
#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod digests;
pub mod inherents;

#[cfg(not(feature = "std"))]
use alloc::vec::Vec;
use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use scale_info::TypeInfo;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use sp_core::crypto::{VrfVersion, Wraps};
use sp_runtime::{traits::Header, ConsensusEngineId};

use crate::digests::{NextConfigDescriptor, NextEpochDescriptor};

pub use quip_crypto_primitives::substrate::sr25519_fndsa512::{
	VrfInput, VrfOutput, VrfSignData, VrfSignature,
};
/// Backward-compatible alias for BABE's VRF pre-output type.
pub type VrfPreOutput = VrfOutput;
/// Backward-compatible alias for BABE's VRF transcript/input type.
pub type VrfTranscript = VrfInput;

/// Key type for BABE module.
pub const KEY_TYPE: sp_core::crypto::KeyTypeId = sp_application_crypto::key_types::BABE;

mod app {
	use quip_crypto_primitives::substrate::sr25519_fndsa512 as hybrid;
	use sp_application_crypto::{app_crypto, key_types::BABE};
	app_crypto!(hybrid, BABE);
}

/// VRF context used for per-slot randomness generation.
pub const RANDOMNESS_VRF_CONTEXT: &[u8] = b"BabeVRFInOutContext";

/// VRF output length for per-slot randomness.
pub const RANDOMNESS_LENGTH: usize = 32;

/// Randomness type required by BABE operations.
pub type Randomness = [u8; RANDOMNESS_LENGTH];

/// A Babe authority keypair. Necessarily equivalent to the schnorrkel public key used in
/// the main Babe module. If that ever changes, then this must, too.
#[cfg(feature = "std")]
pub type AuthorityPair = app::Pair;

/// A Babe authority signature.
pub type AuthoritySignature = app::Signature;

/// A Babe authority identifier. Necessarily equivalent to the schnorrkel public key used in
/// the main Babe module. If that ever changes, then this must, too.
pub type AuthorityId = app::Public;

/// The `ConsensusEngineId` of BABE.
pub const BABE_ENGINE_ID: ConsensusEngineId = *b"BABE";

/// The length of the public key.
pub const PUBLIC_KEY_LENGTH: usize = <AuthorityId as sp_core::crypto::ByteArray>::LEN;

/// How many blocks to wait before running the median algorithm for relative time
/// This will not vary from chain to chain as it is not dependent on slot duration
/// or epoch length.
pub const MEDIAN_ALGORITHM_CARDINALITY: usize = 1200; // arbitrary suggestion by w3f-research.

/// The index of an authority.
pub type AuthorityIndex = u32;

pub use sp_consensus_slots::{Slot, SlotDuration};

/// An equivocation proof for multiple block authorships on the same slot (i.e. double vote).
pub type EquivocationProof<H> = sp_consensus_slots::EquivocationProof<H, AuthorityId>;

/// The weight of an authority.
// NOTE: we use a unique name for the weight to avoid conflicts with other
//       `Weight` types, since the metadata isn't able to disambiguate.
pub type BabeAuthorityWeight = u64;

/// The cumulative weight of a BABE block, i.e. sum of block weights starting
/// at this block until the genesis block.
///
/// Primary blocks have a weight of 1 whereas secondary blocks have a weight
/// of 0 (regardless of whether they are plain or vrf secondary blocks).
pub type BabeBlockWeight = u32;

// The dedicated local-v2 node and its embedded runtime start a fresh chain at epoch zero.
const FIRST_V2_EPOCH: Option<u64> =
	if quip_crypto_primitives::substrate::LOCAL_V2_GENESIS { Some(0) } else { None };

/// Build the BABE transcript using the protocol version for the slot's epoch.
pub fn make_vrf_transcript(randomness: &Randomness, slot: Slot, epoch: u64) -> VrfInput {
	make_vrf_transcript_with_activation(randomness, slot, epoch, FIRST_V2_EPOCH)
}

fn make_vrf_transcript_with_activation(
	randomness: &Randomness,
	slot: Slot,
	epoch: u64,
	first_v2_epoch: Option<u64>,
) -> VrfInput {
	let version = match first_v2_epoch {
		Some(first) if epoch >= first => VrfVersion::V2,
		_ => VrfVersion::V1,
	};
	quip_crypto_primitives::substrate::sr25519_fndsa512::babe::make_vrf_transcript(
		randomness, *slot, epoch,
	)
	.with_version(version)
}

/// Make VRF signing data suitable for BABE's protocol.
pub fn make_vrf_sign_data(randomness: &Randomness, slot: Slot, epoch: u64) -> VrfSignData {
	make_vrf_transcript(randomness, slot, epoch).into()
}

/// Derive protocol bytes from a verified BABE hybrid VRF proof.
pub fn make_vrf_bytes<const N: usize>(
	public: &<AuthorityId as Wraps>::Inner,
	context: &[u8],
	data: &VrfSignData,
	signature: &VrfSignature,
) -> Option<[u8; N]>
where
	[u8; N]: Default,
{
	quip_crypto_primitives::substrate::sr25519_fndsa512::make_bytes(public, context, data, signature)
}

/// Verify a primary slot proof and derive its little-endian BABE lottery score.
pub fn primary_slot_score(
	public: &<AuthorityId as Wraps>::Inner,
	data: &VrfSignData,
	signature: &VrfSignature,
) -> Option<u128> {
	make_vrf_bytes(public, b"substrate-babe-vrf", data, signature).map(u128::from_le_bytes)
}

/// An consensus log item for BABE.
#[derive(Decode, Encode, Clone, PartialEq, Eq)]
pub enum ConsensusLog {
	/// The epoch has changed. This provides information about the _next_
	/// epoch - information about the _current_ epoch (i.e. the one we've just
	/// entered) should already be available earlier in the chain.
	#[codec(index = 1)]
	NextEpochData(NextEpochDescriptor),
	/// Disable the authority with given index.
	#[codec(index = 2)]
	OnDisabled(AuthorityIndex),
	/// The epoch has changed, and the epoch after the current one will
	/// enact different epoch configurations.
	#[codec(index = 3)]
	NextConfigData(NextConfigDescriptor),
}

/// Configuration data used by the BABE consensus engine.
#[derive(Clone, PartialEq, Eq, Encode, Decode, Debug, TypeInfo)]
pub struct BabeConfigurationV1 {
	/// The slot duration in milliseconds for BABE. Currently, only
	/// the value provided by this type at genesis will be used.
	///
	/// Dynamic slot duration may be supported in the future.
	pub slot_duration: u64,

	/// The duration of epochs in slots.
	pub epoch_length: u64,

	/// A constant value that is used in the threshold calculation formula.
	/// Expressed as a rational where the first member of the tuple is the
	/// numerator and the second is the denominator. The rational should
	/// represent a value between 0 and 1.
	/// In the threshold formula calculation, `1 - c` represents the probability
	/// of a slot being empty.
	pub c: (u64, u64),

	/// The authorities for the genesis epoch.
	pub authorities: Vec<(AuthorityId, BabeAuthorityWeight)>,

	/// The randomness for the genesis epoch.
	pub randomness: Randomness,

	/// Whether this chain should run with secondary slots, which are assigned
	/// in round-robin manner.
	pub secondary_slots: bool,
}

impl From<BabeConfigurationV1> for BabeConfiguration {
	fn from(v1: BabeConfigurationV1) -> Self {
		Self {
			slot_duration: v1.slot_duration,
			epoch_length: v1.epoch_length,
			c: v1.c,
			authorities: v1.authorities,
			randomness: v1.randomness,
			allowed_slots: if v1.secondary_slots {
				AllowedSlots::PrimaryAndSecondaryPlainSlots
			} else {
				AllowedSlots::PrimarySlots
			},
		}
	}
}

/// Configuration data used by the BABE consensus engine.
#[derive(Clone, PartialEq, Eq, Encode, Decode, Debug, TypeInfo)]
pub struct BabeConfiguration {
	/// The slot duration in milliseconds for BABE. Currently, only
	/// the value provided by this type at genesis will be used.
	///
	/// Dynamic slot duration may be supported in the future.
	pub slot_duration: u64,

	/// The duration of epochs in slots.
	pub epoch_length: u64,

	/// A constant value that is used in the threshold calculation formula.
	/// Expressed as a rational where the first member of the tuple is the
	/// numerator and the second is the denominator. The rational should
	/// represent a value between 0 and 1.
	/// In the threshold formula calculation, `1 - c` represents the probability
	/// of a slot being empty.
	pub c: (u64, u64),

	/// The authorities
	pub authorities: Vec<(AuthorityId, BabeAuthorityWeight)>,

	/// The randomness
	pub randomness: Randomness,

	/// Type of allowed slots.
	pub allowed_slots: AllowedSlots,
}

impl BabeConfiguration {
	/// Convenience method to get the slot duration as a `SlotDuration` value.
	pub fn slot_duration(&self) -> SlotDuration {
		SlotDuration::from_millis(self.slot_duration)
	}
}

/// Types of allowed slots.
#[derive(
	Clone,
	Copy,
	PartialEq,
	Eq,
	Encode,
	Decode,
	DecodeWithMemTracking,
	Debug,
	MaxEncodedLen,
	TypeInfo,
)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum AllowedSlots {
	/// Only allow primary slots.
	PrimarySlots,
	/// Allow primary and secondary plain slots.
	PrimaryAndSecondaryPlainSlots,
	/// Allow primary and secondary VRF slots.
	PrimaryAndSecondaryVRFSlots,
}

impl AllowedSlots {
	/// Whether plain secondary slots are allowed.
	pub fn is_secondary_plain_slots_allowed(&self) -> bool {
		*self == Self::PrimaryAndSecondaryPlainSlots
	}

	/// Whether VRF secondary slots are allowed.
	pub fn is_secondary_vrf_slots_allowed(&self) -> bool {
		*self == Self::PrimaryAndSecondaryVRFSlots
	}
}

/// Configuration data used by the BABE consensus engine that may change with epochs.
#[derive(Clone, PartialEq, Eq, Encode, Decode, Debug, MaxEncodedLen, TypeInfo)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct BabeEpochConfiguration {
	/// A constant value that is used in the threshold calculation formula.
	/// Expressed as a rational where the first member of the tuple is the
	/// numerator and the second is the denominator. The rational should
	/// represent a value between 0 and 1.
	/// In the threshold formula calculation, `1 - c` represents the probability
	/// of a slot being empty.
	pub c: (u64, u64),

	/// Whether this chain should run with secondary slots, which are assigned
	/// in round-robin manner.
	pub allowed_slots: AllowedSlots,
}

impl Default for BabeEpochConfiguration {
	fn default() -> Self {
		Self { c: (1, 4), allowed_slots: AllowedSlots::PrimaryAndSecondaryVRFSlots }
	}
}

/// Verifies the equivocation proof by making sure that: both headers have
/// different hashes, are targeting the same slot, and have valid signatures by
/// the same authority.
pub fn check_equivocation_proof<H>(proof: EquivocationProof<H>) -> bool
where
	H: Header,
{
	use digests::*;
	use sp_application_crypto::Pair;

	let find_pre_digest =
		|header: &H| header.digest().logs().iter().find_map(|log| log.as_babe_pre_digest());

	let verify_seal_signature = |mut header: H, offender: &AuthorityId| {
		let seal = header.digest_mut().pop()?.as_babe_seal()?;
		let pre_hash = header.hash();

		if !app::Pair::verify(&seal, pre_hash.as_ref(), offender) {
			return None;
		}

		Some(())
	};

	let verify_proof = || {
		// we must have different headers for the equivocation to be valid
		if proof.first_header.hash() == proof.second_header.hash() {
			return None;
		}

		let first_pre_digest = find_pre_digest(&proof.first_header)?;
		let second_pre_digest = find_pre_digest(&proof.second_header)?;

		// both headers must be targeting the same slot and it must
		// be the same as the one in the proof.
		if proof.slot != first_pre_digest.slot() ||
			first_pre_digest.slot() != second_pre_digest.slot()
		{
			return None;
		}

		// both headers must have been authored by the same authority
		if first_pre_digest.authority_index() != second_pre_digest.authority_index() {
			return None;
		}

		// we finally verify that the expected authority has signed both headers and
		// that the signature is valid.
		verify_seal_signature(proof.first_header, &proof.offender)?;
		verify_seal_signature(proof.second_header, &proof.offender)?;

		Some(())
	};

	// NOTE: we isolate the verification code into an helper function that
	// returns `Option<()>` so that we can use `?` to deal with any intermediate
	// errors and discard the proof as invalid.
	verify_proof().is_some()
}

/// An opaque type used to represent the key ownership proof at the runtime API
/// boundary. The inner value is an encoded representation of the actual key
/// ownership proof which will be parameterized when defining the runtime. At
/// the runtime API boundary this type is unknown and as such we keep this
/// opaque representation, implementors of the runtime API will have to make
/// sure that all usages of `OpaqueKeyOwnershipProof` refer to the same type.
#[derive(Decode, Encode, PartialEq, TypeInfo)]
pub struct OpaqueKeyOwnershipProof(Vec<u8>);
impl OpaqueKeyOwnershipProof {
	/// Create a new `OpaqueKeyOwnershipProof` using the given encoded
	/// representation.
	pub fn new(inner: Vec<u8>) -> OpaqueKeyOwnershipProof {
		OpaqueKeyOwnershipProof(inner)
	}

	/// Try to decode this `OpaqueKeyOwnershipProof` into the given concrete key
	/// ownership proof type.
	pub fn decode<T: Decode>(self) -> Option<T> {
		Decode::decode(&mut &self.0[..]).ok()
	}
}

/// BABE epoch information
#[derive(Decode, Encode, PartialEq, Eq, Clone, Debug, TypeInfo)]
pub struct Epoch {
	/// The epoch index.
	pub epoch_index: u64,
	/// The starting slot of the epoch.
	pub start_slot: Slot,
	/// The duration of this epoch.
	pub duration: u64,
	/// The authorities and their weights.
	pub authorities: Vec<(AuthorityId, BabeAuthorityWeight)>,
	/// Randomness for this epoch.
	pub randomness: Randomness,
	/// Configuration of the epoch.
	pub config: BabeEpochConfiguration,
}

/// Returns the epoch index the given slot belongs to.
pub fn epoch_index(slot: Slot, genesis_slot: Slot, epoch_duration: u64) -> u64 {
	*slot.saturating_sub(genesis_slot) / epoch_duration
}

/// Returns the first slot at the given epoch index.
pub fn epoch_start_slot(epoch_index: u64, genesis_slot: Slot, epoch_duration: u64) -> Slot {
	// (epoch_index * epoch_duration) + genesis_slot

	const PROOF: &str = "slot number is u64; it should relate in some way to wall clock time; \
						 if u64 is not enough we should crash for safety; qed.";

	epoch_index
		.checked_mul(epoch_duration)
		.and_then(|slot| slot.checked_add(*genesis_slot))
		.expect(PROOF)
		.into()
}

sp_api::decl_runtime_apis! {
	/// API necessary for block authorship with BABE.
	#[api_version(2)]
	pub trait BabeApi {
		/// Return the configuration for BABE.
		fn configuration() -> BabeConfiguration;

		/// Return the configuration for BABE. Version 1.
		#[changed_in(2)]
		fn configuration() -> BabeConfigurationV1;

		/// Returns the slot that started the current epoch.
		fn current_epoch_start() -> Slot;

		/// Returns information regarding the current epoch.
		fn current_epoch() -> Epoch;

		/// Returns information regarding the next epoch (which was already
		/// previously announced).
		fn next_epoch() -> Epoch;

		/// Generates a proof of key ownership for the given authority in the
		/// current epoch. An example usage of this module is coupled with the
		/// session historical module to prove that a given authority key is
		/// tied to a given staking identity during a specific session. Proofs
		/// of key ownership are necessary for submitting equivocation reports.
		/// NOTE: even though the API takes a `slot` as parameter the current
		/// implementations ignores this parameter and instead relies on this
		/// method being called at the correct block height, i.e. any point at
		/// which the epoch for the given slot is live on-chain. Future
		/// implementations will instead use indexed data through an offchain
		/// worker, not requiring older states to be available.
		fn generate_key_ownership_proof(
			slot: Slot,
			authority_id: AuthorityId,
		) -> Option<OpaqueKeyOwnershipProof>;

		/// Submits an unsigned extrinsic to report an equivocation. The caller
		/// must provide the equivocation proof and a key ownership proof
		/// (should be obtained using `generate_key_ownership_proof`). The
		/// extrinsic will be unsigned and should only be accepted for local
		/// authorship (not to be broadcast to the network). This method returns
		/// `None` when creation of the extrinsic fails, e.g. if equivocation
		/// reporting is disabled for the given runtime (i.e. this method is
		/// hardcoded to return `None`). Only useful in an offchain context.
		fn submit_report_equivocation_unsigned_extrinsic(
			equivocation_proof: EquivocationProof<Block::Header>,
			key_owner_proof: OpaqueKeyOwnershipProof,
		) -> Option<()>;
	}
}

#[cfg(all(test, feature = "std"))]
mod tests {
	use super::*;
	use sp_core::crypto::{ByteArray, Pair as _};

	#[test]
	fn configured_babe_version_applies_from_genesis() {
		use sp_core::crypto::{VrfPublic, VrfSecret};

		let pair = AuthorityPair::from_seed(&[42; 32]);
		let public = pair.public();
		let key = public.as_inner_ref();
		let required = if cfg!(quip_local_v2_genesis) { VrfVersion::V2 } else { VrfVersion::V1 };
		for epoch in [0, 1, u64::MAX] {
			let data = make_vrf_sign_data(&[17; RANDOMNESS_LENGTH], 91.into(), epoch);
			for version in [VrfVersion::V1, VrfVersion::V2] {
				let signer = data.input().clone().with_version(version).into();
				let proof = VrfSecret::vrf_sign(pair.as_ref(), &signer);
				let expected = version == required;
				assert_eq!(key.vrf_verify(&data, &proof), expected);
				assert_eq!(primary_slot_score(key, &data, &proof).is_some(), expected);
				assert_eq!(
					make_vrf_bytes::<RANDOMNESS_LENGTH>(key, RANDOMNESS_VRF_CONTEXT, &data, &proof)
						.is_some(),
					expected,
				);
			}
		}
	}

	#[test]
	fn slot_score_and_randomness_obey_the_epoch_boundary() {
		use quip_crypto_primitives::{substrate::sr25519_fndsa512::babe, HybridVrf};
		use sp_core::crypto::{VrfPublic, VrfSecret};
		use VrfVersion::{V1, V2};

		let pair = AuthorityPair::from_seed(&[42; 32]);
		let public = pair.public();
		let randomness = [17; RANDOMNESS_LENGTH];
		for (activation, epoch, expected) in [
			(None, u64::MAX, V1),
			(Some(0), 0, V2),
			(Some(5), 4, V1),
			(Some(5), 5, V2),
			(Some(5), 9, V2),
		] {
			let slot = 91.into();
			let verifier: VrfSignData =
				make_vrf_transcript_with_activation(&randomness, slot, epoch, activation).into();
			let input = babe::make_vrf_transcript(&randomness, *slot, epoch);
			let signer = input.clone().with_version(expected);
			let proof = VrfSecret::vrf_sign(pair.as_ref(), &signer.clone().into());
			let key = public.as_inner_ref();
			assert_eq!(verifier.input().version(), expected);
			assert!(key.vrf_verify(&verifier, &proof));
			assert_eq!(
				primary_slot_score(key, &verifier, &proof),
				Some(u128::from_le_bytes(pair.as_ref().make_bytes(b"substrate-babe-vrf", &signer))),
			);
			assert_eq!(
				make_vrf_bytes::<RANDOMNESS_LENGTH>(key, RANDOMNESS_VRF_CONTEXT, &verifier, &proof),
				Some(pair.as_ref().make_bytes(RANDOMNESS_VRF_CONTEXT, &signer)),
			);

			let other = if expected == V1 { V2 } else { V1 };
			let other_proof = VrfSecret::vrf_sign(pair.as_ref(), &input.with_version(other).into());
			assert!(!key.vrf_verify(&verifier, &other_proof));
			assert_eq!(primary_slot_score(key, &verifier, &other_proof), None);
			assert_eq!(
				make_vrf_bytes::<RANDOMNESS_LENGTH>(
					key, RANDOMNESS_VRF_CONTEXT, &verifier, &other_proof,
				),
				None,
			);
		}
	}

	/// The app key resolves a secret URI as its inner hybrid pair does,
	/// junctions included (`app_crypto_pair_common!` forwards
	/// `from_string_with_seed`).
	#[test]
	fn authority_pair_from_string_matches_the_inner_pair() {
		use quip_crypto_primitives::substrate::sr25519_fndsa512 as hybrid;
		let legal = "legal winner thank year wave sausage worth useful legal winner thank yellow";
		for suri in [
			"//Alice".to_owned(),
			format!("{legal}//1"),
			format!("{legal}//1//7///pw"),
			format!("0x{}//1", "2a".repeat(32)),
		] {
			let app = AuthorityPair::from_string(&suri, None).expect("app pair");
			let inner = hybrid::Pair::from_string(&suri, None).expect("inner pair");
			assert_eq!(app.public().to_raw_vec(), inner.public().to_raw_vec(), "{suri}");
		}
	}
}
