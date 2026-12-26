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

//! This module contains functions to meter the storage deposit.

#[cfg(test)]
mod tests;

use super::{Nested, Root, State};
use crate::{
	AddressMapper, BalanceOf, Config, ExecConfig, ExecOrigin as Origin, HoldReason, LOG_TARGET,
	Pallet, StorageDeposit as Deposit,
	deposit_payment::Deposit as _,
	metering::math::eip_150::{self, BalanceEip150, Peak},
	storage::{AccountInfo, ContractInfo},
};
use alloc::vec::Vec;
use core::{marker::PhantomData, mem};
use frame_support::{
	DebugNoBound, DefaultNoBound,
	traits::{Defensive, Get},
};
use sp_arithmetic::MultiplyRational;
use sp_runtime::{
	DispatchError, Rounding,
	traits::{Saturating, Zero},
};

#[cfg(test)]
use num_traits::Bounded;

/// Deposit that uses the native fungible's balance type.
pub type DepositOf<T> = Deposit<BalanceOf<T>>;

/// A production root storage meter that actually charges from its origin.
pub type Meter<T> = RawMeter<T, ReservingExt, Root>;

/// A production storage meter that actually charges from its origin.
///
/// This can be used where we want to be generic over the state (Root vs. Nested).
pub type GenericMeter<T, S> = RawMeter<T, ReservingExt, S>;

/// A trait that allows to decouple the metering from the charging of balance.
///
/// This mostly exists for testing so that the charging can be mocked.
pub trait Ext<T: Config> {
	/// This is called to inform the implementer that some balance should be charged due to
	/// some interaction of the `origin` with a `contract`.
	///
	/// The balance transfer can either flow from `origin` to `contract` or the other way
	/// around depending on whether `amount` constitutes a `Charge` or a `Refund`.
	/// It will fail in case the `origin` has not enough balance to cover all storage deposits.
	///
	/// Returns the deposit that was transferred. A charge is always transferred in full. For a
	/// refund this is the amount released from the contract's hold, which can be smaller than
	/// `amount`: it is bounded by the deposit the contract holds above its base deposit, and the
	/// deposit backend may release less than requested.
	fn charge(
		origin: &T::AccountId,
		contract: &T::AccountId,
		amount: &DepositOf<T>,
		exec_config: &ExecConfig<T>,
	) -> Result<DepositOf<T>, DispatchError>;
}

/// This [`Ext`] is used for actual on-chain execution when balance needs to be charged.
///
/// It uses [`frame_support::traits::fungible::Mutate`] in order to do accomplish the reserves.
pub enum ReservingExt {}

/// A type that allows the metering of consumed or freed storage of a single contract call stack.
#[derive(DefaultNoBound, DebugNoBound)]
pub struct RawMeter<T: Config, E, S: State> {
	/// The limit of how much balance this meter is allowed to consume.
	pub(crate) limit: Option<BalanceOf<T>>,
	/// The amount of balance that was used in this meter and all of its already absorbed children.
	total_deposit: DepositOf<T>,
	/// The amount of storage changes that were recorded in this meter alone.
	/// This has no meaning for Root meters and will always be Contribution::Checked(0)
	own_contribution: Contribution<T>,
	/// List of charges that should be applied at the end of a contract stack execution.
	///
	/// We only have one charge per contract hence the size of this vector is
	/// limited by the maximum call depth.
	charges: Vec<Charge<T>>,
	/// The maximal consumed deposit that occurred at any point during the execution of this
	/// storage deposit meter
	max_charged: BalanceOf<T>,
	/// The deposit the parent had consumed before it created this meter, as returned by
	/// [`RawMeter::consumed`].
	parent_consumed: DepositOf<T>,
	/// True if this is the root meter.
	///
	/// Sometimes we cannot know at compile time.
	pub(crate) is_root: bool,
	/// EIP-150 63/64 peak deposit tracking for dry-run estimation.
	eip_150_peak: Peak<BalanceEip150<T>>,
	/// True if nobody pays or receives storage deposit in this call stack.
	///
	/// Set once on the root meter and copied into every nested meter. A waived stack updates the
	/// stored byte and item counts without adding to the recorded deposit. Only an `Origin::Root`
	/// stack is waived, and settlement already collects nothing for that origin.
	deposits_waived: bool,
	/// Type parameter only used in impls.
	_phantom: PhantomData<(E, S)>,
}

