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

//! Cumulus parachain inherent related structures.

use alloc::{collections::btree_map::BTreeMap, vec, vec::Vec};
use core::fmt::Debug;
use cumulus_primitives_core::{
	relay_chain::{
		ApprovedPeerId, BlockNumber as RelayChainBlockNumber, BlockNumber, Header as RelayHeader,
	},
	InboundDownwardMessage, InboundHrmpMessage, ParaId, PersistedValidationData,
};
use cumulus_primitives_parachain_inherent::{HashedMessage, ParachainInherentData};
use frame_support::{
	defensive,
	pallet_prelude::{Decode, DecodeWithMemTracking, Encode},
};
use scale_info::TypeInfo;
use sp_core::{bounded::BoundedSlice, Get};

/// A structure that helps identify a message inside a collection of messages sorted by `sent_at`.
///
/// This structure contains a `sent_at` field and a reverse index. Using this information, we can
/// identify a message inside a sorted collection by walking back `reverse_idx` positions starting
/// from the last message that has the provided `sent_at`.
///
/// We use a reverse index instead of a normal index because sometimes the messages at the
/// beginning of the collection are being pruned.
///
/// # Example
///
///
/// For the collection
/// `msgs = [{sent_at: 0}, {sent_at: 1}, {sent_at: 1}, {sent_at: 1}, {sent_at: 1}, {sent_at: 3}]`
///
/// `InboundMessageId {sent_at: 1, reverse_idx: 0}` points to `msgs[4]`
/// `InboundMessageId {sent_at: 1, reverse_idx: 3}` points to `msgs[1]`
/// `InboundMessageId {sent_at: 1, reverse_idx: 4}` points to `msgs[0]`
#[derive(Encode, Decode, DecodeWithMemTracking, Clone, Default, Debug, PartialEq, TypeInfo)]
pub struct InboundMessageId {
	/// The block number at which this message was added to the message passing queue
	/// on the relay chain.
	pub sent_at: BlockNumber,
	/// The reverse index of the message in the collection of messages sent at `sent_at`.
	pub reverse_idx: u32,
}

/// A message that was received by the parachain.
pub trait InboundMessage {
	/// The corresponding compressed message.
	/// This should be an equivalent message that stores the same metadata as the current message,
	/// but stores only a hash of the message data.
	type CompressedMessage: Debug;

	/// Gets the message data.
	fn data(&self) -> &[u8];

	/// Gets the relay chain number where the current message was pushed to the corresponding
	/// relay chain queue.
	fn sent_at(&self) -> RelayChainBlockNumber;

	/// Converts the current message into a `CompressedMessage`
	fn to_compressed(&self) -> Self::CompressedMessage;
}

/// A collection of inbound messages.
#[derive(
	codec::Encode, codec::Decode, codec::DecodeWithMemTracking, Debug, Clone, PartialEq, TypeInfo,
)]
pub struct InboundMessagesCollection<Message: InboundMessage> {
	messages: Vec<Message>,
}

impl<Message: InboundMessage> InboundMessagesCollection<Message> {
	/// Creates a new instance of `InboundMessagesCollection` that contains the provided `messages`.
	pub fn new(messages: Vec<Message>) -> Self {
		Self { messages }
	}

	/// Drop all the messages up to `last_processed_msg`.
	pub fn drop_processed_messages(&mut self, last_processed_msg: &InboundMessageId) {
		let mut last_processed_msg_idx = None;
		let messages = &mut self.messages;
		for (idx, message) in messages.iter().enumerate().rev() {
			let sent_at = message.sent_at();
			if sent_at == last_processed_msg.sent_at {
				last_processed_msg_idx = idx.checked_sub(last_processed_msg.reverse_idx as usize);
				break;
			}
			// If we build on the same relay parent twice, we will receive the same messages again
			// while `last_processed_msg` may have been increased. We need this check to make sure
			// that the old messages are dropped.
			if sent_at < last_processed_msg.sent_at {
				last_processed_msg_idx = Some(idx);
				break;
			}
		}
		if let Some(last_processed_msg_idx) = last_processed_msg_idx {
			messages.drain(..=last_processed_msg_idx);
		}
	}

