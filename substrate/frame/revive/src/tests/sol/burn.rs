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

//! Tests for the `burn` function of the `System` pre-compile.

use crate::{
	AccountInfo, BalanceWithDust, Code, Config, H160, Pallet, U256,
	address::AddressMapper,
	test_utils::{ALICE, ALICE_ADDR, builder::Contract},
	tests::{
		Balances, ExtBuilder, Test, builder, pallet_dummy,
		test_utils::{decode_error, evm_value, set_balance_with_dust},
	},
};
use alloy_core::sol_types::{SolCall, SolConstructor, SolInterface};
use frame_support::{
	assert_ok,
	traits::{
		LockableCurrency, WithdrawReasons,
		fungible::{Inspect, InspectHold, Mutate, MutateFreeze, MutateHold},
	},
};
use pallet_revive_fixtures::{Burn, FixtureType, compile_module_with_type};
use pallet_revive_uapi::{SYSTEM_PRECOMPILE_ADDR, precompiles::system::ISystem};
use pretty_assertions::assert_eq;
use test_case::{test_case, test_matrix};

/// Deploy the fixture and give it `value` and `dust` on top of the existential deposit.
fn deploy(fixture_type: FixtureType, value: u128, dust: u32) -> H160 {
	deploy_with_salt(fixture_type, value, dust, 0)
}

fn deploy_with_salt(fixture_type: FixtureType, value: u128, dust: u32, salt: u8) -> H160 {
	let (code, _) = compile_module_with_type("Burn", fixture_type).unwrap();
	let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
	let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
		.constructor_data(
			Burn::constructorCall { amount: alloy_core::primitives::U256::ZERO }.abi_encode(),
		)
		.salt(Some([salt; 32]))
		.build_and_unwrap_contract();
	set_balance_with_dust(&addr, BalanceWithDust::new_unchecked::<Test>(value, dust));
	addr
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn contract_burns_its_balance(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let addr = deploy(fixture_type, 1_000, 7);
		let issuance = Balances::total_issuance();

		let result = builder::bare_call(addr)
			.data(
				Burn::burnCall {
					amount: alloy_core::primitives::U256::from_limbs(evm_value(5, 10).0),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(!result.did_revert());

		assert_eq!(Pallet::<Test>::evm_balance(&addr), evm_value(1_000, 7) - evm_value(5, 10));
		// Five units and the unit converted into dust.
		assert_eq!(issuance - Balances::total_issuance(), 6);
	});
}

/// The burn in the constructor creates the account info of the contract. The dust it leaves has
/// to survive the construction.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn constructor_burns_received_value(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let (code, _) = compile_module_with_type("Burn", fixture_type).unwrap();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let issuance = Balances::total_issuance();

		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(
				Burn::constructorCall {
					amount: alloy_core::primitives::U256::from_limbs(evm_value(2, 3).0),
				}
				.abi_encode(),
			)
			.evm_value(evm_value(5, 0))
			.build_and_unwrap_contract();

		assert_eq!(Pallet::<Test>::evm_balance(&addr), evm_value(5, 0) - evm_value(2, 3));
		// Two units and the unit converted into dust. The existential deposit of the new contract
		// comes from the origin, which leaves the issuance as it is.
		assert_eq!(issuance - Balances::total_issuance(), 3);
	});
}

