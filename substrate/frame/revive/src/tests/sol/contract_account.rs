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

//! The account of a contract.
//!
//! The pallet holds a provider and a consumer reference on the account of every contract, so the
//! account needs no balance to exist. The account costs an account deposit as part of the base
//! deposit of the contract, paid in the currency that pays the deposit. The existential deposit
//! (ED) of the native currency is only needed for the account to hold a free native balance: the
//! origin of the transaction pays it when value is first sent to the contract. A contract that is
//! deleted is always deleted as a whole, whatever other pallets hold on its account. Creating or
//! deleting a contract neither mints nor burns native currency.

use crate::{
	BalanceOf, Code, Config, ContractInfo, ContractResult, Error, EthTxInfo, ExecConfig,
	ExecReturnValue, FreezeReason, H160, HoldReason, NativeDepositOf, Pallet, StorageDeposit,
	Weight, WeightInfo,
	address::{AddressMapper, create1},
	evm::{GenericTransaction, fees::InfoT},
	metering::TransactionLimits,
	migrations::v6,
	precompiles::Precompile,
	storage::AccountInfo,
	test_utils::{
		ALICE, ALICE_ADDR, BOB, CHARLIE, DJANGO, DJANGO_ADDR, WEIGHT_LIMIT,
		builder::{BareCallBuilder, Contract},
	},
	tests::{
		Assets, AssetsFreezer, AssetsHolder, Balances, ExtBuilder, INoInfo, IWithInfo, NoInfo,
		PGAS_ASSET_ID, RuntimeCall, RuntimeEvent, RuntimeOrigin, System, Test, WithInfo, builder,
		pallet_dummy,
		test_utils::{
			contract_base_deposit, decode_error, dispatch_eth_transaction, expected_deposit,
			fund_pallet_account, get_balance, get_balance_on_hold, get_contract,
			get_contract_checked,
		},
	},
};
use alloy_core::{
	primitives::{Address, Bytes, U256},
	sol_types::{SolCall, SolConstructor},
};
use codec::Encode;
use frame_support::{
	assert_err, assert_noop, assert_ok,
	migrations::SteppedMigration,
	storage::{TransactionOutcome, with_transaction},
	traits::{
		GetStorageVersion, StorageVersion,
		fungible::{Balanced, Inspect, Mutate, MutateHold, Unbalanced},
		tokens::{
			Preservation,
			fungibles::{
				Inspect as FungiblesInspect, InspectFreeze, InspectHold as FungiblesInspectHold,
				Mutate as FungiblesMutate,
			},
		},
	},
	weights::WeightMeter,
};
use pallet_revive_fixtures::{
	AccountHolder, AccountHolderFactory, Burn, ConstructorCalls, ConstructorCallsFactory,
	FixtureType, StipendSender, Terminate, compile_module_with_type,
};
use pallet_revive_uapi::{SYSTEM_PRECOMPILE_ADDR, precompiles::system::ISystem};
use pretty_assertions::assert_eq;
use sp_runtime::{AccountId32, DispatchError, TokenError};
use test_case::{test_case, test_matrix};

/// The existential deposit of the native currency in these tests.
const ED: u128 = 50;

/// `AccountHolder.MODE_STAY`: the constructor does nothing.
const MODE_STAY: u8 = 0;
/// `AccountHolder.MODE_DIE`: the constructor runs `SELFDESTRUCT`.
const MODE_DIE: u8 = 1;
/// Not a mode `AccountHolder` knows: its constructor reverts.
const MODE_INVALID: u8 = 2;

/// Total and inactive issuance of the native currency.
#[derive(Debug, PartialEq, Eq)]
struct Issuance {
	total: u128,
	inactive: u128,
}

fn issuance() -> Issuance {
	Issuance { total: Balances::total_issuance(), inactive: Balances::inactive_issuance() }
}

/// The reference counters of an account.
#[derive(Debug, PartialEq, Eq)]
struct Refs {
	providers: u32,
	consumers: u32,
	sufficients: u32,
}

fn refs(account: &AccountId32) -> Refs {
	Refs {
		providers: System::providers(account),
		consumers: System::consumers(account),
		sufficients: System::sufficients(account),
	}
}

/// The references of an account that does not exist.
const NO_REFS: Refs = Refs { providers: 0, consumers: 0, sufficients: 0 };

/// The code upload deposits the pallet account holds in the native currency.
fn upload_deposits() -> u128 {
	get_balance_on_hold(&HoldReason::CodeUploadDepositReserve.into(), &Pallet::<Test>::account_id())
}

/// The code upload deposits the pallet account holds in PGAS.
fn pgas_upload_deposits() -> u128 {
	AssetsHolder::balance_on_hold(
		PGAS_ASSET_ID,
		&HoldReason::CodeUploadDepositReserve.into(),
		&Pallet::<Test>::account_id(),
	)
}

/// The storage deposit `account` holds in the native currency.
fn storage_deposit_held(account: &AccountId32) -> u128 {
	get_balance_on_hold(&HoldReason::StorageDepositReserve.into(), account)
}

/// The storage deposit `account` holds in PGAS.
fn pgas_storage_deposit_held(account: &AccountId32) -> u128 {
	AssetsHolder::balance_on_hold(PGAS_ASSET_ID, &HoldReason::StorageDepositReserve.into(), account)
}

fn pgas(account: &AccountId32) -> u128 {
	Assets::balance(PGAS_ASSET_ID, account)
}

fn account_of(addr: &H160) -> AccountId32 {
	<Test as Config>::AddressMapper::to_account_id(addr)
}

/// The balance the contract at `addr` can spend, in the unit of the native currency.
fn evm_balance(addr: &H160) -> u128 {
	let balance = Pallet::<Test>::evm_balance(addr);
	let unit = Pallet::<Test>::convert_native_to_evm(1u128);
	assert!((balance % unit).is_zero(), "no dust in these tests");
	(balance / unit).as_u128()
}

/// Whether one ED was transferred from `from` to `to`.
fn ed_transferred(from: &AccountId32, to: &AccountId32) -> bool {
	System::events().iter().any(|record| {
		record.event ==
			RuntimeEvent::Balances(pallet_balances::Event::Transfer {
				from: from.clone(),
				to: to.clone(),
				amount: ED,
			})
	})
}

/// `value` of the native currency as a contract passes it.
fn evm(value: u128) -> U256 {
	U256::from_limbs(Pallet::<Test>::convert_native_to_evm(value).0)
}

fn constructor(mode: u8) -> Vec<u8> {
	AccountHolder::constructorCall { mode, beneficiary: DJANGO_ADDR.0.into() }.abi_encode()
}

fn store(count: u64) -> Vec<u8> {
	AccountHolder::storeCall { first: U256::ZERO, count: U256::from(count) }.abi_encode()
}

fn clear(count: u64) -> Vec<u8> {
	AccountHolder::clearCall { first: U256::ZERO, count: U256::from(count) }.abi_encode()
}

fn create(count: u64, value: u128, mode: u8) -> Vec<u8> {
	AccountHolderFactory::createCall {
		count: U256::from(count),
		value: evm(value),
		mode,
		beneficiary: DJANGO_ADDR.0.into(),
	}
	.abi_encode()
}

fn created(output: &ExecReturnValue) -> Vec<H160> {
	assert!(!output.did_revert());
	AccountHolderFactory::createCall::abi_decode_returns(&output.data)
		.unwrap()
		.iter()
		.map(|addr| H160::from_slice(addr.as_slice()))
		.collect()
}

fn send(to: &H160, value: u128) -> Vec<u8> {
	AccountHolderFactory::sendCall { to: to.0.into(), value: evm(value) }.abi_encode()
}

/// The exec config of an Ethereum transaction: deposits come out of the fee it prepaid.
fn eth_tx_config() -> ExecConfig<Test> {
	let mut exec_config = ExecConfig::new_substrate_tx();
	exec_config.collect_deposit_from_hold = Some((0u32.into(), Default::default()));
	exec_config
}

/// ALICE, CHARLIE and DJANGO hold native currency and no PGAS. BOB holds PGAS (see [`ext`]) and
/// no native currency.
fn fund_accounts() {
	let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
	let _ = <Test as Config>::Currency::set_balance(&CHARLIE, 100_000_000_000);
	let _ = <Test as Config>::Currency::set_balance(&DJANGO, 1_000_000);
}

/// Test externalities with `ed` as the existential deposit of the native currency, and PGAS for
/// BOB.
fn ext(ed: u128) -> sp_io::TestExternalities {
	ExtBuilder::default()
		.existential_deposit(ed)
		.with_pgas_balances(vec![(BOB, 100_000_000_000)])
		.build()
}

/// Deploy an `AccountHolder` from ALICE, which also stores its code, and return the code to
/// deploy further instances with. ALICE pays the code deposit, so the other deployers only pay
/// for their contract. A test calls this once.
fn holder_code(fixture_type: FixtureType) -> Code {
	let (code, _) = compile_module_with_type("AccountHolder", fixture_type).unwrap();
	let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
		.constructor_data(constructor(MODE_STAY))
		.build_and_unwrap_contract();
	match fixture_type {
		FixtureType::Resolc => Code::Existing(get_contract(&addr).code_hash),
		_ => Code::Upload(code),
	}
}

/// Deploy an `AccountHolderFactory` from ALICE with `value`. The code of `AccountHolder` has to
/// be stored already, see [`holder_code`].
fn deploy_factory(fixture_type: FixtureType, value: u128) -> Contract<Test> {
	let (code, _) = compile_module_with_type("AccountHolderFactory", fixture_type).unwrap();
	builder::bare_instantiate(Code::Upload(code))
		.native_value(value)
		.build_and_unwrap_contract()
}

/// Deploy an `AccountHolder` from BOB, who holds no native currency. Its account has no native
/// balance.
fn deploy_without_native_balance(code: Code) -> Contract<Test> {
	let contract = builder::bare_instantiate(code)
		.origin(RuntimeOrigin::signed(BOB))
		.constructor_data(constructor(MODE_STAY))
		.build_and_unwrap_contract();
	assert_eq!(Balances::total_balance(&contract.account_id), 0);
	contract
}

/// Asserts that a call failed because a nested instantiation was refused with `error`. A PolkaVM
/// contract traps with the error, so the whole call fails with it. In the EVM, `CREATE` returns
/// the zero address instead, and Solidity's `new` reverts the caller.
fn assert_nested_creation_refused(
	fixture_type: FixtureType,
	result: Result<ExecReturnValue, DispatchError>,
	error: Error<Test>,
) {
	match fixture_type {
		FixtureType::Resolc => {
			assert_err!(result, error);
		},
		_ => assert!(result.unwrap().did_revert()),
	}
}

/// Runs `operation` in a storage layer that is rolled back afterwards, as a dry run through the
/// runtime API is.
fn without_commit<R>(operation: impl FnOnce() -> R) -> R {
	with_transaction(|| TransactionOutcome::Rollback(Ok::<_, DispatchError>(operation()))).unwrap()
}

/// A deployer that holds native currency pays the account deposit as part of the base deposit,
/// which goes on hold on the account of its contract. It pays no ED: the account has no free
/// balance. The reported storage deposit is what the origin paid, and is what a dry run reports.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn deployer_with_native_currency_pays_the_account_deposit(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("AccountHolder", fixture_type).unwrap();
	ext(ED).execute_with(|| {
		fund_accounts();
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);
		let uploads_before = upload_deposits();
		let instantiate = || {
			builder::bare_instantiate(Code::Upload(code.clone()))
				.constructor_data(constructor(MODE_STAY))
				.build()
		};

		let dry_run = without_commit(instantiate);
		let result = instantiate();
		assert_eq!(dry_run.storage_deposit, result.storage_deposit);
		let output = result.result.unwrap();
		assert!(!output.result.did_revert());
		let account = account_of(&output.addr);

		assert_eq!(
			refs(&account),
			Refs { providers: 1, consumers: 2, sufficients: 1 },
			"the pallet provides for the account and consumes it, the deposit on hold consumes it \
			 and the PGAS ED of the account is a sufficient reference",
		);
		assert_eq!(Balances::free_balance(&account), 0, "the account holds no ED");
		assert!(!ed_transferred(&ALICE, &account), "the origin pays no ED");

		assert_eq!(
			ContractInfo::<Test>::account_deposit(),
			ED,
			"the account deposit is the same amount as the ED",
		);
		let held = storage_deposit_held(&account);
		assert_eq!(held, contract_base_deposit(&output.addr), "the account deposit is held");
		assert_eq!(held, get_contract(&output.addr).storage_base_deposit());
		assert_eq!(Balances::total_balance(&account), held);

		let deposits = held + upload_deposits() - uploads_before;
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(deposits));
		assert_eq!(alice_before - get_balance(&ALICE), deposits);
		assert_eq!(issuance(), issuance_before, "nothing is minted");
	});
}

/// A deployer that holds PGAS and no native currency creates a contract, directly or through a
/// factory. It pays the whole base deposit, the account deposit included, in PGAS. The account
/// gets no native balance and is kept alive by the references of the pallet.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn pgas_deployer_needs_no_native_currency(fixture_type: FixtureType, nested: bool) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, .. } = deploy_factory(fixture_type, 0);
		assert_eq!(Balances::total_balance(&BOB), 0);
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let pgas_before = pgas(&BOB);
		let uploads_before = (upload_deposits(), pgas_upload_deposits());

		let (addr, storage_deposit) = if nested {
			let result = BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(BOB), factory)
				.data(create(1, 0, MODE_STAY))
				.build();
			(created(&result.result.unwrap())[0], result.storage_deposit)
		} else {
			let result = builder::bare_instantiate(code)
				.origin(RuntimeOrigin::signed(BOB))
				.constructor_data(constructor(MODE_STAY))
				.build();
			let output = result.result.unwrap();
			assert!(!output.result.did_revert());
			(output.addr, result.storage_deposit)
		};
		let account = account_of(&addr);

		assert_eq!(Balances::total_balance(&account), 0, "no native balance on the account");
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
		assert_eq!(Balances::total_balance(&BOB), 0, "BOB still holds no native currency");

		let held = pgas_storage_deposit_held(&account);
		assert_eq!(
			held,
			contract_base_deposit(&addr),
			"the base deposit, the account deposit included, is held in PGAS",
		);
		assert_eq!((upload_deposits(), pgas_upload_deposits()), uploads_before);
		assert_eq!(storage_deposit, StorageDeposit::Charge(held), "no ED is charged");
		assert_eq!(pgas_before - pgas(&BOB), held);

		assert_eq!(issuance(), issuance_before, "no native currency is minted");
		// The PGAS backend mints and freezes the PGAS ED of the account.
		let pgas_ed = Assets::minimum_balance(PGAS_ASSET_ID);
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before + pgas_ed);
		assert_eq!(
			AssetsFreezer::balance_frozen(
				PGAS_ASSET_ID,
				&FreezeReason::PGasMinBalance.into(),
				&account
			),
			pgas_ed,
		);
	});
}

