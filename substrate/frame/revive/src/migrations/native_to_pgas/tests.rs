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
	AccountInfo, ContractInfo, FreezeReason, TrieId,
	migrations::v4,
	tests::{Assets, AssetsFreezer, AssetsHolder, ExtBuilder, PGasAssetId, RuntimeOrigin, Test},
	vm::CodeInfo,
};
use codec::Encode;
use frame_support::{
	StorageNoopGuard, assert_ok,
	traits::{
		StorageVersion,
		fungible::{Inspect as _, Mutate as _, MutateHold as _},
	},
};
use sp_runtime::AccountId32;

type Conversion = Migration<Test>;

/// A test externality at the in-code storage version, without the pallet's genesis config.
fn new_test_ext() -> sp_io::TestExternalities {
	let mut ext = ExtBuilder::default().genesis_config(None).build();
	ext.execute_with(|| {
		assert_eq!(
			Pallet::<Test>::on_chain_storage_version(),
			Pallet::<Test>::in_code_storage_version(),
		);
	});
	ext
}

/// Runs the migration to completion with an unlimited meter.
fn run_to_completion() {
	let mut cursor = None;
	while let Some(next) =
		Conversion::step(cursor, &mut WeightMeter::new()).expect("native_to_pgas completes")
	{
		cursor = Some(next);
	}
}

/// The weight the first step requires.
fn required() -> Weight {
	match Conversion::step(None, &mut WeightMeter::with_limit(Weight::zero())) {
		Err(SteppedMigrationError::InsufficientWeight { required }) => required,
		other => panic!("expected InsufficientWeight, got {other:?}"),
	}
}

fn seed_code_upload(hash: H256, owner: AccountId32, deposit: u128) {
	let pallet_account = Pallet::<Test>::account_id();
	let ed = <Test as Config>::Currency::minimum_balance();
	<Test as Config>::Currency::mint_into(&pallet_account, ed).unwrap();
	<Test as Config>::Currency::mint_into(&pallet_account, deposit).unwrap();
	<Test as Config>::Currency::hold(
		&HoldReason::CodeUploadDepositReserve.into(),
		&pallet_account,
		deposit,
	)
	.unwrap();
	insert_code_info(hash, owner, deposit);
}

fn insert_code_info(hash: H256, owner: AccountId32, deposit: u128) {
	CodeInfoOf::<Test>::insert(hash, CodeInfo::<Test>::new_with_deposit(owner, deposit));
}

/// Contract data of a contract running `code_hash` with no storage. The trie id has the length
/// of a real one.
fn empty_contract_info(code_hash: H256) -> ContractInfo<Test> {
	ContractInfo {
		trie_id: TrieId::truncate_from(vec![0; 32]),
		code_hash,
		storage_bytes: 0,
		storage_items: 0,
		storage_byte_deposit: 0,
		storage_item_deposit: 0,
		storage_base_deposit: 0,
		immutable_data_len: 0,
	}
}

fn insert_account(address: H160, account_type: AccountType<Test>) {
	AccountInfoOf::<Test>::insert(address, AccountInfo { account_type, dust: 0 });
}

fn seed_contract(address: H160, code_hash: H256, storage_deposit: u128) {
	let contract_account = <Test as Config>::AddressMapper::to_account_id(&address);
	insert_account(address, AccountType::Contract(empty_contract_info(code_hash)));

	let ed = <Test as Config>::Currency::minimum_balance();
	<Test as Config>::Currency::mint_into(&contract_account, ed).unwrap();
	<Test as Config>::Currency::mint_into(&contract_account, storage_deposit).unwrap();
	<Test as Config>::Currency::hold(
		&HoldReason::StorageDepositReserve.into(),
		&contract_account,
		storage_deposit,
	)
	.unwrap();
}

/// Seeds the pallet account as a chain that configured `PGasDeposit` before the conversion leaves
/// it: code paid in native before the switch (no row), in native after it (row), and in PGAS
/// after it (no row, held in PGAS).
fn seed_code_uploads_paid_in_both(
	legacy_owner: &AccountId32,
	native_owner: &AccountId32,
	pgas_owner: &AccountId32,
) {
	use frame_support::traits::tokens::fungibles::{Inspect as _, Mutate as _, MutateHold as _};

	let pallet_account = Pallet::<Test>::account_id();
	seed_code_upload(H256::repeat_byte(0xAA), legacy_owner.clone(), 1_000);
	seed_code_upload(H256::repeat_byte(0xAB), native_owner.clone(), 500);
	NativeDepositOf::<Test>::insert(&pallet_account, native_owner, 500);

	let pgas_ed = Assets::minimum_balance(PGasAssetId::get());
	Assets::mint_into(PGasAssetId::get(), &pallet_account, pgas_ed + 400).unwrap();
	AssetsHolder::hold(
		PGasAssetId::get(),
		&HoldReason::CodeUploadDepositReserve.into(),
		&pallet_account,
		400,
	)
	.unwrap();
	insert_code_info(H256::repeat_byte(0xBB), pgas_owner.clone(), 400);
}

#[test]
fn id_is_fixed_and_differs_in_length_from_versioned_ids() {
	let id = Conversion::id().encode();
	assert_eq!(id, b"pallet-revive-mbm-native-to-pgas".to_vec());
	assert_ne!(id.len(), v4::Migration::<Test>::id().encode().len());
}

/// The first step fails without writing anything when the on-chain storage version is not the
/// in-code one.
#[test]
fn fails_unless_the_on_chain_version_is_the_in_code_version() {
	assert_eq!(Pallet::<Test>::in_code_storage_version(), 6);
	for version in [StorageVersion::new(5), StorageVersion::new(7)] {
		new_test_ext().execute_with(|| {
			seed_contract(H160::repeat_byte(0x10), H256::repeat_byte(0xCC), 700);
			version.put::<Pallet<Test>>();
			let _guard = StorageNoopGuard::new();
			assert_eq!(
				Conversion::step(None, &mut WeightMeter::new()),
				Err(SteppedMigrationError::Failed),
				"at version {version:?}",
			);
		});
	}
}

/// Without the PGAS asset the first step fails, converting and recording nothing.
#[test]
fn fails_without_pgas_asset() {
	new_test_ext().execute_with(|| {
		seed_code_upload(H256::repeat_byte(0xCC), AccountId32::new([1; 32]), 300);
		seed_contract(H160::repeat_byte(0x10), H256::repeat_byte(0xCC), 700);
		pallet_assets::Asset::<Test>::remove(PGasAssetId::get());

		let _guard = StorageNoopGuard::new();
		assert_eq!(
			Conversion::step(None, &mut WeightMeter::new()),
			Err(SteppedMigrationError::Failed),
		);
	});
}