/// An account delegating to the fixture burns from its own balance.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn delegated_account_burns_its_own_balance(fixture_type: FixtureType) {
	use crate::tests::eip7702::DelegationTestSetup;

	ExtBuilder::default().build().execute_with(|| {
		let addr = deploy(fixture_type, 1_000, 7);
		let setup = DelegationTestSetup::default();
		setup.authorize(addr);
		let delegator = setup.signer.address;
		let balance = Pallet::<Test>::evm_balance(&delegator);
		let issuance = Balances::total_issuance();

		let result = builder::bare_call(delegator)
			.data(
				Burn::burnCall {
					amount: alloy_core::primitives::U256::from_limbs(evm_value(5, 10).0),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(!result.did_revert());

		assert_eq!(Pallet::<Test>::evm_balance(&delegator), balance - evm_value(5, 10));
		// Five units and the unit converted into dust.
		assert_eq!(issuance - Balances::total_issuance(), 6);
		assert_eq!(Pallet::<Test>::evm_balance(&addr), evm_value(1_000, 7));
		assert_eq!(AccountInfo::<Test>::get_delegation_target(&delegator), Some(addr));
	});
}

/// Call one of the `try*` functions and return what the pre-compile answered.
fn try_call(addr: H160, data: Vec<u8>) -> (bool, Vec<u8>) {
	let result = builder::bare_call(addr).data(data).build_and_unwrap_result();
	assert!(!result.did_revert());
	let returned = Burn::tryBurnCall::abi_decode_returns(&result.data).unwrap();
	(returned.success, returned.output.to_vec())
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn more_than_the_balance_reverts(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let addr = deploy(fixture_type, 1_000, 7);
		let issuance = Balances::total_issuance();

		// One unit of dust more than the contract can spend.
		let (success, output) = try_call(
			addr,
			Burn::tryBurnCall {
				amount: alloy_core::primitives::U256::from_limbs(evm_value(1_000, 8).0),
			}
			.abi_encode(),
		);
		assert!(!success);
		assert_eq!(decode_error(&output), "insufficient balance");

		// An amount that does not fit the balance type.
		let (success, output) = try_call(
			addr,
			Burn::tryBurnCall { amount: alloy_core::primitives::U256::MAX }.abi_encode(),
		);
		assert!(!success);
		assert_eq!(decode_error(&output), "balance conversion failed");

		assert_eq!(Pallet::<Test>::evm_balance(&addr), evm_value(1_000, 7));
		assert_eq!(Balances::total_issuance(), issuance);
	});
}

/// Funds of the contract that another pallet restricts.
enum Encumbrance {
	None,
	Lock(u128),
	Freeze(u128),
	Hold(u128),
}

/// The contract burns its free balance and nothing that is locked, frozen or held.
#[test_matrix(
	[FixtureType::Solc, FixtureType::Resolc],
	[
		Encumbrance::None,
		Encumbrance::Lock(500),
		Encumbrance::Lock(1_000_000),
		Encumbrance::Freeze(500),
		Encumbrance::Freeze(1_000_000),
		Encumbrance::Hold(500),
	]
)]
fn encumbered_balance_is_not_burned(fixture_type: FixtureType, encumbrance: Encumbrance) {
	ExtBuilder::default().build().execute_with(|| {
		let spendable = 1_000;
		let addr = deploy(fixture_type, spendable, 7);
		let account = <Test as Config>::AddressMapper::to_account_id(&addr);
		let ed = <Test as Config>::Currency::minimum_balance();
		let deposit = Balances::total_balance_on_hold(&account);
		let burnable = match encumbrance {
			Encumbrance::None => spendable,
			Encumbrance::Lock(amount) => {
				Balances::set_lock(
					*b"foreign ",
					&account,
					deposit + amount,
					WithdrawReasons::all(),
				);
				(ed + spendable).saturating_sub(amount.max(ed))
			},
			Encumbrance::Freeze(amount) => {
				assert_ok!(Balances::set_freeze(
					&pallet_dummy::FreezeReason::Foreign.into(),
					&account,
					deposit + amount
				));
				(ed + spendable).saturating_sub(amount.max(ed))
			},
			Encumbrance::Hold(amount) => {
				assert_ok!(Balances::hold(
					&pallet_dummy::HoldReason::Foreign.into(),
					&account,
					amount
				));
				spendable - amount
			},
		};
		let on_hold = Balances::total_balance_on_hold(&account);
		let issuance = Balances::total_issuance();
		let try_burn = |dust| {
			let amount = alloy_core::primitives::U256::from_limbs(evm_value(burnable, dust).0);
			try_call(addr, Burn::tryBurnCall { amount }.abi_encode())
		};

		let (success, output) = try_burn(8);
		assert!(!success);
		assert_eq!(decode_error(&output), "insufficient balance");

		let (success, _) = try_burn(7);
		assert!(success);

		assert_eq!(Pallet::<Test>::evm_balance(&addr), U256::zero());
		assert_eq!(Balances::total_balance_on_hold(&account), on_hold);
		assert_eq!(issuance - Balances::total_issuance(), burnable);
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn sending_value_reverts(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let addr = deploy(fixture_type, 1_000, 7);
		let precompile_account =
			<Test as Config>::AddressMapper::to_account_id(&H160(SYSTEM_PRECOMPILE_ADDR));
		let precompile_balance = Balances::total_balance(&precompile_account);
		let alice_balance = Balances::total_balance(&ALICE);

		let (success, output) = try_call(
			addr,
			Burn::tryBurnWithValueCall {
				amount: alloy_core::primitives::U256::from_limbs(evm_value(5, 0).0),
				value: alloy_core::primitives::U256::from_limbs(evm_value(2, 0).0),
			}
			.abi_encode(),
		);
		assert!(!success);
		assert_eq!(decode_error(&output), "value transfer not allowed");
		// The value is back with the contract.
		assert_eq!(Pallet::<Test>::evm_balance(&addr), evm_value(1_000, 7));
		assert_eq!(Pallet::<Test>::evm_balance(&H160(SYSTEM_PRECOMPILE_ADDR)), U256::zero());
		assert_eq!(
			Balances::total_balance(&precompile_account),
			precompile_balance,
			"the pre-compile's account gets no ED",
		);
		assert_eq!(Balances::total_balance(&ALICE), alice_balance, "the origin pays no ED");
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn static_call_fails(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let addr = deploy(fixture_type, 1_000, 7);

		let (success, output) = try_call(
			addr,
			Burn::tryBurnStaticCall {
				amount: alloy_core::primitives::U256::from_limbs(evm_value(5, 0).0),
			}
			.abi_encode(),
		);
		assert!(!success);
		// The pre-compile traps instead of reverting.
		assert!(output.is_empty());
		assert_eq!(Pallet::<Test>::evm_balance(&addr), evm_value(1_000, 7));
	});
}

/// A delegate call to the pre-compile would burn from whoever called the contract.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn delegate_call_to_precompile_reverts(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let addr = deploy(fixture_type, 1_000, 7);
		let alice = Pallet::<Test>::evm_balance(&ALICE_ADDR);

		let (success, output) = try_call(
			addr,
			Burn::tryBurnDelegateCall {
				amount: alloy_core::primitives::U256::from_limbs(evm_value(5, 0).0),
			}
			.abi_encode(),
		);
		assert!(!success);
		assert_eq!(decode_error(&output), "illegal to call this pre-compile via delegate call");

		assert_eq!(Pallet::<Test>::evm_balance(&ALICE_ADDR), alice);
	});
}