/// A deployer that holds both currencies pays the deposits, the account deposit included, in
/// PGAS. Its native currency is not touched.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn deployer_with_both_currencies_pays_the_deposits_in_pgas(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let _ = <Test as Config>::Currency::set_balance(&BOB, 1_000);
		let issuance_before = issuance();
		let pgas_before = pgas(&BOB);

		let result = builder::bare_instantiate(code)
			.origin(RuntimeOrigin::signed(BOB))
			.constructor_data(constructor(MODE_STAY))
			.build();
		let output = result.result.unwrap();
		let account = account_of(&output.addr);

		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(storage_deposit_held(&account), 0, "no native storage deposit");
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
		let held = pgas_storage_deposit_held(&account);
		assert_eq!(held, contract_base_deposit(&output.addr), "the account deposit is held");
		assert_eq!(get_balance(&BOB), 1_000, "BOB pays no native currency");
		assert_eq!(pgas_before - pgas(&BOB), held, "BOB pays the deposits in PGAS");
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(held));
		assert_eq!(issuance(), issuance_before);
	});
}

/// The first value a contract without native balance receives needs the ED on top. The origin of
/// the transaction pays it, also when another contract sends the value. It is reported as storage
/// deposit. From then on the account takes any amount.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn value_sent_to_a_contract_without_native_balance_charges_the_ed_to_the_origin(
	fixture_type: FixtureType,
	nested: bool,
) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		let send_value = || {
			if nested {
				let result = builder::bare_call(factory).data(send(&addr, VALUE)).build();
				let output = result.result.unwrap();
				assert!(AccountHolderFactory::sendCall::abi_decode_returns(&output.data).unwrap());
				result.storage_deposit
			} else {
				let result = builder::bare_call(addr).native_value(VALUE).build();
				assert!(!result.result.unwrap().did_revert());
				result.storage_deposit
			}
		};
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);
		let factory_before = get_balance(&factory_account);

		assert_eq!(send_value(), StorageDeposit::Charge(ED));

		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert_eq!(evm_balance(&addr), VALUE, "the contract sees the value it was sent");
		assert!(ed_transferred(&ALICE, &account), "the ED comes from the origin");
		assert_eq!(
			refs(&account),
			Refs { providers: 2, consumers: 1, sufficients: 1 },
			"the free balance now provides for the account as well",
		);
		let paid =
			(alice_before - get_balance(&ALICE), factory_before - get_balance(&factory_account));
		assert_eq!(paid, if nested { (ED, VALUE) } else { (ED + VALUE, 0) });

		// The account holds the ED now, so the next transfer needs none.
		assert_eq!(send_value(), StorageDeposit::Charge(0));
		assert_eq!(Balances::free_balance(&account), ED + 2 * VALUE);
		assert_eq!(issuance(), issuance_before);
	});
}

/// An origin that cannot pay the ED cannot make a contract send value to a contract without
/// native balance. The transfer fails and nothing is charged. In the EVM the sending contract
/// sees the failed call and carries on. A PolkaVM contract traps with the error, so the whole
/// call fails with it.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn value_is_refused_if_the_origin_cannot_pay_the_ed(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		let issuance_before = issuance();
		let factory_before = get_balance(&factory_account);
		let pgas_before = pgas(&BOB);

		let result = BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(BOB), factory)
			.data(send(&addr, 7))
			.build();

		match fixture_type {
			FixtureType::Resolc => {
				assert_err!(result.result, Error::<Test>::StorageDepositNotEnoughFunds);
			},
			_ => {
				let output = result.result.unwrap();
				assert!(!AccountHolderFactory::sendCall::abi_decode_returns(&output.data).unwrap());
			},
		}
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(get_balance(&factory_account), factory_before);
		assert_eq!(pgas(&BOB), pgas_before);
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
		assert_eq!(issuance(), issuance_before);
	});
}

/// A transfer through the balances pallet does not involve the origin of a contract call. It
/// funds a contract account without native balance if it brings at least the ED. Value sent to
/// the contract afterwards needs no ED from the origin.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn balances_transfer_of_the_ed_funds_the_account(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		let issuance_before = issuance();
		let transfer = |value| {
			Balances::transfer_allow_death(RuntimeOrigin::signed(ALICE), account.clone(), value)
		};

		assert_noop!(transfer(ED - 1), TokenError::BelowMinimum);
		assert_ok!(transfer(ED));
		assert_eq!(Balances::free_balance(&account), ED);
		assert_eq!(refs(&account), Refs { providers: 2, consumers: 1, sufficients: 1 });
		assert_eq!(evm_balance(&addr), 0, "the ED is not a balance the contract can spend");

		let alice_before = get_balance(&ALICE);
		let result = builder::bare_call(addr).native_value(7).build();
		assert!(!result.result.unwrap().did_revert());
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0), "no ED is charged");
		assert_eq!(alice_before - get_balance(&ALICE), 7);
		assert_eq!(evm_balance(&addr), 7);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A storage deposit in the native currency goes on hold on a contract account without native
/// balance, whether it is smaller or larger than the ED. The free balance of the account stays
/// zero, and the refund returns the whole deposit. `eth_tx` pays the deposit out of the prepaid
/// fee of an Ethereum transaction and refunds it there.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [10, 100_000], [false, true])]
fn native_deposit_is_held_on_a_contract_without_native_balance(
	fixture_type: FixtureType,
	ed: u128,
	eth_tx: bool,
) {
	ext(ed).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		let pallet_account = Pallet::<Test>::account_id();
		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(1_000_000_000));
		// What CHARLIE can pay with: the free balance, or the prepaid fee of an Ethereum
		// transaction.
		let funds = || (get_balance(&CHARLIE), <Test as Config>::FeeInfo::remaining_txfee());
		let call = |data: Vec<u8>| {
			let call = BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(CHARLIE), addr);
			let call = if eth_tx { call.exec_config(eth_tx_config()) } else { call };
			let result = call.data(data).build();
			assert!(!result.result.unwrap().did_revert());
			result.storage_deposit
		};
		let issuance_before = issuance();
		let funds_before = funds();
		let pallet_before = Balances::total_balance(&pallet_account);

		let charge = call(store(1)).charge_or_zero();

		assert!(charge > 0);
		assert_eq!(charge < ed, ed == 100_000, "the deposit is {charge} and the ED is {ed}");
		assert_eq!(Balances::free_balance(&account), 0, "the free balance stays zero");
		assert_eq!(storage_deposit_held(&account), charge);
		assert_eq!(NativeDepositOf::<Test>::get(&account, &CHARLIE), charge);
		assert_eq!(
			refs(&account),
			Refs { providers: 1, consumers: 2, sufficients: 1 },
			"the hold and the pallet consume the account, and only the pallet provides for it",
		);
		let paid = (funds_before.0 - funds().0, funds_before.1 - funds().1);
		assert_eq!(paid, if eth_tx { (0, charge) } else { (charge, 0) });

		assert_eq!(call(clear(1)), StorageDeposit::Refund(charge));

		assert_eq!(funds(), funds_before, "the whole deposit is refunded");
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
		assert_eq!(Balances::total_balance(&pallet_account), pallet_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// Creating a contract with value needs the ED: the value becomes free balance of the new
/// account. If the origin cannot pay the ED, the creation fails and changes nothing. The same
/// creation without value succeeds. The one with value succeeds once the origin can pay the ED.
/// Both pay the account deposit.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn creation_with_value_fails_if_the_origin_cannot_pay_the_ed(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		// BOB can send the value and keep his account, but cannot pay an ED on top. He holds
		// PGAS for the deposits.
		let _ = <Test as Config>::Currency::set_balance(&BOB, ED + VALUE);
		let instantiate = |value: u128, salt: u8| {
			builder::bare_instantiate(code.clone())
				.origin(RuntimeOrigin::signed(BOB))
				.native_value(value)
				.constructor_data(constructor(MODE_STAY))
				.salt(Some([salt; 32]))
				.build()
		};
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let pgas_before = pgas(&BOB);

		let result = instantiate(VALUE, 1);
		assert_err!(result.result, Error::<Test>::StorageDepositNotEnoughFunds);
		assert_eq!(get_balance(&BOB), ED + VALUE);
		assert_eq!(pgas(&BOB), pgas_before);
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before);
		assert_eq!(issuance(), issuance_before);

		let result = instantiate(0, 1);
		let output = result.result.unwrap();
		let account = account_of(&output.addr);
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(get_balance(&BOB), ED + VALUE, "no ED is paid");
		assert_eq!(
			pgas_storage_deposit_held(&account),
			contract_base_deposit(&output.addr),
			"the account deposit is paid",
		);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(pgas_before - pgas(&BOB)));

		let _ = <Test as Config>::Currency::set_balance(&BOB, 2 * ED + VALUE);
		let issuance_before = issuance();
		let pgas_before = pgas(&BOB);
		let result = instantiate(VALUE, 2);
		let output = result.result.unwrap();
		let account = account_of(&output.addr);
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert_eq!(evm_balance(&output.addr), VALUE);
		assert_eq!(get_balance(&BOB), ED, "BOB paid the value and the ED");
		let held = pgas_storage_deposit_held(&account);
		assert_eq!(held, contract_base_deposit(&output.addr), "the account deposit is paid");
		assert_eq!(pgas_before - pgas(&BOB), held);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(held + ED));
		assert_eq!(issuance(), issuance_before);
	});
}

/// The same for a nested instantiation: the contract that creates the new contract provides the
/// value, and the origin has to provide the ED.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn nested_creation_with_value_fails_if_the_origin_cannot_pay_the_ed(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let create_as_bob = |value: u128| {
			BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(BOB), factory)
				.data(create(1, value, MODE_STAY))
				.build()
		};
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let factory_before = get_balance(&factory_account);
		let pgas_before = pgas(&BOB);
		let nonce = System::account_nonce(&factory_account);

		let result = create_as_bob(VALUE);
		assert_nested_creation_refused(
			fixture_type,
			result.result,
			Error::<Test>::StorageDepositNotEnoughFunds,
		);
		assert!(!System::account_exists(&account_of(&create1(&factory, nonce.into()))));
		assert_eq!(get_balance(&factory_account), factory_before);
		assert_eq!(pgas(&BOB), pgas_before);
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before);
		assert_eq!(issuance(), issuance_before);

		let child = created(&create_as_bob(0).result.unwrap())[0];
		assert_eq!(Balances::total_balance(&account_of(&child)), 0);

		// ALICE can pay the ED.
		let alice_before = get_balance(&ALICE);
		let result = builder::bare_call(factory).data(create(1, VALUE, MODE_STAY)).build();
		let child = created(&result.result.unwrap())[0];
		let account = account_of(&child);
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert_eq!(factory_before - get_balance(&factory_account), VALUE);
		assert_eq!(alice_before - get_balance(&ALICE), ED + storage_deposit_held(&account));
		assert_eq!(issuance(), issuance_before);
	});
}

/// The ED the origin pays counts against the storage deposit limit of the transaction, like the
/// base deposit. A limit that covers the other deposits but not the whole ED fails the
/// instantiation with value, and nothing is charged.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn ed_counts_against_the_deposit_limit(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	let instantiate = |code: Code, deposit_limit: u128| {
		builder::bare_instantiate(code)
			.native_value(VALUE)
			.constructor_data(constructor(MODE_STAY))
			.salt(Some([1; 32]))
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit,
			})
			.build()
	};

	let required = ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let result = instantiate(code, <BalanceOf<Test>>::MAX);
		let account = account_of(&result.result.unwrap().addr);
		let required = storage_deposit_held(&account) + ED;
		assert_eq!(result.max_storage_deposit, StorageDeposit::Charge(required));
		required
	});

	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);

		let result = instantiate(code.clone(), required - 1);
		assert_err!(result.result, Error::<Test>::StorageDepositLimitExhausted);
		assert_eq!(get_balance(&ALICE), alice_before, "the origin pays nothing");
		assert_eq!(issuance(), issuance_before);

		let result = instantiate(code, required);
		let account = account_of(&result.result.unwrap().addr);
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
	});
}

/// A contract that creates contracts does not pay for their accounts: the origin of the
/// transaction pays the base deposit of each of them, the account deposit included.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn nested_instantiations_charge_the_origin(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);
		let factory_before = Balances::total_balance(&factory_account);

		let result = builder::bare_call(factory).data(create(3, 0, MODE_STAY)).build();
		let children = created(&result.result.unwrap());
		assert_eq!(children.len(), 3);

		let mut deposits = 0;
		for child in &children {
			let account = account_of(child);
			assert!(!ed_transferred(&ALICE, &account), "the origin pays no ED");
			assert_eq!(Balances::free_balance(&account), 0);
			assert_eq!(storage_deposit_held(&account), contract_base_deposit(child));
			assert_eq!(refs(&account), Refs { providers: 1, consumers: 2, sufficients: 1 });
			deposits += storage_deposit_held(&account);
		}
		assert_eq!(
			Balances::total_balance(&factory_account),
			factory_before,
			"factory pays nothing"
		);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(deposits));
		assert_eq!(alice_before - get_balance(&ALICE), deposits);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A constructor that fails rolls back what its frame did to the account, the references of the
/// pallet included, also when the contract that created it carries on.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn failing_constructor_leaves_no_account(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let alice_before = get_balance(&ALICE);
		let child = account_of(&create1(&factory, System::account_nonce(&factory_account).into()));

		let result = builder::bare_call(factory)
			.data(
				AccountHolderFactory::tryCreateCall { value: U256::ZERO, mode: MODE_INVALID }
					.abi_encode(),
			)
			.build();
		let output = result.result.unwrap();

		assert!(!output.did_revert());
		let created =
			AccountHolderFactory::tryCreateCall::abi_decode_returns(&output.data).unwrap();
		assert_eq!(created, Address::ZERO);
		assert_eq!(refs(&child), NO_REFS);
		assert!(!System::account_exists(&child));
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(get_balance(&ALICE), alice_before, "the origin pays nothing");
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A contract that is deleted in the transaction that created it gives up its account: the pallet
/// takes back its references, and the origin gets back the deposits and the ED it paid when the
/// contract was created with value. `nested` creates the contract through a factory.
/// `in_constructor` deletes it in its constructor, otherwise a later call of the same transaction
/// does.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true], [false, true])]
fn deleting_a_contract_releases_its_account(
	fixture_type: FixtureType,
	nested: bool,
	in_constructor: bool,
) {
	const VALUE: u128 = 7;
	if !nested && !in_constructor {
		// A contract created by the transaction itself can only be deleted in its constructor.
		return;
	}
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		// ALICE's free balance plus the code deposits she paid and gets back when the code is
		// removed.
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let django_before = get_balance(&DJANGO);
		let factory_before = get_balance(&factory_account);

		let (addr, storage_deposit) = if !nested {
			let result = builder::bare_instantiate(code)
				.native_value(VALUE)
				.constructor_data(constructor(MODE_DIE))
				.salt(Some([1; 32]))
				.build();
			(result.result.unwrap().addr, result.storage_deposit)
		} else if in_constructor {
			let result = builder::bare_call(factory).data(create(1, VALUE, MODE_DIE)).build();
			(created(&result.result.unwrap())[0], result.storage_deposit)
		} else {
			let call = AccountHolderFactory::createAndDeleteCall {
				value: evm(VALUE),
				beneficiary: DJANGO_ADDR.0.into(),
			};
			let result = builder::bare_call(factory).data(call.abi_encode()).build();
			let output = result.result.unwrap();
			assert!(!output.did_revert());
			let created =
				AccountHolderFactory::createAndDeleteCall::abi_decode_returns(&output.data)
					.unwrap();
			(H160::from_slice(created.as_slice()), result.storage_deposit)
		};
		let account = account_of(&addr);

		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert_eq!(refs(&account), NO_REFS);
		assert!(!System::account_exists(&account), "the account is reaped");
		assert!(ed_transferred(&ALICE, &account), "the origin paid the ED");
		assert!(ed_transferred(&account, &ALICE), "and got it back");
		assert_eq!(get_balance(&DJANGO) - django_before, VALUE, "the beneficiary gets the value");
		let paid = (alice_before - alice(), factory_before - get_balance(&factory_account));
		assert_eq!(paid, if nested { (0, VALUE) } else { (VALUE, 0) });
		// An EVM constructor that deletes its contract returns no runtime code. That empty code
		// is stored and removed again with the contract. Its deposit is reported as charged,
		// although it went back to ALICE when the code was removed.
		let empty_code = fixture_type == FixtureType::Solc && in_constructor;
		assert_eq!(
			storage_deposit,
			StorageDeposit::Charge(if empty_code { expected_deposit(0) } else { 0 }),
			"no deposit and no ED stays charged",
		);
		assert_eq!(pgas(&account), 0);
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before);
		assert_eq!(issuance(), issuance_before, "nothing is minted or burned");
	});
}

