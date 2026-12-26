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

//! Multi-block migrations of this pallet.
//!
//! The pallet's on-chain storage version records which multi-block migrations have run:
//!
//! - Every versioned migration from v4 on is a [`VersionedSteppedMigration`] around an
//!   [`UncheckedSteppedMigration`]. A migration to version N runs only at on-chain version N-1 and
//!   puts N when it completes. A migration that is already applied is skipped. A migration listed
//!   before its predecessor fails instead of being recorded as executed.
//! - v4 is the first one and runs at any version below 4. A chain that completed v4 before v4 wrote
//!   the storage version has the v4 id in the `Historic` set of `pallet_migrations`, so v4 is
//!   skipped and nothing puts 4. The runtime of such a chain puts storage version 4 itself, in the
//!   runtime upgrade that brings the in-code storage version 4, before any migration that requires
//!   it runs.
//! - The change that adds a migration bumps the pallet's in-code `STORAGE_VERSION` to the version
//!   the migration produces.
//! - v2 and v3 predate this scheme and neither read nor write the storage version. Every chain is
//!   assumed to have run them. They cannot be brought under it: every chain is at version 0
//!   whichever of them it ran, and a migration that wrote a lower version on a chain already past
//!   it would move the version backwards.
//!
//! A migration that converts state because a runtime switches a `Config` option is outside the
//! version sequence: whether a chain needs it depends on its configuration, not on its storage
//! version, and a chain can switch the option in any upgrade. [`native_to_pgas`] is one, for a
//! runtime that configures [`crate::PGasDeposit`]. Such a migration:
//!
//! - implements [`SteppedMigration`] directly, with a fixed identifier that cannot equal the
//!   identifier of a versioned migration, and neither reads a version range nor writes a version;
//! - uses the pallet's live storage items and value types, and its first step fails unless the
//!   on-chain storage version equals the in-code `STORAGE_VERSION`, so a runtime lists it after
//!   every versioned migration;
//! - fails instead of completing when the runtime's configuration does not need it, because
//!   `pallet_migrations` does not run a completed migration again;
//! - is safe to run again: on the state a completed run leaves, it writes nothing;
//! - comes with a check in the pallet's `try_state` hook that fails on a runtime that needs the
//!   migration and did not run it.

use crate::{Config, LOG_TARGET, Pallet};
use core::marker::PhantomData;
use frame_support::{
	migrations::{MigrationId, SteppedMigration, SteppedMigrationError},
	traits::{Get, GetStorageVersion, StorageVersion},
	weights::WeightMeter,
};

#[cfg(feature = "try-runtime")]
use alloc::vec::Vec;
#[cfg(feature = "try-runtime")]
use codec::{DecodeAll, Encode};

/// Migrations from the old `CodeInfoOf` to the new `CodeInfoOf` storage
pub mod v2;

/// Auto-map all existing accounts
pub mod v3;

/// Rewrite the `DeletionQueue` entries into the layout that names the contract account.
pub mod v4;

/// Key `AccountInfoOf` and `NativeDepositOf` with `Blake2_128Concat`.
pub mod v5;

/// Add the provider reference of the pallet to every contract account, and its consumer reference
/// where the account has none.
pub mod v6;

/// Convert native storage and code deposits that no row records to PGAS.
pub mod native_to_pgas;

#[cfg(test)]
mod tests;

/// A unique identifier across all pallets.
const PALLET_MIGRATIONS_ID: &[u8; 17] = b"pallet-revive-mbm";

/// The logic of a multi-block migration of this pallet, without storage version handling.
///
/// [`VersionedSteppedMigration`] adds the version check and the version write. This trait does
/// not imply [`SteppedMigration`], which only the wrapper implements, so an implementation cannot
/// be put into `pallet_migrations::Config::Migrations` on its own.
///
/// The `try-runtime` checks have no default: every migration states what it verifies.
pub trait UncheckedSteppedMigration {
	/// The cursor that stores the progress of the migration between steps.
	type Cursor: codec::FullCodec + codec::MaxEncodedLen;

	/// Migrate as much as `meter` allows, continuing from `cursor`.
	///
	/// The contract is that of [`SteppedMigration::step`]: `None` as cursor starts the migration
	/// and a returned `None` completes it.
	fn step(
		cursor: Option<Self::Cursor>,
		meter: &mut WeightMeter,
	) -> Result<Option<Self::Cursor>, SteppedMigrationError>;

	/// Record the state that [`Self::post_upgrade`] checks the migration against.
	///
	/// Runs before the first step, and only when the on-chain storage version is in the range the
	/// wrapper runs the migration at.
	#[cfg(feature = "try-runtime")]
	fn pre_upgrade() -> Result<Vec<u8>, sp_runtime::TryRuntimeError>;

