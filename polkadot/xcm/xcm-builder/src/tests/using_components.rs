// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Polkadot.

// Polkadot is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// Polkadot is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with Polkadot.  If not, see <http://www.gnu.org/licenses/>.

//! Refund tests for `UsingComponents` with a `WeightToFee` that is not linear in weight.
//!
//! The refund for a surplus is `fee(weight_held) - fee(weight_held - surplus)`, so the trader
//! keeps the fee of the weight it still holds. Refunding `fee(surplus)` instead lets a surplus made
//! of only one dimension refund the fee paid for the other dimension, which is then used for free.

use super::*;
use crate::tests::pay::mock::{new_test_ext, AccountId, Balances};
use frame_support::{
	traits::{
		fungible::{Balanced, Credit},
		Imbalance, OnUnbalanced,
	},
	weights::WeightToFee as WeightToFeeT,
};

/// Charges one unit per unit of the larger of the two weight dimensions, like `BlockRatioFee`
/// does.
pub struct MaxComponentWeightToFee;
impl WeightToFeeT for MaxComponentWeightToFee {
	type Balance = u128;
	fn weight_to_fee(weight: &Weight) -> Self::Balance {
		weight.ref_time().max(weight.proof_size()).into()
	}
}

fn fee(weight: Weight) -> u128 {
	MaxComponentWeightToFee::weight_to_fee(&weight)
}

parameter_types! {
	pub NativeLocation: Location = Here.into_location();
	/// The fee kept by the trader when it is dropped.
	pub static KeptFee: u128 = 0;
}

pub struct RecordKeptFee;
impl OnUnbalanced<Credit<AccountId, Balances>> for RecordKeptFee {
	fn on_nonzero_unbalanced(credit: Credit<AccountId, Balances>) {
		KeptFee::set(KeptFee::get() + credit.peek());
	}
}

type Trader =
	UsingComponents<MaxComponentWeightToFee, NativeLocation, AccountId, Balances, RecordKeptFee>;

fn context() -> XcmContext {
	XcmContext { origin: None, message_id: XcmHash::default(), topic: None }
}

fn native_payment(amount: u128) -> AssetsInHolding {
	AssetsInHolding::new_from_fungible_credit(
		AssetId(Here.into()),
		Box::new(Balances::issue(amount)),
	)
}

fn native_amount(holding: &Option<AssetsInHolding>) -> u128 {
	holding
		.as_ref()
		.and_then(|holding| holding.fungible.get(&AssetId(Here.into())))
		.map(|credit| credit.amount())
		.unwrap_or(0)
}

/// Buys `bought` paying exactly its fee, refunds each new surplus in turn and returns the amount
/// refunded for each of them along with the fee kept by the trader once dropped.
///
/// Surplus is offered like `XcmExecutor::refund_surplus` does: each time, all the surplus not yet
/// refunded is offered, so a surplus refunded with nothing is offered again with the next one.
/// Any refund counts the whole surplus offered as refunded, as the executor accrues all of it to
/// `total_refunded`.
fn buy_then_refund(bought: Weight, surpluses: &[Weight]) -> (Vec<u128>, u128) {
	KeptFee::set(0);
	let mut trader = Trader::new();
	let change = trader
		.buy_weight(bought, native_payment(fee(bought)), &context())
		.expect("payment covers the fee; qed");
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
			native_amount(&refund)
		})
		.collect();
	drop(trader);
	(refunds, KeptFee::get())
}

#[test]
fn ref_time_only_surplus_does_not_refund_proof_size_fee() {
	new_test_ext().execute_with(|| {
		// The fee is set by ref time (100), proof size alone would cost 60.
		let bought = Weight::from_parts(100, 60);
		// The surplus is ref time only, so the proof size was used in full and its fee (60)
		// must be kept. Refunding `fee(surplus)` would give back 90 and keep only 10.
		let (refunds, kept) = buy_then_refund(bought, &[Weight::from_parts(90, 0)]);
		assert_eq!(refunds, vec![40]);
		assert_eq!(kept, 60);
	});
}