/// The same for a deployer that holds PGAS and no native currency. The account never had a
/// native balance, so there is no ED to return. The PGAS ED of the account is burned again.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn deleting_a_contract_without_native_balance_releases_its_account(
	fixture_type: FixtureType,
	nested: bool,
) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, .. } = deploy_factory(fixture_type, 0);
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let pgas_before = pgas(&BOB);

		let addr = if nested {
			let result = BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(BOB), factory)
				.data(create(1, 0, MODE_DIE))
				.build();
			created(&result.result.unwrap())[0]
		} else {
			builder::bare_instantiate(code)
				.origin(RuntimeOrigin::signed(BOB))
				.constructor_data(constructor(MODE_DIE))
				.salt(Some([1; 32]))
				.build_and_unwrap_result()
				.addr
		};
		let account = account_of(&addr);

		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert_eq!(refs(&account), NO_REFS);
		assert!(!System::account_exists(&account), "the account is reaped");
		assert_eq!(Balances::total_balance(&BOB), 0);
		assert_eq!(pgas(&account), 0);
		// Whatever PGAS BOB did not get back was burned, and so was the PGAS ED of the account.
		assert_eq!(
			pgas_issuance_before - Assets::total_issuance(PGAS_ASSET_ID),
			pgas_before - pgas(&BOB) - pgas_upload_deposits(),
		);
		assert_eq!(issuance(), issuance_before);
	});
}

/// The ED of an account that existed before the constructor ran was not paid by this
/// transaction. Deleting the contract in the same transaction leaves it on the account, which
/// stays in place with the references it had before: the origin neither pays nor receives an ED,
/// and no ED is burned.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn account_that_existed_before_keeps_its_ed(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let addr = create1(&factory, System::account_nonce(&factory_account).into());
		let account = account_of(&addr);
		let _ = <Test as Config>::Currency::set_balance(&account, ED);
		let refs_before = refs(&account);
		assert_eq!(refs_before, Refs { providers: 1, consumers: 0, sufficients: 0 });
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();

		let call = AccountHolderFactory::createAndDeleteCall {
			value: U256::ZERO,
			beneficiary: DJANGO_ADDR.0.into(),
		};
		let output = builder::bare_call(factory).data(call.abi_encode()).build_and_unwrap_result();

		assert!(!output.did_revert());
		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert_eq!(Balances::free_balance(&account), ED, "the ED stays on the account");
		assert_eq!(refs(&account), refs_before);
		assert!(!ed_transferred(&ALICE, &account) && !ed_transferred(&account, &ALICE));
		assert_eq!(alice(), alice_before, "no ED is charged or refunded");
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before);
		assert_eq!(issuance(), issuance_before, "no ED is burned");
	});
}

/// An account that only exists because it holds another asset can host a contract. The pallet
/// provides for it like for any other contract account. Deleting the contract leaves the account
/// and the asset it held in place.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn account_that_only_holds_another_asset_can_host_a_contract(fixture_type: FixtureType, die: bool) {
	const PGAS: u128 = 1_000;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let addr = create1(&factory, System::account_nonce(&factory_account).into());
		let account = account_of(&addr);
		assert_ok!(<Assets as FungiblesMutate<_>>::transfer(
			PGAS_ASSET_ID,
			&BOB,
			&account,
			PGAS,
			Preservation::Preserve,
		));
		let refs_before = refs(&account);
		assert_eq!(refs_before, Refs { providers: 0, consumers: 0, sufficients: 1 });
		let issuance_before = issuance();
		let pgas_issuance_before = Assets::total_issuance(PGAS_ASSET_ID);
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();

		let call = if die {
			AccountHolderFactory::createAndDeleteCall {
				value: U256::ZERO,
				beneficiary: DJANGO_ADDR.0.into(),
			}
			.abi_encode()
		} else {
			create(1, 0, MODE_STAY)
		};
		let output = builder::bare_call(factory).data(call).build_and_unwrap_result();

		assert!(!output.did_revert());
		assert_eq!(get_contract_checked(&addr).is_none(), die);
		assert_eq!(pgas(&account), PGAS, "the asset balance is not touched");
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_issuance_before);
		if die {
			assert_eq!(refs(&account), refs_before);
			assert_eq!(Balances::total_balance(&account), 0);
			assert_eq!(alice(), alice_before, "the origin gets everything back");
		} else {
			assert_eq!(refs(&account), Refs { providers: 1, consumers: 2, sufficients: 1 });
			assert_eq!(Balances::free_balance(&account), 0);
			assert_eq!(alice_before - alice(), storage_deposit_held(&account));
		}
		assert_eq!(issuance(), issuance_before);
	});
}

/// Call data that makes the `NoInfo` precompile dispatch `call` as its caller.
fn dispatch(call: RuntimeCall) -> Bytes {
	INoInfo::callRuntimeCall { call: call.encode().into() }.abi_encode().into()
}

/// The address of the `NoInfo` precompile, through which a contract dispatches runtime calls.
fn runtime_call_precompile() -> Address {
	Address::from(<NoInfo<Test> as Precompile>::MATCHER.base_address())
}

/// The runtime call with which a contract lets the test pallet hold `amount` of its balance. The
/// hold gives the account of the contract a consumer reference.
fn hold(amount: u128) -> RuntimeCall {
	RuntimeCall::Dummy(pallet_dummy::Call::hold_foreign { amount })
}

/// What the test pallet holds on `account`.
fn foreign_hold(account: &AccountId32) -> u128 {
	get_balance_on_hold(&pallet_dummy::HoldReason::Foreign.into(), account)
}

/// Constructor data of a `ConstructorCalls` that dispatches `calls` as the new contract and then
/// runs `SELFDESTRUCT`.
fn calling_and_dying(calls: Vec<RuntimeCall>) -> Vec<u8> {
	ConstructorCalls::constructorCall {
		target: runtime_call_precompile(),
		calls: calls.into_iter().map(dispatch).collect(),
		die: true,
		beneficiary: DJANGO_ADDR.0.into(),
	}
	.abi_encode()
}

/// Call data that makes an `AccountHolderFactory` create a contract with `value` and lets the
/// new contract make `calls`, each to its target. If `delete_first` is set, the new contract
/// runs `SELFDESTRUCT` before it makes them.
fn create_and_forward(value: u128, delete_first: bool, calls: Vec<(Address, Vec<u8>)>) -> Vec<u8> {
	let (targets, data): (Vec<_>, Vec<_>) =
		calls.into_iter().map(|(target, data)| (target, Bytes::from(data))).unzip();
	AccountHolderFactory::createAndForwardCall {
		value: evm(value),
		beneficiary: DJANGO_ADDR.0.into(),
		deleteFirst: delete_first,
		targets,
		data,
	}
	.abi_encode()
}

/// What another pallet holds on the account of a new contract when the contract asks for its
/// deletion.
#[derive(Clone, Copy, PartialEq)]
enum Held {
	/// Nothing: no other pallet depends on the account.
	Nothing,
	/// The value the contract was created with. The ED stays free balance.
	Value,
	/// The whole balance of the account, its ED included.
	Everything,
}

impl Held {
	/// The amount that is held on a contract which was created with `value`.
	fn amount(self, value: u128) -> u128 {
		match self {
			Held::Nothing => 0,
			Held::Value => value,
			Held::Everything => ED + value,
		}
	}
}

/// Another pallet can depend on a contract account: here it holds part or all of the balance,
/// which gives the account a consumer reference. `SELFDESTRUCT` in the constructor deletes the
/// contract either way. The account stays in place as a plain account with the hold and the ED
/// the origin paid when it sent the value. If the free balance provides for the account, the
/// pallet takes back its provider reference. If the other pallet holds the whole balance, nothing
/// else provides for the account, and the provider reference of the pallet stays.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [Held::Value, Held::Everything])]
fn selfdestruct_deletes_a_contract_whose_account_is_in_use(fixture_type: FixtureType, held: Held) {
	const VALUE: u128 = 10;
	let (code, _) = compile_module_with_type("ConstructorCalls", fixture_type).unwrap();
	ext(ED).execute_with(|| {
		fund_accounts();
		let issuance_before = issuance();
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let django_before = get_balance(&DJANGO);

		let result = builder::bare_instantiate(Code::Upload(code))
			.native_value(VALUE)
			.constructor_data(calling_and_dying(vec![hold(held.amount(VALUE))]))
			.build();
		let addr = result.result.unwrap().addr;
		let account = account_of(&addr);

		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert_eq!(get_balance(&DJANGO), django_before, "nothing was left to send");
		assert_eq!(foreign_hold(&account), held.amount(VALUE));
		assert_eq!(Balances::free_balance(&account), ED + VALUE - held.amount(VALUE));
		assert_eq!(storage_deposit_held(&account), 0);
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
		assert!(ed_transferred(&ALICE, &account), "the origin paid the ED");
		assert!(!ed_transferred(&account, &ALICE), "and does not get it back");
		assert_eq!(alice_before - alice(), ED + VALUE);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A contract receives value and creates a contract with it. The new contract lets another
/// pallet hold part or all of its balance, or nothing, and then runs `SELFDESTRUCT`. The transfer
/// succeeds and the new contract is deleted in every case. If a contract sent the value, it sees
/// the transfer succeed. The receiver holds its ED before, so the transfer to it needs none. The
/// account of the new contract stays with the hold and the ED if the other pallet holds anything.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[false, true],
	[Held::Nothing, Held::Value, Held::Everything]
)]
fn contract_created_by_a_transfer_is_deleted_whatever_another_pallet_holds(
	fixture_type: FixtureType,
	through_contract: bool,
	held: Held,
) {
	const VALUE: u128 = 10;
	let (child_code, _) = compile_module_with_type("ConstructorCalls", fixture_type).unwrap();
	let (receiver_code, _) =
		compile_module_with_type("ConstructorCallsFactory", fixture_type).unwrap();
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: sender, account_id: sender_account } =
			deploy_factory(fixture_type, 1_000);
		// A PolkaVM contract creates a contract from code that is stored already.
		assert_ok!(Pallet::<Test>::upload_code(
			RuntimeOrigin::signed(ALICE),
			child_code,
			BalanceOf::<Test>::MAX,
		));
		let calls = match held {
			Held::Nothing => vec![],
			_ => vec![dispatch(hold(held.amount(VALUE)))],
		};
		let Contract { addr: receiver, account_id: receiver_account } =
			builder::bare_instantiate(Code::Upload(receiver_code))
				.constructor_data(
					ConstructorCallsFactory::constructorCall {
						_target: runtime_call_precompile(),
						_calls: calls,
						_die: true,
						_beneficiary: DJANGO_ADDR.0.into(),
					}
					.abi_encode(),
				)
				.build_and_unwrap_contract();
		let _ = <Test as Config>::Currency::set_balance(&receiver_account, ED);
		let child_addr = create1(&receiver, System::account_nonce(&receiver_account).into());
		let child = account_of(&child_addr);
		let issuance_before = issuance();
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let sender_before = get_balance(&sender_account);
		let receiver_before = Balances::total_balance(&receiver_account);
		let django_before = get_balance(&DJANGO);

		let result = if through_contract {
			builder::bare_call(sender).data(send(&receiver, VALUE)).build()
		} else {
			builder::bare_call(receiver).native_value(VALUE).build()
		};
		let output = result.result.unwrap();
		assert!(!output.did_revert());
		if through_contract {
			assert!(AccountHolderFactory::sendCall::abi_decode_returns(&output.data).unwrap());
		}

		assert_eq!(
			Balances::total_balance(&receiver_account),
			receiver_before,
			"the receiver keeps nothing"
		);
		assert!(get_contract_checked(&child_addr).is_none(), "the new contract is deleted");
		let (from_alice, from_sender) = if through_contract { (0, VALUE) } else { (VALUE, 0) };
		assert_eq!(sender_before - get_balance(&sender_account), from_sender);
		match held {
			Held::Nothing => {
				assert_eq!(refs(&child), NO_REFS);
				assert!(!System::account_exists(&child));
				assert_eq!(get_balance(&DJANGO) - django_before, VALUE);
				assert_eq!(alice_before - alice(), from_alice, "the origin gets the ED back");
			},
			_ => {
				assert_eq!(foreign_hold(&child), held.amount(VALUE));
				assert_eq!(Balances::total_balance(&child), ED + VALUE);
				assert_eq!(refs(&child), Refs { providers: 1, consumers: 1, sufficients: 1 });
				assert_eq!(get_balance(&DJANGO), django_before, "nothing was left to send");
				assert_eq!(alice_before - alice(), ED + from_alice);
			},
		}
		assert_eq!(issuance(), issuance_before);
	});
}

/// The same for a contract that asks for its deletion in a call after the one that created it,
/// with `SELFDESTRUCT` or through the system precompile: the call succeeds and the contract is
/// deleted, whatever another pallet holds on its account.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[false, true],
	[Held::Nothing, Held::Value, Held::Everything]
)]
fn deletion_in_a_later_call_deletes_a_contract_whose_account_is_in_use(
	fixture_type: FixtureType,
	through_precompile: bool,
	held: Held,
) {
	const VALUE: u128 = 10;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let addr = create1(&factory, System::account_nonce(&factory_account).into());
		let account = account_of(&addr);
		let issuance_before = issuance();
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let factory_before = get_balance(&factory_account);
		let django_before = get_balance(&DJANGO);

		let delete = if through_precompile {
			(
				Address::from(SYSTEM_PRECOMPILE_ADDR),
				ISystem::terminateCall { beneficiary: DJANGO_ADDR.0.into() }.abi_encode(),
			)
		} else {
			(
				Address::from(addr.0),
				AccountHolder::dieCall { beneficiary: DJANGO_ADDR.0.into() }.abi_encode(),
			)
		};
		let mut calls = vec![delete];
		if held != Held::Nothing {
			let hold = dispatch(hold(held.amount(VALUE))).to_vec();
			calls.insert(0, (runtime_call_precompile(), hold));
		}
		let result = builder::bare_call(factory)
			.data(create_and_forward(VALUE, false, calls))
			.build();
		let output = result.result.unwrap();

		assert!(!output.did_revert(), "the call that asks for the deletion succeeds");
		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert_eq!(factory_before - get_balance(&factory_account), VALUE);
		match held {
			Held::Nothing => {
				assert_eq!(refs(&account), NO_REFS);
				assert!(!System::account_exists(&account));
				assert_eq!(get_balance(&DJANGO) - django_before, VALUE);
				assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
				assert_eq!(alice(), alice_before, "the origin gets the ED back");
			},
			_ => {
				assert_eq!(foreign_hold(&account), held.amount(VALUE));
				assert_eq!(Balances::total_balance(&account), ED + VALUE);
				assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
				assert_eq!(get_balance(&DJANGO), django_before, "nothing was left to send");
				assert_eq!(result.storage_deposit, StorageDeposit::Charge(ED));
				assert_eq!(alice_before - alice(), ED, "the ED stays on the account");
			},
		}
		assert_eq!(issuance(), issuance_before);
	});
}