/// `CodeInfoOf` cannot tell code paid in PGAS from code paid in native before the switch, so
/// rebuilding the rows would credit PGAS-paid code as native. Instead the migration keeps the
/// existing rows and swaps the unrecorded native to PGAS, and every owner can remove their code.
/// The owner whose upload has a row is refunded in native.
#[test]
fn phase_one_swaps_unrecorded_code_deposits_when_some_were_paid_in_pgas() {
	use frame_support::traits::tokens::fungibles::InspectHold;

	new_test_ext().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let legacy_owner = AccountId32::new([1; 32]);
		let native_owner = AccountId32::new([2; 32]);
		let pgas_owner = AccountId32::new([3; 32]);
		for owner in [&legacy_owner, &native_owner, &pgas_owner] {
			<Test as Config>::Currency::set_balance(owner, 1_000_000);
		}
		seed_code_uploads_paid_in_both(&legacy_owner, &native_owner, &pgas_owner);

		run_to_completion();

		let reason = HoldReason::CodeUploadDepositReserve;
		assert_eq!(NativeDepositOf::<Test>::iter_prefix(&pallet_account).count(), 1);
		assert_eq!(NativeDepositOf::<Test>::get(&pallet_account, &native_owner), 500);
		assert_eq!(
			<Test as Config>::Currency::balance_on_hold(&reason.into(), &pallet_account),
			500,
		);
		assert_eq!(
			AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason.into(), &pallet_account),
			1_400,
		);

		let free_before = <Test as Config>::Currency::balance(&native_owner);
		for (owner, hash) in [
			(&legacy_owner, H256::repeat_byte(0xAA)),
			(&pgas_owner, H256::repeat_byte(0xBB)),
			(&native_owner, H256::repeat_byte(0xAB)),
		] {
			assert_ok!(Pallet::<Test>::remove_code(RuntimeOrigin::signed(owner.clone()), hash));
		}
		assert_eq!(<Test as Config>::Currency::balance(&native_owner), free_before + 500);
		assert_eq!(<Test as Config>::Currency::balance_on_hold(&reason.into(), &pallet_account), 0);
		assert_eq!(
			AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason.into(), &pallet_account),
			0,
		);
	});
}

/// Run with the minimum weight per block, phase 1 resumes from its cursor and still credits
/// each code deposit once.
#[test]
fn phase_one_resumes_across_blocks() {
	new_test_ext().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let owner_a = AccountId32::new([1; 32]);
		let owner_b = AccountId32::new([2; 32]);
		seed_code_upload(H256::repeat_byte(0xAA), owner_a.clone(), 1_000);
		seed_code_upload(H256::repeat_byte(0xAB), owner_a.clone(), 500);
		seed_code_upload(H256::repeat_byte(0xBB), owner_b.clone(), 2_000);

		let required = required();
		let mut cursor = None;
		let mut blocks = 0;
		loop {
			blocks += 1;
			let mut meter = WeightMeter::with_limit(required);
			match Conversion::step(cursor, &mut meter).unwrap() {
				Some(next) => cursor = Some(next),
				None => break,
			}
		}

		assert!(blocks > 1, "the migration should span several blocks");
		assert_eq!(NativeDepositOf::<Test>::get(&pallet_account, &owner_a), 1_500);
		assert_eq!(NativeDepositOf::<Test>::get(&pallet_account, &owner_b), 2_000);
	});
}

/// If the PGAS mint fails (here: the PGAS asset is not registered), the native hold must stay
/// in place. The migration continues after a failed swap of a contract, so a partial swap would
/// be committed.
#[test]
fn migrate_native_to_pgas_keeps_native_hold_when_pgas_mint_fails() {
	use crate::{PGasDeposit, tests::PGasRefundPercent};
	use frame_support::traits::ConstU32;

	type UnregisteredPGas =
		PGasDeposit<Test, Assets, AssetsHolder, AssetsFreezer, ConstU32<999>, PGasRefundPercent>;

	new_test_ext().execute_with(|| {
		let address = H160::repeat_byte(0x10);
		seed_contract(address, H256::repeat_byte(0xCC), 700);
		let contract = <Test as Config>::AddressMapper::to_account_id(&address);
		let total_issuance = <Test as Config>::Currency::total_issuance();

		assert!(
			<UnregisteredPGas as Deposit<Test>>::migrate_native_to_pgas(
				HoldReason::StorageDepositReserve,
				&contract,
				700,
			)
			.is_err()
		);

		assert_eq!(
			<Test as Config>::Currency::balance_on_hold(
				&HoldReason::StorageDepositReserve.into(),
				&contract,
			),
			700,
		);
		assert_eq!(<Test as Config>::Currency::total_issuance(), total_issuance);
	});
}

/// On a registered PGAS asset the ED is minted and frozen before the native burn. If the burn
/// then fails, the ED mint and freeze must roll back with it.
#[test]
fn migrate_native_to_pgas_rolls_back_ed_when_native_burn_fails() {
	use frame_support::traits::tokens::fungibles::{Inspect, InspectFreeze};

	new_test_ext().execute_with(|| {
		let address = H160::repeat_byte(0x10);
		seed_contract(address, H256::repeat_byte(0xCC), 500);
		let contract = <Test as Config>::AddressMapper::to_account_id(&address);
		let total_issuance = <Test as Config>::Currency::total_issuance();
		let pgas_issuance = Assets::total_issuance(PGasAssetId::get());
		assert!(Assets::minimum_balance(PGasAssetId::get()) > 0);

		assert!(
			<<Test as Config>::Deposit as Deposit<Test>>::migrate_native_to_pgas(
				HoldReason::StorageDepositReserve,
				&contract,
				700,
			)
			.is_err()
		);

		assert_eq!(Assets::balance(PGasAssetId::get(), &contract), 0);
		assert_eq!(
			AssetsFreezer::balance_frozen(
				PGasAssetId::get(),
				&FreezeReason::PGasMinBalance.into(),
				&contract,
			),
			0,
		);
		assert_eq!(Assets::total_issuance(PGasAssetId::get()), pgas_issuance);
		assert_eq!(<Test as Config>::Currency::total_issuance(), total_issuance);
		assert_eq!(
			<Test as Config>::Currency::balance_on_hold(
				&HoldReason::StorageDepositReserve.into(),
				&contract,
			),
			500,
		);
	});
}

/// With a PGAS asset that is frozen or being destroyed every swap would fail, so the first step
/// fails, converting and recording nothing.
#[test]
fn fails_with_a_frozen_or_destroying_pgas_asset() {
	use pallet_assets::AssetStatus;

	for status in [AssetStatus::Frozen, AssetStatus::Destroying] {
		let case = format!("{status:?}");
		new_test_ext().execute_with(|| {
			seed_code_upload(H256::repeat_byte(0xCC), AccountId32::new([1; 32]), 300);
			seed_contract(H160::repeat_byte(0x10), H256::repeat_byte(0xCC), 700);
			pallet_assets::Asset::<Test>::mutate(PGasAssetId::get(), |details| {
				details.as_mut().expect("the mock registers the PGAS asset").status = status;
			});

			let _guard = StorageNoopGuard::new();
			assert_eq!(
				Conversion::step(None, &mut WeightMeter::new()),
				Err(SteppedMigrationError::Failed),
				"{case}",
			);
		});
	}
}

/// A pallet account the PGAS asset blocks cannot receive PGAS, so the first step fails,
/// converting and recording nothing.
#[test]
fn fails_when_the_pgas_asset_blocks_the_pallet_account() {
	use crate::test_utils::ALICE;
	use frame_support::traits::tokens::fungibles::{Inspect as _, Mutate as _};

	new_test_ext().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		seed_code_upload(H256::repeat_byte(0xCC), AccountId32::new([1; 32]), 300);
		seed_contract(H160::repeat_byte(0x10), H256::repeat_byte(0xCC), 700);
		let pgas_ed = Assets::minimum_balance(PGasAssetId::get());
		Assets::mint_into(PGasAssetId::get(), &pallet_account, pgas_ed).unwrap();
		assert_ok!(Assets::block(RuntimeOrigin::signed(ALICE), PGasAssetId::get(), pallet_account));

		let _guard = StorageNoopGuard::new();
		assert_eq!(
			Conversion::step(None, &mut WeightMeter::new()),
			Err(SteppedMigrationError::Failed),
		);
	});
}

