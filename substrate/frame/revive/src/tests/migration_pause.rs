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

//! The pallet refuses calls, instantiations, code upload and removal, `set_code` and their dry
//! runs while a multi-block migration is running and while the on-chain storage version is below
//! the in-code one.

use crate::{
	AccountInfoOf, Code, CodeInfoOf, Config, ContractAccessError, Error, EthTransactError,
	ExecConfig, Pallet,
	evm::GenericTransaction,
	storage::AccountType,
	test_utils::{ALICE, ALICE_ADDR, builder::Contract, deposit_limit},
	tests::{Contracts, ExtBuilder, MigrationOngoing, RuntimeOrigin, Test, builder},
};
use frame_support::{
	assert_err_ignore_postinfo, assert_noop, assert_ok,
	storage::{StoragePrefixedMap, unhashed},
	traits::{StorageVersion, fungible::Mutate},
};
use pallet_revive_fixtures::{FixtureType, compile_module_with_type};
use sp_core::{H160, U256};
use test_case::{test_case, test_matrix};

fn assert_ongoing<R: core::fmt::Debug>(result: Result<R, sp_runtime::DispatchError>) {
	assert_eq!(result.unwrap_err(), Error::<Test>::MigrationsOngoing.into());
}

/// Dry runs `addr` through the bare call and instantiate entry points and as an Ethereum
/// transaction, and asserts that each is refused with [`Error::MigrationsOngoing`].
fn assert_dry_runs_refused(addr: H160, binary: Vec<u8>) {
	assert_ongoing(
		builder::bare_call(addr)
			.exec_config(ExecConfig::new_substrate_tx().with_dry_run(None))
			.build()
			.result,
	);
	assert_ongoing(
		builder::bare_instantiate(Code::Upload(binary))
			.salt(Some([9; 32]))
			.exec_config(ExecConfig::new_substrate_tx().with_dry_run(None))
			.build()
			.result,
	);
	let tx = GenericTransaction { from: Some(ALICE_ADDR), to: Some(addr), ..Default::default() };
	match Pallet::<Test>::dry_run_eth_transact(tx, None, true, None) {
		Err(EthTransactError::Message(message)) => {
			assert!(message.contains("MigrationsOngoing"), "{message}")
		},
		other => panic!("expected the dry run to be refused, got {other:?}"),
	}
}

/// While a migration runs, or while the on-chain storage version is below the in-code one with no
/// migration cursor, calls and instantiations (dispatchables and bare entry points), Ethereum
/// transactions, their dry runs and code management are refused and change nothing. Once the
/// storage is migrated everything works again.
///
/// `code_hash` is the code a contract deployed from `binary` runs, and `other_binary` is code as
/// `upload_code` stores it. For Solc these are the runtime code, not the deploy code.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn state_changes_are_refused_until_the_storage_is_migrated(
	fixture_type: FixtureType,
	version_behind: bool,
) {
	use frame_support::traits::GetStorageVersion;

	let runtime_type = match fixture_type {
		FixtureType::Solc => FixtureType::SolcRuntime,
		other => other,
	};
	let (binary, _) = compile_module_with_type("Dummy", fixture_type).unwrap();
	let (_, code_hash) = compile_module_with_type("Dummy", runtime_type).unwrap();
	let (other_binary, other_code_hash) =
		compile_module_with_type("Counter", runtime_type).unwrap();
	assert_ne!(code_hash, other_code_hash);

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(binary.clone())).build_and_unwrap_contract();
		assert_ok!(Contracts::upload_code(
			RuntimeOrigin::signed(ALICE),
			other_binary.clone(),
			deposit_limit::<Test>(),
		));
		let contract_code_hash = || match AccountInfoOf::<Test>::get(addr).unwrap().account_type {
			AccountType::Contract(info) => info.code_hash,
			_ => panic!("not a contract"),
		};
		assert_eq!(contract_code_hash(), code_hash);

		let in_code = Pallet::<Test>::in_code_storage_version();
		if version_behind {
			StorageVersion::new(4).put::<Pallet<Test>>();
		} else {
			MigrationOngoing::set(true);
		}

		assert_ongoing(builder::bare_call(addr).build().result);
		assert_ongoing(
			builder::bare_instantiate(Code::Upload(binary.clone()))
				.salt(Some([1; 32]))
				.build()
				.result,
		);
		assert_err_ignore_postinfo!(builder::call(addr).build(), Error::<Test>::MigrationsOngoing);
		assert_err_ignore_postinfo!(
			builder::instantiate_with_code(binary.clone()).salt(Some([2; 32])).build(),
			Error::<Test>::MigrationsOngoing
		);
		assert_err_ignore_postinfo!(
			builder::instantiate(code_hash).salt(Some([3; 32])).build(),
			Error::<Test>::MigrationsOngoing
		);
		assert_err_ignore_postinfo!(
			builder::eth_call(addr).build(),
			Error::<Test>::MigrationsOngoing
		);
		assert_err_ignore_postinfo!(
			builder::eth_instantiate_with_code(binary.clone()).build(),
			Error::<Test>::MigrationsOngoing
		);
		assert_ongoing(Contracts::bare_upload_code(
			RuntimeOrigin::signed(ALICE),
			binary.clone(),
			deposit_limit::<Test>(),
		));
		assert_noop!(
			Contracts::upload_code(
				RuntimeOrigin::signed(ALICE),
				binary.clone(),
				deposit_limit::<Test>(),
			),
			Error::<Test>::MigrationsOngoing
		);
		assert_err_ignore_postinfo!(
			Contracts::remove_code(RuntimeOrigin::signed(ALICE), other_code_hash),
			Error::<Test>::MigrationsOngoing
		);
		assert_noop!(
			Contracts::set_code(RuntimeOrigin::root(), addr, other_code_hash),
			Error::<Test>::MigrationsOngoing
		);
		assert!(CodeInfoOf::<Test>::contains_key(other_code_hash));
		assert_eq!(contract_code_hash(), code_hash);

		assert_dry_runs_refused(addr, binary.clone());

		MigrationOngoing::set(false);
		in_code.put::<Pallet<Test>>();
		assert_ok!(builder::bare_call(addr).build().result);
		assert_ok!(
			builder::bare_call(addr)
				.exec_config(ExecConfig::new_substrate_tx().with_dry_run(None))
				.build()
				.result
		);
		assert_ok!(Contracts::remove_code(RuntimeOrigin::signed(ALICE), other_code_hash));
		assert!(!CodeInfoOf::<Test>::contains_key(other_code_hash));
	});
}

