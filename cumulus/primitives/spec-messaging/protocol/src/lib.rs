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

//! Channel, inherent, fetch and runtime API types for speculative messaging.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::{collections::BTreeMap, vec::Vec};
use cumulus_primitives_spec_messaging::{
	ConsumptionRecord, MessagePosition, MmrFrontier, StreamId,
};

pub mod channel;
pub mod fetch;
pub mod inherent;

pub use channel::{ChannelMessage, InChannelId, OutChannelId, Register, RegisterStatus};
pub use fetch::{
	verify_channel_messages, verify_messages, FetchError, FetchResponse, HeadResponse, Lift,
	MessagesRequest, MessagesResponse, RangeResponse, VerifyError, MAX_MESSAGES_PER_RESPONSE,
	MAX_SPECULATIVE_MESSAGE_LEN,
};
pub use inherent::{
	ConsumedStreams, LossyRead, MessagingInherentData, Payload, INHERENT_IDENTIFIER,
};

sp_api::decl_runtime_apis! {
	/// The speculative-messaging node/runtime boundary: everything a collator authors and serves
	/// by. Absent on runtimes without speculative messaging; their collators then consume nothing.
	pub trait SpecMsgApi {
		/// This block's sends, per stream, in canonical `StreamId` order with payloads in send
		/// order. What a collator appends to its archive. Empty for an idle block.
		fn outbound_messages() -> Vec<(StreamId, Vec<Vec<u8>>)>;

		/// Every outbound stream's frontier after this block's sends, in `StreamId` order. A node
		/// without the state of earlier blocks seeds its archive from it.
		fn outbound_frontiers() -> Vec<(StreamId, MmrFrontier)>;

		/// Last applied ACK per outbound lane, or zero until its first ACK. At sender finality,
		/// absence of a previously opened lane means the sender has retired it.
		fn outbound_up_to() -> BTreeMap<OutChannelId, MessagePosition>;

		/// Everything the inherent provider should fetch, and from which position on.
		fn consumed_streams() -> ConsumedStreams;

		/// The block's consumption record. The node uses it for acknowledgement checks and lift
		/// assembly; the `validate_block` wrapper calls the same implementation in-wasm after
		/// each block of a bundle.
		fn consumption_record() -> ConsumptionRecord;
	}
}