/// Freezes `who`'s PGAS account, minting the minimum balance first so the account exists. A
/// frozen account can receive PGAS but cannot place it on hold.
fn freeze_pgas_account(who: &AccountId32) {
	use crate::test_utils::ALICE;
	use frame_support::traits::tokens::fungibles::{Inspect as _, Mutate as _};

	let pgas_ed = Assets::minimum_balance(PGasAssetId::get());
	if Assets::balance(PGasAssetId::get(), who) < pgas_ed {
		Assets::mint_into(PGasAssetId::get(), who, pgas_ed).unwrap();
	}
	assert_ok!(Assets::freeze(RuntimeOrigin::signed(ALICE), PGasAssetId::get(), who.clone()));
}

/// A failed swap of the pallet account fails the migration: completing would leave the code
/// deposits on native without rows. The failing step is rolled back. Once the pallet account can
/// take the hold again, a new run completes and converts the code deposits.
#[test]
fn fails_when_the_swap_of_the_code_deposits_fails() {
	use crate::test_utils::ALICE;
	use frame_support::traits::tokens::fungibles::InspectHold;

	new_test_ext().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let owners = [1, 2, 3].map(|byte| AccountId32::new([byte; 32]));
		seed_code_uploads_paid_in_both(&owners[0], &owners[1], &owners[2]);
		freeze_pgas_account(&pallet_account);
		let reason = HoldReason::CodeUploadDepositReserve;
		let native_hold =
			|| <Test as Config>::Currency::balance_on_hold(&reason.into(), &pallet_account);
		let pgas_hold =
			|| AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason.into(), &pallet_account);
		let total_issuance = <Test as Config>::Currency::total_issuance();

		let cursor = Conversion::transactional_step(None, &mut WeightMeter::new())
			.expect("a frozen account passes the PGAS mint probe");
		assert!(matches!(&cursor, Some(Cursor::CodeRows(sum)) if sum.complete), "{cursor:?}");
		assert_eq!(
			Conversion::transactional_step(cursor, &mut WeightMeter::new()),
			Err(SteppedMigrationError::Failed),
		);
		assert_eq!(native_hold(), 1_500);
		assert_eq!(pgas_hold(), 400);
		assert_eq!(<Test as Config>::Currency::total_issuance(), total_issuance);

		assert_ok!(Assets::thaw(
			RuntimeOrigin::signed(ALICE),
			PGasAssetId::get(),
			pallet_account.clone()
		));
		run_to_completion();

		assert_eq!(native_hold(), 500);
		assert_eq!(pgas_hold(), 1_400);
		assert_eq!(total_issuance - <Test as Config>::Currency::total_issuance(), 1_000);
	});
}

/// The swap of the code deposits runs in a step of its own, so when it fails after the rows were
/// rebuilt, only the swap is rolled back and the rows stay. A new run reconciles against them,
/// and the uploaders are still refunded in native.
#[test]
fn keeps_the_rebuilt_rows_when_the_swap_of_the_code_deposits_fails() {
	use crate::test_utils::ALICE;
	use frame_support::traits::tokens::fungibles::InspectHold;

	new_test_ext().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let owners = [1, 2].map(|byte| AccountId32::new([byte; 32]));
		for owner in &owners {
			<Test as Config>::Currency::set_balance(owner, 1_000_000);
		}
		seed_code_upload(H256::repeat_byte(0xAA), owners[0].clone(), 1_000);
		seed_code_upload(H256::repeat_byte(0xAB), owners[1].clone(), 500);
		seed_code_upload(H256::repeat_byte(0xAC), pallet_account.clone(), 300);
		freeze_pgas_account(&pallet_account);
		let reason = HoldReason::CodeUploadDepositReserve;
		let native_hold =
			|| <Test as Config>::Currency::balance_on_hold(&reason.into(), &pallet_account);
		let pgas_hold =
			|| AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason.into(), &pallet_account);
		let rows = || {
			assert_eq!(NativeDepositOf::<Test>::iter_prefix(&pallet_account).count(), 2);
			owners.clone().map(|owner| NativeDepositOf::<Test>::get(&pallet_account, owner))
		};

		let cursor = Conversion::transactional_step(None, &mut WeightMeter::new())
			.expect("rebuilding the rows does not swap");
		assert!(matches!(&cursor, Some(Cursor::CodeRows(sum)) if sum.complete), "{cursor:?}");
		assert_eq!(rows(), [1_000, 500]);
		assert_eq!(
			Conversion::transactional_step(cursor, &mut WeightMeter::new()),
			Err(SteppedMigrationError::Failed),
		);
		assert_eq!(rows(), [1_000, 500]);
		assert_eq!(native_hold(), 1_800);
		assert_eq!(pgas_hold(), 0);

		assert_ok!(Assets::thaw(
			RuntimeOrigin::signed(ALICE),
			PGasAssetId::get(),
			pallet_account.clone()
		));
		run_to_completion();

		assert_eq!(rows(), [1_000, 500]);
		assert_eq!(native_hold(), 1_500);
		assert_eq!(pgas_hold(), 300);
		let free_before = owners.clone().map(|owner| <Test as Config>::Currency::balance(&owner));
		for (owner, hash) in owners.iter().zip([0xAA, 0xAB].map(H256::repeat_byte)) {
			assert_ok!(Pallet::<Test>::remove_code(RuntimeOrigin::signed(owner.clone()), hash));
		}
		assert_eq!(
			owners.clone().map(|owner| <Test as Config>::Currency::balance(&owner)),
			[free_before[0] + 1_000, free_before[1] + 500],
		);
	});
}

/// A failed swap of a contract rolls back and is logged, and the migration continues: the
/// contract keeps its native storage deposit and the other contract is converted.
#[test]
fn completes_and_keeps_the_native_deposit_of_a_contract_whose_swap_fails() {
	use frame_support::traits::tokens::fungibles::InspectHold;

	new_test_ext().execute_with(|| {
		let hash = H256::repeat_byte(0xCC);
		seed_code_upload(hash, AccountId32::new([1; 32]), 0);
		let failing = H160::repeat_byte(0x10);
		let converted = H160::repeat_byte(0x20);
		seed_contract(failing, hash, 700);
		seed_contract(converted, hash, 1_300);
		freeze_pgas_account(&<Test as Config>::AddressMapper::to_account_id(&failing));
		let total_issuance = <Test as Config>::Currency::total_issuance();

		run_to_completion();

		let reason = HoldReason::StorageDepositReserve;
		for (address, native, pgas) in [(failing, 700, 0), (converted, 0, 1_300)] {
			let contract = <Test as Config>::AddressMapper::to_account_id(&address);
			assert_eq!(
				<Test as Config>::Currency::balance_on_hold(&reason.into(), &contract),
				native,
				"{address:?}",
			);
			assert_eq!(
				AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason.into(), &contract),
				pgas,
				"{address:?}",
			);
		}
		assert_eq!(total_issuance - <Test as Config>::Currency::total_issuance(), 1_300);
	});
}

/// An account that holds a deposit: the pallet account for code, a contract or a delegated
/// account.
#[derive(Clone, Copy, Debug)]
enum Holder {
	Code,
	Contract,
	Delegated,
}

