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

use crate::{test_helpers::asset_to_holding, *};
use frame_support::{parameter_types, traits::fungibles::Inspect};
use mock::{setup_pool, AccountId, AssetId, Balance, Fungibles};
use xcm::latest::AssetId as XcmAssetId;
use xcm_executor::AssetsInHolding;

fn create_holding_asset(asset_id: AssetId, amount: Balance) -> AssetsInHolding {
	asset_to_holding(create_asset(asset_id, amount))
}

fn create_asset(asset_id: AssetId, amount: Balance) -> Asset {
	Asset { id: create_asset_id(asset_id), fun: Fungible(amount) }
}

fn create_asset_id(asset_id: AssetId) -> XcmAssetId {
	AssetId(Location::new(0, [GeneralIndex(asset_id.into())]))
}

fn xcm_context() -> XcmContext {
	XcmContext { origin: None, message_id: [0u8; 32], topic: None }
}

fn weight_worth_of(fee: Balance) -> Weight {
	Weight::from_parts(fee.try_into().unwrap(), 0)
}

const TARGET_ASSET: AssetId = 1;
const CLIENT_ASSET: AssetId = 2;
const CLIENT_ASSET_2: AssetId = 3;

parameter_types! {
	pub const TargetAsset: AssetId = TARGET_ASSET;
}

pub type Trader = SwapFirstAssetTrader<
	TargetAsset,
	mock::Swap,
	mock::WeightToFee,
	mock::Fungibles,
	mock::FungiblesMatcher,
	(),
	AccountId,
>;

#[test]
fn buy_weight_with_exact_amount_returns_empty_holding() {
	let fee = 5;

	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);

	// Payment is exactly the fee — zero change expected.
	let holding_asset = create_holding_asset(CLIENT_ASSET, fee);

	let mut trader = Trader::new();
	let change = trader.buy_weight(weight_worth_of(fee), holding_asset, &xcm_context()).unwrap();

	// No 0-amount ghost entry in returned holding.
	assert!(change.is_empty());
	assert_eq!(trader.fee_held.peek(), fee);
}

#[test]
fn holding_asset_swap_for_target() {
	let client_asset_total = 15;
	let fee = 5;

	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);

	let holding_asset = create_holding_asset(CLIENT_ASSET, client_asset_total);
	let holding_change = create_holding_asset(CLIENT_ASSET, client_asset_total - fee);

	let target_total = Fungibles::total_issuance(TARGET_ASSET);
	let client_total = Fungibles::total_issuance(CLIENT_ASSET);

	let mut trader = Trader::new();
	let change = trader.buy_weight(weight_worth_of(fee), holding_asset, &xcm_context()).unwrap();
	assert_eq!(&change, &holding_change);

	assert_eq!(trader.fee_held.peek(), fee);
	assert_eq!(trader.last_fee_asset, Some(create_asset_id(CLIENT_ASSET)));

	assert_eq!(Fungibles::total_issuance(TARGET_ASSET), target_total);
	assert_eq!(Fungibles::total_issuance(CLIENT_ASSET), client_total);
}

#[test]
fn holding_asset_swap_for_target_twice() {
	let client_asset_total = 20;
	let fee1 = 5;
	let fee2 = 6;

	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);

	let holding_asset = create_holding_asset(CLIENT_ASSET, client_asset_total);
	let holding_change1 = create_holding_asset(CLIENT_ASSET, client_asset_total - fee1);
	let holding_change2 = create_holding_asset(CLIENT_ASSET, client_asset_total - fee1 - fee2);

	let target_total = Fungibles::total_issuance(TARGET_ASSET);
	let client_total = Fungibles::total_issuance(CLIENT_ASSET);

	let mut trader = Trader::new();
	let change1 = trader.buy_weight(weight_worth_of(fee1), holding_asset, &xcm_context()).unwrap();
	assert_eq!(&change1, &holding_change1);
	let change2 = trader
		.buy_weight(weight_worth_of(fee2), holding_change1, &xcm_context())
		.unwrap();
	assert_eq!(&change2, &holding_change2);

	assert_eq!(trader.fee_held.peek(), fee1 + fee2);
	assert_eq!(trader.last_fee_asset, Some(create_asset_id(CLIENT_ASSET)));

	assert_eq!(Fungibles::total_issuance(TARGET_ASSET), target_total);
	assert_eq!(Fungibles::total_issuance(CLIENT_ASSET), client_total);
}

#[test]
fn buy_and_refund_twice_for_target() {
	let client_asset_total = 15;
	let fee = 5;
	let refund1 = 4;
	let refund2 = 2;

	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	// create pool for refund swap.
	setup_pool(TARGET_ASSET, 1000, CLIENT_ASSET, 1000);

	let holding_asset = create_holding_asset(CLIENT_ASSET, client_asset_total);
	let holding_change = create_holding_asset(CLIENT_ASSET, client_asset_total - fee);
	let refund_asset = create_holding_asset(CLIENT_ASSET, refund1);

	let target_total = Fungibles::total_issuance(TARGET_ASSET);
	let client_total = Fungibles::total_issuance(CLIENT_ASSET);

	let mut trader = Trader::new();
	let change = trader.buy_weight(weight_worth_of(fee), holding_asset, &xcm_context()).unwrap();
	assert_eq!(&change, &holding_change);

	assert_eq!(trader.fee_held.peek(), fee);
	assert_eq!(trader.last_fee_asset, Some(create_asset_id(CLIENT_ASSET)));

	let refund = trader.refund_weight(weight_worth_of(refund1), &xcm_context());
	assert_eq!(refund.as_ref(), Some(&refund_asset));

	assert_eq!(trader.fee_held.peek(), fee - refund1);
	assert_eq!(trader.last_fee_asset, Some(create_asset_id(CLIENT_ASSET)));

	// Only weight worth `fee - refund1` is held, so the second refund is capped to it and gives
	// back the rest of the fee.
	let second_refund = trader.refund_weight(weight_worth_of(refund2), &xcm_context());
	assert_eq!(second_refund, Some(create_holding_asset(CLIENT_ASSET, fee - refund1)));

	assert_eq!(trader.fee_held.peek(), 0);
	assert_eq!(trader.last_fee_asset, Some(create_asset_id(CLIENT_ASSET)));

	assert_eq!(Fungibles::total_issuance(TARGET_ASSET), target_total);
	assert_eq!(Fungibles::total_issuance(CLIENT_ASSET), client_total);
}