/// The deletion refunds the storage deposit before the pallet takes back its references. Here the
/// account holds a storage deposit and no free balance when the contract runs `SELFDESTRUCT`: the
/// hold of the deposit makes the currency count a consumer reference, and the pallet is the only
/// provider. Once the deposit is refunded, that reference is gone, the pallet takes back its own
/// references, and the account is reaped.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn deletion_refunds_the_deposit_before_it_releases_the_account(fixture_type: FixtureType) {
	const DEPOSIT: u128 = 30;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let addr = create1(&factory, System::account_nonce(&factory_account).into());
		let account = account_of(&addr);
		// The account exists before the contract is created, with the ED and a storage deposit.
		let _ = <Test as Config>::Currency::set_balance(&account, ED + DEPOSIT);
		assert_ok!(Balances::hold(&HoldReason::StorageDepositReserve.into(), &account, DEPOSIT));
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 0 });
		let issuance_before = issuance();
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let django_before = get_balance(&DJANGO);

		// The contract sends the ED of its account away and then runs `SELFDESTRUCT`. At that
		// point the pallet is the only provider and the hold still counts as a consumer.
		let send_ed = RuntimeCall::Balances(pallet_balances::Call::transfer_allow_death {
			dest: DJANGO,
			value: ED,
		});
		let calls = vec![
			(runtime_call_precompile(), dispatch(send_ed).to_vec()),
			(
				Address::from(addr.0),
				AccountHolder::dieCall { beneficiary: DJANGO_ADDR.0.into() }.abi_encode(),
			),
		];
		let result = builder::bare_call(factory).data(create_and_forward(0, false, calls)).build();
		let output = result.result.unwrap();

		assert!(!output.did_revert());
		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert_eq!(refs(&account), NO_REFS);
		assert!(!System::account_exists(&account), "the account is reaped");
		assert_eq!(get_balance(&DJANGO) - django_before, ED);
		assert_eq!(result.storage_deposit, StorageDeposit::Refund(DEPOSIT));
		assert_eq!(alice() - alice_before, DEPOSIT, "the origin receives the refund");
		assert_eq!(issuance(), issuance_before);
	});
}

/// An account that another pallet depended on before the contract was created is left as it
/// was. Here the account exists before, with its ED and a balance that another pallet holds. A
/// contract that is created at its address and deletes itself in the same transaction takes and
/// gives back the references of the pallet.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn account_in_use_before_the_contract_was_created_is_left_as_it_was(fixture_type: FixtureType) {
	const HELD: u128 = 30;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let addr = create1(&factory, System::account_nonce(&factory_account).into());
		let account = account_of(&addr);
		let _ = <Test as Config>::Currency::set_balance(&account, ED + HELD);
		assert_ok!(Balances::hold(&pallet_dummy::HoldReason::Foreign.into(), &account, HELD));
		let refs_before = refs(&account);
		assert_eq!(refs_before, Refs { providers: 1, consumers: 1, sufficients: 0 });
		let issuance_before = issuance();
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();

		let call = AccountHolderFactory::createAndDeleteCall {
			value: U256::ZERO,
			beneficiary: DJANGO_ADDR.0.into(),
		};
		let result = builder::bare_call(factory).data(call.abi_encode()).build();

		assert!(!result.result.unwrap().did_revert());
		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert_eq!(refs(&account), refs_before);
		assert_eq!(Balances::free_balance(&account), ED);
		assert_eq!(foreign_hold(&account), HELD);
		assert_eq!(storage_deposit_held(&account), 0);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(alice(), alice_before, "no deposit and no ED stays charged");
		assert_eq!(issuance(), issuance_before);
	});
}

/// Only a contract that was created in the current transaction is deleted. For a contract from
/// an earlier transaction, `SELFDESTRUCT` only sends what the contract can spend, also while
/// another pallet holds its whole balance: here nothing is sent, and the contract stays.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn selfdestruct_of_an_older_contract_ignores_what_depends_on_its_account(
	fixture_type: FixtureType,
) {
	const VALUE: u128 = 10;
	ext(ED).execute_with(|| {
		fund_accounts();
		let (code, _) = compile_module_with_type("AccountHolder", fixture_type).unwrap();
		let Contract { addr, account_id: account } = builder::bare_instantiate(Code::Upload(code))
			.native_value(VALUE)
			.constructor_data(constructor(MODE_STAY))
			.build_and_unwrap_contract();
		let forward = AccountHolder::forwardCall {
			target: runtime_call_precompile(),
			data: dispatch(hold(ED + VALUE)),
		};
		let output = builder::bare_call(addr).data(forward.abi_encode()).build_and_unwrap_result();
		assert!(!output.did_revert());
		let refs_before = refs(&account);
		assert_eq!(refs_before, Refs { providers: 1, consumers: 2, sufficients: 1 });
		let django_before = get_balance(&DJANGO);

		let die = AccountHolder::dieCall { beneficiary: DJANGO_ADDR.0.into() };
		let output = builder::bare_call(addr).data(die.abi_encode()).build_and_unwrap_result();

		assert!(!output.did_revert());
		assert!(get_contract_checked(&addr).is_some(), "the contract stays");
		assert_eq!(refs(&account), refs_before);
		assert_eq!(foreign_hold(&account), ED + VALUE);
		assert_eq!(get_balance(&DJANGO), django_before, "nothing was left to send");
	});
}

/// A contract that ran `SELFDESTRUCT` can still let another pallet depend on its account later in
/// the same transaction. Here the other pallet then holds the whole balance. The contract is
/// deleted at the end of the transaction all the same, with its deposit. Nothing but the pallet
/// provides for the account, so the provider reference of the pallet stays, and the account stays
/// in place as a plain account with the hold. The balance the contract sent to the beneficiary
/// when it ran `SELFDESTRUCT` stays sent.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn contract_is_deleted_if_its_account_comes_into_use_after_selfdestruct(fixture_type: FixtureType) {
	const VALUE: u128 = 10;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let issuance_before = issuance();
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let factory_before = get_balance(&factory_account);
		let django_before = get_balance(&DJANGO);

		// After `SELFDESTRUCT` sent the value away, the ED is the whole balance of the account.
		let hold = (runtime_call_precompile(), dispatch(hold(ED)).to_vec());
		let result = builder::bare_call(factory)
			.data(create_and_forward(VALUE, true, vec![hold]))
			.build();
		let output = result.result.unwrap();
		assert!(!output.did_revert());
		let created =
			AccountHolderFactory::createAndForwardCall::abi_decode_returns(&output.data).unwrap();
		let addr = H160::from_slice(created.as_slice());
		let account = account_of(&addr);

		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert_eq!(get_balance(&DJANGO) - django_before, VALUE, "the value stays sent");
		assert_eq!(Balances::free_balance(&account), 0);
		assert_eq!(foreign_hold(&account), ED);
		assert_eq!(storage_deposit_held(&account), 0, "the deposit is refunded");
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(ED));
		assert_eq!(alice_before - alice(), ED, "the ED stays on the account");
		assert_eq!(factory_before - get_balance(&factory_account), VALUE);
		assert_eq!(issuance(), issuance_before);
	});
}

/// If the other pallet leaves the ED on the account in that case, the free balance provides for
/// the account and the pallet takes back both its references at the end of the transaction. The
/// account stays in place as a plain account with what the other pallet holds and with the ED,
/// which the origin does not get back. What reached the account after `SELFDESTRUCT` and is not
/// held goes to the beneficiary.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn account_keeps_its_ed_if_it_comes_into_use_after_selfdestruct(fixture_type: FixtureType) {
	const VALUE: u128 = 10;
	const LATE: u128 = 13;
	const HELD: u128 = 9;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let addr = create1(&factory, System::account_nonce(&factory_account).into());
		let account = account_of(&addr);
		let issuance_before = issuance();
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let factory_before = get_balance(&factory_account);
		let django_before = get_balance(&DJANGO);

		// `SELFDESTRUCT` sends the value away. The contract then receives funds again and lets
		// the other pallet hold a part of them.
		let calls = vec![
			(Address::from(factory.0), send(&addr, LATE)),
			(runtime_call_precompile(), dispatch(hold(HELD)).to_vec()),
		];
		let result =
			builder::bare_call(factory).data(create_and_forward(VALUE, true, calls)).build();
		let output = result.result.unwrap();

		assert!(!output.did_revert());
		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert_eq!(
			get_balance(&DJANGO) - django_before,
			VALUE + LATE - HELD,
			"the beneficiary gets the value and what is not held of the late funds",
		);
		assert_eq!(Balances::free_balance(&account), ED, "the ED stays with the hold");
		assert_eq!(foreign_hold(&account), HELD);
		assert_eq!(storage_deposit_held(&account), 0);
		assert_eq!(
			refs(&account),
			Refs { providers: 1, consumers: 1, sufficients: 1 },
			"the free balance provides for the account, the other pallet's hold consumes it, and \
			 the pallet took its references back",
		);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(ED));
		assert_eq!(alice_before - alice(), ED, "the origin does not get the ED back");
		assert_eq!(factory_before - get_balance(&factory_account), VALUE + LATE);
		assert_eq!(issuance(), issuance_before);
	});
}

/// The id of an asset that takes a consumer reference on the accounts that hold it, as it is not
/// sufficient.
const NON_SUFFICIENT_ASSET: u32 = 7;

/// Another pallet can come to depend on the account of a new contract before or after the
/// contract asks for its deletion. Here the contract owns an asset that is not sufficient and
/// mints it to itself, which takes a consumer reference. The contract is deleted either way.
/// Nothing but the pallet provides for the account, so the provider reference of the pallet
/// stays, and the account stays in place as a plain account with the asset. The PGAS ED of the
/// account is burned.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn contract_is_deleted_while_a_non_sufficient_asset_uses_its_account(
	fixture_type: FixtureType,
	delete_first: bool,
) {
	const MINTED: u128 = 1_000;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let addr = create1(&factory, System::account_nonce(&factory_account).into());
		let account = account_of(&addr);
		assert_ok!(Assets::force_create(
			RuntimeOrigin::root(),
			NON_SUFFICIENT_ASSET,
			account.clone(),
			false,
			1,
		));
		let issuance_before = issuance();
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();

		let mint = RuntimeCall::Assets(pallet_assets::Call::mint {
			id: NON_SUFFICIENT_ASSET,
			beneficiary: account.clone(),
			amount: MINTED,
		});
		let mut calls = vec![(runtime_call_precompile(), dispatch(mint).to_vec())];
		if !delete_first {
			calls.push((
				Address::from(addr.0),
				AccountHolder::dieCall { beneficiary: DJANGO_ADDR.0.into() }.abi_encode(),
			));
		}
		let result = builder::bare_call(factory)
			.data(create_and_forward(0, delete_first, calls))
			.build();
		assert!(!result.result.unwrap().did_revert());

		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert!(System::account_exists(&account), "the account stays");
		assert_eq!(Assets::balance(NON_SUFFICIENT_ASSET, &account), MINTED);
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 0 });
		assert_eq!(pgas(&account), 0);
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(alice(), alice_before, "the origin gets the deposits back");
		assert_eq!(issuance(), issuance_before);
	});
}

/// A contract that is created without value gets its ED when value is first sent to it. If that
/// happens in the transaction that creates the contract, and the contract is deleted in the same
/// transaction, the origin gets the ED back.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn ed_paid_after_the_creation_is_refunded_on_deletion(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let addr = create1(&factory, System::account_nonce(&factory_account).into());
		let account = account_of(&addr);
		let issuance_before = issuance();
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let factory_before = get_balance(&factory_account);
		let django_before = get_balance(&DJANGO);

		let calls = vec![
			(Address::from(factory.0), send(&addr, VALUE)),
			(
				Address::from(addr.0),
				AccountHolder::dieCall { beneficiary: DJANGO_ADDR.0.into() }.abi_encode(),
			),
		];
		let result = builder::bare_call(factory).data(create_and_forward(0, false, calls)).build();
		assert!(!result.result.unwrap().did_revert());

		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert_eq!(refs(&account), NO_REFS);
		assert!(!System::account_exists(&account), "the account is reaped");
		assert!(ed_transferred(&ALICE, &account), "the origin paid the ED");
		assert!(ed_transferred(&account, &ALICE), "and got it back");
		assert_eq!(get_balance(&DJANGO) - django_before, VALUE);
		assert_eq!(factory_before - get_balance(&factory_account), VALUE);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(alice(), alice_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A call that `AccountHolderFactory.run` makes: `target` is called with `value` and `data`.
fn step(target: impl Into<Address>, value: u128, data: Vec<u8>) -> AccountHolderFactory::Step {
	AccountHolderFactory::Step { target: target.into(), value: evm(value), data: data.into() }
}

/// Call data that makes an `AccountHolderFactory` make the calls of `steps` in order.
fn run(steps: Vec<AccountHolderFactory::Step>) -> Vec<u8> {
	AccountHolderFactory::runCall { steps }.abi_encode()
}

/// Which of the calls of an `AccountHolderFactory.run` succeeded.
fn steps_succeeded(output: &ExecReturnValue) -> Vec<bool> {
	assert!(!output.did_revert());
	AccountHolderFactory::runCall::abi_decode_returns(&output.data).unwrap()
}

/// Call data that makes an `AccountHolder` delete itself in favour of `beneficiary`.
fn die(beneficiary: &H160) -> Vec<u8> {
	AccountHolder::dieCall { beneficiary: beneficiary.0.into() }.abi_encode()
}

/// The kinds of account a contract sends value to in the tests below. None of them holds native
/// currency.
#[derive(Clone, Copy, Debug)]
enum Callee {
	/// A contract.
	Contract,
	/// An account delegated to a contract (EIP-7702). The account does not exist.
	DelegatedEoa,
	/// A pre-compile with a contract info that was never called. Its account does not exist.
	Precompile,
}

/// An account of a [`Callee`] kind, with the call data of a call it reverts and of a call it
/// takes value with.
struct ValueCallee {
	addr: H160,
	account: AccountId32,
	reverts: Vec<u8>,
	takes_value: Vec<u8>,
}

impl Callee {
	/// Sets up an account of this kind. `code` is the code of `AccountHolder`, see
	/// [`holder_code`]. The account the EOA delegates to is a contract without native balance.
	fn set_up(self, code: Code) -> ValueCallee {
		let reject = AccountHolder::rejectCall {}.abi_encode();
		match self {
			Self::Contract => {
				let Contract { addr, account_id } = deploy_without_native_balance(code);
				ValueCallee { addr, account: account_id, reverts: reject, takes_value: vec![] }
			},
			Self::DelegatedEoa => {
				let Contract { addr: target, .. } = deploy_without_native_balance(code);
				let addr = H160::repeat_byte(0x42);
				assert_ok!(AccountInfo::<Test>::set_delegation(&addr, Some(target), &ALICE));
				ValueCallee {
					addr,
					account: account_of(&addr),
					reverts: reject,
					takes_value: vec![],
				}
			},
			Self::Precompile => {
				let addr = H160(WithInfo::<Test>::MATCHER.base_address());
				ValueCallee {
					addr,
					account: account_of(&addr),
					reverts: b"not a call the pre-compile knows".to_vec(),
					takes_value: IWithInfo::dummyCall {}.abi_encode(),
				}
			},
		}
	}
}

/// What a value call into a callee that reverts leaves behind: nothing. The callee gets neither
/// the value nor an ED, the origin pays nothing, and no references or storage deposit remain. A
/// later value call into the same account pays the ED once.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[Callee::Contract, Callee::DelegatedEoa, Callee::Precompile]
)]
fn value_call_into_a_callee_that_reverts_pays_no_ed(fixture_type: FixtureType, callee: Callee) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let ValueCallee { addr, account, reverts, takes_value } = callee.set_up(code);
		let refs_before = refs(&account);
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);
		let factory_before = get_balance(&factory_account);

		let result = builder::bare_call(factory)
			.data(run(vec![step(addr.0, VALUE, reverts)]))
			.build();

		assert_eq!(steps_succeeded(&result.result.unwrap()), vec![false], "the callee reverts");
		assert_eq!(Balances::total_balance(&account), 0, "the callee holds nothing");
		assert!(!ed_transferred(&ALICE, &account), "the origin pays no ED");
		assert_eq!(get_balance(&ALICE), alice_before);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(get_balance(&factory_account), factory_before, "the value went back");
		assert_eq!(refs(&account), refs_before);
		assert_eq!(issuance(), issuance_before);

		let result = builder::bare_call(factory)
			.data(run(vec![step(addr.0, VALUE, takes_value)]))
			.build();

		assert_eq!(steps_succeeded(&result.result.unwrap()), vec![true]);
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert_eq!(evm_balance(&addr), VALUE);
		assert_eq!(alice_before - get_balance(&ALICE), ED, "the origin paid one ED");
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(ED));
		assert_eq!(issuance(), issuance_before);
	});
}

