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

//! Tests for the [`PGasDeposit`] storage-deposit backend.

use crate::{
	AccountInfo, AccountInfoOf, BalanceWithDust, Code, Config, ContractInfo, DeletionQueue, Error,
	FreezeReason, H160, HoldReason, NativeDepositOf,
	address::AddressMapper,
	deposit_payment::{Deposit, Funds},
	evm::fees::InfoT as _,
	storage::AccountType,
	test_utils::{
		ALICE, BOB, BOB_ADDR, CHARLIE, DJANGO_ADDR,
		builder::{BareCallBuilder, Contract},
	},
	tests::{
		Assets, AssetsFreezer, AssetsHolder, Balances, Contracts, ExtBuilder, PGAS_ASSET_ID,
		PGasRefundPercent, RuntimeOrigin, System, Test, builder,
		test_utils::{get_contract_checked, set_balance_with_dust},
	},
	weights::WeightInfo,
};
use alloy_core::{
	primitives::{Address, U256},
	sol_types::SolCall,
};
use frame_support::{
	assert_err, assert_ok,
	traits::{
		OnIdle,
		fungible::{Balanced as _, Inspect as _, InspectHold, Mutate as _},
		tokens::{
			Fortitude, Precision, Preservation,
			fungibles::{
				Inspect as FungiblesInspect, InspectFreeze as FungiblesInspectFreeze,
				InspectHold as _, Mutate as FungiblesMutate,
			},
		},
	},
	weights::{Weight, WeightMeter},
};
use pallet_revive_fixtures::{
	ClearableContributorFactory, ClearableContributorStorage, FixtureType, MultiContributorStorage,
	compile_module, compile_module_with_type,
};
use pretty_assertions::assert_eq;
use sp_runtime::{AccountId32, DispatchResult};
use test_case::test_case;

/// Full observable state snapshot for a (payer, contract) pair.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct State {
	/// Payer's free native currency balance.
	payer_native: u128,
	/// Payer's free PGAS balance.
	payer_pgas: u128,
	/// Native currency currently held on the contract.
	contract_native_held: u128,
	/// PGAS currently held on the contract.
	contract_pgas_held: u128,
	/// `NativeDepositOf[contract][payer]`: the payer's outstanding native-currency
	native_entitlement: u128,
}

fn snapshot(payer: &AccountId32, contract: &AccountId32) -> State {
	let hold = HoldReason::StorageDepositReserve.into();
	State {
		payer_native: Balances::free_balance(payer),
		payer_pgas: Assets::balance(PGAS_ASSET_ID, payer),
		contract_native_held: Balances::balance_on_hold(&hold, contract),
		contract_pgas_held: AssetsHolder::balance_on_hold(PGAS_ASSET_ID, &hold, contract),
		native_entitlement: NativeDepositOf::<Test>::get(contract, payer),
	}
}

/// One charge with the state expected immediately afterwards.
struct Charge {
	/// Payer account.
	payer: AccountId32,
	/// Amount to charge.
	amount: u128,
	/// Expected state for the payer and contract right after the charge lands.
	expected: State,
}

/// Initial balances for one account.
struct AccountSetup {
	account: AccountId32,
	native: u128,
	pgas: u128,
}

/// A full scenario: initial balances, a sequence of charges, then one refund.
struct TestCase {
	/// Starting balances.
	accounts: Vec<AccountSetup>,
	/// Sequential charges applied to the contract account.
	charges: Vec<Charge>,
	/// Refund recipient and amount.
	refund: (AccountId32, u128),
	/// Expected states keyed by account after the refund.
	expected_after_refund: Vec<(AccountId32, State)>,
}

fn charge_and_hold(from: &AccountId32, to: &AccountId32, amount: u128) -> DispatchResult {
	<<Test as Config>::Deposit as Deposit<Test>>::charge_and_hold(
		HoldReason::StorageDepositReserve,
		Funds::Balance(from),
		to,
		amount,
	)
}

fn refund_on_hold(from: &AccountId32, to: &AccountId32, amount: u128) -> DispatchResult {
	<<Test as Config>::Deposit as Deposit<Test>>::refund_on_hold(
		HoldReason::StorageDepositReserve,
		from,
		Funds::Balance(to),
		amount,
	)
}

/// Sets up `contract` the way instantiation does before any deposit is charged: the provider and
/// the consumer reference of the pallet keep the account alive, and the deposit backend sets up
/// its balance state. The account holds no native currency.
fn init_contract(contract: &AccountId32) -> DispatchResult {
	System::inc_providers(contract);
	System::inc_consumers(contract)?;
	<<Test as Config>::Deposit as Deposit<Test>>::init_contract(contract)
}

fn run(TestCase { accounts, charges, refund, expected_after_refund }: TestCase) {
	let pgas_balances = accounts
		.iter()
		.filter(|account| account.pgas > 0)
		.map(|account| (account.account.clone(), account.pgas))
		.collect();

	ExtBuilder::default()
		.with_pgas_balances(pgas_balances)
		.build()
		.execute_with(|| {
			for AccountSetup { account, native, .. } in accounts {
				Balances::set_balance(&account, native);
			}
			// Set up the contract account the way contract creation does.
			assert_ok!(init_contract(&BOB));

			for (i, charge) in charges.iter().enumerate() {
				assert_ok!(charge_and_hold(&charge.payer, &BOB, charge.amount));
				assert_eq!(snapshot(&charge.payer, &BOB), charge.expected, "after charge {i}");
			}

			assert_ok!(refund_on_hold(&BOB, &refund.0, refund.1));
			for (payer, expected) in expected_after_refund {
				assert_eq!(snapshot(&payer, &BOB), expected, "after refund for {payer:?}");
			}
		});
}

/// Native-only: ALICE has no PGAS, so the 100-unit hold is fully backed by native currency
/// and [`NativeDepositOf`] tracks it; the refund returns the native currency.
#[test]
fn pay_native_refund_native() {
	run(TestCase {
		accounts: vec![AccountSetup { account: ALICE, native: 1_000, pgas: 0 }],
		charges: vec![Charge {
			payer: ALICE,
			amount: 100,
			expected: State {
				payer_native: 900,
				contract_native_held: 100,
				native_entitlement: 100,
				..State::default()
			},
		}],
		refund: (ALICE, 100),
		expected_after_refund: vec![(ALICE, State { payer_native: 1_000, ..State::default() })],
	});
}