#[test]
fn buy_with_various_assets_and_refund_for_target() {
	let client_asset_total = 10;
	let client_asset_2_total = 15;
	let fee1 = 5;
	let fee2 = 6;
	let refund1 = 6;
	let refund2 = 4;

	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	setup_pool(CLIENT_ASSET_2, 1000, TARGET_ASSET, 1000);
	// create pool for refund swap.
	setup_pool(TARGET_ASSET, 1000, CLIENT_ASSET_2, 1000);

	let holding_asset = create_holding_asset(CLIENT_ASSET, client_asset_total);
	let holding_asset_2 = create_holding_asset(CLIENT_ASSET_2, client_asset_2_total);
	let holding_change = create_holding_asset(CLIENT_ASSET, client_asset_total - fee1);
	let holding_change_2 = create_holding_asset(CLIENT_ASSET_2, client_asset_2_total - fee2);
	// both refunds in the latest buy asset (`CLIENT_ASSET_2`).
	let refund_asset = create_holding_asset(CLIENT_ASSET_2, refund1);
	let refund_asset_2 = create_holding_asset(CLIENT_ASSET_2, refund2);

	let target_total = Fungibles::total_issuance(TARGET_ASSET);
	let client_total = Fungibles::total_issuance(CLIENT_ASSET);
	let client_total_2 = Fungibles::total_issuance(CLIENT_ASSET_2);

	let mut trader = Trader::new();

	// first purchase with `CLIENT_ASSET`.
	let change1 = trader.buy_weight(weight_worth_of(fee1), holding_asset, &xcm_context()).unwrap();
	assert_eq!(&change1, &holding_change);

	assert_eq!(trader.fee_held.peek(), fee1);
	assert_eq!(trader.last_fee_asset, Some(create_asset_id(CLIENT_ASSET)));

	// second purchase with `CLIENT_ASSET_2`.
	let change2 = trader
		.buy_weight(weight_worth_of(fee2), holding_asset_2, &xcm_context())
		.unwrap();
	assert_eq!(&change2, &holding_change_2);

	assert_eq!(trader.fee_held.peek(), fee1 + fee2);
	assert_eq!(trader.last_fee_asset, Some(create_asset_id(CLIENT_ASSET_2)));

	// first refund in the last asset used with `buy_weight`.
	let refund_holding1 = trader.refund_weight(weight_worth_of(refund1), &xcm_context());
	assert_eq!(refund_holding1.as_ref(), Some(&refund_asset));

	assert_eq!(trader.fee_held.peek(), fee1 + fee2 - refund1);
	assert_eq!(trader.last_fee_asset, Some(create_asset_id(CLIENT_ASSET_2)));

	// second refund in the last asset used with `buy_weight`.
	let refund_holding2 = trader.refund_weight(weight_worth_of(refund2), &xcm_context());
	assert_eq!(refund_holding2.as_ref(), Some(&refund_asset_2));

	assert_eq!(trader.fee_held.peek(), fee1 + fee2 - refund1 - refund2);
	assert_eq!(trader.last_fee_asset, Some(create_asset_id(CLIENT_ASSET_2)));

	assert_eq!(Fungibles::total_issuance(TARGET_ASSET), target_total);
	assert_eq!(Fungibles::total_issuance(CLIENT_ASSET), client_total);
	assert_eq!(Fungibles::total_issuance(CLIENT_ASSET_2), client_total_2);
}

#[test]
fn refund_larger_than_bought_refunds_whole_fee() {
	let client_asset_total = 15;
	let fee = 5;
	let refund = 6;

	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	// create pool for refund swap.
	setup_pool(TARGET_ASSET, 1000, CLIENT_ASSET, 1000);

	let holding_asset = create_holding_asset(CLIENT_ASSET, client_asset_total);
	let holding_change = create_holding_asset(CLIENT_ASSET, client_asset_total - fee);

	let target_total = Fungibles::total_issuance(TARGET_ASSET);
	let client_total = Fungibles::total_issuance(CLIENT_ASSET);

	let mut trader = Trader::new();
	let refund_holding =
		trader.buy_weight(weight_worth_of(fee), holding_asset, &xcm_context()).unwrap();
	assert_eq!(&refund_holding, &holding_change);

	assert_eq!(trader.fee_held.peek(), fee);
	assert_eq!(trader.last_fee_asset, Some(create_asset_id(CLIENT_ASSET)));

	// The refund is capped to the weight held, so the whole fee is given back.
	let refund_holding = trader.refund_weight(weight_worth_of(refund), &xcm_context());
	assert_eq!(refund_holding, Some(create_holding_asset(CLIENT_ASSET, fee)));
	assert_eq!(trader.fee_held.peek(), 0);

	assert_eq!(Fungibles::total_issuance(TARGET_ASSET), target_total);
	assert_eq!(Fungibles::total_issuance(CLIENT_ASSET), client_total);
}