/// A value call into a callee that reverts pays no ED, and a value call into the same account
/// later in the same transaction pays it once.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[Callee::Contract, Callee::DelegatedEoa, Callee::Precompile]
)]
fn callee_that_reverts_and_then_takes_value_gets_one_ed(fixture_type: FixtureType, callee: Callee) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let ValueCallee { addr, account, reverts, takes_value } = callee.set_up(code);
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);
		let factory_before = get_balance(&factory_account);

		let steps = vec![step(addr.0, VALUE, reverts), step(addr.0, VALUE, takes_value)];
		let result = builder::bare_call(factory).data(run(steps)).build();

		assert_eq!(steps_succeeded(&result.result.unwrap()), vec![false, true]);
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert_eq!(alice_before - get_balance(&ALICE), ED, "the origin paid one ED");
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(ED));
		assert_eq!(factory_before - get_balance(&factory_account), VALUE);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A value call whose callee takes the value and whose calling frame then reverts leaves
/// nothing behind either.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[Callee::Contract, Callee::DelegatedEoa, Callee::Precompile]
)]
fn value_call_whose_caller_reverts_pays_no_ed(fixture_type: FixtureType, callee: Callee) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let ValueCallee { addr, account, takes_value, .. } = callee.set_up(code);
		let refs_before = refs(&account);
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);
		let factory_before = get_balance(&factory_account);

		let send_and_revert = AccountHolderFactory::runAndRevertCall {
			steps: vec![step(addr.0, VALUE, takes_value)],
		};
		let result = builder::bare_call(factory)
			.data(run(vec![step(factory.0, 0, send_and_revert.abi_encode())]))
			.build();

		assert_eq!(steps_succeeded(&result.result.unwrap()), vec![false], "the caller reverts");
		assert_eq!(Balances::total_balance(&account), 0, "the callee holds nothing");
		assert!(!ed_transferred(&ALICE, &account), "the origin pays no ED");
		assert_eq!(get_balance(&ALICE), alice_before);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(get_balance(&factory_account), factory_before);
		assert_eq!(refs(&account), refs_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A value call with only the stipend (Solidity's `transfer`) into an account without native
/// balance succeeds, although the deposit limit of the callee is zero: the calling frame is
/// charged for the ED. `eth` runs the call in an Ethereum transaction, which pays the ED out of
/// its prepaid fee.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[Callee::Contract, Callee::DelegatedEoa],
	[false, true]
)]
fn stipend_value_call_pays_the_ed_of_the_callee(
	fixture_type: FixtureType,
	callee: Callee,
	eth: bool,
) {
	const VALUE: u128 = 7;
	let (sender_code, _) = compile_module_with_type("StipendSender", fixture_type).unwrap();
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let ValueCallee { addr, account, .. } = callee.set_up(code);
		let Contract { addr: sender, account_id: sender_account } =
			builder::bare_instantiate(Code::Upload(sender_code))
				.constructor_data(
					StipendSender::constructorCall { _receiver: addr.0.into() }.abi_encode(),
				)
				.build_and_unwrap_contract();
		assert_ok!(Balances::transfer_allow_death(
			RuntimeOrigin::signed(CHARLIE),
			sender_account.clone(),
			ED
		));
		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(1_000_000_000));
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);
		let txfee_before = <Test as Config>::FeeInfo::remaining_txfee();
		let data = StipendSender::transferToReceiverCall {}.abi_encode();

		let result = if eth {
			eth_value_call(sender, data, VALUE, WEIGHT_LIMIT)
		} else {
			builder::bare_call(sender).data(data).native_value(VALUE).build()
		};

		assert!(!result.result.unwrap().did_revert());
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert_eq!(Balances::free_balance(&sender_account), ED);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(ED));
		let ed_from_fee = txfee_before - <Test as Config>::FeeInfo::remaining_txfee();
		assert_eq!(alice_before - get_balance(&ALICE), VALUE + if eth { 0 } else { ED });
		assert_eq!(ed_from_fee, if eth { ED } else { 0 });
		assert_eq!(issuance(), issuance_before);
	});
}

/// In an Ethereum transaction, a value call into a callee that reverts takes nothing out of the
/// prepaid fee. The gas the transaction consumes is that of its weight alone. The ED counts
/// toward the deposit the transaction needs while the callee runs.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn ethereum_value_call_into_a_callee_that_reverts_takes_nothing_from_the_fee(
	fixture_type: FixtureType,
) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, .. } = deploy_factory(fixture_type, 1_000);
		let ValueCallee { addr, account, reverts, .. } = Callee::Contract.set_up(code);
		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(1_000_000_000));
		let issuance_before = issuance();
		let txfee_before = <Test as Config>::FeeInfo::remaining_txfee();

		let result = eth_value_call(factory, run(vec![step(addr.0, 7, reverts)]), 0, WEIGHT_LIMIT);

		assert_eq!(steps_succeeded(&result.result.unwrap()), vec![false]);
		assert_eq!(<Test as Config>::FeeInfo::remaining_txfee(), txfee_before);
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(result.max_storage_deposit, StorageDeposit::Charge(ED));
		let weight_gas = EthTxInfo::<Test>::new(0, Weight::zero())
			.gas_consumption(&result.weight_consumed, &StorageDeposit::Charge(0))
			.to_ethereum_gas()
			.unwrap();
		assert_eq!(result.gas_consumed, weight_gas);
		assert_eq!(issuance(), issuance_before);
	});
}

/// The limits a dry run reports for a value call suffice for the call, whether its callee
/// reverts or takes the value. The deposit a dry run reports includes the ED in both cases: the
/// calling frame is charged for it while the callee runs. `eth` runs the call in an Ethereum
/// transaction with the gas the dry run estimates. A Substrate transaction runs once with each
/// limit of the dry run, and the other limit as in the dry run.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[Callee::Contract, Callee::DelegatedEoa, Callee::Precompile],
	[false, true],
	[false, true]
)]
fn dry_run_covers_a_value_call_whose_callee_reverts_or_takes_it(
	fixture_type: FixtureType,
	callee: Callee,
	callee_reverts: bool,
	eth: bool,
) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, .. } = deploy_factory(fixture_type, 1_000);
		let ValueCallee { addr, account, reverts, takes_value } = callee.set_up(code);
		let data =
			run(vec![step(addr.0, VALUE, if callee_reverts { reverts } else { takes_value })]);

		if eth {
			let tx = GenericTransaction {
				from: Some(ALICE_ADDR),
				to: Some(factory),
				input: data.into(),
				..Default::default()
			};
			let dry_run = without_commit(|| {
				Pallet::<Test>::dry_run_eth_transact(tx.clone(), None, true, None)
			})
			.unwrap();
			assert_ok!(dispatch_eth_transaction(GenericTransaction {
				gas: Some(dry_run.eth_gas),
				..tx
			}));
		} else {
			let call = |weight_limit, deposit_limit| {
				builder::bare_call(factory)
					.data(data.clone())
					.transaction_limits(TransactionLimits::WeightAndDeposit {
						weight_limit,
						deposit_limit,
					})
					.build()
			};
			let dry_run = without_commit(|| call(WEIGHT_LIMIT, <BalanceOf<Test>>::MAX));
			assert_eq!(dry_run.max_storage_deposit, StorageDeposit::Charge(ED));
			let with_weight_required =
				without_commit(|| call(dry_run.weight_required, <BalanceOf<Test>>::MAX));
			assert_eq!(
				steps_succeeded(&with_weight_required.result.unwrap()),
				vec![!callee_reverts]
			);
			let result = call(WEIGHT_LIMIT, dry_run.max_storage_deposit.charge_or_zero());
			assert_eq!(steps_succeeded(&result.result.unwrap()), vec![!callee_reverts]);
		}

		let expected = if callee_reverts { 0 } else { ED + VALUE };
		assert_eq!(Balances::total_balance(&account), expected);
	});
}

/// A value call that the caller cannot cover fails, and the origin pays no ED for the callee: a
/// factory without native balance calls a contract without native balance with value. The ED is
/// paid together with the value, and neither moves.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn value_call_the_caller_cannot_cover_pays_no_ed(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		assert_eq!(evm_balance(&factory), 0, "the factory cannot spend anything");
		let refs_before = refs(&account);
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);

		let result = builder::bare_call(factory).data(run(vec![step(addr.0, 7, vec![])])).build();

		assert_eq!(steps_succeeded(&result.result.unwrap()), vec![false], "the call fails");
		assert_eq!(Balances::total_balance(&account), 0, "the callee holds no ED");
		assert!(!ed_transferred(&ALICE, &account), "the origin pays no ED");
		assert_eq!(get_balance(&ALICE), alice_before);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(Balances::free_balance(&factory_account), 0);
		assert_eq!(refs(&account), refs_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A value call from an account that also pays the ED of the callee pays no ED if the account
/// cannot spend the value once it paid the ED, and the call fails: ALICE, delegated to the
/// factory, is the origin of a call to herself whose code sends value to a contract without
/// native balance. ALICE can spend the value, and the ED, but not both. The ED is paid together
/// with the value, and neither moves.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn value_call_of_the_account_that_pays_the_ed_checks_the_value_after_the_ed(
	fixture_type: FixtureType,
) {
	const VALUE: u128 = 40;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, .. } = deploy_factory(fixture_type, 0);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		assert_ok!(AccountInfo::<Test>::set_delegation(&ALICE_ADDR, Some(factory), &ALICE));
		let alice_balance = ED + VALUE + ED / 2;
		let _ = <Test as Config>::Currency::set_balance(&ALICE, alice_balance);
		let spendable = evm_balance(&ALICE_ADDR);
		assert_eq!(spendable, VALUE + ED / 2);
		assert!(spendable >= VALUE.max(ED) && spendable < VALUE + ED);
		let refs_before = refs(&account);
		let issuance_before = issuance();

		let result = builder::bare_call(ALICE_ADDR)
			.data(run(vec![step(addr.0, VALUE, vec![])]))
			.build();

		assert_eq!(steps_succeeded(&result.result.unwrap()), vec![false], "the call fails");
		assert_eq!(Balances::total_balance(&account), 0, "the callee holds no ED");
		assert_eq!(get_balance(&ALICE), alice_balance);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(refs(&account), refs_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// The ED the origin pays for a value call belongs to the frame that made the call. If that frame
/// reverts, the ED goes away with it, and so does the record that the origin paid it. An ED that
/// another account sends to the contract later in the same transaction is not the origin's:
/// deleting the contract leaves it on the account.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn ed_of_a_reverted_frame_is_not_refunded_to_the_origin(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let addr = create1(&factory, System::account_nonce(&factory_account).into());
		let account = account_of(&addr);
		let issuance_before = issuance();
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let factory_before = get_balance(&factory_account);

		let send_and_revert =
			AccountHolderFactory::runAndRevertCall { steps: vec![step(addr.0, VALUE, vec![])] };
		let transfer_ed = RuntimeCall::Balances(pallet_balances::Call::transfer_allow_death {
			dest: account.clone(),
			value: ED,
		});
		let steps = vec![
			step(factory.0, 0, create(1, 0, MODE_STAY)),
			step(factory.0, 0, send_and_revert.abi_encode()),
			step(runtime_call_precompile(), 0, dispatch(transfer_ed).to_vec()),
			step(addr.0, 0, die(&DJANGO_ADDR)),
		];
		let result = builder::bare_call(factory).data(run(steps)).build();

		assert_eq!(steps_succeeded(&result.result.unwrap()), vec![true, false, true, true]);
		assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
		assert!(!ed_transferred(&ALICE, &account), "the origin's ED was rolled back");
		assert!(ed_transferred(&factory_account, &account), "the factory sent an ED");
		assert!(!ed_transferred(&account, &ALICE), "the origin gets no ED");
		assert_eq!(Balances::free_balance(&account), ED, "the ED of the factory stays");
		assert_eq!(factory_before - get_balance(&factory_account), ED);
		assert_eq!(alice(), alice_before);
		assert_eq!(issuance(), issuance_before);
	});
}

/// Contracts that are deleted at the end of the transaction are deleted one after the other. The
/// balance that reached a deleted contract after it asked for its deletion goes to its beneficiary
/// then. If the beneficiary is a contract without native balance, the origin pays its ED. If that
/// contract is deleted later in the same transaction, the origin gets that ED back.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn ed_paid_for_a_deleted_beneficiary_is_refunded(fixture_type: FixtureType) {
	const LATE: u128 = 13;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let nonce = System::account_nonce(&factory_account);
		let mut created = [create1(&factory, nonce.into()), create1(&factory, (nonce + 1).into())];
		created.sort();
		let [swept, beneficiary] = created;
		let beneficiary_account = account_of(&beneficiary);
		let issuance_before = issuance();
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let django_before = get_balance(&DJANGO);

		let steps = vec![
			step(factory.0, 0, create(2, 0, MODE_STAY)),
			step(beneficiary.0, 0, die(&DJANGO_ADDR)),
			step(swept.0, 0, die(&beneficiary)),
			step(swept.0, LATE, vec![]),
		];
		let result = builder::bare_call(factory).data(run(steps)).build();

		assert_eq!(steps_succeeded(&result.result.unwrap()), vec![true; 4]);
		assert!(get_contract_checked(&swept).is_none(), "the contract is deleted");
		assert!(get_contract_checked(&beneficiary).is_none(), "the beneficiary is deleted");
		assert!(
			ed_transferred(&ALICE, &beneficiary_account),
			"the origin paid the ED of the beneficiary",
		);
		assert!(ed_transferred(&beneficiary_account, &ALICE), "and got it back");
		assert_eq!(refs(&beneficiary_account), NO_REFS);
		assert!(!System::account_exists(&beneficiary_account), "the account is reaped");
		assert_eq!(get_balance(&DJANGO) - django_before, LATE, "the late funds reach DJANGO");
		assert_eq!(alice(), alice_before, "the origin gets every ED back");
		assert_eq!(issuance(), issuance_before);
	});
}

