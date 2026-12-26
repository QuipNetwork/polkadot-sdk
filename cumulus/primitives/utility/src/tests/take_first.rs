// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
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

//! Refund tests for `TakeFirstAssetTrader` with a fee that charges the max of ref time and proof
//! size, like `BlockRatioFee`.
//!
//! The refund for a surplus is `charge(weight_held) - charge(weight_held - surplus)`, not
//! `charge(surplus)`.

use crate::{test_helpers::asset_to_holding, *};
use core::cell::Cell;
use frame_support::traits::tokens::{
	DepositConsequence, Fortitude, Preservation, Provenance, WithdrawConsequence,
};
use sp_runtime::DispatchError;
use xcm_executor::traits::Error;

type TestAccountId = u32;
type TestAssetId = Location;
type TestBalance = u128;

struct TestAssets;
impl MatchesFungibles<TestAssetId, TestBalance> for TestAssets {
	fn matches_fungibles(a: &Asset) -> Result<(TestAssetId, TestBalance), Error> {
		match a {
			Asset { fun: Fungible(amount), id: AssetId(_id) } => {
				Ok((Location::new(0, [GeneralIndex(1)]), *amount))
			},
			_ => Err(Error::AssetNotHandled),
		}
	}
}
impl fungibles::Inspect<TestAccountId> for TestAssets {
	type AssetId = TestAssetId;
	type Balance = TestBalance;
	fn total_issuance(_: Self::AssetId) -> Self::Balance {
		0
	}
	fn minimum_balance(_: Self::AssetId) -> Self::Balance {
		0
	}
	fn balance(_: Self::AssetId, _: &TestAccountId) -> Self::Balance {
		0
	}
	fn total_balance(_: Self::AssetId, _: &TestAccountId) -> Self::Balance {
		0
	}
	fn reducible_balance(
		_: Self::AssetId,
		_: &TestAccountId,
		_: Preservation,
		_: Fortitude,
	) -> Self::Balance {
		0
	}
	fn can_deposit(
		_: Self::AssetId,
		_: &TestAccountId,
		_: Self::Balance,
		_: Provenance,
	) -> DepositConsequence {
		DepositConsequence::Success
	}
	fn can_withdraw(
		_: Self::AssetId,
		_: &TestAccountId,
		_: Self::Balance,
	) -> WithdrawConsequence<Self::Balance> {
		WithdrawConsequence::Success
	}
	fn asset_exists(_: Self::AssetId) -> bool {
		true
	}
}
impl fungibles::Mutate<TestAccountId> for TestAssets {}
impl fungibles::Balanced<TestAccountId> for TestAssets {
	type OnDropCredit = fungibles::DecreaseIssuance<TestAccountId, Self>;
	type OnDropDebt = fungibles::IncreaseIssuance<TestAccountId, Self>;
}
impl fungibles::Unbalanced<TestAccountId> for TestAssets {
	fn handle_dust(_: fungibles::Dust<TestAccountId, Self>) {}
	fn write_balance(
		_: Self::AssetId,
		_: &TestAccountId,
		_: Self::Balance,
	) -> Result<Option<Self::Balance>, DispatchError> {
		Ok(None)
	}
	fn set_total_issuance(_: Self::AssetId, _: Self::Balance) {}
}

/// Charges one unit per unit of the larger of the two weight dimensions.
struct MaxComponentFeeCharger;
impl ChargeWeightInFungibles<TestAccountId, TestAssets> for MaxComponentFeeCharger {
	fn charge_weight_in_fungibles(
		_: <TestAssets as fungibles::Inspect<TestAccountId>>::AssetId,
		weight: Weight,
	) -> Result<<TestAssets as fungibles::Inspect<TestAccountId>>::Balance, XcmError> {
		Ok(fee(weight))
	}
}

fn fee(weight: Weight) -> u128 {
	weight.ref_time().max(weight.proof_size()).into()
}

thread_local! {
	static KEPT_FEE: Cell<u128> = const { Cell::new(0) };
}
struct RecordKeptFee;
impl OnUnbalancedT<fungibles::Credit<TestAccountId, TestAssets>> for RecordKeptFee {
	fn on_unbalanced(credit: fungibles::Credit<TestAccountId, TestAssets>) {
		KEPT_FEE.with(|kept| kept.set(kept.get() + credit.peek()));
	}
}

type Trader = TakeFirstAssetTrader<
	TestAccountId,
	MaxComponentFeeCharger,
	TestAssets,
	TestAssets,
	RecordKeptFee,
