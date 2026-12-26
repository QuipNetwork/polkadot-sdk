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

use alloc::boxed::Box;
use codec::Decode;
use core::{convert::Infallible, marker::PhantomData, result::Result};
use frame_support::{
	dispatch::GetDispatchInfo,
	traits::{
		fungible::{Balanced, Credit, Imbalance, Inspect},
		tokens::imbalance::{ImbalanceAccounting, UnsafeManualAccounting},
		Get, Imbalance as ImbalanceT, OnUnbalanced as OnUnbalancedT,
	},
	weights::{
		constants::{WEIGHT_PROOF_SIZE_PER_MB, WEIGHT_REF_TIME_PER_SECOND},
		WeightToFee as WeightToFeeT,
	},
};
use sp_runtime::traits::{Saturating, Zero};
use xcm::latest::{prelude::*, GetWeight, Weight};
use xcm_executor::{
	traits::{WeightBounds, WeightTrader},
	AssetsInHolding,
};

pub struct FixedWeightBounds<T, C, M>(PhantomData<(T, C, M)>);

impl<T: Get<Weight>, C: Decode + GetDispatchInfo, M: Get<u32>> WeightBounds<C>
	for FixedWeightBounds<T, C, M>
{
	fn weight(message: &mut Xcm<C>, weight_limit: Weight) -> Result<Weight, InstructionError> {
		tracing::trace!(target: "xcm::weight", ?message, "FixedWeightBounds");
		let mut instructions_left = M::get();
		Self::weight_with_limit(message, &mut instructions_left, weight_limit).inspect_err(
			|&error| {
				tracing::debug!(
					target: "xcm::weight",
					?error,
					?instructions_left,
					message_length = ?message.0.len(),
					"Weight calculation failed for message"
				);
			},
		)
	}
	fn instr_weight(instruction: &mut Instruction<C>) -> Result<Weight, XcmError> {
		let mut max_value = u32::MAX;
		Self::instr_weight_with_limit(instruction, &mut max_value, Weight::MAX).inspect_err(
			|&error| {
				tracing::debug!(
					target: "xcm::weight",
					?error,
					?instruction,
					instrs_limit = ?max_value,
					"Weight calculation failed for instruction"
				);
			},
		)
	}
}

impl<T: Get<Weight>, C: Decode + GetDispatchInfo, M> FixedWeightBounds<T, C, M> {
	fn weight_with_limit(
		message: &mut Xcm<C>,
		instructions_left: &mut u32,
		weight_limit: Weight,
	) -> Result<Weight, InstructionError> {
		let mut total_weight: Weight = Weight::zero();
		for (index, instruction) in message.0.iter_mut().enumerate() {
			let index = index.try_into().unwrap_or(InstructionIndex::MAX);
			*instructions_left = instructions_left
				.checked_sub(1)
				.ok_or_else(|| InstructionError { index, error: XcmError::ExceedsStackLimit })?;
			let instruction_weight =
				&Self::instr_weight_with_limit(instruction, instructions_left, weight_limit)
					.map_err(|error| InstructionError { index, error })?;
			total_weight = total_weight
				.checked_add(instruction_weight)
				.ok_or(InstructionError { index, error: XcmError::Overflow })?;
			if total_weight.any_gt(weight_limit) {
				return Err(InstructionError {
					index,
					error: XcmError::WeightLimitReached(total_weight),
				});
			}
		}
		Ok(total_weight)
	}

	fn instr_weight_with_limit(
		instruction: &mut Instruction<C>,
		instructions_left: &mut u32,
		weight_limit: Weight,
	) -> Result<Weight, XcmError> {
		let instruction_weight = match instruction {
			Transact { ref mut call, .. } => {
				call.ensure_decoded()
					.map_err(|_| XcmError::FailedToDecode)?
					.get_dispatch_info()
					.call_weight
			},
			SetErrorHandler(xcm) | SetAppendix(xcm) | ExecuteWithOrigin { xcm, .. } => {
				Self::weight_with_limit(xcm, instructions_left, weight_limit)
					.map_err(|outcome_error| outcome_error.error)?
			},
			_ => Weight::zero(),
		};
		let total_weight = T::get().checked_add(&instruction_weight).ok_or(XcmError::Overflow)?;
		Ok(total_weight)
	}
}