/// PGAS-only: ALICE's PGAS covers the hold, so native currency is untouched and no
/// entitlement is recorded; the refund returns PGAS (at `PGasRefundPercent`).
#[test]
fn pay_pgas_refund_pgas() {
	run(TestCase {
		accounts: vec![AccountSetup { account: ALICE, native: 1_000, pgas: 1_000 }],
		charges: vec![Charge {
			payer: ALICE,
			amount: 100,
			expected: State {
				payer_native: 1_000,
				payer_pgas: 900,
				contract_pgas_held: 100,
				..State::default()
			},
		}],
		refund: (ALICE, 100),
		expected_after_refund: vec![(
			ALICE,
			State { payer_native: 1_000, payer_pgas: 910, ..State::default() },
		)],
	});
}

/// Mixed: first charge (40) fits into ALICE's 100 PGAS; second charge (80)
/// exceeds remaining PGAS (60) so falls back to native currency in full. Refund pays native
/// first (capped by the entitlement), then PGAS for the remainder.
#[test]
fn pay_mixed_refund_mixed() {
	run(TestCase {
		accounts: vec![AccountSetup { account: ALICE, native: 1_000, pgas: 100 }],
		charges: vec![
			Charge {
				payer: ALICE,
				amount: 40,
				expected: State {
					payer_native: 1_000,
					payer_pgas: 60,
					contract_pgas_held: 40,
					..State::default()
				},
			},
			Charge {
				payer: ALICE,
				amount: 80,
				expected: State {
					payer_native: 920,
					payer_pgas: 60,
					contract_native_held: 80,
					contract_pgas_held: 40,
					native_entitlement: 80,
				},
			},
		],
		refund: (ALICE, 120),
		expected_after_refund: vec![(
			ALICE,
			State { payer_native: 1_000, payer_pgas: 64, ..State::default() },
		)],
	});
}

/// Sub-ED hold: charge 50 PGAS with PGAS ED = 100, then refund — the 10% refund (5) credits
/// ALICE and the rest (45) is burned. `burn_held` should not reject the sub-ED hold.
#[test]
fn burn_held_on_sub_ed_hold_works() {
	ExtBuilder::default()
		.with_pgas_min_balance(100)
		.with_pgas_balances(vec![(ALICE, 1_000)])
		.build()
		.execute_with(|| {
			Balances::set_balance(&ALICE, 1_000);
			assert_ok!(init_contract(&BOB));

			// PGAS branch: 50 transferred on top of the ED minted by `init_contract`.
			assert_ok!(charge_and_hold(&ALICE, &BOB, 50));
			assert_eq!(
				snapshot(&ALICE, &BOB),
				State {
					payer_native: 1_000,
					payer_pgas: 950,
					contract_pgas_held: 50,
					..State::default()
				},
				"after sub-ED charge",
			);

			// Refund: 10% of 50 = 5 goes to ALICE, 45 is burned via burn_held.
			assert_ok!(refund_on_hold(&BOB, &ALICE, 50));
			assert_eq!(
				snapshot(&ALICE, &BOB),
				State { payer_native: 1_000, payer_pgas: 955, ..State::default() },
				"after refund (5 refunded, 45 burned)",
			);
		});
}

/// Partial sub-ED refund: charge 50 PGAS (below PGAS ED = 100), refund 20. Expect 2 refunded
/// to ALICE, 18 burned, 30 still held.
#[test]
fn burn_held_on_sub_ed_hold_partial_refund() {
	ExtBuilder::default()
		.with_pgas_min_balance(100)
		.with_pgas_balances(vec![(ALICE, 1_000)])
		.build()
		.execute_with(|| {
			Balances::set_balance(&ALICE, 1_000);
			assert_ok!(init_contract(&BOB));

			assert_ok!(charge_and_hold(&ALICE, &BOB, 50));
			assert_ok!(refund_on_hold(&BOB, &ALICE, 20));
			assert_eq!(
				snapshot(&ALICE, &BOB),
				State {
					payer_native: 1_000,
					payer_pgas: 952,
					contract_pgas_held: 30,
					..State::default()
				},
				"after partial refund (2 refunded, 18 burned, 30 still held)",
			);
		});
}

/// `init_contract` mints the PGAS ED into the contract and leaves the native currency alone.
/// `destroy_contract` is its exact inverse: the PGAS total issuance returns to its starting
/// value. The native total and inactive issuance never move.
#[test]
fn init_and_destroy_contract_round_trip() {
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let native_total_before = Balances::total_issuance();
		let native_inactive_before = Balances::inactive_issuance();
		let pgas_total_before = Assets::total_issuance(PGAS_ASSET_ID);
		let pgas_ed = Assets::minimum_balance(PGAS_ASSET_ID);

		assert_ok!(init_contract(&BOB));

		assert_eq!(Balances::total_balance(&BOB), 0, "BOB holds no native currency");
		assert_eq!(Balances::total_issuance(), native_total_before);
		assert_eq!(Balances::inactive_issuance(), native_inactive_before);
		assert_eq!(Assets::balance(PGAS_ASSET_ID, &BOB), pgas_ed);
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_total_before + pgas_ed);

		assert_ok!(<<Test as Config>::Deposit as Deposit<Test>>::destroy_contract(&BOB));

		assert_eq!(Balances::total_balance(&BOB), 0);
		assert_eq!(Assets::balance(PGAS_ASSET_ID, &BOB), 0);
		assert_eq!(Balances::total_issuance(), native_total_before);
		assert_eq!(Balances::inactive_issuance(), native_inactive_before);
		assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), pgas_total_before);
	});
}

/// After `init_contract`, the contract has a PGAS asset account with at least the PGAS ED,
/// so a sub-ED PGAS transfer into it succeeds (would normally fail because transfers below the
/// asset's ED to a fresh account get rejected).
#[test]
fn minted_contract_can_receive_sub_ed_pgas() {
	ExtBuilder::default()
		.with_pgas_min_balance(100)
		.with_pgas_balances(vec![(ALICE, 1_000)])
		.build()
		.execute_with(|| {
			Balances::set_balance(&ALICE, 1_000);
			assert_ok!(init_contract(&BOB));

			assert_eq!(Assets::balance(PGAS_ASSET_ID, &BOB), 100);

			assert_ok!(<Assets as FungiblesMutate<_>>::transfer(
				PGAS_ASSET_ID,
				&ALICE,
				&BOB,
				30,
				Preservation::Preserve,
			));
			assert_eq!(Assets::balance(PGAS_ASSET_ID, &BOB), 130);
			assert_eq!(Assets::balance(PGAS_ASSET_ID, &ALICE), 970);
		});
}