#[test]
fn not_exchangeable_to_refund() {
	let client_asset_total = 15;
	let fee = 5;
	let refund = 1;

	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);

	let holding_asset = create_holding_asset(CLIENT_ASSET, client_asset_total);
	let expected_change = client_asset_total - fee;

	let target_total = Fungibles::total_issuance(TARGET_ASSET);
	let client_total = Fungibles::total_issuance(CLIENT_ASSET);

	let mut trader = Trader::new();
	let holding_change =
		trader.buy_weight(weight_worth_of(fee), holding_asset, &xcm_context()).unwrap();
	assert_eq!(holding_change.len(), 1);
	assert_eq!(
		holding_change.fungible.get(&create_asset_id(CLIENT_ASSET)).unwrap().amount(),
		expected_change
	);

	assert_eq!(trader.fee_held.peek(), fee);
	assert_eq!(trader.last_fee_asset, Some(create_asset_id(CLIENT_ASSET)));

	assert_eq!(trader.refund_weight(weight_worth_of(refund), &xcm_context()), None);

	// swapping does not change total issuance
	assert_eq!(Fungibles::total_issuance(TARGET_ASSET), target_total);
	assert_eq!(Fungibles::total_issuance(CLIENT_ASSET), client_total);
}

#[test]
fn nothing_to_refund() {
	let fee = 5;

	let mut trader = Trader::new();
	assert_eq!(trader.refund_weight(weight_worth_of(fee), &xcm_context()), None);
}

#[test]
fn holding_asset_not_exchangeable_for_target() {
	let holding_asset = create_holding_asset(CLIENT_ASSET, 10);

	let target_total = Fungibles::total_issuance(TARGET_ASSET);
	let client_total = Fungibles::total_issuance(CLIENT_ASSET);

	let mut trader = Trader::new();
	let (_, error) = trader
		.buy_weight(Weight::from_all(10), holding_asset, &xcm_context())
		.unwrap_err();
	assert_eq!(error, XcmError::FeesNotMet);

	assert_eq!(Fungibles::total_issuance(TARGET_ASSET), target_total);
	assert_eq!(Fungibles::total_issuance(CLIENT_ASSET), client_total);
}

#[test]
fn empty_holding_asset() {
	let mut trader = Trader::new();
	let (_, error) = trader
		.buy_weight(Weight::from_all(10), AssetsInHolding::new(), &xcm_context())
		.unwrap_err();
	assert_eq!(error, XcmError::AssetNotFound);
}

#[test]
fn fails_to_match_holding_asset() {
	let mut trader = Trader::new();
	let holding_asset = Asset { id: AssetId(Location::new(1, [Parachain(1)])), fun: Fungible(10) };
	let (_, error) = trader
		.buy_weight(Weight::from_all(10), asset_to_holding(holding_asset), &xcm_context())
		.unwrap_err();
	assert_eq!(error, XcmError::AssetNotFound);
}

#[test]
fn holding_asset_equal_to_target_asset() {
	let mut trader = Trader::new();
	let holding_asset = create_holding_asset(TargetAsset::get(), 10);
	let (_, error) = trader
		.buy_weight(Weight::from_all(10), holding_asset, &xcm_context())
		.unwrap_err();
	assert_eq!(error, XcmError::FeesNotMet);
}

/// Trader whose `WeightToFee` charges the max of the ref time and proof size fees, like
/// `BlockRatioFee` does.
pub type MaxFeeTrader = SwapFirstAssetTrader<
	TargetAsset,
	mock::Swap,
	mock::MaxComponentWeightToFee,
	mock::Fungibles,
	mock::FungiblesMatcher,
	(),
	AccountId,
>;

fn max_fee(weight: Weight) -> Balance {
	mock::MaxComponentWeightToFee::weight_to_fee(&weight)
}

fn refunded_amount(refund: &Option<AssetsInHolding>) -> Balance {
	refund
		.as_ref()
		.and_then(|holding| holding.fungible.get(&create_asset_id(CLIENT_ASSET)))
		.map(|credit| credit.amount())
		.unwrap_or(0)
}

/// Buys `bought` with `CLIENT_ASSET`, paying exactly its fee, then refunds each new surplus in
/// turn.
///
/// Surplus is offered like `XcmExecutor::refund_surplus` does: each time, all the surplus not yet
/// refunded is offered, so a surplus refunded with nothing is offered again with the next one.
/// Any refund counts the whole surplus offered as refunded, as the executor accrues all of it to
/// `total_refunded`.
///
/// Returns the amount refunded for each surplus. Checks after each step that the trader keeps the
/// fee of the weight it still holds and that no asset is minted or burnt.
fn buy_then_refund_with_max_fee(bought: Weight, surpluses: &[Weight]) -> Vec<Balance> {
	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	setup_pool(TARGET_ASSET, 1000, CLIENT_ASSET, 1000);
	let target_total = Fungibles::total_issuance(TARGET_ASSET);
	let client_total = Fungibles::total_issuance(CLIENT_ASSET);

	let mut trader = MaxFeeTrader::new();
	let change = trader
		.buy_weight(bought, create_holding_asset(CLIENT_ASSET, max_fee(bought)), &xcm_context())
		.unwrap();
	assert!(change.is_empty());
	assert_eq!(trader.fee_held.peek(), max_fee(bought));
	assert_eq!(trader.weight_held, bought);

	// Refunded credit is burnt when dropped, keep it until issuance is checked.
	let mut not_refunded = Weight::zero();
	let refunds: Vec<_> = surpluses
		.iter()
		.map(|surplus| {
			not_refunded = not_refunded.saturating_add(*surplus);
			let refund = trader.refund_weight(not_refunded, &xcm_context());
			if refund.is_some() {
				not_refunded = Weight::zero();
			}
			assert_eq!(trader.fee_held.peek(), max_fee(trader.weight_held));
			refund
		})
		.collect();

	assert_eq!(Fungibles::total_issuance(TARGET_ASSET), target_total);
	assert_eq!(Fungibles::total_issuance(CLIENT_ASSET), client_total);
	refunds.iter().map(refunded_amount).collect()
}