	/// Check the state after the migration completed against what [`Self::pre_upgrade`] returned.
	///
	/// Runs only when [`Self::pre_upgrade`] ran.
	#[cfg(feature = "try-runtime")]
	fn post_upgrade(state: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError>;
}

/// Runs `Inner` at on-chain storage versions `LOWEST..TO` and puts `TO` once it completes.
///
/// `LOWEST` is the lowest on-chain version the migration runs at and `TO` the version it produces.
/// A migration to version N is instantiated with `LOWEST = N - 1`. v4 is the exception: as the
/// first migration under this scheme it uses `LOWEST = 0`. `LOWEST` must be below `TO`:
/// code that steps or identifies an instantiation with `LOWEST >= TO` does not build.
///
/// The identifier is derived from the range, with `version_from: LOWEST` and `version_to: TO`, so
/// it cannot disagree with the versions the migration runs at and writes. v4 is `{0, 4}` and
/// differs from the `{3, 4}` of the earlier v4, which a chain may have in its `Historic` set.
///
/// The first step reads the on-chain version:
///
/// - Below `LOWEST`, a migration this one requires has not run. The step fails with
///   [`SteppedMigrationError::Failed`] and writes nothing, so `pallet_migrations` does not record
///   the migration as executed and the runtime's `FailedMigrationHandler` decides what happens.
/// - At or above `TO`, the migration is already applied. It completes at once, without calling
///   `Inner` and without writing anything.
/// - In between, `Inner` runs and `TO` is put when it completes.
///
/// A migration that has started is not checked again: the version only changes when it completes.
///
/// Every step first requires its own overhead: the version read and the version write on the first
/// step, the write on later steps. Without it, the step returns
/// [`SteppedMigrationError::InsufficientWeight`] with that overhead as `required`. `Inner` is
/// given the meter's remaining weight minus the write, so it can complete in any step. An
/// `InsufficientWeight` from `Inner` is returned with the step's overhead added to `required`.
pub struct VersionedSteppedMigration<const LOWEST: u8, const TO: u8, Inner, T>(
	PhantomData<(Inner, T)>,
);

impl<const LOWEST: u8, const TO: u8, Inner, T: Config>
	VersionedSteppedMigration<LOWEST, TO, Inner, T>
{
	/// Fails the build of code that uses an instantiation with `LOWEST >= TO`.
	const RANGE_IS_VALID: () =
		assert!(LOWEST < TO, "the lowest accepted version must be below the produced version");

	/// Logs and returns whether the on-chain version is below `LOWEST`.
	fn predecessor_missing(on_chain: StorageVersion) -> bool {
		let missing = on_chain < u16::from(LOWEST);
		if missing {
			log::error!(
				target: LOG_TARGET,
				"Migration to storage version {TO} requires version {LOWEST} or above, \
				 on-chain is {on_chain:?}",
			);
		}
		missing
	}
}

impl<const LOWEST: u8, const TO: u8, Inner: UncheckedSteppedMigration, T: Config> SteppedMigration
	for VersionedSteppedMigration<LOWEST, TO, Inner, T>
{
	type Cursor = Inner::Cursor;
	type Identifier = MigrationId<17>;

	fn id() -> Self::Identifier {
		let () = Self::RANGE_IS_VALID;
		MigrationId { pallet_id: *PALLET_MIGRATIONS_ID, version_from: LOWEST, version_to: TO }
	}

	fn step(
		cursor: Option<Self::Cursor>,
		meter: &mut WeightMeter,
	) -> Result<Option<Self::Cursor>, SteppedMigrationError> {
		let () = Self::RANGE_IS_VALID;
		let read = T::DbWeight::get().reads(1);
		let write = T::DbWeight::get().writes(1);
		let overhead = if cursor.is_none() { read.saturating_add(write) } else { write };
		if !meter.can_consume(overhead) {
			return Err(SteppedMigrationError::InsufficientWeight { required: overhead });
		}
		if cursor.is_none() {
			meter.consume(read);
			let on_chain = Pallet::<T>::on_chain_storage_version();
			if on_chain >= u16::from(TO) {
				log::debug!(
					target: LOG_TARGET,
					"Migration to storage version {TO} already applied: on-chain is {on_chain:?}",
				);
				return Ok(None);
			}
			if Self::predecessor_missing(on_chain) {
				return Err(SteppedMigrationError::Failed);
			}
		}

		let mut inner_meter = WeightMeter::with_limit(meter.remaining().saturating_sub(write));
		let result = Inner::step(cursor, &mut inner_meter);
		meter.consume(inner_meter.consumed());
		match result {
			Ok(None) => {
				meter.consume(write);
				StorageVersion::new(u16::from(TO)).put::<Pallet<T>>();
				Ok(None)
			},
			Err(SteppedMigrationError::InsufficientWeight { required }) => {
				Err(SteppedMigrationError::InsufficientWeight {
					required: required.saturating_add(overhead),
				})
			},
			other => other,
		}
	}

	/// Fails below `LOWEST`. Returns the encoded `Option<Vec<u8>>` of the inner state: `None` when
	/// the migration is already applied and `Inner::pre_upgrade` is not called.
	#[cfg(feature = "try-runtime")]
	fn pre_upgrade() -> Result<Vec<u8>, sp_runtime::TryRuntimeError> {
		let on_chain = Pallet::<T>::on_chain_storage_version();
		if Self::predecessor_missing(on_chain) {
			return Err("a migration this one requires has not run".into());
		}
		let inner = if on_chain >= u16::from(TO) { None } else { Some(Inner::pre_upgrade()?) };
		Ok(inner.encode())
	}

	/// For a skipped migration, requires the on-chain version to be at least `TO`. Otherwise calls
	/// `Inner::post_upgrade` and requires the on-chain version to be `TO`.
	#[cfg(feature = "try-runtime")]
	fn post_upgrade(state: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
		let inner = Option::<Vec<u8>>::decode_all(&mut &state[..])
			.map_err(|_| "pre_upgrade state does not decode")?;
		let on_chain = Pallet::<T>::on_chain_storage_version();
		let Some(inner) = inner else {
			if on_chain < u16::from(TO) {
				log::error!(
					target: LOG_TARGET,
					"Skipped migration to storage version {TO}, on-chain is {on_chain:?}",
				);
				return Err("on-chain storage version is below the skipped migration's".into());
			}
			return Ok(());
		};
		Inner::post_upgrade(inner)?;
		if on_chain != u16::from(TO) {
			log::error!(
				target: LOG_TARGET,
				"Migration to storage version {TO} completed, on-chain is {on_chain:?}",
			);
			return Err("on-chain storage version is not the one the migration produces".into());
		}
		Ok(())
	}
}