/// A contract account that holds no native currency takes a native deposit of any size. The
/// deposit goes on hold directly, so the free balance of the account stays zero and never has to
/// reach the existential deposit. The hold depends on the references of the pallet. The
/// refund returns the whole deposit and leaves the account without any native currency again.
#[test_case(10; "below the existential deposit")]
#[test_case(50; "equal to the existential deposit")]
#[test_case(70; "above the existential deposit")]
fn contract_without_native_balance_takes_native_deposit(amount: u128) {
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let hold = HoldReason::StorageDepositReserve.into();
		Balances::set_balance(&ALICE, 1_000);
		assert_ok!(init_contract(&BOB));
		let issuance = Balances::total_issuance();

		assert_ok!(charge_and_hold(&ALICE, &BOB, amount));
		assert_eq!(Balances::balance(&ALICE), 1_000 - amount);
		assert_eq!(Balances::balance(&BOB), 0);
		assert_eq!(Balances::balance_on_hold(&hold, &BOB), amount);
		assert_eq!(NativeDepositOf::<Test>::get(&BOB, &ALICE), amount);
		assert_eq!(
			(System::providers(&BOB), System::consumers(&BOB)),
			(1, 2),
			"the pallet provides for and consumes the account, and the hold consumes it as well",
		);

		assert_ok!(refund_on_hold(&BOB, &ALICE, amount));
		assert_eq!(Balances::balance(&ALICE), 1_000);
		assert_eq!(Balances::total_balance(&BOB), 0);
		assert_eq!(NativeDepositOf::<Test>::get(&BOB, &ALICE), 0);
		assert_eq!((System::providers(&BOB), System::consumers(&BOB)), (1, 1));
		assert_eq!(Balances::total_issuance(), issuance);
	});
}

/// The same for an Ethereum transaction, where the deposit comes out of the prepaid fee and
/// the refund goes back into it. The fee is a credit, and a credit only turns into a hold
/// through a free balance. A deposit the contract account cannot take as free balance passes
/// through the pallet account, which keeps its own balance.
#[test_case(10; "below the existential deposit")]
#[test_case(50; "equal to the existential deposit")]
#[test_case(70; "above the existential deposit")]
fn contract_without_native_balance_takes_native_deposit_from_tx_fee(amount: u128) {
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let hold = HoldReason::StorageDepositReserve.into();
		let pallet_account = crate::Pallet::<Test>::account_id();
		Balances::set_balance(&pallet_account, 50);
		<Test as Config>::FeeInfo::deposit_txfee(Balances::issue(1_000));
		assert_ok!(init_contract(&BOB));
		let issuance = Balances::total_issuance();

		assert_ok!(<<Test as Config>::Deposit as Deposit<Test>>::charge_and_hold(
			HoldReason::StorageDepositReserve,
			Funds::TxFee(&ALICE),
			&BOB,
			amount,
		));
		assert_eq!(<Test as Config>::FeeInfo::remaining_txfee(), 1_000 - amount);
		assert_eq!(Balances::balance(&BOB), 0);
		assert_eq!(Balances::balance_on_hold(&hold, &BOB), amount);
		assert_eq!(NativeDepositOf::<Test>::get(&BOB, &ALICE), amount);
		assert_eq!(Balances::total_balance(&pallet_account), 50);

		assert_ok!(<<Test as Config>::Deposit as Deposit<Test>>::refund_on_hold(
			HoldReason::StorageDepositReserve,
			&BOB,
			Funds::TxFee(&ALICE),
			amount,
		));
		assert_eq!(<Test as Config>::FeeInfo::remaining_txfee(), 1_000);
		assert_eq!(Balances::total_balance(&BOB), 0);
		assert_eq!(NativeDepositOf::<Test>::get(&BOB, &ALICE), 0);
		assert_eq!(Balances::total_balance(&pallet_account), 50);
		assert_eq!((System::providers(&BOB), System::consumers(&BOB)), (1, 1));
		assert_eq!(Balances::total_issuance(), issuance);
	});
}

/// The hold helpers of the currency refuse an amount that would leave the free balance of the
/// receiving account below the existential deposit, although the amount goes on hold and never
/// becomes free balance. This is why the native backend does not use them for a contract account
/// that holds no native currency. The hold itself only needs a provider reference.
#[test]
fn currency_hold_helpers_require_the_existential_deposit() {
	use frame_support::traits::fungible::{MutateHold, UnbalancedHold};
	use sp_runtime::TokenError;

	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let hold: <Test as Config>::RuntimeHoldReason = HoldReason::StorageDepositReserve.into();
		Balances::set_balance(&ALICE, 1_000);
		let transfer_and_hold = |amount| {
			Balances::transfer_and_hold(
				&hold,
				&ALICE,
				&BOB,
				amount,
				Precision::Exact,
				Preservation::Preserve,
				Fortitude::Polite,
			)
		};

		// Without a provider reference the account cannot have a hold at all.
		assert_err!(transfer_and_hold(70), TokenError::CannotCreateHold);

		System::inc_providers(&BOB);
		assert_err!(transfer_and_hold(10), TokenError::CannotCreate);
		assert_ok!(transfer_and_hold(70));
		assert_eq!(Balances::balance(&BOB), 0);
		assert_eq!(Balances::balance_on_hold(&hold, &BOB), 70);

		// Releasing less than the existential deposit into the free balance is refused as well.
		assert_err!(Balances::release(&hold, &BOB, 10, Precision::Exact), TokenError::CannotCreate);
		// The hold can grow and shrink by any amount when the free balance is not involved.
		assert_ok!(Balances::increase_balance_on_hold(&hold, &BOB, 10, Precision::Exact));
		assert_ok!(Balances::decrease_balance_on_hold(&hold, &BOB, 75, Precision::Exact));
		assert_eq!(Balances::balance_on_hold(&hold, &BOB), 5);
		assert_eq!(Balances::balance(&BOB), 0);
	});
}