/// This type is used to describe a storage change when charging from the meter.
#[derive(Default, DebugNoBound)]
pub struct Diff {
	/// How many bytes were added to storage.
	pub bytes_added: u32,
	/// How many bytes were removed from storage.
	pub bytes_removed: u32,
	/// How many storage items were added to storage.
	pub items_added: u32,
	/// How many storage items were removed from storage.
	pub items_removed: u32,
}

impl Diff {
	/// Calculate how much of a charge or refund results from applying the diff and store it
	/// in the passed `info` if any.
	///
	/// Added and removed storage are netted against each other before a rate is applied. A net
	/// addition is charged at the current `DepositPerByte` and `DepositPerChildTrieItem`, a net
	/// removal is refunded pro rata of the deposit the contract holds, which is its average
	/// historical rate. Storage that is replaced within the same diff is therefore free, even
	/// after a rate change. This is intended: `Diff` only carries counters, so a replacement
	/// cannot be told apart from a key that was created and deleted again in the same frame.
	///
	/// # Note
	///
	/// In case `None` is passed for `info` only charges are calculated. This is because refunds
	/// are calculated pro rata of the existing storage within a contract and hence need extract
	/// this information from the passed `info`.
	pub fn update_contract<T: Config>(&self, info: Option<&mut ContractInfo<T>>) -> DepositOf<T> {
		let per_byte = T::DepositPerByte::get();
		let per_item = T::DepositPerChildTrieItem::get();
		let bytes_added = self.bytes_added.saturating_sub(self.bytes_removed);
		let items_added = self.items_added.saturating_sub(self.items_removed);
		let mut bytes_deposit = Deposit::Charge(per_byte.saturating_mul((bytes_added).into()));
		let mut items_deposit = Deposit::Charge(per_item.saturating_mul((items_added).into()));

		// Without any contract info we can only calculate diffs which add storage
		let info = if let Some(info) = info {
			info
		} else {
			return bytes_deposit.saturating_add(&items_deposit);
		};

		// Refunds are calculated pro rata based on the accumulated storage within the contract
		let bytes_removed = self.bytes_removed.saturating_sub(self.bytes_added);
		let items_removed = self.items_removed.saturating_sub(self.items_added);
		bytes_deposit = bytes_deposit.saturating_add(&Deposit::Refund(pro_rata_refund::<T>(
			bytes_removed,
			info.storage_bytes,
			info.storage_byte_deposit,
		)));
		items_deposit = items_deposit.saturating_add(&Deposit::Refund(pro_rata_refund::<T>(
			items_removed,
			info.storage_items,
			info.storage_item_deposit,
		)));

		// We need to update the contract info structure with the new deposits
		self.update_counts(info);
		match &bytes_deposit {
			Deposit::Charge(amount) => {
				info.storage_byte_deposit = info.storage_byte_deposit.saturating_add(*amount)
			},
			Deposit::Refund(amount) => {
				info.storage_byte_deposit = info.storage_byte_deposit.saturating_sub(*amount)
			},
		}
		match &items_deposit {
			Deposit::Charge(amount) => {
				info.storage_item_deposit = info.storage_item_deposit.saturating_add(*amount)
			},
			Deposit::Refund(amount) => {
				info.storage_item_deposit = info.storage_item_deposit.saturating_sub(*amount)
			},
		}

		bytes_deposit.saturating_add(&items_deposit)
	}
}