#[test]
fn max_fee_ref_time_only_surplus_does_not_refund_proof_size_fee() {
	// The fee is set by ref time (100), proof size alone would cost 60. The surplus is ref time
	// only, so all the proof size was used and its fee (60) must be kept. Refunding
	// `fee(surplus)` would give back 90 and keep only 10.
	let refunds =
		buy_then_refund_with_max_fee(Weight::from_parts(100, 60), &[Weight::from_parts(90, 0)]);
	assert_eq!(refunds, vec![40]);
}

#[test]
fn max_fee_whole_ref_time_surplus_does_not_refund_whole_fee() {
	// Refunding `fee(surplus)` would try to refund the whole fee.
	let bought = Weight::from_parts(100, 60);
	let surplus = Weight::from_parts(100, 0);
	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	setup_pool(TARGET_ASSET, 1000, CLIENT_ASSET, 1000);

	let mut trader = MaxFeeTrader::new();
	trader
		.buy_weight(bought, create_holding_asset(CLIENT_ASSET, max_fee(bought)), &xcm_context())
		.unwrap();
	let refund = trader.refund_weight(surplus, &xcm_context());
	assert_eq!(refund, Some(create_holding_asset(CLIENT_ASSET, 40)));
	assert_eq!(trader.fee_held.peek(), 60);
	assert_eq!(trader.weight_held, Weight::from_parts(0, 60));
}

#[test]
fn max_fee_surplus_in_dimension_that_does_not_set_the_fee_refunds_nothing() {
	for surplus in [Weight::from_parts(0, 1), Weight::from_parts(0, 30), Weight::from_parts(0, 60)]
	{
		let refunds = buy_then_refund_with_max_fee(Weight::from_parts(100, 60), &[surplus]);
		assert_eq!(refunds, vec![0], "surplus {surplus:?}");
	}
}

#[test]
fn max_fee_surplus_worth_nothing_stays_held() {
	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	setup_pool(TARGET_ASSET, 1000, CLIENT_ASSET, 1000);
	let bought = Weight::from_parts(100, 60);

	let mut trader = MaxFeeTrader::new();
	trader
		.buy_weight(bought, create_holding_asset(CLIENT_ASSET, max_fee(bought)), &xcm_context())
		.unwrap();
	// The surplus is worth nothing while ref time sets the fee, so nothing is refunded for it and
	// it stays held.
	assert_eq!(trader.refund_weight(Weight::from_parts(0, 60), &xcm_context()), None);
	assert_eq!(trader.weight_held, bought);
	assert_eq!(trader.fee_held.peek(), 100);
	// The executor offers it again with the next surplus, and the weight kept is (50, 0).
	let refund = trader.refund_weight(Weight::from_parts(50, 60), &xcm_context());
	assert_eq!(refund, Some(create_holding_asset(CLIENT_ASSET, 50)));
	assert_eq!(trader.weight_held, Weight::from_parts(50, 0));
	assert_eq!(trader.fee_held.peek(), 50);
}

#[test]
fn max_fee_surplus_in_dimension_that_sets_the_fee_refunds_until_other_dimension_takes_over() {
	// Up to 40 of ref time can be refunded at full price, beyond that proof size sets the fee of
	// what is kept.
	for (surplus_ref_time, expected_refund) in
		[(1, 1), (30, 30), (39, 39), (40, 40), (41, 40), (70, 40), (100, 40)]
	{
		let surplus = Weight::from_parts(surplus_ref_time, 0);
		let refunds = buy_then_refund_with_max_fee(Weight::from_parts(100, 60), &[surplus]);
		assert_eq!(refunds, vec![expected_refund], "surplus {surplus:?}");
	}
}

#[test]
fn max_fee_surplus_in_both_dimensions_keeps_fee_of_weight_kept() {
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
		let refunds = buy_then_refund_with_max_fee(Weight::from_parts(100, 60), &[surplus]);
		assert_eq!(refunds, vec![expected_refund], "surplus {surplus:?}");
	}
}

#[test]
fn max_fee_surplus_of_one_dimension_refunds_nothing_when_dimensions_are_equal() {
	for surplus in [Weight::from_parts(100, 0), Weight::from_parts(0, 100)] {
		let refunds = buy_then_refund_with_max_fee(Weight::from_parts(100, 100), &[surplus]);
		assert_eq!(refunds, vec![0], "surplus {surplus:?}");
	}
}

#[test]
fn max_fee_surplus_larger_than_bought_is_capped_per_dimension() {
	// Capped to (100, 0).
	let refunds =
		buy_then_refund_with_max_fee(Weight::from_parts(100, 60), &[Weight::from_parts(1_000, 0)]);
	assert_eq!(refunds, vec![40]);
}