>;

fn context() -> XcmContext {
	XcmContext { origin: None, message_id: XcmHash::default(), topic: None }
}

fn refunded_amount(refund: Option<AssetsInHolding>) -> u128 {
	refund
		.map(|holding| {
			holding.fungible_assets_iter().fold(0, |total, asset| match asset.fun {
				Fungible(amount) => total + amount,
				_ => total,
			})
		})
		.unwrap_or(0)
}

/// Buys `bought` paying exactly its fee, refunds each new surplus in turn and returns the
/// amount refunded for each of them along with the fee kept by the trader once dropped.
///
/// Surplus is offered like `XcmExecutor::refund_surplus` does: each time, all the surplus not yet
/// refunded is offered, so a surplus refunded with nothing is offered again with the next one.
/// Any refund counts the whole surplus offered as refunded, as the executor accrues all of it to
/// `total_refunded`.
fn buy_then_refund(bought: Weight, surpluses: &[Weight]) -> (Vec<u128>, u128) {
	KEPT_FEE.with(|kept| kept.set(0));
	let mut trader = <Trader as WeightTrader>::new();
	let payment = asset_to_holding((Here, fee(bought)).into());
	let change = trader.buy_weight(bought, payment, &context()).unwrap();
	assert!(change.is_empty());
	let mut not_refunded = Weight::zero();
	let refunds = surpluses
		.iter()
		.map(|surplus| {
			not_refunded = not_refunded.saturating_add(*surplus);
			let refund = trader.refund_weight(not_refunded, &context());
			if refund.is_some() {
				not_refunded = Weight::zero();
			}
			let refund = refunded_amount(refund);
			assert_eq!(
				trader.fee_held.as_ref().map_or(0, |credit| credit.peek()),
				fee(trader.weight_held),
			);
			refund
		})
		.collect();
	drop(trader);
	(refunds, KEPT_FEE.with(|kept| kept.get()))
}

#[test]
fn ref_time_only_surplus_does_not_refund_proof_size_fee() {
	// The fee is set by ref time (100), proof size alone would cost 60. The surplus is ref time
	// only, so the proof size was used in full and its fee (60) must be kept. Refunding
	// `fee(surplus)` would give back 90 and keep only 10.
	let (refunds, kept) =
		buy_then_refund(Weight::from_parts(100, 60), &[Weight::from_parts(90, 0)]);
	assert_eq!(refunds, vec![40]);
	assert_eq!(kept, 60);
}

#[test]
fn whole_ref_time_surplus_does_not_refund_whole_fee() {
	// Refunding `fee(surplus)` would refund the whole fee and the proof size used would be free.
	let (refunds, kept) =
		buy_then_refund(Weight::from_parts(100, 60), &[Weight::from_parts(100, 0)]);
	assert_eq!(refunds, vec![40]);
	assert_eq!(kept, 60);
}

#[test]
fn surplus_in_dimension_that_does_not_set_the_fee_refunds_nothing() {
	// Ref time still sets the fee of the weight kept, so nothing is refunded.
	for surplus in [Weight::from_parts(0, 1), Weight::from_parts(0, 30), Weight::from_parts(0, 60)]
	{
		let (refunds, kept) = buy_then_refund(Weight::from_parts(100, 60), &[surplus]);
		assert_eq!(refunds, vec![0], "surplus {surplus:?}");
		assert_eq!(kept, 100, "surplus {surplus:?}");
	}
}

#[test]
fn surplus_worth_nothing_stays_held() {
	KEPT_FEE.with(|kept| kept.set(0));
	let mut trader = <Trader as WeightTrader>::new();
	let bought = Weight::from_parts(100, 60);
	let change =
		trader.buy_weight(bought, asset_to_holding((Here, fee(bought)).into()), &context());
	assert!(change.unwrap().is_empty());
	// The surplus is worth nothing while ref time sets the fee, so nothing is refunded for it and
	// it stays held.
	assert!(trader.refund_weight(Weight::from_parts(0, 60), &context()).is_none());
	assert_eq!(trader.weight_held, bought);
	// The executor offers it again with the next surplus, and the weight kept is (50, 0).
	let refund = trader.refund_weight(Weight::from_parts(50, 60), &context());
	assert_eq!(refunded_amount(refund), 50);
	assert_eq!(trader.weight_held, Weight::from_parts(50, 0));
	drop(trader);
	assert_eq!(KEPT_FEE.with(|kept| kept.get()), 50);
}