	/// Converts `self` into an [`AbridgedInboundMessagesCollection`].
	///
	/// The first messages in `self` (up to the provided `size_limit`) are kept in their current
	/// form (they will contain the full message data).
	/// The messages that exceed that limit are hashed.
	///
	/// The first message is always kept in full, even if it exceeds `size_limit`, in order to
	/// guarantee progress (see `check_enough_messages_included_basic`). In this case,
	/// `size_limit` is set to 0.
	pub fn into_abridged(
		self,
		size_limit: &mut usize,
	) -> AbridgedInboundMessagesCollection<Message> {
		let mut messages = self.messages;

		let mut split_off_pos = 0;
		for message in messages.iter() {
			if *size_limit < message.data().len() {
				break;
			}
			*size_limit -= message.data().len();
			split_off_pos += 1;
		}

		if !messages.is_empty() && split_off_pos == 0 {
			split_off_pos = 1;
			*size_limit = 0;
		}

		let extra_messages = messages.split_off(split_off_pos);
		let hashed_messages = extra_messages.iter().map(|msg| msg.to_compressed()).collect();

		AbridgedInboundMessagesCollection { full_messages: messages, hashed_messages }
	}
}

/// A struct containing some info about the expected size of the abridged inbound messages.
pub struct AbridgedInboundMessagesSizeInfo {
	/// The max size of the full messages collection
	pub max_full_messages_size: usize,
	/// The max size of the first hashed message
	pub first_hashed_msg_max_size: usize,
}

/// A compressed collection of inbound messages.
///
/// The first messages in the collection (up to a limit) contain the full message data.
/// The messages that exceed that limit are hashed.
#[derive(
	codec::Encode, codec::Decode, codec::DecodeWithMemTracking, Debug, Clone, PartialEq, TypeInfo,
)]
pub struct AbridgedInboundMessagesCollection<Message: InboundMessage> {
	full_messages: Vec<Message>,
	hashed_messages: Vec<Message::CompressedMessage>,
}

impl<Message: InboundMessage> AbridgedInboundMessagesCollection<Message> {
	/// Gets a tuple containing both the full messages and the hashed messages
	/// stored by the current collection.
	pub fn messages(&self) -> (&[Message], &[Message::CompressedMessage]) {
		(&self.full_messages, &self.hashed_messages)
	}

	/// Check that the current collection contains at least 1 full message if needed.
	pub fn check_enough_messages_included_basic(&self, collection_name: &str) {
		if self.hashed_messages.is_empty() {
			return;
		}

		// Here we just check that there is at least 1 full message.
		assert!(
			self.full_messages.len() >= 1,
			"[{}] Advancement rule violation: full messages missing",
			collection_name,
		);
	}

	/// Check that the current collection contains as many full messages as possible, taking into
	/// consideration the collection constraints.
	///
	/// The `AbridgedInboundMessagesCollection` is provided to the runtime by a collator.
	/// A malicious collator can provide a collection that contains no full messages or fewer
	/// full messages than possible, leading to censorship.
	pub fn check_enough_messages_included_advanced(
		&self,
		collection_name: &str,
		size_info: AbridgedInboundMessagesSizeInfo,
	) {
		// We should check that the collection contains as many full messages as possible
		// without exceeding the max expected size.
		let AbridgedInboundMessagesSizeInfo { max_full_messages_size, first_hashed_msg_max_size } =
			size_info;

		let mut full_messages_size = 0usize;
		for msg in &self.full_messages {
			full_messages_size = full_messages_size.saturating_add(msg.data().len());
		}

		// The worst case scenario is that were the first message that had to be hashed
		// is a max size message.
		assert!(
			full_messages_size.saturating_add(first_hashed_msg_max_size) > max_full_messages_size,
			"[{}] Advancement rule violation: full messages size smaller than expected. \
			full msgs size: {}, first hashed msg max size: {}, max full msgs size: {}",
			collection_name,
			full_messages_size,
			first_hashed_msg_max_size,
			max_full_messages_size
		);
	}
}