impl Diff {
	fn saturating_add(&self, rhs: &Self) -> Self {
		Self {
			bytes_added: self.bytes_added.saturating_add(rhs.bytes_added),
			bytes_removed: self.bytes_removed.saturating_add(rhs.bytes_removed),
			items_added: self.items_added.saturating_add(rhs.items_added),
			items_removed: self.items_removed.saturating_add(rhs.items_removed),
		}
	}

	/// Apply the net change in bytes and items to the counters of `info`.
	fn update_counts<T: Config>(&self, info: &mut ContractInfo<T>) {
		let bytes_added = self.bytes_added.saturating_sub(self.bytes_removed);
		let items_added = self.items_added.saturating_sub(self.items_removed);
		let bytes_removed = self.bytes_removed.saturating_sub(self.bytes_added);
		let items_removed = self.items_removed.saturating_sub(self.items_added);
		info.storage_bytes =
			info.storage_bytes.saturating_add(bytes_added).saturating_sub(bytes_removed);
		info.storage_items =
			info.storage_items.saturating_add(items_added).saturating_sub(items_removed);
	}

	/// Apply this diff to `info` in a call stack whose deposits are waived.
	///
	/// Nothing is paid or refunded for a waived stack, so additions leave the deposit pools
	/// unchanged and removals shrink them as described in [`pool_after_waived_removal`].
	///
	/// Returns the change priced at the list price. This notional amount only feeds the deposit
	/// limit and `max_charged`. It is never settled.
	fn update_contract_waived<T: Config>(
		&self,
		info: Option<&mut ContractInfo<T>>,
	) -> DepositOf<T> {
		let per_byte = T::DepositPerByte::get();
		let per_item = T::DepositPerChildTrieItem::get();
		let bytes_added = self.bytes_added.saturating_sub(self.bytes_removed);
		let items_added = self.items_added.saturating_sub(self.items_removed);
		let charge = Deposit::Charge(
			per_byte
				.saturating_mul(bytes_added.into())
				.saturating_add(per_item.saturating_mul(items_added.into())),
		);

		// As in `Diff::update_contract`, without any contract info only additions are priced.
		let Some(info) = info else { return charge };

		let bytes_removed = self.bytes_removed.saturating_sub(self.bytes_added);
		let items_removed = self.items_removed.saturating_sub(self.items_added);
		info.storage_byte_deposit = pool_after_waived_removal::<T>(
			bytes_removed,
			info.storage_bytes,
			info.storage_byte_deposit,
			per_byte,
		);
		info.storage_item_deposit = pool_after_waived_removal::<T>(
			items_removed,
			info.storage_items,
			info.storage_item_deposit,
			per_item,
		);
		self.update_counts(info);

		charge.saturating_add(&Deposit::Refund(
			per_byte
				.saturating_mul(bytes_removed.into())
				.saturating_add(per_item.saturating_mul(items_removed.into())),
		))
	}
}

/// The share of `pool` that belongs to `removed` out of `count` units, rounded down.
fn pro_rata_refund<T: Config>(removed: u32, count: u32, pool: BalanceOf<T>) -> BalanceOf<T> {
	pool.multiply_rational(removed.min(count).into(), count.into(), Rounding::Down)
		.unwrap_or_default()
}

/// The deposit pool that remains after a waived removal of `removed` out of `count` units.
///
/// A waived write adds units without adding deposit, so a pro rata shrink over all of them
/// would take deposit a signed origin paid. The pool shrinks by at most its pro rata share of
/// the removed units, and by less when that would take it below `price` times the units that
/// remain.
///
/// That lower bound stands in for what the remaining depositors paid, which it equals only at
/// the price they paid. A decrease puts it below, so a waived round trip shrinks the pool and
/// the difference strands. An increase puts it above, so a waived removal shrinks the pool by
/// less than its pro rata share and the difference goes to whoever removes the rest.
fn pool_after_waived_removal<T: Config>(
	removed: u32,
	count: u32,
	pool: BalanceOf<T>,
	price: BalanceOf<T>,
) -> BalanceOf<T> {
	if removed == 0 {
		return pool;
	}
	let pro_rata_remainder = pool.saturating_sub(pro_rata_refund::<T>(removed, count, pool));
	let list_price_remainder = price.saturating_mul(count.saturating_sub(removed).into());
	pro_rata_remainder.max(pool.min(list_price_remainder))
}