#[test]
fn whole_ref_time_surplus_does_not_refund_whole_fee() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		// Refunding `fee(surplus)` would refund the whole fee and the proof size used would be
		// free.
		let (refunds, kept) = buy_then_refund(bought, &[Weight::from_parts(100, 0)]);
		assert_eq!(refunds, vec![40]);
		assert_eq!(kept, 60);
	});
}

#[test]
fn surplus_in_dimension_that_does_not_set_the_fee_refunds_nothing() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		// Ref time still sets the fee of the weight kept, so nothing is refunded.
		for surplus in [Weight::from_parts(0, 30), Weight::from_parts(0, 60)] {
			let (refunds, kept) = buy_then_refund(bought, &[surplus]);
			assert_eq!(refunds, vec![0], "surplus {surplus:?}");
			assert_eq!(kept, 100, "surplus {surplus:?}");
		}
	});
}

#[test]
fn surplus_worth_nothing_stays_held() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		// (0, 30) is worth nothing while ref time sets the fee, so nothing is refunded for it and
		// it stays held. The executor offers it again with the next surplus: (80, 30) is refunded
		// from (100, 60) and the weight kept is (20, 30), whose fee (30) is kept. Had (0, 30) been
		// given back with nothing, (80, 30) would be refunded from (100, 30), keeping only 20.
		let (refunds, kept) =
			buy_then_refund(bought, &[Weight::from_parts(0, 30), Weight::from_parts(80, 0)]);
		assert_eq!(refunds, vec![0, 70]);
		assert_eq!(kept, 30);
	});
}

#[test]
fn surplus_in_dimension_that_sets_the_fee_refunds_until_other_dimension_takes_over() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		// Up to 40 of ref time can be refunded at full price, beyond that proof size sets the
		// fee of what is kept.
		for (surplus_ref_time, expected_refund) in
			[(1, 1), (30, 30), (39, 39), (40, 40), (41, 40), (70, 40), (100, 40)]
		{
			let surplus = Weight::from_parts(surplus_ref_time, 0);
			let (refunds, kept) = buy_then_refund(bought, &[surplus]);
			assert_eq!(refunds, vec![expected_refund], "surplus {surplus:?}");
			assert_eq!(kept, 100 - expected_refund, "surplus {surplus:?}");
			assert_eq!(kept, fee(bought - surplus), "surplus {surplus:?}");
		}
	});
}

#[test]
fn surplus_in_both_dimensions_keeps_fee_of_weight_kept() {
	new_test_ext().execute_with(|| {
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
	});
}

#[test]
fn surplus_of_one_dimension_refunds_nothing_when_dimensions_are_equal() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 100);
		for surplus in [Weight::from_parts(100, 0), Weight::from_parts(0, 100)] {
			let (refunds, kept) = buy_then_refund(bought, &[surplus]);
			assert_eq!(refunds, vec![0], "surplus {surplus:?}");
			assert_eq!(kept, 100, "surplus {surplus:?}");
		}
	});
}

#[test]
fn whole_surplus_refunds_whole_fee() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		let (refunds, kept) = buy_then_refund(bought, &[bought]);
		assert_eq!(refunds, vec![100]);
		assert_eq!(kept, 0);
	});
}

#[test]
fn surplus_larger_than_bought_is_capped_per_dimension() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		// Capped to (100, 0).
		let (refunds, kept) = buy_then_refund(bought, &[Weight::from_parts(1_000, 0)]);
		assert_eq!(refunds, vec![40]);
		assert_eq!(kept, 60);
		// Capped to the whole weight bought.
		let (refunds, kept) = buy_then_refund(bought, &[Weight::from_parts(1_000, 1_000)]);
		assert_eq!(refunds, vec![100]);
		assert_eq!(kept, 0);
	});
}

#[test]
fn nothing_is_refunded_after_whole_weight_is_refunded() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		let (refunds, kept) = buy_then_refund(bought, &[bought, Weight::from_parts(1, 1), bought]);
		assert_eq!(refunds, vec![100, 0, 0]);
		assert_eq!(kept, 0);
	});
}

#[test]
fn successive_refunds_keep_fee_of_weight_kept() {
	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		let (refunds, kept) = buy_then_refund(
			bought,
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
	});
}

