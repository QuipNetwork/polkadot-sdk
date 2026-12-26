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

//! The raw keys rows of `AccountInfoOf` and `NativeDepositOf` are stored under.

use crate::{
	AccountInfo, AccountInfoOf, Config, ContractInfo, HoldReason, Pallet,
	deposit_payment::{Deposit, Funds},
	tests::{ExtBuilder, Test},
};
use codec::Encode;
use frame_support::{
	storage::{storage_prefix, unhashed},
	traits::{
		PalletInfoAccess,
		fungible::{Inspect, Mutate},
	},
};
use sp_core::{H160, H256};
use sp_io::hashing::blake2_128;
use sp_runtime::AccountId32;

/// `storage_prefix ++ blake2_128(part) ++ part` for each part.
fn blake2_128_concat_key(item: &[u8], parts: &[&[u8]]) -> Vec<u8> {
	let mut key = storage_prefix(Pallet::<Test>::name().as_bytes(), item).to_vec();
	for part in parts {
		key.extend_from_slice(&blake2_128(part));
		key.extend_from_slice(part);
	}
	key
}

#[test]
fn account_info_is_stored_under_a_blake2_128_concat_key() {
	ExtBuilder::default().build().execute_with(|| {
		let address = H160::repeat_byte(0x42);
		let info = ContractInfo::<Test>::new(&address, 0, H256::repeat_byte(0xCC)).unwrap();
		AccountInfo::<Test>::insert_contract(&address, info);

		let key = blake2_128_concat_key(b"AccountInfoOf", &[address.as_bytes()]);
		let stored = AccountInfoOf::<Test>::get(address).map(|info| info.encode());
		assert!(stored.is_some());
		assert_eq!(unhashed::get_raw(&key), stored);
	});
}

#[test]
fn native_deposit_is_stored_under_blake2_128_concat_keys() {
	ExtBuilder::default().build().execute_with(|| {
		let holder = AccountId32::new([7; 32]);
		let payer = AccountId32::new([8; 32]);
		let ed = <Test as Config>::Currency::minimum_balance();
		<Test as Config>::Currency::set_balance(&holder, ed);
		<Test as Config>::Currency::set_balance(&payer, 1_000_000);

		assert!(
			<Test as Config>::Deposit::charge_and_hold(
				HoldReason::StorageDepositReserve,
				Funds::Balance(&payer),
				&holder,
				500,
			)
			.is_ok()
		);

		let key = blake2_128_concat_key(b"NativeDepositOf", &[&holder.encode(), &payer.encode()]);
		assert_eq!(unhashed::get_raw(&key), Some(500u128.encode()));
	});
}
