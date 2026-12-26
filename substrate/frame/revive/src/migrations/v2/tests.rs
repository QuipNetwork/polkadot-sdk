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

//! v2 against fixed encoded bytes.
//!
//! The test writes a `CodeInfoOf` entry in the layout v2 starts from as raw bytes under its raw
//! key, runs v2, and compares the raw bytes v2 leaves with fixed expected bytes. The bytes are for
//! the `Test` runtime, whose pallet is named `Contracts`. Both fixed values also have to decode
//! through v2's copy of their type with no byte left over and encode back to the same bytes.

use super::{Migration, new, old};
use crate::{
	AccountIdOf, Config, H256, HoldReason, Pallet,
	tests::{ExtBuilder, Test},
};
use alloc::collections::BTreeMap;
use codec::{Decode, DecodeAll, Encode};
use frame_support::{
	migrations::SteppedMigration,
	storage::unhashed,
	traits::fungible::{Inspect, InspectHold, Mutate, MutateHold},
	weights::WeightMeter,
};
use hex_literal::hex;
use sp_runtime::AccountId32;

/// `twox128("Contracts") ++ twox128("CodeInfoOf") ++ [0xAA; 32]`.
const CODE_INFO_KEY: [u8; 64] = hex!(
	"4342193e496fab7ec59d615ed0dc5530" "08362995834169885de7f4fd67196e67"
	"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
);

/// Asserts that `bytes` decode as `V` with no byte left over and that the result encodes back to
/// `bytes`.
fn assert_round_trip<V: Decode + Encode>(bytes: &[u8]) {
	let value = V::decode_all(&mut &bytes[..]).expect("the copy decodes the fixed bytes");
	assert_eq!(value.encode(), bytes);
}

/// v2 inserts a PVM `code_type` between `code_len` and `behaviour_version` and moves the deposit
/// hold from the owner to the pallet account.
#[test]
fn adds_code_type_to_code_info_bytes() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let owner = AccountId32::new([1; 32]);
		let reason = HoldReason::CodeUploadDepositReserve.into();
		let ed = <Test as Config>::Currency::minimum_balance();
		<Test as Config>::Currency::mint_into(&owner, ed + 1_000).unwrap();
		<Test as Config>::Currency::hold(&reason, &owner, 1_000).unwrap();
		let before = hex!(
			"0101010101010101010101010101010101010101010101010101010101010101"
			"a10f" "08" "03000000" "04000000"
		);
		let after = hex!(
			"0101010101010101010101010101010101010101010101010101010101010101"
			"a10f" "08" "03000000" "00" "04000000"
		);
		assert_round_trip::<old::CodeInfo<Test>>(&before);
		assert_round_trip::<new::CodeInfo<Test>>(&after);
		unhashed::put_raw(&CODE_INFO_KEY, &before);

		let mut cursor = None;
		while let Some(next) = Migration::<Test>::step(cursor, &mut WeightMeter::new()).unwrap() {
			cursor = Some(next);
		}

		assert_eq!(unhashed::get_raw(&CODE_INFO_KEY), Some(after.to_vec()));
		assert_eq!(<Test as Config>::Currency::balance_on_hold(&reason, &owner), 0);
		assert_eq!(
			<Test as Config>::Currency::balance_on_hold(&reason, &Pallet::<Test>::account_id()),
			1_000,
		);
	});
}

#[test]
fn migrate_to_v2() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		// Store the original values to verify against later
		let mut original_values = BTreeMap::new();

		for i in 0..10u8 {
			let code_hash = H256::from([i; 32]);
			let old_info = Migration::<Test>::create_old_code_info(
				AccountIdOf::<Test>::from([i; 32]),
				(1000u32 + i as u32).into(),
				1 + i as u64,
				100 + i as u32,
				i as u32,
			);

			Migration::<Test>::insert_old_code_info(code_hash, old_info.clone());
			original_values.insert(code_hash, old_info);
		}

		let mut cursor = None;
		let mut weight_meter = WeightMeter::new();
		while let Some(new_cursor) = Migration::<Test>::step(cursor, &mut weight_meter).unwrap() {
			cursor = Some(new_cursor);
		}

		assert_eq!(new::CodeInfoOf::<Test>::iter().count(), 10);

		// Verify all values match between old and new with code_type set to PVM
		for (code_hash, old_value) in original_values {
			Migration::<Test>::assert_migrated_code_info(code_hash, &old_value);
		}
	})
}
