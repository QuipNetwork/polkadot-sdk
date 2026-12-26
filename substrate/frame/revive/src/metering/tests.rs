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

use super::{
	SignedGas,
	math::eip_150::{self, BalanceEip150, Resource, WeightEip150},
};
use crate::{
	AddressMapper, BalanceOf, CallResources, Code, Config, Deposit, Error, EthTxInfo, ExecConfig,
	H160, HoldReason, NativeDepositOf, Pallet, StorageDeposit, TransactionLimits, TransactionMeter,
	WeightToken,
	evm::fees::InfoT,
	runtime_api::{CallInputPayload, dry_run_call},
	storage::AccountInfo,
	test_utils::{
		ALICE, ALICE_ADDR, BOB, BOB_ADDR, CHARLIE, WEIGHT_LIMIT,
		builder::{BareCallBuilder, Contract},
		deposit_limit,
	},
	tests::{
		Assets, Balances, ExtBuilder, PGAS_ASSET_ID, PGasRefundPercent, RuntimeOrigin, Test,
		builder,
	},
};
use alloy_core::{primitives::U256, sol_types::SolCall};
use frame_support::{
	assert_ok,
	storage::{TransactionOutcome, with_storage_layer, with_transaction},
	traits::fungible::{Balanced, Mutate},
};
use pallet_revive_fixtures::{
	CallThenWrite, Caller, CatchConstructorTest, DepositPrecompile, FixtureType, Multicall3,
	ReentryStorage, StorageSlots, StorageSlotsFactory, compile_module_with_type,
};
use sp_runtime::{DispatchError, FixedU128, StateVersion, Weight};
use test_case::{test_case, test_matrix};

/// A trivial token that charges the specified number of weight units.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
struct TestToken(u64, u64);
impl WeightToken<Test> for TestToken {
	fn weight(&self) -> Weight {
		Weight::from_parts(self.0, self.1)
	}
}

enum Charge {
	W(u64, u64),
	D(i128),
}

#[test]
fn test_deposit_calculation() {
	ExtBuilder::default()
		.with_next_fee_multiplier(FixedU128::from_rational(2, 1))
		.build()
		.execute_with(|| {
			let deposit1 = StorageDeposit::Refund(10);
			let gas_result1 = SignedGas::<Test>::from_adjusted_deposit_charge(&deposit1);
			assert_eq!(gas_result1, SignedGas::Negative(BalanceOf::<Test>::from(5u32)));

			let deposit2 = StorageDeposit::Refund(1);
			let gas_result2 = SignedGas::<Test>::from_adjusted_deposit_charge(&deposit2);
			assert_eq!(gas_result2, SignedGas::Positive(BalanceOf::<Test>::from(0u32)));
		});
}

#[test]
fn test_apply_eip_150_to_signed_gas() {
	ExtBuilder::default().build().execute_with(|| {
		let test_cases: Vec<(SignedGas<Test>, SignedGas<Test>)> = vec![
			(SignedGas::Positive(6400), SignedGas::Positive(6300)),
			(SignedGas::Positive(64), SignedGas::Positive(63)),
			(SignedGas::Positive(65), SignedGas::Positive(63)),
			(SignedGas::Positive(63), SignedGas::Positive(62)),
			(SignedGas::Positive(1), SignedGas::Positive(0)),
			(SignedGas::Positive(0), SignedGas::Positive(0)),
			(SignedGas::Positive(123_456_789), SignedGas::Positive(121_527_776)),
			(SignedGas::Negative(100), SignedGas::Negative(100)),
			(SignedGas::Negative(0), SignedGas::Positive(0)),
		];

		for (input, expected) in test_cases {
			assert_eq!(
				input.apply_eip_150(eip_150::Rule::Apply),
				expected,
				"failed for input {input:?}"
			);
		}
	});
}

#[test]
fn test_apply_eip_150_to_weight() {
	let test_cases: Vec<(Weight, Weight)> = vec![
		(Weight::from_parts(6400, 6400), Weight::from_parts(6300, 6300)),
		(Weight::from_parts(64, 64), Weight::from_parts(63, 63)),
		(Weight::from_parts(63, 63), Weight::from_parts(62, 62)),
		(Weight::from_parts(1, 1), Weight::from_parts(0, 0)),
		(Weight::from_parts(0, 0), Weight::from_parts(0, 0)),
		(Weight::from_parts(128, 64), Weight::from_parts(126, 63)),
		(
			Weight::from_parts(1_000_000_000, 500_000_000),
			Weight::from_parts(984_375_000, 492_187_500),
		),
		(Weight::from_parts(65, 100), Weight::from_parts(63, 98)),
		(Weight::from_parts(127, 129), Weight::from_parts(125, 126)),
	];

	for (input, expected) in test_cases {
		assert_eq!(WeightEip150::apply(input), expected, "failed for input {input:?}");
	}
}

#[test]
fn test_eip_150_overhead_of_weight() {
	// Given consumed weight, verify: apply_eip_150(consumed + overhead) == consumed
	let input_weights: Vec<Weight> = vec![
		Weight::from_parts(0, 0),
		Weight::from_parts(1, 1),
		Weight::from_parts(62, 62),
		Weight::from_parts(63, 127),
		Weight::from_parts(128, 64),
		Weight::from_parts(138, 201),
		Weight::from_parts(6300, 3155),
		Weight::from_parts(847_293_651, 42),
		Weight::from_parts(5_183_492_761, 183_947),
		Weight::from_parts(12_345_678_901, 7_629_384),
	];

	for consumed in input_weights {
		let overhead = WeightEip150::overhead(consumed);
		let required = consumed.saturating_add(overhead);
		let available_to_nested = WeightEip150::apply(required);

		assert_eq!(
			available_to_nested, consumed,
			"failed for consumed={consumed:?}: overhead={overhead:?}, required={required:?}, \
			available={available_to_nested:?}"
		);
	}
}

#[test]
fn test_eip_150_overhead_of_balance() {
	// Verify: apply(consumed + overhead) == consumed
	let values: Vec<u128> = vec![0, 1, 62, 63, 64, 126, 630, 6300, 100_000, 847_293_651];
	for consumed in values {
		let overhead = BalanceEip150::<Test>::overhead(consumed);
		let required = consumed.saturating_add(overhead);
		let available = BalanceEip150::<Test>::apply(required);
		assert_eq!(available, consumed);
	}
}

#[test]
fn test_apply_eip_150_to_balance() {
	ExtBuilder::default().build().execute_with(|| {
		// (input, expected)
		let test_cases: Vec<(u128, u128)> = vec![
			(6400, 6300),
			(64, 63),
			(65, 63),
			(63, 62),
			(1, 0),
			(0, 0),
			(128, 126),
			(127, 125),
			(1_847_293_651, 1_818_429_687),
			(123_456_789, 121_527_776),
			(u128::MAX, u128::MAX - (1 << 122)),
		];

		for (input, expected) in test_cases {
			assert_eq!(BalanceEip150::<Test>::apply(input), expected, "failed for input {input}");
		}
	});
}

#[test]
fn call_stipend_weight_checks_the_weight_left() {
	use super::math::call_stipend_weight;

	ExtBuilder::default().build().execute_with(|| {
		let value_call = CallResources::Ethereum { gas: 0, add_stipend: true };
		let stipend = stipend_weight();

		let result = call_stipend_weight::<Test>(&value_call, stipend);
		assert!(result.is_ok());

		if stipend.ref_time() > 0 {
			let insufficient = Weight::from_parts(stipend.ref_time() - 1, stipend.proof_size());
			let result = call_stipend_weight::<Test>(&value_call, insufficient);
			assert!(result.is_err());
		}

		if stipend.proof_size() > 0 {
			let insufficient = Weight::from_parts(stipend.ref_time(), stipend.proof_size() - 1);
			let result = call_stipend_weight::<Test>(&value_call, insufficient);
			assert!(result.is_err());
		}

		if stipend.ref_time() > 0 || stipend.proof_size() > 0 {
			let result = call_stipend_weight::<Test>(&value_call, Weight::zero());
			assert!(result.is_err());
		}

		let call_without_stipend = CallResources::Ethereum { gas: 0, add_stipend: false };
		assert_eq!(
			call_stipend_weight::<Test>(&call_without_stipend, Weight::zero()),
			Ok(Weight::zero()),
		);
	});
}

/// Test that max_storage_deposit correctly tracks the peak storage allocation.
///
/// This test verifies that:
/// 1. `storage_deposit` reflects the net storage change after the call
/// 2. `max_storage_deposit` tracks the maximum storage allocation that occurred at any point during
///    execution (before any refunds)
///
/// The test contract sets two storage values (a=2, b=3) totaling 132 units of deposit,
/// then clears one value, leaving 66 units as the net deposit.
#[test_case(FixtureType::Solc   , "DepositPrecompile" ; "solc precompiles")]
#[test_case(FixtureType::Resolc , "DepositPrecompile" ; "resolc precompiles")]
#[test_case(FixtureType::Solc   , "DepositDirect" ; "solc direct")]
#[test_case(FixtureType::Resolc , "DepositDirect" ; "resolc direct")]
fn max_consumed_deposit_integration(fixture_type: FixtureType, fixture_name: &str) {
	let (code, _) = compile_module_with_type(fixture_name, fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// Test direct set and clear (no nested call)
		let direct_result = builder::bare_call(caller_addr)
			.data(DepositPrecompile::setAndClearCall {}.abi_encode())
			.build();

		// Net deposit: one storage slot remains (66 units)
		// Max deposit: peak allocation was two storage slots (132 units)
		assert_eq!(direct_result.storage_deposit, StorageDeposit::Charge(66));
		assert_eq!(direct_result.max_storage_deposit, StorageDeposit::Charge(132));
	});
}

/// Test that storage deposit refunds and persisted ContractInfo are correct when
/// parent allocates storage and a nested call clears it.
///
/// Compares `setAndClear()` (direct) vs `setAndCallClear()` (reentrant). Both have
/// the same net effect so deposits and persisted ContractInfo must be identical.
#[test_case(FixtureType::Solc   , "DepositPrecompile" ; "solc precompiles")]
#[test_case(FixtureType::Resolc , "DepositPrecompile" ; "resolc precompiles")]
#[test_case(FixtureType::Solc   , "DepositDirect" ; "solc direct")]
#[test_case(FixtureType::Resolc , "DepositDirect" ; "resolc direct")]
fn nested_call_storage_refund(fixture_type: FixtureType, fixture_name: &str) {
	let (code, _) = compile_module_with_type(fixture_name, fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// Direct: set a=2, b=3, clear b in the same frame
		let direct_result = builder::bare_call(caller_addr)
			.data(DepositPrecompile::setAndClearCall {}.abi_encode())
			.build();
		let direct_info = AccountInfo::<Test>::load_contract(&caller_addr).unwrap();

		// Reset storage for a fair comparison
		builder::bare_call(caller_addr)
			.data(DepositPrecompile::clearAllCall {}.abi_encode())
			.build();

		// Reentrant: set a=2, b=3, then call this.clear() which clears b
		let nested_result = builder::bare_call(caller_addr)
			.data(DepositPrecompile::setAndCallClearCall {}.abi_encode())
			.build();
		let nested_info = AccountInfo::<Test>::load_contract(&caller_addr).unwrap();

		assert_eq!(
			direct_result.storage_deposit, nested_result.storage_deposit,
			"Nested call should produce same net storage deposit as direct call"
		);
		assert_eq!(
			direct_result.max_storage_deposit, nested_result.max_storage_deposit,
			"Nested call should produce same max storage deposit as direct call"
		);
		assert_eq!(
			direct_info.storage_items, nested_info.storage_items,
			"storage_items: direct={}, nested={} (should be equal)",
			direct_info.storage_items, nested_info.storage_items,
		);
		assert_eq!(
			direct_info.storage_item_deposit, nested_info.storage_item_deposit,
			"storage_item_deposit mismatch between direct and nested paths",
		);
		assert_eq!(
			direct_info.storage_bytes, nested_info.storage_bytes,
			"storage_bytes mismatch between direct and nested paths",
		);
		assert_eq!(
			direct_info.storage_byte_deposit, nested_info.storage_byte_deposit,
			"storage_byte_deposit mismatch between direct and nested paths",
		);
	});
}

/// Instantiates `StorageSlots`, paid by ALICE or, with `root_created`, from a call by
/// `Origin::Root` through `StorageSlotsFactory`.
///
/// `Origin::Root` pays no storage deposit, so a contract it instantiates records a base deposit of
/// zero.
fn instantiate_storage_slots(fixture_type: FixtureType, root_created: bool) -> Contract<Test> {
	let (code, _) = compile_module_with_type("StorageSlots", fixture_type).unwrap();
	if !root_created {
		return builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();
	}

	// A PolkaVM factory can only instantiate code that was uploaded before.
	if fixture_type == FixtureType::Resolc {
		assert_ok!(Pallet::<Test>::upload_code(
			RuntimeOrigin::signed(ALICE),
			code,
			deposit_limit::<Test>(),
		));
	}
	let (factory_code, _) = compile_module_with_type("StorageSlotsFactory", fixture_type).unwrap();
	let Contract { addr: factory, .. } =
		builder::bare_instantiate(Code::Upload(factory_code)).build_and_unwrap_contract();
	let result = builder::bare_call(factory)
		.origin(RuntimeOrigin::root())
		.data(StorageSlotsFactory::deployCall {}.abi_encode())
		.build_and_unwrap_result();
	assert!(!result.did_revert());
	let addr = StorageSlotsFactory::deployCall::abi_decode_returns(&result.data).unwrap();
	let addr = H160::from_slice(addr.as_slice());
	Contract { addr, account_id: <Test as Config>::AddressMapper::to_account_id(&addr) }
}

