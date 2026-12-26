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

//! # Multi-block migration `native_to_pgas`
//!
//! Converts the native storage and code deposits that no [`crate::NativeDepositOf`] row records
//! to PGAS. A runtime that configures [`crate::PGasDeposit`] as [`crate::Config::Deposit`] lists
//! [`Migration`] in `pallet_migrations::Config::Migrations` after every versioned migration of
//! this pallet, in the upgrade that configures `PGasDeposit` or a later one. Listing it in the
//! upgrade that configures `PGasDeposit` keeps the code deposits native (see below).
//!
//! After the migration, for every account holding a deposit and its hold reason, the native part
//! on hold equals the sum of the account's [`crate::NativeDepositOf`] rows, and the total on hold
//! is unchanged. `refund_on_hold` refunds a payer's row from the native hold and everything else
//! from PGAS. To reconcile a holder, the migration sums its rows, one per iteration, with
//! [`Migration::reconcile_once`]. Then [`Migration::swap_unrecorded_native`] burns the native hold
//! the rows do not account for and holds the same amount of PGAS under the same reason.
//!
//! Phase 1 reconciles the pallet account's `CodeUploadDepositReserve` hold, which carries every
//! code deposit. [`crate::CodeInfoOf`] does not record which asset paid a code deposit, so the
//! rows cannot be rebuilt from it in general. The one case where they can is a pallet account
//! with no rows and no PGAS on hold: every code deposit was then paid in native, and phase 1
//! first records the uploader's deposit under [`crate::NativeDepositOf`] for each code. A code
//! deposit is charged to the transaction origin, and code placed by the genesis config holds no
//! code deposit, so code owned by the pallet account, or by a contract that runs it, gets no row.
//! Phase 1 then reconciles the pallet account against the rows it wrote, which leaves the native
//! hold in place.
//!
//! How code deposits are refunded depends on the upgrade that lists the migration:
//!
//! - Listed in the upgrade that configures `PGasDeposit`: no code deposit has a row and the pallet
//!   account holds no PGAS. Phase 1 rebuilds the rows from the uploaded code. The code deposits
//!   stay native and are refunded in full.
//! - Listed in a later upgrade, with code uploaded in between: that code has a row or PGAS on hold.
//!   Phase 1 converts the native code deposits that have no row. They refund `RefundPercent` in
//!   PGAS.
//!
//! Phase 2 iterates [`crate::AccountInfoOf`] and reconciles the `StorageDepositReserve` hold of
//! every contract and of every EIP-7702 delegated account. A deposit that has no row was paid in
//! native before `PGasDeposit` was configured and is refunded in PGAS from then on.
//!
//! A PGAS hold needs the PGAS existential deposit free beside it, so every reconciled account is
//! given one, frozen, as a new contract is.
//!
//! A contract, or the pallet account for code deposits, has one [`crate::NativeDepositOf`] row per
//! payer, and nothing bounds how many. Every iteration of a step therefore does one item of work
//! and is charged its own benchmarked weight: a code entry, an account, one row, or the swap once
//! the rows are summed. The cursor keeps the payer of the last row read and the native summed so
//! far ([`RowSum`]), and nothing is written until the swap. While migrations run the pallet
//! refuses the calls that charge or refund storage and code deposits
//! ([`crate::Error::MigrationsOngoing`]), so the rows cannot change between iterations.
//!
//! ## Outside the storage version sequence
//!
//! Whether a chain needs the conversion depends on its `Deposit`, not on its storage version, so
//! the migration neither reads a version range nor writes a version. It uses the pallet's live
//! storage items and value types, and its first step fails with
//! [`SteppedMigrationError::Failed`], converting nothing, unless:
//!
//! - the on-chain storage version equals the pallet's in-code storage version,
//! - `Deposit` supports PGAS,
//! - PGAS can be minted into the pallet account ([`Deposit::probe_pgas_mint`]). This fails, for
//!   example, for a PGAS asset that is not registered, is frozen or is being destroyed, and for a
//!   pallet account the asset blocks. The swap of the code deposits would fail then.
//!
//! `pallet_migrations` records a completed migration's id in its `Historic` set and skips it from
//! then on, and it does not record a failed one. Its id ([`Migration::id`]) is a fixed byte string
//! whose encoding is longer than the ids of the versioned migrations, so it cannot equal one.
//!
//! The migration is safe to run again. A later run converts only native on hold that no row
//! covers and adds the frozen PGAS existential deposit where it is missing. On the state a
//! completed run leaves, it writes nothing. To run it again after it completed, remove its id from
//! `Historic` with the root call `pallet_migrations::clear_historic` and start the multi-block
//! migrations again, for example with a runtime upgrade that lists it.
//!
//! A swap that fails rolls back and is logged. For a contract or delegated account, that account
//! stays on native and the migration continues.
//!
//! For the pallet account, which holds the code deposits, the step fails with
//! [`SteppedMigrationError::Failed`]: completing would leave the code deposits on native without
//! rows, and `remove_code` would refund nothing. That swap runs in a step of its own, so
//! `pallet_migrations` rolls back the swap and nothing else. A later run finds the rows phase 1
//! rebuilt and reconciles against them.
//!
//! `pre_upgrade` rejects a state the first step fails on and `post_upgrade` rejects any account
//! left on native, so `try-runtime` reports both. The pallet's `try_state` hook runs
//! `Migration::check_native_deposits` at the in-code storage version. It fails while the pallet
//! account or a delegated account holds native that no row records, which is the case from the
//! moment a PGAS `Deposit` is configured on a chain with code uploaded or delegations set before
//! until this migration has completed.
//!
//! The migration also reads `OriginalAccount` through `T::AddressMapper`, which maps the address of
//! every contract and delegated account it visits to the account that holds the deposit. It reads
//! it once per account, in the iteration that moves to the account, and carries the result in the
//! cursor.
//!
//! [`Migration`]: crate::migrations::native_to_pgas::Migration
//! [`Migration::reconcile_once`]: crate::migrations::native_to_pgas::Migration::reconcile_once
//! [`Migration::swap_unrecorded_native`]:
//!     crate::migrations::native_to_pgas::Migration::swap_unrecorded_native
//! [`Migration::id`]: crate::migrations::native_to_pgas::Migration::id
//! [`RowSum`]: crate::migrations::native_to_pgas::RowSum
//! [`Deposit::probe_pgas_mint`]: crate::Deposit::probe_pgas_mint