/// A contract does not depend on the native balance of its account. The existential deposit
/// (ED) that the account receives with its first value transfer is ordinary free balance, like
/// the value. When the free balance is taken away, the account and the contract stay in place:
/// the references of the pallet keep the account alive, and the storage deposit stays on hold.
#[test]
fn contract_outlives_the_native_balance_of_its_account() {
	let (binary, _) = compile_module("dummy").unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let hold = HoldReason::StorageDepositReserve.into();
		Balances::set_balance(&ALICE, 1_000_000);
		let Contract { addr, account_id } = builder::bare_instantiate(Code::Upload(binary))
			.native_value(10)
			.build_and_unwrap_contract();
		assert_eq!(Balances::balance(&account_id), 50 + 10);
		let held = Balances::balance_on_hold(&hold, &account_id);
		assert!(held > 0);
		// One provider reference of the pallet and one for the free balance.
		assert_eq!(System::providers(&account_id), 2);

		assert_ok!(Balances::burn_from(
			&account_id,
			50 + 10,
			Preservation::Expendable,
			Precision::Exact,
			Fortitude::Force,
		));

		assert_eq!(Balances::balance(&account_id), 0);
		assert_eq!(Balances::balance_on_hold(&hold, &account_id), held);
		assert_eq!(System::providers(&account_id), 1);
		assert!(get_contract_checked(&addr).is_some());
	});
}