/// Writes slots of the `StorageSlots` at `addr`, the first half by ALICE and the second half by
/// `Origin::Root`.
///
/// `Origin::Root` pays nothing for its slots and, since deposits are waived for a Root stack,
/// records nothing either. This helper writes the record by hand instead, so the contract info
/// carries a deposit that was never held, as on a contract Root wrote to before the waiver.
/// Clearing all slots therefore requests a refund larger than the deposit held above the base
/// deposit. ALICE writes enough slots for their deposit to exceed the base deposit. `held` returns
/// the storage deposit held by the contract. Returns the number of slots written, the deposit held
/// and the part of it held above the base deposit, which is the deposit of ALICE's slots.
fn write_slots_partly_held(
	addr: H160,
	held: impl Fn() -> BalanceOf<Test>,
) -> (BalanceOf<Test>, BalanceOf<Test>, BalanceOf<Test>) {
	let write = |origin: RuntimeOrigin, from: BalanceOf<Test>, to: BalanceOf<Test>| {
		let result = BareCallBuilder::<Test>::bare_call(origin, addr)
			.data(
				StorageSlots::writeCall { from: U256::from(from), to: U256::from(to) }.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(!result.did_revert());
	};

	let base_deposit = AccountInfo::<Test>::load_contract(&addr).unwrap().storage_base_deposit();
	assert_eq!(held(), base_deposit, "only the base deposit is held");

	// Write one slot to learn the deposit of a slot, then the rest.
	write(RuntimeOrigin::signed(ALICE), 0, 1);
	let slot_deposit = AccountInfo::<Test>::load_contract(&addr).unwrap().extra_deposit();
	let half = base_deposit / slot_deposit + 1;
	write(RuntimeOrigin::signed(ALICE), 1, half);
	let held_by_alice = held();
	write(RuntimeOrigin::root(), half, 2 * half);
	assert_eq!(held(), held_by_alice, "the deposit of the slots written by root is not held");

	// A Root write records no deposit, so the record still covers ALICE's slots alone.
	let mut info = AccountInfo::<Test>::load_contract(&addr).unwrap();
	assert_eq!(info.extra_deposit(), held_by_alice - base_deposit, "root recorded nothing");

	// Write a record larger than the hold by hand, as on a contract Root wrote to before the
	// deposit was waived. Root wrote as many slots as ALICE and they are the same size, so that
	// record is twice hers.
	info.storage_byte_deposit *= 2;
	info.storage_item_deposit *= 2;
	AccountInfo::<Test>::insert_contract(&addr, info);

	let info = AccountInfo::<Test>::load_contract(&addr).unwrap();
	let refundable = held_by_alice - base_deposit;
	assert_eq!(refundable, half * slot_deposit);
	assert!(refundable > base_deposit);
	assert_eq!(info.extra_deposit(), 2 * refundable, "the slots of root are recorded");
	(2 * half, held_by_alice, refundable)
}

/// Call data for `CallThenWrite` that calls `data` on `target` and then writes `count` slots of
/// `CallThenWrite`.
fn call_then_write(target: H160, data: Vec<u8>, count: BalanceOf<Test>) -> Vec<u8> {
	CallThenWrite::callThenWriteCall {
		target: target.0.into(),
		data: data.into(),
		count: U256::from(count),
	}
	.abi_encode()
}

/// Call data for `CallThenWrite` that clears the first `slots` slots of the `StorageSlots` at
/// `target` and then writes as many slots of `CallThenWrite`.
fn clear_slots_then_write(target: H160, slots: BalanceOf<Test>) -> Vec<u8> {
	let clear = StorageSlots::clearCall { from: U256::from(0), to: U256::from(slots) };
	call_then_write(target, clear.abi_encode(), slots)
}

/// Storage deposit refunds are bounded by the deposit the contract holds above its base deposit.
///
/// ALICE writes storage slots of `StorageSlots` and then clears them in two calls. With
/// `root_created`, the contract is instantiated from a call by `Origin::Root`, so its base deposit
/// is zero and ALICE's whole deposit is refunded. Otherwise enough slots are written for their
/// deposit to exceed twice the base deposit. The refunds released add up to the held deposit above
/// the base deposit, the hold does not drop below the base deposit, the reported storage deposit
/// equals the deposit released from the hold, and ALICE is credited with it. `pgas` selects
/// whether the deposit is paid in PGAS or, through the native fallback of `PGasDeposit`, in the
/// native currency.
#[test_case(FixtureType::Solc  , false, false ; "solc native-funded")]
#[test_case(FixtureType::Solc  , false, true  ; "solc native-funded root-created")]
#[test_case(FixtureType::Solc  , true , false ; "solc pgas")]
#[test_case(FixtureType::Solc  , true , true  ; "solc pgas root-created")]
#[test_case(FixtureType::Resolc, false, false ; "resolc native-funded")]
#[test_case(FixtureType::Resolc, false, true  ; "resolc native-funded root-created")]
#[test_case(FixtureType::Resolc, true , false ; "resolc pgas")]
#[test_case(FixtureType::Resolc, true , true  ; "resolc pgas root-created")]
fn storage_refund_bounded_by_held_deposit(
	fixture_type: FixtureType,
	pgas: bool,
	root_created: bool,
) {
	let pgas_balances = if pgas { vec![(ALICE, 100_000_000_000)] } else { vec![] };

	ExtBuilder::default()
		.with_pgas_balances(pgas_balances)
		.build()
		.execute_with(|| {
			let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

			let Contract { addr, account_id } =
				instantiate_storage_slots(fixture_type, root_created);
			let held = || {
				<<Test as Config>::Deposit as Deposit<Test>>::total_on_hold(
					HoldReason::StorageDepositReserve,
					&account_id,
				)
			};
			let alice_balance = || {
				if pgas {
					Assets::balance(PGAS_ASSET_ID, ALICE)
				} else {
					Balances::free_balance(ALICE)
				}
			};

			let call = |data: Vec<u8>| {
				let result = builder::bare_call(addr).data(data).build();
				assert!(!result.result.as_ref().unwrap().did_revert());
				result
			};

			// Write one slot to learn the deposit of a slot, then the rest.
			call(StorageSlots::writeCall { from: U256::from(0), to: U256::from(1) }.abi_encode());
			let info = AccountInfo::<Test>::load_contract(&addr).unwrap();
			let base_deposit = info.storage_base_deposit();
			let slots = 2 * (base_deposit / info.extra_deposit() + 1);
			call(
				StorageSlots::writeCall { from: U256::from(1), to: U256::from(slots) }.abi_encode(),
			);

			let info = AccountInfo::<Test>::load_contract(&addr).unwrap();
			let held_before = held();
			if root_created {
				assert_eq!(base_deposit, 0, "root pays no base deposit");
			}
			assert_eq!(held_before, info.total_deposit(), "the recorded deposit is held");
			assert!(held_before > 2 * base_deposit);

			// Clear one half of the slots, then the other.
			let mut refunds = Vec::new();
			for (from, to) in [(0, slots / 2), (slots / 2, slots)] {
				let (held_pre, balance_pre) = (held(), alice_balance());
				let result = call(
					StorageSlots::clearCall { from: U256::from(from), to: U256::from(to) }
						.abi_encode(),
				);
				let refund = match result.storage_deposit {
					StorageDeposit::Refund(amount) => amount,
					StorageDeposit::Charge(amount) => {
						assert_eq!(amount, 0, "clearing storage must not charge");
						0
					},
				};
				assert_eq!(held_pre - held(), refund, "reported refund differs from released hold");
				assert!(
					held() >= base_deposit,
					"base deposit released: {} < {base_deposit}",
					held()
				);
				let credited =
					if pgas { PGasRefundPercent::get().mul_floor(refund) } else { refund };
				assert_eq!(
					alice_balance() - balance_pre,
					credited,
					"origin credit differs from refund"
				);
				refunds.push(refund);
			}

			assert_eq!(held(), base_deposit, "only the base deposit stays on hold");
			assert_eq!(refunds.iter().sum::<BalanceOf<Test>>(), held_before - base_deposit);
			if root_created {
				assert_eq!(held(), 0, "ALICE's whole deposit is refunded");
			}
			assert_eq!(refunds[0], refunds[1], "each half refunds the same share");
			let info = AccountInfo::<Test>::load_contract(&addr).unwrap();
			assert_eq!(info.storage_base_deposit(), base_deposit);
			assert_eq!(info.storage_items, 0);
			assert_eq!(info.storage_bytes, 0);
			assert_eq!(info.storage_item_deposit, 0, "item deposit counter converges to zero");
			assert_eq!(info.storage_byte_deposit, 0, "byte deposit counter converges to zero");
		});
}

/// The reported refund is the deposit that was released from the contract's hold.
///
/// BOB pays for the storage of a contract in the native currency. CHARLIE then clears it, but
/// CHARLIE is not entitled to BOB's native deposit, so the deposit backend releases nothing. The
/// storage deposit reported to CHARLIE must say so, and BOB's deposit must stay on hold.
#[test_case(FixtureType::Solc   ; "solc")]
#[test_case(FixtureType::Resolc ; "resolc")]
fn storage_refund_reports_released_hold(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("DepositDirect", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		for account in [&ALICE, &BOB, &CHARLIE] {
			let _ = <Test as Config>::Currency::set_balance(account, 100_000_000_000);
		}

		let Contract { addr, account_id } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();
		let held = || {
			<<Test as Config>::Deposit as Deposit<Test>>::total_on_hold(
				HoldReason::StorageDepositReserve,
				&account_id,
			)
		};

		assert_ok!(
			BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(BOB), addr)
				.data(DepositPrecompile::setVarsCall {}.abi_encode())
				.build()
				.result
		);
		let bob_entitlement = NativeDepositOf::<Test>::get(&account_id, &BOB);
		assert!(bob_entitlement > 0, "BOB paid for the storage in the native currency");

		let (held_before, charlie_before) = (held(), Balances::free_balance(CHARLIE));
		let result = BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(CHARLIE), addr)
			.data(DepositPrecompile::clearAllCall {}.abi_encode())
			.build();
		assert_ok!(result.result);

		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0), "nothing was released");
		assert_eq!(held(), held_before);
		assert_eq!(Balances::free_balance(CHARLIE), charlie_before);
		assert_eq!(NativeDepositOf::<Test>::get(&account_id, &BOB), bob_entitlement);
	});
}

/// The deposit limit is enforced against the refund the deposit backend releases.
///
/// BOB pays for the storage of `DepositDirect` in the native currency. CHARLIE then calls
/// `CallThenWrite`, which clears that storage and writes a slot of its own. CHARLIE is not entitled
/// to BOB's native deposit, so nothing is released and CHARLIE pays the full charge. The limit is
/// checked at the boundary: one unit below the charge, the call fails and changes nothing. At
/// exactly the charge, it succeeds and reports it as the storage deposit.
#[test_case(FixtureType::Solc   ; "solc")]
#[test_case(FixtureType::Resolc ; "resolc")]
fn unreleased_refund_counts_against_deposit_limit(fixture_type: FixtureType) {
	let (refunding_code, _) = compile_module_with_type("DepositDirect", fixture_type).unwrap();
	let (charging_code, _) = compile_module_with_type("CallThenWrite", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		for account in [&ALICE, &BOB, &CHARLIE] {
			let _ = <Test as Config>::Currency::set_balance(account, 100_000_000_000);
		}

		let Contract { addr: refunding_addr, account_id: refunding_account } =
			builder::bare_instantiate(Code::Upload(refunding_code)).build_and_unwrap_contract();
		let Contract { addr: charging_addr, .. } =
			builder::bare_instantiate(Code::Upload(charging_code)).build_and_unwrap_contract();

		assert_ok!(
			BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(BOB), refunding_addr)
				.data(DepositPrecompile::setVarsCall {}.abi_encode())
				.build()
				.result
		);
		let held = || {
			<<Test as Config>::Deposit as Deposit<Test>>::total_on_hold(
				HoldReason::StorageDepositReserve,
				&refunding_account,
			)
		};
		let held_before = held();

		let call = |deposit_limit| {
			BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(CHARLIE), charging_addr)
				.data(
					CallThenWrite::callThenWriteCall {
						target: refunding_addr.0.into(),
						data: DepositPrecompile::clearAllCall {}.abi_encode().into(),
						count: 1u32.try_into().unwrap(),
					}
					.abi_encode(),
				)
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit: WEIGHT_LIMIT,
					deposit_limit,
				})
				.build()
		};

		// The deposit `CallThenWrite` is charged for its slot, measured in a rolled back call.
		let charged = with_transaction(|| {
			let result = call(deposit_limit::<Test>());
			assert!(!result.result.unwrap().did_revert());
			let charged =
				AccountInfo::<Test>::load_contract(&charging_addr).unwrap().extra_deposit();
			TransactionOutcome::Rollback(Ok::<_, DispatchError>(charged))
		})
		.unwrap();
		assert!(charged > 0);

		// Roll back on error as the dispatch of an extrinsic does.
		let storage_root = sp_io::storage::root(StateVersion::V1);
		let tight = with_storage_layer(|| call(charged - 1).result);
		assert_eq!(tight.unwrap_err(), Error::<Test>::StorageDepositNotEnoughFunds.into());
		assert_eq!(sp_io::storage::root(StateVersion::V1), storage_root, "state changed");

		let charlie_before = Balances::free_balance(CHARLIE);
		let result = call(charged);
		assert!(!result.result.unwrap().did_revert());

		assert_eq!(held(), held_before, "nothing was released");
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(charged));
		assert_eq!(charlie_before - Balances::free_balance(CHARLIE), charged);
	});
}

/// A refund that is released only in part counts against the deposit limit.
///
/// ALICE instantiates `StorageSlots`, and ALICE and `Origin::Root` each write half of its slots.
/// Only the deposit of ALICE's slots is held above the base deposit. `CallThenWrite` then calls
/// `StorageSlots::clear` for all of them, a refund from a nested frame bounded by the deposit held
/// above the base deposit, and writes as many slots of its own, a charge on another contract.
/// The limit is checked at the boundary: one unit below the deposit that is paid, the call fails
/// and changes nothing. At exactly that deposit, it succeeds and the reported storage deposit and
/// maximum storage deposit equal it. `tx_fee` routes the deposits through the transaction fee
/// pool, as an Ethereum transaction does.
#[test_case(FixtureType::Solc  , false ; "solc balance")]
#[test_case(FixtureType::Solc  , true  ; "solc tx fee")]
#[test_case(FixtureType::Resolc, false ; "resolc balance")]
#[test_case(FixtureType::Resolc, true  ; "resolc tx fee")]
fn bounded_refund_counts_against_deposit_limit(fixture_type: FixtureType, tx_fee: bool) {
	let (charging_code, _) = compile_module_with_type("CallThenWrite", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let mut exec_config = ExecConfig::new_substrate_tx();
		if tx_fee {
			exec_config.collect_deposit_from_hold = Some(Default::default());
			<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(1_000_000));
		}
		let origin_funds = || {
			if tx_fee {
				<Test as Config>::FeeInfo::remaining_txfee()
			} else {
				Balances::free_balance(ALICE)
			}
		};

		let Contract { addr: refunding_addr, account_id: refunding_account } =
			instantiate_storage_slots(fixture_type, false);
		let Contract { addr: charging_addr, .. } =
			builder::bare_instantiate(Code::Upload(charging_code)).build_and_unwrap_contract();
		let held = || {
			<<Test as Config>::Deposit as Deposit<Test>>::total_on_hold(
				HoldReason::StorageDepositReserve,
				&refunding_account,
			)
		};

		let (slots, held_before, refundable) = write_slots_partly_held(refunding_addr, held);

		let call = |deposit_limit| {
			builder::bare_call(charging_addr)
				.data(clear_slots_then_write(refunding_addr, slots))
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit: WEIGHT_LIMIT,
					deposit_limit,
				})
				.exec_config(exec_config.clone())
				.build()
		};

		// The deposit `CallThenWrite` is charged for its slots, measured in a rolled back call.
		let charged = with_transaction(|| {
			let result = call(deposit_limit::<Test>());
			assert!(!result.result.unwrap().did_revert());
			let charged =
				AccountInfo::<Test>::load_contract(&charging_addr).unwrap().extra_deposit();
			TransactionOutcome::Rollback(Ok::<_, DispatchError>(charged))
		})
		.unwrap();
		assert!(charged > refundable);
		let paid = charged - refundable;

		// The requested refund would cover the charge within this limit, the released one does
		// not. Roll back on error as the dispatch of an extrinsic does.
		let storage_root = sp_io::storage::root(StateVersion::V1);
		let tight = with_storage_layer(|| call(paid - 1).result);
		assert_eq!(tight.unwrap_err(), Error::<Test>::StorageDepositNotEnoughFunds.into());
		assert_eq!(sp_io::storage::root(StateVersion::V1), storage_root, "state changed");

		let funds_before = origin_funds();
		let result = call(paid);
		assert!(!result.result.unwrap().did_revert());

		assert_eq!(held(), held_before - refundable, "the base deposit stays held");
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(paid));
		assert_eq!(result.max_storage_deposit, StorageDeposit::Charge(paid));
		assert_eq!(funds_before - origin_funds(), paid);
	});
}

/// A refund that is released only in part counts against the Ethereum gas limit.
///
/// The scenario of [`bounded_refund_counts_against_deposit_limit`] with an Ethereum gas limit
/// instead of a deposit limit. The gas consumed by the call includes the deposit that is paid,
/// not the requested refund. One unit of gas below it, the call fails with
/// `StorageDepositNotEnoughFunds`, reports the same gas consumed and changes nothing. At exactly
/// that gas, it succeeds and reports the deposit that is paid.
///
/// The low fee multiplier makes the deposit outweigh the weight in the gas consumed. Otherwise the
/// weight charged ahead of an operation and refunded after it would exceed the limit during
/// execution, before the deposits are settled.
#[test_case(FixtureType::Solc   ; "solc")]
#[test_case(FixtureType::Resolc ; "resolc")]
fn bounded_refund_counts_against_eth_gas_limit(fixture_type: FixtureType) {
	let (charging_code, _) = compile_module_with_type("CallThenWrite", fixture_type).unwrap();

	ExtBuilder::default()
		.with_next_fee_multiplier(FixedU128::from_rational(1, 1_000_000_000))
		.build()
		.execute_with(|| {
			let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

			let Contract { addr: refunding_addr, account_id: refunding_account } =
				instantiate_storage_slots(fixture_type, false);
			let Contract { addr: charging_addr, .. } =
				builder::bare_instantiate(Code::Upload(charging_code)).build_and_unwrap_contract();
			let held = || {
				<<Test as Config>::Deposit as Deposit<Test>>::total_on_hold(
					HoldReason::StorageDepositReserve,
					&refunding_account,
				)
			};

			let (slots, held_before, refundable) = write_slots_partly_held(refunding_addr, held);

			let call = |eth_gas_limit| {
				builder::bare_call(charging_addr)
					.data(clear_slots_then_write(refunding_addr, slots))
					.transaction_limits(TransactionLimits::EthereumGas {
						eth_gas_limit,
						weight_limit: WEIGHT_LIMIT,
						eth_tx_info: EthTxInfo::new(0, Default::default()),
						authorization_deposit: Default::default(),
					})
					.build()
			};

			// The gas consumed and the deposit `CallThenWrite` is charged for its slots, measured
			// in a rolled back call.
			let (gas_consumed, charged) = with_transaction(|| {
				let result = call(u64::MAX.into());
				assert!(!result.result.unwrap().did_revert());
				let charged =
					AccountInfo::<Test>::load_contract(&charging_addr).unwrap().extra_deposit();
				TransactionOutcome::Rollback(Ok::<_, DispatchError>((result.gas_consumed, charged)))
			})
			.unwrap();
			assert!(charged > refundable);
			let paid = charged - refundable;

			// Roll back on error as the dispatch of an extrinsic does.
			let storage_root = sp_io::storage::root(StateVersion::V1);
			let tight = with_storage_layer(|| {
				let result = call(gas_consumed - 1);
				assert_eq!(result.gas_consumed, gas_consumed);
				result.result
			});
			assert_eq!(tight.unwrap_err(), Error::<Test>::StorageDepositNotEnoughFunds.into());
			assert_eq!(sp_io::storage::root(StateVersion::V1), storage_root, "state changed");

			let balance_before = Balances::free_balance(ALICE);
			let result = call(gas_consumed);
			assert!(!result.result.unwrap().did_revert());

			assert_eq!(result.gas_consumed, gas_consumed);
			assert_eq!(held(), held_before - refundable, "the base deposit stays held");
			assert_eq!(result.storage_deposit, StorageDeposit::Charge(paid));
			assert_eq!(balance_before - Balances::free_balance(ALICE), paid);
		});
}