impl<Message: InboundMessage> Default for AbridgedInboundMessagesCollection<Message> {
	fn default() -> Self {
		Self { full_messages: vec![], hashed_messages: vec![] }
	}
}

impl InboundMessage for InboundDownwardMessage<RelayChainBlockNumber> {
	type CompressedMessage = HashedMessage;

	fn data(&self) -> &[u8] {
		&self.msg
	}

	fn sent_at(&self) -> RelayChainBlockNumber {
		self.sent_at
	}

	fn to_compressed(&self) -> Self::CompressedMessage {
		self.into()
	}
}

pub type InboundDownwardMessages =
	InboundMessagesCollection<InboundDownwardMessage<RelayChainBlockNumber>>;

pub type AbridgedInboundDownwardMessages =
	AbridgedInboundMessagesCollection<InboundDownwardMessage<RelayChainBlockNumber>>;

impl AbridgedInboundDownwardMessages {
	/// Returns an iterator over the messages that maps them to `BoundedSlices`.
	pub fn bounded_msgs_iter<MaxMessageLen: Get<u32>>(
		&self,
	) -> impl Iterator<Item = BoundedSlice<'_, u8, MaxMessageLen>> {
		self.full_messages
			.iter()
			// Note: we are not using `.defensive()` here since that prints the whole value to
			// console. In case that the message is too long, this clogs up the log quite badly.
			.filter_map(|m| match BoundedSlice::try_from(&m.msg[..]) {
				Ok(bounded) => Some(bounded),
				Err(_) => {
					defensive!("Inbound Downward message was too long; dropping");
					None
				},
			})
	}
}

impl InboundMessage for (ParaId, InboundHrmpMessage) {
	type CompressedMessage = (ParaId, HashedMessage);

	fn data(&self) -> &[u8] {
		&self.1.data
	}

	fn sent_at(&self) -> RelayChainBlockNumber {
		self.1.sent_at
	}

	fn to_compressed(&self) -> Self::CompressedMessage {
		let (sender, message) = self;
		(*sender, message.into())
	}
}

/// Similar to [`InboundMessageId`], but also containing the sending parachain id.
#[derive(Encode, Decode, DecodeWithMemTracking, Clone, Debug, PartialEq, TypeInfo)]
pub enum InboundHrmpMessageId {
	Generic(InboundMessageId),
	Specific {
		/// The block number at which this message was added to the message passing queue
		/// on the relay chain.
		sent_at: BlockNumber,
		/// The sending parachain id.
		sender: ParaId,
		/// The reverse index of the message in the collection of messages sent at `sent_at`
		/// by `sender`.
		reverse_idx: u32,
	},
}

impl InboundHrmpMessageId {
	pub fn sent_at(&self) -> BlockNumber {
		match self {
			InboundHrmpMessageId::Generic(id) => id.sent_at,
			InboundHrmpMessageId::Specific { sent_at, .. } => *sent_at,
		}
	}

	pub fn sender(&self) -> Option<ParaId> {
		match self {
			InboundHrmpMessageId::Generic(_) => None,
			InboundHrmpMessageId::Specific { sender, .. } => Some(*sender),
		}
	}

	pub fn inc_reverse_idx(&mut self) {
		let reverse_idx = match self {
			InboundHrmpMessageId::Generic(id) => &mut id.reverse_idx,
			InboundHrmpMessageId::Specific { reverse_idx, .. } => reverse_idx,
		};

		*reverse_idx += 1;
	}
}

pub type InboundHrmpMessages = InboundMessagesCollection<(ParaId, InboundHrmpMessage)>;

impl InboundHrmpMessages {
	// Prepare horizontal messages for a more convenient processing:
	//
	// Instead of a mapping from a para to a list of inbound HRMP messages, we will have a
	// list of tuples `(sender, message)` first ordered by `sent_at` (the relay chain block
	// number in which the message hit the relay-chain) and second ordered by para id
	// ascending.
	pub fn from_map(messages_map: BTreeMap<ParaId, Vec<InboundHrmpMessage>>) -> Self {
		let mut messages = messages_map
			.into_iter()
			.flat_map(|(sender, channel_contents)| {
				channel_contents.into_iter().map(move |message| (sender, message))
			})
			.collect::<Vec<_>>();
		messages.sort_by(|(sender_a, msg_a), (sender_b, msg_b)| {
			// first sort by sent-at and then by the para id
			(msg_a.sent_at, sender_a).cmp(&(msg_b.sent_at, sender_b))
		});

		Self { messages }
	}

