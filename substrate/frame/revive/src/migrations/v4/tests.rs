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

use super::*;
use crate::{
	CodeInfoOf, HoldReason, NativeDepositOf, Pallet,
	tests::{Assets, AssetsHolder, ExtBuilder, PGasAssetId, Test},
	vm::CodeInfo,
};
use frame_support::{
	traits::{
		fungible::{Inspect as _, InspectHold as _, Mutate as _, MutateHold as _},
		tokens::fungibles::{Inspect as _, InspectHold as _, Mutate as _, MutateHold as _},
	},
	weights::Weight,
};
use sp_core::H256;
use sp_runtime::AccountId32;

type V4 = Unchecked<Test>;

/// Runs v4 to completion with an unlimited meter.
fn run_to_completion() {
	let mut cursor = None;
	while let Some(next) = V4::step(cursor, &mut WeightMeter::new()).expect("v4 completes") {
		cursor = Some(next);
	}
}

#[test]
fn rewrites_legacy_deletion_queue_entries() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let trie_a: TrieId = vec![0xAA; 16].try_into().unwrap();
		let trie_b: TrieId = vec![0xBB; 24].try_into().unwrap();
		V4::insert_legacy_deletion_queue_item(0, trie_a.clone());
		V4::insert_legacy_deletion_queue_item(1, trie_b.clone());

		run_to_completion();

		let zero = AccountId32::new([0u8; 32]);
		assert_eq!(
			DeletionQueue::<Test>::get(0u32),
			Some(DeletionQueueItem::<Test>::new(trie_a, zero.clone())),
		);
		assert_eq!(
			DeletionQueue::<Test>::get(1u32),
			Some(DeletionQueueItem::<Test>::new(trie_b, zero)),
		);
	});
}

/// A contract terminated after the runtime upgrade but before v4 queues a new-layout item
/// naming its account. v4 must keep that account, or the contract's `NativeDepositOf` rows are
/// never cleared and its address can never be instantiated again.
#[test]
fn keeps_new_layout_deletion_queue_entries() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let legacy: TrieId = vec![0xAA; 16].try_into().unwrap();
		let fresh: TrieId = vec![0xBB; 24].try_into().unwrap();
		let contract = AccountId32::new([7; 32]);
		let fresh_item = || DeletionQueueItem::<Test>::new(fresh.clone(), contract.clone());
		V4::insert_legacy_deletion_queue_item(0, legacy.clone());
		DeletionQueue::<Test>::insert(1u32, fresh_item());
		NativeDepositOf::<Test>::insert(&contract, AccountId32::new([8; 32]), 100);

		run_to_completion();

		assert_eq!(
			DeletionQueue::<Test>::get(0u32),
			Some(DeletionQueueItem::<Test>::new(legacy, AccountId32::new([0u8; 32]))),
		);
		assert_eq!(DeletionQueue::<Test>::get(1u32), Some(fresh_item()));
		assert!(NativeDepositOf::<Test>::iter_prefix(&contract).next().is_some());
	});
}

/// On a chain that completed the earlier v4, every deletion-queue slot is in the new layout and
/// the on-chain version is below 4. v4 changes no slot and puts version 4. The trie ids cover the
/// lengths a slot can hold, from empty to the bound.
#[test]
fn leaves_an_already_rewritten_queue_unchanged_and_puts_version_4() {
	use frame_support::{
		migrations::SteppedMigration,
		traits::{GetStorageVersion, StorageVersion},
	};

	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		StorageVersion::new(3).put::<Pallet<Test>>();
		let keys = [0u32, 1, 2, 3, 4];
		for (key, len) in keys.into_iter().zip([0, 1, 32, 64, 128]) {
			let trie_id: TrieId = vec![0xCC; len].try_into().unwrap();
			let item = DeletionQueueItem::<Test>::new(trie_id, AccountId32::new([7; 32]));
			DeletionQueue::<Test>::insert(key, item);
		}
		let raw = |key: u32| {
			frame_support::storage::unhashed::get_raw(&DeletionQueue::<Test>::hashed_key_for(key))
		};
		let before: Vec<_> = keys.into_iter().map(raw).collect();
		assert!(before.iter().all(Option::is_some));

		let mut cursor = None;
		while let Some(next) =
			Migration::<Test>::step(cursor, &mut WeightMeter::new()).expect("v4 completes")
		{
			cursor = Some(next);
		}

		let after: Vec<_> = keys.into_iter().map(raw).collect();
		assert_eq!(after, before);
		assert_eq!(Pallet::<Test>::on_chain_storage_version(), StorageVersion::new(4));
	});
}