#[test]
fn splitting_surplus_refunds_the_same_as_refunding_it_at_once() {
	new_test_ext().execute_with(|| {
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
			let total_surplus =
				split.iter().fold(Weight::zero(), |total, surplus| total + *surplus);
			let (refunds, kept) = buy_then_refund(bought, split);
			let refunded: u128 = refunds.iter().sum();
			assert_eq!(refunded, fee(bought) - fee(bought - total_surplus), "split {split:?}");
			assert_eq!(kept, fee(bought - total_surplus), "split {split:?}");
		}
	});
}

#[test]
fn refunds_after_buying_twice_never_exceed_what_was_paid() {
	new_test_ext().execute_with(|| {
		KeptFee::set(0);
		let mut trader = Trader::new();
		// Each purchase is priced on its own: 100 + 100 = 200 paid for (100, 100), whose fee
		// on its own is only 100.
		for bought in [Weight::from_parts(100, 0), Weight::from_parts(0, 100)] {
			let change = trader
				.buy_weight(bought, native_payment(fee(bought)), &context())
				.expect("payment covers the fee; qed");
			assert!(change.is_empty());
		}
		// Kept (0, 100): fee 100.
		let refund = trader.refund_weight(Weight::from_parts(100, 0), &context());
		assert_eq!(native_amount(&refund), 0);
		// Kept (0, 0): fee 0. The surplus refunded with nothing is offered again.
		let refund = trader.refund_weight(Weight::from_parts(100, 100), &context());
		assert_eq!(native_amount(&refund), 100);
		drop(trader);
		// The extra paid for buying in two parts is not refunded.
		assert_eq!(KeptFee::get(), 100);
	});
}

#[test]
fn linear_fee_refunds_fee_of_surplus() {
	pub struct SumWeightToFee;
	impl WeightToFeeT for SumWeightToFee {
		type Balance = u128;
		fn weight_to_fee(weight: &Weight) -> Self::Balance {
			(weight.ref_time() + weight.proof_size()).into()
		}
	}
	type LinearTrader =
		UsingComponents<SumWeightToFee, NativeLocation, AccountId, Balances, RecordKeptFee>;

	new_test_ext().execute_with(|| {
		let bought = Weight::from_parts(100, 60);
		for surplus in [
			Weight::from_parts(90, 0),
			Weight::from_parts(0, 60),
			Weight::from_parts(50, 50),
			Weight::from_parts(100, 60),
		] {
			KeptFee::set(0);
			let mut trader = LinearTrader::new();
			let change = trader
				.buy_weight(
					bought,
					native_payment(SumWeightToFee::weight_to_fee(&bought)),
					&context(),
				)
				.expect("payment covers the fee; qed");
			assert!(change.is_empty());
			let refund = trader.refund_weight(surplus, &context());
			// With a linear fee the difference of fees is the fee of the surplus.
			assert_eq!(
				native_amount(&refund),
				SumWeightToFee::weight_to_fee(&surplus),
				"surplus {surplus:?}"
			);
			drop(trader);
			assert_eq!(
				KeptFee::get(),
				SumWeightToFee::weight_to_fee(&(bought - surplus)),
				"surplus {surplus:?}"
			);
		}
	});
}

#[test]
fn ref_time_only_refunds_worth_nothing_do_not_release_ref_time() {
	new_test_ext().execute_with(|| {
		KeptFee::set(0);
		let mut trader = Trader::new();
		// Proof size sets the fee (100); 90 of it is padding that is never used.
		let bought = Weight::from_parts(60, 100);
		let change = trader
			.buy_weight(bought, native_payment(fee(bought)), &context())
			.expect("payment covers the fee; qed");
		assert!(change.is_empty());
		// A ref time only surplus is worth nothing while proof size sets the fee. The executor
		// offers it again on every `RefundSurplus`, as nothing was refunded for it.
		for _ in 0..3 {
			assert!(trader.refund_weight(Weight::from_parts(20, 0), &context()).is_none());
		}
		// The proof size padding is released along with the ref time surplus offered again. The
		// weight kept is (40, 10), so its fee (40) is kept.
		let refund = trader.refund_weight(Weight::from_parts(20, 90), &context());
		assert_eq!(native_amount(&refund), 60);
		drop(trader);
		assert_eq!(KeptFee::get(), fee(Weight::from_parts(40, 10)));
	});
}