	/// Drop all the messages up to `last_processed_msg`.
	pub fn drop_hrmp_processed_messages(&mut self, last_processed_msg: &InboundHrmpMessageId) {
		let (input_sent_at, input_sender, input_reverse_idx) = match last_processed_msg {
			InboundHrmpMessageId::Generic(id) => {
				return self.drop_processed_messages(id);
			},
			InboundHrmpMessageId::Specific { sent_at, sender, reverse_idx } => {
				(sent_at, sender, reverse_idx)
			},
		};

		let mut last_processed_msg_idx = None;
		let messages = &mut self.messages;
		for (idx, (sender, message)) in messages.iter().enumerate().rev() {
			let sent_at = message.sent_at;
			if sent_at == *input_sent_at && input_sender == sender {
				last_processed_msg_idx = idx.checked_sub(*input_reverse_idx as usize);
				break;
			}
			// If we build on the same relay parent twice, we will receive the same messages again
			// while `last_processed_msg` may have been increased.
			// Also, if an HRMP channel was closed, the messages from that sender will not be sent,
			// even if our `last_processed_msg` point to a message from it.
			if sent_at < *input_sent_at || (sender < input_sender && sent_at == *input_sent_at) {
				last_processed_msg_idx = Some(idx);
				break;
			}
		}
		if let Some(last_processed_msg_idx) = last_processed_msg_idx {
			messages.drain(..=last_processed_msg_idx);
		}
	}
}

pub type AbridgedInboundHrmpMessages =
	AbridgedInboundMessagesCollection<(ParaId, InboundHrmpMessage)>;

impl AbridgedInboundHrmpMessages {
	/// Returns an iterator over the deconstructed messages.
	pub fn flat_msgs_iter(&self) -> impl Iterator<Item = (ParaId, RelayChainBlockNumber, &[u8])> {
		self.full_messages
			.iter()
			.map(|&(sender, ref message)| (sender, message.sent_at, &message.data[..]))
	}
}

/// The basic inherent data that is passed by the collator to the parachain runtime.
/// This data doesn't contain any messages.
#[derive(
	codec::Encode, codec::Decode, codec::DecodeWithMemTracking, Debug, Clone, PartialEq, TypeInfo,
)]
pub struct BasicParachainInherentData {
	pub validation_data: PersistedValidationData,
	pub relay_chain_state: sp_trie::StorageProof,
	pub relay_parent_descendants: Vec<RelayHeader>,
	pub collator_peer_id: Option<ApprovedPeerId>,
}

/// The messages that are passed by the collator to the parachain runtime as part of the
/// inherent data.
#[derive(
	codec::Encode, codec::Decode, codec::DecodeWithMemTracking, Debug, Clone, PartialEq, TypeInfo,
)]
pub struct InboundMessagesData {
	pub downward_messages: AbridgedInboundDownwardMessages,
	pub horizontal_messages: AbridgedInboundHrmpMessages,
}

impl InboundMessagesData {
	/// Creates a new instance of `InboundMessagesData` with the provided messages.
	pub fn new(
		dmq_msgs: AbridgedInboundDownwardMessages,
		hrmp_msgs: AbridgedInboundHrmpMessages,
	) -> Self {
		Self { downward_messages: dmq_msgs, horizontal_messages: hrmp_msgs }
	}
}

