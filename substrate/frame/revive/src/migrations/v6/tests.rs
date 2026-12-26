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

//! v6 on contract accounts in the state of storage version 5.
//!
//! The contracts are deployed through the pallet and then given the references and the balance
//! of a contract account at storage version 5: the existential deposit (ED) minted into the
//! account, a consumer reference of the pallet and no provider reference of the pallet. The ED of
//! a contract is deactivated, the ED of a pre-compile is not. A contract built by the genesis
//! config at storage version 5 has its ED and no reference of the pallet at all.

use super::{Migration, Unchecked};
use crate::{
	AccountInfoOf, Code, Config, ContractInfo, Pallet,
	address::AddressMapper,
	migrations::UncheckedSteppedMigration,
	precompiles::Precompile,
	storage::{AccountInfo, AccountType},
	test_utils::{ALICE, BOB, builder::Contract},
	tests::{Balances, ExtBuilder, IWithInfo, System, Test, WithInfo, builder},
	weights::WeightInfo,
};
use alloy_core::sol_types::SolCall;
use frame_support::{
	StorageNoopGuard, assert_ok,
	migrations::{SteppedMigration, SteppedMigrationError},
	storage::unhashed,
	traits::{
		GetStorageVersion, StorageVersion,
		fungible::{Inspect, InspectHold, Mutate, Unbalanced},
		tokens::{Fortitude, Precision, Preservation},
	},
	weights::{Weight, WeightMeter},
};
use pallet_revive_fixtures::compile_module;
use sp_core::H160;
use sp_runtime::AccountId32;

/// The existential deposit of the native currency in these tests.
const ED: u128 = 50;

/// The reference counters of an account.
#[derive(Debug, PartialEq, Eq)]
struct Refs {
	providers: u32,
	consumers: u32,
}

fn refs(account: &AccountId32) -> Refs {
	Refs { providers: System::providers(account), consumers: System::consumers(account) }
}

/// Total and inactive issuance of the native currency.
fn issuance() -> (u128, u128) {
	(Balances::total_issuance(), Balances::inactive_issuance())
}

/// Test externalities with [`ED`], native currency for ALICE and PGAS for BOB.
///
/// The on-chain storage version is the in-code one, as the pallet refuses to deploy or call
/// contracts below it. A test that runs v6 through the version check puts version 5 after it has
/// set up its contracts.
fn ext() -> sp_io::TestExternalities {
	let mut ext = ExtBuilder::default()
		.existential_deposit(ED)
		.with_pgas_balances(vec![(BOB, 100_000_000_000)])
		.build();
	ext.execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
	});
	ext
}

/// Give `account` the references and the balance of an account at storage version 5: mint the ED
/// into it and take away the provider reference of the pallet. `deactivate` also deactivates the
/// ED, as the pallet did for a contract.
fn to_version_five(account: &AccountId32, deactivate: bool) {
	assert_ok!(<Test as Config>::Currency::mint_into(account, ED));
	if deactivate {
		Balances::deactivate(ED);
	}
	assert_ok!(System::dec_providers(account));
}

/// Deploy a contract from `origin` and give its account the state of storage version 5. ALICE
/// pays the storage deposit in the native currency, which puts a hold on the account. BOB pays in
/// PGAS.
fn contract_at_version_five(origin: AccountId32) -> Contract<Test> {
	let (code, _) = compile_module("dummy").unwrap();
	let contract = builder::bare_instantiate(Code::Upload(code))
		.origin(crate::tests::RuntimeOrigin::signed(origin))
		.build_and_unwrap_contract();
	to_version_five(&contract.account_id, true);
	contract
}

/// Deploy a contract from BOB, at an address of its own salt, and give its account the state of a
/// contract that the genesis config built at storage version 5: the ED, which provides for the
/// account, and no consumer reference.
fn genesis_contract_at_version_five() -> Contract<Test> {
	let (code, _) = compile_module("dummy").unwrap();
	let contract = builder::bare_instantiate(Code::Upload(code))
		.origin(crate::tests::RuntimeOrigin::signed(BOB))
		.salt(Some([0x6e; 32]))
		.build_and_unwrap_contract();
	to_version_five(&contract.account_id, false);
	System::dec_consumers(&contract.account_id);
	contract
}