/// A caller is charged all the weight of a callee that fails.
///
/// `Multicall3` clears the slots of `StorageSlots` in one call each and then makes a call that
/// fails, so it reverts. ALICE calls it directly to measure the weight and gas it consumes. An
/// outer `Caller` then calls a second `Caller` with a quarter of that gas, and the second
/// `Caller` calls `Multicall3` with the same gas limit. The second `Caller` fails, and the
/// transaction consumes at least the weight and the gas of the direct call.
///
/// The second `Caller` passes a gas limit instead of `u64::MAX`, because a PolkaVM call with a
/// gas of `u64::MAX` sets the weight limit of its callee to the weight its share of the caller's
/// gas pays for.
#[test_case(FixtureType::Solc  , FixtureType::Solc   ; "solc callers, solc callees")]
#[test_case(FixtureType::Solc  , FixtureType::Resolc ; "solc callers, resolc callees")]
#[test_case(FixtureType::Resolc, FixtureType::Solc   ; "resolc callers, solc callees")]
#[test_case(FixtureType::Resolc, FixtureType::Resolc ; "resolc callers, resolc callees")]
fn failed_callee_weight_paid_by_refunds_is_charged_to_caller(
	caller_type: FixtureType,
	callee_type: FixtureType,
) {
	const SLOTS: u32 = 64;
	let (caller_code, _) = compile_module_with_type("Caller", caller_type).unwrap();
	let (multicall_code, _) = compile_module_with_type("Multicall3", callee_type).unwrap();

	ExtBuilder::default()
		.with_next_fee_multiplier(FixedU128::from_rational(1, 1_000_000_000))
		.build()
		.execute_with(|| {
			let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

			let slots_addr = instantiate_storage_slots(callee_type, false).addr;
			let [multicall_addr, forwarder_addr, outer_addr] =
				[(multicall_code, 0), (caller_code.clone(), 0), (caller_code, 1)].map(
					|(code, salt)| {
						builder::bare_instantiate(Code::Upload(code))
							.salt(Some([salt; 32]))
							.build_and_unwrap_contract()
							.addr
					},
				);

			let write = StorageSlots::writeCall { from: U256::from(0), to: U256::from(SLOTS) };
			let result = builder::bare_call(slots_addr)
				.data(write.abi_encode())
				.build_and_unwrap_result();
			assert!(!result.did_revert());

			let mut calls: Vec<_> = (0..SLOTS)
				.map(|slot| Multicall3::Call3 {
					target: slots_addr.0.into(),
					allowFailure: false,
					callData: StorageSlots::clearCall {
						from: U256::from(slot),
						to: U256::from(slot + 1),
					}
					.abi_encode()
					.into(),
				})
				.collect();
			// `StorageSlots` has no fallback function, so a call without data fails.
			calls.push(Multicall3::Call3 {
				target: slots_addr.0.into(),
				allowFailure: false,
				callData: Default::default(),
			});
			let clear_then_fail = Multicall3::aggregate3Call { calls }.abi_encode();

			let call = |addr: H160, data: Vec<u8>| {
				builder::bare_call(addr)
					.data(data)
					.transaction_limits(TransactionLimits::EthereumGas {
						eth_gas_limit: u64::MAX.into(),
						weight_limit: WEIGHT_LIMIT,
						eth_tx_info: EthTxInfo::new(0, Default::default()),
						authorization_deposit: Default::default(),
					})
					.build()
			};

			let direct = call(multicall_addr, clear_then_fail.clone());
			assert!(direct.result.unwrap().did_revert());

			let gas = u64::try_from(direct.gas_consumed / 4).unwrap();
			let forward = |callee: H160, data: Vec<u8>| {
				Caller::normalCall {
					_callee: callee.0.into(),
					_value: 0,
					_data: data.into(),
					_gas: gas,
				}
				.abi_encode()
			};
			let forwarded =
				call(outer_addr, forward(forwarder_addr, forward(multicall_addr, clear_then_fail)));
			let output = forwarded.result.unwrap();
			assert!(!output.did_revert());
			let returned = Caller::normalCall::abi_decode_returns(&output.data).unwrap();
			assert!(!returned.success, "the second `Caller` runs out of gas");
			assert!(returned.output.is_empty());

			assert!(
				forwarded.weight_consumed.all_gte(direct.weight_consumed),
				"charged {:?} for a callee that consumes {:?}",
				forwarded.weight_consumed,
				direct.weight_consumed,
			);
			assert!(forwarded.gas_consumed >= direct.gas_consumed);
		});
}

/// The storage deposit `contract` holds under `StorageDepositReserve`, native and PGAS.
fn held_deposit(contract: &<Test as frame_system::Config>::AccountId) -> BalanceOf<Test> {
	<<Test as Config>::Deposit as Deposit<Test>>::total_on_hold(
		HoldReason::StorageDepositReserve,
		contract,
	)
}

/// Instantiates `StorageSlots` and `CallThenWrite` for a clear-then-terminate scenario, paid by
/// ALICE.
///
/// With `unheld_slots`, ALICE and `Origin::Root` each write half of the slots of `StorageSlots`
/// (see [`write_slots_partly_held`]), so the deposit recorded for the slots exceeds the deposit
/// held. Otherwise ALICE writes all of them, enough for their deposit to exceed the base deposit.
/// A second `StorageSlots` instance keeps the code alive, so that the termination does not refund
/// the code deposit to ALICE. Returns the `StorageSlots` that is terminated, the address of
/// `CallThenWrite` and the number of slots written.
fn setup_cleared_then_terminated(
	fixture_type: FixtureType,
	unheld_slots: bool,
) -> (Contract<Test>, H160, BalanceOf<Test>) {
	let (code, _) = compile_module_with_type("StorageSlots", fixture_type).unwrap();
	let (charging_code, _) = compile_module_with_type("CallThenWrite", fixture_type).unwrap();

	let terminating = instantiate_storage_slots(fixture_type, false);
	let Contract { addr: second_addr, .. } = builder::bare_instantiate(Code::Upload(code))
		.salt(Some([1u8; 32]))
		.build_and_unwrap_contract();
	assert_eq!(
		AccountInfo::<Test>::load_contract(&second_addr).unwrap().code_hash,
		AccountInfo::<Test>::load_contract(&terminating.addr).unwrap().code_hash,
	);
	let Contract { addr: charging_addr, .. } =
		builder::bare_instantiate(Code::Upload(charging_code)).build_and_unwrap_contract();

	let slots = if unheld_slots {
		let (slots, ..) =
			write_slots_partly_held(terminating.addr, || held_deposit(&terminating.account_id));
		slots
	} else {
		let write = |from: BalanceOf<Test>, to: BalanceOf<Test>| {
			let data =
				StorageSlots::writeCall { from: U256::from(from), to: U256::from(to) }.abi_encode();
			let result = builder::bare_call(terminating.addr).data(data).build_and_unwrap_result();
			assert!(!result.did_revert());
		};
		write(0, 1);
		let info = AccountInfo::<Test>::load_contract(&terminating.addr).unwrap();
		let slots = 2 * (info.storage_base_deposit() / info.extra_deposit() + 1);
		write(1, slots);
		let info = AccountInfo::<Test>::load_contract(&terminating.addr).unwrap();
		assert_eq!(held_deposit(&terminating.account_id), info.total_deposit(), "all held");
		slots
	};
	(terminating, charging_addr, slots)
}

/// Call data for `CallThenWrite` that makes the `StorageSlots` at `target` clear its first `slots`
/// slots and terminate, with BOB as the beneficiary, and then writes `2 * slots` slots of
/// `CallThenWrite`.
///
/// BOB receives the balance of the terminated contract, so that ALICE's balance only changes by
/// the deposit.
fn clear_and_terminate_then_write(target: H160, slots: BalanceOf<Test>) -> Vec<u8> {
	let clear_and_terminate = StorageSlots::clearAndTerminateCall {
		from: U256::from(0),
		to: U256::from(slots),
		beneficiary: BOB_ADDR.0.into(),
	};
	call_then_write(target, clear_and_terminate.abi_encode(), 2 * slots)
}

/// A contract that clears storage and then terminates counts the deposit released by the
/// termination against the deposit limit.
///
/// `CallThenWrite` calls `StorageSlots::clearAndTerminate`, which clears all slots and terminates
/// the contract, and then writes slots of its own. The termination releases the whole hold, and
/// the refund recorded for clearing the slots is dropped. The deposit consumed at the end is the
/// charge for the slots of `CallThenWrite` minus the hold. During execution it peaks at the charge
/// minus the recorded refund.
///
/// With `unheld_slots`, half of the slots were written by `Origin::Root` and are not held, so the
/// recorded refund exceeds the hold and the deposit consumed at the end is the binding one: one
/// unit below it, the call fails with `StorageDepositNotEnoughFunds` after the refunds are paid
/// and changes nothing. Otherwise ALICE pays all slots in PGAS. The termination releases the whole
/// PGAS hold, burning all but `PGasRefundPercent` of it, and that release is what counts against
/// the limit. The peak during execution is the binding one: one unit below it, the call fails
/// during execution and changes nothing. At exactly the binding deposit, the call succeeds and
/// reports the deposit consumed at the end as the storage deposit and the binding one as the
/// maximum storage deposit.
#[test_case(FixtureType::Solc  , true  ; "solc unheld slots")]
#[test_case(FixtureType::Solc  , false ; "solc pgas")]
#[test_case(FixtureType::Resolc, true  ; "resolc unheld slots")]
#[test_case(FixtureType::Resolc, false ; "resolc pgas")]
#[ignore = "contracts from earlier transactions cannot be terminated, see #13689"]
fn cleared_then_terminated_counts_against_deposit_limit(
	fixture_type: FixtureType,
	unheld_slots: bool,
) {
	let pgas_balances = if unheld_slots { vec![] } else { vec![(ALICE, 100_000_000_000)] };

	ExtBuilder::default()
		.with_pgas_balances(pgas_balances)
		.build()
		.execute_with(|| {
			for account in [&ALICE, &BOB] {
				let _ = <Test as Config>::Currency::set_balance(account, 100_000_000_000);
			}
			let alice_balance = || {
				if unheld_slots {
					Balances::free_balance(ALICE)
				} else {
					Assets::balance(PGAS_ASSET_ID, ALICE)
				}
			};

			let (
				Contract { addr: terminating_addr, account_id: terminating_account },
				charging,
				slots,
			) = setup_cleared_then_terminated(fixture_type, unheld_slots);
			let recorded =
				AccountInfo::<Test>::load_contract(&terminating_addr).unwrap().extra_deposit();
			let held_before = held_deposit(&terminating_account);
			assert_eq!(recorded > held_before, unheld_slots);

			let call = |deposit_limit| {
				builder::bare_call(charging)
					.data(clear_and_terminate_then_write(terminating_addr, slots))
					.transaction_limits(TransactionLimits::WeightAndDeposit {
						weight_limit: WEIGHT_LIMIT,
						deposit_limit,
					})
					.build()
			};

			// The deposit `CallThenWrite` is charged for its slots, measured in a rolled back call.
			let charged = with_transaction(|| {
				let result = call(deposit_limit::<Test>());
				assert!(!result.result.unwrap().did_revert());
				let charged =
					AccountInfo::<Test>::load_contract(&charging).unwrap().extra_deposit();
				TransactionOutcome::Rollback(Ok::<_, DispatchError>(charged))
			})
			.unwrap();
			assert!(charged > recorded && charged > held_before);
			let paid = charged - held_before;
			let (limit, error) = if unheld_slots {
				(paid, Error::<Test>::StorageDepositNotEnoughFunds)
			} else {
				(charged - recorded, Error::<Test>::StorageDepositLimitExhausted)
			};

			// Roll back on error as the dispatch of an extrinsic does.
			let storage_root = sp_io::storage::root(StateVersion::V1);
			let tight = with_storage_layer(|| call(limit - 1).result);
			assert_eq!(tight.unwrap_err(), error.into());
			assert_eq!(sp_io::storage::root(StateVersion::V1), storage_root, "state changed");

			let balance_before = alice_balance();
			let result = call(limit);
			assert!(!result.result.unwrap().did_revert());

			assert!(AccountInfo::<Test>::load_contract(&terminating_addr).is_none(), "terminated");
			assert_eq!(held_deposit(&terminating_account), 0, "the whole hold is released");
			assert_eq!(result.storage_deposit, StorageDeposit::Charge(paid));
			assert_eq!(result.max_storage_deposit, StorageDeposit::Charge(limit));
			let credited = if unheld_slots {
				held_before
			} else {
				PGasRefundPercent::get().mul_floor(held_before)
			};
			assert_eq!(alice_balance() + charged, balance_before + credited);
		});
}

/// A contract that clears storage and then terminates counts the deposit released by the
/// termination against the Ethereum gas limit.
///
/// The `unheld_slots` scenario of [`cleared_then_terminated_counts_against_deposit_limit`] with an
/// Ethereum gas limit instead of a deposit limit. The gas consumed by the call includes the charge
/// minus the hold, not the dropped refund. One unit of gas below it, the call fails with
/// `StorageDepositNotEnoughFunds`, reports the same gas consumed and changes nothing. At exactly
/// that gas, it succeeds and reports the deposit that is paid.
///
/// The low fee multiplier makes the deposit outweigh the weight in the gas consumed, as in
/// [`bounded_refund_counts_against_eth_gas_limit`].
#[test_case(FixtureType::Solc   ; "solc")]
#[test_case(FixtureType::Resolc ; "resolc")]
#[ignore = "contracts from earlier transactions cannot be terminated, see #13689"]
fn cleared_then_terminated_counts_against_eth_gas_limit(fixture_type: FixtureType) {
	ExtBuilder::default()
		.with_next_fee_multiplier(FixedU128::from_rational(1, 1_000_000_000))
		.build()
		.execute_with(|| {
			for account in [&ALICE, &BOB] {
				let _ = <Test as Config>::Currency::set_balance(account, 100_000_000_000);
			}

			let (
				Contract { addr: terminating_addr, account_id: terminating_account },
				charging,
				slots,
			) = setup_cleared_then_terminated(fixture_type, true);
			let held_before = held_deposit(&terminating_account);

			let call = |eth_gas_limit| {
				builder::bare_call(charging)
					.data(clear_and_terminate_then_write(terminating_addr, slots))
					.transaction_limits(TransactionLimits::EthereumGas {
						eth_gas_limit,
						weight_limit: WEIGHT_LIMIT,
						eth_tx_info: EthTxInfo::new(0, Default::default()),
						authorization_deposit: Default::default(),
					})
					.build()
			};

			// The gas consumed and the deposit `CallThenWrite` is charged for its slots, measured
			// in a rolled back call.
			let (gas_consumed, charged) = with_transaction(|| {
				let result = call(u64::MAX.into());
				assert!(!result.result.unwrap().did_revert());
				let charged =
					AccountInfo::<Test>::load_contract(&charging).unwrap().extra_deposit();
				TransactionOutcome::Rollback(Ok::<_, DispatchError>((result.gas_consumed, charged)))
			})
			.unwrap();
			assert!(charged > held_before);
			let paid = charged - held_before;

			// Roll back on error as the dispatch of an extrinsic does.
			let storage_root = sp_io::storage::root(StateVersion::V1);
			let tight = with_storage_layer(|| {
				let result = call(gas_consumed - 1);
				assert_eq!(result.gas_consumed, gas_consumed);
				result.result
			});
			assert_eq!(tight.unwrap_err(), Error::<Test>::StorageDepositNotEnoughFunds.into());
			assert_eq!(sp_io::storage::root(StateVersion::V1), storage_root, "state changed");

			let balance_before = Balances::free_balance(ALICE);
			let result = call(gas_consumed);
			assert!(!result.result.unwrap().did_revert());

			assert_eq!(result.gas_consumed, gas_consumed);
			assert!(AccountInfo::<Test>::load_contract(&terminating_addr).is_none(), "terminated");
			assert_eq!(result.storage_deposit, StorageDeposit::Charge(paid));
			assert_eq!(Balances::free_balance(ALICE) + paid, balance_before);
		});
}