#[test]
fn surplus_in_dimension_that_sets_the_fee_refunds_until_other_dimension_takes_over() {
	let bought = Weight::from_parts(100, 60);
	// Up to 40 of ref time can be refunded at full price, beyond that proof size sets the fee of
	// what is kept.
	for (surplus_ref_time, expected_refund) in
		[(1, 1), (30, 30), (39, 39), (40, 40), (41, 40), (70, 40), (100, 40)]
	{
		let surplus = Weight::from_parts(surplus_ref_time, 0);
		let (refunds, kept) = buy_then_refund(bought, &[surplus]);
		assert_eq!(refunds, vec![expected_refund], "surplus {surplus:?}");
		assert_eq!(kept, 100 - expected_refund, "surplus {surplus:?}");
		assert_eq!(kept, fee(bought - surplus), "surplus {surplus:?}");
	}
}

#[test]
fn surplus_in_both_dimensions_keeps_fee_of_weight_kept() {
	let bought = Weight::from_parts(100, 60);
	for (surplus, expected_refund) in [
		// Kept (50, 10): ref time sets the fee.
		(Weight::from_parts(50, 50), 50),
		// Kept (50, 30): ref time sets the fee.
		(Weight::from_parts(50, 30), 50),
		// Kept (20, 50): proof size sets the fee.
		(Weight::from_parts(80, 10), 50),
		// Kept (10, 10).
		(Weight::from_parts(90, 50), 90),
	] {
		let (refunds, kept) = buy_then_refund(bought, &[surplus]);
		assert_eq!(refunds, vec![expected_refund], "surplus {surplus:?}");
		assert_eq!(kept, fee(bought - surplus), "surplus {surplus:?}");
	}
}

#[test]
fn surplus_of_one_dimension_refunds_nothing_when_dimensions_are_equal() {
	let bought = Weight::from_parts(100, 100);
	for surplus in [Weight::from_parts(100, 0), Weight::from_parts(0, 100)] {
		let (refunds, kept) = buy_then_refund(bought, &[surplus]);
		assert_eq!(refunds, vec![0], "surplus {surplus:?}");
		assert_eq!(kept, 100, "surplus {surplus:?}");
	}
}

#[test]
fn whole_surplus_refunds_whole_fee() {
	let bought = Weight::from_parts(100, 60);
	let (refunds, kept) = buy_then_refund(bought, &[bought]);
	assert_eq!(refunds, vec![100]);
	assert_eq!(kept, 0);
}

#[test]
fn surplus_larger_than_bought_is_capped_per_dimension() {
	let bought = Weight::from_parts(100, 60);
	// Capped to (100, 0).
	let (refunds, kept) = buy_then_refund(bought, &[Weight::from_parts(1_000, 0)]);
	assert_eq!(refunds, vec![40]);
	assert_eq!(kept, 60);
	// Capped to the whole weight bought.
	let (refunds, kept) = buy_then_refund(bought, &[Weight::from_parts(1_000, 1_000)]);
	assert_eq!(refunds, vec![100]);
	assert_eq!(kept, 0);
}

#[test]
fn nothing_is_refunded_after_whole_weight_is_refunded() {
	let bought = Weight::from_parts(100, 60);
	let (refunds, kept) = buy_then_refund(bought, &[bought, Weight::from_parts(1, 1), bought]);
	assert_eq!(refunds, vec![100, 0, 0]);
	assert_eq!(kept, 0);
}

#[test]
fn successive_refunds_keep_fee_of_weight_kept() {
	let (refunds, kept) = buy_then_refund(
		Weight::from_parts(100, 60),
		&[
			// Kept (60, 60): fee 60.
			Weight::from_parts(40, 0),
			// Kept (60, 30): fee 60.
			Weight::from_parts(0, 30),
			// Kept (30, 30): fee 30.
			Weight::from_parts(30, 0),
			// Kept (30, 0): fee 30.
			Weight::from_parts(0, 30),
			// Kept (0, 0): fee 0.
			Weight::from_parts(30, 0),
		],
	);
	assert_eq!(refunds, vec![40, 0, 30, 0, 30]);
	assert_eq!(kept, 0);
}