/// The PGAS ED minted by `init_contract` is NOT extractable: it is frozen under
/// [`FreezeReason::PGasMinBalance`]. Pallet-assets' `reducible_balance` returns
/// 0 even with the most permissive flags (`Preservation::Expendable`, `Fortitude::Force`),
/// because `untouchable = max(frozen - held, min_balance) = ED` whenever any freeze exists.
/// A direct transfer of even 1 unit is therefore rejected.
#[test]
fn minted_contract_pgas_ed_not_extractable_due_to_freeze() {
	let pgas_ed = 100u128;
	ExtBuilder::default().with_pgas_min_balance(pgas_ed).build().execute_with(|| {
		assert_ok!(<<Test as Config>::Deposit as Deposit<Test>>::init_contract(&BOB));

		// The ED sits in BOB's free balance and is fully frozen.
		assert_eq!(Assets::balance(PGAS_ASSET_ID, &BOB), pgas_ed);
		assert_eq!(
			<AssetsFreezer as FungiblesInspectFreeze<_>>::balance_frozen(
				PGAS_ASSET_ID,
				&FreezeReason::PGasMinBalance.into(),
				&BOB,
			),
			pgas_ed,
		);

		// Nothing is reducible, even under Expendable + Force.
		assert_eq!(
			<Assets as FungiblesInspect<_>>::reducible_balance(
				PGAS_ASSET_ID,
				&BOB,
				Preservation::Expendable,
				Fortitude::Force,
			),
			0,
			"the freeze pins the ED — Expendable/Force don't override it",
		);

		// A direct transfer of even 1 unit out of BOB is rejected.
		assert!(
			<Assets as FungiblesMutate<_>>::transfer(
				PGAS_ASSET_ID,
				&BOB,
				&ALICE,
				1,
				Preservation::Expendable,
			)
			.is_err(),
			"transfer of 1 unit must fail while the ED is frozen",
		);
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn terminate_keeps_native_deposits_of_pre_existing_contract(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("MultiContributorStorage", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		Balances::set_balance(&ALICE, 100_000_000_000);
		Balances::set_balance(&CHARLIE, 100_000_000_000);

		let Contract { addr, account_id } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		assert_ok!(
			builder::bare_call(addr)
				.data(MultiContributorStorage::growStorageCall {}.abi_encode())
				.build()
				.result,
		);
		assert_ok!(
			BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(CHARLIE), addr)
				.data(MultiContributorStorage::growStorageCall {}.abi_encode())
				.build()
				.result,
		);

		let alice_entry = NativeDepositOf::<Test>::get(&account_id, &ALICE);
		let charlie_entry = NativeDepositOf::<Test>::get(&account_id, &CHARLIE);
		assert!(alice_entry > 0);
		assert!(charlie_entry > 0);

		let hold: <Test as Config>::RuntimeHoldReason = HoldReason::StorageDepositReserve.into();
		let native_held = Balances::balance_on_hold(&hold, &account_id);
		assert_eq!(native_held, alice_entry + charlie_entry);
		let alice_before = Balances::balance(&ALICE);

		assert_ok!(
			builder::bare_call(addr)
				.data(
					MultiContributorStorage::terminateCall { beneficiary: DJANGO_ADDR.0.into() }
						.abi_encode(),
				)
				.build()
				.result,
		);

		assert!(get_contract_checked(&addr).is_some(), "contract should stay");
		assert_eq!(Balances::balance_on_hold(&hold, &account_id), native_held);
		assert_eq!(Balances::balance(&ALICE), alice_before, "nothing is refunded");
		assert_eq!(NativeDepositOf::<Test>::get(&account_id, &ALICE), alice_entry);
		assert_eq!(NativeDepositOf::<Test>::get(&account_id, &CHARLIE), charlie_entry);
		assert_eq!(DeletionQueue::<Test>::iter().count(), 0, "nothing is queued for deletion");
	});
}

/// Refunding a recipient with no [`NativeDepositOf`] credit on a contract whose deposit was
/// paid in native must not revert: the PGAS settlement path is capped at the (empty) PGAS hold
/// and is a no-op, leaving the original payer's native hold intact.
#[test]
fn refund_to_user_without_entitlement_does_not_revert() {
	let after_charge = State {
		payer_native: 900,
		contract_native_held: 100,
		native_entitlement: 100,
		..State::default()
	};
	run(TestCase {
		accounts: vec![AccountSetup { account: ALICE, native: 1_000, pgas: 0 }],
		charges: vec![Charge { payer: ALICE, amount: 100, expected: after_charge }],
		refund: (CHARLIE, 80),
		expected_after_refund: vec![(ALICE, after_charge)],
	});
}

/// Mixed native/PGAS holds must not revert when a PGAS-routed refund request exceeds the
/// contract's PGAS hold. PGAS settlement is capped to the PGAS actually held, and unrelated
/// native entitlements stay with their original contributor.
#[test]
fn mixed_native_pgas_refund_caps_pgas_without_reverting() {
	run(TestCase {
		accounts: vec![
			AccountSetup { account: ALICE, native: 1_000, pgas: 0 },
			AccountSetup { account: CHARLIE, native: 1_000, pgas: 1_000 },
		],
		charges: vec![
			Charge {
				payer: ALICE,
				amount: 100,
				expected: State {
					payer_native: 900,
					contract_native_held: 100,
					native_entitlement: 100,
					..State::default()
				},
			},
			Charge {
				payer: CHARLIE,
				amount: 40,
				expected: State {
					payer_native: 1_000,
					payer_pgas: 960,
					contract_native_held: 100,
					contract_pgas_held: 40,
					..State::default()
				},
			},
		],
		refund: (CHARLIE, 80),
		expected_after_refund: vec![
			(
				ALICE,
				State {
					payer_native: 900,
					contract_native_held: 100,
					native_entitlement: 100,
					..State::default()
				},
			),
			(
				CHARLIE,
				State {
					payer_native: 1_000,
					// CHARLIE pays 40 PGAS, then receives a 10% refund on the capped 40 PGAS
					// settlement: 1_000 - 40 + 4.
					payer_pgas: 964,
					contract_native_held: 100,
					..State::default()
				},
			),
		],
	});
}

/// Code upload and removal with the uploader holding only PGAS.
/// Exercises [`crate::vm::ContractBlob::store_code`] / [`crate::vm::ContractBlob::remove`]
/// against the [`PGasDeposit`] backend. Surfaces any issue from the pallet account not
/// having a pre-existing PGAS asset account.
#[test]
fn code_upload_and_remove_with_pgas() {
	let (binary, code_hash) = compile_module("dummy").unwrap();
	ExtBuilder::default()
		.with_pgas_balances(vec![(ALICE, 10_000_000)])
		.build()
		.execute_with(|| {
			Balances::set_balance(&ALICE, 0);
			let pallet_account = crate::Pallet::<Test>::account_id();

			assert_ok!(Contracts::upload_code(
				RuntimeOrigin::signed(ALICE),
				binary,
				crate::test_utils::deposit_limit::<Test>(),
			));

			let info = crate::CodeInfoOf::<Test>::get(&code_hash).unwrap();
			let deposit = info.deposit();

			assert_eq!(
				AssetsHolder::balance_on_hold(
					PGAS_ASSET_ID,
					&HoldReason::CodeUploadDepositReserve.into(),
					&pallet_account,
				),
				deposit,
				"deposit held in PGAS on the pallet account",
			);
			assert_eq!(
				NativeDepositOf::<Test>::get(&pallet_account, &ALICE),
				0,
				"PGAS path does not record a native entitlement",
			);

			let pgas_before_remove = Assets::balance(PGAS_ASSET_ID, &ALICE);
			assert_ok!(Contracts::remove_code(RuntimeOrigin::signed(ALICE), code_hash));
			let pgas_after_remove = Assets::balance(PGAS_ASSET_ID, &ALICE);

			let refund_pct = crate::tests::PGasRefundPercent::get();
			let expected_refund = refund_pct.mul_floor(deposit);
			assert_eq!(
				pgas_after_remove - pgas_before_remove,
				expected_refund,
				"PGAS partial refund credited to uploader",
			);
			assert_eq!(
				AssetsHolder::balance_on_hold(
					PGAS_ASSET_ID,
					&HoldReason::CodeUploadDepositReserve.into(),
					&pallet_account,
				),
				0,
				"hold released",
			);
		});
}

/// [`Deposit::refund_all`] only releases as much of the storage deposit as the freezes on the
/// account allow. Holds count towards a freeze, so the part of the freeze that the free balance
/// does not cover stays on hold instead of failing the refund.
#[test]
fn refund_all_leaves_frozen_part_on_hold() {
	use frame_support::traits::{LockableCurrency, WithdrawReasons, fungible::MutateHold};

	ExtBuilder::default().build().execute_with(|| {
		let hold: <Test as Config>::RuntimeHoldReason = HoldReason::StorageDepositReserve.into();
		Balances::set_balance(&BOB, 1_000);
		assert_ok!(Balances::hold(&hold, &BOB, 600));
		// 400 free and 600 held: the free balance covers 400 of the lock, the hold the rest.
		Balances::set_lock(*b"test/lck", &BOB, 900, WithdrawReasons::all());

		let alice_before = Balances::balance(&ALICE);
		let refunded =
			<<Test as Config>::Deposit as Deposit<Test>>::refund_all(&BOB, Funds::Balance(&ALICE))
				.unwrap();

		assert_eq!(refunded, 100);
		assert_eq!(Balances::balance_on_hold(&hold, &BOB), 500);
		assert_eq!(Balances::balance(&ALICE), alice_before + 100);
	});
}

/// [`Deposit::refund_all`] returns the deposit released from the native and the PGAS hold. Of the
/// PGAS hold, `PGasRefundPercent` is credited to the destination and the rest is burned. Both
/// parts count as released.
#[test]
fn refund_all_returns_native_and_whole_pgas_hold() {
	use frame_support::traits::{fungible::MutateHold, tokens::fungibles::MutateHold as _};

	ExtBuilder::default()
		.with_pgas_balances(vec![(ALICE, 1_000)])
		.build()
		.execute_with(|| {
			let hold: <Test as Config>::RuntimeHoldReason =
				HoldReason::StorageDepositReserve.into();
			Balances::set_balance(&BOB, 1_000);
			assert_ok!(Balances::hold(&hold, &BOB, 600));
			assert_ok!(Assets::mint_into(PGAS_ASSET_ID, &BOB, 1_001));
			assert_ok!(AssetsHolder::hold(PGAS_ASSET_ID, &hold, &BOB, 1_000));

			let native_before = Balances::balance(&ALICE);
			let pgas_before = Assets::balance(PGAS_ASSET_ID, &ALICE);
			let issuance_before = Assets::total_issuance(PGAS_ASSET_ID);

			let released = <<Test as Config>::Deposit as Deposit<Test>>::refund_all(
				&BOB,
				Funds::Balance(&ALICE),
			)
			.unwrap();

			let credited = PGasRefundPercent::get().mul_floor(1_000u128);
			let burned = 1_000 - credited;
			assert!(credited > 0 && burned > 0);
			assert_eq!(released, 600 + credited + burned);
			assert_eq!(Balances::balance(&ALICE), native_before + 600);
			assert_eq!(Assets::balance(PGAS_ASSET_ID, &ALICE), pgas_before + credited);
			assert_eq!(Assets::total_issuance(PGAS_ASSET_ID), issuance_before - burned);
			assert_eq!(Balances::balance_on_hold(&hold, &BOB), 0);
			assert_eq!(AssetsHolder::balance_on_hold(PGAS_ASSET_ID, &hold, &BOB), 0);
		});
}

/// Calls the contract at `addr` as `origin` and asserts that the call succeeds.
fn call_contract(origin: AccountId32, addr: H160, data: Vec<u8>) {
	let result = BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(origin), addr)
		.data(data)
		.build_and_unwrap_result();
	assert!(!result.did_revert(), "call reverted: {:?}", result.data);
}