#[test]
fn max_fee_whole_surplus_refunds_whole_fee() {
	// The second surplus is capped to the whole weight bought.
	for surplus in [Weight::from_parts(100, 60), Weight::from_parts(1_000, 1_000)] {
		let refunds = buy_then_refund_with_max_fee(Weight::from_parts(100, 60), &[surplus]);
		assert_eq!(refunds, vec![100], "surplus {surplus:?}");
	}
}

#[test]
fn max_fee_nothing_is_refunded_after_whole_weight_is_refunded() {
	let bought = Weight::from_parts(100, 60);
	let refunds = buy_then_refund_with_max_fee(bought, &[bought, Weight::from_parts(1, 1), bought]);
	assert_eq!(refunds, vec![100, 0, 0]);
}

#[test]
fn max_fee_successive_refunds_keep_fee_of_weight_kept() {
	let refunds = buy_then_refund_with_max_fee(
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
			// Kept (1, 0): fee 1.
			Weight::from_parts(29, 0),
		],
	);
	assert_eq!(refunds, vec![40, 0, 30, 0, 29]);
}

#[test]
fn max_fee_splitting_surplus_refunds_the_same_as_refunding_it_at_once() {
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
		let refunded: Balance = buy_then_refund_with_max_fee(bought, split).iter().sum();
		assert_eq!(refunded, max_fee(bought) - max_fee(bought - total_surplus), "split {split:?}");
	}
}

#[test]
fn max_fee_refunds_after_buying_twice_never_exceed_what_was_paid() {
	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	setup_pool(TARGET_ASSET, 1000, CLIENT_ASSET, 1000);

	let mut trader = MaxFeeTrader::new();
	// Each purchase is priced on its own: 100 + 100 = 200 paid for (100, 100), whose fee on its own
	// is only 100.
	for bought in [Weight::from_parts(100, 0), Weight::from_parts(0, 100)] {
		trader
			.buy_weight(bought, create_holding_asset(CLIENT_ASSET, max_fee(bought)), &xcm_context())
			.unwrap();
	}
	assert_eq!(trader.fee_held.peek(), 200);
	assert_eq!(trader.weight_held, Weight::from_parts(100, 100));

	// Kept (0, 100): fee 100.
	assert_eq!(trader.refund_weight(Weight::from_parts(100, 0), &xcm_context()), None);
	// Kept (0, 50): fee 50. The surplus refunded with nothing is offered again.
	let refund = trader.refund_weight(Weight::from_parts(100, 50), &xcm_context());
	assert_eq!(refund, Some(create_holding_asset(CLIENT_ASSET, 50)));
	// The extra paid for buying in two parts is not refunded.
	assert_eq!(trader.fee_held.peek(), 150);
	assert_eq!(trader.weight_held, Weight::from_parts(0, 50));
}

#[test]
fn max_fee_failed_refund_swap_keeps_fee() {
	// No pool to swap the refund back into `CLIENT_ASSET`.
	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	let bought = Weight::from_parts(100, 60);

	let mut trader = MaxFeeTrader::new();
	trader
		.buy_weight(bought, create_holding_asset(CLIENT_ASSET, max_fee(bought)), &xcm_context())
		.unwrap();
	assert_eq!(trader.refund_weight(Weight::from_parts(50, 0), &xcm_context()), None);
	// The fee is kept and so is the surplus, which the executor offers again.
	assert_eq!(trader.fee_held.peek(), 100);
	assert_eq!(trader.weight_held, bought);
}

#[test]
fn max_fee_ref_time_only_refunds_worth_nothing_do_not_release_ref_time() {
	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	setup_pool(TARGET_ASSET, 1000, CLIENT_ASSET, 1000);
	// Proof size sets the fee (100); 90 of it is padding that is never used.
	let bought = Weight::from_parts(60, 100);

	let mut trader = MaxFeeTrader::new();
	trader
		.buy_weight(bought, create_holding_asset(CLIENT_ASSET, max_fee(bought)), &xcm_context())
		.unwrap();
	// A ref time only surplus is worth nothing while proof size sets the fee. The executor offers
	// it again on every `RefundSurplus`, as nothing was refunded for it.
	for _ in 0..3 {
		assert_eq!(trader.refund_weight(Weight::from_parts(20, 0), &xcm_context()), None);
		assert_eq!(trader.weight_held, bought);
		assert_eq!(trader.fee_held.peek(), 100);
	}
	// The proof size padding is released along with the ref time surplus offered again. The
	// weight kept is (40, 10), so its fee (40) is kept.
	let refund = trader.refund_weight(Weight::from_parts(20, 90), &xcm_context());
	assert_eq!(refund, Some(create_holding_asset(CLIENT_ASSET, 60)));
	assert_eq!(trader.weight_held, Weight::from_parts(40, 10));
	assert_eq!(trader.fee_held.peek(), max_fee(Weight::from_parts(40, 10)));
}

#[test]
fn linear_fee_refunds_fee_of_surplus() {
	// With a linear `WeightToFee` the difference of fees is the fee of the surplus.
	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	setup_pool(TARGET_ASSET, 1000, CLIENT_ASSET, 1000);
	let bought = Weight::from_parts(100, 60);

	for surplus in
		[Weight::from_parts(90, 0), Weight::from_parts(0, 60), Weight::from_parts(50, 50)]
	{
		let mut trader = Trader::new();
		trader
			.buy_weight(bought, create_holding_asset(CLIENT_ASSET, 160), &xcm_context())
			.unwrap();
		let refund = trader.refund_weight(surplus, &xcm_context());
		let expected = mock::WeightToFee::weight_to_fee(&surplus);
		assert_eq!(refund, Some(create_holding_asset(CLIENT_ASSET, expected)), "{surplus:?}");
		assert_eq!(trader.fee_held.peek(), 160 - expected);
	}
}

