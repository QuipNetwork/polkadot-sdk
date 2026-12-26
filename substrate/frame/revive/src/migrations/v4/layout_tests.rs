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

//! v4 against fixed encoded bytes.
//!
//! The test writes the entries v4 starts from as raw bytes under raw keys, runs v4, and compares
//! the raw bytes it leaves with fixed expected bytes. The bytes are for the `Test` runtime, whose
//! pallet is named `Contracts`. Every fixed value also has to decode through v4's copy of its type
//! with no byte left over and encode back to the same bytes, so a copy that misses a field fails.

use super::{TrieId, Unchecked, layout};
use crate::{
	migrations::UncheckedSteppedMigration,
	tests::{ExtBuilder, Test},
};
use codec::{Decode, DecodeAll, Encode};
use frame_support::{storage::unhashed, weights::WeightMeter};
use hex_literal::hex;

/// `twox128("Contracts") ++ twox128("DeletionQueue")`.
const DELETION_QUEUE: [u8; 32] =
	hex!("4342193e496fab7ec59d615ed0dc5530" "29162111ad19ef145155ee552aef2d11");

/// The raw key `prefix ++ parts`.
fn key(prefix: &[u8], parts: &[&[u8]]) -> Vec<u8> {
	let mut key = prefix.to_vec();
	for part in parts {
		key.extend_from_slice(part);
	}
	key
}

/// Asserts that `bytes` decode as `V` with no byte left over and that the result encodes back to
/// `bytes`.
fn assert_round_trip<V: Decode + Encode>(bytes: &[u8]) {
	let value = V::decode_all(&mut &bytes[..]).expect("the copy decodes the fixed bytes");
	assert_eq!(value.encode(), bytes);
}

/// v4 appends the zero account to a legacy `DeletionQueue` slot and leaves a slot that is already
/// in the current layout alone.
#[test]
fn rewrites_legacy_deletion_queue_bytes() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let legacy_key = key(&DELETION_QUEUE, &[&hex!("b4def25cfda6ef3a00000000")]);
		let current_key = key(&DELETION_QUEUE, &[&hex!("9eb2dcce60f37a2702000000")]);
		let legacy = hex!("10aaaaaaaa");
		let rewritten = hex!(
			"10aaaaaaaa" "0000000000000000000000000000000000000000000000000000000000000000"
		);
		let current = hex!(
			"08bbbb" "0707070707070707070707070707070707070707070707070707070707070707"
		);
		assert_round_trip::<TrieId>(&legacy);
		assert_round_trip::<layout::DeletionQueueItem<Test>>(&rewritten);
		assert_round_trip::<layout::DeletionQueueItem<Test>>(&current);
		unhashed::put_raw(&legacy_key, &legacy);
		unhashed::put_raw(&current_key, &current);

		let mut cursor = None;
		while let Some(next) =
			Unchecked::<Test>::step(cursor, &mut WeightMeter::new()).expect("v4 completes")
		{
			cursor = Some(next);
		}

		assert_eq!(unhashed::get_raw(&legacy_key), Some(rewritten.to_vec()));
		assert_eq!(unhashed::get_raw(&current_key), Some(current.to_vec()));
	});
}