/// The pallet holds a provider and a consumer reference on the account of a pre-compile with a
/// contract info, as on the account of a contract. It takes them on the first call to the
/// pre-compile, also when that call carries value. `nested` makes the call from a contract.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn first_call_with_value_gives_a_precompile_the_references_of_a_contract(
	fixture_type: FixtureType,
	nested: bool,
) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, .. } = deploy_factory(fixture_type, 1_000);
		let precompile = H160(WithInfo::<Test>::MATCHER.base_address());
		let account = account_of(&precompile);
		assert_eq!(refs(&account), NO_REFS);
		let dummy = IWithInfo::dummyCall {}.abi_encode();

		if nested {
			let output = builder::bare_call(factory)
				.data(run(vec![step(precompile.0, VALUE, dummy)]))
				.build_and_unwrap_result();
			assert_eq!(steps_succeeded(&output), vec![true]);
		} else {
			let output = builder::bare_call(precompile)
				.native_value(VALUE)
				.data(dummy)
				.build_and_unwrap_result();
			assert!(!output.did_revert());
		}

		assert!(get_contract_checked(&precompile).is_some(), "the pre-compile has a contract info");
		assert_eq!(
			refs(&account),
			Refs { providers: 2, consumers: 1, sufficients: 0 },
			"the pallet and the free balance provide for the account, the pallet consumes it",
		);
		assert_eq!(evm_balance(&precompile), VALUE);
		assert!(ed_transferred(&ALICE, &account), "the ED comes from the origin");
	});
}

/// The account of a pre-compile with a contract info can exist on sufficient references alone
/// before the first call to the pre-compile. A value call from a contract then pays the ED once,
/// and the ED counts against the deposit limit of the transaction. The frame of the pre-compile is
/// charged for it, out of the part of the limit the calling frame passes on. `limit_covers_ed`
/// sets the deposit limit to twice the ED, otherwise to one less than the ED: the call fails, and
/// nothing is paid.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn value_call_into_a_precompile_held_by_sufficients_pays_one_ed(
	fixture_type: FixtureType,
	limit_covers_ed: bool,
) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let precompile = H160(WithInfo::<Test>::MATCHER.base_address());
		let account = account_of(&precompile);
		System::inc_sufficients(&account);
		let refs_before = Refs { providers: 0, consumers: 0, sufficients: 1 };
		assert_eq!(refs(&account), refs_before);
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);
		let factory_before = get_balance(&factory_account);
		let deposit_limit = if limit_covers_ed { 2 * ED } else { ED - 1 };

		let result = builder::bare_call(factory)
			.data(run(vec![step(precompile.0, VALUE, IWithInfo::dummyCall {}.abi_encode())]))
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit,
			})
			.build();

		assert_eq!(steps_succeeded(&result.result.unwrap()), vec![limit_covers_ed]);
		assert_eq!(issuance(), issuance_before);
		if limit_covers_ed {
			assert_eq!(Balances::free_balance(&account), ED + VALUE);
			assert_eq!(alice_before - get_balance(&ALICE), ED, "the origin paid one ED");
			assert_eq!(result.storage_deposit, StorageDeposit::Charge(ED));
			assert_eq!(factory_before - get_balance(&factory_account), VALUE);
			assert_eq!(refs(&account), Refs { providers: 2, consumers: 1, sufficients: 1 });
		} else {
			assert_eq!(Balances::total_balance(&account), 0);
			assert_eq!(get_balance(&ALICE), alice_before, "the origin paid nothing");
			assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
			assert_eq!(get_balance(&factory_account), factory_before);
			assert_eq!(refs(&account), refs_before);
		}
	});
}

/// The ED of a contract account is free balance like any other, and another pallet can move it
/// out of the account: here the balances pallet on behalf of the contract. The account deposit
/// stays on hold, and the references of the pallet keep the account alive. Value sent to the
/// contract afterwards needs a new ED from the origin.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn ed_moved_out_through_another_pallet_leaves_the_account_deposit_on_hold(
	fixture_type: FixtureType,
) {
	const VALUE: u128 = 10;
	let (code, _) = compile_module_with_type("AccountHolder", fixture_type).unwrap();
	ext(ED).execute_with(|| {
		fund_accounts();
		let Contract { addr, account_id: account } = builder::bare_instantiate(Code::Upload(code))
			.native_value(VALUE)
			.constructor_data(constructor(MODE_STAY))
			.build_and_unwrap_contract();
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		let held = storage_deposit_held(&account);
		assert_eq!(held, contract_base_deposit(&addr), "the account deposit is held");
		let issuance_before = issuance();
		let django_before = get_balance(&DJANGO);

		let send_all = RuntimeCall::Balances(pallet_balances::Call::transfer_allow_death {
			dest: DJANGO,
			value: ED + VALUE,
		});
		let forward = AccountHolder::forwardCall {
			target: runtime_call_precompile(),
			data: dispatch(send_all),
		};
		let output = builder::bare_call(addr).data(forward.abi_encode()).build_and_unwrap_result();
		assert!(!output.did_revert());

		assert_eq!(get_balance(&DJANGO) - django_before, ED + VALUE);
		assert_eq!(Balances::free_balance(&account), 0);
		assert_eq!(storage_deposit_held(&account), held, "the account deposit stays on hold");
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 2, sufficients: 1 });
		assert!(get_contract_checked(&addr).is_some());

		let alice_before = get_balance(&ALICE);
		let result = builder::bare_call(addr).native_value(VALUE).build();
		assert!(!result.result.unwrap().did_revert());
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(ED));
		assert_eq!(alice_before - get_balance(&ALICE), ED + VALUE);
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A contract created before storage version 6 keeps working after migration v6. Its account
/// holds the ED that the pallet minted and deactivated, and a consumer reference of the pallet.
/// v6 adds the provider reference of the pallet and leaves the ED on the account. The contract
/// then receives value without an ED charge to the origin, and takes and refunds deposits. It was
/// not created in the current transaction, so asking for its deletion sends its balance and leaves
/// it in place.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn contract_from_before_v6_keeps_working(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("AccountHolder", fixture_type).unwrap();
	ext(ED).execute_with(|| {
		fund_accounts();
		let Contract { addr, account_id: account } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(constructor(MODE_STAY))
			.build_and_unwrap_contract();
		assert_ok!(Balances::mint_into(&account, ED));
		Balances::deactivate(ED);
		assert_ok!(System::dec_providers(&account));
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 2, sufficients: 1 });
		let issuance_before = issuance();

		StorageVersion::new(5).put::<Pallet<Test>>();
		let mut cursor = None;
		while let Some(next) =
			v6::Migration::<Test>::step(cursor, &mut WeightMeter::new()).expect("v6 completes")
		{
			cursor = Some(next);
		}
		assert_eq!(Pallet::<Test>::on_chain_storage_version(), 6);
		let refs_after = refs(&account);
		assert_eq!(refs_after, Refs { providers: 2, consumers: 2, sufficients: 1 });
		assert_eq!(Balances::free_balance(&account), ED, "the ED stays");
		assert_eq!(issuance(), issuance_before);

		let result = builder::bare_call(addr).native_value(7).build();
		assert!(!result.result.unwrap().did_revert());
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0), "no ED is charged");
		assert_eq!(Balances::free_balance(&account), ED + 7);
		assert_eq!(evm_balance(&addr), 7);

		let held = storage_deposit_held(&account);
		let charge = builder::bare_call(addr).data(store(1)).build().storage_deposit;
		assert_eq!(storage_deposit_held(&account), held + charge.charge_or_zero());
		let refund = builder::bare_call(addr).data(clear(1)).build().storage_deposit;
		assert_eq!(refund, StorageDeposit::Refund(charge.charge_or_zero()));
		assert_eq!(storage_deposit_held(&account), held);

		let django_before = get_balance(&DJANGO);
		let output = builder::bare_call(addr)
			.data(AccountHolder::dieCall { beneficiary: DJANGO_ADDR.0.into() }.abi_encode())
			.build_and_unwrap_result();
		assert!(!output.did_revert());
		assert!(get_contract_checked(&addr).is_some(), "the contract stays");
		assert_eq!(get_balance(&DJANGO) - django_before, 7, "only the balance is sent");
		assert_eq!(Balances::free_balance(&account), ED);
		assert_eq!(storage_deposit_held(&account), held);
		assert_eq!(refs(&account), refs_after);
		assert_eq!(issuance(), issuance_before);
	});
}

/// `Origin::Root` has no account and pays no deposits. The pallet account stands in for it where
/// an ED is needed. If it cannot pay, a contract is still created, without native balance, but
/// cannot be given value. If it can pay, the new account gets its ED from the pallet account.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn root_pays_the_ed_from_the_pallet_account_if_it_can(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let pallet_account = Pallet::<Test>::account_id();
		let create_as_root = |value: u128| {
			builder::bare_call(factory)
				.origin(RuntimeOrigin::root())
				.data(create(1, value, MODE_STAY))
				.build()
		};
		let issuance_before = issuance();
		let factory_before = get_balance(&factory_account);

		// The pallet account holds only its own ED.
		assert_eq!(Balances::free_balance(&pallet_account), ED);
		let child = created(&create_as_root(0).result.unwrap())[0];
		let account = account_of(&child);
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(pgas_storage_deposit_held(&account), 0, "Root pays no deposit");
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
		assert_nested_creation_refused(
			fixture_type,
			create_as_root(VALUE).result,
			Error::<Test>::StorageDepositNotEnoughFunds,
		);
		assert_eq!(Balances::free_balance(&pallet_account), ED);
		assert_eq!(get_balance(&factory_account), factory_before);
		assert_eq!(issuance(), issuance_before);

		fund_pallet_account();
		let issuance_before = issuance();
		let pallet_before = Balances::free_balance(&pallet_account);
		let child = created(&create_as_root(VALUE).result.unwrap())[0];
		let account = account_of(&child);
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert!(ed_transferred(&pallet_account, &account));
		assert_eq!(Balances::free_balance(&pallet_account), pallet_before - ED);
		assert_eq!(factory_before - get_balance(&factory_account), VALUE);
		assert_eq!(issuance(), issuance_before, "nothing is minted");
	});
}

/// Under `Origin::Root` the pallet account pays the ED of a value call. A value call into a
/// callee that reverts leaves the pallet account as it was. A value call into the same account
/// that succeeds then pays one ED out of it.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[Callee::Contract, Callee::DelegatedEoa, Callee::Precompile]
)]
fn root_value_call_into_a_callee_that_reverts_leaves_the_pallet_account_as_it_was(
	fixture_type: FixtureType,
	callee: Callee,
) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 1_000);
		let ValueCallee { addr, account, reverts, takes_value } = callee.set_up(code);
		fund_pallet_account();
		let pallet_account = Pallet::<Test>::account_id();
		let pallet_before = Balances::total_balance(&pallet_account);
		let refs_before = refs(&account);
		let issuance_before = issuance();
		let factory_before = get_balance(&factory_account);
		let call_as_root = |data: Vec<u8>| {
			builder::bare_call(factory).origin(RuntimeOrigin::root()).data(data).build()
		};

		let result = call_as_root(run(vec![step(addr.0, VALUE, reverts)]));

		assert_eq!(steps_succeeded(&result.result.unwrap()), vec![false], "the callee reverts");
		assert_eq!(Balances::total_balance(&pallet_account), pallet_before);
		assert_eq!(Balances::total_balance(&account), 0, "the callee holds nothing");
		assert!(!ed_transferred(&pallet_account, &account));
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(get_balance(&factory_account), factory_before);
		assert_eq!(refs(&account), refs_before);
		assert_eq!(issuance(), issuance_before);

		let result = call_as_root(run(vec![step(addr.0, VALUE, takes_value)]));

		assert_eq!(steps_succeeded(&result.result.unwrap()), vec![true]);
		assert_eq!(pallet_before - Balances::total_balance(&pallet_account), ED);
		assert!(ed_transferred(&pallet_account, &account));
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		assert_eq!(factory_before - get_balance(&factory_account), VALUE);
		assert_eq!(issuance(), issuance_before);
	});
}

/// An Ethereum transaction pays the ED of a new contract account that it sends value to out of
/// the fee it prepaid, like its storage deposits, and gets it back there if the contract deletes
/// itself in the same transaction. The value comes out of the free balance of the origin.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn eth_transaction_pays_the_ed_from_its_fee(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(1_000_000_000));
		let instantiate = |mode: u8, salt: u8| {
			builder::bare_instantiate(code.clone())
				.native_value(VALUE)
				.constructor_data(constructor(mode))
				.salt(Some([salt; 32]))
				.exec_config(eth_tx_config())
				.build()
		};
		let issuance_before = issuance();
		// Code deposits that are refunded go to the free balance of the account that paid them.
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();
		let txfee_before = <Test as Config>::FeeInfo::remaining_txfee();

		let result = instantiate(MODE_STAY, 1);
		let account = account_of(&result.result.unwrap().addr);
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
		let held = storage_deposit_held(&account);
		let txfee = <Test as Config>::FeeInfo::remaining_txfee();
		assert_eq!(txfee_before - txfee, held + ED, "the ED comes out of the fee");
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(held + ED));
		assert_eq!(alice_before - alice(), VALUE, "only the value leaves the free balance");

		let alice_before = alice();
		let result = instantiate(MODE_DIE, 2);
		let account = account_of(&result.result.unwrap().addr);
		assert_eq!(refs(&account), NO_REFS);
		// An EVM constructor that deletes its contract returns no runtime code. That empty code
		// is stored and removed again with the contract. Its deposit was paid out of the fee
		// and, like every code deposit, goes back to the free balance of the account that
		// uploaded it.
		let code_refund = alice() + VALUE - alice_before;
		assert_eq!(code_refund > 0, fixture_type == FixtureType::Solc);
		assert_eq!(
			txfee - <Test as Config>::FeeInfo::remaining_txfee(),
			code_refund,
			"the ED goes back to the fee",
		);
		assert_eq!(issuance(), issuance_before);
	});
}

/// The fee of an Ethereum transaction is only prepaid in the native currency. Without it there
/// is nothing to pay an ED from: a contract without native balance cannot be given value, and
/// nothing is charged for the attempt.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn eth_transaction_without_prepaid_fee_cannot_pay_the_ed(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		assert_eq!(<Test as Config>::FeeInfo::remaining_txfee(), 0);
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);

		let result = builder::bare_call(addr).native_value(7).exec_config(eth_tx_config()).build();

		assert_err!(result.result, Error::<Test>::StorageDepositNotEnoughFunds);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(get_balance(&ALICE), alice_before);
		assert_eq!(<Test as Config>::FeeInfo::remaining_txfee(), 0);
		assert_eq!(issuance(), issuance_before);
	});
}