/// `who` deletes the slot it paid for in native currency and gets the whole native deposit back.
///
/// Its balance returns to `balance_before_growth`, and the hold and its [`NativeDepositOf`] row
/// shrink by the same amount.
fn assert_clear_storage_refunds_native(
	addr: H160,
	account_id: &AccountId32,
	who: AccountId32,
	balance_before_growth: u128,
) {
	let hold: <Test as Config>::RuntimeHoldReason = HoldReason::StorageDepositReserve.into();
	let paid = NativeDepositOf::<Test>::get(account_id, &who);
	assert!(paid > 0, "{who:?} has a native deposit row");
	assert_eq!(Balances::balance(&who), balance_before_growth - paid);
	let held_before = Balances::balance_on_hold(&hold, account_id);

	call_contract(who.clone(), addr, ClearableContributorStorage::clearStorageCall {}.abi_encode());

	assert_eq!(Balances::balance(&who), balance_before_growth, "native deposit refunded");
	assert_eq!(Balances::balance_on_hold(&hold, account_id), held_before - paid);
	assert_eq!(NativeDepositOf::<Test>::get(account_id, &who), 0);
}

/// Commits the overlay of `ext` and runs one deletion-queue batch with a bounded meter.
///
/// The meter covers the batch base, one queue entry, `native_keys` [`NativeDepositOf`] rows and
/// `trie_keys` child-trie keys. The overlay is committed first because removal limits and counts
/// apply to the backend only.
fn commit_and_process_batch(ext: &mut sp_io::TestExternalities, native_keys: u64, trie_keys: u64) {
	type Weights = <Test as Config>::WeightInfo;
	ext.commit_all().unwrap();
	ext.execute_with(|| {
		let per_entry =
			Weights::deletion_queue_per_entry().saturating_sub(Weights::deletion_queue_batch());
		let per_native_key = Weights::deletion_queue_per_native_deposit_key(1)
			.saturating_sub(Weights::deletion_queue_per_native_deposit_key(0));
		let per_trie_key = Weights::deletion_queue_per_trie_key(1)
			.saturating_sub(Weights::deletion_queue_per_trie_key(0));
		let mut meter = WeightMeter::with_limit(
			Weights::deletion_queue_batch() +
				per_entry + per_native_key.saturating_mul(native_keys) +
				per_trie_key.saturating_mul(trie_keys),
		);
		ContractInfo::<Test>::process_deletion_queue_batch(&mut meter);
	});
}

/// Counts the keys left in the default child trie `trie_id`.
fn child_trie_key_count(trie_id: &[u8]) -> usize {
	let mut count = 0;
	let mut key = Vec::new();
	while let Some(next) = sp_io::default_child_storage::next_key(trie_id, &key) {
		count += 1;
		key = next;
	}
	count
}

/// Leaves a terminated `ClearableContributorStorage` whose child trie is still queued.
///
/// Deploys the contract from ALICE, lets CHARLIE grow its storage in native currency and
/// terminates it. Then runs one deletion-queue batch with enough weight to clear the contract's
/// [`NativeDepositOf`] rows and `first_batch_trie_keys` keys of its child trie. The trie must
/// have more keys than that, so the entry stays queued with an empty prefix. Returns the
/// externalities, the address and its account.
fn terminated_with_pending_trie(
	code: &[u8],
	first_batch_trie_keys: u64,
) -> (sp_io::TestExternalities, H160, AccountId32) {
	let mut ext = ExtBuilder::default().build();
	let (addr, account_id, rows) = ext.execute_with(|| {
		Balances::set_balance(&ALICE, 100_000_000_000);
		Balances::set_balance(&BOB, 100_000_000_000);
		Balances::set_balance(&CHARLIE, 100_000_000_000);

		let Contract { addr, account_id } =
			builder::bare_instantiate(Code::Upload(code.to_vec())).build_and_unwrap_contract();
		call_contract(CHARLIE, addr, ClearableContributorStorage::growStorageCall {}.abi_encode());
		assert!(NativeDepositOf::<Test>::get(&account_id, &CHARLIE) > 0);
		terminate_clearable(addr, DJANGO_ADDR);
		let rows = NativeDepositOf::<Test>::iter_prefix(&account_id).count() as u64;
		assert!(rows > 0);

		assert_err!(
			builder::bare_instantiate(Code::Upload(code.to_vec())).build().result,
			Error::<Test>::PendingDepositCleanup,
		);
		(addr, account_id, rows)
	});

	commit_and_process_batch(&mut ext, rows, first_batch_trie_keys);
	ext.execute_with(|| {
		assert_eq!(NativeDepositOf::<Test>::iter_prefix(&account_id).count(), 0);
		assert_eq!(DeletionQueue::<Test>::iter().count(), 1, "child trie still queued");
	});
	(ext, addr, account_id)
}

/// ALICE terminates the `ClearableContributorStorage` contract at `addr` in favour of
/// `beneficiary`.
fn terminate_clearable(addr: H160, beneficiary: H160) {
	call_contract(
		ALICE,
		addr,
		ClearableContributorStorage::terminateCall { beneficiary: beneficiary.0.into() }
			.abi_encode(),
	);
	assert!(get_contract_checked(&addr).is_none(), "contract should be gone");
}

/// A contract re-created at the address of a terminated contract keeps its own
/// [`NativeDepositOf`] rows while the old child trie is still queued for removal.
///
/// The deletion queue clears the old rows before re-instantiation is allowed and must not touch
/// the rows of the new contract while it finishes removing the old child trie.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
#[ignore = "contracts from earlier transactions cannot be terminated, see #13689"]
fn deletion_queue_keeps_native_deposits_of_recreated_contract(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("ClearableContributorStorage", fixture_type).unwrap();
	let (mut ext, addr, account_id) = terminated_with_pending_trie(&code, 0);
	ext.execute_with(|| {
		let redeployed = builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();
		assert_eq!(redeployed.addr, addr);
		let bob_before_growth = Balances::balance(&BOB);
		call_contract(BOB, addr, ClearableContributorStorage::growStorageCall {}.abi_encode());
		let alice_row = NativeDepositOf::<Test>::get(&account_id, &ALICE);
		let bob_row = NativeDepositOf::<Test>::get(&account_id, &BOB);
		assert!(alice_row > 0, "the deployer paid the base deposit in native currency");
		assert!(bob_row > 0);

		Contracts::on_idle(System::block_number(), Weight::MAX);

		assert_eq!(DeletionQueue::<Test>::iter().count(), 0, "old child trie removed");
		assert_eq!(NativeDepositOf::<Test>::get(&account_id, &ALICE), alice_row);
		assert_eq!(NativeDepositOf::<Test>::get(&account_id, &BOB), bob_row);
		assert_clear_storage_refunds_native(addr, &account_id, BOB, bob_before_growth);
	});
}