/// The state of a contract.
#[derive(DebugNoBound, Clone, PartialEq, Eq)]
pub enum ContractState<T: Config> {
	Alive { amount: DepositOf<T> },
	Terminated,
}

/// Records information to charge or refund a plain account.
///
/// All the charges are deferred to the end of a whole call stack. Reason is that by doing
/// this we can do all the refunds before doing any charge. This way a plain account can use
/// more deposit than it has balance as along as it is covered by a refund. This
/// essentially makes the order of storage changes irrelevant with regard to the deposit system.
/// The only exception is when a special (tougher) deposit limit is specified for a cross-contract
/// call. In that case the limit is enforced once the call is returned, rolling it back if
/// exhausted.
#[derive(DebugNoBound, Clone)]
struct Charge<T: Config> {
	contract: T::AccountId,
	state: ContractState<T>,
}

/// Records the storage changes of a storage meter.
#[derive(DebugNoBound)]
enum Contribution<T: Config> {
	/// The contract the meter belongs to is alive and accumulates changes using a [`Diff`].
	Alive(Diff),
	/// The [`Diff`] was converted into a [`Deposit`] by
	/// [`RawMeter::finalize_own_contributions`] at the end of the meter's execution.
	Checked(DepositOf<T>),
}

impl<T: Config> Contribution<T> {
	/// See [`Diff::update_contract`], or [`Diff::update_contract_waived`] when `waived`.
	///
	/// A `Checked` contribution was already priced with the flag when it was converted, so there
	/// is nothing left for `waived` to change.
	fn update_contract(&self, info: Option<&mut ContractInfo<T>>, waived: bool) -> DepositOf<T> {
		match self {
			Self::Alive(diff) if waived => diff.update_contract_waived::<T>(info),
			Self::Alive(diff) => diff.update_contract::<T>(info),
			Self::Checked(deposit) => deposit.clone(),
		}
	}
}

impl<T: Config> Default for Contribution<T> {
	fn default() -> Self {
		Self::Alive(Default::default())
	}
}