/// Run with the minimum weight per block, v4 resumes from its cursor and visits every slot once.
#[test]
fn resumes_across_blocks() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		for key in 0..5u32 {
			V4::insert_legacy_deletion_queue_item(key, vec![0xAA; 16].try_into().unwrap());
		}

		let required = match V4::step(None, &mut WeightMeter::with_limit(Weight::zero())) {
			Err(SteppedMigrationError::InsufficientWeight { required }) => required,
			other => panic!("expected InsufficientWeight, got {other:?}"),
		};
		let mut cursor = None;
		let mut blocks = 0;
		while let Some(next) = V4::step(cursor, &mut WeightMeter::with_limit(required)).unwrap() {
			blocks += 1;
			cursor = Some(next);
		}

		assert_eq!(blocks, 5, "one slot per block");
		for key in 0..5u32 {
			assert!(V4::has_deletion_queue_item(key), "slot {key}");
		}
	});
}

/// With a PGAS `Deposit`, v4 rewrites the deletion queue and leaves every deposit, row, code
/// entry and issuance as it found them: native paid before the switch (no row), native paid after
/// it (a row) and PGAS.
#[test]
fn leaves_deposits_and_rows_untouched_with_pgas_deposit() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		assert!(
			<<Test as Config>::Deposit as crate::deposit_payment::Deposit<Test>>::SUPPORTS_PGAS
		);
		let pallet_account = Pallet::<Test>::account_id();
		let contract = AccountId32::new([0x10; 32]);
		let payer = AccountId32::new([2; 32]);
		let code = HoldReason::CodeUploadDepositReserve;
		let storage = HoldReason::StorageDepositReserve;
		let ed = <Test as Config>::Currency::minimum_balance();
		let pgas_ed = Assets::minimum_balance(PGasAssetId::get());
		for (who, reason) in [(&pallet_account, code), (&contract, storage)] {
			<Test as Config>::Currency::mint_into(who, ed + 1_500).unwrap();
			<Test as Config>::Currency::hold(&reason.into(), who, 1_500).unwrap();
			NativeDepositOf::<Test>::insert(who, &payer, 500);
			Assets::mint_into(PGasAssetId::get(), who, pgas_ed + 400).unwrap();
			AssetsHolder::hold(PGasAssetId::get(), &reason.into(), who, 400).unwrap();
		}
		CodeInfoOf::<Test>::insert(
			H256::repeat_byte(0xAA),
			CodeInfo::<Test>::new_with_deposit(AccountId32::new([1; 32]), 1_000),
		);
		V4::insert_legacy_deletion_queue_item(0, vec![0xAA; 16].try_into().unwrap());
		let issuance = <Test as Config>::Currency::total_issuance();
		let pgas_issuance = Assets::total_issuance(PGasAssetId::get());

		run_to_completion();

		assert!(V4::has_deletion_queue_item(0));
		for (who, reason) in [(&pallet_account, code), (&contract, storage)] {
			assert_eq!(<Test as Config>::Currency::balance_on_hold(&reason.into(), who), 1_500);
			assert_eq!(AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason.into(), who), 400,);
			assert_eq!(NativeDepositOf::<Test>::get(who, &payer), 500);
			assert_eq!(NativeDepositOf::<Test>::iter_prefix(who).count(), 1);
		}
		assert_eq!(
			CodeInfoOf::<Test>::get(H256::repeat_byte(0xAA)).map(|info| info.deposit()),
			Some(1_000),
		);
		assert_eq!(<Test as Config>::Currency::total_issuance(), issuance);
		assert_eq!(Assets::total_issuance(PGasAssetId::get()), pgas_issuance);
	});
}

/// `pre_upgrade` and `post_upgrade` pass on a legacy slot and a slot queued in the new layout, and
/// `post_upgrade` rejects a slot that does not hold the expected item.
#[cfg(feature = "try-runtime")]
#[test]
fn try_runtime_checks_pass_and_catch_a_wrong_slot() {
	use frame_support::assert_ok;

	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		V4::insert_legacy_deletion_queue_item(0, vec![0xAA; 16].try_into().unwrap());
		DeletionQueue::<Test>::insert(
			1u32,
			DeletionQueueItem::<Test>::new(
				vec![0xBB; 24].try_into().unwrap(),
				AccountId32::new([7; 32]),
			),
		);

		let state = V4::pre_upgrade().unwrap();
		run_to_completion();
		assert_ok!(V4::post_upgrade(state.clone()));

		DeletionQueue::<Test>::insert(
			1u32,
			DeletionQueueItem::<Test>::new(
				vec![0xBB; 24].try_into().unwrap(),
				AccountId32::new([0; 32]),
			),
		);
		assert_eq!(
			V4::post_upgrade(state),
			Err("v4: DeletionQueue entry does not match the expected item".into()),
		);
	});
}