/// How a holder's deposit was paid before the migration runs. Every history has native paid
/// before the switch (`LEGACY`, no row); some add native paid after it (`NATIVE`, a row for
/// `payer`) or PGAS paid after it (`PGAS`).
#[derive(Clone, Copy, Debug)]
struct History {
	native_after: bool,
	pgas_after: bool,
}

const LEGACY: u128 = 1_000;
const NATIVE: u128 = 500;
const PGAS: u128 = 400;

const HISTORIES: [History; 4] = [
	History { native_after: false, pgas_after: false },
	History { native_after: true, pgas_after: false },
	History { native_after: false, pgas_after: true },
	History { native_after: true, pgas_after: true },
];

/// Seeds `holder` with `history` and returns its account and hold reason.
fn seed_holder(
	holder: Holder,
	history: History,
	legacy: &AccountId32,
	payer: &AccountId32,
	pgas_payer: &AccountId32,
) -> (AccountId32, HoldReason) {
	use frame_support::traits::tokens::fungibles::{Inspect as _, Mutate as _, MutateHold as _};

	let native = LEGACY + if history.native_after { NATIVE } else { 0 };
	let (account, reason) = match holder {
		Holder::Code => {
			seed_code_upload(H256::repeat_byte(0xAA), legacy.clone(), LEGACY);
			if history.native_after {
				seed_code_upload(H256::repeat_byte(0xAB), payer.clone(), NATIVE);
			}
			(Pallet::<Test>::account_id(), HoldReason::CodeUploadDepositReserve)
		},
		Holder::Contract => {
			let address = H160::repeat_byte(0x10);
			seed_contract(address, H256::repeat_byte(0xCC), native);
			(
				<Test as Config>::AddressMapper::to_account_id(&address),
				HoldReason::StorageDepositReserve,
			)
		},
		Holder::Delegated => {
			let address = H160::repeat_byte(0x30);
			insert_account(
				address,
				AccountType::DelegatedEOA {
					delegate_target: Some(H160::repeat_byte(0x31)),
					contract_info: empty_contract_info(H256::zero()),
					payer: Some(legacy.clone()),
				},
			);
			let account = <Test as Config>::AddressMapper::to_account_id(&address);
			let ed = <Test as Config>::Currency::minimum_balance();
			<Test as Config>::Currency::mint_into(&account, ed + native).unwrap();
			<Test as Config>::Currency::hold(
				&HoldReason::StorageDepositReserve.into(),
				&account,
				native,
			)
			.unwrap();
			(account, HoldReason::StorageDepositReserve)
		},
	};
	if history.native_after {
		NativeDepositOf::<Test>::insert(&account, payer, NATIVE);
	}
	if history.pgas_after {
		let pgas_ed = Assets::minimum_balance(PGasAssetId::get());
		Assets::mint_into(PGasAssetId::get(), &account, pgas_ed + PGAS).unwrap();
		AssetsHolder::hold(PGasAssetId::get(), &reason.into(), &account, PGAS).unwrap();
		if matches!(holder, Holder::Code) {
			insert_code_info(H256::repeat_byte(0xBB), pgas_payer.clone(), PGAS);
		}
	}
	(account, reason)
}

/// The migration leaves every holder, whatever its history, holding exactly the native its rows
/// owe and the same total, and every payer can then be refunded: native for a row,
/// `RefundPercent` in PGAS for anything else. The one exception is code on a chain that never
/// configured `PGasDeposit` (no rows, no PGAS), whose rows are rebuilt from `CodeInfoOf` so
/// uploaders keep a native refund. Every holder gets the frozen PGAS ED a PGAS hold needs.
///
/// Refunds go through `Deposit::refund_on_hold`, which `remove_code`, contract termination and
/// clearing a delegation all use.
#[test]
fn reconcile_by_holder_and_history() {
	use crate::deposit_payment::Funds;
	use frame_support::traits::tokens::fungibles::{Inspect, InspectFreeze, InspectHold};

	for holder in [Holder::Code, Holder::Contract, Holder::Delegated] {
		for history in HISTORIES {
			let case = format!("{holder:?} {history:?}");
			new_test_ext().execute_with(|| {
				let legacy = AccountId32::new([1; 32]);
				let payer = AccountId32::new([2; 32]);
				let pgas_payer = AccountId32::new([3; 32]);
				for who in [&legacy, &payer, &pgas_payer] {
					<Test as Config>::Currency::set_balance(who, 1_000_000);
				}
				let (account, reason) = seed_holder(holder, history, &legacy, &payer, &pgas_payer);
				let native_hold =
					|| <Test as Config>::Currency::balance_on_hold(&reason.into(), &account);
				let pgas_hold =
					|| AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason.into(), &account);
				let total = native_hold() + pgas_hold();
				let issuance = <Test as Config>::Currency::total_issuance();

				run_to_completion();

				let rebuilt =
					matches!(holder, Holder::Code) && !history.native_after && !history.pgas_after;
				let native = if history.native_after { NATIVE } else { 0 };
				let swapped = if rebuilt { 0 } else { LEGACY };
				assert_eq!(native_hold() + pgas_hold(), total, "{case}: total changed");
				assert_eq!(native_hold(), native + LEGACY - swapped, "{case}: native hold");
				assert_eq!(Conversion::recorded_native(&account), native_hold(), "{case}: rows");
				assert_eq!(
					issuance - <Test as Config>::Currency::total_issuance(),
					swapped,
					"{case}: native burned",
				);
				let frozen = AssetsFreezer::balance_frozen(
					PGasAssetId::get(),
					&FreezeReason::PGasMinBalance.into(),
					&account,
				);
				let pgas_ed = Assets::minimum_balance(PGasAssetId::get());
				assert_eq!(frozen, pgas_ed, "{case}: frozen ED");

				let refund = |who: &AccountId32, amount: u128| {
					let native = <Test as Config>::Currency::balance(who);
					let pgas = Assets::balance(PGasAssetId::get(), who);
					assert_ok!(<Test as Config>::Deposit::refund_on_hold(
						reason,
						&account,
						Funds::Balance(who),
						amount,
					));
					(
						<Test as Config>::Currency::balance(who) - native,
						Assets::balance(PGasAssetId::get(), who) - pgas,
					)
				};
				if history.native_after {
					assert_eq!(refund(&payer, NATIVE), (NATIVE, 0), "{case}: row payer");
				}
				let legacy_refund = if rebuilt { (LEGACY, 0) } else { (0, LEGACY / 10) };
				assert_eq!(refund(&legacy, LEGACY), legacy_refund, "{case}: legacy payer");
				if history.pgas_after {
					assert_eq!(refund(&pgas_payer, PGAS), (0, PGAS / 10), "{case}: PGAS payer");
				}
				assert_eq!(native_hold() + pgas_hold(), 0, "{case}: hold left over");
			});
		}
	}
}

/// Seeds a delegated account that holds `LEGACY` native with no row, under a balances lock over
/// its free balance and its deposit, so that the lock exceeds its free balance. Returns the
/// account.
fn seed_delegated_account_locked_above_free() -> AccountId32 {
	use frame_support::traits::{LockableCurrency, WithdrawReasons};

	let (legacy, payer, pgas_payer) =
		(AccountId32::new([1; 32]), AccountId32::new([2; 32]), AccountId32::new([3; 32]));
	let history = History { native_after: false, pgas_after: false };
	let (account, _) = seed_holder(Holder::Delegated, history, &legacy, &payer, &pgas_payer);
	let ed = <Test as Config>::Currency::minimum_balance();
	<Test as Config>::Currency::set_lock(
		*b"locked00",
		&account,
		ed + LEGACY,
		WithdrawReasons::all(),
	);
	let data = frame_system::Pallet::<Test>::account(&account).data;
	assert!(data.frozen > data.free);
	account
}