pub struct WeightInfoBounds<W, C, M>(PhantomData<(W, C, M)>);

impl<W, C, M> WeightBounds<C> for WeightInfoBounds<W, C, M>
where
	W: XcmWeightInfo<C>,
	C: Decode + GetDispatchInfo,
	M: Get<u32>,
	Instruction<C>: xcm::latest::GetWeight<W>,
{
	fn weight(message: &mut Xcm<C>, weight_limit: Weight) -> Result<Weight, InstructionError> {
		tracing::trace!(target: "xcm::weight", ?message, "WeightInfoBounds");
		let mut instructions_left = M::get();
		Self::weight_with_limit(message, &mut instructions_left, weight_limit).inspect_err(
			|&error| {
				tracing::debug!(
					target: "xcm::weight",
					?error,
					?instructions_left,
					message_length = ?message.0.len(),
					"Weight calculation failed for message"
				);
			},
		)
	}
	fn instr_weight(instruction: &mut Instruction<C>) -> Result<Weight, XcmError> {
		let mut max_value = u32::MAX;
		Self::instr_weight_with_limit(instruction, &mut max_value, Weight::MAX).inspect_err(
			|&error| {
				tracing::debug!(
					target: "xcm::weight",
					?error,
					?instruction,
					instrs_limit = ?max_value,
					"Weight calculation failed for instruction"
				);
			},
		)
	}
}

impl<W, C, M> WeightInfoBounds<W, C, M>
where
	W: XcmWeightInfo<C>,
	C: Decode + GetDispatchInfo,
	M: Get<u32>,
	Instruction<C>: xcm::latest::GetWeight<W>,
{
	fn weight_with_limit(
		message: &mut Xcm<C>,
		instructions_left: &mut u32,
		weight_limit: Weight,
	) -> Result<Weight, InstructionError> {
		let mut total_weight: Weight = Weight::zero();
		for (index, instruction) in message.0.iter_mut().enumerate() {
			let index = index.try_into().unwrap_or(u8::MAX);
			*instructions_left = instructions_left
				.checked_sub(1)
				.ok_or_else(|| InstructionError { index, error: XcmError::ExceedsStackLimit })?;
			let instruction_weight =
				&Self::instr_weight_with_limit(instruction, instructions_left, weight_limit)
					.map_err(|error| InstructionError { index, error })?;
			total_weight = total_weight
				.checked_add(instruction_weight)
				.ok_or(InstructionError { index, error: XcmError::Overflow })?;
			if total_weight.any_gt(weight_limit) {
				return Err(InstructionError {
					index,
					error: XcmError::WeightLimitReached(total_weight),
				});
			}
		}
		Ok(total_weight)
	}

	fn instr_weight_with_limit(
		instruction: &mut Instruction<C>,
		instructions_left: &mut u32,
		weight_limit: Weight,
	) -> Result<Weight, XcmError> {
		let instruction_weight = match instruction {
			Transact { ref mut call, .. } => {
				call.ensure_decoded()
					.map_err(|_| XcmError::FailedToDecode)?
					.get_dispatch_info()
					.call_weight
			},
			SetErrorHandler(xcm) | SetAppendix(xcm) => {
				Self::weight_with_limit(xcm, instructions_left, weight_limit)
					.map_err(|outcome_error| outcome_error.error)?
			},
			_ => Weight::zero(),
		};
		let total_weight = instruction
			.weight()
			.checked_add(&instruction_weight)
			.ok_or(XcmError::Overflow)?;
		Ok(total_weight)
	}
}

/// Function trait for handling some revenue. Similar to a negative imbalance (credit) handler, but
/// for a `Asset`. Sensible implementations will deposit the asset in some known treasury or
/// block-author account.
pub trait TakeRevenue {
	/// Do something with the given `revenue`.
	fn take_revenue(revenue: AssetsInHolding);
}

/// Null implementation just burns the revenue (drops imbalance).
impl TakeRevenue for () {
	fn take_revenue(_revenue: AssetsInHolding) {}
}