/// A contract re-created at the address of a terminated contract keeps its own
/// [`NativeDepositOf`] rows while bounded batches remove the old child trie.
///
/// Whether a batch clears the native rows of a queue entry is decided per batch. The first batch
/// runs before re-instantiation and clears the old rows and one trie key. Every later batch has
/// weight for one trie key and runs while the new contract is live, so it must leave the rows of
/// the new contract alone until the queue is empty.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
#[ignore = "contracts from earlier transactions cannot be terminated, see #13689"]
fn deletion_queue_keeps_native_deposits_of_recreated_contract_across_batches(
	fixture_type: FixtureType,
) {
	let (code, _) = compile_module_with_type("ClearableContributorStorage", fixture_type).unwrap();
	let (mut ext, addr, account_id) = terminated_with_pending_trie(&code, 1);
	let (old_trie, old_keys, alice_row, bob_row, bob_before_growth) = ext.execute_with(|| {
		let (_, entry) = DeletionQueue::<Test>::iter().next().expect("old contract is queued");
		// CHARLIE's 64-byte slot spans several trie keys, so one key per batch takes several
		// batches after the re-instantiation.
		let old_keys = child_trie_key_count(&entry.trie_id);
		assert!(old_keys >= 2, "old trie has {old_keys} keys left");

		let redeployed = builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();
		assert_eq!(redeployed.addr, addr);
		let bob_before_growth = Balances::balance(&BOB);
		call_contract(BOB, addr, ClearableContributorStorage::growStorageCall {}.abi_encode());
		let alice_row = NativeDepositOf::<Test>::get(&account_id, &ALICE);
		let bob_row = NativeDepositOf::<Test>::get(&account_id, &BOB);
		assert!(alice_row > 0, "the deployer paid the base deposit in native currency");
		assert!(bob_row > 0);
		(entry.trie_id, old_keys, alice_row, bob_row, bob_before_growth)
	});

	// Each batch removes one old trie key, so the queue empties exactly with the last one.
	for batch in 1..=old_keys {
		commit_and_process_batch(&mut ext, 0, 1);
		ext.execute_with(|| {
			assert_eq!(NativeDepositOf::<Test>::get(&account_id, &ALICE), alice_row);
			assert_eq!(NativeDepositOf::<Test>::get(&account_id, &BOB), bob_row);
			let queue_empty = DeletionQueue::<Test>::iter().next().is_none();
			assert_eq!(queue_empty, batch == old_keys, "batch {batch} of {old_keys}");
		});
	}

	ext.execute_with(|| {
		assert_eq!(child_trie_key_count(&old_trie), 0, "old child trie removed");
		let result = builder::bare_call(addr)
			.data(
				ClearableContributorStorage::slotLengthCall { who: BOB_ADDR.0.into() }.abi_encode(),
			)
			.build_and_unwrap_result();
		assert_eq!(
			ClearableContributorStorage::slotLengthCall::abi_decode_returns(&result.data).unwrap(),
			U256::from(64),
			"the new contract keeps BOB's slot",
		);
		assert_clear_storage_refunds_native(addr, &account_id, BOB, bob_before_growth);
	});
}

/// The deletion queue clears the native rows of two contracts terminated at the same address.
///
/// When the contract re-created at an address is terminated as well, the address has two queue
/// entries and no live contract. Once both are processed, a third contract can be created at
/// the address.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
#[ignore = "contracts from earlier transactions cannot be terminated, see #13689"]
fn deletion_queue_clears_native_deposits_of_two_terminated_contracts(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("ClearableContributorStorage", fixture_type).unwrap();
	let (mut ext, addr, account_id) = terminated_with_pending_trie(&code, 0);
	ext.execute_with(|| {
		let redeployed =
			builder::bare_instantiate(Code::Upload(code.clone())).build_and_unwrap_contract();
		assert_eq!(redeployed.addr, addr);
		call_contract(BOB, addr, ClearableContributorStorage::growStorageCall {}.abi_encode());
		assert!(NativeDepositOf::<Test>::get(&account_id, &BOB) > 0);
		terminate_clearable(addr, DJANGO_ADDR);
		assert_eq!(DeletionQueue::<Test>::iter().count(), 2);

		Contracts::on_idle(System::block_number(), Weight::MAX);

		assert_eq!(NativeDepositOf::<Test>::iter_prefix(&account_id).count(), 0);
		assert_eq!(DeletionQueue::<Test>::iter().count(), 0);
		let redeployed = builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();
		assert_eq!(redeployed.addr, addr);
	});
}

/// The queue entry of a contract paid for in PGAS does not clear the native rows of a contract
/// re-created at its address.
///
/// A terminated contract whose deposits were all paid in PGAS leaves no [`NativeDepositOf`]
/// rows, so a contract can be re-created at its address before the deletion queue runs.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
#[ignore = "contracts from earlier transactions cannot be terminated, see #13689"]
fn deletion_queue_keeps_native_deposits_after_pgas_only_contract(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("ClearableContributorStorage", fixture_type).unwrap();
	ExtBuilder::default()
		.with_pgas_balances(vec![(ALICE, 100_000_000_000)])
		.build()
		.execute_with(|| {
			Balances::set_balance(&ALICE, 100_000_000_000);
			Balances::set_balance(&BOB, 100_000_000_000);

			let Contract { addr, account_id } =
				builder::bare_instantiate(Code::Upload(code.clone())).build_and_unwrap_contract();
			call_contract(
				ALICE,
				addr,
				ClearableContributorStorage::growStorageCall {}.abi_encode(),
			);
			assert_eq!(
				NativeDepositOf::<Test>::iter_prefix(&account_id).count(),
				0,
				"every deposit was paid in PGAS",
			);
			terminate_clearable(addr, DJANGO_ADDR);
			assert_eq!(DeletionQueue::<Test>::iter().count(), 1);

			let redeployed =
				builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();
			assert_eq!(redeployed.addr, addr);
			let bob_before_growth = Balances::balance(&BOB);
			call_contract(BOB, addr, ClearableContributorStorage::growStorageCall {}.abi_encode());
			let bob_row = NativeDepositOf::<Test>::get(&account_id, &BOB);
			assert!(bob_row > 0);

			Contracts::on_idle(System::block_number(), Weight::MAX);

			assert_eq!(DeletionQueue::<Test>::iter().count(), 0, "old child trie removed");
			assert_eq!(NativeDepositOf::<Test>::get(&account_id, &BOB), bob_row);
			assert_clear_storage_refunds_native(addr, &account_id, BOB, bob_before_growth);
		});
}