/// A lock that counts the held deposit and exceeds the free balance does not keep the deposit of
/// a delegated account on native: the swap burns it and holds the same amount of PGAS.
#[test]
fn swaps_a_delegated_account_whose_lock_exceeds_its_free_balance() {
	use frame_support::traits::tokens::fungibles::InspectHold;

	new_test_ext().execute_with(|| {
		let account = seed_delegated_account_locked_above_free();
		let reason = HoldReason::StorageDepositReserve.into();

		run_to_completion();

		assert_eq!(<Test as Config>::Currency::balance_on_hold(&reason, &account), 0);
		assert_eq!(AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason, &account), LEGACY);
	});
}

/// `post_upgrade` and `try_state` pass once the deposit of a delegated account whose lock exceeds
/// its free balance is swapped.
#[cfg(feature = "try-runtime")]
#[test]
fn try_runtime_checks_pass_on_a_delegated_account_whose_lock_exceeds_its_free_balance() {
	new_test_ext().execute_with(|| {
		seed_delegated_account_locked_above_free();
		let state = Conversion::pre_upgrade().unwrap();

		run_to_completion();

		assert_ok!(Conversion::post_upgrade(state));
		assert_ok!(try_state());
	});
}

/// On the state a completed run leaves, a second run writes nothing, whatever each holder's
/// history.
#[test]
fn second_run_on_the_state_a_run_left_writes_nothing() {
	use sp_runtime::StateVersion;

	for holder in [Holder::Code, Holder::Contract, Holder::Delegated] {
		for history in HISTORIES {
			let case = format!("{holder:?} {history:?}");
			new_test_ext().execute_with(|| {
				let legacy = AccountId32::new([1; 32]);
				let payer = AccountId32::new([2; 32]);
				let pgas_payer = AccountId32::new([3; 32]);
				seed_holder(holder, history, &legacy, &payer, &pgas_payer);
				seed_contract(H160::repeat_byte(0x40), H256::repeat_byte(0xCC), 300);
				insert_account(H160::repeat_byte(0x50), AccountType::EOA);

				run_to_completion();
				let root = sp_io::storage::root(StateVersion::V1);
				run_to_completion();

				assert_eq!(sp_io::storage::root(StateVersion::V1), root, "{case}");
			});
		}
	}
}

/// Runs the migration with `limit` per block until it completes and returns the number of blocks
/// and whether any block ended with a cursor for which `in_rows` holds. A block that does not
/// complete the migration must end because the next iteration does not fit, or because the swap
/// of the code deposits runs in a step of its own.
fn run_with_limit(limit: Weight, in_rows: impl Fn(&CursorOf<Test>) -> bool) -> (u32, bool) {
	let swaps_code = |cursor: &Option<CursorOf<Test>>| match cursor {
		Some(Cursor::CodeRows(sum)) => sum.complete,
		_ => false,
	};
	let mut cursor = None;
	let (mut blocks, mut seen_rows) = (0, false);
	loop {
		blocks += 1;
		let mut meter = WeightMeter::with_limit(limit);
		let swapped_code = swaps_code(&cursor);
		let next = Conversion::step(cursor, &mut meter).unwrap();
		match next {
			Some(next) => {
				seen_rows |= in_rows(&next);
				cursor = Some(next);
				assert!(
					swapped_code ||
						swaps_code(&cursor) ||
						!meter.can_consume(Conversion::iteration_weight(&cursor)),
					"block {blocks} ended with room for the next iteration",
				);
			},
			None => return (blocks, seen_rows),
		}
	}
}

/// The largest cursor is the phase 2 row cursor with the address, the holder and a row sum whose
/// last payer is set: 103 bytes with a 32-byte account id and a `u128` balance, which
/// `MaxEncodedLen` reports.
#[test]
fn max_encoded_len_is_the_largest_cursor() {
	let largest = Cursor::ContractRows(
		H160::repeat_byte(1),
		AccountId32::new([2; 32]),
		RowSum { last_payer: Some(AccountId32::new([3; 32])), owed: u128::MAX, complete: true },
	);
	assert_eq!(largest.encode().len(), 103);
	assert_eq!(CursorOf::<Test>::max_encoded_len(), 103);
}

/// Phase 2 resolves the account that holds the deposit when it moves to the account. The row and
/// swap iterations reconcile the account the cursor carries, not the one the address maps to.
#[test]
fn rows_and_swap_reconcile_the_account_the_cursor_carries() {
	new_test_ext().execute_with(|| {
		let history = History { native_after: true, pgas_after: false };
		let (legacy, payer, pgas_payer) =
			(AccountId32::new([1; 32]), AccountId32::new([2; 32]), AccountId32::new([3; 32]));
		let (account, reason) =
			seed_holder(Holder::Contract, history, &legacy, &payer, &pgas_payer);
		let address = H160::repeat_byte(0x10);
		assert_eq!(
			Conversion::step_2_account(None),
			Some(Cursor::ContractRows(address, account.clone(), RowSum::new())),
		);

		let elsewhere = H160::repeat_byte(0x99);
		assert_ne!(<Test as Config>::AddressMapper::to_account_id(&elsewhere), account);
		let mut cursor = Some(Cursor::ContractRows(elsewhere, account.clone(), RowSum::new()));
		while let Some(Cursor::ContractRows(..)) = cursor {
			cursor = Conversion::step_once(cursor).unwrap();
		}

		assert_eq!(cursor, Some(Cursor::Contract(Some(elsewhere))));
		assert_eq!(<Test as Config>::Currency::balance_on_hold(&reason.into(), &account), NATIVE);
	});
}

/// A contract with many payers has a row per payer. They are summed across blocks, so no
/// block reads more rows than its weight pays for, and the swap still leaves exactly the
/// recorded native. A recorded payer is then still refunded in native.
#[test]
fn phase_two_sums_many_payers_across_blocks() {
	use crate::deposit_payment::Funds;
	use frame_support::traits::tokens::fungibles::InspectHold;

	new_test_ext().execute_with(|| {
		let owner = AccountId32::new([1; 32]);
		let hash = H256::repeat_byte(0xCC);
		seed_code_upload(hash, owner, 0);

		let address = H160::repeat_byte(0x10);
		seed_contract(address, hash, 1_000);
		let contract = <Test as Config>::AddressMapper::to_account_id(&address);
		let payers = 40u8;
		for i in 0..payers {
			NativeDepositOf::<Test>::insert(&contract, AccountId32::new([i + 10; 32]), 5);
		}

		let (blocks, seen_rows) =
			run_with_limit(required(), |c| matches!(c, Cursor::ContractRows(..)));

		assert!(seen_rows, "the contract's rows should span several steps");
		assert!(blocks > 1, "the migration should span several blocks");
		assert_eq!(
			<Test as Config>::Currency::balance_on_hold(
				&HoldReason::StorageDepositReserve.into(),
				&contract,
			),
			u128::from(payers) * 5,
		);
		assert_eq!(
			AssetsHolder::balance_on_hold(
				PGasAssetId::get(),
				&HoldReason::StorageDepositReserve.into(),
				&contract,
			),
			1_000 - u128::from(payers) * 5,
		);
		let payer = AccountId32::new([10; 32]);
		let free_before = <Test as Config>::Currency::balance(&payer);
		assert_ok!(<Test as Config>::Deposit::refund_on_hold(
			HoldReason::StorageDepositReserve,
			&contract,
			Funds::Balance(&payer),
			5,
		));
		assert_eq!(<Test as Config>::Currency::balance(&payer), free_before + 5);
	});
}