use crate::{
	AccountInfoOf, BalanceOf, CodeInfoOf, Config, HoldReason, LOG_TARGET, NativeDepositOf, Pallet,
	address::AddressMapper, deposit_payment::Deposit, storage::AccountType, weights::WeightInfo,
};
use codec::{Decode, Encode, MaxEncodedLen};
use core::marker::PhantomData;
use frame_support::{
	migrations::{SteppedMigration, SteppedMigrationError},
	traits::{GetStorageVersion, fungible::InspectHold},
	weights::{Weight, WeightMeter},
};
use scale_info::TypeInfo;
use sp_core::{H160, H256};
use sp_runtime::{
	DispatchError, DispatchResult,
	traits::{Get, Saturating, Zero},
};

extern crate alloc;

#[cfg(feature = "try-runtime")]
use alloc::{
	collections::{btree_map::BTreeMap, btree_set::BTreeSet},
	vec::Vec,
};

/// The [`NativeDepositOf`] rows of one account that a swap has summed so far.
///
/// An account can have one row per payer, so the sum is carried across steps instead of reading
/// every row in one.
#[derive(Clone, Encode, Decode, MaxEncodedLen, TypeInfo, PartialEq, Eq, Debug)]
pub struct RowSum<AccountId, Balance> {
	/// Payer of the last row summed. The next step resumes after it.
	last_payer: Option<AccountId>,
	/// Native owed by the rows summed so far.
	owed: Balance,
	/// Whether no rows are left, so the next iteration swaps.
	complete: bool,
}

impl<AccountId, Balance: Zero> RowSum<AccountId, Balance> {
	/// A sum that has read no rows yet.
	pub fn new() -> Self {
		Self { last_payer: None, owed: Zero::zero(), complete: false }
	}
}

/// Cursor: code deposits, then contracts and delegated accounts.
#[derive(Clone, Encode, Decode, MaxEncodedLen, TypeInfo, PartialEq, Eq, Debug)]
pub enum Cursor<AccountId, Balance> {
	/// Last code hash processed in phase 1 (`CodeInfoOf` iteration).
	CodeUpload(H256),
	/// Last account address processed in phase 2 (`AccountInfoOf` iteration).
	///
	/// `None` is the transition sentinel from phase 1 to phase 2.
	Contract(Option<H160>),
	/// Summing the pallet account's [`NativeDepositOf`] rows in phase 1, before swapping its
	/// unrecorded native code deposits.
	CodeRows(RowSum<AccountId, Balance>),
	/// Summing the [`NativeDepositOf`] rows of the account at this address in phase 2, before
	/// swapping its unrecorded native storage deposit.
	///
	/// Carries the account that holds the deposit, which [`Migration::step_2_account`] resolves
	/// once from the address, so the row and swap iterations do not read `OriginalAccount`.
	ContractRows(H160, AccountId, RowSum<AccountId, Balance>),
}