/// Charges the square of the ref time, ignoring proof size. Superadditive: buying weight in parts
/// costs less than buying it at once.
pub struct SquareWeightToFee;
impl WeightToFeeT for SquareWeightToFee {
	type Balance = u128;
	fn weight_to_fee(weight: &Weight) -> Self::Balance {
		let ref_time: u128 = weight.ref_time().into();
		ref_time * ref_time
	}
}

fn square_fee(ref_time: u64) -> u128 {
	SquareWeightToFee::weight_to_fee(&Weight::from_parts(ref_time, 0))
}

type SquareFeeTrader =
	UsingComponents<SquareWeightToFee, NativeLocation, AccountId, Balances, RecordKeptFee>;

/// Buys 20 ref time (fee 400), then 1 ref time ten times (fee 1 each). The trader holds 30 ref
/// time, whose fee on its own is 900, but only 410 was paid for it.
fn square_fee_trader_after_split_buys() -> SquareFeeTrader {
	let mut trader = SquareFeeTrader::new();
	let parts = core::iter::once(20).chain(core::iter::repeat(1).take(10));
	for ref_time in parts {
		let bought = Weight::from_parts(ref_time, 0);
		let change = trader
			.buy_weight(bought, native_payment(square_fee(ref_time)), &context())
			.expect("payment covers the fee; qed");
		assert!(change.is_empty());
	}
	trader
}

#[test]
fn superlinear_fee_split_buys_refund_keeps_fee_of_weight_kept() {
	new_test_ext().execute_with(|| {
		KeptFee::set(0);
		let mut trader = square_fee_trader_after_split_buys();
		// Kept 20 ref time: fee 400. `fee(30) - fee(20)` is 500, more than the 410 paid, and
		// would refund the whole fee.
		let refund = trader.refund_weight(Weight::from_parts(10, 0), &context());
		assert_eq!(native_amount(&refund), 10);
		drop(trader);
		assert_eq!(KeptFee::get(), square_fee(20));
	});
}

#[test]
fn superlinear_fee_split_buys_refund_nothing_when_fee_held_below_fee_of_weight_kept() {
	new_test_ext().execute_with(|| {
		KeptFee::set(0);
		let mut trader = square_fee_trader_after_split_buys();
		// Kept 25 ref time: fee 625, more than the 410 paid. Nothing is refunded.
		let refund = trader.refund_weight(Weight::from_parts(5, 0), &context());
		assert!(refund.is_none());
		drop(trader);
		assert_eq!(KeptFee::get(), 410);
	});
}

#[test]
fn superlinear_fee_single_buy_refunds_difference_of_fees() {
	new_test_ext().execute_with(|| {
		KeptFee::set(0);
		let mut trader = SquareFeeTrader::new();
		let bought = Weight::from_parts(30, 0);
		let change = trader
			.buy_weight(bought, native_payment(square_fee(30)), &context())
			.expect("payment covers the fee; qed");
		assert!(change.is_empty());
		// Kept 20 ref time: fee 400.
		let refund = trader.refund_weight(Weight::from_parts(10, 0), &context());
		assert_eq!(native_amount(&refund), square_fee(30) - square_fee(20));
		drop(trader);
		assert_eq!(KeptFee::get(), square_fee(20));
	});
}

/// Charges a third of a unit per unit of the larger of the two weight dimensions, rounded down.
/// Rounding down makes buying weight in parts cost up to one unit less per part than buying it at
/// once.
pub struct RoundedDownMaxComponentWeightToFee;
impl WeightToFeeT for RoundedDownMaxComponentWeightToFee {
	type Balance = u128;
	fn weight_to_fee(weight: &Weight) -> Self::Balance {
		(weight.ref_time().max(weight.proof_size()) / 3).into()
	}
}

fn rounded_down_fee(weight: Weight) -> u128 {
	RoundedDownMaxComponentWeightToFee::weight_to_fee(&weight)
}

type RoundedDownFeeTrader = UsingComponents<
	RoundedDownMaxComponentWeightToFee,
	NativeLocation,
	AccountId,
	Balances,
	RecordKeptFee,
>;