/// Deconstructs a `ParachainInherentData` instance.
pub fn deconstruct_parachain_inherent_data(
	data: ParachainInherentData,
) -> (BasicParachainInherentData, InboundDownwardMessages, InboundHrmpMessages) {
	(
		BasicParachainInherentData {
			validation_data: data.validation_data,
			relay_chain_state: data.relay_chain_state,
			relay_parent_descendants: data.relay_parent_descendants,
			collator_peer_id: data.collator_peer_id,
		},
		InboundDownwardMessages::new(data.downward_messages),
		InboundHrmpMessages::from_map(data.horizontal_messages),
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn build_inbound_dm_vec(
		info: &[(RelayChainBlockNumber, usize)],
	) -> Vec<InboundDownwardMessage<RelayChainBlockNumber>> {
		let mut messages = vec![];
		for (sent_at, size) in info.iter() {
			let data = vec![1; *size];
			messages.push(InboundDownwardMessage { sent_at: *sent_at, msg: data })
		}
		messages
	}

	#[test]
	fn drop_hrmp_processed_messages_works() {
		let msgs_vec = vec![
			// sent_at: 0
			(0.into(), InboundHrmpMessage { sent_at: 0, data: vec![1] }),
			(2.into(), InboundHrmpMessage { sent_at: 0, data: vec![2] }),
			(2.into(), InboundHrmpMessage { sent_at: 0, data: vec![3] }),
			// sent_at: 1
			(0.into(), InboundHrmpMessage { sent_at: 1, data: vec![4] }),
			(2.into(), InboundHrmpMessage { sent_at: 1, data: vec![5] }),
			(2.into(), InboundHrmpMessage { sent_at: 1, data: vec![6] }),
		];

		// until sent_at: 0

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 0,
			sender: 0.into(),
			reverse_idx: 2,
		});
		assert_eq!(msgs.messages, msgs_vec[..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 0,
			sender: 0.into(),
			reverse_idx: 1,
		});
		assert_eq!(msgs.messages, msgs_vec[..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 0,
			sender: 0.into(),
			reverse_idx: 0,
		});
		assert_eq!(msgs.messages, msgs_vec[1..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 0,
			sender: 1.into(),
			reverse_idx: 2,
		});
		assert_eq!(msgs.messages, msgs_vec[1..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 0,
			sender: 2.into(),
			reverse_idx: 2,
		});
		assert_eq!(msgs.messages, msgs_vec[1..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 0,
			sender: 2.into(),
			reverse_idx: 1,
		});
		assert_eq!(msgs.messages, msgs_vec[2..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 0,
			sender: 2.into(),
			reverse_idx: 0,
		});
		assert_eq!(msgs.messages, msgs_vec[3..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 0,
			sender: 3.into(),
			reverse_idx: 1,
		});
		assert_eq!(msgs.messages, msgs_vec[3..]);

		// until sent_at: 1

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 1,
			sender: 0.into(),
			reverse_idx: 1,
		});
		assert_eq!(msgs.messages, msgs_vec[3..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 1,
			sender: 0.into(),
			reverse_idx: 0,
		});
		assert_eq!(msgs.messages, msgs_vec[4..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 1,
			sender: 1.into(),
			reverse_idx: 2,
		});
		assert_eq!(msgs.messages, msgs_vec[4..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 1,
			sender: 2.into(),
			reverse_idx: 2,
		});
		assert_eq!(msgs.messages, msgs_vec[4..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 1,
			sender: 2.into(),
			reverse_idx: 1,
		});
		assert_eq!(msgs.messages, msgs_vec[5..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 1,
			sender: 2.into(),
			reverse_idx: 0,
		});
		assert_eq!(msgs.messages, msgs_vec[6..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Specific {
			sent_at: 1,
			sender: 3.into(),
			reverse_idx: 1,
		});
		assert_eq!(msgs.messages, msgs_vec[6..]);
	}

	#[test]
	fn drop_processed_messages_works() {
		let msgs_vec = vec![
			(0.into(), InboundHrmpMessage { sent_at: 0, data: vec![1] }),
			(0.into(), InboundHrmpMessage { sent_at: 0, data: vec![2] }),
			(0.into(), InboundHrmpMessage { sent_at: 2, data: vec![3] }),
			(0.into(), InboundHrmpMessage { sent_at: 2, data: vec![4] }),
			(0.into(), InboundHrmpMessage { sent_at: 2, data: vec![5] }),
			(0.into(), InboundHrmpMessage { sent_at: 2, data: vec![6] }),
			(0.into(), InboundHrmpMessage { sent_at: 3, data: vec![7] }),
		];

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Generic(InboundMessageId {
			sent_at: 3,
			reverse_idx: 0,
		}));
		assert_eq!(msgs.messages, []);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Generic(InboundMessageId {
			sent_at: 2,
			reverse_idx: 0,
		}));
		assert_eq!(msgs.messages, msgs_vec[6..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Generic(InboundMessageId {
			sent_at: 2,
			reverse_idx: 1,
		}));
		assert_eq!(msgs.messages, msgs_vec[5..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Generic(InboundMessageId {
			sent_at: 2,
			reverse_idx: 4,
		}));
		assert_eq!(msgs.messages, msgs_vec[2..]);

		// Go back starting from the last message sent at block 2, with 1 more message than the
		// total number of messages sent at 2.
		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Generic(InboundMessageId {
			sent_at: 2,
			reverse_idx: 5,
		}));
		assert_eq!(msgs.messages, msgs_vec[1..]);

		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Generic(InboundMessageId {
			sent_at: 0,
			reverse_idx: 1,
		}));
		assert_eq!(msgs.messages, msgs_vec[1..]);

		// Go back starting from the last message sent at block 0, with 1 more message than the
		// total number of messages sent at 0.
		let mut msgs = InboundHrmpMessages::new(msgs_vec.clone());
		msgs.drop_hrmp_processed_messages(&InboundHrmpMessageId::Generic(InboundMessageId {
			sent_at: 0,
			reverse_idx: 3,
		}));
		assert_eq!(msgs.messages, msgs_vec);
	}

	#[test]
	fn into_abridged_works() {
		let msgs = InboundDownwardMessages::new(vec![]);
		let mut size_limit = 0;
		let abridged_msgs = msgs.into_abridged(&mut size_limit);
		assert_eq!(size_limit, 0);
		assert_eq!(&abridged_msgs.full_messages, &vec![]);
		assert_eq!(abridged_msgs.hashed_messages, vec![]);

		let msgs_vec = build_inbound_dm_vec(&[(0, 100), (0, 100), (0, 150), (0, 50)]);
		let msgs = InboundDownwardMessages::new(msgs_vec.clone());

		// If the first message exceeds the size limit, it is still kept in full.
		let mut size_limit = 50;
		let abridged_msgs = msgs.clone().into_abridged(&mut size_limit);
		assert_eq!(size_limit, 0);
		assert_eq!(&abridged_msgs.full_messages, &msgs_vec[..1]);
		assert_eq!(
			abridged_msgs.hashed_messages,
			vec![(&msgs_vec[1]).into(), (&msgs_vec[2]).into(), (&msgs_vec[3]).into()]
		);

		let mut size_limit = 150;
		let abridged_msgs = msgs.clone().into_abridged(&mut size_limit);
		assert_eq!(size_limit, 50);
		assert_eq!(&abridged_msgs.full_messages, &msgs_vec[..1]);
		assert_eq!(
			abridged_msgs.hashed_messages,
			vec![(&msgs_vec[1]).into(), (&msgs_vec[2]).into(), (&msgs_vec[3]).into()]
		);

		let mut size_limit = 200;
		let abridged_msgs = msgs.clone().into_abridged(&mut size_limit);
		assert_eq!(size_limit, 0);
		assert_eq!(&abridged_msgs.full_messages, &msgs_vec[..2]);
		assert_eq!(
			abridged_msgs.hashed_messages,
			vec![(&msgs_vec[2]).into(), (&msgs_vec[3]).into()]
		);

		let mut size_limit = 399;
		let abridged_msgs = msgs.clone().into_abridged(&mut size_limit);
		assert_eq!(size_limit, 49);
		assert_eq!(&abridged_msgs.full_messages, &msgs_vec[..3]);
		assert_eq!(abridged_msgs.hashed_messages, vec![(&msgs_vec[3]).into()]);

		let mut size_limit = 400;
		let abridged_msgs = msgs.clone().into_abridged(&mut size_limit);
		assert_eq!(size_limit, 0);
		assert_eq!(&abridged_msgs.full_messages, &msgs_vec);
		assert_eq!(abridged_msgs.hashed_messages, vec![]);
	}

	#[test]
	fn from_map_works() {
		let mut messages_map: BTreeMap<ParaId, Vec<InboundHrmpMessage>> = BTreeMap::new();
		messages_map.insert(
			1000.into(),
			vec![
				InboundHrmpMessage { sent_at: 0, data: vec![0] },
				InboundHrmpMessage { sent_at: 0, data: vec![1] },
				InboundHrmpMessage { sent_at: 1, data: vec![2] },
			],
		);
		messages_map.insert(
			2000.into(),
			vec![
				InboundHrmpMessage { sent_at: 0, data: vec![3] },
				InboundHrmpMessage { sent_at: 0, data: vec![4] },
				InboundHrmpMessage { sent_at: 1, data: vec![5] },
			],
		);
		messages_map.insert(
			3000.into(),
			vec![
				InboundHrmpMessage { sent_at: 0, data: vec![6] },
				InboundHrmpMessage { sent_at: 1, data: vec![7] },
				InboundHrmpMessage { sent_at: 2, data: vec![8] },
				InboundHrmpMessage { sent_at: 3, data: vec![9] },
				InboundHrmpMessage { sent_at: 4, data: vec![10] },
			],
		);

		let msgs = InboundHrmpMessages::from_map(messages_map);
		assert_eq!(
			msgs.messages,
			[
				(1000.into(), InboundHrmpMessage { sent_at: 0, data: vec![0] }),
				(1000.into(), InboundHrmpMessage { sent_at: 0, data: vec![1] }),
				(2000.into(), InboundHrmpMessage { sent_at: 0, data: vec![3] }),
				(2000.into(), InboundHrmpMessage { sent_at: 0, data: vec![4] }),
				(3000.into(), InboundHrmpMessage { sent_at: 0, data: vec![6] }),
				(1000.into(), InboundHrmpMessage { sent_at: 1, data: vec![2] }),
				(2000.into(), InboundHrmpMessage { sent_at: 1, data: vec![5] }),
				(3000.into(), InboundHrmpMessage { sent_at: 1, data: vec![7] }),
				(3000.into(), InboundHrmpMessage { sent_at: 2, data: vec![8] }),
				(3000.into(), InboundHrmpMessage { sent_at: 3, data: vec![9] }),
				(3000.into(), InboundHrmpMessage { sent_at: 4, data: vec![10] })
			]
		)
	}

	#[test]
	fn check_enough_messages_included_basic_works() {
		let mut messages = AbridgedInboundHrmpMessages {
			full_messages: vec![(
				1000.into(),
				InboundHrmpMessage { sent_at: 0, data: vec![1; 100] },
			)],
			hashed_messages: vec![(
				2000.into(),
				HashedMessage { sent_at: 1, msg_hash: Default::default() },
			)],
		};

		messages.check_enough_messages_included_basic("Test");

		messages.full_messages = vec![];
		let result =
			std::panic::catch_unwind(|| messages.check_enough_messages_included_basic("Test"));
		assert!(result.is_err());

		messages.hashed_messages = vec![];
		messages.check_enough_messages_included_basic("Test");
	}

	#[test]
	fn check_enough_messages_included_advanced_works() {
		let mixed_messages = AbridgedInboundHrmpMessages {
			full_messages: vec![(
				1000.into(),
				InboundHrmpMessage { sent_at: 0, data: vec![1; 50] },
			)],
			hashed_messages: vec![(
				2000.into(),
				HashedMessage { sent_at: 1, msg_hash: Default::default() },
			)],
		};
		let result = std::panic::catch_unwind(|| {
			mixed_messages.check_enough_messages_included_advanced(
				"Test",
				AbridgedInboundMessagesSizeInfo {
					max_full_messages_size: 100,
					first_hashed_msg_max_size: 50,
				},
			)
		});
		assert!(result.is_err());
		mixed_messages.check_enough_messages_included_advanced(
			"Test",
			AbridgedInboundMessagesSizeInfo {
				max_full_messages_size: 100,
				first_hashed_msg_max_size: 51,
			},
		);
	}
}