/// The [`Cursor`] for a runtime's account id and balance.
pub type CursorOf<T> = Cursor<<T as frame_system::Config>::AccountId, BalanceOf<T>>;

/// The native storage deposit of a contract or delegated account and the sum of its
/// [`NativeDepositOf`] rows, as the `try-runtime` checks compare them.
#[cfg(feature = "try-runtime")]
struct StorageDepositRows<Balance> {
	address: H160,
	delegated: bool,
	native: Balance,
	rows: Balance,
}

#[cfg(feature = "try-runtime")]
impl<Balance: core::fmt::Debug> StorageDepositRows<Balance> {
	/// Logs the account, its native storage deposit and what its rows owe, as a failed check.
	fn log_mismatch(&self) {
		log::error!(
			target: LOG_TARGET,
			"native_to_pgas: {:?} (delegated: {}) holds {:?} native storage deposit, its rows owe \
			 {:?}",
			self.address,
			self.delegated,
			self.native,
			self.rows,
		);
	}
}

/// Converts the native deposits that no [`NativeDepositOf`] row records to PGAS.
pub struct Migration<T>(PhantomData<T>);

impl<T: Config> SteppedMigration for Migration<T> {
	type Cursor = CursorOf<T>;
	type Identifier = [u8; 32];

	/// `b"pallet-revive-mbm-native-to-pgas"`.
	///
	/// The ids of the versioned migrations encode to 19 bytes, this one to 32.
	fn id() -> Self::Identifier {
		*b"pallet-revive-mbm-native-to-pgas"
	}

	/// The first step reads the on-chain storage version and fails, writing nothing, when the
	/// migration cannot run (see the module docs).
	///
	/// The swap of the pallet account's code deposits runs in a step of its own. When it fails,
	/// the step fails and `pallet_migrations` rolls back that swap and nothing else. The step
	/// ends before the swap when it already did other work, and right after the swap, so the swap
	/// is the only work of its step, at the cost of up to two more blocks.
	fn step(
		mut cursor: Option<Self::Cursor>,
		meter: &mut WeightMeter,
	) -> Result<Option<Self::Cursor>, SteppedMigrationError> {
		let required = Self::required_weight();
		if !meter.can_consume(required) {
			return Err(SteppedMigrationError::InsufficientWeight { required });
		}
		if cursor.is_none() {
			meter.consume(T::DbWeight::get().reads(1));
			if let Err(reason) = Self::ensure_runnable() {
				log::error!(target: LOG_TARGET, "native_to_pgas: {reason}");
				return Err(SteppedMigrationError::Failed);
			}
		}

		let mut iterated = false;
		loop {
			let swaps_code = matches!(&cursor, Some(Cursor::CodeRows(sum)) if sum.complete);
			if swaps_code && iterated {
				break;
			}
			if meter.try_consume(Self::iteration_weight(&cursor)).is_err() {
				break;
			}
			cursor = Self::step_once(cursor)?;
			iterated = true;
			if swaps_code || cursor.is_none() {
				break;
			}
		}
		Ok(cursor)
	}