/// Functions that apply to all states.
impl<T, E, S> RawMeter<T, E, S>
where
	T: Config,
	E: Ext<T>,
	S: State,
{
	/// Create a new child that has its `limit`.
	///
	/// This is called whenever a new subcall is initiated in order to track the storage
	/// usage for this sub call separately. This is necessary because we want to exchange balance
	/// with the current contract we are interacting with.
	pub fn nested(&self, mut limit: Option<BalanceOf<T>>) -> RawMeter<T, E, Nested> {
		if let (Some(new_limit), Some(old_limit)) = (limit, self.limit) {
			limit = Some(new_limit.min(old_limit));
		}

		RawMeter {
			limit,
			parent_consumed: self.consumed(),
			deposits_waived: self.deposits_waived,
			..Default::default()
		}
	}

	/// Absorb a child that was spawned to handle a sub call.
	///
	/// This should be called whenever a sub call comes to its end and it is **not** reverted.
	/// This does the actual balance transfer from/to `origin` and `contract` based on the
	/// overall storage consumption of the call. It also updates the supplied contract info.
	///
	/// In case a contract reverted the child meter should just be dropped in order to revert
	/// any changes it recorded.
	///
	/// # Parameters
	///
	/// - `absorbed`: The child storage meter that should be absorbed.
	/// - `origin`: The origin that spawned the original root meter.
	/// - `contract`: The contract's account that this sub call belongs to.
	/// - `info`: The info of the contract in question. `None` if the contract was terminated.
	pub fn absorb(
		&mut self,
		absorbed: RawMeter<T, E, Nested>,
		contract: &T::AccountId,
		info: Option<&mut ContractInfo<T>>,
	) {
		debug_assert_eq!(
			absorbed.deposits_waived, self.deposits_waived,
			"deposits are waived before any frame runs; qed"
		);
		self.update_eip_150_peak(&absorbed);

		// We are now at the position to calculate the actual final net charge of `absorbed` as we
		// now have the contract information `info`. Before that we only took net charges related to
		// the contract storage into account but ignored net refunds.
		// However, with this complete information there is no need to recalculate `max_charged` for
		// `absorbed` here before we absorb it because the actual final net charge will not be more
		// than the net charge we observed before (as we only ignored net refunds but not net
		// charges).
		self.max_charged = self.max_charged.max(
			absorbed
				.parent_consumed
				.saturating_add(&absorbed.max_charged())
				.charge_or_zero(),
		);

		let own_deposit = absorbed.own_contribution.update_contract(info, absorbed.deposits_waived);
		self.total_deposit = self
			.total_deposit
			.saturating_add(&absorbed.total_deposit)
			.saturating_add(&own_deposit);
		self.charges.extend_from_slice(&absorbed.charges);

		self.recalulculate_max_charged();

		if !own_deposit.is_zero() {
			self.charges.push(Charge {
				contract: contract.clone(),
				state: ContractState::Alive { amount: own_deposit },
			});
		}
	}

	/// Absorb only the maximum charge of the child meter.
	///
	/// This should be called whenever a sub call ends and reverts.
	///
	/// # Parameters
	///
	/// - `absorbed`: The child storage meter
	pub fn absorb_only_max_charged(&mut self, absorbed: RawMeter<T, E, Nested>) {
		self.update_eip_150_peak(&absorbed);

		self.max_charged = self.max_charged.max(
			absorbed
				.parent_consumed
				.saturating_add(&absorbed.max_charged())
				.charge_or_zero(),
		);
	}

	/// Record a charge that has taken place externally.
	///
	/// This will not perform a charge. It just records it to reflect it in the
	/// total amount of storage required for a transaction.
	pub fn record_charge(&mut self, amount: &DepositOf<T>) {
		self.total_deposit = self.total_deposit.saturating_add(amount);
		self.recalulculate_max_charged();
	}

	/// The amount of balance that this meter has consumed.
	///
	/// This disregards any refunds pending in the current frame. This is because we can calculate
	/// refunds only when the frame ends, or, if the contract is reentered before that, when the
	/// reentrant call returns without reverting.
	pub fn consumed(&self) -> DepositOf<T> {
		self.total_deposit
			.saturating_add(&self.own_contribution.update_contract(None, self.deposits_waived))
	}

	/// Return the maximum consumed deposit at any point in the previous execution
	pub fn max_charged(&self) -> DepositOf<T> {
		Deposit::Charge(self.max_charged)
	}

	/// Recaluclate the max deposit value
	fn recalulculate_max_charged(&mut self) {
		self.max_charged = self.max_charged.max(self.consumed().charge_or_zero());
	}

	/// Returns the deposit required, including the part each caller keeps under the 63/64 rule.
	pub fn deposit_required_with_eip_150(&self) -> DepositOf<T> {
		Deposit::Charge(self.eip_150_peak.get()).max(self.max_charged())
	}

	/// Raises the 63/64 peak to the deposit this meter needed for `child`, if that is higher.
	fn update_eip_150_peak(&mut self, child: &RawMeter<T, E, Nested>) {
		// Without a deposit limit, the child can use a refund the caller received before the call.
		// With a limit, a refund cannot raise the child's limit, which is capped at this meter's
		// limit, so a net refund counts as zero.
		let consumed_before_call = match self.limit {
			Some(_) => Deposit::Charge(child.parent_consumed.charge_or_zero()),
			None => child.parent_consumed.clone(),
		};
		let child_deposit_required = child.max_charged().charge_or_zero();
		let child_deposit_overhead = child.eip_150_total_overhead(S::EIP_150_RULE);
		let child_deposit_peak =
			Deposit::Charge(child_deposit_required.saturating_add(child_deposit_overhead));
		let current_deposit_peak =
			consumed_before_call.saturating_add(&child_deposit_peak).charge_or_zero();
		self.eip_150_peak.update(current_deposit_peak);
	}

	/// Returns the extra deposit the parent needs beyond `max_charged()` to cover the part each
	/// caller keeps at and below this level.
	///
	/// `rule` must be the `State::EIP_150_RULE` of the meter that created this one.
	fn eip_150_total_overhead(&self, rule: eip_150::Rule) -> BalanceOf<T> {
		self.eip_150_peak
			.total_overhead(self.max_charged().charge_or_zero(), rule, Zero::zero())
	}

	/// The amount of balance still available from the current meter.
	///
	/// This includes charges from the current frame but no refunds.
	#[cfg(test)]
	pub fn available(&self) -> BalanceOf<T> {
		self.consumed()
			.available(&self.limit.unwrap_or(BalanceOf::<T>::max_value()))
			.unwrap_or_default()
	}
}