#[test]
fn splitting_surplus_refunds_the_same_as_refunding_it_at_once() {
	let bought = Weight::from_parts(100, 60);
	let splits: &[&[Weight]] = &[
		&[Weight::from_parts(90, 0)],
		&[Weight::from_parts(45, 0), Weight::from_parts(45, 0)],
		&[Weight::from_parts(10, 0); 9],
		&[Weight::from_parts(30, 20), Weight::from_parts(60, 0), Weight::from_parts(0, 10)],
		&[Weight::from_parts(0, 30), Weight::from_parts(90, 0), Weight::from_parts(0, 30)],
		&[Weight::from_parts(0, 60), Weight::from_parts(90, 0)],
	];
	for split in splits {
		let total_surplus = split.iter().fold(Weight::zero(), |total, surplus| total + *surplus);
		let (refunds, kept) = buy_then_refund(bought, split);
		let refunded: u128 = refunds.iter().sum();
		assert_eq!(refunded, fee(bought) - fee(bought - total_surplus), "split {split:?}");
		assert_eq!(kept, fee(bought - total_surplus), "split {split:?}");
	}
}

#[test]
fn failed_fee_charge_keeps_fee() {
	/// Charges like `MaxComponentFeeCharger` for the weight bought, fails for any other weight.
	struct FailsBelowBoughtFeeCharger;
	impl ChargeWeightInFungibles<TestAccountId, TestAssets> for FailsBelowBoughtFeeCharger {
		fn charge_weight_in_fungibles(
			_: <TestAssets as fungibles::Inspect<TestAccountId>>::AssetId,
			weight: Weight,
		) -> Result<<TestAssets as fungibles::Inspect<TestAccountId>>::Balance, XcmError> {
			if weight == Weight::from_parts(100, 60) {
				Ok(fee(weight))
			} else {
				Err(XcmError::Overflow)
			}
		}
	}
	type FailingTrader = TakeFirstAssetTrader<
		TestAccountId,
		FailsBelowBoughtFeeCharger,
		TestAssets,
		TestAssets,
		RecordKeptFee,
	>;

	KEPT_FEE.with(|kept| kept.set(0));
	let mut trader = <FailingTrader as WeightTrader>::new();
	let bought = Weight::from_parts(100, 60);
	let change =
		trader.buy_weight(bought, asset_to_holding((Here, fee(bought)).into()), &context());
	assert!(change.unwrap().is_empty());
	assert!(trader.refund_weight(Weight::from_parts(50, 0), &context()).is_none());
	// The fee is kept and so is the surplus, which the executor offers again.
	assert_eq!(trader.fee_held.as_ref().map(|credit| credit.peek()), Some(100));
	assert_eq!(trader.weight_held, bought);
	drop(trader);
	assert_eq!(KEPT_FEE.with(|kept| kept.get()), 100);
}

#[test]
fn ref_time_only_refunds_worth_nothing_do_not_release_ref_time() {
	KEPT_FEE.with(|kept| kept.set(0));
	let mut trader = <Trader as WeightTrader>::new();
	// Proof size sets the fee (100); 90 of it is padding that is never used.
	let bought = Weight::from_parts(60, 100);
	let change =
		trader.buy_weight(bought, asset_to_holding((Here, fee(bought)).into()), &context());
	assert!(change.unwrap().is_empty());
	// A ref time only surplus is worth nothing while proof size sets the fee. The executor offers
	// it again on every `RefundSurplus`, as nothing was refunded for it.
	for _ in 0..3 {
		assert!(trader.refund_weight(Weight::from_parts(20, 0), &context()).is_none());
		assert_eq!(trader.weight_held, bought);
	}
	// The proof size padding is released along with the ref time surplus offered again. The
	// weight kept is (40, 10), so its fee (40) is kept.
	let refund = trader.refund_weight(Weight::from_parts(20, 90), &context());
	assert_eq!(refunded_amount(refund), 60);
	assert_eq!(trader.weight_held, Weight::from_parts(40, 10));
	drop(trader);
	assert_eq!(KEPT_FEE.with(|kept| kept.get()), fee(Weight::from_parts(40, 10)));
}