	/// Fails when the first step would fail. Otherwise records the state `post_upgrade` checks
	/// against.
	///
	/// - The pallet account's rows expected after phase 1, whether phase 1 swaps its unrecorded
	///   native instead of rebuilding the rows, and its code-deposit hold.
	/// - Per contract and delegated account, the total deposit on hold and the native its rows owe.
	#[cfg(feature = "try-runtime")]
	fn pre_upgrade() -> Result<Vec<u8>, sp_runtime::TryRuntimeError> {
		Self::ensure_runnable()?;

		let pallet_account = Pallet::<T>::account_id();
		let code_hold =
			T::Deposit::total_on_hold(HoldReason::CodeUploadDepositReserve, &pallet_account);
		let swap_code = Self::code_deposits_need_reconcile();
		let mut per_owner: BTreeMap<T::AccountId, BalanceOf<T>> = BTreeMap::new();
		if swap_code {
			per_owner = NativeDepositOf::<T>::iter_prefix(&pallet_account).collect();
		} else {
			for (hash, info) in CodeInfoOf::<T>::iter() {
				if Self::credits_code_deposit(&hash, info.owner()) {
					let entry = per_owner.entry(info.owner().clone()).or_default();
					*entry = entry.saturating_add(info.deposit());
				}
			}
		}

		let mut per_contract: BTreeMap<H160, (BalanceOf<T>, BalanceOf<T>)> = BTreeMap::new();
		for (addr, info) in AccountInfoOf::<T>::iter() {
			if matches!(info.account_type, AccountType::EOA) {
				continue;
			}
			let contract = T::AddressMapper::to_account_id(&addr);
			let total = T::Deposit::total_on_hold(HoldReason::StorageDepositReserve, &contract);
			per_contract.insert(addr, (total, Self::recorded_native(&contract)));
		}

		Ok((per_owner, swap_code, code_hold, per_contract).encode())
	}

	/// Checks the deposits against the state `pre_upgrade` recorded, and that every holder holds
	/// exactly the native its rows owe: the pallet account ([`Self::check_code_deposits`]) and
	/// every contract and delegated account.
	#[cfg(feature = "try-runtime")]
	fn post_upgrade(prev: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
		let (per_owner, swap_code, code_hold, per_contract) = <(
			BTreeMap<T::AccountId, BalanceOf<T>>,
			bool,
			BalanceOf<T>,
			BTreeMap<H160, (BalanceOf<T>, BalanceOf<T>)>,
		)>::decode(&mut &prev[..])
		.map_err(|_| "native_to_pgas: pre_upgrade state does not decode")?;
		Self::check_deposits(per_owner, swap_code, code_hold, per_contract)?;
		Self::check_code_deposits()?;
		for deposit in Self::storage_deposits() {
			if deposit.native != deposit.rows {
				deposit.log_mismatch();
				return Err("native_to_pgas: native storage deposit does not match its \
				            NativeDepositOf rows"
					.into());
			}
		}
		Ok(())
	}
}