#[test]
fn rounded_down_fee_split_buys_refund_keeps_fee_of_weight_kept() {
	new_test_ext().execute_with(|| {
		KeptFee::set(0);
		let mut trader = RoundedDownFeeTrader::new();
		// Three buys of 4 ref time, each paying `floor(4 / 3) = 1`. The trader holds 12 ref time,
		// whose fee on its own is 4, but only 3 was paid for it.
		for _ in 0..3 {
			let bought = Weight::from_parts(4, 0);
			let change = trader
				.buy_weight(bought, native_payment(rounded_down_fee(bought)), &context())
				.expect("payment covers the fee; qed");
			assert!(change.is_empty());
		}
		// Kept 6 ref time: fee 2. `fee(12) - fee(6)` is 2, which would keep only 1.
		let refund = trader.refund_weight(Weight::from_parts(6, 0), &context());
		assert_eq!(native_amount(&refund), 1);
		drop(trader);
		assert_eq!(KeptFee::get(), rounded_down_fee(Weight::from_parts(6, 0)));
	});
}

#[test]
fn rounded_down_fee_single_buy_refunds_difference_of_fees() {
	new_test_ext().execute_with(|| {
		KeptFee::set(0);
		let mut trader = RoundedDownFeeTrader::new();
		let bought = Weight::from_parts(12, 0);
		let change = trader
			.buy_weight(bought, native_payment(rounded_down_fee(bought)), &context())
			.expect("payment covers the fee; qed");
		assert!(change.is_empty());
		// Bought at once, the fee held is the fee of the weight held: `fee(12) - fee(6) = 2`.
		let refund = trader.refund_weight(Weight::from_parts(6, 0), &context());
		assert_eq!(native_amount(&refund), 2);
		drop(trader);
		assert_eq!(KeptFee::get(), rounded_down_fee(Weight::from_parts(6, 0)));
	});
}

/// Executes messages with [`UsingComponents`] through the [`XcmExecutor`].
mod through_executor {
	use super::*;
	use crate::{
		tests::pay::mock::{RuntimeCall, SovereignAccountOf, UniversalLocation, XcmPallet},
		AllowUnpaidExecutionFrom, FungibleAdapter, IsConcrete,
	};
	use frame_support::traits::{fungible::Mutate, Everything, Nothing};

	/// Weighs `ClearTopic` as ref time only work, `ClearError` as proof size only work and
	/// `ClearTransactStatus` as a large proof size, which a message can use as padding it never
	/// runs. Every other instruction weighs nothing, apart from the messages nested in it.
	pub struct PerInstructionWeigher;
	impl<C> WeightBounds<C> for PerInstructionWeigher {
		fn weight(message: &mut Xcm<C>, _: Weight) -> Result<Weight, InstructionError> {
			message.0.iter_mut().enumerate().try_fold(
				Weight::zero(),
				|total, (index, instruction)| {
					let index = index.try_into().unwrap_or(InstructionIndex::MAX);
					Self::instr_weight(instruction)
						.map(|weight| total.saturating_add(weight))
						.map_err(|error| InstructionError { index, error })
				},
			)
		}

		fn instr_weight(instruction: &mut Instruction<C>) -> Result<Weight, XcmError> {
			Ok(match instruction {
				ClearTopic => Weight::from_parts(20, 0),
				ClearError => Weight::from_parts(0, 10),
				ClearTransactStatus => Weight::from_parts(0, 90),
				SetErrorHandler(xcm) | SetAppendix(xcm) => {
					Self::weight(xcm, Weight::MAX).map_err(|error| error.error)?
				},
				_ => Weight::zero(),
			})
		}
	}