/// The same for the pallet account, which has a row per code uploader.
#[test]
fn phase_one_sums_many_uploaders_across_blocks() {
	use frame_support::traits::tokens::fungibles::InspectHold;

	new_test_ext().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let owners = [AccountId32::new([1; 32]), AccountId32::new([2; 32])];
		seed_code_uploads_paid_in_both(&owners[0], &owners[1], &AccountId32::new([3; 32]));
		let uploaders = 30u8;
		for i in 0..uploaders {
			NativeDepositOf::<Test>::insert(&pallet_account, AccountId32::new([i + 10; 32]), 2);
		}
		let owed = 500 + u128::from(uploaders) * 2;

		let (blocks, seen_rows) = run_with_limit(required(), |c| matches!(c, Cursor::CodeRows(_)));

		assert!(seen_rows, "the pallet account's rows should span several steps");
		assert!(blocks > 1, "the migration should span several blocks");
		let reason = HoldReason::CodeUploadDepositReserve;
		assert_eq!(
			<Test as Config>::Currency::balance_on_hold(&reason.into(), &pallet_account),
			owed,
		);
		assert_eq!(
			AssetsHolder::balance_on_hold(PGasAssetId::get(), &reason.into(), &pallet_account),
			1_900 - owed,
		);
	});
}

/// With room for more than the minimum, a step reads several rows and the migration needs
/// fewer blocks, still within the limit.
#[test]
fn phase_two_reads_more_rows_per_block_when_the_meter_allows() {
	new_test_ext().execute_with(|| {
		let hash = H256::repeat_byte(0xCC);
		seed_code_upload(hash, AccountId32::new([1; 32]), 0);
		let address = H160::repeat_byte(0x10);
		seed_contract(address, hash, 1_000);
		let contract = <Test as Config>::AddressMapper::to_account_id(&address);
		for i in 0..40u8 {
			NativeDepositOf::<Test>::insert(&contract, AccountId32::new([i + 10; 32]), 5);
		}

		let roomy = required().saturating_add(
			<<Test as Config>::WeightInfo as WeightInfo>::native_to_pgas_row_step()
				.saturating_mul(20),
		);
		let (blocks, _) = run_with_limit(roomy, |_| false);
		assert!(blocks < 40, "{blocks} blocks for 40 rows with room for 20 extra per block");
	});
}

#[test]
fn eoa_accounts_are_skipped() {
	use crate::test_utils::{ALICE, ALICE_ADDR, BOB, BOB_ADDR};
	use frame_support::traits::tokens::fungibles::InspectHold;

	new_test_ext().execute_with(|| {
		let _ = <Test as Config>::Currency::mint_into(&ALICE, Pallet::<Test>::min_balance());
		let _ = <Test as Config>::Currency::mint_into(&BOB, Pallet::<Test>::min_balance());
		insert_account(ALICE_ADDR, AccountType::EOA);
		<Test as Config>::Currency::mint_into(&ALICE, 400).unwrap();
		<Test as Config>::Currency::hold(&HoldReason::StorageDepositReserve.into(), &ALICE, 400)
			.unwrap();

		let owner = AccountId32::new([1; 32]);
		let hash = H256::repeat_byte(0xDD);
		seed_code_upload(hash, owner.clone(), 0);
		seed_contract(BOB_ADDR, hash, 400);

		run_to_completion();

		assert_eq!(
			AssetsHolder::balance_on_hold(
				PGasAssetId::get(),
				&HoldReason::StorageDepositReserve.into(),
				&BOB,
			),
			400,
		);
		assert_eq!(
			<Test as Config>::Currency::balance_on_hold(
				&HoldReason::StorageDepositReserve.into(),
				&ALICE,
			),
			400,
		);
	});
}

/// `pre_upgrade` rejects the states the first step fails on.
#[cfg(feature = "try-runtime")]
#[test]
fn pre_upgrade_rejects_a_state_it_cannot_run_on() {
	new_test_ext().execute_with(|| {
		let in_code = Pallet::<Test>::in_code_storage_version();
		StorageVersion::new(4).put::<Pallet<Test>>();
		assert!(Conversion::pre_upgrade().is_err());
		in_code.put::<Pallet<Test>>();
		assert!(Conversion::pre_upgrade().is_ok());
		pallet_assets::Asset::<Test>::mutate(PGasAssetId::get(), |details| {
			details.as_mut().expect("the mock registers the PGAS asset").status =
				pallet_assets::AssetStatus::Frozen;
		});
		assert!(Conversion::pre_upgrade().is_err());
		pallet_assets::Asset::<Test>::remove(PGasAssetId::get());
		assert!(Conversion::pre_upgrade().is_err());
	});
}

/// `pre_upgrade` and `post_upgrade` pass on a chain that configured `PGasDeposit` before the
/// conversion, and `post_upgrade` rejects a pallet-account row that was not there before and rows
/// on an account that the migration neither visited nor finds queued for deletion.
///
/// The chain has code uploaded before and after the switch, the later upload with its row, a
/// contract whose deposit was partly paid in native after the switch, and a contract queued for
/// deletion with a row.
#[cfg(feature = "try-runtime")]
#[test]
fn try_runtime_checks_pass_on_late_switch_and_catch_extra_row() {
	new_test_ext().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let owner = AccountId32::new([1; 32]);
		let payer = AccountId32::new([2; 32]);

		let hash = H256::repeat_byte(0xAA);
		seed_code_upload(hash, owner.clone(), 1_000);
		seed_code_upload(H256::repeat_byte(0xAB), owner.clone(), 500);
		NativeDepositOf::<Test>::insert(&pallet_account, &owner, 500);
		let address = H160::repeat_byte(0x10);
		seed_contract(address, hash, 700);
		let contract = <Test as Config>::AddressMapper::to_account_id(&address);
		NativeDepositOf::<Test>::insert(&contract, &payer, 300);
		let terminated = AccountId32::new([7; 32]);
		crate::DeletionQueue::<Test>::insert(
			0u32,
			crate::storage::DeletionQueueItem::<Test>::new(
				vec![0xBB; 24].try_into().unwrap(),
				terminated.clone(),
			),
		);
		NativeDepositOf::<Test>::insert(&terminated, &payer, 100);

		let state = Conversion::pre_upgrade().unwrap();
		run_to_completion();
		assert_ok!(Conversion::post_upgrade(state.clone()));

		let extra = AccountId32::new([3; 32]);
		NativeDepositOf::<Test>::insert(&pallet_account, &extra, 100);
		assert_eq!(
			Conversion::post_upgrade(state.clone()),
			Err("native_to_pgas: pallet-account NativeDepositOf row left without code".into()),
		);
		NativeDepositOf::<Test>::remove(&pallet_account, &extra);

		NativeDepositOf::<Test>::insert(AccountId32::new([9; 32]), &payer, 100);
		assert_eq!(
			Conversion::post_upgrade(state),
			Err("native_to_pgas: NativeDepositOf rows on an account it did not visit".into()),
		);
	});
}

