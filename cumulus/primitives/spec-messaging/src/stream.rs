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

//! `StreamId`: the parachain-structured stream key.
//!
//! Each stream a chain maintains is one MMR keyed by a `StreamId`. The relay chain never sees an
//! id; only the `StreamsRoot` reaches it. Ids live in tree paths, proofs and networking. The full
//! stream key is `(sender ParaId, StreamId)`, with the sender implicit in its own candidate.
//!
//! # Tree key (consensus-critical, frozen)
//!
//! [`StreamId::to_bytes`] is the commitment-tree key. It is big-endian, so `Ord` equals the key's
//! byte order: kinds cluster and sequential ids are neighbours.

use codec::{Decode, DecodeWithMemTracking, Encode, Error as CodecError, MaxEncodedLen};
use polkadot_parachain_primitives::primitives::Id as ParaId;
use scale_info::TypeInfo;

pub const STREAM_ID_LEN: usize = 8;

/// A parachain-structured stream key.
///
/// `recipient` is the party that reads the stream: a channel's messages are for the recipient, an
/// ack register is for the chain it grants credit to.
///
/// SCALE variant indices follow the tree key's kind bytes.
#[derive(
	Clone,
	Copy,
	PartialEq,
	Eq,
	PartialOrd,
	Ord,
	Hash,
	Debug,
	Encode,
	Decode,
	DecodeWithMemTracking,
	MaxEncodedLen,
	TypeInfo,
)]
pub enum StreamId {
	/// Ordered, flow-controlled, guaranteed, unidirectional channel to `recipient`.
	#[codec(index = 0)]
	Channel { recipient: ParaId, domain: u8, num: u16 },
	/// The receiver's lossy confirmation register for a channel, addressed to `recipient` (the
	/// sender).
	#[codec(index = 1)]
	Ack { recipient: ParaId, domain: u8, num: u16 },
}

impl StreamId {
	/// The commitment-tree key.
	pub fn to_bytes(&self) -> [u8; STREAM_ID_LEN] {
		let mut out = [0u8; STREAM_ID_LEN];
		match self {
			StreamId::Channel { recipient, domain, num } => {
				out[0] = 0x00;
				out[1..5].copy_from_slice(&u32::from(*recipient).to_be_bytes());
				out[5] = *domain;
				out[6..8].copy_from_slice(&num.to_be_bytes());
			},
			StreamId::Ack { recipient, domain, num } => {
				out[0] = 0x01;
				out[1..5].copy_from_slice(&u32::from(*recipient).to_be_bytes());
				out[5] = *domain;
				out[6..8].copy_from_slice(&num.to_be_bytes());
			},
		}
		out
	}

	/// The inverse of [`Self::to_bytes`]. Returns `Err` if the kind is reserved.
	pub fn from_bytes(bytes: [u8; STREAM_ID_LEN]) -> Result<Self, CodecError> {
		let [kind, rest @ ..] = bytes;
		let recipient = || ParaId::from(u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]));
		match kind {
			0x00 => Ok(StreamId::Channel {
				recipient: recipient(),
				domain: rest[4],
				num: u16::from_be_bytes([rest[5], rest[6]]),
			}),
			0x01 => Ok(StreamId::Ack {
				recipient: recipient(),
				domain: rest[4],
				num: u16::from_be_bytes([rest[5], rest[6]]),
			}),
			_ => Err(CodecError::from("StreamId: reserved/unknown kind")),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sample_ids() -> Vec<StreamId> {
		vec![
			StreamId::Channel { recipient: ParaId::from(1000), domain: 0, num: 0 },
			StreamId::Channel { recipient: ParaId::from(1000), domain: 0, num: 1 },
			StreamId::Channel { recipient: ParaId::from(1000), domain: 1, num: 0 },
			StreamId::Channel { recipient: ParaId::from(2000), domain: 0, num: 0 },
			StreamId::Ack { recipient: ParaId::from(1000), domain: 0, num: 0 },
		]
	}

	#[test]
	fn tree_key_layout_is_exact() {
		assert_eq!(
			StreamId::Channel { recipient: ParaId::from(2000), domain: 0, num: 0 }.to_bytes(),
			[0x00, 0x00, 0x00, 0x07, 0xD0, 0x00, 0x00, 0x00],
		);
		assert_eq!(
			StreamId::Ack { recipient: ParaId::from(1000), domain: 0, num: 5 }.to_bytes(),
			[0x01, 0x00, 0x00, 0x03, 0xE8, 0x00, 0x00, 0x05],
		);
	}

	#[test]
	fn from_bytes_inverts_to_bytes() {
		for id in sample_ids() {
			assert_eq!(StreamId::from_bytes(id.to_bytes()).unwrap(), id);
		}
	}

	#[test]
	fn both_encodings_reject_reserved_kinds() {
		for kind in 2..=u8::MAX {
			let mut wire = [0; 9];
			wire[0] = kind;
			wire[1] = 0x80;
			assert!(StreamId::decode(&mut &wire[..]).is_err());
			assert!(
				StreamId::from_bytes([kind, 0, 0, 0, 0, 0, 0, 0]).is_err(),
				"reserved kind {kind:#x} must reject"
			);
		}
	}

	#[test]
	fn decode_round_trips() {
		for id in sample_ids() {
			let encoded = id.encode();
			assert!(encoded.len() <= StreamId::max_encoded_len());
			assert_eq!(StreamId::decode(&mut &encoded[..]).unwrap(), id);
		}
	}

	#[test]
	fn decode_rejects_truncated() {
		let full = StreamId::Channel { recipient: ParaId::from(7), domain: 0, num: 0 }.encode();
		for len in 0..full.len() {
			assert!(StreamId::decode(&mut &full[..len]).is_err(), "len {len} must reject");
		}
	}

	#[test]
	fn ord_equals_tree_key_order() {
		let mut by_ord = sample_ids();
		by_ord.sort();
		let mut by_key = sample_ids();
		by_key.sort_by_key(StreamId::to_bytes);
		assert_eq!(by_ord, by_key, "Ord must match the tree key's lexicographic order");
	}
}