/// A contract instantiated by `Origin::Root` on an older runtime keeps back its recorded base
/// deposit from the refunds.
///
/// Such a contract records a base deposit that is not held. The setup writes one into the contract
/// info of a contract instantiated by `Origin::Root`. ALICE then writes slots whose deposit exceeds
/// that base deposit and clears all of them. The refund is bounded by the deposit held above the
/// recorded base deposit, so that amount of ALICE's deposit stays on hold.
#[test_case(FixtureType::Solc   ; "solc")]
#[test_case(FixtureType::Resolc ; "resolc")]
fn unheld_base_deposit_is_kept_back_from_refunds(fixture_type: FixtureType) {
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		let Contract { addr, account_id } = instantiate_storage_slots(fixture_type, true);
		let call = |data: Vec<u8>| {
			let result = builder::bare_call(addr).data(data).build();
			assert!(!result.result.as_ref().unwrap().did_revert());
			result
		};
		let write = |to: u32| StorageSlots::writeCall { from: U256::from(0), to: U256::from(to) };

		// Write one slot to learn the deposit of a slot, then record a base deposit of three slots.
		call(write(1).abi_encode());
		let mut info = AccountInfo::<Test>::load_contract(&addr).unwrap();
		let slot_deposit = info.extra_deposit();
		assert_eq!(info.storage_base_deposit(), 0);
		info.storage_base_deposit = 3 * slot_deposit;
		AccountInfo::<Test>::insert_contract(&addr, info);

		call(write(6).abi_encode());
		assert_eq!(held_deposit(&account_id), 6 * slot_deposit, "the base deposit is not held");

		let balance_before = Balances::free_balance(ALICE);
		let clear = StorageSlots::clearCall { from: U256::from(0), to: U256::from(6) };
		let result = call(clear.abi_encode());

		assert_eq!(result.storage_deposit, StorageDeposit::Refund(3 * slot_deposit));
		assert_eq!(held_deposit(&account_id), 3 * slot_deposit, "the base deposit is kept back");
		assert_eq!(Balances::free_balance(ALICE), balance_before + 3 * slot_deposit);
		let info = AccountInfo::<Test>::load_contract(&addr).unwrap();
		assert_eq!(info.storage_items, 0);
		assert_eq!(info.extra_deposit(), 0);
	});
}

/// Direct same-contract reentry (X -> X): a write, a self-reenter, then another write
/// must not double-count the pre-reentry write in the persisted `ContractInfo`. The
/// reentrant run must match a non-reentrant baseline exactly (both persisted accounting
/// and the net deposit charged to the origin). Regression repro for contract-issues#213.
#[test_case(FixtureType::Solc   ; "solc")]
#[test_case(FixtureType::Resolc ; "resolc")]
fn same_contract_reentry_does_not_double_count_storage(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("ReentryStorage", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		// Baseline: two writes, no reentry.
		let Contract { addr: baseline_addr, .. } =
			builder::bare_instantiate(Code::Upload(code.clone()))
				.salt(Some([1; 32]))
				.build_and_unwrap_contract();
		let baseline = builder::bare_call(baseline_addr)
			.data(ReentryStorage::writeTwiceCall {}.abi_encode())
			.build();
		let baseline_info = AccountInfo::<Test>::load_contract(&baseline_addr).unwrap();

		// Reentrant: write, reenter self (an empty frame), write. Same end state.
		let Contract { addr: reentrant_addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.salt(Some([2; 32]))
			.build_and_unwrap_contract();
		let reentrant = builder::bare_call(reentrant_addr)
			.data(ReentryStorage::writeReenterWriteCall {}.abi_encode())
			.build();
		let reentrant_info = AccountInfo::<Test>::load_contract(&reentrant_addr).unwrap();

		assert!(baseline.result.is_ok(), "baseline call failed: {:?}", baseline.result);
		assert!(reentrant.result.is_ok(), "reentrant call failed: {:?}", reentrant.result);

		// Without the bank-pending-changes fix the pre-reentry write is applied to the
		// persisted ContractInfo twice, inflating every storage field and over-charging
		// the origin. Assert the full set so a partial regression still fails.
		assert_eq!(
			reentrant_info.storage_items, baseline_info.storage_items,
			"storage_items inflated by double-applied pending diff under same-contract reentry",
		);
		assert_eq!(
			reentrant_info.storage_bytes, baseline_info.storage_bytes,
			"storage_bytes inflated under same-contract reentry",
		);
		assert_eq!(
			reentrant_info.storage_item_deposit, baseline_info.storage_item_deposit,
			"storage_item_deposit inflated under same-contract reentry",
		);
		assert_eq!(
			reentrant_info.storage_byte_deposit, baseline_info.storage_byte_deposit,
			"storage_byte_deposit inflated under same-contract reentry",
		);
		assert_eq!(
			reentrant.storage_deposit, baseline.storage_deposit,
			"net storage deposit charged to origin inflated under same-contract reentry",
		);
	});
}

/// Transitive same-contract reentry (X -> Y -> X): the invalidation matcher keys on
/// `account_id`, so an ancestor reentered through an intermediary is affected too. Full
/// solc/resolc matrix over (`ReentryStorage`, `ReentryProxy`) -> 4 cases. As above, the
/// reentrant run must match a non-reentrant baseline exactly.
#[test_case(FixtureType::Solc  , FixtureType::Solc   ; "solc storage, solc proxy")]
#[test_case(FixtureType::Solc  , FixtureType::Resolc ; "solc storage, resolc proxy")]
#[test_case(FixtureType::Resolc, FixtureType::Solc   ; "resolc storage, solc proxy")]
#[test_case(FixtureType::Resolc, FixtureType::Resolc ; "resolc storage, resolc proxy")]
fn transitive_reentry_does_not_double_count_storage(
	storage_type: FixtureType,
	proxy_type: FixtureType,
) {
	let (storage_code, _) = compile_module_with_type("ReentryStorage", storage_type).unwrap();
	let (proxy_code, _) = compile_module_with_type("ReentryProxy", proxy_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		let Contract { addr: proxy_addr, .. } = builder::bare_instantiate(Code::Upload(proxy_code))
			.salt(Some([3; 32]))
			.build_and_unwrap_contract();

		// Baseline: two writes, no reentry.
		let Contract { addr: baseline_addr, .. } =
			builder::bare_instantiate(Code::Upload(storage_code.clone()))
				.salt(Some([1; 32]))
				.build_and_unwrap_contract();
		let baseline = builder::bare_call(baseline_addr)
			.data(ReentryStorage::writeTwiceCall {}.abi_encode())
			.build();
		let baseline_info = AccountInfo::<Test>::load_contract(&baseline_addr).unwrap();

		// Reentrant: write, reenter self via the proxy (X -> Y -> X), write.
		let Contract { addr: reentrant_addr, .. } =
			builder::bare_instantiate(Code::Upload(storage_code))
				.salt(Some([2; 32]))
				.build_and_unwrap_contract();
		let reentrant = builder::bare_call(reentrant_addr)
			.data(
				ReentryStorage::writeReenterWriteViaCall { proxy: proxy_addr.0.into() }
					.abi_encode(),
			)
			.build();
		let reentrant_info = AccountInfo::<Test>::load_contract(&reentrant_addr).unwrap();

		assert!(baseline.result.is_ok(), "baseline call failed: {:?}", baseline.result);
		assert!(reentrant.result.is_ok(), "reentrant call failed: {:?}", reentrant.result);

		assert_eq!(
			reentrant_info.storage_items, baseline_info.storage_items,
			"storage_items inflated by double-applied diff under transitive reentry",
		);
		assert_eq!(
			reentrant_info.storage_bytes, baseline_info.storage_bytes,
			"storage_bytes inflated under transitive reentry",
		);
		assert_eq!(
			reentrant_info.storage_item_deposit, baseline_info.storage_item_deposit,
			"storage_item_deposit inflated under transitive reentry",
		);
		assert_eq!(
			reentrant_info.storage_byte_deposit, baseline_info.storage_byte_deposit,
			"storage_byte_deposit inflated under transitive reentry",
		);
		assert_eq!(
			reentrant.storage_deposit, baseline.storage_deposit,
			"net storage deposit charged to origin inflated under transitive reentry",
		);
	});
}

/// A dry-run from an unfunded account should still report the `max_storage_deposit`
/// that a successful run would need, so that the caller can size the allowance
/// required to cover the storage deposit before submitting the real transaction.
#[test_case(FixtureType::Solc   , "DepositPrecompile" ; "solc precompiles")]
#[test_case(FixtureType::Resolc , "DepositPrecompile" ; "resolc precompiles")]
#[test_case(FixtureType::Solc   , "DepositDirect" ; "solc direct")]
#[test_case(FixtureType::Resolc , "DepositDirect" ; "resolc direct")]
fn max_storage_deposit_reported_for_unfunded_dry_run(
	fixture_type: FixtureType,
	fixture_name: &str,
) {
	let (code, _) = compile_module_with_type(fixture_name, fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// Wrap each call in a rolled-back storage layer so state doesn't leak
		// between them. Mirrors how a runtime API dispatches the dry-run.
		let run_in_rollback = |build: &dyn Fn() -> _| {
			with_transaction(|| {
				TransactionOutcome::Rollback(Ok::<_, sp_runtime::DispatchError>(build()))
			})
			.unwrap()
		};

		// Reference run from a funded account.
		let funded = run_in_rollback(&|| {
			builder::bare_call(caller_addr)
				.data(DepositPrecompile::setAndClearCall {}.abi_encode())
				.build()
		});
		assert!(funded.result.is_ok(), "reference run must succeed, got {:?}", funded.result);
		assert!(
			funded.max_storage_deposit.charge_or_zero() > 0,
			"expected the funded reference run to require some storage deposit, got {:?}",
			funded.max_storage_deposit,
		);

		// Same call from CHARLIE, who has no balance. Collecting the deposit fails because
		// CHARLIE cannot fund it, but the reported `max_storage_deposit` must still match the
		// funded run so the caller can size the allowance needed to cover the deposit.
		let unfunded = run_in_rollback(&|| {
			dry_run_call::<Test>(CallInputPayload {
				origin: CHARLIE,
				dest: caller_addr,
				value: 0,
				gas_limit: None,
				storage_deposit_limit: None,
				input_data: DepositPrecompile::setAndClearCall {}.abi_encode(),
			})
			.contract_result
		});

		assert_eq!(
			unfunded.result.unwrap_err(),
			Error::<Test>::StorageDepositNotEnoughFunds.into()
		);
		assert_eq!(unfunded.max_storage_deposit, funded.max_storage_deposit);
	});
}

#[test]
fn substrate_metering_initialization_works() {
	let gas_scale = <Test as Config>::GasScale::get().into();

	let tests = vec![
		(
			5_000_000_000u128,
			1_000_000_000,
			2_000,
			Some((2999999500u128, 1499999750, 11107, 599999900)),
		),
		(6_000_000_000, 1_000_000_000, 2_000, Some((3999999500, 1999999750, 13728, 799999900))),
		(6_000_000_000, 1_000_000_000, 10_000, Some((2185302235, 1999999750, 5728, 437060447))),
		(2_000_000_000, 1_000_000_000, 2_000, None),
		(4_000_000_000, 100_000_000, 2_000, Some((3237060047, 1899999750, 8485, 647412009))),
		(5_000_000_000, 1_000_000_000, 8_000, Some((1948241688, 1499999750, 5107, 389648337))),
		(10_000_000_000, 1_000_000_000, 8_000, Some((6948241688, 3999999750, 18214, 1389648337))),
		(3_052_000_000, 1_000_000_000, 8_000, Some((241688, 525999750, 0, 48337))),
		(3_051_000_000, 1_000_000_000, 8_000, None),
	];

	for (eth_gas_limit, extra_ref_time, extra_proof, remaining) in tests {
		ExtBuilder::default()
			.with_next_fee_multiplier(FixedU128::from_rational(1, 5))
			.build()
			.execute_with(|| {
				let eth_tx_info =
					EthTxInfo::<Test>::new(100, Weight::from_parts(extra_ref_time, extra_proof));
				let transaction_meter =
					TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
						eth_gas_limit: eth_gas_limit.div_ceil(gas_scale),
						weight_limit: Weight::MAX,
						eth_tx_info,
						authorization_deposit: Default::default(),
					});

				if let Some((gas_left, ref_time_left, proof_size_left, deposit_left)) = remaining {
					let transaction_meter = transaction_meter.unwrap();
					assert_eq!(
						gas_left.div_ceil(gas_scale),
						transaction_meter.eth_gas_left().unwrap()
					);
					assert_eq!(
						Weight::from_parts(ref_time_left, proof_size_left),
						transaction_meter.weight_left().unwrap()
					);
					assert_eq!(deposit_left, transaction_meter.deposit_left().unwrap());
				} else {
					assert!(transaction_meter.is_err());
				}
			});
	}

	let tests = vec![
		((1_000_000_000, 2_000), (1_000_000_000, 2_000)),
		((2_000_000_000, 2_000), (1_499_999_750, 2_000)),
		((2_000_000_000, 20_000), (1_499_999_750, 11_107)),
		((1_000_000_000, 20_000), (1_000_000_000, 11_107)),
	];

	for ((ref_time_limit, proof_size_limit), (ref_time_left, proof_size_left)) in tests {
		ExtBuilder::default()
			.with_next_fee_multiplier(FixedU128::from_rational(1, 5))
			.build()
			.execute_with(|| {
				let eth_tx_info =
					EthTxInfo::<Test>::new(100, Weight::from_parts(1_000_000_000, 2_000));
				let transaction_meter =
					TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
						eth_gas_limit: 5_000_000_000 / gas_scale,
						weight_limit: Weight::from_parts(ref_time_limit, proof_size_limit),
						eth_tx_info,
						authorization_deposit: Default::default(),
					})
					.unwrap();

				assert_eq!(
					Weight::from_parts(ref_time_left, proof_size_left),
					transaction_meter.weight_left().unwrap()
				);
			});
	}
}

#[test]
fn substrate_metering_charges_works() {
	use Charge::{D, W};

	let gas_scale = <Test as Config>::GasScale::get().into();
	let tests = vec![
		(
			(5_000_000_000u128, 1_000_000_000, 2_000),
			vec![(
				W(1000, 100),
				Some((2999997500u128, 1499998750, 11007, 599999500, 2000002500u128)),
			)],
		),
		(
			(5_000_000_000, 1_000_000_000, 2_000),
			vec![(W(1000, 300), Some((2999997500, 1499998750, 10807, 599999500, 2000002500)))],
		),
		(
			(5_000_000_000, 1_000_000_000, 2_000),
			vec![(W(1300000000, 10000), Some((399999500, 199999750, 1107, 79999900, 4600000500)))],
		),
		(
			(5_000_000_000, 1_000_000_000, 2_000),
			vec![(W(1400000000, 10000), Some((199999500, 99999750, 1107, 39999900, 4800000500)))],
		),
		(
			(5_000_000_000, 1_000_000_000, 2_000),
			vec![(W(1400000000, 11000), Some((40893055, 99999750, 107, 8178611, 4959106945)))],
		),
		((5_000_000_000, 1_000_000_000, 2_000), vec![(W(1400000000, 12000), None)]),
		((5_000_000_000, 1_000_000_000, 2_000), vec![(W(1500000000, 11000), None)]),
		(
			(5_000_000_000, 1_000_000_000, 2_000),
			vec![(D(1000), Some((2999994500, 1499997250, 11107, 599998900, 2000005500)))],
		),
		(
			(5_000_000_000, 1_000_000_000, 2_000),
			vec![(D(500000000), Some((499999500, 249999750, 4553, 99999900, 4500000500)))],
		),
		((5_000_000_000, 1_000_000_000, 2_000), vec![(D(600000000), None)]),
		(
			(5_000_000_000, 1_000_000_000, 2_000),
			vec![
				(D(-100000), Some((3000499500, 1500249750, 11108, 600099900, 1999500500))),
				(D(-1000000000), Some((8000499500, 4000249750, 24215, 1600099900, 0))),
			],
		),
		(
			(5_000_000_000, 1_000_000_000, 2_000),
			vec![
				(D(-200000), Some((3000999500, 1500499750, 11109, 600199900, 1999000500))),
				(D(50000), Some((3000749500, 1500374750, 11109, 600149900, 1999250500))),
				(D(100000), Some((3000249500, 1500124750, 11107, 600049900, 1999750500))),
			],
		),
		(
			(5_000_000_000, 1_000_000_000, 2_000),
			vec![
				(W(1000, 300), Some((2999997500, 1499998750, 10807, 599999500, 2000002500))),
				(D(1000), Some((2999992500, 1499996250, 10807, 599998500, 2000007500))),
				(W(100000, 300), Some((2999792500, 1499896250, 10507, 599958500, 2000207500))),
				(D(-10000), Some((2999842500, 1499921250, 10507, 599968500, 2000157500))),
				(W(500000, 900), Some((2998842500, 1499421250, 9607, 599768500, 2001157500))),
				(W(0, 10000), None),
			],
		),
	];

	for (input, charges) in tests {
		let (eth_gas_limit, extra_ref_time, extra_proof) = input;
		ExtBuilder::default()
			.with_next_fee_multiplier(FixedU128::from_rational(1, 5))
			.build()
			.execute_with(|| {
				let eth_tx_info =
					EthTxInfo::<Test>::new(100, Weight::from_parts(extra_ref_time, extra_proof));
				let mut transaction_meter =
					TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
						eth_gas_limit: eth_gas_limit.div_ceil(gas_scale),
						weight_limit: Weight::MAX,
						eth_tx_info,
						authorization_deposit: Default::default(),
					})
					.unwrap();

				for (charge, remaining) in charges {
					let is_ok = match charge {
						W(ref_time_charge, proof_size_charge) => transaction_meter
							.charge_weight_token(TestToken(ref_time_charge, proof_size_charge))
							.is_ok(),
						D(deposit_charge) => transaction_meter
							.charge_deposit(
								&(if deposit_charge >= 0 {
									StorageDeposit::Charge(deposit_charge as u128)
								} else {
									StorageDeposit::Refund(-deposit_charge as u128)
								}),
							)
							.is_ok(),
					};

					if let Some((
						gas_left,
						ref_time_left,
						proof_size_left,
						deposit_left,
						gas_consumed,
					)) = remaining
					{
						assert!(is_ok);
						assert_eq!(
							gas_left.div_ceil(gas_scale),
							transaction_meter.eth_gas_left().unwrap()
						);
						assert_eq!(
							Weight::from_parts(ref_time_left, proof_size_left),
							transaction_meter.weight_left().unwrap()
						);
						assert_eq!(deposit_left, transaction_meter.deposit_left().unwrap());
						assert_eq!(
							gas_consumed.div_ceil(gas_scale),
							transaction_meter.total_consumed_gas()
						);
					} else {
						assert!(!is_ok);
					}
				}
			});
	}
}

