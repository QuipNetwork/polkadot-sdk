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

//! The node/runtime consumption interface: what the runtime asks the node to fetch
//! ([`ConsumedStreams`], via the `consumed_streams()` runtime API) and what the node delivers in
//! the messaging inherent ([`MessagingInherentData`] and [`LossyRead`]).
//!
//! Both sides are keyed by the consumer-side typed IDs ([`InChannelId`], [`OutChannelId`]), one
//! map per stream kind, so kind/discipline mismatches and duplicate entries
//! for the same stream are unrepresentable.
//!
//! The inherent carries payloads and placement hints (`LossyRead::frontier`). No roots, no proofs.
//! The runtime verifies by recomputation: hash payloads into leaves, append to the frontier, and
//! record the interval for the candidate's lift to bind.

use alloc::{collections::BTreeMap, vec::Vec};
use codec::{Compact, Decode, DecodeWithMemTracking, Encode, Error as CodecError, Input};
use scale_info::TypeInfo;

use crate::channel::{InChannelId, OutChannelId};
use cumulus_primitives_spec_messaging::{MessagePosition, MmrFrontier};

/// Key of the messaging inherent in `InherentData`.
pub const INHERENT_IDENTIFIER: sp_inherents::InherentIdentifier = *b"specmsg0";

pub type Payload = Vec<u8>;

/// Everything the inherent provider should fetch, and from which position on, as returned by
/// `consumed_streams()`. Field-for-field the shape of [`MessagingInherentData`].
#[derive(Clone, Encode, Decode, DecodeWithMemTracking, PartialEq, Eq, Debug, TypeInfo, Default)]
pub struct ConsumedStreams {
	/// Inbound channels to consume (watched and with delivery-queue room), mapped to the stored
	/// frontier. Its `leaf_count()` is the fetch cursor, and fetch responses must match the
	/// frontier.
	pub channels: BTreeMap<InChannelId, MmrFrontier>,
	/// Outbound channels whose recipient's register should be read, mapped to the cursor
	/// (the position after the last applied register).
	pub registers: BTreeMap<OutChannelId, MessagePosition>,
}

impl ConsumedStreams {
	pub fn is_empty(&self) -> bool {
		self.channels.is_empty() && self.registers.is_empty()
	}

	pub fn len(&self) -> usize {
		self.channels.len() + self.registers.len()
	}
}

/// A register head and the stream frontier immediately before it.
///
/// Trust-free: a false `frontier` yields an endpoint no lift can bind.
#[derive(Clone, Encode, Decode, DecodeWithMemTracking, PartialEq, Eq, Debug, TypeInfo, Default)]
pub struct LossyRead {
	pub frontier: MmrFrontier,
	pub payload: Payload,
}

/// The messaging inherent: this block's consumption, keyed by the typed consumer-side IDs.
///
/// Both the node's offer (`InherentData`) and the extrinsic `create_inherent` builds from it use
/// this type. `Decode` enforces strictly increasing keys in every map, rejecting unsorted or
/// duplicate entries that SCALE's default `BTreeMap` decode would silently accept.
#[derive(Clone, Encode, PartialEq, Eq, Debug, TypeInfo, Default)]
pub struct MessagingInherentData {
	/// Prefix discipline: the sender's next messages on the channel, in order, appended to the
	/// `InChannels` entry's frontier.
	pub channels: BTreeMap<InChannelId, Vec<Payload>>,
	/// Register reads on our outbound channels' `Ack` streams (lossy discipline).
	pub registers: BTreeMap<OutChannelId, LossyRead>,
}

impl MessagingInherentData {
	/// Whether this block consumed nothing. Then no inherent is placed.
	pub fn is_empty(&self) -> bool {
		self.channels.is_empty() && self.registers.is_empty()
	}

	/// Total number of streams touched across both maps.
	pub fn len(&self) -> usize {
		self.channels.len() + self.registers.len()
	}
}

// Copy of codec's private btree_utils::mem_size_of_btree.
fn mem_size_of_btree<T>(len: u32) -> usize {
	use core::mem::size_of;

	const B: usize = 6;
	const CAPACITY: usize = 2 * B - 1;
	const MIN_LEN_AFTER_SPLIT: usize = B - 1;

	if len == 0 {
		return 0;
	}
	let leaf_node_size = size_of::<(usize, u16, u16, [T; CAPACITY])>();
	let internal_node_size = leaf_node_size + size_of::<[usize; 2 * B]>();
	if len as usize <= CAPACITY {
		return leaf_node_size;
	}
	let num_nodes = (len as usize)
		.div_ceil((CAPACITY + MIN_LEN_AFTER_SPLIT) * 2 / 3)
		.saturating_add(1);
	num_nodes.saturating_mul(internal_node_size)
}