/// The pre-compile with a contract info, called once so that it has its contract info, and its
/// account in the state of storage version 5.
fn precompile_at_version_five() -> (H160, AccountId32) {
	let address = H160(WithInfo::<Test>::MATCHER.base_address());
	let output = builder::bare_call(address)
		.data(IWithInfo::dummyCall {}.abi_encode())
		.build_and_unwrap_result();
	assert!(!output.did_revert());
	let account = <Test as Config>::AddressMapper::to_account_id(&address);
	to_version_five(&account, false);
	(address, account)
}

/// The balance the contract at `address` can spend.
fn evm_balance(address: &H160) -> sp_core::U256 {
	Pallet::<Test>::evm_balance(address)
}

/// Run the inner migration to completion with an unlimited meter.
fn run() {
	let mut cursor = None;
	while let Some(next) = Unchecked::<Test>::step(cursor, &mut WeightMeter::new()).unwrap() {
		cursor = Some(next);
	}
}

/// Run `Migration` to completion through the version check.
fn run_wrapped() -> Result<Option<H160>, SteppedMigrationError> {
	let mut cursor = None;
	loop {
		match Migration::<Test>::step(cursor, &mut WeightMeter::new()) {
			Ok(Some(next)) => cursor = Some(next),
			other => return other,
		}
	}
}