/// Gas amounts in this module are `GasScale` times Ethereum gas, the unit the meter computes in.
mod nesting {
	use super::*;
	use crate::{FrameMeter, metering::math::ethereum_execution};
	use sp_runtime::DispatchError;
	use test_case::test_case;

	/// Creates a frame meter under `eip_150_rule`, nested below a first frame for `Rule::Apply`.
	fn new_frame_meter(
		transaction_meter: &TransactionMeter<Test>,
		call_resources: &CallResources<Test>,
		eip_150_rule: eip_150::Rule,
	) -> Result<FrameMeter<Test>, DispatchError> {
		match eip_150_rule {
			eip_150::Rule::Skip => transaction_meter.new_nested(call_resources),
			eip_150::Rule::Apply => transaction_meter
				.new_nested(&CallResources::NoLimits)?
				.new_nested(call_resources),
		}
	}

	/// Returns `amount`, in the meter's gas unit, as a `SignedGas`.
	fn signed_gas(amount: i128) -> SignedGas<Test> {
		if amount < 0 {
			SignedGas::Negative(amount.unsigned_abs())
		} else {
			SignedGas::Positive(amount.unsigned_abs())
		}
	}

	/// The caller's meter when it makes the nested call.
	struct CallerMeter {
		gas_limit: u128,
		extra_weight: Weight,
		weight_charged: Weight,
		/// Negative for a refund.
		deposit_charged: i128,
		/// The gas left after `extra_weight` and the charges.
		gas_left: u128,
	}

	/// What the callee's meter reports.
	struct CalleeMeter {
		gas_left: u128,
		weight_left: Weight,
		deposit_left: u128,
		/// Negative when refunds exceed all charges.
		total_consumed_gas: i128,
	}

	/// A nested call from `caller` with `call_resources`, and what the callee's meter reports
	/// without and with the 63/64 rule.
	struct CallCase {
		caller: CallerMeter,
		call_resources: CallResources<Test>,
		expected_without_rule: CalleeMeter,
		expected_with_rule: CalleeMeter,
	}

	/// A nested call from `caller` with `requested_gas`, and `steps` against the callee's meter.
	struct ChargesCase {
		caller: CallerMeter,
		requested_gas: u128,
		steps: Vec<Step>,
	}

	/// A charge against the callee's meter, and what the meter reports after it without and with
	/// the 63/64 rule, or `None` when the charge must fail.
	struct Step {
		charge: Charge,
		expected_without_rule: Option<CalleeMeter>,
		expected_with_rule: Option<CalleeMeter>,
	}

	const SMALL_CHARGES: CallerMeter = CallerMeter {
		gas_limit: 5_000_000_000,
		extra_weight: Weight::from_parts(1_000_000_000, 2_000),
		weight_charged: Weight::from_parts(1000, 1000),
		deposit_charged: 1000,
		gas_left: 2999992500,
	};

	const HIGH_REF_TIME: CallerMeter = CallerMeter {
		gas_limit: 5_000_000_000,
		extra_weight: Weight::from_parts(1_000_000_000, 2_000),
		weight_charged: Weight::from_parts(1000000000, 10000),
		deposit_charged: 50000,
		gas_left: 422112782,
	};

	const LARGE_REFUND: CallerMeter = CallerMeter {
		gas_limit: 5_000_000_000,
		extra_weight: Weight::from_parts(1_000_000_000, 3000),
		weight_charged: Weight::from_parts(2000, 100000),
		deposit_charged: -7000000000,
		gas_left: 708617665,
	};

	const HIGH_PROOF_SIZE: CallerMeter = CallerMeter {
		gas_limit: 5_000_000_000,
		extra_weight: Weight::from_parts(1_000_000_000, 3000),
		weight_charged: Weight::from_parts(2000, 10106),
		deposit_charged: 91452,
		gas_left: 4,
	};