/// `pre_upgrade` and `post_upgrade` pass when the pallet account already holds PGAS code
/// deposits, and `post_upgrade` rejects native code deposits beyond what the rows owe.
///
/// The extra native is 100 of the PGAS hold turned back into native, as a skipped swap would
/// leave it: the total is unchanged, but the native hold is more than the rows owe.
#[cfg(feature = "try-runtime")]
#[test]
fn try_runtime_checks_pass_with_pgas_code_deposits_and_catch_extra_native() {
	use frame_support::traits::tokens::{Fortitude, Precision, fungibles::MutateHold as _};

	new_test_ext().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		seed_code_uploads_paid_in_both(
			&AccountId32::new([1; 32]),
			&AccountId32::new([2; 32]),
			&AccountId32::new([3; 32]),
		);

		let state = Conversion::pre_upgrade().unwrap();
		run_to_completion();
		assert_ok!(Conversion::post_upgrade(state.clone()));

		let reason = HoldReason::CodeUploadDepositReserve;
		AssetsHolder::burn_held(
			PGasAssetId::get(),
			&reason.into(),
			&pallet_account,
			100,
			Precision::Exact,
			Fortitude::Polite,
		)
		.unwrap();
		<Test as Config>::Currency::mint_into(&pallet_account, 100).unwrap();
		<Test as Config>::Currency::hold(&reason.into(), &pallet_account, 100).unwrap();
		assert_eq!(
			Conversion::post_upgrade(state),
			Err("native_to_pgas: pallet account native code deposits do not match its \
			     NativeDepositOf rows"
				.into()),
		);
	});
}

/// The pallet's `try_state` hook.
#[cfg(feature = "try-runtime")]
fn try_state() -> Result<(), sp_runtime::TryRuntimeError> {
	use frame_support::traits::{TryState, TryStateSelect};

	<Pallet<Test> as TryState<u64>>::try_state(
		frame_system::Pallet::<Test>::block_number(),
		TryStateSelect::All,
	)
}

/// On a chain that has not run the conversion, `try_state` fails through the pallet account's
/// native code deposits that no row records, also while a multi-block migration runs, and passes
/// after the conversion. It is skipped below the in-code storage version.
#[cfg(feature = "try-runtime")]
#[test]
fn try_state_requires_the_conversion() {
	for holder in [Holder::Code, Holder::Contract, Holder::Delegated] {
		new_test_ext().execute_with(|| {
			assert_ok!(try_state());
			let history = History { native_after: true, pgas_after: true };
			let (legacy, payer, pgas_payer) =
				(AccountId32::new([1; 32]), AccountId32::new([2; 32]), AccountId32::new([3; 32]));
			seed_holder(holder, history, &legacy, &payer, &pgas_payer);
			if !matches!(holder, Holder::Code) {
				seed_code_upload(H256::repeat_byte(0xCC), legacy.clone(), LEGACY);
			}

			let pallet_rule: Result<(), sp_runtime::TryRuntimeError> =
				Err("native_to_pgas: pallet account native code deposits do not match its \
				     NativeDepositOf rows"
					.into());
			assert_eq!(try_state(), pallet_rule, "{holder:?}");
			crate::tests::MigrationOngoing::set(true);
			assert_eq!(try_state(), pallet_rule, "{holder:?}: while a migration runs");
			crate::tests::MigrationOngoing::set(false);
			let in_code = Pallet::<Test>::in_code_storage_version();
			StorageVersion::new(4).put::<Pallet<Test>>();
			assert_ok!(try_state());
			in_code.put::<Pallet<Test>>();

			run_to_completion();

			assert_ok!(try_state());
		});
	}
}

/// Seeds `holder` with native paid before and after the switch, the later part with a row, and a
/// pallet account whose native code deposit its row covers. Returns `try_state`.
#[cfg(feature = "try-runtime")]
fn try_state_with_unrecorded_native_on(holder: Holder) -> Result<(), sp_runtime::TryRuntimeError> {
	let history = History { native_after: true, pgas_after: false };
	let (legacy, payer, pgas_payer) =
		(AccountId32::new([1; 32]), AccountId32::new([2; 32]), AccountId32::new([3; 32]));
	let (account, reason) = seed_holder(holder, history, &legacy, &payer, &pgas_payer);
	let pallet_account = Pallet::<Test>::account_id();
	seed_code_upload(H256::repeat_byte(0xCC), legacy.clone(), 300);
	NativeDepositOf::<Test>::insert(&pallet_account, &legacy, 300);
	assert!(
		<Test as Config>::Currency::balance_on_hold(&reason.into(), &account) >
			Conversion::recorded_native(&account),
	);
	try_state()
}

/// With the pallet account reconciled, `try_state` passes while a contract holds native that no
/// row records, such as native left on hold when an earlier contract at the address was
/// terminated.
#[cfg(feature = "try-runtime")]
#[test]
fn try_state_accepts_native_without_a_row_on_a_contract() {
	new_test_ext().execute_with(|| {
		assert_ok!(try_state_with_unrecorded_native_on(Holder::Contract));
	});
}

/// With the pallet account reconciled, `try_state` fails while a delegated account holds native
/// that no row records.
#[cfg(feature = "try-runtime")]
#[test]
fn try_state_rejects_native_without_a_row_on_a_delegated_account() {
	new_test_ext().execute_with(|| {
		assert_eq!(
			try_state_with_unrecorded_native_on(Holder::Delegated),
			Err("native_to_pgas: native storage deposit of a delegated account does not match \
			     its NativeDepositOf rows"
				.into()),
		);
	});
}

/// `try_state` fails when the rows of a contract owe more native than it holds.
#[cfg(feature = "try-runtime")]
#[test]
fn try_state_rejects_rows_above_the_native_hold() {
	new_test_ext().execute_with(|| {
		let address = H160::repeat_byte(0x10);
		seed_contract(address, H256::repeat_byte(0xCC), 700);
		let contract = <Test as Config>::AddressMapper::to_account_id(&address);
		NativeDepositOf::<Test>::insert(&contract, AccountId32::new([2; 32]), 800);

		assert_eq!(
			try_state(),
			Err("native_to_pgas: native storage deposit of a contract is below its \
			     NativeDepositOf rows"
				.into()),
		);
	});
}

/// `pre_upgrade` and `post_upgrade` pass when phase 1 rebuilds the pallet account's rows from
/// `CodeInfoOf` (no rows and no PGAS on hold), and `post_upgrade` rejects a rebuilt row that does
/// not match the code deposits.
#[cfg(feature = "try-runtime")]
#[test]
fn try_runtime_checks_pass_when_the_code_rows_are_rebuilt() {
	new_test_ext().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let owner_a = AccountId32::new([1; 32]);
		let owner_b = AccountId32::new([2; 32]);
		seed_code_upload(H256::repeat_byte(0xAA), owner_a.clone(), 1_000);
		seed_code_upload(H256::repeat_byte(0xAB), owner_a.clone(), 500);
		seed_code_upload(H256::repeat_byte(0xBB), owner_b.clone(), 2_000);
		seed_contract(H160::repeat_byte(0x10), H256::repeat_byte(0xAA), 700);
		assert!(NativeDepositOf::<Test>::iter_prefix(&pallet_account).next().is_none());

		let state = Conversion::pre_upgrade().unwrap();
		run_to_completion();
		assert_ok!(Conversion::post_upgrade(state.clone()));
		assert_eq!(NativeDepositOf::<Test>::get(&pallet_account, &owner_a), 1_500);
		assert_eq!(NativeDepositOf::<Test>::get(&pallet_account, &owner_b), 2_000);

		NativeDepositOf::<Test>::insert(&pallet_account, &owner_b, 1_900);
		assert_eq!(
			Conversion::post_upgrade(state),
			Err("native_to_pgas: pallet-account NativeDepositOf row does not match".into()),
		);
	});
}