	pub struct RefundSurplusXcmConfig;
	impl xcm_executor::Config for RefundSurplusXcmConfig {
		type RuntimeCall = RuntimeCall;
		type XcmSender = ();
		type XcmEventEmitter = XcmPallet;
		type AssetTransactor = FungibleAdapter<
			Balances,
			IsConcrete<NativeLocation>,
			SovereignAccountOf,
			AccountId,
			(),
		>;
		type OriginConverter = ();
		type IsReserve = ();
		type IsTeleporter = ();
		type UniversalLocation = UniversalLocation;
		type Barrier = AllowUnpaidExecutionFrom<Everything>;
		type Weigher = PerInstructionWeigher;
		type Trader = Trader;
		type ResponseHandler = XcmPallet;
		type AssetTrap = XcmPallet;
		type AssetLocker = ();
		type AssetExchanger = ();
		type SubscriptionService = XcmPallet;
		type PalletInstancesInfo = ();
		type MaxAssetsIntoHolding = ConstU32<64>;
		type FeeManager = ();
		type MessageExporter = ();
		type UniversalAliases = Nothing;
		type CallDispatcher = Self::RuntimeCall;
		type SafeCallFilter = Everything;
		type Aliasers = Nothing;
		type TransactionalProcessor = ();
		type HrmpNewChannelOpenRequestHandler = ();
		type HrmpChannelAcceptedHandler = ();
		type HrmpChannelClosingHandler = ();
		type XcmRecorder = XcmPallet;
	}

	const SENDER: [u8; 32] = [7; 32];
	const INITIAL_BALANCE: u128 = 1_000_000;

	/// Funds `SENDER`, executes `message` from it and returns how much it was charged, checking
	/// the trader kept exactly that.
	fn execute_and_charge(message: Xcm<RuntimeCall>) -> u128 {
		KeptFee::set(0);
		let sender = AccountId::new(SENDER);
		Balances::set_balance(&sender, INITIAL_BALANCE);
		let origin = Location::new(0, [Junction::AccountId32 { network: None, id: SENDER }]);
		let mut id = message.using_encoded(sp_io::hashing::blake2_256);
		let outcome = XcmExecutor::<RefundSurplusXcmConfig>::prepare_and_execute(
			origin,
			message,
			&mut id,
			Weight::MAX,
			Weight::zero(),
		);
		assert!(matches!(outcome, Outcome::Complete { .. }), "outcome {outcome:?}");
		let charged = INITIAL_BALANCE - Balances::free_balance(&sender);
		assert_eq!(KeptFee::get(), charged);
		charged
	}

	/// Buys (60, 100), where 90 of the proof size is an appendix that never runs, uses (40, 10)
	/// and refunds the surplus, calling `RefundSurplus` `ref_time_only_refunds` times while the
	/// surplus is ref time only.
	fn proof_padded_message(ref_time_only_refunds: usize) -> Xcm<RuntimeCall> {
		let origin = Location::new(0, [Junction::AccountId32 { network: None, id: SENDER }]);
		let mut instructions = vec![
			WithdrawAsset((Here, 1_000u128).into()),
			// Buys the weight of the whole message: (60, 100), whose fee (100) is set by proof
			// size.
			BuyExecution {
				fees: (Here, 1_000u128).into(),
				weight_limit: Limited(Weight::from_parts(60, 100)),
			},
			// Proof size padding, weighed but never run.
			SetAppendix(Xcm(vec![ClearTransactStatus])),
			// The work actually done: (40, 10).
			ClearTopic,
			ClearTopic,
			ClearError,
			// An error handler that is dropped: a ref time only surplus of (20, 0).
			SetErrorHandler(Xcm(vec![ClearTopic])),
			SetErrorHandler(Xcm(vec![])),
		];
		instructions.extend((0..ref_time_only_refunds).map(|_| RefundSurplus));
		instructions.extend([
			// Drops the padding: a proof size surplus of (0, 90).
			SetAppendix(Xcm(vec![])),
			RefundSurplus,
			DepositAsset { assets: Wild(All), beneficiary: origin },
		]);
		Xcm(instructions)
	}

	#[test]
	fn repeated_refund_surplus_with_ref_time_only_surplus_keeps_ref_time_fee() {
		new_test_ext().execute_with(|| {
			let used = Weight::from_parts(40, 10);
			for ref_time_only_refunds in [0, 1, 3, 10] {
				// Repeating `RefundSurplus` while only ref time is surplus must not lower the ref
				// time the trader holds: the sender pays the fee of the weight used, set by its
				// ref time.
				assert_eq!(
					execute_and_charge(proof_padded_message(ref_time_only_refunds)),
					fee(used),
					"{ref_time_only_refunds} ref time only refunds"
				);
			}
		});
	}
}