/// Simple fee calculator that requires payment in a single fungible at a fixed rate.
///
/// The constant `Get` type parameter should be the fungible ID, the amount of it required for one
/// second of weight and the amount required for 1 MB of proof.
pub struct FixedRateOfFungible<T: Get<(AssetId, u128, u128)>, R: TakeRevenue>(
	Weight,
	AssetsInHolding,
	PhantomData<(T, R)>,
);

impl<T: Get<(AssetId, u128, u128)>, R: TakeRevenue> WeightTrader for FixedRateOfFungible<T, R> {
	fn new() -> Self {
		Self(Weight::zero(), AssetsInHolding::new(), PhantomData)
	}

	fn buy_weight(
		&mut self,
		weight: Weight,
		mut payment: AssetsInHolding,
		context: &XcmContext,
	) -> Result<AssetsInHolding, (AssetsInHolding, XcmError)> {
		let (id, units_per_second, units_per_mb) = T::get();
		tracing::trace!(
			target: "xcm::weight",
			?id, ?weight, ?payment, ?context,
			"FixedRateOfFungible::buy_weight",
		);
		let amount = (units_per_second * (weight.ref_time() as u128) /
			(WEIGHT_REF_TIME_PER_SECOND as u128)) +
			(units_per_mb * (weight.proof_size() as u128) / (WEIGHT_PROOF_SIZE_PER_MB as u128));
		if amount == 0 {
			return Ok(payment);
		}
		let to_charge: Asset = (id, amount).into();
		if let Ok(taken) = payment.try_take(to_charge.into()) {
			self.0 = self.0.saturating_add(weight);
			self.1.subsume_assets(taken);
			Ok(payment)
		} else {
			Err((payment, XcmError::TooExpensive))
		}
	}

	fn refund_weight(&mut self, weight: Weight, context: &XcmContext) -> Option<AssetsInHolding> {
		let (id, _, _) = T::get();
		let weight = weight.min(self.0);
		tracing::trace!(target: "xcm::weight", ?id, ?weight, ?context, "FixedRateOfFungible::refund_weight");
		let quote = self.quote_weight(weight, id, context).ok()?;
		// Subtract refunded weight.
		self.0 -= weight;
		if quote.fun == Fungible(0) {
			return None;
		}
		// Refund equivalent assets in holding from trader to caller.
		let refunded = self.1.saturating_take(quote.into());
		if refunded.is_empty() {
			None
		} else {
			Some(refunded)
		}
	}

	fn quote_weight(
		&mut self,
		weight: Weight,
		given: AssetId,
		context: &XcmContext,
	) -> Result<Asset, XcmError> {
		let (id, units_per_second, units_per_mb) = T::get();
		tracing::trace!(
			target: "xcm::weight",
			?id, ?weight, ?given, ?context,
			"FixedRateOfFungible::quote_weight",
		);
		if weight.is_zero() {
			return Err(XcmError::NoDeal);
		}
		if given != id {
			return Err(XcmError::NotHoldingFees);
		}
		let amount = (units_per_second * (weight.ref_time() as u128) /
			(WEIGHT_REF_TIME_PER_SECOND as u128)) +
			(units_per_mb * (weight.proof_size() as u128) / (WEIGHT_PROOF_SIZE_PER_MB as u128));
		Ok(Asset { id, fun: Fungible(amount) })
	}
}

impl<T: Get<(AssetId, u128, u128)>, R: TakeRevenue> Drop for FixedRateOfFungible<T, R> {
	fn drop(&mut self) {
		if !self.1.is_empty() {
			let mut taken = AssetsInHolding::new();
			core::mem::swap(&mut self.1, &mut taken);
			R::take_revenue(taken);
		}
	}
}

/// The refund a [`WeightTrader`] gives back for unused weight, as priced by [`weight_refund`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WeightRefund<Balance> {
	/// The fee to give back.
	pub amount: Balance,
	/// The weight the trader still holds once `amount` is given back.
	///
	/// A trader should only hold this weight from then on if it gives back a non-zero refund. A
	/// surplus refunded with nothing stays held: the executor offers it again, as it was not
	/// refunded, and it is then priced against the whole weight held.
	pub remaining_weight: Weight,
}