/// Right after the conversion, `post_upgrade` requires a contract's native hold to equal its rows,
/// while `try_state` accepts more native than the rows record.
///
/// The extra native is 100 of the PGAS hold turned back into native, as a skipped swap would leave
/// it: the total is unchanged.
#[cfg(feature = "try-runtime")]
#[test]
fn post_upgrade_requires_equal_storage_deposits_where_try_state_does_not() {
	use frame_support::traits::tokens::{Fortitude, Precision, fungibles::MutateHold as _};

	new_test_ext().execute_with(|| {
		let address = H160::repeat_byte(0x10);
		seed_contract(address, H256::repeat_byte(0xCC), 700);
		let contract = <Test as Config>::AddressMapper::to_account_id(&address);
		NativeDepositOf::<Test>::insert(&contract, AccountId32::new([2; 32]), 300);

		let state = Conversion::pre_upgrade().unwrap();
		run_to_completion();
		assert_ok!(Conversion::post_upgrade(state.clone()));

		let reason = HoldReason::StorageDepositReserve;
		AssetsHolder::burn_held(
			PGasAssetId::get(),
			&reason.into(),
			&contract,
			100,
			Precision::Exact,
			Fortitude::Polite,
		)
		.unwrap();
		<Test as Config>::Currency::mint_into(&contract, 100).unwrap();
		<Test as Config>::Currency::hold(&reason.into(), &contract, 100).unwrap();
		assert_eq!(
			Conversion::post_upgrade(state),
			Err("native_to_pgas: native storage deposit does not match its NativeDepositOf rows"
				.into()),
		);
		assert_ok!(try_state());
	});
}

/// EVM runtime code that returns nothing.
const EVM_CODE: [u8; 5] = [0x60, 0x00, 0x60, 0x00, 0xf3];

/// A genesis account at `address` running `code`, with no storage.
fn genesis_contract(address: H160, code: Vec<u8>) -> crate::genesis::Account<Test> {
	crate::genesis::Account {
		address,
		balance: Default::default(),
		nonce: 0,
		contract_data: Some(crate::genesis::ContractData {
			code: code.into(),
			storage: Default::default(),
		}),
	}
}

/// A test externality whose genesis config places `contracts`, at the in-code storage version.
fn new_test_ext_with_genesis_contracts(
	contracts: Vec<crate::genesis::Account<Test>>,
) -> sp_io::TestExternalities {
	let config = crate::GenesisConfig::<Test> { accounts: contracts, ..Default::default() };
	ExtBuilder::default().genesis_config(Some(config)).build()
}

/// The code hash of the contract at `address` and the owner and deposit of its `CodeInfoOf` entry.
fn genesis_code_info(address: H160) -> (H256, AccountId32, u128) {
	let account = AccountInfoOf::<Test>::get(address).expect("the genesis build stores it");
	let AccountType::Contract(contract) = account.account_type else {
		panic!("the genesis build stores a contract at {address:?}");
	};
	let info = CodeInfoOf::<Test>::get(contract.code_hash).expect("the genesis build stores it");
	(contract.code_hash, info.owner().clone(), info.deposit())
}

/// On a chain whose genesis config placed a PVM and an EVM contract, whose code holds no code
/// deposit, the rows are rebuilt only for the code a signed account uploaded and paid in native.
/// The `try-runtime` checks and `try_state` pass, and a second run writes nothing.
#[cfg(feature = "try-runtime")]
#[test]
fn rebuild_skips_code_placed_by_the_genesis_config() {
	use pallet_revive_fixtures::compile_module;
	use sp_runtime::StateVersion;

	let pvm = H160::repeat_byte(0x42);
	let evm = H160::repeat_byte(0x43);
	let contracts = vec![
		genesis_contract(pvm, compile_module("dummy").unwrap().0),
		genesis_contract(evm, EVM_CODE.to_vec()),
	];
	new_test_ext_with_genesis_contracts(contracts).execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let reason = HoldReason::CodeUploadDepositReserve;
		let (_, pvm_owner, pvm_deposit) = genesis_code_info(pvm);
		let (_, evm_owner, evm_deposit) = genesis_code_info(evm);
		assert_eq!(pvm_owner, pallet_account);
		assert_eq!(evm_owner, <Test as Config>::AddressMapper::to_account_id(&evm));
		assert!(pvm_deposit > 0 && evm_deposit > 0);
		let uploader = AccountId32::new([1; 32]);
		seed_code_upload(H256::repeat_byte(0xAA), uploader.clone(), 1_000);
		let native_hold =
			<Test as Config>::Currency::balance_on_hold(&reason.into(), &pallet_account);
		assert_eq!(native_hold, 1_000);
		assert!(NativeDepositOf::<Test>::iter_prefix(&pallet_account).next().is_none());

		let state = Conversion::pre_upgrade().unwrap();
		run_to_completion();
		assert_ok!(Conversion::post_upgrade(state));
		assert_ok!(try_state());

		assert_eq!(
			NativeDepositOf::<Test>::iter_prefix(&pallet_account).collect::<Vec<_>>(),
			vec![(uploader, 1_000)],
		);
		assert_eq!(
			<Test as Config>::Currency::balance_on_hold(&reason.into(), &pallet_account),
			native_hold,
		);

		let root = sp_io::storage::root(StateVersion::V1);
		run_to_completion();
		assert_eq!(sp_io::storage::root(StateVersion::V1), root);
	});
}

/// The rebuild credits a contract that owns code other than its own, and skips a contract that
/// owns its own code.
#[test]
fn rebuild_skips_a_contract_only_for_its_own_code() {
	new_test_ext().execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let own_code = H256::repeat_byte(0xCC);
		let other_code = H256::repeat_byte(0xDD);
		let address = H160::repeat_byte(0x10);
		let contract = <Test as Config>::AddressMapper::to_account_id(&address);
		insert_account(address, AccountType::Contract(empty_contract_info(own_code)));
		seed_code_upload(own_code, contract.clone(), 300);
		seed_code_upload(other_code, contract.clone(), 500);

		run_to_completion();

		assert_eq!(
			NativeDepositOf::<Test>::iter_prefix(&pallet_account).collect::<Vec<_>>(),
			vec![(contract, 500)],
		);
	});
}

/// Two contracts the genesis config places with the same EVM code share one `CodeInfoOf` entry,
/// owned by the contract inserted last. The rebuild gives it no row.
#[test]
fn rebuild_skips_evm_code_shared_by_genesis_contracts() {
	let first = H160::repeat_byte(0x43);
	let last = H160::repeat_byte(0x44);
	let contracts =
		vec![genesis_contract(first, EVM_CODE.to_vec()), genesis_contract(last, EVM_CODE.to_vec())];
	new_test_ext_with_genesis_contracts(contracts).execute_with(|| {
		let pallet_account = Pallet::<Test>::account_id();
		let (hash, owner, _) = genesis_code_info(last);
		assert_eq!(genesis_code_info(first).0, hash);
		assert_eq!(CodeInfoOf::<Test>::iter().count(), 1);
		assert_eq!(owner, <Test as Config>::AddressMapper::to_account_id(&last));

		run_to_completion();

		assert!(NativeDepositOf::<Test>::iter_prefix(&pallet_account).next().is_none());
	});
}