/// Charges the square of the ref time, ignoring proof size. Superadditive: buying weight in parts
/// costs less than buying it at once.
pub struct SquareWeightToFee;
impl WeightToFeeT for SquareWeightToFee {
	type Balance = Balance;
	fn weight_to_fee(weight: &Weight) -> Self::Balance {
		let ref_time: Balance = weight.ref_time().into();
		ref_time * ref_time
	}
}

fn square_fee(ref_time: u64) -> Balance {
	SquareWeightToFee::weight_to_fee(&Weight::from_parts(ref_time, 0))
}

pub type SquareFeeTrader = SwapFirstAssetTrader<
	TargetAsset,
	mock::Swap,
	SquareWeightToFee,
	mock::Fungibles,
	mock::FungiblesMatcher,
	(),
	AccountId,
>;

/// Buys 20 ref time (fee 400), then 1 ref time ten times (fee 1 each), with `CLIENT_ASSET`. The
/// trader holds 30 ref time, whose fee on its own is 900, but only 410 was paid for it.
fn square_fee_trader_after_split_buys() -> SquareFeeTrader {
	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	setup_pool(TARGET_ASSET, 1000, CLIENT_ASSET, 1000);
	let mut trader = SquareFeeTrader::new();
	let parts = core::iter::once(20).chain(core::iter::repeat(1).take(10));
	for ref_time in parts {
		let bought = Weight::from_parts(ref_time, 0);
		let change = trader
			.buy_weight(
				bought,
				create_holding_asset(CLIENT_ASSET, square_fee(ref_time)),
				&xcm_context(),
			)
			.unwrap();
		assert!(change.is_empty());
	}
	assert_eq!(trader.fee_held.peek(), 410);
	assert_eq!(trader.weight_held, Weight::from_parts(30, 0));
	trader
}

#[test]
fn superlinear_fee_split_buys_refund_keeps_fee_of_weight_kept() {
	let mut trader = square_fee_trader_after_split_buys();
	// Kept 20 ref time: fee 400. `fee(30) - fee(20)` is 500, more than the 410 paid, and would
	// refund the whole fee.
	let refund = trader.refund_weight(Weight::from_parts(10, 0), &xcm_context());
	assert_eq!(refund, Some(create_holding_asset(CLIENT_ASSET, 10)));
	assert_eq!(trader.fee_held.peek(), square_fee(20));
	assert_eq!(trader.weight_held, Weight::from_parts(20, 0));
}

#[test]
fn superlinear_fee_split_buys_refund_nothing_when_fee_held_below_fee_of_weight_kept() {
	let mut trader = square_fee_trader_after_split_buys();
	// Kept 25 ref time: fee 625, more than the 410 paid. Nothing is refunded and the surplus stays
	// held.
	assert_eq!(trader.refund_weight(Weight::from_parts(5, 0), &xcm_context()), None);
	assert_eq!(trader.fee_held.peek(), 410);
	assert_eq!(trader.weight_held, Weight::from_parts(30, 0));
}

#[test]
fn superlinear_fee_single_buy_refunds_difference_of_fees() {
	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	setup_pool(TARGET_ASSET, 1000, CLIENT_ASSET, 1000);
	let mut trader = SquareFeeTrader::new();
	trader
		.buy_weight(
			Weight::from_parts(30, 0),
			create_holding_asset(CLIENT_ASSET, square_fee(30)),
			&xcm_context(),
		)
		.unwrap();
	// Kept 20 ref time: fee 400.
	let refund = trader.refund_weight(Weight::from_parts(10, 0), &xcm_context());
	assert_eq!(refund, Some(create_holding_asset(CLIENT_ASSET, square_fee(30) - square_fee(20))));
	assert_eq!(trader.fee_held.peek(), square_fee(20));
	assert_eq!(trader.weight_held, Weight::from_parts(20, 0));
}

/// Charges a third of a unit per unit of the larger of the two weight dimensions, rounded down.
/// Rounding down makes buying weight in parts cost up to one unit less per part than buying it at
/// once.
pub struct RoundedDownMaxComponentWeightToFee;
impl WeightToFeeT for RoundedDownMaxComponentWeightToFee {
	type Balance = Balance;
	fn weight_to_fee(weight: &Weight) -> Self::Balance {
		(weight.ref_time().max(weight.proof_size()) / 3).into()
	}
}

fn rounded_down_fee(weight: Weight) -> Balance {
	RoundedDownMaxComponentWeightToFee::weight_to_fee(&weight)
}

pub type RoundedDownFeeTrader = SwapFirstAssetTrader<
	TargetAsset,
	mock::Swap,
	RoundedDownMaxComponentWeightToFee,
	mock::Fungibles,
	mock::FungiblesMatcher,
	(),
	AccountId,
>;

#[test]
fn rounded_down_fee_split_buys_refund_keeps_fee_of_weight_kept() {
	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	setup_pool(TARGET_ASSET, 1000, CLIENT_ASSET, 1000);
	let mut trader = RoundedDownFeeTrader::new();
	// Three buys of 4 ref time, each paying `floor(4 / 3) = 1`. The trader holds 12 ref time, whose
	// fee on its own is 4, but only 3 was paid for it.
	for _ in 0..3 {
		let bought = Weight::from_parts(4, 0);
		trader
			.buy_weight(
				bought,
				create_holding_asset(CLIENT_ASSET, rounded_down_fee(bought)),
				&xcm_context(),
			)
			.unwrap();
	}
	assert_eq!(trader.fee_held.peek(), 3);
	assert_eq!(trader.weight_held, Weight::from_parts(12, 0));

	// Kept 6 ref time: fee 2. `fee(12) - fee(6)` is 2, which would keep only 1.
	let refund = trader.refund_weight(Weight::from_parts(6, 0), &xcm_context());
	assert_eq!(refund, Some(create_holding_asset(CLIENT_ASSET, 1)));
	assert_eq!(trader.fee_held.peek(), rounded_down_fee(Weight::from_parts(6, 0)));
	assert_eq!(trader.weight_held, Weight::from_parts(6, 0));
}

