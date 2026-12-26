// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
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

//! Primitives for the Speculative Messaging protocol.
//!
//! A sender parachain keeps each outgoing stream as an MMR and commits all stream roots as one
//! `StreamsRoot` (a keyed trie). Messages travel between collators; the relay chain only checks
//! that each receiver's `Requires` matches a sender's `Provides`.
//!
//! The relay-visible types (`StreamsRoot`, `RequiresSet`) are in `polkadot-primitives`. This crate
//! has the parachain-side types for queue origins, commitments and lift verification.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod channel;
pub mod lift;
pub mod mmr;
pub mod stream;
pub mod streams_root;

#[cfg(test)]
mod adversarial_tests;
#[cfg(test)]
mod conformance_vectors;
#[cfg(test)]
mod test_utils;

pub use channel::InboundQueueId;
pub use lift::{
	build_requires, build_requires_entry, stitch, ConsumptionRecord, Interval, LiftError,
	LiftsBySource, RequiresLift, SourceStreams,
};
pub use mmr::{
	leaf_hash, leaf_hash_with_version, FrontierFull, MessagePosition, MmrExtensionProof,
	MmrFrontier, MmrRoot, ProofError,
};
pub use stream::{StreamId, STREAM_ID_LEN};
pub use streams_root::{
	InnerNode, NodeKey, NodeLookup, NodeStore, StreamProof, StreamsRoot, StreamsTree, TreeChild,
	TreeError, TreeRootEntry,
};

/// How `parachain-system` reads a block's consumption record without depending on the messaging
/// pallet. `()` records nothing and rejects V3 PoVs.
pub trait ProvideConsumptionRecord {
	/// Whether the parachain accepts V3 PoVs carrying speculative-messaging lifts.
	/// If a candidate records consumption, its collator must supply matching lifts in a V3 PoV.
	/// `validate_block` rejects the candidate if those lifts are missing or invalid.
	const ENABLED: bool;

	/// The block's consumption record: what the messaging inherent did. The `validate_block`
	/// wrapper calls it after executing each block of a bundle. It must read only storage the
	/// block wrote, since the PoV holds no other proof nodes.
	fn consumption_record() -> ConsumptionRecord;
}

impl ProvideConsumptionRecord for () {
	const ENABLED: bool = false;

	fn consumption_record() -> ConsumptionRecord {
		ConsumptionRecord::default()
	}
}

/// The hash function for all of speculative messaging: leaves, MMR merges, stream and
/// commitment-tree roots. A protocol constant. Changing it is a consensus break, so nothing here
/// is generic over it.
pub type SpecHasher = sp_runtime::traits::BlakeTwo256;

// Domain tags. Each hash preimage starts with one, so a node in one role can never collide with a
// node in another.

/// MMR leaf.
pub const LEAF_TAG: u8 = 0x1;

/// MMR inner node.
pub const INNER_TAG: u8 = 0x2;

/// MMR peak bagging.
pub const PEAK_TAG: u8 = 0x3;

/// Stream root ([`mmr::MmrRoot::from_bag`]).
pub const ROOT_TAG: u8 = 0x4;

/// Commitment-tree leaf. It binds the full `StreamId` key.
pub const TREE_LEAF_TAG: u8 = 0x5;

/// Commitment-tree inner node. It binds its split bit.
pub const TREE_INNER_TAG: u8 = 0x6;

/// Leaf preimage version. Versions are hash-disjoint, so the layout can change without old leaves
/// colliding with new ones.
pub const LEAF_VERSION: u8 = 0x0;

/// Engine id of the header digest carrying a block's `StreamsRoot`, deposited only by blocks that
/// send.
pub const SPMS_ENGINE_ID: sp_runtime::ConsensusEngineId = *b"SPMS";