fn decode_strict_map<K: Decode + Ord, V: Decode, I: Input>(
	input: &mut I,
) -> Result<BTreeMap<K, V>, CodecError> {
	let Compact(len) = Compact::<u32>::decode(input)?;
	input.descend_ref()?;
	let result = (|| {
		input.on_before_alloc_mem(mem_size_of_btree::<(K, V)>(len))?;
		let mut map = BTreeMap::new();
		for _ in 0..len {
			let (key, value) = <(K, V)>::decode(input)?;
			if map.last_key_value().is_some_and(|(previous, _)| previous >= &key) {
				return Err("MessagingInherentData: map keys must be strictly increasing".into());
			}
			map.insert(key, value);
		}
		Ok(map)
	})();
	input.ascend_ref();
	result
}

impl Decode for MessagingInherentData {
	fn decode<I: Input>(input: &mut I) -> Result<Self, CodecError> {
		Ok(Self { channels: decode_strict_map(input)?, registers: decode_strict_map(input)? })
	}
}

impl DecodeWithMemTracking for MessagingInherentData {}

/// Node side. Places the data under [`INHERENT_IDENTIFIER`], or nothing when empty, so a block that
/// fetched nothing carries no inherent call.
#[cfg(feature = "std")]
#[async_trait::async_trait]
impl sp_inherents::InherentDataProvider for MessagingInherentData {
	async fn provide_inherent_data(
		&self,
		inherent_data: &mut sp_inherents::InherentData,
	) -> Result<(), sp_inherents::Error> {
		if self.is_empty() {
			return Ok(());
		}
		inherent_data.put_data(INHERENT_IDENTIFIER, self)
	}

	async fn try_handle_error(
		&self,
		_: &sp_inherents::InherentIdentifier,
		_: &[u8],
	) -> Option<Result<(), sp_inherents::Error>> {
		// An import-time error on this inherent invalidates the block.
		None
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use polkadot_parachain_primitives::primitives::Id as ParaId;

	fn sample_inherent() -> MessagingInherentData {
		let in_id = InChannelId { sender: ParaId::from(1000), domain: 0, num: 1 };
		let out_id = OutChannelId { recipient: ParaId::from(2000), domain: 0, num: 0 };
		MessagingInherentData {
			channels: BTreeMap::from([(in_id, alloc::vec![alloc::vec![1, 2, 3]])]),
			registers: BTreeMap::from([(
				out_id,
				LossyRead { frontier: MmrFrontier::new(), payload: alloc::vec![4] },
			)]),
		}
	}

	#[test]
	fn empty_data_places_no_inherent_and_non_empty_round_trips() {
		use sp_inherents::InherentDataProvider;
		let mut inherent_data = sp_inherents::InherentData::new();
		futures::executor::block_on(
			MessagingInherentData::default().provide_inherent_data(&mut inherent_data),
		)
		.expect("providing empty data succeeds");
		assert_eq!(
			inherent_data.get_data::<MessagingInherentData>(&INHERENT_IDENTIFIER).unwrap(),
			None,
			"absent = consumed nothing"
		);

		let data = sample_inherent();
		let mut inherent_data = sp_inherents::InherentData::new();
		futures::executor::block_on(data.provide_inherent_data(&mut inherent_data))
			.expect("providing data succeeds");
		assert_eq!(
			inherent_data.get_data::<MessagingInherentData>(&INHERENT_IDENTIFIER).unwrap(),
			Some(data)
		);
	}

	#[test]
	fn inherent_round_trips_and_rejects_unsorted_or_duplicate_keys() {
		let data = sample_inherent();
		assert_eq!(MessagingInherentData::decode(&mut &data.encode()[..]).unwrap(), data);
		assert_eq!(data.len(), 2);

		let a = InChannelId { sender: ParaId::from(1000), domain: 0, num: 0 };
		let b = InChannelId { sender: ParaId::from(2000), domain: 0, num: 0 };

		// Unsorted channel keys must fail decode.
		let unsorted = (
			alloc::vec![(b, alloc::vec![alloc::vec![1u8]]), (a, alloc::vec![alloc::vec![2u8]])],
			Vec::<(OutChannelId, LossyRead)>::new(),
		)
			.encode();
		assert!(MessagingInherentData::decode(&mut &unsorted[..]).is_err());

		// Duplicate channel keys must fail decode.
		let duplicate = (
			alloc::vec![(a, alloc::vec![alloc::vec![1u8]]), (a, alloc::vec![alloc::vec![2u8]])],
			Vec::<(OutChannelId, LossyRead)>::new(),
		)
			.encode();
		assert!(MessagingInherentData::decode(&mut &duplicate[..]).is_err());
	}

	#[test]
	fn register_keys_must_strictly_increase() {
		let o1 = OutChannelId { recipient: ParaId::from(1000), domain: 0, num: 0 };
		let o2 = OutChannelId { recipient: ParaId::from(2000), domain: 0, num: 0 };
		let read = LossyRead::default();
		let no_channels = Vec::<(InChannelId, Vec<Payload>)>::new;

		for registers in [vec![(o2, read.clone()), (o1, read.clone())], vec![(o1, read.clone()); 2]]
		{
			let bytes = (no_channels(), registers).encode();
			assert!(MessagingInherentData::decode(&mut &bytes[..]).is_err());
		}
	}

	#[test]
	fn inherent_memory_limit_accounts_for_map_nodes() {
		use codec::DecodeWithMemLimit;

		let key = InChannelId { sender: ParaId::from(1000), domain: 0, num: 0 };
		let data = MessagingInherentData {
			channels: BTreeMap::from([(key, Vec::new())]),
			..Default::default()
		};
		let encoded = data.encode();
		let vec_bytes = data.channels.len() * core::mem::size_of::<(InChannelId, Vec<Payload>)>();
		let map_bytes =
			mem_size_of_btree::<(InChannelId, Vec<Payload>)>(data.channels.len() as u32);
		let small_limit = vec_bytes + 1;
		assert!(small_limit < map_bytes);
		assert!(Vec::<(InChannelId, Vec<Payload>)>::decode_with_mem_limit(
			&mut &encoded[..],
			small_limit,
		)
		.is_ok());
		assert!(
			MessagingInherentData::decode_with_mem_limit(&mut &encoded[..], small_limit).is_err()
		);
		assert!(MessagingInherentData::decode_with_mem_limit(&mut &encoded[..], map_bytes).is_err());
		assert_eq!(
			MessagingInherentData::decode_with_mem_limit(&mut &encoded[..], map_bytes + 1)
				.expect("the limit exceeds the map estimate; qed"),
			data,
		);
	}

	#[test]
	fn strict_map_balances_depth_on_success_and_errors() {
		struct TrackedInput<'a> {
			bytes: &'a [u8],
			depth: usize,
			fail_allocation: bool,
		}

		impl Input for TrackedInput<'_> {
			fn remaining_len(&mut self) -> Result<Option<usize>, CodecError> {
				self.bytes.remaining_len()
			}

			fn read(&mut self, into: &mut [u8]) -> Result<(), CodecError> {
				self.bytes.read(into)
			}

			fn descend_ref(&mut self) -> Result<(), CodecError> {
				self.depth += 1;
				Ok(())
			}

			fn ascend_ref(&mut self) {
				self.depth -= 1;
			}

			fn on_before_alloc_mem(&mut self, _: usize) -> Result<(), CodecError> {
				if self.fail_allocation {
					return Err("allocation rejected".into());
				}
				Ok(())
			}
		}