/// `on_idle` leaves a queued deletion untouched while a migration runs or the on-chain storage
/// version is below the in-code one, charging only the base weight of the deletion queue. Once the
/// storage is migrated it deletes the child trie and the `NativeDepositOf` rows of the entry.
#[test_case(false; "migration running")]
#[test_case(true; "storage version behind")]
fn on_idle_deletes_nothing_until_the_storage_is_migrated(version_behind: bool) {
	use crate::{ContractInfo, DeletionQueue, NativeDepositOf, TrieId, weights::WeightInfo};
	use frame_support::{
		storage::child::{self, ChildInfo},
		traits::{GetStorageVersion, Hooks},
		weights::Weight,
	};
	use sp_runtime::AccountId32;

	ExtBuilder::default().build().execute_with(|| {
		let trie_id: TrieId = vec![7; 32].try_into().unwrap();
		let trie = ChildInfo::new_default(&trie_id);
		let account = AccountId32::new([7; 32]);
		child::put(&trie, &[1; 32], &1u32);
		NativeDepositOf::<Test>::insert(&account, &ALICE, 1);
		ContractInfo::<Test>::queue_for_deletion(trie_id, account.clone());
		let queued = || {
			(
				DeletionQueue::<Test>::iter().count(),
				NativeDepositOf::<Test>::contains_key(&account, &ALICE),
				child::get::<u32>(&trie, &[1; 32]),
			)
		};
		assert_eq!(queued(), (1, true, Some(1)));

		let in_code = Pallet::<Test>::in_code_storage_version();
		if version_behind {
			StorageVersion::new(4).put::<Pallet<Test>>();
		} else {
			MigrationOngoing::set(true);
		}
		assert_eq!(
			Contracts::on_idle(1, Weight::MAX),
			<Test as Config>::WeightInfo::deletion_queue_batch()
		);
		assert_eq!(queued(), (1, true, Some(1)));

		MigrationOngoing::set(false);
		in_code.put::<Pallet<Test>>();
		Contracts::on_idle(1, Weight::MAX);
		assert_eq!(queued(), (0, false, None));
	});
}

/// In the block that enacts new code no migration cursor exists yet, but the on-chain storage
/// version is below the in-code one. Calls and dry runs are refused. The read-only getters are
/// served and read a row that a migration has not moved yet as absent.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn calls_are_refused_below_the_in_code_storage_version(fixture_type: FixtureType) {
	use frame_support::traits::GetStorageVersion;

	let (binary, _) = compile_module_with_type("Dummy", fixture_type).unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(binary.clone())).build_and_unwrap_contract();
		let dust: u32 = 7;
		AccountInfoOf::<Test>::mutate(addr, |info| {
			info.as_mut().expect("the contract was just instantiated").dust = dust
		});
		let code = Pallet::<Test>::code(&addr);
		let balance = Pallet::<Test>::evm_balance(&addr);
		assert!(!code.is_empty());
		assert_eq!(Pallet::<Test>::get_storage(addr, [0; 32]), Ok(None));

		let in_code = Pallet::<Test>::in_code_storage_version();
		StorageVersion::new(4).put::<Pallet<Test>>();
		assert!(!MigrationOngoing::get());

		assert_dry_runs_refused(addr, binary.clone());
		assert_ongoing(builder::bare_call(addr).build().result);

		let moved_key = AccountInfoOf::<Test>::hashed_key_for(addr);
		let unmoved_key = [&AccountInfoOf::<Test>::final_prefix()[..], addr.as_bytes()].concat();
		let row = unhashed::get_raw(&moved_key).expect("the contract has a row");
		unhashed::kill(&moved_key);
		unhashed::put_raw(&unmoved_key, &row);

		assert!(Pallet::<Test>::code(&addr).is_empty());
		assert_eq!(Pallet::<Test>::evm_balance(&addr), balance - U256::from(dust));
		assert_eq!(
			Pallet::<Test>::get_storage(addr, [0; 32]),
			Err(ContractAccessError::DoesntExist)
		);
		assert_eq!(
			Pallet::<Test>::get_storage_var_key(addr, vec![0; 32]),
			Err(ContractAccessError::DoesntExist)
		);

		unhashed::kill(&unmoved_key);
		unhashed::put_raw(&moved_key, &row);
		in_code.put::<Pallet<Test>>();
		assert_eq!(Pallet::<Test>::code(&addr), code);
		assert_ok!(
			builder::bare_call(addr)
				.exec_config(ExecConfig::new_substrate_tx().with_dry_run(None))
				.build()
				.result
		);
	});
}