	#[test_case(eip_150::Rule::Skip  ; "without the 63/64 rule")]
	#[test_case(eip_150::Rule::Apply ; "with the 63/64 rule")]
	fn substrate_nesting_works(eip_150_rule: eip_150::Rule) {
		use CallResources::{Ethereum, NoLimits, WeightDeposit};

		let gas_scale = <Test as Config>::GasScale::get().into();
		let cases = vec![
			// 0: NoLimits, small charges before the call.
			CallCase {
				caller: SMALL_CHARGES,
				call_resources: NoLimits,
				expected_without_rule: CalleeMeter {
					gas_left: 2999992500,
					weight_left: Weight::from_parts(1499996250, 10107),
					deposit_left: 599998500,
					total_consumed_gas: 2000007500,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 2953117617,
					weight_left: Weight::from_parts(1476558808, 9949),
					deposit_left: 590623523,
					total_consumed_gas: 2000007500,
				},
			},
			// 1: NoLimits, large ref_time charge before the call.
			CallCase {
				caller: HIGH_REF_TIME,
				call_resources: NoLimits,
				expected_without_rule: CalleeMeter {
					gas_left: 422112782,
					weight_left: Weight::from_parts(499874750, 1106),
					deposit_left: 84422556,
					total_consumed_gas: 4577887218,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 415517269,
					weight_left: Weight::from_parts(492064207, 1088),
					deposit_left: 83103453,
					total_consumed_gas: 4577887218,
				},
			},
			// 2: NoLimits, large deposit refund.
			CallCase {
				caller: LARGE_REFUND,
				call_resources: NoLimits,
				expected_without_rule: CalleeMeter {
					gas_left: 708617665,
					weight_left: Weight::from_parts(18999997750, 1857),
					deposit_left: 141723533,
					total_consumed_gas: 4291382335,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 697545513,
					weight_left: Weight::from_parts(18703122785, 1827),
					deposit_left: 139509102,
					total_consumed_gas: 4291382335,
				},
			},
			// 3: NoLimits, a deposit refund larger than all charges.
			CallCase {
				caller: CallerMeter {
					gas_limit: 5_000_000_000,
					extra_weight: Weight::from_parts(1_000_000_000, 3000),
					weight_charged: Weight::from_parts(2000, 100000),
					deposit_charged: -70000000000,
					gas_left: 315708617665,
				},
				call_resources: NoLimits,
				expected_without_rule: CalleeMeter {
					gas_left: 315708617665,
					weight_left: Weight::from_parts(176499997750, 827611),
					deposit_left: 63141723533,
					total_consumed_gas: -310708617665,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 310775670513,
					weight_left: Weight::from_parts(173742185285, 814679),
					deposit_left: 62155134102,
					total_consumed_gas: -310708617665,
				},
			},
			// 4: WeightDeposit, the call's limits are above remaining.
			CallCase {
				caller: SMALL_CHARGES,
				call_resources: WeightDeposit {
					weight: Weight::from_parts(10000000000, 100000),
					deposit_limit: 1000000000,
				},
				expected_without_rule: CalleeMeter {
					gas_left: 2999992500,
					weight_left: Weight::from_parts(1499996250, 10107),
					deposit_left: 599998500,
					total_consumed_gas: 2000007500,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 2953117617,
					weight_left: Weight::from_parts(1476558808, 9949),
					deposit_left: 590623523,
					total_consumed_gas: 2000007500,
				},
			},
			// 5: WeightDeposit, ref_time limit applies.
			CallCase {
				caller: SMALL_CHARGES,
				call_resources: WeightDeposit {
					weight: Weight::from_parts(1000000000, 100000),
					deposit_limit: 1000000000,
				},
				expected_without_rule: CalleeMeter {
					gas_left: 2999992500,
					weight_left: Weight::from_parts(1000000000, 10107),
					deposit_left: 599998500,
					total_consumed_gas: 2000007500,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 2953117617,
					weight_left: Weight::from_parts(1000000000, 9949),
					deposit_left: 590623523,
					total_consumed_gas: 2000007500,
				},
			},
			// 6: WeightDeposit, proof_size limit below remaining but above 63/64 of it.
			CallCase {
				caller: SMALL_CHARGES,
				call_resources: WeightDeposit {
					weight: Weight::from_parts(10000000000, 10000),
					deposit_limit: 1000000000,
				},
				expected_without_rule: CalleeMeter {
					gas_left: 2999992500,
					weight_left: Weight::from_parts(1499996250, 10000),
					deposit_left: 599998500,
					total_consumed_gas: 2000007500,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 2953117617,
					weight_left: Weight::from_parts(1476558808, 9949),
					deposit_left: 590623523,
					total_consumed_gas: 2000007500,
				},
			},
			// 7: WeightDeposit, deposit limit applies.
			CallCase {
				caller: SMALL_CHARGES,
				call_resources: WeightDeposit {
					weight: Weight::from_parts(10000000000, 100000),
					deposit_limit: 100000000,
				},
				expected_without_rule: CalleeMeter {
					gas_left: 2999992500,
					weight_left: Weight::from_parts(1499996250, 10107),
					deposit_left: 100000000,
					total_consumed_gas: 2000007500,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 2953117617,
					weight_left: Weight::from_parts(1476558808, 9949),
					deposit_left: 100000000,
					total_consumed_gas: 2000007500,
				},
			},
			// 8: WeightDeposit, all of the call's limits apply.
			CallCase {
				caller: SMALL_CHARGES,
				call_resources: WeightDeposit {
					weight: Weight::from_parts(40000, 200),
					deposit_limit: 300000,
				},
				expected_without_rule: CalleeMeter {
					gas_left: 1580000,
					weight_left: Weight::from_parts(40000, 200),
					deposit_left: 300000,
					total_consumed_gas: 2000007500,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 1580000,
					weight_left: Weight::from_parts(40000, 200),
					deposit_left: 300000,
					total_consumed_gas: 2000007500,
				},
			},
			// 9: WeightDeposit, proof-size fee above the ref_time fee, the call's limits apply.
			CallCase {
				caller: CallerMeter {
					gas_limit: 4_000_000_000,
					extra_weight: Weight::from_parts(100_000_000, 3_000),
					weight_charged: Weight::from_parts(1000, 1000),
					deposit_charged: 100,
					gas_left: 2474120094,
				},
				call_resources: WeightDeposit {
					weight: Weight::from_parts(40000, 200),
					deposit_limit: 300000,
				},
				expected_without_rule: CalleeMeter {
					gas_left: 77793945,
					weight_left: Weight::from_parts(40000, 200),
					deposit_left: 300000,
					total_consumed_gas: 1525879906,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 77793945,
					weight_left: Weight::from_parts(40000, 200),
					deposit_left: 300000,
					total_consumed_gas: 1525879906,
				},
			},
			// 10: WeightDeposit, ref_time fee above the proof-size fee, the call's limits apply.
			CallCase {
				caller: CallerMeter {
					gas_limit: 4_000_000_000,
					extra_weight: Weight::from_parts(100_000_000, 3_000),
					weight_charged: Weight::from_parts(1800000000, 1000),
					deposit_charged: 100,
					gas_left: 199999000,
				},
				call_resources: WeightDeposit {
					weight: Weight::from_parts(40000, 200),
					deposit_limit: 300000,
				},
				expected_without_rule: CalleeMeter {
					gas_left: 1580000,
					weight_left: Weight::from_parts(40000, 200),
					deposit_left: 300000,
					total_consumed_gas: 3800001000,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 1580000,
					weight_left: Weight::from_parts(40000, 200),
					deposit_left: 300000,
					total_consumed_gas: 3800001000,
				},
			},
			// 11: Ethereum gas, requested gas above remaining.
			CallCase {
				caller: SMALL_CHARGES,
				call_resources: Ethereum { gas: 2999992501, add_stipend: false },
				expected_without_rule: CalleeMeter {
					gas_left: 2999992500,
					weight_left: Weight::from_parts(1499996250, 10107),
					deposit_left: 599998500,
					total_consumed_gas: 2000007500,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 2953117617,
					weight_left: Weight::from_parts(1476558808, 9949),
					deposit_left: 590623523,
					total_consumed_gas: 2000007500,
				},
			},
			// 12: Ethereum gas, requested gas just below remaining.
			CallCase {
				caller: SMALL_CHARGES,
				call_resources: Ethereum { gas: 2999992490, add_stipend: false },
				expected_without_rule: CalleeMeter {
					gas_left: 2999992490,
					weight_left: Weight::from_parts(1499996245, 10107),
					deposit_left: 599998498,
					total_consumed_gas: 2000007500,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 2953117617,
					weight_left: Weight::from_parts(1476558808, 9949),
					deposit_left: 590623523,
					total_consumed_gas: 2000007500,
				},
			},
			// 13: Ethereum gas, requested gas just below 63/64 of remaining.
			CallCase {
				caller: SMALL_CHARGES,
				call_resources: Ethereum { gas: 2953117610, add_stipend: false },
				expected_without_rule: CalleeMeter {
					gas_left: 2953117610,
					weight_left: Weight::from_parts(1476558805, 9984),
					deposit_left: 590623522,
					total_consumed_gas: 2000007500,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 2953117610,
					weight_left: Weight::from_parts(1476558805, 9949),
					deposit_left: 590623522,
					total_consumed_gas: 2000007500,
				},
			},
			// 14: Ethereum gas, requested gas far below 63/64 of remaining.
			CallCase {
				caller: HIGH_REF_TIME,
				call_resources: Ethereum { gas: 10000, add_stipend: false },
				expected_without_rule: CalleeMeter {
					gas_left: 10000,
					weight_left: Weight::from_parts(288823359, 0),
					deposit_left: 2000,
					total_consumed_gas: 4577887218,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 10000,
					weight_left: Weight::from_parts(288823359, 0),
					deposit_left: 2000,
					total_consumed_gas: 4577887218,
				},
			},
			// 15: Ethereum gas, large refund, requested gas just below remaining.
			CallCase {
				caller: LARGE_REFUND,
				call_resources: Ethereum { gas: 708617660, add_stipend: false },
				expected_without_rule: CalleeMeter {
					gas_left: 708617660,
					weight_left: Weight::from_parts(18999997747, 1857),
					deposit_left: 141723532,
					total_consumed_gas: 4291382335,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 697545513,
					weight_left: Weight::from_parts(18703122785, 1827),
					deposit_left: 139509102,
					total_consumed_gas: 4291382335,
				},
			},
			// 16: Ethereum gas, large refund, requested gas above remaining.
			CallCase {
				caller: LARGE_REFUND,
				call_resources: Ethereum { gas: 3157000000, add_stipend: false },
				expected_without_rule: CalleeMeter {
					gas_left: 708617665,
					weight_left: Weight::from_parts(18999997750, 1857),
					deposit_left: 141723533,
					total_consumed_gas: 4291382335,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 697545513,
					weight_left: Weight::from_parts(18703122785, 1827),
					deposit_left: 139509102,
					total_consumed_gas: 4291382335,
				},
			},
			// 17: Ethereum gas, large proof_size charge, requested gas above remaining.
			CallCase {
				caller: HIGH_PROOF_SIZE,
				call_resources: Ethereum { gas: 500, add_stipend: false },
				expected_without_rule: CalleeMeter {
					gas_left: 4,
					weight_left: Weight::from_parts(1499769120, 0),
					deposit_left: 0,
					total_consumed_gas: 4999999996,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 3,
					weight_left: Weight::from_parts(1476335227, 0),
					deposit_left: 0,
					total_consumed_gas: 4999999996,
				},
			},
			// 18: Ethereum gas, large proof_size charge, small requested gas above remaining.
			CallCase {
				caller: HIGH_PROOF_SIZE,
				call_resources: Ethereum { gas: 300, add_stipend: false },
				expected_without_rule: CalleeMeter {
					gas_left: 4,
					weight_left: Weight::from_parts(1499769120, 0),
					deposit_left: 0,
					total_consumed_gas: 4999999996,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 3,
					weight_left: Weight::from_parts(1476335227, 0),
					deposit_left: 0,
					total_consumed_gas: 4999999996,
				},
			},
			// 19: Ethereum gas, small requested gas, moderate proof_size charge.
			CallCase {
				caller: CallerMeter {
					gas_limit: 5_000_000_000,
					extra_weight: Weight::from_parts(1_000_000_000, 3000),
					weight_charged: Weight::from_parts(2000, 1010),
					deposit_charged: 91452,
					gas_left: 2999538240,
				},
				call_resources: Ethereum { gas: 300, add_stipend: false },
				expected_without_rule: CalleeMeter {
					gas_left: 300,
					weight_left: Weight::from_parts(150, 1232),
					deposit_left: 60,
					total_consumed_gas: 2000461760,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 300,
					weight_left: Weight::from_parts(150, 1232),
					deposit_left: 60,
					total_consumed_gas: 2000461760,
				},
			},
			// 20: Ethereum gas, proof-size fee just below the ref_time fee.
			CallCase {
				caller: CallerMeter {
					gas_limit: 5_000_000_000,
					extra_weight: Weight::from_parts(1_000_000_000, 3000),
					weight_charged: Weight::from_parts(2000, 2242),
					deposit_charged: 91452,
					gas_left: 2999538240,
				},
				call_resources: Ethereum { gas: 600, add_stipend: false },
				expected_without_rule: CalleeMeter {
					gas_left: 600,
					weight_left: Weight::from_parts(300, 0),
					deposit_left: 120,
					total_consumed_gas: 2000461760,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 600,
					weight_left: Weight::from_parts(300, 0),
					deposit_left: 120,
					total_consumed_gas: 2000461760,
				},
			},
			// 21: Ethereum gas, proof-size fee just above the ref_time fee.
			CallCase {
				caller: CallerMeter {
					gas_limit: 5_000_000_000,
					extra_weight: Weight::from_parts(1_000_000_000, 3000),
					weight_charged: Weight::from_parts(2000, 2243),
					deposit_charged: 91452,
					gas_left: 2999496464,
				},
				call_resources: Ethereum { gas: 600, add_stipend: false },
				expected_without_rule: CalleeMeter {
					gas_left: 600,
					weight_left: Weight::from_parts(21188, 0),
					deposit_left: 120,
					total_consumed_gas: 2000503536,
				},
				expected_with_rule: CalleeMeter {
					gas_left: 600,
					weight_left: Weight::from_parts(21188, 0),
					deposit_left: 120,
					total_consumed_gas: 2000503536,
				},
			},
		];

		for (
			case_index,
			CallCase { caller, call_resources, expected_without_rule, expected_with_rule },
		) in cases.into_iter().enumerate()
		{
			let expected = match eip_150_rule {
				eip_150::Rule::Skip => expected_without_rule,
				eip_150::Rule::Apply => expected_with_rule,
			};
			ExtBuilder::default()
				.with_next_fee_multiplier(FixedU128::from_rational(1, 5))
				.build()
				.execute_with(|| {
					let eth_tx_info = EthTxInfo::<Test>::new(100, caller.extra_weight);
					let mut transaction_meter =
						TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
							eth_gas_limit: caller.gas_limit.div_ceil(gas_scale),
							weight_limit: Weight::MAX,
							eth_tx_info: eth_tx_info.clone(),
							authorization_deposit: Default::default(),
						})
						.unwrap();

					transaction_meter
						.charge_deposit(
							&(if caller.deposit_charged >= 0 {
								StorageDeposit::Charge(caller.deposit_charged as u128)
							} else {
								StorageDeposit::Refund(-caller.deposit_charged as u128)
							}),
						)
						.unwrap();

					transaction_meter
						.charge_weight_token(TestToken(
							caller.weight_charged.ref_time(),
							caller.weight_charged.proof_size(),
						))
						.unwrap();

					assert_eq!(
						caller.gas_left.div_ceil(gas_scale),
						transaction_meter.eth_gas_left().unwrap(),
						"caller gas_left mismatch in test case {case_index}"
					);

					let scaled_call_resources = match call_resources {
						Ethereum { gas, add_stipend } => Ethereum {
							gas: (gas as BalanceOf<Test>).div_ceil(gas_scale),
							add_stipend,
						},
						_ => call_resources,
					};
					let nested =
						new_frame_meter(&transaction_meter, &scaled_call_resources, eip_150_rule)
							.unwrap();

					assert_eq!(
						Some(SignedGas::Positive(expected.gas_left)),
						ethereum_execution::gas_left(&nested, &eth_tx_info),
						"exact gas_left mismatch in test case {case_index}"
					);
					assert_eq!(
						expected.gas_left.div_ceil(gas_scale),
						nested.eth_gas_left().unwrap(),
						"gas_left mismatch in test case {case_index}"
					);
					assert_eq!(
						expected.weight_left,
						nested.weight_left().unwrap(),
						"weight_left mismatch in test case {case_index}"
					);
					assert_eq!(
						expected.deposit_left,
						nested.deposit_left().unwrap(),
						"deposit_left mismatch in test case {case_index}"
					);
					assert_eq!(
						signed_gas(expected.total_consumed_gas),
						ethereum_execution::total_consumed_gas(&nested, &eth_tx_info),
						"exact total_consumed_gas mismatch in test case {case_index}"
					);
					assert_eq!(
						(expected.total_consumed_gas.max(0) as u128).div_ceil(gas_scale),
						nested.total_consumed_gas(),
						"total_consumed_gas mismatch in test case {case_index}"
					);
				});
		}
	}

	#[test_case(eip_150::Rule::Skip  ; "without the 63/64 rule")]
	#[test_case(eip_150::Rule::Apply ; "with the 63/64 rule")]
	fn substrate_nesting_charges_works(eip_150_rule: eip_150::Rule) {
		use Charge::{D, W};

		let gas_scale = <Test as Config>::GasScale::get().into();
		let cases = vec![
			// 0: The ref_time fee is the larger one, so proof size costs no gas.
			ChargesCase {
				caller: CallerMeter {
					gas_limit: 5_000_000_000,
					extra_weight: Weight::from_parts(1_000_000_000, 2_000),
					weight_charged: Weight::from_parts(1000, 100),
					deposit_charged: 1000,
					gas_left: 2999992500,
				},
				requested_gas: 1000,
				steps: vec![
					Step {
						charge: W(100, 100),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 800,
							weight_left: Weight::from_parts(400, 3042),
							deposit_left: 160,
							total_consumed_gas: 2000007700,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 800,
							weight_left: Weight::from_parts(400, 3042),
							deposit_left: 160,
							total_consumed_gas: 2000007700,
						}),
					},
					Step {
						charge: D(100),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 300,
							weight_left: Weight::from_parts(150, 3042),
							deposit_left: 60,
							total_consumed_gas: 2000008200,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 300,
							weight_left: Weight::from_parts(150, 3042),
							deposit_left: 60,
							total_consumed_gas: 2000008200,
						}),
					},
				],
			},
			// 1: The proof-size fee becomes the larger one.
			// All gas is used, then a refund adds gas back.
			ChargesCase {
				caller: CallerMeter {
					gas_limit: 5_000_000_000,
					extra_weight: Weight::from_parts(419_615_482, 2_000),
					weight_charged: Weight::from_parts(1000, 100),
					deposit_charged: 100,
					gas_left: 4160766036,
				},
				requested_gas: 1000,
				steps: vec![
					Step {
						charge: W(100, 100),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 566,
							weight_left: Weight::from_parts(400, 0),
							deposit_left: 113,
							total_consumed_gas: 839234398,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 566,
							weight_left: Weight::from_parts(400, 0),
							deposit_left: 113,
							total_consumed_gas: 839234398,
						}),
					},
					Step {
						charge: W(100, 0),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 566,
							weight_left: Weight::from_parts(300, 0),
							deposit_left: 113,
							total_consumed_gas: 839234398,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 566,
							weight_left: Weight::from_parts(300, 0),
							deposit_left: 113,
							total_consumed_gas: 839234398,
						}),
					},
					Step {
						charge: D(100),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 66,
							weight_left: Weight::from_parts(50, 0),
							deposit_left: 13,
							total_consumed_gas: 839234898,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 66,
							weight_left: Weight::from_parts(50, 0),
							deposit_left: 13,
							total_consumed_gas: 839234898,
						}),
					},
					Step {
						charge: W(50, 0),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 0,
							weight_left: Weight::from_parts(0, 0),
							deposit_left: 0,
							total_consumed_gas: 839234964,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 0,
							weight_left: Weight::from_parts(0, 0),
							deposit_left: 0,
							total_consumed_gas: 839234964,
						}),
					},
					Step {
						charge: D(-300),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 1500,
							weight_left: Weight::from_parts(750, 0),
							deposit_left: 300,
							total_consumed_gas: 839233464,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 1500,
							weight_left: Weight::from_parts(750, 0),
							deposit_left: 300,
							total_consumed_gas: 839233464,
						}),
					},
					Step {
						charge: W(50, 0),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 1400,
							weight_left: Weight::from_parts(700, 0),
							deposit_left: 280,
							total_consumed_gas: 839233564,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 1400,
							weight_left: Weight::from_parts(700, 0),
							deposit_left: 280,
							total_consumed_gas: 839233564,
						}),
					},
					Step { charge: W(0, 1), expected_without_rule: None, expected_with_rule: None },
				],
			},
			// 2: The proof-size fee is already the larger one, so ref_time costs no gas.
			ChargesCase {
				caller: CallerMeter {
					gas_limit: 5_000_000_000,
					extra_weight: Weight::from_parts(100_000_000, 2_000),
					weight_charged: Weight::from_parts(1000, 100),
					deposit_charged: 100,
					gas_left: 4198912575,
				},
				requested_gas: 10000000,
				steps: vec![
					Step {
						charge: D(100),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 9999500,
							weight_left: Weight::from_parts(305541962, 26),
							deposit_left: 1999900,
							total_consumed_gas: 801087925,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 9999500,
							weight_left: Weight::from_parts(305541962, 26),
							deposit_left: 1999900,
							total_consumed_gas: 801087925,
						}),
					},
					Step {
						charge: W(100, 0),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 9999500,
							weight_left: Weight::from_parts(305541862, 26),
							deposit_left: 1999900,
							total_consumed_gas: 801087925,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 9999500,
							weight_left: Weight::from_parts(305541862, 26),
							deposit_left: 1999900,
							total_consumed_gas: 801087925,
						}),
					},
					Step {
						charge: W(0, 20),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 2370105,
							weight_left: Weight::from_parts(305541862, 6),
							deposit_left: 474021,
							total_consumed_gas: 808717320,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 2370105,
							weight_left: Weight::from_parts(305541862, 6),
							deposit_left: 474021,
							total_consumed_gas: 808717320,
						}),
					},
				],
			},
			// 3: Charges within the callee's 63/64 share succeed.
			// Then a proof-size charge that fits without the rule fails with it.
			ChargesCase {
				caller: SMALL_CHARGES,
				requested_gas: 5_000_000_000,
				steps: vec![
					Step {
						charge: W(100, 100),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 2999992300,
							weight_left: Weight::from_parts(1499996150, 10007),
							deposit_left: 599998460,
							total_consumed_gas: 2000007700,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 2953117417,
							weight_left: Weight::from_parts(1476558708, 9849),
							deposit_left: 590623483,
							total_consumed_gas: 2000007700,
						}),
					},
					Step {
						charge: D(100),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 2999991800,
							weight_left: Weight::from_parts(1499995900, 10007),
							deposit_left: 599998360,
							total_consumed_gas: 2000008200,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 2953116917,
							weight_left: Weight::from_parts(1476558458, 9849),
							deposit_left: 590623383,
							total_consumed_gas: 2000008200,
						}),
					},
					Step {
						charge: W(0, 10000),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 2740583,
							weight_left: Weight::from_parts(1499995900, 7),
							deposit_left: 548116,
							total_consumed_gas: 4997259417,
						}),
						expected_with_rule: None,
					},
				],
			},
			// 4: A deposit charge that fits without the rule fails with it.
			// Refunding the same amount brings back the starting values.
			ChargesCase {
				caller: SMALL_CHARGES,
				requested_gas: 5_000_000_000,
				steps: vec![
					Step {
						charge: D(595000000),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 24992500,
							weight_left: Weight::from_parts(12496250, 2308),
							deposit_left: 4998500,
							total_consumed_gas: 4975007500,
						}),
						expected_with_rule: None,
					},
					Step {
						charge: D(-595000000),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 2999992500,
							weight_left: Weight::from_parts(1499996250, 10107),
							deposit_left: 599998500,
							total_consumed_gas: 2000007500,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 2953117617,
							weight_left: Weight::from_parts(1476558808, 9949),
							deposit_left: 590623523,
							total_consumed_gas: 2000007500,
						}),
					},
				],
			},
			// 5: Charges within the callee's 63/64 share succeed.
			ChargesCase {
				caller: SMALL_CHARGES,
				requested_gas: 5_000_000_000,
				steps: vec![
					Step {
						charge: W(100, 100),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 2999992300,
							weight_left: Weight::from_parts(1499996150, 10007),
							deposit_left: 599998460,
							total_consumed_gas: 2000007700,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 2953117417,
							weight_left: Weight::from_parts(1476558708, 9849),
							deposit_left: 590623483,
							total_consumed_gas: 2000007700,
						}),
					},
					Step {
						charge: D(100),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 2999991800,
							weight_left: Weight::from_parts(1499995900, 10007),
							deposit_left: 599998360,
							total_consumed_gas: 2000008200,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 2953116917,
							weight_left: Weight::from_parts(1476558458, 9849),
							deposit_left: 590623383,
							total_consumed_gas: 2000008200,
						}),
					},
					Step {
						charge: W(100000000, 0),
						expected_without_rule: Some(CalleeMeter {
							gas_left: 2799991800,
							weight_left: Weight::from_parts(1399995900, 10007),
							deposit_left: 559998360,
							total_consumed_gas: 2200008200,
						}),
						expected_with_rule: Some(CalleeMeter {
							gas_left: 2753116917,
							weight_left: Weight::from_parts(1376558458, 9849),
							deposit_left: 550623383,
							total_consumed_gas: 2200008200,
						}),
					},
				],
			},
			// 6: A ref_time charge that fits without the rule fails with it.
			ChargesCase {
				caller: SMALL_CHARGES,
				requested_gas: 5_000_000_000,
				steps: vec![Step {
					charge: W(1490000000, 0),
					expected_without_rule: Some(CalleeMeter {
						gas_left: 19992500,
						weight_left: Weight::from_parts(9996250, 10107),
						deposit_left: 3998500,
						total_consumed_gas: 4980007500,
					}),
					expected_with_rule: None,
				}],
			},
		];

		for (case_index, ChargesCase { caller, requested_gas, steps }) in
			cases.into_iter().enumerate()
		{
			ExtBuilder::default()
				.with_next_fee_multiplier(FixedU128::from_rational(1, 5))
				.build()
				.execute_with(|| {
					let eth_tx_info = EthTxInfo::<Test>::new(100, caller.extra_weight);
					let mut transaction_meter =
						TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
							eth_gas_limit: caller.gas_limit.div_ceil(gas_scale),
							weight_limit: Weight::MAX,
							eth_tx_info: eth_tx_info.clone(),
							authorization_deposit: Default::default(),
						})
						.unwrap();

					transaction_meter
						.charge_deposit(
							&(if caller.deposit_charged >= 0 {
								StorageDeposit::Charge(caller.deposit_charged as u128)
							} else {
								StorageDeposit::Refund((-caller.deposit_charged) as u128)
							}),
						)
						.unwrap();

					transaction_meter
						.charge_weight_token(TestToken(
							caller.weight_charged.ref_time(),
							caller.weight_charged.proof_size(),
						))
						.unwrap();

					assert_eq!(
						caller.gas_left.div_ceil(gas_scale),
						transaction_meter.eth_gas_left().unwrap(),
						"caller gas_left mismatch in test case {case_index}"
					);

					let mut nested = new_frame_meter(
						&transaction_meter,
						&CallResources::Ethereum {
							gas: requested_gas.div_ceil(gas_scale),
							add_stipend: false,
						},
						eip_150_rule,
					)
					.unwrap();

					for (step_index, Step { charge, expected_without_rule, expected_with_rule }) in
						steps.into_iter().enumerate()
					{
						let case_and_step = format!("test case {case_index}, step {step_index}");
						let expected = match eip_150_rule {
							eip_150::Rule::Skip => expected_without_rule,
							eip_150::Rule::Apply => expected_with_rule,
						};
						let is_ok = match charge {
							Charge::W(ref_time_charge, proof_size_charge) => nested
								.charge_weight_token(TestToken(ref_time_charge, proof_size_charge))
								.is_ok(),
							Charge::D(deposit_charge) => nested
								.charge_deposit(
									&(if deposit_charge >= 0 {
										StorageDeposit::Charge(deposit_charge as u128)
									} else {
										StorageDeposit::Refund(-deposit_charge as u128)
									}),
								)
								.is_ok(),
						};

						if let Some(expected) = expected {
							assert!(is_ok, "charge failed in {case_and_step}");
							assert_eq!(
								Some(SignedGas::Positive(expected.gas_left)),
								ethereum_execution::gas_left(&nested, &eth_tx_info),
								"exact gas_left mismatch in {case_and_step}"
							);
							assert_eq!(
								expected.gas_left.div_ceil(gas_scale),
								nested.eth_gas_left().unwrap(),
								"gas_left mismatch in {case_and_step}"
							);
							assert_eq!(
								expected.weight_left,
								nested.weight_left().unwrap(),
								"weight_left mismatch in {case_and_step}"
							);
							assert_eq!(
								expected.deposit_left,
								nested.deposit_left().unwrap(),
								"deposit_left mismatch in {case_and_step}"
							);
							assert_eq!(
								signed_gas(expected.total_consumed_gas),
								ethereum_execution::total_consumed_gas(&nested, &eth_tx_info),
								"exact total_consumed_gas mismatch in {case_and_step}"
							);
							assert_eq!(
								(expected.total_consumed_gas.max(0) as u128).div_ceil(gas_scale),
								nested.total_consumed_gas(),
								"total_consumed_gas mismatch in {case_and_step}"
							);
						} else {
							assert!(!is_ok, "expected failure in {case_and_step}");
						}
					}
				});
		}
	}
}