/// Functions that only apply to the root state.
impl<T, E> RawMeter<T, E, Root>
where
	T: Config,
	E: Ext<T>,
{
	/// Create new storage limiting storage deposits to the passed `limit`.
	///
	/// If the limit is larger than what the origin can afford we will just fail
	/// when collecting the deposits in `execute_postponed_deposits`.
	pub fn new(limit: Option<BalanceOf<T>>) -> Self {
		Self {
			limit,
			is_root: true,
			own_contribution: Contribution::Checked(Default::default()),
			..Default::default()
		}
	}

	/// Waive storage deposits for the call stack this meter belongs to.
	///
	/// Must be called before the first frame is created, so that every nested meter inherits it.
	pub fn waive_deposits(&mut self) {
		self.deposits_waived = true;
	}

	/// Pay the refunds accumulated in the whole contract stack.
	///
	/// This is the first half of settling the deposits and must be followed by
	/// [`Self::execute_postponed_charges`]. Refunds are paid first so that the origin can pay
	/// for the charges using the refunds.
	///
	/// The deposit consumed by this meter can rise here, so the caller must enforce its limit
	/// again before any charge is paid. Coalescing drops the refunds recorded for a contract that
	/// was terminated, since its termination already refunded its whole hold. A refund can also
	/// be released from the contract's hold only in part: it is bounded by the deposit the
	/// contract holds above its base deposit, and the deposit backend may release less than
	/// requested, for example when the origin is not entitled to the part held in a particular
	/// currency. The part that was not released is added to the deposit consumed.
	pub fn execute_postponed_refunds(
		&mut self,
		origin: &Origin<T>,
		exec_config: &ExecConfig<T>,
	) -> Result<(), DispatchError> {
		debug_assert!(
			!self.deposits_waived || matches!(origin, Origin::Root),
			"only a Root stack is waived; qed"
		);
		// Only refund or charge deposit if the origin is not root.
		let origin = match origin {
			Origin::Root => return Ok(()),
			Origin::Signed(o) => o,
		};

		// Coalesce charges of the same contract
		self.charges.sort_by(|a, b| a.contract.cmp(&b.contract));
		self.charges = {
			let mut coalesced: Vec<Charge<T>> = Vec::with_capacity(self.charges.len());
			for mut ch in mem::take(&mut self.charges) {
				if let Some(last) = coalesced.last_mut() {
					if last.contract == ch.contract {
						match (&mut last.state, &mut ch.state) {
							(
								ContractState::Alive { amount: last_amount },
								ContractState::Alive { amount: ch_amount },
							) => {
								*last_amount = last_amount.saturating_add(&ch_amount);
							},
							(ContractState::Alive { amount }, ContractState::Terminated) |
							(ContractState::Terminated, ContractState::Alive { amount }) => {
								// undo all deposits made by a terminated contract
								self.total_deposit = self.total_deposit.saturating_sub(&amount);
								last.state = ContractState::Terminated;
							},
							(ContractState::Terminated, ContractState::Terminated) => {
								debug_assert!(
									false,
									"We never emit two terminates for the same contract."
								)
							},
						}
						continue;
					}
				}
				coalesced.push(ch);
			}
			coalesced
		};

		let mut unreleased: BalanceOf<T> = Zero::zero();
		for charge in self.charges.iter() {
			if let ContractState::Alive { amount: amount @ Deposit::Refund(_) } = &charge.state {
				let released = E::charge(origin, &charge.contract, amount, exec_config)?;
				unreleased =
					unreleased.saturating_add(released.saturating_sub(amount).charge_or_zero());
			}
		}
		// Account for the refunds that were released, not the ones that were requested.
		if !unreleased.is_zero() {
			self.total_deposit = self.total_deposit.saturating_add(&Deposit::Charge(unreleased));
		}
		self.recalulculate_max_charged();
		Ok(())
	}

	/// Pay the charges accumulated in the whole contract stack.
	///
	/// Must be called after [`Self::execute_postponed_refunds`]. Returns the total amount of
	/// deposit that changed hands as result of the execution that this meter was passed into.
	pub fn execute_postponed_charges(
		&mut self,
		origin: &Origin<T>,
		exec_config: &ExecConfig<T>,
	) -> Result<DepositOf<T>, DispatchError> {
		debug_assert!(
			!self.deposits_waived || matches!(origin, Origin::Root),
			"only a Root stack is waived; qed"
		);
		// Only refund or charge deposit if the origin is not root.
		let origin = match origin {
			Origin::Root => return Ok(Deposit::Charge(Zero::zero())),
			Origin::Signed(o) => o,
		};

		for charge in self.charges.iter() {
			if let ContractState::Alive { amount: amount @ Deposit::Charge(_) } = &charge.state {
				E::charge(origin, &charge.contract, amount, exec_config)?;
			}
		}

		Ok(self.total_deposit.clone())
	}

	/// Flag a `contract` as terminated.
	///
	/// This will signal to the meter to discard all charged and refunds incured by this
	/// contract.
	pub fn terminate(&mut self, contract: T::AccountId, refunded: BalanceOf<T>) {
		self.total_deposit = self.total_deposit.saturating_add(&Deposit::Refund(refunded));
		self.charges.push(Charge { contract, state: ContractState::Terminated });

		// no need to recalculate max_charged here as the total consumed amount will just decrease
		// with this extra refund
	}
}