/// A contract account that holds its ED and nothing else gets the provider reference of the
/// pallet. Its ED, its consumer reference, the balance the contract sees and the issuance do not
/// change.
#[test]
fn adds_a_provider_to_a_contract_account_with_its_ed() {
	ext().execute_with(|| {
		let Contract { addr, account_id: account } = contract_at_version_five(BOB);
		assert_eq!(Balances::total_balance(&account), ED);
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1 });
		let (issuance_before, balance_before) = (issuance(), evm_balance(&addr));

		run();

		assert_eq!(refs(&account), Refs { providers: 2, consumers: 1 });
		assert_eq!(Balances::total_balance(&account), ED, "the ED stays");
		assert_eq!(evm_balance(&addr), balance_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A contract account with more than its ED keeps all of it.
#[test]
fn keeps_the_balance_of_a_contract_account_with_more_than_its_ed() {
	ext().execute_with(|| {
		let Contract { addr, account_id: account } = contract_at_version_five(BOB);
		assert_ok!(<Test as Config>::Currency::mint_into(&account, 100));
		assert_eq!(evm_balance(&addr), Pallet::<Test>::convert_native_to_evm(100u128));
		let issuance_before = issuance();

		run();

		assert_eq!(refs(&account), Refs { providers: 2, consumers: 1 });
		assert_eq!(Balances::total_balance(&account), ED + 100);
		assert_eq!(evm_balance(&addr), Pallet::<Test>::convert_native_to_evm(100u128));
		assert_eq!(issuance(), issuance_before);
	});
}

/// A contract account with a storage deposit on hold gets the provider reference and keeps its
/// hold, its ED and the consumer reference of the hold.
#[test]
fn adds_a_provider_to_a_contract_account_with_a_hold() {
	ext().execute_with(|| {
		let Contract { addr, account_id: account } = contract_at_version_five(ALICE);
		let reason = crate::HoldReason::StorageDepositReserve.into();
		let held = Balances::balance_on_hold(&reason, &account);
		assert!(held > 0, "ALICE pays the storage deposit in the native currency");
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 2 });
		let (issuance_before, balance_before) = (issuance(), evm_balance(&addr));

		run();

		assert_eq!(refs(&account), Refs { providers: 2, consumers: 2 });
		assert_eq!(Balances::balance_on_hold(&reason, &account), held);
		assert_eq!(Balances::free_balance(&account), ED);
		assert_eq!(evm_balance(&addr), balance_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// With the provider reference of the pallet, the free balance of a contract account with a hold
/// can go to zero through `pallet_balances`, and the account stays. Before v6 the ED is the only
/// provider and cannot leave.
#[test]
fn free_balance_of_a_converted_account_with_a_hold_can_go_to_zero() {
	ext().execute_with(|| {
		let Contract { account_id: account, .. } = contract_at_version_five(ALICE);
		let burn = || {
			<Test as Config>::Currency::burn_from(
				&account,
				ED,
				Preservation::Expendable,
				Precision::Exact,
				Fortitude::Polite,
			)
		};
		assert!(burn().is_err(), "before v6 the ED is the only provider");

		run();

		assert_ok!(burn());
		assert_eq!(Balances::free_balance(&account), 0);
		assert!(System::account_exists(&account));
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 2 });
	});
}

/// The account of a pre-compile with a contract info gets the provider reference like a contract
/// account.
#[test]
fn adds_a_provider_to_a_precompile_account() {
	ext().execute_with(|| {
		let (address, account) = precompile_at_version_five();
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1 });
		let (issuance_before, balance_before) = (issuance(), evm_balance(&address));

		run();

		assert_eq!(refs(&account), Refs { providers: 2, consumers: 1 });
		assert_eq!(Balances::total_balance(&account), ED);
		assert_eq!(evm_balance(&address), balance_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// The account of a contract built by the genesis config holds its ED and no reference of the
/// pallet. It gets both the provider and the consumer reference. Its ED, the balance the contract
/// sees and the issuance do not change.
#[test]
fn adds_both_references_to_a_genesis_contract_account() {
	ext().execute_with(|| {
		let Contract { addr, account_id: account } = genesis_contract_at_version_five();
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 0 });
		let (issuance_before, balance_before) = (issuance(), evm_balance(&addr));

		run();

		assert_eq!(refs(&account), Refs { providers: 2, consumers: 1 });
		assert_eq!(Balances::total_balance(&account), ED, "the ED stays");
		assert_eq!(evm_balance(&addr), balance_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// The account of a pre-compile without a consumer reference, as it is when the account existed
/// before the pre-compile stored its contract info, gets both references.
#[test]
fn adds_both_references_to_a_precompile_account_without_a_consumer() {
	ext().execute_with(|| {
		let (address, account) = precompile_at_version_five();
		System::dec_consumers(&account);
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 0 });
		let balance_before = evm_balance(&address);

		run();

		assert_eq!(refs(&account), Refs { providers: 2, consumers: 1 });
		assert_eq!(evm_balance(&address), balance_before);
	});
}

/// A contract row whose account does not exist in the system pallet gets an account with the
/// provider and the consumer reference of the pallet, and no balance.
#[test]
fn adds_both_references_to_a_contract_row_without_an_account() {
	ext().execute_with(|| {
		let address = H160::repeat_byte(0x5a);
		let account = <Test as Config>::AddressMapper::to_account_id(&address);
		Unchecked::<Test>::insert_contract_before(address);
		assert!(!System::account_exists(&account));
		let issuance_before = issuance();

		run();

		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1 });
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(issuance(), issuance_before);
	});
}

/// An account with consumer references besides the one of the pallet keeps their number: it
/// takes no consumer reference.
#[test]
fn keeps_the_consumer_count_of_an_account_with_consumers() {
	ext().execute_with(|| {
		let Contract { account_id: account, .. } = contract_at_version_five(BOB);
		assert_ok!(System::inc_consumers(&account));
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 2 });

		run();

		assert_eq!(refs(&account), Refs { providers: 2, consumers: 2 });
	});
}

/// Rows of plain and delegated EOAs are visited and left alone, and so are their accounts.
#[test]
fn leaves_eoa_accounts_alone() {
	ext().execute_with(|| {
		let eoa = H160::repeat_byte(0x11);
		let delegated = H160::repeat_byte(0x22);
		AccountInfoOf::<Test>::insert(eoa, AccountInfo { account_type: AccountType::EOA, dust: 3 });
		AccountInfoOf::<Test>::insert(
			delegated,
			AccountInfo {
				account_type: AccountType::DelegatedEOA {
					delegate_target: Some(H160::repeat_byte(0x33)),
					contract_info: ContractInfo::new_for_precompile(&delegated),
					payer: None,
				},
				dust: 0,
			},
		);
		for address in [eoa, delegated] {
			let account = <Test as Config>::AddressMapper::to_account_id(&address);
			let _ = <Test as Config>::Currency::set_balance(&account, 10 * ED);
		}
		let _guard = StorageNoopGuard::new();

		run();
	});
}