/// The deletion queue clears the [`NativeDepositOf`] rows of a terminated contract that left
/// dust on its account.
///
/// Terminating to itself keeps the dust, so the address keeps an `EOA` entry in
/// [`AccountInfoOf`] instead of none. No contract is live at the address, so the rows belong to
/// the terminated contract.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
#[ignore = "contracts from earlier transactions cannot be terminated, see #13689"]
fn deletion_queue_clears_native_deposits_of_terminated_contract_with_dust(
	fixture_type: FixtureType,
) {
	const DUST: u32 = 123_456;
	let (code, _) = compile_module_with_type("ClearableContributorStorage", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		Balances::set_balance(&ALICE, 100_000_000_000);
		Balances::set_balance(&CHARLIE, 100_000_000_000);

		let Contract { addr, account_id } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();
		call_contract(CHARLIE, addr, ClearableContributorStorage::growStorageCall {}.abi_encode());
		assert!(NativeDepositOf::<Test>::get(&account_id, &ALICE) > 0);
		assert!(NativeDepositOf::<Test>::get(&account_id, &CHARLIE) > 0);
		set_balance_with_dust(&addr, BalanceWithDust::new_unchecked::<Test>(0, DUST));

		terminate_clearable(addr, addr);

		let leftover = Some(AccountInfo { account_type: AccountType::EOA, dust: DUST });
		assert_eq!(AccountInfoOf::<Test>::get(addr), leftover, "the dust stays on the account");
		assert_eq!(NativeDepositOf::<Test>::iter_prefix(&account_id).count(), 2);
		assert_eq!(DeletionQueue::<Test>::iter().count(), 1);

		Contracts::on_idle(System::block_number(), Weight::MAX);

		assert_eq!(DeletionQueue::<Test>::iter().count(), 0);
		assert_eq!(NativeDepositOf::<Test>::iter_prefix(&account_id).count(), 0);
		assert_eq!(AccountInfoOf::<Test>::get(addr), leftover);
	});
}

/// Calls the `ClearableContributorFactory` at `factory` as ALICE and returns the address of the
/// contract that `call` created.
fn create_with_factory<C: SolCall<Return = Address>>(factory: H160, call: C) -> H160 {
	let result = BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(ALICE), factory)
		.data(call.abi_encode())
		.build_and_unwrap_result();
	assert!(!result.did_revert(), "call reverted: {:?}", result.data);
	H160::from_slice(C::abi_decode_returns(&result.data).unwrap().as_slice())
}

/// A contract re-created with `CREATE2` at the address of a contract that was created and
/// terminated in one call keeps its [`NativeDepositOf`] rows while the deletion queue removes the
/// old child trie.
///
/// The terminated contract leaves no [`NativeDepositOf`] rows, so the contract can be re-created
/// before the deletion queue runs. The queue entry of the terminated contract must then only
/// remove its child trie.
///
/// PVM contracts are created from uploaded code, and terminating the only instance removes the
/// code, so the Resolc case uploads it before each creation.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn deletion_queue_keeps_native_deposits_of_contract_recreated_after_same_call_termination(
	fixture_type: FixtureType,
) {
	const SALT: [u8; 32] = [7; 32];
	let (code, _) = compile_module_with_type("ClearableContributorStorage", fixture_type).unwrap();
	let (factory_code, _) =
		compile_module_with_type("ClearableContributorFactory", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		Balances::set_balance(&ALICE, 100_000_000_000);
		Balances::set_balance(&BOB, 100_000_000_000);
		let upload_child_code = || {
			if fixture_type == FixtureType::Resolc {
				assert_ok!(Contracts::upload_code(
					RuntimeOrigin::signed(ALICE),
					code.clone(),
					crate::test_utils::deposit_limit::<Test>(),
				));
			}
		};
		let Contract { addr: factory, .. } =
			builder::bare_instantiate(Code::Upload(factory_code)).build_and_unwrap_contract();

		upload_child_code();
		let addr = create_with_factory(
			factory,
			ClearableContributorFactory::createGrowAndTerminateCall {
				salt: SALT.into(),
				beneficiary: DJANGO_ADDR.0.into(),
			},
		);
		assert!(get_contract_checked(&addr).is_none(), "contract should be gone");
		let account_id = <Test as Config>::AddressMapper::to_account_id(&addr);
		assert_eq!(DeletionQueue::<Test>::iter().count(), 1);
		let (_, entry) = DeletionQueue::<Test>::iter().next().expect("old contract is queued");
		assert_eq!(entry.account_id, account_id);
		assert!(child_trie_key_count(&entry.trie_id) > 0, "old child trie has keys");
		assert_eq!(NativeDepositOf::<Test>::iter_prefix(&account_id).count(), 0);

		upload_child_code();
		let recreated = create_with_factory(
			factory,
			ClearableContributorFactory::createCall { salt: SALT.into() },
		);
		assert_eq!(recreated, addr);
		let bob_before_growth = Balances::balance(&BOB);
		call_contract(BOB, addr, ClearableContributorStorage::growStorageCall {}.abi_encode());
		let alice_row = NativeDepositOf::<Test>::get(&account_id, &ALICE);
		let bob_row = NativeDepositOf::<Test>::get(&account_id, &BOB);
		assert!(alice_row > 0, "the origin paid the base deposit in native currency");
		assert!(bob_row > 0);
		assert_eq!(DeletionQueue::<Test>::iter().count(), 1, "old child trie still queued");

		Contracts::on_idle(System::block_number(), Weight::MAX);

		assert_eq!(DeletionQueue::<Test>::iter().count(), 0, "old child trie removed");
		assert_eq!(child_trie_key_count(&entry.trie_id), 0);
		assert_eq!(NativeDepositOf::<Test>::get(&account_id, &ALICE), alice_row);
		assert_eq!(NativeDepositOf::<Test>::get(&account_id, &BOB), bob_row);
		assert_clear_storage_refunds_native(addr, &account_id, BOB, bob_before_growth);
	});
}