/// Functions that only apply to the nested state.
impl<T: Config, E: Ext<T>> RawMeter<T, E, Nested> {
	/// Charges `diff` from the meter.
	pub fn charge(&mut self, diff: &Diff) {
		match &mut self.own_contribution {
			Contribution::Alive(own) => {
				*own = own.saturating_add(diff);
				self.recalulculate_max_charged();
			},
			_ => panic!("Charge is never called after termination; qed"),
		};
	}

	/// Adds a charge without recording it in the contract info.
	///
	/// Use this method instead of [`Self::charge`] when the charge is not the result of a storage
	/// change within the contract's child trie. This is the case when when the `code_hash` is
	/// updated. [`Self::charge`] cannot be used here because we keep track of the deposit charge
	/// separately from the storage charge.
	///
	/// If this functions is used the amount of the charge has to be stored by the caller somewhere
	/// else in order to be able to refund it.
	pub fn charge_deposit(&mut self, contract: T::AccountId, amount: DepositOf<T>) {
		// will not fail in a nested meter
		self.record_charge(&amount);
		self.charges.push(Charge { contract, state: ContractState::Alive { amount } });
	}

	/// Determine the actual final charge from the own contributions
	pub fn finalize_own_contributions(&mut self, info: Option<&mut ContractInfo<T>>) {
		let deposit = self.own_contribution.update_contract(info, self.deposits_waived);
		self.own_contribution = Contribution::Checked(deposit);

		// no need to recalculate max_charged here as the consumed amount cannot increase
		// when taking removed bytes/items into account
	}