/// With a meter for one row per step, every step visits one row, and the step after the last row
/// completes the migration. A meter below one row makes no progress.
#[test]
fn visits_one_row_per_item() {
	ext().execute_with(|| {
		let contracts = [contract_at_version_five(BOB), contract_at_version_five(ALICE)];
		AccountInfoOf::<Test>::insert(
			H160::repeat_byte(0x11),
			AccountInfo { account_type: AccountType::EOA, dust: 0 },
		);
		let required = <Test as Config>::WeightInfo::v6_account_info_step();

		assert_eq!(
			Unchecked::<Test>::step(None, &mut WeightMeter::with_limit(Weight::zero())),
			Err(SteppedMigrationError::InsufficientWeight { required }),
		);

		let mut cursor = None;
		let mut steps = 0;
		loop {
			steps += 1;
			let mut meter = WeightMeter::with_limit(required);
			let next = Unchecked::<Test>::step(cursor, &mut meter).unwrap();
			assert_eq!(meter.consumed(), required);
			match next {
				Some(next) => cursor = Some(next),
				None => break,
			}
		}

		assert_eq!(steps, 4);
		for Contract { account_id, .. } in &contracts {
			assert_eq!(System::providers(account_id), 2);
		}
	});
}

/// A row whose value does not decode fails the migration and is left as it was.
#[test]
fn fails_on_a_row_that_does_not_decode() {
	ext().execute_with(|| {
		let key = AccountInfoOf::<Test>::hashed_key_for(H160::repeat_byte(0x11));
		unhashed::put_raw(&key, &[0xff]);
		let _guard = StorageNoopGuard::new();

		assert_eq!(
			Unchecked::<Test>::step(None, &mut WeightMeter::new()),
			Err(SteppedMigrationError::Failed),
		);
	});
}

/// Through the version check: at version 4 v6 fails without touching storage, at version 5 it
/// runs and puts 6, and at version 6, also on a second run, it does nothing.
#[test]
fn runs_only_at_storage_version_five() {
	for (version, expected) in
		[(4, Err(SteppedMigrationError::Failed)), (5, Ok(None)), (6, Ok(None))]
	{
		ext().execute_with(|| {
			let Contract { account_id: account, .. } = contract_at_version_five(BOB);
			StorageVersion::new(version).put::<Pallet<Test>>();
			let runs = version == 5;
			let guard = (!runs).then(StorageNoopGuard::new);

			assert_eq!(run_wrapped(), expected, "at version {version}");

			drop(guard);
			let providers = if runs { 2 } else { 1 };
			assert_eq!(refs(&account), Refs { providers, consumers: 1 }, "at version {version}");
			let after = if runs { 6 } else { version };
			assert_eq!(Pallet::<Test>::on_chain_storage_version(), after, "at version {version}");

			if runs {
				let _guard = StorageNoopGuard::new();
				assert_eq!(run_wrapped(), Ok(None), "a second run does nothing");
			}
		});
	}
}

/// `pre_upgrade` and `post_upgrade` of `Migration` pass around a full run from version 5 over a
/// contract, a contract with a hold, a contract built by the genesis config and a pre-compile.
#[cfg(feature = "try-runtime")]
#[test]
fn pre_and_post_upgrade_pass_through_the_version_check() {
	ext().execute_with(|| {
		contract_at_version_five(BOB);
		contract_at_version_five(ALICE);
		let genesis = genesis_contract_at_version_five();
		precompile_at_version_five();
		StorageVersion::new(5).put::<Pallet<Test>>();

		let state = Migration::<Test>::pre_upgrade().unwrap();
		assert_eq!(run_wrapped(), Ok(None));
		assert_eq!(Migration::<Test>::post_upgrade(state), Ok(()));
		assert_eq!(Pallet::<Test>::on_chain_storage_version(), 6);
		assert_eq!(refs(&genesis.account_id), Refs { providers: 2, consumers: 1 });
	});
}