#[test]
fn ethereum_execution_failed_weight_charge_consumes_nothing() {
	use frame_support::assert_err;

	ExtBuilder::default().build().execute_with(|| {
		let root_meter = TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
			eth_gas_limit: u64::MAX.into(),
			weight_limit: crate::Pallet::<Test>::evm_max_extrinsic_weight(),
			eth_tx_info: EthTxInfo::new(0, Weight::zero()),
			authorization_deposit: Default::default(),
		})
		.unwrap();
		let mut meter = root_meter.new_nested(&CallResources::NoLimits).unwrap();
		let weight_left_before = meter.weight_left().unwrap();
		let gas_left_before = meter.eth_gas_left().unwrap();

		assert_err!(
			meter.charge_weight_token(TestToken(weight_left_before.ref_time() + 1, 0)),
			Error::<Test>::OutOfGas
		);
		assert_eq!(meter.weight_left().unwrap(), weight_left_before);
		assert_eq!(meter.eth_gas_left().unwrap(), gas_left_before);
	});
}

#[test]
fn ethereum_execution_failed_deposit_charge_stays_recorded() {
	use frame_support::assert_err;

	ExtBuilder::default().build().execute_with(|| {
		let root_meter = TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
			eth_gas_limit: u64::MAX.into(),
			weight_limit: Weight::MAX,
			eth_tx_info: EthTxInfo::new(0, Weight::zero()),
			authorization_deposit: Default::default(),
		})
		.unwrap();
		let mut meter = root_meter.new_nested(&CallResources::NoLimits).unwrap();
		let unaffordable_deposit = meter.deposit_left().unwrap() + 1;

		assert_err!(
			meter.charge_deposit(&StorageDeposit::Charge(unaffordable_deposit)),
			Error::<Test>::OutOfGas
		);
		assert_eq!(meter.deposit_consumed(), StorageDeposit::Charge(unaffordable_deposit));
		assert_eq!(meter.deposit_left(), None);
	});
}

/// Callees share their caller's deposit limit as one budget, not in proportion to their gas.
#[test]
fn ethereum_execution_substrate_deposit_limit_respected() {
	use CallResources::{Ethereum, WeightDeposit};

	let gas_scale = <Test as Config>::GasScale::get().into();

	ExtBuilder::default()
		.with_next_fee_multiplier(FixedU128::from_rational(1, 5))
		.build()
		.execute_with(|| {
			let eth_tx_info = EthTxInfo::<Test>::new(100, Weight::from_parts(1_000_000_000, 2_000));
			let root_meter = TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
				eth_gas_limit: 5_000_000_000u128.div_ceil(gas_scale),
				weight_limit: Weight::MAX,
				eth_tx_info,
				authorization_deposit: Default::default(),
			})
			.unwrap();

			// 1. Substrate call sets weight = 10_000, deposit_limit = 1000.
			let deposit_limit = 1_000u128;
			let mut parent_meter = root_meter
				.new_nested(&WeightDeposit { weight: Weight::from_parts(10_000, 0), deposit_limit })
				.unwrap();

			assert_eq!(parent_meter.deposit_left().unwrap(), deposit_limit);

			// 2. Ethereum contract makes two calls, each with half the gas.
			let remaining_gas = parent_meter.eth_gas_left().unwrap();
			let child_gas = remaining_gas / 2;

			// 3. First child uses 680 deposit (more than the ~500 ratio scaling would allow, but
			//    within the total budget).
			let mut first_child_meter = parent_meter
				.new_nested(&Ethereum { gas: child_gas, add_stipend: false })
				.unwrap();

			first_child_meter.charge_deposit(&StorageDeposit::Charge(680)).unwrap();
			parent_meter.absorb_all_meters(first_child_meter, &ALICE, None);

			assert_eq!(parent_meter.deposit_left().unwrap(), 320);

			// 4. Second child can use 63/64 of the remaining 320 deposit.
			let mut second_child_meter = parent_meter
				.new_nested(&Ethereum { gas: child_gas, add_stipend: false })
				.unwrap();
			assert_eq!(second_child_meter.deposit_left().unwrap(), 315);

			second_child_meter.charge_deposit(&StorageDeposit::Charge(315)).unwrap();
			parent_meter.absorb_all_meters(second_child_meter, &ALICE, None);

			// Total deposit = 680 + 315 = 995. The parent keeps 1/64 of what it had left.
			assert_eq!(parent_meter.deposit_left().unwrap(), 5);
		});
}

/// The caller keeps 1/64 of its remaining weight when its weight limit is below what its gas buys.
#[test]
fn ethereum_execution_caller_keeps_weight_under_weight_limit() {
	ExtBuilder::default().build().execute_with(|| {
		let root_meter = TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
			eth_gas_limit: u64::MAX.into(),
			weight_limit: crate::Pallet::<Test>::evm_max_extrinsic_weight(),
			eth_tx_info: EthTxInfo::new(0, Weight::zero()),
			authorization_deposit: Default::default(),
		})
		.unwrap();
		let mut caller_meter = root_meter.new_nested(&CallResources::NoLimits).unwrap();
		let caller_charge = caller_meter.weight_left().unwrap() / 2;
		caller_meter
			.charge_weight_token(TestToken(caller_charge.ref_time(), caller_charge.proof_size()))
			.unwrap();
		let available_weight = caller_meter.weight_left().unwrap();
		let forwarded_weight = WeightEip150::apply(available_weight);
		let retained_weight = available_weight - forwarded_weight;

		let mut callee_meter = caller_meter.new_nested(&CallResources::NoLimits).unwrap();
		assert_eq!(callee_meter.weight_left().unwrap(), forwarded_weight);

		callee_meter.consume_all_weight();
		caller_meter.absorb_weight_meter_only(callee_meter);
		assert_eq!(caller_meter.weight_left().unwrap(), retained_weight);
	});
}

/// The caller keeps 1/64 of its remaining deposit when its deposit limit is below what its
/// gas buys.
#[test]
fn ethereum_execution_caller_keeps_deposit_under_deposit_limit() {
	ExtBuilder::default().build().execute_with(|| {
		let root_meter = TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
			eth_gas_limit: u64::MAX.into(),
			weight_limit: Weight::MAX,
			eth_tx_info: EthTxInfo::new(0, Weight::zero()),
			authorization_deposit: Default::default(),
		})
		.unwrap();
		let deposit_limit = 1_000;
		let mut caller_meter = root_meter
			.new_nested(&CallResources::WeightDeposit {
				weight: Weight::from_parts(10_000, 0),
				deposit_limit,
			})
			.unwrap();
		let available_deposit = caller_meter.deposit_left().unwrap();
		let forwarded_deposit = BalanceEip150::<Test>::apply(available_deposit);
		let retained_deposit = available_deposit - forwarded_deposit;

		let mut callee_meter = caller_meter.new_nested(&CallResources::NoLimits).unwrap();
		assert_eq!(callee_meter.deposit_left().unwrap(), forwarded_deposit);

		callee_meter.charge_deposit(&StorageDeposit::Charge(forwarded_deposit)).unwrap();
		caller_meter.absorb_all_meters(callee_meter, &ALICE, None);
		assert_eq!(caller_meter.deposit_left().unwrap(), retained_deposit);
	});
}

/// A callee's deposit limit stays within its caller's limit, even after the caller got a refund.
#[test]
fn substrate_execution_caller_refund_does_not_raise_callee_deposit_limit() {
	ExtBuilder::default().build().execute_with(|| {
		let deposit_limit = 1_000;
		let root_meter =
			TransactionMeter::<Test>::new_from_limits(Weight::MAX, deposit_limit).unwrap();
		let mut caller_meter = root_meter.new_nested(&CallResources::NoLimits).unwrap();
		caller_meter.charge_deposit(&StorageDeposit::Refund(100)).unwrap();

		let callee_meter = caller_meter.new_nested(&CallResources::NoLimits).unwrap();
		assert_eq!(callee_meter.deposit_left().unwrap(), deposit_limit);
	});
}

/// A callee's deposit limit stays within its caller's limit, even after the caller got a refund.
#[test]
fn ethereum_execution_caller_refund_does_not_raise_callee_deposit_limit() {
	ExtBuilder::default().build().execute_with(|| {
		let root_meter = TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
			eth_gas_limit: u64::MAX.into(),
			weight_limit: Weight::MAX,
			eth_tx_info: EthTxInfo::new(0, Weight::zero()),
			authorization_deposit: Default::default(),
		})
		.unwrap();
		let deposit_limit = 1_000;
		let mut caller_meter = root_meter
			.new_nested(&CallResources::WeightDeposit {
				weight: Weight::from_parts(10_000, 0),
				deposit_limit,
			})
			.unwrap();
		caller_meter.charge_deposit(&StorageDeposit::Refund(100)).unwrap();

		let callee_meter = caller_meter.new_nested(&CallResources::NoLimits).unwrap();
		assert_eq!(callee_meter.deposit_left().unwrap(), deposit_limit);
	});
}

/// Returns the weight of the call stipend.
fn stipend_weight() -> Weight {
	super::math::call_stipend_weight::<Test>(
		&CallResources::Ethereum { gas: 0, add_stipend: true },
		Weight::MAX,
	)
	.unwrap()
}

/// Returns the price of the stipend's weight, in the unit the meter computes in.
fn stipend_price() -> SignedGas<Test> {
	use crate::evm::fees::InfoT;
	SignedGas::from_weight_fee(<Test as Config>::FeeInfo::weight_to_fee(&stipend_weight()))
}

/// Returns the price of the stipend's weight in Ethereum gas.
fn stipend_gas() -> BalanceOf<Test> {
	stipend_price().to_ethereum_gas().unwrap()
}

/// A weight with a large proof size and no ref_time.
const LARGE_PROOF_SIZE: Weight = Weight::from_parts(0, 10_000);

/// Returns the meter of the first frame of an Ethereum transaction with `eth_gas_limit` after the
/// frame consumed `consumed`.
fn first_frame_meter_with_ethereum_limits(
	eth_gas_limit: BalanceOf<Test>,
	consumed: Weight,
) -> crate::FrameMeter<Test> {
	let root_meter = TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
		eth_gas_limit,
		weight_limit: Weight::MAX,
		eth_tx_info: EthTxInfo::new(0, Weight::zero()),
		authorization_deposit: Default::default(),
	})
	.unwrap();
	let mut caller_meter = root_meter.new_nested(&CallResources::NoLimits).unwrap();
	caller_meter
		.charge_weight_token(TestToken(consumed.ref_time(), consumed.proof_size()))
		.unwrap();
	caller_meter
}

/// Returns the gas the `meter` has left, in the unit the meter computes in.
fn ethereum_gas_left(meter: &crate::FrameMeter<Test>) -> SignedGas<Test> {
	super::math::ethereum_execution::gas_left(meter, &EthTxInfo::new(0, Weight::zero())).unwrap()
}

/// The callee of a value call with no gas limit gets the stipend on top of 63/64 of the weight its
/// caller has left after the stipend.
#[test_case(
	|weight_limit| TransactionLimits::WeightAndDeposit { weight_limit, deposit_limit: 1_000_000 }
	; "substrate execution"
)]
#[test_case(
	|weight_limit| TransactionLimits::EthereumGas {
		eth_gas_limit: u64::MAX.into(),
		weight_limit,
		eth_tx_info: EthTxInfo::new(0, Weight::zero()),
		authorization_deposit: Default::default(),
	}
	; "ethereum execution"
)]
fn value_call_gets_the_stipend_on_top_of_its_share(
	transaction_limits: fn(Weight) -> TransactionLimits<Test>,
) {
	ExtBuilder::default().build().execute_with(|| {
		let stipend_weight = stipend_weight();
		let weight_limit = stipend_weight.saturating_mul(1000);
		let root_meter = TransactionMeter::<Test>::new(transaction_limits(weight_limit)).unwrap();
		let caller_meter = root_meter.new_nested(&CallResources::NoLimits).unwrap();

		let callee_meter = caller_meter
			.new_nested(&CallResources::Ethereum { gas: u64::MAX.into(), add_stipend: true })
			.unwrap();

		let caller_weight = caller_meter.weight_left().unwrap();
		assert_eq!(
			callee_meter.weight_left().unwrap(),
			WeightEip150::apply(caller_weight - stipend_weight) + stipend_weight,
		);
	});
}

/// A value call with gas `u64::MAX` leaves its caller 1/64, rounded up, of the caller's gas minus
/// the stipend's price.
#[test_case(Weight::zero(), || 10 * stipend_gas() ; "the stipend is more than 1/64 of the gas")]
#[test_case(LARGE_PROOF_SIZE, || u64::MAX.into() ; "proof size is the larger cost")]
fn ethereum_execution_value_call_leaves_the_caller_its_share(
	consumed: Weight,
	eth_gas_limit: fn() -> BalanceOf<Test>,
) {
	ExtBuilder::default().build().execute_with(|| {
		let caller_meter = first_frame_meter_with_ethereum_limits(eth_gas_limit(), consumed);
		let callee_meter = caller_meter
			.new_nested(&CallResources::Ethereum { gas: u64::MAX.into(), add_stipend: true })
			.unwrap();

		let caller_gas_left = ethereum_gas_left(&caller_meter);
		let gas_after_stipend = caller_gas_left.saturating_sub(&stipend_price());
		assert_eq!(
			caller_gas_left.saturating_sub(&ethereum_gas_left(&callee_meter)),
			gas_after_stipend
				.saturating_sub(&gas_after_stipend.apply_eip_150(eip_150::Rule::Apply)),
		);
	});
}

/// A value call gets the gas it requests, up to its 63/64 share, plus the stipend's price.
#[test]
fn ethereum_execution_value_call_gets_requested_gas_up_to_its_share_plus_stipend() {
	ExtBuilder::default().build().execute_with(|| {
		let caller_meter = first_frame_meter_with_ethereum_limits(u64::MAX.into(), Weight::zero());
		let share = ethereum_gas_left(&caller_meter)
			.saturating_sub(&stipend_price())
			.apply_eip_150(eip_150::Rule::Apply);
		let callee_gas_for = |requested_gas: BalanceOf<Test>| {
			let callee_meter = caller_meter
				.new_nested(&CallResources::Ethereum { gas: requested_gas, add_stipend: true })
				.unwrap();
			ethereum_gas_left(&callee_meter)
		};

		// Just below its share, the requested gas plus the stipend is more than the share.
		let below_share = share.to_ethereum_gas().unwrap() - 1;
		assert_eq!(
			callee_gas_for(below_share),
			SignedGas::from_ethereum_gas(below_share).saturating_add(&stipend_price()),
		);
		let above_share = share.to_ethereum_gas().unwrap() + 1;
		assert_eq!(callee_gas_for(above_share), share.saturating_add(&stipend_price()));
	});
}

/// A value call gets the weight the gas it requests pays for, up to its 63/64 share, plus the
/// stipend's weight.
#[test]
fn substrate_execution_value_call_gets_requested_gas_up_to_its_share_plus_stipend() {
	ExtBuilder::default().build().execute_with(|| {
		let stipend_weight = stipend_weight();
		// Proof size is left out, since the callee's share of it is rounded down to whole bytes.
		let weight_limit = Weight::from_parts(WEIGHT_LIMIT.ref_time(), 0);
		let new_callee_meter = |caller_weight_limit: Weight,
		                        callee_resources: CallResources<Test>| {
			TransactionMeter::<Test>::new_from_limits(caller_weight_limit, 1_000_000)
				.unwrap()
				.new_nested(&CallResources::NoLimits)
				.unwrap()
				.new_nested(&callee_resources)
				.unwrap()
		};
		// A call without a limit gets its whole share.
		let share = new_callee_meter(weight_limit, CallResources::NoLimits).eth_gas_left().unwrap();

		// A value call takes the stipend out of its caller's weight before the 63/64 rule, so its
		// caller gets one stipend more, and both calls get the same share.
		let assert_call_requesting_gets =
			|requested_gas: BalanceOf<Test>, expected_gas: BalanceOf<Test>| {
				let callee_meter_with_value = new_callee_meter(
					weight_limit + stipend_weight,
					CallResources::Ethereum { gas: requested_gas, add_stipend: true },
				);
				let callee_meter_without_value = new_callee_meter(
					weight_limit,
					CallResources::Ethereum { gas: requested_gas, add_stipend: false },
				);
				assert_eq!(callee_meter_without_value.eth_gas_left().unwrap(), expected_gas);
				assert_eq!(
					callee_meter_with_value.weight_left().unwrap(),
					callee_meter_without_value.weight_left().unwrap() + stipend_weight,
					"requested gas {requested_gas}",
				);
				assert_eq!(
					callee_meter_with_value.deposit_left(),
					callee_meter_without_value.deposit_left(),
					"requested gas {requested_gas}",
				);
			};
		assert_call_requesting_gets(share / 2, share / 2);
		assert_call_requesting_gets(share * 2, share);
	});
}