	/// Apply pending storage changes to a ContractInfo without finalizing the meter.
	///
	/// This is used before creating a nested frame to ensure the child frame can see
	/// the parent's pending storage changes when calculating refunds.
	///
	/// Unlike [`Self::finalize_own_contributions`], this does not consume the pending diff,
	/// allowing the meter to continue tracking changes after the nested call returns.
	pub fn apply_pending_changes_to_contract(&self, info: &mut ContractInfo<T>) {
		// Apply the diff to update the ContractInfo's storage deposit fields.
		// We don't care about the return value (the deposit amount) here,
		// we just want to update the ContractInfo so child frames can see it.
		// A `Checked` contribution returns its stored deposit without touching `info`.
		let _ = self.own_contribution.update_contract(Some(info), self.deposits_waived);
	}

	/// Apply the pending diff to `info` and push its deposit as a final charge, then reset
	/// `own_contribution` so finalize does not apply it a second time.
	pub fn bank_pending_changes(&mut self, contract: T::AccountId, info: &mut ContractInfo<T>) {
		if let Contribution::Alive(_) = &self.own_contribution {
			let deposit = self.own_contribution.update_contract(Some(info), self.deposits_waived);
			self.own_contribution = Contribution::Alive(Default::default());
			if !deposit.is_zero() {
				self.charge_deposit(contract, deposit);
			}
		} else {
			debug_assert!(
				false,
				"on-stack ancestor frames have not finalized yet, so own_contribution \
				 should be Alive when banked; qed",
			);
		}
	}
}

impl<T: Config> Ext<T> for ReservingExt {
	fn charge(
		origin: &T::AccountId,
		contract: &T::AccountId,
		amount: &DepositOf<T>,
		exec_config: &ExecConfig<T>,
	) -> Result<DepositOf<T>, DispatchError> {
		match *amount {
			Deposit::Charge(value) | Deposit::Refund(value) if value.is_zero() => {
				Ok(amount.clone())
			},
			Deposit::Charge(value) => {
				<Pallet<T>>::charge_deposit(
					HoldReason::StorageDepositReserve,
					origin,
					contract,
					value,
					exec_config,
				)?;
				Ok(Deposit::Charge(value))
			},
			Deposit::Refund(value) => {
				// The refund is derived from the item and byte deposits recorded in the contract
				// info. Bound it by what the contract holds above its base deposit, so that the
				// base deposit is only released when the contract is terminated. A contract
				// instantiated by `Origin::Root` records a base deposit of zero, since none was
				// placed on hold. A contract instantiated by `Origin::Root` on an older runtime can
				// record a base deposit that is not held. Its refunds stay bounded by the deposit
				// held above it.
				//
				// A refund is only recorded for a contract whose info was loaded during the call
				// stack. That info is only removed by termination, and the charges of a
				// terminated contract are never paid out. The info of a delegated EOA is written
				// when its authorization is processed, before execution starts. The info
				// therefore exists here. Should it be missing anyway, refund nothing: without it
				// the base deposit is unknown.
				let held = T::Deposit::total_on_hold(HoldReason::StorageDepositReserve, contract);
				let refundable =
					AccountInfo::<T>::load_contract(&T::AddressMapper::to_address(contract))
						.map(|info| held.saturating_sub(info.storage_base_deposit()))
						.defensive_unwrap_or_default();
				if value > refundable {
					log::debug!(
						target: LOG_TARGET,
						"Storage deposit refund of contract {contract:?} bounded by the deposit \
						 held above the base deposit: requested={value:?}, bounded={refundable:?}",
					);
				}
				<Pallet<T>>::refund_deposit(
					HoldReason::StorageDepositReserve,
					contract,
					exec_config.funds(origin),
					value.min(refundable),
				)?;
				// The deposit backend may release less than requested, for example when the
				// origin is not entitled to the part held in a particular currency. Report the
				// amount that was released from the hold.
				let released = held.saturating_sub(T::Deposit::total_on_hold(
					HoldReason::StorageDepositReserve,
					contract,
				));
				Ok(Deposit::Refund(released))
			},
		}
	}
}