		let valid = vec![(1u8, 0u8)].encode();
		let mut input = TrackedInput { bytes: &valid, depth: 0, fail_allocation: false };
		assert_eq!(
			decode_strict_map::<u8, u8, _>(&mut input)
				.expect("the encoded map is ordered and complete; qed"),
			BTreeMap::from([(1, 0)])
		);
		assert_eq!(input.depth, 0);

		for (bytes, fail_allocation) in [
			(valid, true),
			(Compact(1u32).encode(), false),
			(vec![(2u8, 0u8), (1, 0)].encode(), false),
			(vec![(1u8, 0u8), (1, 0)].encode(), false),
		] {
			let mut input = TrackedInput { bytes: &bytes, depth: 0, fail_allocation };
			assert!(decode_strict_map::<u8, u8, _>(&mut input).is_err());
			assert_eq!(input.depth, 0);
		}
	}

	#[test]
	fn inherent_frozen_layout() {
		let empty_frontier = [0u8, 0, 0, 0, 0, 0, 0, 0, 0x00]; // leaf count 0, no peaks
		let read = LossyRead { frontier: MmrFrontier::new(), payload: alloc::vec![4] };
		let read_bytes = [&empty_frontier[..], &[0x04, 0x04]].concat();
		assert_eq!(read.encode(), read_bytes);

		let data = sample_inherent();
		let expected = [
			// channels: 1 entry, `InChannelId { 1000, 0, 1 }`, one 3-byte payload
			&[0x04, 0xE8, 0x03, 0, 0, 0x00, 0x01, 0x00, 0x04, 0x0C, 1, 2, 3][..],
			// registers: 1 entry, `OutChannelId { 2000, 0, 0 }`, then the read
			&[0x04, 0xD0, 0x07, 0, 0, 0x00, 0x00, 0x00],
			&empty_frontier,
			&[0x04, 0x04],
		]
		.concat();
		assert_eq!(data.encode(), expected);
		assert_eq!(MessagingInherentData::decode(&mut &expected[..]).unwrap(), data);
	}
}