#[test]
fn rounded_down_fee_single_buy_refunds_difference_of_fees() {
	setup_pool(CLIENT_ASSET, 1000, TARGET_ASSET, 1000);
	setup_pool(TARGET_ASSET, 1000, CLIENT_ASSET, 1000);
	let mut trader = RoundedDownFeeTrader::new();
	let bought = Weight::from_parts(12, 0);
	trader
		.buy_weight(
			bought,
			create_holding_asset(CLIENT_ASSET, rounded_down_fee(bought)),
			&xcm_context(),
		)
		.unwrap();
	// Bought at once, the fee held is the fee of the weight held: `fee(12) - fee(6) = 2`.
	let refund = trader.refund_weight(Weight::from_parts(6, 0), &xcm_context());
	assert_eq!(refund, Some(create_holding_asset(CLIENT_ASSET, 2)));
	assert_eq!(trader.fee_held.peek(), rounded_down_fee(Weight::from_parts(6, 0)));
	assert_eq!(trader.weight_held, Weight::from_parts(6, 0));
}

pub mod mock {
	use crate::*;
	use core::cell::RefCell;
	use frame_support::{
		ensure,
		traits::{
			fungibles::{Balanced, DecreaseIssuance, Dust, IncreaseIssuance, Inspect, Unbalanced},
			tokens::{
				DepositConsequence, Fortitude, Fortitude::Polite, Precision::Exact, Preservation,
				Preservation::Preserve, Provenance, WithdrawConsequence,
			},
		},
	};
	use pallet_asset_conversion::QuotePrice;
	use sp_runtime::{traits::One, DispatchError};
	use std::collections::HashMap;
	use xcm::latest::Junction;

	pub type AccountId = u64;
	pub type AssetId = u32;
	pub type Balance = u128;
	pub type Credit = fungibles::Credit<AccountId, Fungibles>;

	thread_local! {
	   pub static TOTAL_ISSUANCE: RefCell<HashMap<AssetId, Balance>> = RefCell::new(HashMap::new());
	   pub static ACCOUNT: RefCell<HashMap<(AssetId, AccountId), Balance>> = RefCell::new(HashMap::new());
	   pub static SWAP: RefCell<HashMap<(AssetId, AssetId), AccountId>> = RefCell::new(HashMap::new());
	}

	pub struct Swap {}

	impl QuotePrice for Swap {
		type Balance = Balance;
		type AssetKind = AssetId;

		fn quote_price_tokens_for_exact_tokens(
			asset1: Self::AssetKind,
			asset2: Self::AssetKind,
			amount: Self::Balance,
			_include_fee: bool,
		) -> Option<Self::Balance> {
			// Check if pool exists
			let pool_exists = SWAP.with(|b| b.borrow().get(&(asset1, asset2)).is_some());
			if pool_exists {
				// 1:1 swap in this mock
				Some(amount)
			} else {
				None
			}
		}

		fn quote_price_exact_tokens_for_tokens(
			asset1: Self::AssetKind,
			asset2: Self::AssetKind,
			amount: Self::Balance,
			_include_fee: bool,
		) -> Option<Self::Balance> {
			// Check if pool exists
			let pool_exists = SWAP.with(|b| b.borrow().get(&(asset1, asset2)).is_some());
			if pool_exists {
				// 1:1 swap in this mock
				Some(amount)
			} else {
				None
			}
		}
	}

	impl SwapCreditT<AccountId> for Swap {
		type Balance = Balance;
		type AssetKind = AssetId;
		type Credit = Credit;
		fn max_path_len() -> u32 {
			2
		}
		fn swap_exact_tokens_for_tokens(
			path: Vec<Self::AssetKind>,
			credit_in: Self::Credit,
			amount_out_min: Option<Self::Balance>,
		) -> Result<Self::Credit, (Self::Credit, DispatchError)> {
			ensure!(2 == path.len(), (credit_in, DispatchError::Unavailable));
			ensure!(
				credit_in.peek() >= amount_out_min.unwrap_or(Self::Balance::zero()),
				(credit_in, DispatchError::Unavailable)
			);
			let swap_res = SWAP.with(|b| b.borrow().get(&(path[0], path[1])).map(|v| *v));
			let pool_account = match swap_res {
				Some(a) => a,
				None => return Err((credit_in, DispatchError::Unavailable)),
			};
			let credit_out = match Fungibles::withdraw(
				path[1],
				&pool_account,
				credit_in.peek(),
				Exact,
				Preserve,
				Polite,
			) {
				Ok(c) => c,
				Err(_) => return Err((credit_in, DispatchError::Unavailable)),
			};
			Fungibles::resolve(&pool_account, credit_in)
				.map_err(|c| (c, DispatchError::Unavailable))?;
			Ok(credit_out)
		}
		fn swap_tokens_for_exact_tokens(
			path: Vec<Self::AssetKind>,
			credit_in: Self::Credit,
			amount_out: Self::Balance,
		) -> Result<(Self::Credit, Self::Credit), (Self::Credit, DispatchError)> {
			ensure!(2 == path.len(), (credit_in, DispatchError::Unavailable));
			ensure!(credit_in.peek() >= amount_out, (credit_in, DispatchError::Unavailable));
			let swap_res = SWAP.with(|b| b.borrow().get(&(path[0], path[1])).map(|v| *v));
			let pool_account = match swap_res {
				Some(a) => a,
				None => return Err((credit_in, DispatchError::Unavailable)),
			};
			let credit_out = match Fungibles::withdraw(
				path[1],
				&pool_account,
				amount_out,
				Exact,
				Preserve,
				Polite,
			) {
				Ok(c) => c,
				Err(_) => return Err((credit_in, DispatchError::Unavailable)),
			};
			let (credit_in, change) = credit_in.split(amount_out);
			Fungibles::resolve(&pool_account, credit_in)
				.map_err(|c| (c, DispatchError::Unavailable))?;
			Ok((credit_out, change))
		}
	}