/// `pre_upgrade` rejects a row the migration fails on.
#[cfg(feature = "try-runtime")]
#[test]
fn pre_upgrade_rejects_a_row_that_does_not_decode() {
	ext().execute_with(|| {
		let key = AccountInfoOf::<Test>::hashed_key_for(H160::repeat_byte(0x11));
		unhashed::put_raw(&key, &[0xff]);

		assert!(<Unchecked<Test> as UncheckedSteppedMigration>::pre_upgrade().is_err());
	});
}

/// `post_upgrade` fails when a contract account has no provider or no consumer reference, when
/// the dust of a contract account changed, when a row is at another address and when the number
/// of contract accounts changed.
#[cfg(feature = "try-runtime")]
#[test]
fn post_upgrade_checks_every_contract_account() {
	let post_upgrade = |state| <Unchecked<Test> as UncheckedSteppedMigration>::post_upgrade(state);
	let not_converted = Err("v6: a contract account is not converted as expected".into());
	ext().execute_with(|| {
		let Contract { addr, account_id: account } = contract_at_version_five(BOB);
		let state = <Unchecked<Test> as UncheckedSteppedMigration>::pre_upgrade().unwrap();
		run();
		assert_eq!(post_upgrade(state.clone()), Ok(()));
		let set_refs = |refs: Refs| {
			frame_system::Account::<Test>::mutate(&account, |info| {
				info.providers = refs.providers;
				info.consumers = refs.consumers;
			})
		};
		let converted = refs(&account);

		set_refs(Refs { providers: 0, consumers: converted.consumers });
		assert_eq!(post_upgrade(state.clone()), not_converted);
		set_refs(Refs { providers: converted.providers, consumers: 0 });
		assert_eq!(post_upgrade(state.clone()), not_converted);
		set_refs(converted);

		let set_dust = |dust| {
			AccountInfoOf::<Test>::mutate(addr, |info| {
				info.as_mut().expect("the contract has a row").dust = dust
			})
		};
		set_dust(1);
		assert_eq!(post_upgrade(state.clone()), not_converted);
		set_dust(0);

		let other = H160::repeat_byte(0x77);
		let other_account = <Test as Config>::AddressMapper::to_account_id(&other);
		let Refs { providers, consumers } = refs(&account);
		let row = AccountInfoOf::<Test>::take(addr).expect("the contract has a row");
		AccountInfoOf::<Test>::insert(other, row);
		frame_system::Account::<Test>::mutate(&other_account, |info| {
			info.providers = providers;
			info.consumers = consumers;
		});
		assert_eq!(post_upgrade(state.clone()), not_converted);
		let row = AccountInfoOf::<Test>::take(other).expect("the row was moved here");
		AccountInfoOf::<Test>::insert(addr, row);
		frame_system::Account::<Test>::remove(&other_account);
		assert_eq!(post_upgrade(state.clone()), Ok(()));

		contract_at_version_five(ALICE);
		assert_eq!(post_upgrade(state), Err("v6: the number of contract accounts changed".into()));
	});
}

/// `post_upgrade` passes when, between `pre_upgrade` and `post_upgrade`, a contract account
/// receives a transfer, takes a provider and a consumer reference of another pallet, and the
/// issuance changes, as the hooks of other pallets can do on a live chain.
#[cfg(feature = "try-runtime")]
#[test]
fn post_upgrade_ignores_what_other_pallets_change() {
	ext().execute_with(|| {
		let Contract { account_id: account, .. } = contract_at_version_five(BOB);
		let state = <Unchecked<Test> as UncheckedSteppedMigration>::pre_upgrade().unwrap();

		assert_ok!(<Test as Config>::Currency::mint_into(&account, 1_000));
		System::inc_providers(&account);
		assert_ok!(System::inc_consumers(&account));
		Balances::deactivate(1);
		run();

		assert_eq!(<Unchecked<Test> as UncheckedSteppedMigration>::post_upgrade(state), Ok(()));
	});
}