/// Buys `bought` with a `TakeFirstAssetTrader` charging through `FeeCharger`, paying exactly its
/// fee, refunds `surplus` and returns the amount refunded along with the fee kept by the trader
/// once dropped.
fn buy_then_refund_once<FeeCharger: ChargeWeightInFungibles<TestAccountId, TestAssets>>(
	bought: Weight,
	surplus: Weight,
) -> (u128, u128) {
	KEPT_FEE.with(|kept| kept.set(0));
	let mut trader = TakeFirstAssetTrader::<
		TestAccountId,
		FeeCharger,
		TestAssets,
		TestAssets,
		RecordKeptFee,
	>::new();
	let paid = FeeCharger::charge_weight_in_fungibles(Location::new(0, [GeneralIndex(1)]), bought)
		.expect("the fee charger charges any weight; qed");
	let change = trader.buy_weight(bought, asset_to_holding((Here, paid).into()), &context());
	assert!(change.unwrap().is_empty());
	let refund = refunded_amount(trader.refund_weight(surplus, &context()));
	drop(trader);
	(refund, KEPT_FEE.with(|kept| kept.get()))
}

#[test]
fn linear_fee_refunds_fee_of_surplus() {
	/// Charges one unit per unit of each of the two weight dimensions.
	struct SumFeeCharger;
	impl ChargeWeightInFungibles<TestAccountId, TestAssets> for SumFeeCharger {
		fn charge_weight_in_fungibles(
			_: <TestAssets as fungibles::Inspect<TestAccountId>>::AssetId,
			weight: Weight,
		) -> Result<<TestAssets as fungibles::Inspect<TestAccountId>>::Balance, XcmError> {
			Ok((weight.ref_time() + weight.proof_size()).into())
		}
	}
	fn sum_fee(weight: Weight) -> u128 {
		(weight.ref_time() + weight.proof_size()).into()
	}

	let bought = Weight::from_parts(100, 60);
	for surplus in [
		Weight::from_parts(90, 0),
		Weight::from_parts(0, 60),
		Weight::from_parts(50, 50),
		Weight::from_parts(100, 60),
	] {
		let (refund, kept) = buy_then_refund_once::<SumFeeCharger>(bought, surplus);
		// With a linear fee the difference of fees is the fee of the surplus.
		assert_eq!(refund, sum_fee(surplus), "surplus {surplus:?}");
		assert_eq!(kept, sum_fee(bought - surplus), "surplus {surplus:?}");
	}
}

/// Charges the square of the ref time, ignoring proof size. Superadditive: buying weight in parts
/// costs less than buying it at once.
struct SquareFeeCharger;
impl ChargeWeightInFungibles<TestAccountId, TestAssets> for SquareFeeCharger {
	fn charge_weight_in_fungibles(
		_: <TestAssets as fungibles::Inspect<TestAccountId>>::AssetId,
		weight: Weight,
	) -> Result<<TestAssets as fungibles::Inspect<TestAccountId>>::Balance, XcmError> {
		Ok(square_fee(weight.ref_time()))
	}
}

fn square_fee(ref_time: u64) -> u128 {
	let ref_time: u128 = ref_time.into();
	ref_time * ref_time
}

#[test]
fn superlinear_fee_single_buy_refunds_difference_of_fees() {
	// Kept 20 ref time: fee 400.
	let (refund, kept) = buy_then_refund_once::<SquareFeeCharger>(
		Weight::from_parts(30, 0),
		Weight::from_parts(10, 0),
	);
	assert_eq!(refund, square_fee(30) - square_fee(20));
	assert_eq!(kept, square_fee(20));
}

/// Charges a third of a unit per unit of the larger of the two weight dimensions, rounded down.
/// Rounding down makes buying weight in parts cost up to one unit less per part than buying it at
/// once.
struct RoundedDownMaxComponentFeeCharger;
impl ChargeWeightInFungibles<TestAccountId, TestAssets> for RoundedDownMaxComponentFeeCharger {
	fn charge_weight_in_fungibles(
		_: <TestAssets as fungibles::Inspect<TestAccountId>>::AssetId,
		weight: Weight,
	) -> Result<<TestAssets as fungibles::Inspect<TestAccountId>>::Balance, XcmError> {
		Ok(rounded_down_fee(weight))
	}
}

fn rounded_down_fee(weight: Weight) -> u128 {
	(weight.ref_time().max(weight.proof_size()) / 3).into()
}

#[test]
fn rounded_down_fee_single_buy_refunds_difference_of_fees() {
	// Bought at once, the fee held is the fee of the weight held: `fee(12) - fee(6) = 2`.
	let (refund, kept) = buy_then_refund_once::<RoundedDownMaxComponentFeeCharger>(
		Weight::from_parts(12, 0),
		Weight::from_parts(6, 0),
	);
	assert_eq!(refund, 2);
	assert_eq!(kept, rounded_down_fee(Weight::from_parts(6, 0)));
}