/// A dry run reports the deposits an Ethereum transaction pays as its storage deposit, and
/// includes them in the gas it estimates. The transaction with the estimated gas succeeds and pays
/// what the dry run reported. `transfer` sends value to a contract without native balance, which
/// pays the ED. Otherwise the transaction creates a contract through a factory, which pays the
/// base deposit and no ED.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn dry_run_reports_the_deposits_the_transaction_pays(fixture_type: FixtureType, transfer: bool) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let Contract { addr: holder, account_id: holder_account } =
			deploy_without_native_balance(code);
		let child = create1(&factory, System::account_nonce(&factory_account).into());
		let child_account = account_of(&child);
		let tx = if transfer {
			GenericTransaction {
				from: Some(ALICE_ADDR),
				to: Some(holder),
				value: Some(Pallet::<Test>::convert_native_to_evm(VALUE)),
				..Default::default()
			}
		} else {
			GenericTransaction {
				from: Some(ALICE_ADDR),
				to: Some(factory),
				input: create(1, 0, MODE_STAY).into(),
				..Default::default()
			}
		};
		let issuance_before = issuance();

		let dry_run =
			without_commit(|| Pallet::<Test>::dry_run_eth_transact(tx.clone(), None, true, None))
				.unwrap();
		assert_eq!(Balances::total_balance(&holder_account), 0, "the dry run changes nothing");
		assert!(!System::account_exists(&child_account));
		assert_eq!(issuance(), issuance_before);

		assert_ok!(dispatch_eth_transaction(GenericTransaction {
			gas: Some(dry_run.eth_gas),
			..tx
		}));

		let charged = if transfer {
			assert_eq!(Balances::free_balance(&holder_account), ED + VALUE);
			ED
		} else {
			assert_eq!(Balances::free_balance(&child_account), 0);
			storage_deposit_held(&child_account)
		};
		assert_eq!(dry_run.storage_deposit, charged);
		assert!(dry_run.max_storage_deposit >= charged);
	});
}

/// Without the ED, the transaction of the dry run above does not get enough gas: the ED is part
/// of what the gas has to pay for.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn gas_estimate_covers_the_ed(fixture_type: FixtureType) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr: holder, account_id: holder_account } =
			deploy_without_native_balance(code);
		let tx = GenericTransaction {
			from: Some(ALICE_ADDR),
			to: Some(holder),
			value: Some(Pallet::<Test>::convert_native_to_evm(7)),
			..Default::default()
		};
		let estimate = |tx: &GenericTransaction| {
			without_commit(|| Pallet::<Test>::eth_estimate_gas(tx.clone(), None, None)).unwrap()
		};
		let with_ed = estimate(&tx);

		// The same transfer to an account that already holds the ED.
		assert_ok!(Balances::transfer_allow_death(
			RuntimeOrigin::signed(CHARLIE),
			holder_account.clone(),
			ED
		));
		let without_ed = estimate(&tx);

		let ed_in_gas = Pallet::<Test>::convert_native_to_evm(ED) / Pallet::<Test>::evm_base_fee();
		assert!(
			with_ed >= without_ed + ed_in_gas,
			"estimates: {with_ed} with the ED, {without_ed} without, the ED is {ed_in_gas} gas",
		);
	});
}

/// The weight the first frame is charged for paying the ED of the receiver of its value: the
/// weight of a value transfer to an account without the ED minus that of one to an account that
/// holds it.
fn ed_top_up_weight() -> Weight {
	let top_up = <Test as Config>::WeightInfo::seal_call_transfer(0)
		.saturating_sub(<Test as Config>::WeightInfo::seal_call_transfer_to_existing(0));
	assert!(top_up.ref_time() > 0);
	top_up
}

/// The weight a successful call of `to` with `data` and `value` consumes while the account of
/// `receiver` does not hold the ED, and the weight the same call consumes once that account holds
/// it. The first call is rolled back, then CHARLIE gives the account its ED.
fn weight_without_and_with_ed(
	to: H160,
	data: Vec<u8>,
	value: u128,
	receiver: &H160,
) -> (Weight, Weight) {
	let call = || {
		let result = builder::bare_call(to).data(data.clone()).native_value(value).build();
		assert!(!result.result.unwrap().did_revert());
		result.weight_consumed
	};
	let without_ed = without_commit(call);
	assert_ok!(Balances::transfer_allow_death(
		RuntimeOrigin::signed(CHARLIE),
		account_of(receiver),
		ED
	));
	(without_ed, call())
}

/// A call that sends value to a contract without the ED is charged the weight of paying the ED
/// on top of the weight the same call consumes once the contract holds it. A call without value
/// pays no ED and is charged nothing for it.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [0, 7])]
fn value_call_to_a_contract_without_the_ed_is_charged_the_weight_of_paying_it(
	fixture_type: FixtureType,
	value: u128,
) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr, .. } = deploy_without_native_balance(code);

		let (without_ed, with_ed) = weight_without_and_with_ed(addr, vec![], value, &addr);

		let top_up = if value == 0 { Weight::zero() } else { ed_top_up_weight() };
		assert_eq!(without_ed, with_ed.saturating_add(top_up));
	});
}

/// A transaction that sends value to an account that does not exist creates it and is charged
/// the weight of paying its ED, as a call to a contract without the ED is.
#[test]
fn value_transfer_that_creates_an_account_is_charged_the_weight_of_paying_the_ed() {
	ext(ED).execute_with(|| {
		fund_accounts();
		let to = H160::repeat_byte(0x42);
		assert_eq!(refs(&account_of(&to)), NO_REFS);

		let (without_ed, with_ed) = weight_without_and_with_ed(to, vec![], 7, &to);

		assert_eq!(without_ed, with_ed.saturating_add(ed_top_up_weight()));
		assert_eq!(Balances::free_balance(&account_of(&to)), ED + 7);
	});
}

/// A call whose weight limit covers the call to a contract that holds the ED, but not the weight
/// of paying the ED, fails with a contract without the ED. The origin pays no ED and no value
/// moves. The same limit suffices once the contract holds the ED.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn value_call_without_weight_for_paying_the_ed_pays_nothing(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		let call = |weight_limit| {
			builder::bare_call(addr)
				.native_value(VALUE)
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit,
					deposit_limit: <BalanceOf<Test>>::MAX,
				})
				.build()
		};
		let fund = || {
			assert_ok!(Balances::transfer_allow_death(
				RuntimeOrigin::signed(CHARLIE),
				account.clone(),
				ED
			));
		};
		let weight_limit = without_commit(|| {
			fund();
			call(WEIGHT_LIMIT).weight_required
		});
		assert!(weight_limit.ref_time() < WEIGHT_LIMIT.ref_time());
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);

		let result = call(weight_limit);

		assert_err!(result.result, Error::<Test>::OutOfGas);
		assert_eq!(get_balance(&ALICE), alice_before, "the origin pays nothing");
		assert_eq!(Balances::total_balance(&account), 0);
		assert!(!ed_transferred(&ALICE, &account));
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
		assert_eq!(issuance(), issuance_before);

		fund();
		assert!(!call(weight_limit).result.unwrap().did_revert());
		assert_eq!(evm_balance(&addr), VALUE);
	});
}

/// A transaction that sends value to an account that does not exist, with a weight limit below
/// the weight of paying its ED, fails with `OutOfGas`. The account is not created, and the origin
/// pays neither the ED nor the value. A weight limit of exactly that weight suffices.
#[test]
fn value_transfer_without_weight_for_paying_the_ed_creates_no_account() {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let to = H160::repeat_byte(0x42);
		let account = account_of(&to);
		let transfer = |weight_limit| {
			builder::bare_call(to)
				.native_value(VALUE)
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit,
					deposit_limit: <BalanceOf<Test>>::MAX,
				})
				.build()
				.result
		};
		let top_up = ed_top_up_weight();
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);

		let result = transfer(top_up.saturating_sub(Weight::from_parts(1, 0)));

		assert_err!(result, Error::<Test>::OutOfGas);
		assert!(!System::account_exists(&account));
		assert_eq!(refs(&account), NO_REFS);
		assert_eq!(get_balance(&ALICE), alice_before, "the origin pays nothing");
		assert_eq!(issuance(), issuance_before);

		assert_ok!(transfer(top_up));
		assert_eq!(Balances::free_balance(&account), ED + VALUE);
	});
}

/// Calls `to` with `data` and `value` in an Ethereum transaction whose call has `weight_limit`,
/// as `eth_call` does. The gas limit covers any deposit, which comes out of the prepaid fee.
fn eth_value_call(
	to: H160,
	data: Vec<u8>,
	value: u128,
	weight_limit: Weight,
) -> ContractResult<ExecReturnValue, BalanceOf<Test>> {
	builder::bare_call(to)
		.data(data)
		.native_value(value)
		.transaction_limits(TransactionLimits::EthereumGas {
			eth_gas_limit: u64::MAX.into(),
			weight_limit,
			eth_tx_info: EthTxInfo::new(0, Weight::zero()),
			authorization_deposit: Default::default(),
		})
		.exec_config(
			ExecConfig::new_eth_tx(Pallet::<Test>::evm_base_fee(), 0, Weight::zero())
				.with_first_frame_reads_paid(),
		)
		.build()
}

/// In an Ethereum transaction the ED comes out of the prepaid fee, and the first value call to a
/// contract without the ED is charged the weight of paying it, as in a Substrate transaction. The
/// weight a dry run of the transaction requires differs by the same amount.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn ethereum_value_call_to_a_contract_without_the_ed_is_charged_the_weight_of_paying_it(
	fixture_type: FixtureType,
) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(1_000_000_000));
		let call = || {
			let result = eth_value_call(addr, vec![], VALUE, WEIGHT_LIMIT);
			assert!(!result.result.unwrap().did_revert());
			result.weight_consumed
		};
		let tx = GenericTransaction {
			from: Some(ALICE_ADDR),
			to: Some(addr),
			value: Some(Pallet::<Test>::convert_native_to_evm(VALUE)),
			..Default::default()
		};
		let dry_run = || {
			without_commit(|| Pallet::<Test>::dry_run_eth_transact(tx.clone(), None, true, None))
				.unwrap()
				.weight_required
		};

		let without_ed = without_commit(|| {
			let txfee_before = <Test as Config>::FeeInfo::remaining_txfee();
			let weight = call();
			let txfee = <Test as Config>::FeeInfo::remaining_txfee();
			assert_eq!(txfee_before - txfee, ED, "the ED comes out of the fee");
			weight
		});
		let dry_run_without_ed = dry_run();
		assert_ok!(Balances::transfer_allow_death(
			RuntimeOrigin::signed(CHARLIE),
			account.clone(),
			ED
		));
		let with_ed = call();
		let dry_run_with_ed = dry_run();

		let top_up = ed_top_up_weight();
		assert_eq!(without_ed, with_ed.saturating_add(top_up));
		assert_eq!(dry_run_without_ed, dry_run_with_ed.saturating_add(top_up));
	});
}

/// In an Ethereum transaction, a call whose weight limit covers the call to a contract that holds
/// the ED, but not the weight of paying the ED, fails with a contract without the ED. Nothing
/// comes out of the prepaid fee and no value moves. The same limit suffices once the contract
/// holds the ED.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn ethereum_value_call_without_weight_for_paying_the_ed_pays_nothing(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);
		let Contract { addr, account_id: account } = deploy_without_native_balance(code);
		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(1_000_000_000));
		let fund = || {
			assert_ok!(Balances::transfer_allow_death(
				RuntimeOrigin::signed(CHARLIE),
				account.clone(),
				ED
			));
		};
		let weight_limit = without_commit(|| {
			fund();
			eth_value_call(addr, vec![], VALUE, WEIGHT_LIMIT).weight_required
		});
		assert!(weight_limit.ref_time() < WEIGHT_LIMIT.ref_time());
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);
		let txfee_before = <Test as Config>::FeeInfo::remaining_txfee();

		let result = eth_value_call(addr, vec![], VALUE, weight_limit);

		assert_err!(result.result, Error::<Test>::OutOfGas);
		assert_eq!(<Test as Config>::FeeInfo::remaining_txfee(), txfee_before);
		assert_eq!(get_balance(&ALICE), alice_before, "the origin pays nothing");
		assert_eq!(Balances::total_balance(&account), 0);
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 1, sufficients: 1 });
		assert_eq!(issuance(), issuance_before);

		fund();
		assert!(!eth_value_call(addr, vec![], VALUE, weight_limit).result.unwrap().did_revert());
		assert_eq!(evm_balance(&addr), VALUE);
	});
}

/// `Terminate.METHOD_PRECOMPILE`: the contract calls `terminate` on the `System` pre-compile.
const TERMINATE_BY_PRECOMPILE: u8 = 0;
/// `Terminate.METHOD_SYSCALL`: the contract runs `SELFDESTRUCT`, which Resolc compiles to the
/// `terminate` syscall.
const TERMINATE_BY_SELFDESTRUCT: u8 = 2;

/// Deploy a `Terminate` contract from ALICE with `value`, and return it with the input that
/// makes it terminate with `method` and send its balance to `beneficiary`.
fn deploy_terminate(
	fixture_type: FixtureType,
	value: u128,
	method: u8,
	beneficiary: &H160,
) -> (Contract<Test>, Vec<u8>) {
	let (code, _) = compile_module_with_type("Terminate", fixture_type).unwrap();
	let contract = builder::bare_instantiate(Code::Upload(code))
		.native_value(value)
		.constructor_data(
			Terminate::constructorCall { skip: true, method, beneficiary: beneficiary.0.into() }
				.abi_encode(),
		)
		.build_and_unwrap_contract();
	let data = Terminate::terminateCall { method, beneficiary: beneficiary.0.into() }.abi_encode();
	(contract, data)
}

/// A contract that terminates and sends its balance to an account without the ED is charged the
/// weight of paying the ED on top of the weight the same termination consumes once the account
/// holds it. This holds for `SELFDESTRUCT`, the `terminate` syscall and the `terminate` function
/// of the `System` pre-compile. A contract without balance sends nothing and is charged nothing
/// for it. The contract was created in an earlier transaction, so it is not deleted.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[TERMINATE_BY_PRECOMPILE, TERMINATE_BY_SELFDESTRUCT],
	[0, 7]
)]
fn termination_that_pays_the_ed_of_the_beneficiary_is_charged_the_weight_of_paying_it(
	fixture_type: FixtureType,
	method: u8,
	balance: u128,
) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let beneficiary = H160::repeat_byte(0x42);
		let (Contract { addr, .. }, data) =
			deploy_terminate(fixture_type, balance, method, &beneficiary);

		let (without_ed, with_ed) = weight_without_and_with_ed(addr, data, 0, &beneficiary);

		let top_up = if balance == 0 { Weight::zero() } else { ed_top_up_weight() };
		assert_eq!(without_ed, with_ed.saturating_add(top_up));
		assert!(get_contract_checked(&addr).is_some());
		assert_eq!(evm_balance(&addr), 0);
		assert_eq!(Balances::free_balance(&account_of(&beneficiary)), ED + balance);
	});
}