/// Prices the refund of `surplus` weight for a [`WeightTrader`] that holds `weight_held`, the
/// weight paid for and not yet refunded, and `fee_held`, the fee paid for it.
///
/// Only weight that is held can be refunded, so `surplus` is capped by `weight_held` per
/// dimension. The refund is then
///
/// `min(fee(weight_held), fee_held) - fee(weight_held - surplus)`
///
/// If `fee` is linear, this is the same as `fee(surplus)`. If it is not linear, such as the max of
/// the ref time and proof size fees, this is the correct refund and `fee(surplus)` is not: the
/// trader keeps exactly the fee of the weight it still holds, so a surplus in only one dimension
/// can't refund the fee paid for the other.
///
/// `fee_held` is below `fee(weight_held)` only if `fee` is superadditive and weight was bought in
/// parts. Capping by it, the trader still keeps at least the fee of the weight it holds, or all of
/// `fee_held` if that is less.
///
/// Fails if `fee` fails.
pub fn weight_refund<Balance, Error>(
	weight_held: Weight,
	surplus: Weight,
	fee_held: Balance,
	fee: impl Fn(&Weight) -> Result<Balance, Error>,
) -> Result<WeightRefund<Balance>, Error>
where
	Balance: Copy + Ord + Saturating + Zero,
{
	let surplus = surplus.min(weight_held);
	if surplus.is_zero() {
		return Ok(WeightRefund { amount: Zero::zero(), remaining_weight: weight_held });
	}
	let remaining_weight = weight_held.saturating_sub(surplus);
	let amount = fee(&weight_held)?.min(fee_held).saturating_sub(fee(&remaining_weight)?);
	Ok(WeightRefund { amount, remaining_weight })
}

/// Weight trader which uses the configured `WeightToFee` to set the right price for weight and then
/// places any weight bought into the right account.
pub struct UsingComponents<
	WeightToFee: WeightToFeeT<Balance = <Fungible as Inspect<AccountId>>::Balance>,
	AssetIdValue: Get<Location>,
	AccountId,
	Fungible: Balanced<AccountId> + Inspect<AccountId>,
	OnUnbalanced: OnUnbalancedT<Credit<AccountId, Fungible>>,
> {
	/// The weight paid for and not yet refunded: all the weight bought through `buy_weight` minus
	/// all the weight given back through `refund_weight`. Weight is given back only along with a
	/// non-zero refund.
	///
	/// Refunds are priced against it: refunding `surplus` gives back
	/// `fee(weight_held) - fee(weight_held - surplus)`, so that the trader always keeps the fee of
	/// the weight it still holds.
	weight_held: Weight,
	/// The fee paid for `weight_held`, handed to `OnUnbalanced` when the trader is dropped.
	///
	/// For a subadditive `WeightToFee`, such as a linear one or the max of linear ones, it is at
	/// least the fee of `weight_held`. It can be more when weight was bought in several parts, as
	/// each part is priced on its own and that extra is never refunded. For a superadditive
	/// `WeightToFee` it can be less, and refunds are capped so the trader keeps at least the fee
	/// of the weight it holds, or all of `fee_held` if that is less.
	fee_held: Credit<AccountId, Fungible>,
	_phantom_data: PhantomData<(WeightToFee, AssetIdValue, AccountId, Fungible, OnUnbalanced)>,
}

impl<
		WeightToFee: WeightToFeeT<Balance = <Fungible as Inspect<AccountId>>::Balance>,
		AssetIdValue: Get<Location>,
		AccountId,
		Fungible: Balanced<AccountId, OnDropDebt: 'static, OnDropCredit: 'static> + Inspect<AccountId>,
		OnUnbalanced: OnUnbalancedT<Credit<AccountId, Fungible>>,
	> WeightTrader for UsingComponents<WeightToFee, AssetIdValue, AccountId, Fungible, OnUnbalanced>