	pub fn pool_account(asset1: AssetId, asset2: AssetId) -> AccountId {
		(1000 + asset1 * 10 + asset2 * 100).into()
	}

	pub fn setup_pool(asset1: AssetId, liquidity1: Balance, asset2: AssetId, liquidity2: Balance) {
		let account = pool_account(asset1, asset2);
		SWAP.with(|b| b.borrow_mut().insert((asset1, asset2), account));
		let debt1 = Fungibles::deposit(asset1, &account, liquidity1, Exact);
		let debt2 = Fungibles::deposit(asset2, &account, liquidity2, Exact);
		drop(debt1);
		drop(debt2);
	}

	pub struct WeightToFee;
	impl WeightToFeeT for WeightToFee {
		type Balance = Balance;
		fn weight_to_fee(weight: &Weight) -> Self::Balance {
			(weight.ref_time() + weight.proof_size()).into()
		}
	}

	/// Charges one unit per unit of the larger of the two weight dimensions, like `BlockRatioFee`
	/// does.
	pub struct MaxComponentWeightToFee;
	impl WeightToFeeT for MaxComponentWeightToFee {
		type Balance = Balance;
		fn weight_to_fee(weight: &Weight) -> Self::Balance {
			weight.ref_time().max(weight.proof_size()).into()
		}
	}

	pub struct Fungibles {}
	impl Inspect<AccountId> for Fungibles {
		type AssetId = AssetId;
		type Balance = Balance;
		fn total_issuance(asset: Self::AssetId) -> Self::Balance {
			TOTAL_ISSUANCE.with(|b| b.borrow().get(&asset).map_or(Self::Balance::zero(), |b| *b))
		}
		fn minimum_balance(_: Self::AssetId) -> Self::Balance {
			Self::Balance::one()
		}
		fn total_balance(asset: Self::AssetId, who: &AccountId) -> Self::Balance {
			ACCOUNT.with(|b| b.borrow().get(&(asset, *who)).map_or(Self::Balance::zero(), |b| *b))
		}
		fn balance(asset: Self::AssetId, who: &AccountId) -> Self::Balance {
			ACCOUNT.with(|b| b.borrow().get(&(asset, *who)).map_or(Self::Balance::zero(), |b| *b))
		}
		fn reducible_balance(
			asset: Self::AssetId,
			who: &AccountId,
			_: Preservation,
			_: Fortitude,
		) -> Self::Balance {
			ACCOUNT.with(|b| b.borrow().get(&(asset, *who)).map_or(Self::Balance::zero(), |b| *b))
		}
		fn can_deposit(
			_: Self::AssetId,
			_: &AccountId,
			_: Self::Balance,
			_: Provenance,
		) -> DepositConsequence {
			unimplemented!()
		}
		fn can_withdraw(
			_: Self::AssetId,
			_: &AccountId,
			_: Self::Balance,
		) -> WithdrawConsequence<Self::Balance> {
			unimplemented!()
		}
		fn asset_exists(_: Self::AssetId) -> bool {
			unimplemented!()
		}
	}

	impl Unbalanced<AccountId> for Fungibles {
		fn set_total_issuance(asset: Self::AssetId, amount: Self::Balance) {
			TOTAL_ISSUANCE.with(|b| b.borrow_mut().insert(asset, amount));
		}
		fn handle_dust(_: Dust<AccountId, Self>) {
			unimplemented!()
		}
		fn write_balance(
			asset: Self::AssetId,
			who: &AccountId,
			amount: Self::Balance,
		) -> Result<Option<Self::Balance>, DispatchError> {
			let _ = ACCOUNT.with(|b| b.borrow_mut().insert((asset, *who), amount));
			Ok(None)
		}
	}

	impl Balanced<AccountId> for Fungibles {
		type OnDropCredit = DecreaseIssuance<AccountId, Self>;
		type OnDropDebt = IncreaseIssuance<AccountId, Self>;
	}

	pub struct FungiblesMatcher;
	impl MatchesFungibles<AssetId, Balance> for FungiblesMatcher {
		fn matches_fungibles(
			a: &Asset,
		) -> core::result::Result<(AssetId, Balance), xcm_executor::traits::Error> {
			match a {
				Asset { fun: Fungible(amount), id: AssetId(inner_location) } => {
					match inner_location.unpack() {
						(0, [Junction::GeneralIndex(id)]) => {
							Ok(((*id).try_into().unwrap(), *amount))
						},
						_ => Err(xcm_executor::traits::Error::AssetNotHandled),
					}
				},
				_ => Err(xcm_executor::traits::Error::AssetNotHandled),
			}
		}
	}
}