/// A termination whose weight limit covers the termination with a beneficiary that holds the ED,
/// but not the weight of paying the ED, fails with a beneficiary without the ED. The balance of
/// the contract stays, the beneficiary is not created and the origin pays no ED. `SELFDESTRUCT`
/// and the `terminate` syscall fail the call with `OutOfGas`. The pre-compile fails its own
/// frame, and the contract reverts when it sees the failed call. The same limit suffices once the
/// beneficiary holds the ED. The contract was created in an earlier transaction, so it is not
/// deleted either way.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[TERMINATE_BY_PRECOMPILE, TERMINATE_BY_SELFDESTRUCT]
)]
fn termination_without_weight_for_paying_the_ed_pays_nothing(
	fixture_type: FixtureType,
	method: u8,
) {
	const BALANCE: u128 = 7;
	ext(ED).execute_with(|| {
		fund_accounts();
		let beneficiary = H160::repeat_byte(0x42);
		let beneficiary_account = account_of(&beneficiary);
		let (Contract { addr, account_id: account }, data) =
			deploy_terminate(fixture_type, BALANCE, method, &beneficiary);
		let terminate = |weight_limit| {
			builder::bare_call(addr)
				.data(data.clone())
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit,
					deposit_limit: <BalanceOf<Test>>::MAX,
				})
				.build()
				.result
		};
		let fund = || {
			assert_ok!(Balances::transfer_allow_death(
				RuntimeOrigin::signed(CHARLIE),
				beneficiary_account.clone(),
				ED
			));
		};
		let weight_limit = without_commit(|| {
			fund();
			builder::bare_call(addr).data(data.clone()).build().weight_required
		});
		assert!(weight_limit.ref_time() < WEIGHT_LIMIT.ref_time());
		let issuance_before = issuance();
		let alice_before = get_balance(&ALICE);

		let result = terminate(weight_limit);

		if method == TERMINATE_BY_SELFDESTRUCT {
			assert_err!(result, Error::<Test>::OutOfGas);
		} else {
			assert!(result.unwrap().did_revert());
		}
		assert!(get_contract_checked(&addr).is_some());
		assert_eq!(evm_balance(&addr), BALANCE);
		assert_eq!(Balances::free_balance(&account), ED + BALANCE);
		assert!(!System::account_exists(&beneficiary_account));
		assert_eq!(get_balance(&ALICE), alice_before, "the origin pays nothing");
		assert_eq!(issuance(), issuance_before);

		fund();
		assert!(!terminate(weight_limit).unwrap().did_revert());
		assert_eq!(evm_balance(&addr), 0);
		assert_eq!(Balances::free_balance(&beneficiary_account), ED + BALANCE);
	});
}

/// An account that holds the ED before its contract is created gets no ED from the origin, and
/// that ED was not paid in this transaction. The origin pays the account deposit as for any
/// contract. If the contract is deleted in the same transaction, the account deposit is refunded
/// with the rest of the deposit, the ED stays, and the origin pays nothing in the end.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn account_that_holds_the_ed_before_gets_no_ed_from_the_origin(
	fixture_type: FixtureType,
	die: bool,
) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let _ = holder_code(fixture_type);
		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let addr = create1(&factory, System::account_nonce(&factory_account).into());
		let account = account_of(&addr);
		let _ = <Test as Config>::Currency::set_balance(&account, ED);
		let issuance_before = issuance();
		// ALICE's free balance plus the code deposits she paid and gets back when the code is
		// removed.
		let alice = || get_balance(&ALICE) + upload_deposits();
		let alice_before = alice();

		let mode = if die { MODE_DIE } else { MODE_STAY };
		let result = builder::bare_call(factory).data(create(1, 0, mode)).build();
		assert_eq!(created(&result.result.unwrap()), vec![addr]);
		assert!(!ed_transferred(&ALICE, &account), "the origin pays no ED");

		if die {
			assert!(get_contract_checked(&addr).is_none(), "the contract is deleted");
			assert_eq!(Balances::free_balance(&account), ED, "the ED stays");
			assert_eq!(alice(), alice_before, "the account deposit is refunded");
			// An EVM constructor that deletes its contract returns no runtime code. That empty
			// code is stored and removed again with the contract. Its deposit is reported as
			// charged, although it went back to ALICE when the code was removed.
			let empty_code = fixture_type == FixtureType::Solc;
			assert_eq!(
				result.storage_deposit,
				StorageDeposit::Charge(if empty_code { expected_deposit(0) } else { 0 }),
			);
		} else {
			assert_eq!(Balances::free_balance(&account), ED);
			let held = storage_deposit_held(&account);
			assert_eq!(held, contract_base_deposit(&addr));
			assert_eq!(result.storage_deposit, StorageDeposit::Charge(held));
			assert_eq!(alice_before - alice(), held);
		}
		assert_eq!(issuance(), issuance_before);
	});
}

/// A dry run of a creation reports the account deposit as part of the storage deposit, as the
/// creation pays it. BOB holds no native currency and pays it in PGAS. `eth` creates the contract
/// through a factory with an Ethereum transaction instead: the account deposit comes out of the
/// prepaid fee, the gas estimate covers it, and the dry run reports the same storage deposit
/// whether the account holds the ED before or not.
#[test_matrix([FixtureType::Solc, FixtureType::Resolc], [false, true])]
fn dry_run_reports_the_account_deposit(fixture_type: FixtureType, eth: bool) {
	ext(ED).execute_with(|| {
		fund_accounts();
		let code = holder_code(fixture_type);

		if !eth {
			let instantiate = || {
				builder::bare_instantiate(code.clone())
					.origin(RuntimeOrigin::signed(BOB))
					.constructor_data(constructor(MODE_STAY))
					.build()
			};
			let pgas_before = pgas(&BOB);
			let dry_run = without_commit(instantiate);
			assert_eq!(pgas(&BOB), pgas_before, "the dry run changes nothing");

			let result = instantiate();
			let addr = result.result.unwrap().addr;
			let held = pgas_storage_deposit_held(&account_of(&addr));
			assert_eq!(held, contract_base_deposit(&addr));
			assert_eq!(pgas_before - pgas(&BOB), held);
			assert_eq!(result.storage_deposit, StorageDeposit::Charge(held));
			assert_eq!(dry_run.storage_deposit, result.storage_deposit);
			return;
		}

		let Contract { addr: factory, account_id: factory_account } =
			deploy_factory(fixture_type, 0);
		let child = create1(&factory, System::account_nonce(&factory_account).into());
		let child_account = account_of(&child);
		let tx = GenericTransaction {
			from: Some(ALICE_ADDR),
			to: Some(factory),
			input: create(1, 0, MODE_STAY).into(),
			..Default::default()
		};
		let dry_run = || {
			without_commit(|| Pallet::<Test>::dry_run_eth_transact(tx.clone(), None, true, None))
				.unwrap()
		};
		let empty_account = dry_run();
		let _ = <Test as Config>::Currency::set_balance(&child_account, ED);
		let account_with_ed = dry_run();
		assert_eq!(account_with_ed.storage_deposit, empty_account.storage_deposit);

		assert_ok!(dispatch_eth_transaction(GenericTransaction {
			gas: Some(account_with_ed.eth_gas),
			..tx
		}));
		assert_eq!(Balances::free_balance(&child_account), ED, "the origin pays no ED");
		let held = storage_deposit_held(&child_account);
		assert_eq!(held, contract_base_deposit(&child));
		assert_eq!(account_with_ed.storage_deposit, held);
	});
}

/// A hold on behalf of the contract account itself, placed by another pallet through the
/// currency's `hold`, takes the amount out of the free balance. With the references of the
/// pallet, the ED of the account can be put on hold as well.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn free_balance_of_a_contract_account_can_be_held_entirely(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("AccountHolder", fixture_type).unwrap();
	ext(ED).execute_with(|| {
		fund_accounts();
		let Contract { addr, account_id: account } = builder::bare_instantiate(Code::Upload(code))
			.native_value(10)
			.constructor_data(constructor(MODE_STAY))
			.build_and_unwrap_contract();
		let foreign_hold = pallet_dummy::HoldReason::Foreign.into();

		assert_ok!(Balances::hold(&foreign_hold, &account, ED + 10));

		assert_eq!(Balances::free_balance(&account), 0);
		assert_eq!(evm_balance(&addr), 0);
		assert_eq!(refs(&account), Refs { providers: 1, consumers: 2, sufficients: 1 });
		assert!(get_contract_checked(&addr).is_some());
	});
}

/// The `burn` function of the `System` pre-compile keeps the ED on the account it burns from. A
/// contract without native balance has nothing to burn. Once value sent to it paid its ED, the
/// contract burns all of the value and keeps the ED, so value sent to it afterwards needs no ED
/// from the origin.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn burn_keeps_the_ed_the_origin_paid(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	let (code, _) = compile_module_with_type("Burn", fixture_type).unwrap();
	ext(ED).execute_with(|| {
		fund_accounts();
		let Contract { addr, account_id: account } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(Burn::constructorCall { amount: U256::ZERO }.abi_encode())
			.build_and_unwrap_contract();
		let try_burn = |value: u128| {
			let result = builder::bare_call(addr)
				.data(Burn::tryBurnCall { amount: evm(value) }.abi_encode())
				.build_and_unwrap_result();
			let burn = Burn::tryBurnCall::abi_decode_returns(&result.data).unwrap();
			if burn.success { Ok(()) } else { Err(decode_error(&burn.output)) }
		};
		let insufficient_balance = Err("insufficient balance".to_string());
		let send_value = || {
			let result = builder::bare_call(addr).native_value(VALUE).build();
			assert!(!result.result.unwrap().did_revert());
			result.storage_deposit
		};
		assert_eq!(Balances::free_balance(&account), 0);
		assert_eq!(
			try_burn(1),
			insufficient_balance,
			"a contract without native balance has nothing to burn",
		);

		assert_eq!(send_value(), StorageDeposit::Charge(ED));
		let total_issuance = Balances::total_issuance();
		assert_eq!(try_burn(VALUE + 1), insufficient_balance, "the ED is not burned");
		assert_eq!(try_burn(VALUE), Ok(()));

		assert_eq!(Balances::free_balance(&account), ED);
		assert_eq!(evm_balance(&addr), 0);
		assert_eq!(total_issuance - Balances::total_issuance(), VALUE);
		assert_eq!(send_value(), StorageDeposit::Charge(0), "the account keeps its ED");
	});
}

/// A value call from a frame that does not have the gas for the ED of the callee fails, and the
/// transaction is charged no ED. The gas limit of the Ethereum transaction is the price of the ED
/// in gas, so the frame cannot pay for the ED once it has run any code. The limit covers the
/// rest of the call: the same call succeeds once the callee holds the ED. The calling frame
/// frees storage before the call, so that its refund keeps the frame within its gas limit when
/// it returns.
///
/// An EVM contract gets a zero from the failed `CALL` and goes on, and the transaction reports
/// the refund for the storage only. A PolkaVM contract traps when its own frame runs out of gas,
/// and the transaction fails.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn value_call_without_gas_for_the_ed_charges_no_ed(fixture_type: FixtureType) {
	const VALUE: u128 = 7;
	const SLOTS: u64 = 8;
	// The ED costs more gas than the whole call, and less than freeing the storage refunds.
	const ED: u128 = 500_000_000_000;
	const DEPOSIT_PER_BYTE: u128 = ED / 100;
	const FUNDS: u128 = 1_000_000 * ED;
	ExtBuilder::default()
		.existential_deposit(ED)
		.with_pgas_balances(vec![(BOB, FUNDS)])
		.build()
		.execute_with(|| {
			let _ = <Test as Config>::Currency::set_balance(&ALICE, FUNDS);
			let no_limits = TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit: <BalanceOf<Test>>::MAX,
			};
			let (binary, _) = compile_module_with_type("AccountHolder", fixture_type).unwrap();
			let deploy = |code: Code, origin: AccountId32, value: u128| {
				builder::bare_instantiate(code)
					.origin(RuntimeOrigin::signed(origin))
					.native_value(value)
					.constructor_data(constructor(MODE_STAY))
					.transaction_limits(no_limits.clone())
					.build_and_unwrap_contract()
			};
			let Contract { addr: caller, account_id: caller_account } =
				deploy(Code::Upload(binary.clone()), ALICE, 1_000);
			let code = match fixture_type {
				FixtureType::Resolc => Code::Existing(get_contract(&caller).code_hash),
				_ => Code::Upload(binary),
			};
			// BOB holds no native currency, so the account of his contract has no native balance.
			let Contract { addr: callee, account_id: callee_account } = deploy(code, BOB, 0);
			assert_eq!(Balances::total_balance(&callee_account), 0);
			crate::tests::DepositPerByte::set(DEPOSIT_PER_BYTE);
			builder::bare_call(caller)
				.data(store(SLOTS))
				.transaction_limits(no_limits)
				.build_and_unwrap_result();
			<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(FUNDS));

			let ed_in_gas = (Pallet::<Test>::convert_native_to_evm(ED) /
				Pallet::<Test>::evm_base_fee())
			.as_u128();
			let call = || {
				builder::bare_call(caller)
					.data(
						AccountHolder::clearAndSendCall {
							first: U256::ZERO,
							count: U256::from(SLOTS),
							to: callee.0.into(),
							value: evm(VALUE),
						}
						.abi_encode(),
					)
					.transaction_limits(TransactionLimits::EthereumGas {
						eth_gas_limit: ed_in_gas,
						weight_limit: WEIGHT_LIMIT,
						eth_tx_info: EthTxInfo::new(0, Weight::zero()),
						authorization_deposit: Default::default(),
					})
					.exec_config(
						ExecConfig::new_eth_tx(Pallet::<Test>::evm_base_fee(), 0, Weight::zero())
							.with_first_frame_reads_paid(),
					)
					.build()
			};
			let sent = |result: ExecReturnValue| {
				assert!(!result.did_revert());
				AccountHolder::clearAndSendCall::abi_decode_returns(&result.data).unwrap()
			};

			// The gas limit covers the call when no ED has to be paid.
			without_commit(|| {
				assert_ok!(Balances::transfer_allow_death(
					RuntimeOrigin::signed(ALICE),
					callee_account.clone(),
					ED
				));
				assert!(sent(call().result.unwrap()), "the value call succeeds");
				assert_eq!(Balances::free_balance(&callee_account), ED + VALUE);
			});

			let refs_before = refs(&callee_account);
			let issuance_before = issuance();
			let caller_before = get_balance(&caller_account);
			let held_before = storage_deposit_held(&caller_account);
			let txfee_before = <Test as Config>::FeeInfo::remaining_txfee();

			let result = call();

			let txfee = <Test as Config>::FeeInfo::remaining_txfee();
			let held = storage_deposit_held(&caller_account);
			match fixture_type {
				FixtureType::Resolc => {
					assert_err!(result.result, Error::<Test>::OutOfGas);
					assert_eq!(held, held_before, "the storage is not freed");
					assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
				},
				_ => {
					assert!(!sent(result.result.unwrap()), "the value call fails");
					let refund = held_before - held;
					assert!(refund >= ED, "freeing the storage refunds more than the ED");
					assert_eq!(result.storage_deposit, StorageDeposit::Refund(refund));
				},
			}
			assert_eq!(txfee - txfee_before, held_before - held, "the fee gets the refund only");
			assert_eq!(Balances::total_balance(&callee_account), 0, "the callee holds no ED");
			assert_eq!(get_balance(&caller_account), caller_before, "no value moves");
			assert_eq!(refs(&callee_account), refs_before);
			assert_eq!(issuance(), issuance_before);
		});
}