where
	Imbalance<
		<Fungible as Inspect<AccountId>>::Balance,
		<Fungible as Balanced<AccountId>>::OnDropCredit,
		<Fungible as Balanced<AccountId>>::OnDropDebt,
	>: ImbalanceAccounting<u128>,
{
	fn new() -> Self {
		Self {
			weight_held: Weight::zero(),
			fee_held: Default::default(),
			_phantom_data: PhantomData,
		}
	}

	fn buy_weight(
		&mut self,
		weight: Weight,
		mut payment: AssetsInHolding,
		context: &XcmContext,
	) -> Result<AssetsInHolding, (AssetsInHolding, XcmError)> {
		tracing::trace!(target: "xcm::weight", ?weight, ?payment, ?context, "UsingComponents::buy_weight");
		let amount = WeightToFee::weight_to_fee(&weight);
		if amount.is_zero() {
			return Ok(payment);
		}
		let Ok(u128_amount): Result<u128, _> = TryInto::<u128>::try_into(amount) else {
			tracing::debug!(target: "xcm::weight", ?amount, "Weight fee could not be converted");
			return Err((payment, XcmError::Overflow));
		};
		let asset_id = AssetId(AssetIdValue::get());
		let required = Asset { id: asset_id.clone(), fun: Fungible(u128_amount) };
		if let Ok(mut taken) = payment.try_take(required.into()) {
			self.weight_held = self.weight_held.saturating_add(weight);
			if let Some(imbalance) = taken.fungible.remove(&asset_id) {
				self.fee_held.saturating_subsume(imbalance);
				Ok(payment)
			} else {
				payment.subsume_assets(taken);
				Err((payment, XcmError::TooExpensive))
			}
		} else {
			Err((payment, XcmError::TooExpensive))
		}
	}

	fn refund_weight(&mut self, weight: Weight, context: &XcmContext) -> Option<AssetsInHolding> {
		tracing::trace!(target: "xcm::weight", ?weight, ?context, weight_held = ?self.weight_held, fee_held = ?self.fee_held, "UsingComponents::refund_weight");
		let Ok(WeightRefund { amount, remaining_weight }) =
			weight_refund(self.weight_held, weight, self.fee_held.peek(), |weight| {
				Ok::<_, Infallible>(WeightToFee::weight_to_fee(weight))
			});
		if amount.is_zero() {
			return None;
		}
		let refund = self.fee_held.extract(amount);
		tracing::trace!(target: "xcm::weight", ?amount, "UsingComponents::refund_weight");
		if refund.peek() != Zero::zero() {
			// The surplus stops being held only when it is refunded, see `WeightRefund`.
			self.weight_held = remaining_weight;
			Some(AssetsInHolding::new_from_fungible_credit(
				AssetId(AssetIdValue::get()),
				Box::new(refund),
			))
		} else {
			None
		}
	}

	fn quote_weight(
		&mut self,
		weight: Weight,
		given: AssetId,
		context: &XcmContext,
	) -> Result<Asset, XcmError> {
		tracing::trace!(target: "xcm::weight", ?weight, ?given, ?context, "UsingComponents::quote_weight");
		if weight.is_zero() {
			return Err(XcmError::NoDeal);
		}
		let supported_id = AssetId(AssetIdValue::get());
		if given != supported_id {
			return Err(XcmError::NotHoldingFees);
		}
		let amount = WeightToFee::weight_to_fee(&weight);
		let u128_amount: u128 = TryInto::<u128>::try_into(amount).map_err(|_| {
			tracing::debug!(target: "xcm::weight", ?amount, "Weight fee could not be converted");
			XcmError::Overflow
		})?;
		let required = Asset { id: supported_id, fun: Fungible(u128_amount) };
		Ok(required)
	}
}

impl<
		WeightToFee: WeightToFeeT<Balance = <Fungible as Inspect<AccountId>>::Balance>,
		AssetId: Get<Location>,
		AccountId,
		Fungible: Balanced<AccountId> + Inspect<AccountId>,
		OnUnbalanced: OnUnbalancedT<Credit<AccountId, Fungible>>,
	> Drop for UsingComponents<WeightToFee, AssetId, AccountId, Fungible, OnUnbalanced>
{
	fn drop(&mut self) {
		if self.fee_held.peek().is_zero() {
			return;
		}
		let total_fee = self.fee_held.extract(self.fee_held.peek());
		OnUnbalanced::on_unbalanced(total_fee);
	}
}
