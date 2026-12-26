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

//! Storage deposit payment backend.
//!
//! Storage deposits can be backed by the native currency or by PGAS.
//! Runtimes without PGAS leave the default `()` binding,
//! which always uses the native currency.
use crate::{
	BalanceOf, Config, FreezeReason, HoldReason, LOG_TARGET, NativeDepositOf,
	evm::fees::InfoT as FeeInfo,
};
use core::marker::PhantomData;
use frame_support::{
	ensure,
	traits::{
		Get,
		fungible::{
			Balanced as _, Inspect as _, InspectHold as _, MutateHold as _, Unbalanced as _,
			UnbalancedHold as _,
		},
		tokens::{
			DepositConsequence, Fortitude, Precision, Preservation, Provenance, Restriction,
			fungibles,
		},
	},
};
use sp_runtime::{
	DispatchError, DispatchResult, Perbill, TokenError, TransactionOutcome,
	traits::{One, Saturating, Zero},
};

mod sealed {
	use super::PGasDeposit;

	pub trait Sealed {}

	impl Sealed for () {}

	impl<T, Mutator, Holder, Freezer, Id, RefundPercent> Sealed
		for PGasDeposit<T, Mutator, Holder, Freezer, Id, RefundPercent>
	{
	}
}

/// Identifies where the native side of a storage deposit lives.
///
/// Charges treat it as the source; refunds treat it as the destination.
pub enum Funds<'a, AccountId> {
	/// The free balance of the given account.
	Balance(&'a AccountId),
	/// The tx fee hold.
	TxFee(&'a AccountId),
}

/// Payment backend used to charge storage deposits.
pub trait Deposit<T: Config>: sealed::Sealed {
	/// Whether this backend supports PGAS.
	///
	/// When `false`, [`crate::migrations::native_to_pgas`] fails and the pallet's `try_state`
	/// skips its deposit check, since there is no PGAS asset to convert native deposits to.
	const SUPPORTS_PGAS: bool;

	/// Mint the PGAS minimum balance into `who` in a storage transaction that is always rolled
	/// back. Always `Ok` for backends without PGAS support.
	///
	/// Fails, for example, when the PGAS asset is not registered, is frozen or is being destroyed,
	/// or when the asset blocks `who`. A swap of [`crate::migrations::native_to_pgas`] into `who`
	/// fails then. The first step of that migration fails unless this succeeds for the pallet
	/// account, and its `pre_upgrade` rejects such a state.
	fn probe_pgas_mint(_who: &T::AccountId) -> DispatchResult {
		Ok(())
	}

	/// Set up the per-backend balance state of a new contract account.
	///
	/// Used by [`crate::exec`] when a contract is instantiated at an account that does not exist
	/// yet. The account itself is kept alive by the provider and the consumer reference the pallet
	/// holds on every contract account, so no backend has to fund it with native currency.
	fn init_contract(contract: &T::AccountId) -> DispatchResult;

	/// Tear down the per-backend balance state that [`Self::init_contract`] set up.
	///
	/// Used by [`crate::exec::Stack::do_terminate`] when a contract is deleted in the transaction
	/// that brought its account into existence, and no native balance is left on the account.
	fn destroy_contract(contract: &T::AccountId) -> DispatchResult;

	/// Charge `amount` from `src` to `to` and place it on hold under `reason`.
	///
	/// # Parameters
	/// - `reason`: hold reason to place the charge under.
	/// - `src`: source of the charge. See [`Funds`].
	/// - `to`: account on which the hold is placed.
	/// - `amount`: amount to charge.
	fn charge_and_hold(
		reason: HoldReason,
		src: Funds<T::AccountId>,
		to: &T::AccountId,
		amount: BalanceOf<T>,
	) -> DispatchResult;

	/// Refund `amount` of held funds from contract `from`.
	///
	/// # Parameters
	/// - `reason`: hold reason the funds were placed under.
	/// - `from`: contract whose hold is being released.
	/// - `dst`: destination of the refund. See [`Funds`]. Also the attribution key used to cap the
	///   native portion via [`NativeDepositOf`].
	/// - `amount`: amount to refund.
	fn refund_on_hold(
		reason: HoldReason,
		from: &T::AccountId,
		dst: Funds<T::AccountId>,
		amount: BalanceOf<T>,
	) -> DispatchResult;

	/// Total amount held for `who` under `reason`.
	///
	/// # Parameters
	/// - `reason`: hold reason to query.
	/// - `who`: account whose held balance is returned.
	fn total_on_hold(reason: HoldReason, who: &T::AccountId) -> BalanceOf<T>;

	/// Refund the storage-deposit funds held on `from` to `dst`, ignoring the per-contributor
	/// caps that govern partial refunds. Used at contract termination.
	///
	/// Only as much as the freezes on `from` allow is released: a held amount that a freeze
	/// needs to stay on the account is left on hold instead of failing the refund.
	///
	/// Returns the amount released, so the storage meter can finalise its deposit accounting.
	///
	/// # Parameters
	/// - `from`: contract whose hold is being released.
	/// - `dst`: destination of the refund. See [`Funds`].
	fn refund_all(
		from: &T::AccountId,
		dst: Funds<T::AccountId>,
	) -> Result<BalanceOf<T>, DispatchError>;

	/// Burn the native currency held on `contract` under `reason` and replace it with the same
	/// amount of PGAS, minted into `contract` and placed on hold under the same reason.
	///
	/// Only used by the multi-block migration [`crate::migrations::native_to_pgas`] to move
	/// pre-existing native storage deposits over to PGAS. Not part of the regular charge/refund
	/// flow.
	///
	/// # Parameters
	/// - `reason`: hold reason whose balance is being migrated.
	/// - `contract`: account holding the funds to migrate.
	/// - `amount`: amount to migrate from native to PGAS.
	fn migrate_native_to_pgas(
		reason: HoldReason,
		contract: &T::AccountId,
		amount: BalanceOf<T>,
	) -> DispatchResult;
}

/// Default backend: every storage deposit charge goes through the native currency.
impl<T: Config> Deposit<T> for () {
	const SUPPORTS_PGAS: bool = false;

	/// The native currency needs no setup. The pallet's provider and consumer reference keep the
	/// account alive, and [`Deposit::charge_and_hold`] places deposits on hold whether or not the
	/// account has a free balance.
	fn init_contract(_contract: &T::AccountId) -> DispatchResult {
		Ok(())
	}

	fn destroy_contract(_contract: &T::AccountId) -> DispatchResult {
		Ok(())
	}

	/// Places the charge on hold on `to` without requiring `to` to have a free balance.
	///
	/// A contract account can exist without the existential deposit, and a deposit can be
	/// smaller than the existential deposit. Such a deposit cannot become free balance of the
	/// account first, not even for a moment. It moves from the free balance of the payer
	/// straight onto the hold. A deposit paid out of the prepaid fee of an Ethereum transaction
	/// passes through the free balance of the pallet account if `to` cannot take it.
	fn charge_and_hold(
		reason: HoldReason,
		src: Funds<T::AccountId>,
		to: &T::AccountId,
		amount: BalanceOf<T>,
	) -> DispatchResult {
		let reason = reason.into();
		match src {
			Funds::Balance(from) => transfer_and_hold::<T>(&reason, from, to, amount)?,
			Funds::TxFee(_) => {
				let credit = T::FeeInfo::withdraw_txfee(amount)
					.ok_or(DispatchError::Token(TokenError::FundsUnavailable))?;
				// The prepaid fee is not on any account, so it reaches the hold through a free
				// balance: the one of `to` if it can take the amount, else the one of the pallet
				// account.
				if T::Currency::can_deposit(to, amount, Provenance::Extant) ==
					DepositConsequence::Success
				{
					T::Currency::resolve(to, credit)
						.map_err(|_| DispatchError::Token(TokenError::FundsUnavailable))?;
					T::Currency::hold(&reason, to, amount)?;
				} else {
					let via = pallet_account::<T>();
					T::Currency::resolve(&via, credit)
						.map_err(|_| DispatchError::Token(TokenError::FundsUnavailable))?;
					transfer_and_hold::<T>(&reason, &via, to, amount)?;
				}
			},
		}
		Ok(())
	}

	/// Releases the refund from the hold on `from` without requiring `from` to have a free
	/// balance. See [`Deposit::charge_and_hold`].
	fn refund_on_hold(
		reason: HoldReason,
		from: &T::AccountId,
		dst: Funds<T::AccountId>,
		amount: BalanceOf<T>,
	) -> DispatchResult {
		let reason = reason.into();
		match dst {
			Funds::Balance(to) => {
				T::Currency::transfer_on_hold(
					&reason,
					from,
					to,
					amount,
					Precision::Exact,
					Restriction::Free,
					Fortitude::Polite,
				)?;
			},
			Funds::TxFee(_) => {
				// The refund turns into a credit through a free balance that keeps its
				// existential deposit: the one of `from` if it has one, else the one of the
				// pallet account.
				let credit = if T::Currency::balance(from) >= T::Currency::minimum_balance() {
					let released = T::Currency::release(&reason, from, amount, Precision::Exact)?;
					T::Currency::withdraw(
						from,
						released,
						Precision::Exact,
						Preservation::Preserve,
						Fortitude::Polite,
					)?
				} else {
					let via = pallet_account::<T>();
					let moved = T::Currency::transfer_on_hold(
						&reason,
						from,
						&via,
						amount,
						Precision::Exact,
						Restriction::Free,
						Fortitude::Polite,
					)?;
					T::Currency::withdraw(
						&via,
						moved,
						Precision::Exact,
						Preservation::Preserve,
						Fortitude::Polite,
					)?
				};
				T::FeeInfo::deposit_txfee(credit);
			},
		}
		Ok(())
	}

	fn total_on_hold(reason: HoldReason, who: &T::AccountId) -> BalanceOf<T> {
		T::Currency::balance_on_hold(&reason.into(), who)
	}

	fn refund_all(
		from: &T::AccountId,
		dst: Funds<T::AccountId>,
	) -> Result<BalanceOf<T>, DispatchError> {
		let reason = HoldReason::StorageDepositReserve;
		// Holds count towards the freeze, so the part of the freeze that the free balance does
		// not cover has to stay on hold.
		let amount = T::Currency::balance_on_hold(&reason.into(), from)
			.min(T::Currency::reducible_total_balance_on_hold(from, Fortitude::Polite));
		if !amount.is_zero() {
			<Self as Deposit<T>>::refund_on_hold(reason, from, dst, amount)?;
		}
		Ok(amount)
	}

	fn migrate_native_to_pgas(
		_reason: HoldReason,
		_contract: &T::AccountId,
		_amount: BalanceOf<T>,
	) -> DispatchResult {
		Ok(())
	}
}

/// Moves `amount` of the free balance of `from` onto the hold for `reason` on `to`.
///
/// This is [`transfer_and_hold`](frame_support::traits::fungible::MutateHold::transfer_and_hold)
/// with `Precision::Exact`, `Preservation::Preserve` and `Fortitude::Polite`, without its check
/// that the free balance of `to` reaches the existential deposit once `amount` is added to it.
/// The amount goes on hold and never becomes free balance, so the check does not apply: a hold
/// needs the account to have a provider reference, which every contract account has from the
/// pallet, and not a free balance.
fn transfer_and_hold<T: Config>(
	reason: &T::RuntimeHoldReason,
	from: &T::AccountId,
	to: &T::AccountId,
	amount: BalanceOf<T>,
) -> DispatchResult {
	ensure!(T::Currency::hold_available(reason, to), TokenError::CannotCreateHold);
	T::Currency::decrease_balance(
		from,
		amount,
		Precision::Exact,
		Preservation::Preserve,
		Fortitude::Polite,
	)?;
	T::Currency::increase_balance_on_hold(reason, to, amount, Precision::Exact)?;
	T::Currency::done_transfer_and_hold(reason, from, to, amount);
	Ok(())
}

/// The account a deposit passes through on its way between the prepaid fee of an Ethereum
/// transaction and the hold on a contract account that has no existential deposit.
///
/// The prepaid fee is a credit and a hold is part of an account's balance. The currency traits
/// only convert between the two through a free balance, and a free balance cannot be below the
/// existential deposit. The pallet account holds an existential deposit of its own (genesis and
/// migration `v2` fund it), so an amount of any size can pass through it. Nothing stays on it.
fn pallet_account<T: Config>() -> T::AccountId {
	crate::Pallet::<T>::account_id()
}

/// PGAS-backed payment backend. Charges prefer PGAS and fall back to the native currency;
/// refunds return native first (capped by [`NativeDepositOf`]) then `RefundPercent` of the
/// PGAS portion, burning the rest.
///
/// A runtime that configures it lists [`crate::migrations::native_to_pgas::Migration`] in
/// `pallet_migrations::Config::Migrations`, after the versioned migrations of this pallet, in the
/// upgrade that configures it or a later one. The migration converts the native deposits paid
/// before, which have no [`NativeDepositOf`] row, to PGAS. Listed in the upgrade that configures
/// it, it rebuilds the rows of the code deposits, which stay native with a full refund. Listed in
/// a later one, after code was uploaded in between, it converts the native code deposits without a
/// row. Listing it in the upgrade that configures it is recommended (see the migration's docs).
pub struct PGasDeposit<T, Mutator, Holder, Freezer, Id, RefundPercent>(
	PhantomData<(T, Mutator, Holder, Freezer, Id, RefundPercent)>,
);

impl<T, Mutator, Holder, Freezer, Id, RefundPercent> Deposit<T>
	for PGasDeposit<T, Mutator, Holder, Freezer, Id, RefundPercent>
where
	T: Config,
	Mutator: fungibles::Mutate<T::AccountId, Balance = BalanceOf<T>>,
	Holder: fungibles::MutateHold<
			T::AccountId,
			Balance = BalanceOf<T>,
			AssetId = <Mutator as fungibles::Inspect<T::AccountId>>::AssetId,
		>,
	<Holder as fungibles::InspectHold<T::AccountId>>::Reason: From<HoldReason>,
	Freezer: fungibles::freeze::Mutate<
			T::AccountId,
			Balance = BalanceOf<T>,
			AssetId = <Mutator as fungibles::Inspect<T::AccountId>>::AssetId,
		>,
	<Freezer as fungibles::freeze::Inspect<T::AccountId>>::Id: From<FreezeReason>,
	Id: Get<<Mutator as fungibles::Inspect<T::AccountId>>::AssetId>,
	RefundPercent: Get<Perbill>,
{
	const SUPPORTS_PGAS: bool = true;

	/// Mints at least 1, since `minimum_balance` is 0 for an asset that is not registered and a
	/// mint of 0 succeeds without checking the asset.
	fn probe_pgas_mint(who: &T::AccountId) -> DispatchResult {
		let amount = <Mutator as fungibles::Inspect<T::AccountId>>::minimum_balance(Id::get())
			.max(One::one());
		frame_support::storage::with_transaction(|| {
			TransactionOutcome::Rollback(
				<Mutator as fungibles::Mutate<T::AccountId>>::mint_into(Id::get(), who, amount)
					.map(drop),
			)
		})
	}

	/// Mints one PGAS ED into `to`, so the account can subsequently receive PGAS deposits
	/// without tripping the existential-deposit checks of the PGAS asset. The minted PGAS ED is
	/// frozen under [`FreezeReason::PGasMinBalance`] so the contract cannot transfer or burn it:
	/// pallet-assets' `reducible_balance` treats any frozen amount as untouchable, regardless
	/// of `Preservation` / `Fortitude`. Native deposits need no setup, see the default backend.
	fn init_contract(to: &T::AccountId) -> DispatchResult {
		let pgas_ed = <Mutator as fungibles::Inspect<T::AccountId>>::minimum_balance(Id::get());
		<Mutator as fungibles::Mutate<T::AccountId>>::mint_into(Id::get(), to, pgas_ed)?;
		<Freezer as fungibles::freeze::Mutate<T::AccountId>>::set_freeze(
			Id::get(),
			&FreezeReason::PGasMinBalance.into(),
			to,
			pgas_ed,
		)?;
		Ok(())
	}

	/// Thaws and burns the PGAS ED frozen by [`Self::init_contract`].
	fn destroy_contract(contract: &T::AccountId) -> DispatchResult {
		<Freezer as fungibles::freeze::Mutate<T::AccountId>>::thaw(
			Id::get(),
			&FreezeReason::PGasMinBalance.into(),
			contract,
		)?;
		let ed = <Mutator as fungibles::Inspect<T::AccountId>>::balance(Id::get(), contract);
		<Mutator as fungibles::Mutate<T::AccountId>>::burn_from(
			Id::get(),
			contract,
			ed,
			Preservation::Expendable,
			Precision::BestEffort,
			Fortitude::Polite,
		)?;

		Ok(())
	}

	/// Charges a deposit and places it on hold.
	///
	/// Uses PGAS when the payer has enough reducible PGAS, otherwise falls back to the native
	/// currency and records the contribution in [`NativeDepositOf`] so refunds return native up
	/// to the contributed amount. The native fallback honours [`Funds::TxFee`] by withdrawing
	/// from the txfee pool instead of the payer's free balance.
	fn charge_and_hold(
		reason: HoldReason,
		src: Funds<T::AccountId>,
		to: &T::AccountId,
		amount: BalanceOf<T>,
	) -> DispatchResult {
		let from = match &src {
			Funds::Balance(from) | Funds::TxFee(from) => *from,
		};

		if Self::pgas_reducible_balance(from) >= amount {
			<Holder as fungibles::MutateHold<T::AccountId>>::transfer_and_hold(
				Id::get(),
				&reason.into(),
				from,
				to,
				amount,
				Precision::Exact,
				Preservation::Expendable,
				Fortitude::Polite,
			)?;
		} else {
			<() as Deposit<T>>::charge_and_hold(reason, src, to, amount)?;
			Self::record_native_deposit(from, to, amount);
		}

		Ok(())
	}

	/// Refunds native currency first (capped by [`NativeDepositOf`]); any shortfall is taken from
	/// PGAS with `RefundPercent` refunded and the rest burned. When `dst` is [`Funds::TxFee`],
	/// the native portion is routed into the tx fee pool instead of the embedded account's
	/// free balance. The PGAS portion (if any) is always settled to the account embedded in
	/// `dst`.
	///
	/// Note: callers must run inside a storage layer so partial state rolls back on error.
	fn refund_on_hold(
		reason: HoldReason,
		from: &T::AccountId,
		dst: Funds<T::AccountId>,
		amount: BalanceOf<T>,
	) -> DispatchResult {
		let to = match &dst {
			Funds::Balance(to) | Funds::TxFee(to) => *to,
		};
		let contribution = NativeDepositOf::<T>::get(from, to);
		let native_requested = amount.min(contribution);

		let native_refunded = if !native_requested.is_zero() {
			<() as Deposit<T>>::refund_on_hold(reason, from, dst, native_requested)?;
			let new_val = contribution.saturating_sub(native_requested);
			if new_val.is_zero() {
				NativeDepositOf::<T>::remove(from, to);
			} else {
				NativeDepositOf::<T>::insert(from, to, new_val);
			}
			native_requested
		} else {
			BalanceOf::<T>::zero()
		};

		let pgas_needed = amount.saturating_sub(native_refunded);
		Self::settle_pgas_refund(reason, from, to, pgas_needed)?;
		Ok(())
	}

	/// Sum of `who`'s native and PGAS balances on hold for `reason`.
	fn total_on_hold(reason: HoldReason, who: &T::AccountId) -> BalanceOf<T> {
		let native_held = <() as Deposit<T>>::total_on_hold(reason, who);
		let pgas_held = Self::pgas_on_hold(reason, who);
		native_held.saturating_add(pgas_held)
	}

	/// Refunds the native hold to `dst` as far as the freezes on `from` allow, ignoring the
	/// per-contributor cap, then settles the PGAS hold via [`Self::settle_pgas_refund`]
	/// (refunding `RefundPercent` to `dst` and burning the rest). The native cap only makes
	/// sense for partial refunds on a live contract; at termination there is one recipient and
	/// the contract is gone. Returns the amount released from both holds, including the burned
	/// part of the PGAS hold.
	///
	/// Note: callers must run inside a storage layer so partial state rolls back on error.
	fn refund_all(
		from: &T::AccountId,
		dst: Funds<T::AccountId>,
	) -> Result<BalanceOf<T>, DispatchError> {
		let to = match &dst {
			Funds::Balance(to) | Funds::TxFee(to) => *to,
		};
		let native = <() as Deposit<T>>::refund_all(from, dst)?;
		let reason = HoldReason::StorageDepositReserve;

		let pgas = Self::pgas_on_hold(reason, from);
		let pgas = Self::settle_pgas_refund(reason, from, to, pgas)?;
		Ok(native.saturating_add(pgas))
	}

	/// Bring a pre-existing contract up to the post-[`Self::init_contract`] invariant:
	/// mint and freeze the PGAS ED if missing, then burn the native hold under `reason` and
	/// replace it with the same amount of PGAS held on `contract`.
	///
	/// The native is burned with `Fortitude::Force`: the burn is paired with a mint of the same
	/// amount in PGAS, and a lock or freeze that counts the held deposit must not keep the deposit
	/// on native.
	///
	/// Runs in its own storage layer: [`crate::migrations::native_to_pgas`] logs the failed swap
	/// of a contract or delegated account and continues, so a partial swap (native burned, PGAS
	/// never minted) must roll back instead of being committed.
	fn migrate_native_to_pgas(
		reason: HoldReason,
		contract: &T::AccountId,
		amount: BalanceOf<T>,
	) -> DispatchResult {
		frame_support::storage::with_storage_layer(|| {
			let pgas_ed = <Mutator as fungibles::Inspect<T::AccountId>>::minimum_balance(Id::get());
			let freeze_id = FreezeReason::PGasMinBalance.into();
			if <Freezer as fungibles::freeze::Inspect<T::AccountId>>::balance_frozen(
				Id::get(),
				&freeze_id,
				contract,
			) < pgas_ed
			{
				if <Mutator as fungibles::Inspect<T::AccountId>>::balance(Id::get(), contract) <
					pgas_ed
				{
					<Mutator as fungibles::Mutate<T::AccountId>>::mint_into(
						Id::get(),
						contract,
						pgas_ed,
					)
					.inspect_err(|err| {
						log::debug!(
							target: LOG_TARGET,
							"Failed to mint PGAS ED for contract: {err:?}",
						)
					})?;
				}
				<Freezer as fungibles::freeze::Mutate<T::AccountId>>::set_freeze(
					Id::get(),
					&freeze_id,
					contract,
					pgas_ed,
				)
				.inspect_err(|err| {
					log::debug!(
						target: LOG_TARGET,
						"Failed to freeze PGAS ED for contract: {err:?}",
					)
				})?;
			}

			if amount.is_zero() {
				return Ok(());
			}

			T::Currency::burn_held(
				&reason.into(),
				contract,
				amount,
				Precision::Exact,
				Fortitude::Force,
			)
			.inspect_err(
				|err| log::debug!(target: LOG_TARGET, "Failed to burn held amount {amount:?}: {err:?}"),
			)?;

			<Mutator as fungibles::Mutate<T::AccountId>>::mint_into(Id::get(), contract, amount)
				.inspect_err(
					|err| log::debug!(target: LOG_TARGET, "Failed to mint to {contract:?} amount: {amount:?}: {err:?}"),
				)?;

			<Holder as fungibles::MutateHold<T::AccountId>>::hold(
				Id::get(),
				&reason.into(),
				contract,
				amount,
			)
			.inspect_err(
				|err| log::debug!(target: LOG_TARGET, "Failed to hold amount in {contract:?}: {amount:?}: {err:?}"),
			)?;
			Ok(())
		})
	}
}

impl<T, Mutator, Holder, Freezer, Id, RefundPercent>
	PGasDeposit<T, Mutator, Holder, Freezer, Id, RefundPercent>
where
	T: Config,
	Mutator: fungibles::Mutate<T::AccountId, Balance = BalanceOf<T>>,
	Holder: fungibles::MutateHold<
			T::AccountId,
			Balance = BalanceOf<T>,
			AssetId = <Mutator as fungibles::Inspect<T::AccountId>>::AssetId,
		>,
	<Holder as fungibles::InspectHold<T::AccountId>>::Reason: From<HoldReason>,
	Freezer: fungibles::freeze::Mutate<
			T::AccountId,
			Balance = BalanceOf<T>,
			AssetId = <Mutator as fungibles::Inspect<T::AccountId>>::AssetId,
		>,
	<Freezer as fungibles::freeze::Inspect<T::AccountId>>::Id: From<FreezeReason>,
	Id: Get<<Mutator as fungibles::Inspect<T::AccountId>>::AssetId>,
	RefundPercent: Get<Perbill>,
{
	fn pgas_reducible_balance(who: &T::AccountId) -> BalanceOf<T> {
		<Mutator as fungibles::Inspect<T::AccountId>>::reducible_balance(
			Id::get(),
			who,
			Preservation::Expendable,
			Fortitude::Polite,
		)
	}

	fn pgas_on_hold(reason: HoldReason, who: &T::AccountId) -> BalanceOf<T> {
		<Holder as fungibles::InspectHold<T::AccountId>>::balance_on_hold(
			Id::get(),
			&reason.into(),
			who,
		)
	}

	/// Record that user `from` contributed `amount` in native balance to contract `to`.
	/// Read by [`Self::refund_on_hold`] to cap the native portion of refunds.
	fn record_native_deposit(from: &T::AccountId, to: &T::AccountId, amount: BalanceOf<T>) {
		NativeDepositOf::<T>::mutate(to, from, |entitlement| {
			*entitlement = entitlement.saturating_add(amount);
		});
	}

	/// Refund `RefundPercent` of `amount` from `from`'s PGAS hold to `to`'s free balance and
	/// burn the rest. Returns the amount released from the hold: the part transferred to `to`
	/// and the part burned.
	///
	/// If crediting `to` would violate its existential deposit (e.g. `to` has no asset
	/// account and the refund would create one below ED), the refund portion is folded into
	/// the burn rather than aborting the whole refund.
	///
	/// `amount` is capped at the PGAS actually held by `from`: when a recipient with no
	/// [`NativeDepositOf`] credit triggers a refund on a contract whose deposit was paid in
	/// native, the call settles whatever PGAS is actually held instead of reverting.
	fn settle_pgas_refund(
		reason: HoldReason,
		from: &T::AccountId,
		to: &T::AccountId,
		amount: BalanceOf<T>,
	) -> Result<BalanceOf<T>, DispatchError> {
		if amount.is_zero() {
			return Ok(BalanceOf::<T>::zero());
		}
		// Cap the amount we settle at what's actually held in PGAS. A refund recipient with
		// no `NativeDepositOf` credit on a contract whose deposit was paid in native would
		// otherwise route the full amount through PGAS and revert on `Precision::Exact`.
		let pgas_held = Self::pgas_on_hold(reason, from);
		let amount = amount.min(pgas_held);
		if amount.is_zero() {
			return Ok(BalanceOf::<T>::zero());
		}
		let refund = RefundPercent::get().mul_floor(amount);
		let mut burn = amount.saturating_sub(refund);
		let mut refunded = BalanceOf::<T>::zero();

		if !refund.is_zero() {
			let can_credit = matches!(
				<Mutator as fungibles::Inspect<T::AccountId>>::can_deposit(
					Id::get(),
					to,
					refund,
					Provenance::Extant,
				),
				DepositConsequence::Success
			);
			if can_credit {
				refunded = <Holder as fungibles::MutateHold<T::AccountId>>::transfer_on_hold(
					Id::get(),
					&reason.into(),
					from,
					to,
					refund,
					Precision::BestEffort,
					Restriction::Free,
					Fortitude::Polite,
				)?;
			} else {
				burn = burn.saturating_add(refund);
			}
		}

		if !burn.is_zero() {
			<Holder as fungibles::MutateHold<T::AccountId>>::burn_held(
				Id::get(),
				&reason.into(),
				from,
				burn,
				Precision::Exact,
				Fortitude::Polite,
			)?;
		}
		Ok(refunded.saturating_add(burn))
	}
}