/// Code that runs behind a delegate call burns from the contract it runs as.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn proxy_burns_its_own_balance(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let implementation = deploy_with_salt(fixture_type, 1_000, 7, 0);
		let proxy = deploy_with_salt(fixture_type, 500, 0, 1);
		let issuance = Balances::total_issuance();

		let result = builder::bare_call(proxy)
			.data(
				Burn::burnAsProxyCall {
					implementation: implementation.0.into(),
					amount: alloy_core::primitives::U256::from_limbs(evm_value(5, 0).0),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(!result.did_revert());

		assert_eq!(Pallet::<Test>::evm_balance(&proxy), evm_value(495, 0));
		assert_eq!(Pallet::<Test>::evm_balance(&implementation), evm_value(1_000, 7));
		assert_eq!(issuance - Balances::total_issuance(), 5);
	});
}

fn burn_input(amount: U256) -> Vec<u8> {
	ISystem::ISystemCalls::burn(ISystem::burnCall {
		amount: alloy_core::primitives::U256::from_limbs(amount.0),
	})
	.abi_encode()
}

/// An account that is no contract burns from its own balance.
#[test]
fn direct_call_burns_from_origin() {
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let alice = Pallet::<Test>::evm_balance(&ALICE_ADDR);
		let issuance = Balances::total_issuance();

		let result = builder::bare_call(H160(SYSTEM_PRECOMPILE_ADDR))
			.data(burn_input(evm_value(5, 0)))
			.build_and_unwrap_result();
		assert!(!result.did_revert());

		assert_eq!(Pallet::<Test>::evm_balance(&ALICE_ADDR), alice - evm_value(5, 0));
		assert_eq!(issuance - Balances::total_issuance(), 5);
	});
}

/// Value sent with a transaction to the pre-compile is returned by the revert.
#[test]
fn direct_call_with_value_reverts() {
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let alice = Pallet::<Test>::evm_balance(&ALICE_ADDR);

		let result = builder::bare_call(H160(SYSTEM_PRECOMPILE_ADDR))
			.evm_value(evm_value(2, 0))
			.data(burn_input(evm_value(5, 0)))
			.build_and_unwrap_result();
		assert!(result.did_revert());
		assert_eq!(decode_error(&result.data), "value transfer not allowed");

		assert_eq!(Pallet::<Test>::evm_balance(&ALICE_ADDR), alice);
		assert_eq!(Pallet::<Test>::evm_balance(&H160(SYSTEM_PRECOMPILE_ADDR)), U256::zero());
	});
}