/// A value call without gas gets only the stipend's gas, whether its caller has one stipend left or
/// many. With one stipend left, it can use only the stipend's weight, and with many, the weight the
/// stipend's gas pays for.
#[test_case(1 ; "one stipend left")]
#[test_case(1000 ; "many stipends left")]
fn ethereum_execution_value_call_without_gas_gets_only_the_stipend(stipends_left: u64) {
	use crate::evm::fees::InfoT;

	ExtBuilder::default().build().execute_with(|| {
		let stipend_weight = stipend_weight();
		let root_meter = TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
			eth_gas_limit: u64::MAX.into(),
			weight_limit: stipend_weight * stipends_left,
			eth_tx_info: EthTxInfo::new(0, Weight::zero()),
			authorization_deposit: Default::default(),
		})
		.unwrap();
		let caller_meter = root_meter.new_nested(&CallResources::NoLimits).unwrap();

		let callee_meter = caller_meter
			.new_nested(&CallResources::Ethereum { gas: 0, add_stipend: true })
			.unwrap();
		assert_eq!(callee_meter.eth_gas_left().unwrap(), stipend_gas());
		// With one stipend left, the callee's weight limit runs out first. With more, its gas does.
		if stipends_left == 1 {
			assert_eq!(callee_meter.weight_left().unwrap(), stipend_weight);
		} else {
			let weight_the_stipend_price_pays_for =
				<Test as Config>::FeeInfo::fee_to_weight(stipend_price().to_weight_fee().unwrap());
			assert_eq!(callee_meter.weight_left().unwrap(), weight_the_stipend_price_pays_for);
		}
	});
}

/// A value call without gas gets only the stipend's weight, whether its caller has one stipend
/// left or many.
#[test_case(1 ; "one stipend left")]
#[test_case(1000 ; "many stipends left")]
fn substrate_execution_value_call_without_gas_gets_only_the_stipend(stipends_left: u64) {
	ExtBuilder::default().build().execute_with(|| {
		let stipend_weight = stipend_weight();
		let root_meter =
			TransactionMeter::<Test>::new_from_limits(stipend_weight * stipends_left, 1_000)
				.unwrap();
		let caller_meter = root_meter.new_nested(&CallResources::NoLimits).unwrap();

		let callee_meter = caller_meter
			.new_nested(&CallResources::Ethereum { gas: 0, add_stipend: true })
			.unwrap();
		assert_eq!(callee_meter.weight_left().unwrap(), stipend_weight);
	});
}

/// After a value call, the caller's weight required is the least weight limit that still covers
/// the weight the callee required.
#[test_matrix(
	[
		|weight_limit| TransactionLimits::WeightAndDeposit { weight_limit, deposit_limit: 1_000 },
		|weight_limit| TransactionLimits::EthereumGas {
			eth_gas_limit: u64::MAX.into(),
			weight_limit,
			eth_tx_info: EthTxInfo::new(0, Weight::zero()),
			authorization_deposit: Default::default(),
		}
	],
	[0, 10, 100]
)]
fn weight_required_for_a_value_call_is_the_least_limit_covering_the_callee(
	transaction_limits: fn(Weight) -> TransactionLimits<Test>,
	stipends_used: u64,
) {
	ExtBuilder::default().build().execute_with(|| {
		let stipend_weight = stipend_weight();
		let value_call_resources =
			CallResources::<Test>::Ethereum { gas: u64::MAX.into(), add_stipend: true };
		let new_caller_meter = |weight_limit| {
			TransactionMeter::<Test>::new(transaction_limits(weight_limit))
				.unwrap()
				.new_nested(&CallResources::NoLimits)
				.unwrap()
		};

		// A high enough weight limit so that the callee's charge succeeds in every case tested.
		let mut caller_meter = new_caller_meter(stipend_weight * 1000);
		let mut callee_meter = caller_meter.new_nested(&value_call_resources).unwrap();
		callee_meter
			.charge_weight_token(TestToken(stipend_weight.ref_time() * stipends_used, 0))
			.unwrap();
		let callee_weight_required = callee_meter.weight_required();
		caller_meter.absorb_weight_meter_only(callee_meter);
		let caller_weight_required = caller_meter.weight_required();

		let caller_limit_covers_callee = |weight_limit| {
			new_caller_meter(weight_limit).new_nested(&value_call_resources).is_ok_and(
				|callee_meter| callee_meter.weight_left().unwrap().all_gte(callee_weight_required),
			)
		};
		assert!(
			caller_limit_covers_callee(caller_weight_required),
			"the weight required must suffice"
		);
		assert!(
			!caller_limit_covers_callee(caller_weight_required - Weight::from_parts(1, 0)),
			"less ref_time than the weight required must not suffice"
		);
	});
}

/// When proof size is the larger cost of the transaction, a value call without gas gives its
/// callee the stipend's price as gas, and the callee can spend the stipend's weight.
#[test]
fn ethereum_execution_value_call_without_gas_gets_the_stipend_price_when_proof_size_costs_more() {
	ExtBuilder::default().build().execute_with(|| {
		let stipend_weight = stipend_weight();
		let caller_meter =
			first_frame_meter_with_ethereum_limits(u64::MAX.into(), LARGE_PROOF_SIZE);
		let mut callee_meter = caller_meter
			.new_nested(&CallResources::Ethereum { gas: 0, add_stipend: true })
			.unwrap();

		assert_eq!(ethereum_gas_left(&callee_meter), stipend_price());
		callee_meter
			.charge_weight_token(TestToken(stipend_weight.ref_time(), stipend_weight.proof_size()))
			.unwrap();
	});
}

/// A value call gets all the gas its caller has left when that is less than the stipend's price.
/// A caller that can pay for the stipend's weight can have less than the price left when proof
/// size is the larger cost of the transaction.
#[test_case(0 ; "without gas")]
#[test_case(u64::MAX ; "with all its gas")]
fn ethereum_execution_value_call_gets_all_the_gas_of_a_caller_with_less_than_the_stipend_price(
	requested_gas: u64,
) {
	ExtBuilder::default().build().execute_with(|| {
		let consumed_gas = super::math::ethereum_execution::total_consumed_gas(
			&first_frame_meter_with_ethereum_limits(u64::MAX.into(), LARGE_PROOF_SIZE),
			&EthTxInfo::new(0, Weight::zero()),
		);
		// Rounding each part up, not the sum, can leave the caller the stipend's price.
		let caller_meter = first_frame_meter_with_ethereum_limits(
			consumed_gas.saturating_add(&stipend_price()).to_ethereum_gas().unwrap() - 1,
			LARGE_PROOF_SIZE,
		);
		let caller_gas_left = ethereum_gas_left(&caller_meter);
		assert!(
			caller_gas_left.to_weight_fee().unwrap() < stipend_price().to_weight_fee().unwrap()
		);
		let callee_meter = caller_meter
			.new_nested(&CallResources::Ethereum { gas: requested_gas.into(), add_stipend: true })
			.unwrap();

		assert_eq!(ethereum_gas_left(&callee_meter), caller_gas_left);
	});
}

/// The callee of a value call can spend all its gas, the stipend's included, on storage deposit.
#[test_case(
	CallResources::WeightDeposit { weight: Weight::MAX, deposit_limit: u128::MAX } ;
	"caller with a deposit limit"
)]
fn ethereum_execution_value_callee_can_spend_all_its_gas_on_deposit(
	caller_resources: CallResources<Test>,
) {
	ExtBuilder::default().build().execute_with(|| {
		let stipend_weight = stipend_weight();
		let root_meter = TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
			eth_gas_limit: 10 * stipend_gas(),
			weight_limit: Weight::MAX,
			eth_tx_info: EthTxInfo::new(0, Weight::zero()),
			authorization_deposit: Default::default(),
		})
		.unwrap();
		let mut caller_meter = root_meter.new_nested(&caller_resources).unwrap();
		// Using weight lowers the caller's gas but not its deposit limit, so the callee's deposit
		// limit follows its gas.
		caller_meter
			.charge_weight_token(TestToken(stipend_weight.ref_time(), stipend_weight.proof_size()))
			.unwrap();
		let callee_meter = caller_meter
			.new_nested(&CallResources::Ethereum { gas: u64::MAX.into(), add_stipend: true })
			.unwrap();

		assert_eq!(
			callee_meter.deposit_left(),
			ethereum_gas_left(&callee_meter).to_adjusted_deposit_charge(),
			"the callee must be able to spend all its gas on storage deposit",
		);
	});
}

/// A value call from a frame that is over its deposit limit and has less than one stipend of
/// weight left fails with `StorageDepositLimitExhausted`, not `OutOfGas`.
#[test_case(
	TransactionLimits::WeightAndDeposit { weight_limit: Weight::MAX, deposit_limit: u128::MAX }
	; "substrate execution"
)]
#[test_case(
	TransactionLimits::EthereumGas {
		eth_gas_limit: u64::MAX.into(),
		weight_limit: Weight::MAX,
		eth_tx_info: EthTxInfo::new(0, Weight::zero()),
		authorization_deposit: Default::default(),
	}
	; "ethereum execution"
)]
fn value_call_checks_the_deposit_limit_before_the_stipend(
	transaction_limits: TransactionLimits<Test>,
) {
	ExtBuilder::default().build().execute_with(|| {
		let stipend_weight = stipend_weight();
		let deposit_limit = 1_000;
		let mut caller_meter = TransactionMeter::<Test>::new(transaction_limits)
			.unwrap()
			.new_nested(&CallResources::NoLimits)
			.unwrap()
			.new_nested(&CallResources::WeightDeposit {
				weight: stipend_weight - Weight::from_parts(1, 0),
				deposit_limit,
			})
			.unwrap();
		caller_meter.charge_deposit(&StorageDeposit::Charge(deposit_limit + 1)).unwrap();

		assert_eq!(
			caller_meter
				.new_nested(&CallResources::Ethereum { gas: 0, add_stipend: true })
				.err(),
			Some(Error::<Test>::StorageDepositLimitExhausted.into())
		);
	});
}

/// A call from a frame that has run out of gas and is over its deposit limit fails with
/// `OutOfGas`, not `StorageDepositLimitExhausted`.
#[test]
fn ethereum_execution_call_checks_the_gas_before_the_deposit_limit() {
	ExtBuilder::default().build().execute_with(|| {
		let deposit_limit = 1_000;
		let mut caller_meter = TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
			eth_gas_limit: u64::MAX.into(),
			weight_limit: Weight::MAX,
			eth_tx_info: EthTxInfo::new(0, Weight::zero()),
			authorization_deposit: Default::default(),
		})
		.unwrap()
		.new_nested(&CallResources::NoLimits)
		.unwrap()
		.new_nested(&CallResources::WeightDeposit {
			weight: Weight::from_parts(10_000, 0),
			deposit_limit,
		})
		.unwrap();
		// A nested frame records a charge even when it fails, so the caller is both out of gas
		// and over its deposit limit.
		assert_eq!(
			caller_meter.charge_deposit(&StorageDeposit::Charge(u64::MAX.into())),
			Err(Error::<Test>::OutOfGas.into())
		);

		assert_eq!(
			caller_meter.new_nested(&CallResources::NoLimits).err(),
			Some(Error::<Test>::OutOfGas.into())
		);
	});
}

#[test]
fn catch_constructor_test() {
	use crate::{evm::*, tracing::trace};
	use frame_support::assert_ok;

	let (code, _) = compile_module_with_type("CatchConstructorTest", FixtureType::Solc).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 10_000_000_000_000);

		let Contract { addr: test_address, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let first_estimate = crate::Pallet::<Test>::dry_run_eth_transact(
			GenericTransaction {
				from: Some(ALICE_ADDR),
				to: Some(test_address),
				input: CatchConstructorTest::tryCatchNewContractCall { _owner: [0u8; 20].into() }
					.abi_encode()
					.into(),
				..Default::default()
			},
			None,
			true,
			None,
		);

		assert_ok!(first_estimate.as_ref());

		let second_estimate = crate::Pallet::<Test>::dry_run_eth_transact(
			GenericTransaction {
				from: Some(ALICE_ADDR),
				to: Some(test_address),
				gas: Some(first_estimate.unwrap().eth_gas.into()),
				input: CatchConstructorTest::tryCatchNewContractCall { _owner: [0u8; 20].into() }
					.abi_encode()
					.into(),
				..Default::default()
			},
			None,
			true,
			None,
		);

		assert_ok!(second_estimate);

		let make_call = |eth_gas_limit: u128| {
			builder::bare_call(test_address)
				.data(
					CatchConstructorTest::tryCatchNewContractCall { _owner: [0u8; 20].into() }
						.abi_encode(),
				)
				.transaction_limits(crate::TransactionLimits::EthereumGas {
					eth_gas_limit: eth_gas_limit.into(),
					weight_limit: Weight::MAX,
					eth_tx_info: crate::EthTxInfo::new(0, Default::default()),
					authorization_deposit: Default::default(),
				})
				.build()
		};

		let results = make_call(u128::MAX);

		let mut tracer =
			CallTracer::new(CallTracerConfig { with_logs: true, only_top_call: false });

		trace(&mut tracer, || {
			let results = make_call(
				results
					.gas_consumed
					.saturating_add(<Test as pallet_balances::Config>::ExistentialDeposit::get()),
			);
			assert_ok!(results.result);
		});
		let gas_trace = tracer.collect_trace().unwrap();
		assert_eq!("revert: invalid address", gas_trace.calls[0].revert_reason.as_ref().unwrap());
	});
}

#[test]
fn dry_run_bounded_execution_runs_out_of_gas() {
	use crate::evm::*;
	use pallet_revive_fixtures::Fibonacci;

	let (code, _) = compile_module_with_type("Fibonacci", FixtureType::Solc).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 10_000_000_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let result = crate::Pallet::<Test>::dry_run_eth_transact(
			GenericTransaction {
				from: Some(ALICE_ADDR),
				to: Some(addr),
				input: Fibonacci::fibCall { n: 100u64 }.abi_encode().into(),
				..Default::default()
			},
			None,
			true,
			None,
		);

		let err = result.expect_err("fib(100) should run out of gas");
		assert!(
			matches!(&err, crate::EthTransactError::Message(msg) if msg.contains("OutOfGas")),
			"expected OutOfGas error, got: {err:?}"
		);
	});
}

/// Regression test for proxy contract delegatecall with large deposit limits.
///
/// When deposit_left is very large (u128::MAX in production), remaining_gas becomes huge,
/// causing ratio = gas_limit / remaining_gas ≈ 0. This resulted in nested calls receiving
/// almost no weight. The fix caps remaining_gas to u64::MAX since Ethereum gas is u64.
#[test]
fn substrate_nesting_with_large_deposit_and_max_gas_request() {
	use super::math::substrate_execution;

	ExtBuilder::default()
		.with_next_fee_multiplier(FixedU128::from_rational(1, 5))
		.build()
		.execute_with(|| {
			let weight_limit = Weight::from_parts(1_000_000_000, 10_000);
			let deposit_limit: u128 = u64::MAX as _;

			let mut root_meter =
				substrate_execution::new_root::<Test>(weight_limit, deposit_limit).unwrap();

			root_meter.charge_weight_token(TestToken(1000, 100)).unwrap();
			root_meter.charge_deposit(&StorageDeposit::Charge(1000)).unwrap();

			let weight_left_before = root_meter.weight_left().unwrap();
			let nested = root_meter
				.new_nested(&CallResources::Ethereum { gas: u64::MAX as _, add_stipend: false })
				.unwrap();

			let nested_weight_left = nested.weight_left().unwrap();
			assert!(nested_weight_left.eq(&weight_left_before));
		});
}

/// Regression test: a net-refund `authorization_deposit` (pure-revoke EIP-7702 tx) must increase
/// the available deposit budget, not be silently clamped to zero.
#[test]
fn authorization_deposit_refund_increases_budget() {
	let gas_scale: u128 = <Test as Config>::GasScale::get().into();
	let eth_gas_limit: BalanceOf<Test> = 5_000_000_000u128 / gas_scale;
	let eth_tx_info = EthTxInfo::<Test>::new(0, Weight::from_parts(1_000_000_000, 2_000));

	let mk = |auth: StorageDeposit<BalanceOf<Test>>| {
		ExtBuilder::default()
			.with_next_fee_multiplier(FixedU128::from_rational(1, 5))
			.build()
			.execute_with(|| {
				TransactionMeter::<Test>::new(TransactionLimits::EthereumGas {
					eth_gas_limit,
					weight_limit: Weight::MAX,
					eth_tx_info: eth_tx_info.clone(),
					authorization_deposit: auth,
				})
				.unwrap()
				.deposit_left()
				.unwrap()
			})
	};

	let baseline = mk(StorageDeposit::Charge(0));
	let charged = mk(StorageDeposit::Charge(1_000));
	let refunded = mk(StorageDeposit::Refund(1_000));

	assert_eq!(
		baseline.saturating_sub(charged),
		1_000,
		"charge must reduce budget by exactly the amount"
	);
	assert_eq!(
		refunded.saturating_sub(baseline),
		1_000,
		"refund must increase budget by exactly the amount"
	);
}