impl<T: Config> Migration<T> {
	/// Why the migration cannot run on the current state, if it cannot.
	///
	/// It runs only at the in-code storage version, with a `Deposit` that supports PGAS, and when
	/// [`Deposit::probe_pgas_mint`] can mint PGAS into the pallet account.
	fn ensure_runnable() -> Result<(), &'static str> {
		let on_chain = Pallet::<T>::on_chain_storage_version();
		let in_code = Pallet::<T>::in_code_storage_version();
		if on_chain != in_code {
			log::error!(
				target: LOG_TARGET,
				"native_to_pgas: on-chain storage version {on_chain:?}, in-code {in_code:?}",
			);
			return Err("the on-chain storage version is not the in-code storage version");
		}
		if !T::Deposit::SUPPORTS_PGAS {
			return Err("`Config::Deposit` does not support PGAS");
		}
		if let Err(err) = T::Deposit::probe_pgas_mint(&Pallet::<T>::account_id()) {
			log::error!(target: LOG_TARGET, "native_to_pgas: PGAS mint probe failed: {err:?}");
			return Err("PGAS cannot be minted into the pallet account");
		}
		Ok(())
	}

	/// The weight of the most expensive iteration, which a block must have room for. The first
	/// iteration includes the storage version read of the first step.
	fn required_weight() -> Weight {
		let first = Self::iteration_weight(&None).saturating_add(T::DbWeight::get().reads(1));
		[
			<T as Config>::WeightInfo::native_to_pgas_account_step(),
			<T as Config>::WeightInfo::native_to_pgas_row_step(),
			<T as Config>::WeightInfo::native_to_pgas_swap_step(),
		]
		.into_iter()
		.fold(first, |max, weight| max.max(weight))
	}

	/// The weight of the next iteration from `cursor`.
	///
	/// The first iteration also decides between rebuilding and reconciling the code deposits,
	/// which takes three reads, before it does the first code entry.
	///
	/// The first iteration is also charged the PGAS mint probe of the first step, at the weight
	/// of a swap. The swap benchmark mints PGAS into an account that holds none, which reads the
	/// asset, the asset account and the system account as the probe does, and its weight carries
	/// their proof size. The `Issued` event of the probe reads `EventCount`, which every block
	/// reads and benchmarks do not charge. The probe's writes are rolled back.
	fn iteration_weight(cursor: &Option<CursorOf<T>>) -> Weight {
		match cursor {
			None => <T as Config>::WeightInfo::native_to_pgas_code_step()
				.saturating_add(T::DbWeight::get().reads(3))
				.saturating_add(<T as Config>::WeightInfo::native_to_pgas_swap_step()),
			Some(Cursor::CodeUpload(_)) => <T as Config>::WeightInfo::native_to_pgas_code_step(),
			Some(Cursor::Contract(_)) => <T as Config>::WeightInfo::native_to_pgas_account_step(),
			Some(Cursor::CodeRows(sum)) | Some(Cursor::ContractRows(_, _, sum)) if sum.complete => {
				<T as Config>::WeightInfo::native_to_pgas_swap_step()
			},
			Some(Cursor::CodeRows(_)) | Some(Cursor::ContractRows(..)) => {
				<T as Config>::WeightInfo::native_to_pgas_row_step()
			},
		}
	}

	/// Sum of the [`NativeDepositOf`] rows recorded against `holder`. Reads every row, so it is
	/// only for `try-runtime` checks and tests, never for a migration step.
	#[cfg(any(feature = "try-runtime", test))]
	fn recorded_native(holder: &T::AccountId) -> BalanceOf<T> {
		NativeDepositOf::<T>::iter_prefix_values(holder)
			.fold(BalanceOf::<T>::zero(), |sum, v| sum.saturating_add(v))
	}

	/// The check of the pallet's `try_state` hook, which runs it with a `Deposit` that supports
	/// PGAS at the in-code storage version.
	///
	/// - The native the pallet account holds under `CodeUploadDepositReserve` equals the sum of its
	///   [`NativeDepositOf`] rows ([`Self::check_code_deposits`]).
	/// - The native every delegated account holds under `StorageDepositReserve` equals the sum of
	///   its rows.
	/// - The native every contract holds under `StorageDepositReserve` is at least the sum of its
	///   rows.
	///
	/// Native that no row covers was paid before `PGasDeposit` was configured: a runtime with
	/// `PGasDeposit` converts it with this migration. A contract is not held to equality, because
	/// native left on hold when an earlier contract at its address was terminated has no row.
	#[cfg(feature = "try-runtime")]
	pub fn check_native_deposits() -> Result<(), sp_runtime::TryRuntimeError> {
		Self::check_code_deposits()?;
		for deposit in Self::storage_deposits() {
			if deposit.delegated && deposit.native != deposit.rows {
				deposit.log_mismatch();
				return Err("native_to_pgas: native storage deposit of a delegated account does \
				            not match its NativeDepositOf rows"
					.into());
			}
			if deposit.native < deposit.rows {
				deposit.log_mismatch();
				return Err("native_to_pgas: native storage deposit of a contract is below its \
				            NativeDepositOf rows"
					.into());
			}
		}
		Ok(())
	}

	/// Checks that the native the pallet account holds under `CodeUploadDepositReserve` equals the
	/// sum of its [`NativeDepositOf`] rows.
	#[cfg(feature = "try-runtime")]
	fn check_code_deposits() -> Result<(), sp_runtime::TryRuntimeError> {
		let pallet_account = Pallet::<T>::account_id();
		let reason = HoldReason::CodeUploadDepositReserve;
		let credited = Self::recorded_native(&pallet_account);
		let native = T::Currency::balance_on_hold(&reason.into(), &pallet_account);
		if credited != native {
			log::error!(
				target: LOG_TARGET,
				"native_to_pgas: pallet account credits {credited:?} native code deposits but \
				 holds {native:?}",
			);
			return Err("native_to_pgas: pallet account native code deposits do not match its \
			            NativeDepositOf rows"
				.into());
		}
		Ok(())
	}

	/// The storage deposit of every contract and delegated account.
	#[cfg(feature = "try-runtime")]
	fn storage_deposits() -> impl Iterator<Item = StorageDepositRows<BalanceOf<T>>> {
		AccountInfoOf::<T>::iter().filter_map(|(address, info)| {
			let delegated = match info.account_type {
				AccountType::EOA => return None,
				AccountType::Contract(_) => false,
				AccountType::DelegatedEOA { .. } => true,
			};
			let holder = T::AddressMapper::to_account_id(&address);
			let native =
				T::Currency::balance_on_hold(&HoldReason::StorageDepositReserve.into(), &holder);
			Some(StorageDepositRows {
				address,
				delegated,
				native,
				rows: Self::recorded_native(&holder),
			})
		})
	}

	/// The part of `post_upgrade` that compares with the state `pre_upgrade` recorded: every
	/// holder kept its total on hold and its rows, and no holder was left unvisited.
	///
	/// - The pallet account's rows are those phase 1 rebuilt from [`CodeInfoOf`] alone or, when it
	///   swapped the unrecorded native, the rows it found.
	/// - Only the unrecorded part of a contract's deposit is swapped, so its rows are unchanged.
	/// - Every account that can hold a storage deposit was visited.
	/// - Rows exist only on holders the migration visited, the pallet account, and terminated
	///   contracts awaiting deletion.
	#[cfg(feature = "try-runtime")]
	fn check_deposits(
		per_owner: BTreeMap<T::AccountId, BalanceOf<T>>,
		swap_code: bool,
		code_hold: BalanceOf<T>,
		per_contract: BTreeMap<H160, (BalanceOf<T>, BalanceOf<T>)>,
	) -> Result<(), sp_runtime::TryRuntimeError> {
		let pallet_account = Pallet::<T>::account_id();
		for (owner, got) in NativeDepositOf::<T>::iter_prefix(&pallet_account) {
			if !per_owner.contains_key(&owner) {
				log::error!(
					target: LOG_TARGET,
					"native_to_pgas: NativeDepositOf[pallet][{owner:?}] = {got:?} is not expected \
					 (rows rebuilt: {})",
					!swap_code,
				);
				return Err(
					"native_to_pgas: pallet-account NativeDepositOf row left without code".into()
				);
			}
		}
		for (owner, expected) in per_owner {
			let got = NativeDepositOf::<T>::get(&pallet_account, &owner);
			if got != expected {
				log::error!(
					target: LOG_TARGET,
					"native_to_pgas: NativeDepositOf[pallet][{owner:?}] = {got:?}, expected \
					 {expected:?}",
				);
				return Err(
					"native_to_pgas: pallet-account NativeDepositOf row does not match".into()
				);
			}
		}
		let total =
			T::Deposit::total_on_hold(HoldReason::CodeUploadDepositReserve, &pallet_account);
		if total != code_hold {
			log::error!(
				target: LOG_TARGET,
				"native_to_pgas: pallet account code deposits changed: {total:?} != {code_hold:?}",
			);
			return Err("native_to_pgas: pallet account code deposits changed".into());
		}

		for (addr, (expected, owed_native)) in &per_contract {
			let contract = T::AddressMapper::to_account_id(addr);
			let total = T::Deposit::total_on_hold(HoldReason::StorageDepositReserve, &contract);
			if total != *expected {
				log::error!(
					target: LOG_TARGET,
					"native_to_pgas: contract {addr:?} total_on_hold changed: {total:?} != \
					 {expected:?}",
				);
				return Err("native_to_pgas: contract total_on_hold changed".into());
			}
			let rows = Self::recorded_native(&contract);
			if rows != *owed_native {
				log::error!(
					target: LOG_TARGET,
					"native_to_pgas: contract {addr:?} NativeDepositOf rows changed: {rows:?} != \
					 {owed_native:?}",
				);
				return Err("native_to_pgas: contract NativeDepositOf rows changed".into());
			}
		}

		for (addr, info) in AccountInfoOf::<T>::iter() {
			if !matches!(info.account_type, AccountType::EOA) && !per_contract.contains_key(&addr) {
				log::error!(target: LOG_TARGET, "native_to_pgas: account {addr:?} was not visited");
				return Err("native_to_pgas: account with a storage deposit was not visited".into());
			}
		}
		let visited: BTreeSet<T::AccountId> = per_contract
			.keys()
			.map(T::AddressMapper::to_account_id)
			.chain(crate::DeletionQueue::<T>::iter_values().map(|item| item.account_id))
			.chain(core::iter::once(pallet_account))
			.collect();
		for (holder, _, _) in NativeDepositOf::<T>::iter() {
			if !visited.contains(&holder) {
				log::error!(
					target: LOG_TARGET,
					"native_to_pgas: NativeDepositOf rows on unvisited {holder:?}",
				);
				return Err(
					"native_to_pgas: NativeDepositOf rows on an account it did not visit".into()
				);
			}
		}
		Ok(())
	}

	/// PGAS the pallet account holds under `CodeUploadDepositReserve`, i.e. code deposits that
	/// were paid in PGAS.
	fn pgas_code_deposits() -> BalanceOf<T> {
		let reason = HoldReason::CodeUploadDepositReserve;
		let pallet_account = Pallet::<T>::account_id();
		let native = T::Currency::balance_on_hold(&reason.into(), &pallet_account);
		T::Deposit::total_on_hold(reason, &pallet_account).saturating_sub(native)
	}

	/// Whether phase 1 has to reconcile the pallet account's code deposits instead of rebuilding
	/// their rows from [`CodeInfoOf`].
	///
	/// Rebuilding is only right when every code deposit was paid in native and none has a row yet,
	/// which is the case until `PGasDeposit` is configured. A runtime that lists the migration in
	/// the upgrade that configures `PGasDeposit` finds this state, and the code deposits keep their
	/// full native refund. Listed in a later upgrade, code uploaded in between has a row or PGAS on
	/// hold, and the native code deposits without a row are converted to PGAS.
	fn code_deposits_need_reconcile() -> bool {
		!Self::pgas_code_deposits().is_zero() ||
			NativeDepositOf::<T>::iter_key_prefix(&Pallet::<T>::account_id())
				.next()
				.is_some()
	}

	/// Run a single iteration of the migration's inner loop, returning the next cursor or
	/// `None` if the migration is complete.
	///
	/// A failed swap of the pallet account fails the migration with
	/// [`SteppedMigrationError::Failed`]. A failed swap of a contract or delegated account was
	/// logged by [`Self::swap_unrecorded_native`] and the migration continues with the next
	/// account.
	fn step_once(
		cursor: Option<CursorOf<T>>,
	) -> Result<Option<CursorOf<T>>, SteppedMigrationError> {
		Ok(match cursor {
			None if Self::code_deposits_need_reconcile() => Some(Cursor::CodeRows(RowSum::new())),
			None => Self::step_1_code_upload(None),
			Some(Cursor::CodeUpload(last)) => Self::step_1_code_upload(Some(last)),
			Some(Cursor::CodeRows(sum)) => Some(
				match Self::reconcile_once(
					HoldReason::CodeUploadDepositReserve,
					&Pallet::<T>::account_id(),
					sum,
				) {
					Ok(Some(sum)) => Cursor::CodeRows(sum),
					Ok(None) => Cursor::Contract(None),
					Err(_) => return Err(SteppedMigrationError::Failed),
				},
			),
			Some(Cursor::Contract(last)) => Self::step_2_account(last),
			Some(Cursor::ContractRows(address, holder, sum)) => {
				Some(match Self::reconcile_once(HoldReason::StorageDepositReserve, &holder, sum) {
					Ok(Some(sum)) => Cursor::ContractRows(address, holder, sum),
					Ok(None) | Err(_) => Cursor::Contract(Some(address)),
				})
			},
		})
	}

	/// One reconcile iteration for `who`'s `reason` hold: sum the next [`NativeDepositOf`] row
	/// into `sum`, or once none is left, swap. Returns the sum to continue with, or `None` once
	/// the swap is done.
	///
	/// Fails only when the swap fails ([`Self::swap_unrecorded_native`]).
	pub fn reconcile_once(
		reason: HoldReason,
		who: &T::AccountId,
		mut sum: RowSum<T::AccountId, BalanceOf<T>>,
	) -> Result<Option<RowSum<T::AccountId, BalanceOf<T>>>, DispatchError> {
		if sum.complete {
			Self::swap_unrecorded_native(reason, who, sum.owed)?;
			return Ok(None);
		}

		let mut rows = match &sum.last_payer {
			Some(last) => NativeDepositOf::<T>::iter_prefix_from(
				who,
				NativeDepositOf::<T>::hashed_key_for(who, last),
			),
			None => NativeDepositOf::<T>::iter_prefix(who),
		};
		match rows.next() {
			Some((payer, amount)) => {
				sum.owed = sum.owed.saturating_add(amount);
				sum.last_payer = Some(payer);
			},
			None => sum.complete = true,
		}
		Ok(Some(sum))
	}

	/// Swap the part of `who`'s native hold under `reason` that `owed_native`, the sum of its
	/// [`NativeDepositOf`] rows, does not account for to PGAS.
	///
	/// The rows were written by `PGasDeposit` for native paid after it was configured, and
	/// `refund_on_hold` refunds them from the native hold with `Precision::Exact`; swapping that
	/// native would leave those payers unable to be refunded. A failed swap rolls back, is
	/// logged and is returned, leaving `who` on native.
	///
	/// `who` is given the PGAS existential deposit, frozen, unless it already has it. With nothing
	/// to swap and the deposit in place, nothing is written.
	pub fn swap_unrecorded_native(
		reason: HoldReason,
		who: &T::AccountId,
		owed_native: BalanceOf<T>,
	) -> DispatchResult {
		let held = T::Currency::balance_on_hold(&reason.into(), who);
		if owed_native > held {
			log::warn!(
				target: LOG_TARGET,
				"native_to_pgas: {who:?} records {owed_native:?} native owed under {reason:?} but \
				 holds {held:?}",
			);
		}
		let to_swap = held.saturating_sub(owed_native);
		T::Deposit::migrate_native_to_pgas(reason, who, to_swap).inspect_err(|err| {
			log::error!(
				target: LOG_TARGET,
				"native_to_pgas: failed to migrate native -> PGAS {reason:?} deposit of {who:?}: \
				 {err:?}",
			)
		})
	}

	/// Phase 1 without rows: credit the deposit of the next `CodeInfoOf` entry to its owner in
	/// [`NativeDepositOf`], unless [`Self::credits_code_deposit`] rules it out.
	///
	/// Once every entry is visited, continues by reconciling the rows it wrote, as a pallet
	/// account that already had rows is reconciled. That swap finds nothing to convert when the
	/// native hold is what the rows record and gives the pallet account its PGAS existential
	/// deposit, so a later run finds the state it leaves.
	pub fn step_1_code_upload(last: Option<H256>) -> Option<CursorOf<T>> {
		let mut iter = match last {
			Some(last) => CodeInfoOf::<T>::iter_from(CodeInfoOf::<T>::hashed_key_for(last)),
			None => CodeInfoOf::<T>::iter(),
		};

		let Some((hash, info)) = iter.next() else {
			return Some(Cursor::CodeRows(RowSum::new()));
		};

		if Self::credits_code_deposit(&hash, info.owner()) {
			let pallet_account = Pallet::<T>::account_id();
			NativeDepositOf::<T>::mutate(&pallet_account, info.owner(), |entitlement| {
				*entitlement = entitlement.saturating_add(info.deposit());
			});
		}
		Some(Cursor::CodeUpload(hash))
	}

	/// Whether rebuilding the rows credits the deposit of the code at `hash` to its `owner`.
	///
	/// A code deposit is charged to the transaction origin. Code placed by the genesis config
	/// holds no code deposit. Its owner is the pallet account for PVM code and the contract itself
	/// for EVM code. Such an entry gets no row:
	///
	/// - The owner is the pallet account.
	/// - The owner is a contract whose own code is the code at `hash`.
	///
	/// A deposit the pallet account did pay as a signed origin, which only a root-dispatched call
	/// such as `dispatch_as` can make it do, has no row after the rebuild either. The reconcile
	/// that follows swaps it to PGAS like any native that no row covers.
	fn credits_code_deposit(hash: &H256, owner: &T::AccountId) -> bool {
		if *owner == Pallet::<T>::account_id() {
			return false;
		}
		let owner_runs_this_code = AccountInfoOf::<T>::get(T::AddressMapper::to_address(owner))
			.is_some_and(|info| match info.account_type {
				AccountType::Contract(contract) => contract.code_hash == *hash,
				_ => false,
			});
		!owner_runs_this_code
	}

	/// Phase 2: move to the next account after `last`. A contract or delegated account continues
	/// with its rows, anything else is skipped. Returns `None` once there are no accounts left.
	///
	/// Resolves the account that holds the deposit of a contract or delegated account here, once,
	/// and carries it in the cursor ([`Cursor::ContractRows`]).
	pub fn step_2_account(last: Option<H160>) -> Option<CursorOf<T>> {
		let mut iter = match last {
			Some(last) => AccountInfoOf::<T>::iter_from(AccountInfoOf::<T>::hashed_key_for(last)),
			None => AccountInfoOf::<T>::iter(),
		};

		let (addr, info) = iter.next()?;
		Some(if matches!(info.account_type, AccountType::EOA) {
			Cursor::Contract(Some(addr))
		} else {
			Cursor::ContractRows(addr, T::AddressMapper::to_account_id(&addr), RowSum::new())
		})
	}
}

#[cfg(test)]
mod tests;
