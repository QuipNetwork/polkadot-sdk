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

use super::*;
use crate::{
	DeletionQueue, TrieId,
	storage::DeletionQueueItem,
	tests::{ExtBuilder, Test},
};
use codec::{Decode, Encode};
use frame_support::{
	StorageNoopGuard, migrations::SteppedMigrations, pallet_prelude::ValueQuery, storage_alias,
	weights::Weight,
};
use sp_runtime::AccountId32;

/// Every migration that reads and writes the storage version, oldest first.
type Enforced = (v4::Migration<Test>, v5::Migration<Test>, v6::Migration<Test>);

/// A migration that accepts several on-chain versions: 2, 3 and 4.
type Ranged = VersionedSteppedMigration<2, 5, Items, Test>;

/// Number of items [`Items`] processes.
const ITEMS: u32 = 3;

/// Weight of one item of [`Items`].
const ITEM: Weight = Weight::from_parts(1_000, 100);

/// Items [`Items`] has processed.
#[storage_alias(verbatim)]
type Done = StorageValue<ReviveMigrationTest, u32, ValueQuery>;

/// An inner migration that processes [`ITEMS`] items, one per [`ITEM`] of weight.
struct Items;

impl UncheckedSteppedMigration for Items {
	type Cursor = u32;

	fn step(
		cursor: Option<u32>,
		meter: &mut WeightMeter,
	) -> Result<Option<u32>, SteppedMigrationError> {
		if !meter.can_consume(ITEM) {
			return Err(SteppedMigrationError::InsufficientWeight { required: ITEM });
		}
		let mut done = cursor.unwrap_or(0);
		while done < ITEMS && meter.try_consume(ITEM).is_ok() {
			Done::mutate(|n| *n += 1);
			done += 1;
		}
		Ok((done < ITEMS).then_some(done))
	}

	#[cfg(feature = "try-runtime")]
	fn pre_upgrade() -> Result<Vec<u8>, sp_runtime::TryRuntimeError> {
		Ok(Done::get().encode())
	}

	#[cfg(feature = "try-runtime")]
	fn post_upgrade(state: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
		let before = u32::decode(&mut &state[..]).map_err(|_| "undecodable pre_upgrade state")?;
		frame_support::ensure!(Done::get() == before + ITEMS, "not every item was processed");
		Ok(())
	}
}

/// An inner migration whose every step fails: with `InvalidCursor` if `INVALID_CURSOR`, else with
/// `Failed`.
struct Failing<const INVALID_CURSOR: bool>;

impl<const INVALID_CURSOR: bool> UncheckedSteppedMigration for Failing<INVALID_CURSOR> {
	type Cursor = u32;

	fn step(_: Option<u32>, _: &mut WeightMeter) -> Result<Option<u32>, SteppedMigrationError> {
		Err(if INVALID_CURSOR {
			SteppedMigrationError::InvalidCursor
		} else {
			SteppedMigrationError::Failed
		})
	}

	#[cfg(feature = "try-runtime")]
	fn pre_upgrade() -> Result<Vec<u8>, sp_runtime::TryRuntimeError> {
		Ok(Vec::new())
	}

	#[cfg(feature = "try-runtime")]
	fn post_upgrade(_: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
		Ok(())
	}
}

fn put_version(version: u16) {
	StorageVersion::new(version).put::<Pallet<Test>>();
}

fn on_chain() -> StorageVersion {
	Pallet::<Test>::on_chain_storage_version()
}

fn read() -> Weight {
	<Test as frame_system::Config>::DbWeight::get().reads(1)
}

fn write() -> Weight {
	<Test as frame_system::Config>::DbWeight::get().writes(1)
}

/// v4 has its own id, which differs from the `{3, 4}` of the earlier v4, so a chain that has that
/// id in its `Historic` set runs v4 again. v5 keeps `{4, 5}`, and v6 is `{5, 6}`.
#[test]
fn v4_has_its_own_id() {
	let earlier_v4 =
		MigrationId { pallet_id: *PALLET_MIGRATIONS_ID, version_from: 3, version_to: 4 };
	let v4_id = v4::Migration::<Test>::id().encode();
	assert_eq!(v4_id, b"pallet-revive-mbm\x00\x04".to_vec());
	assert_ne!(v4_id, earlier_v4.encode());
	assert_eq!(v5::Migration::<Test>::id().encode(), b"pallet-revive-mbm\x04\x05".to_vec());
	assert_eq!(v6::Migration::<Test>::id().encode(), b"pallet-revive-mbm\x05\x06".to_vec());
}

#[test]
fn id_is_derived_from_the_version_range() {
	let id = Ranged::id();
	assert_eq!(id.pallet_id, *PALLET_MIGRATIONS_ID);
	assert_eq!((id.version_from, id.version_to), (2, 5));
}

/// v4 runs from any version below 4. Every later migration runs from the version the one before
/// it produces and produces the next, up to the in-code storage version.
#[test]
fn enforced_migrations_are_consecutive_up_to_the_storage_version() {
	let mut version_to = None;
	for n in 0..<Enforced as SteppedMigrations>::len() {
		let raw = <Enforced as SteppedMigrations>::nth_id(n).expect("n is below len; qed");
		let id = MigrationId::<17>::decode(&mut &raw[..]).expect("ids are MigrationId<17>; qed");
		assert_eq!(id.pallet_id, *PALLET_MIGRATIONS_ID, "migration {n}");
		let expected = match version_to {
			None => (0, 4),
			Some(previous) => (previous, previous + 1),
		};
		assert_eq!((id.version_from, id.version_to), expected, "migration {n}");
		version_to = Some(id.version_to);
	}
	assert_eq!(Pallet::<Test>::in_code_storage_version(), u16::from(version_to.unwrap_or(0)));
}

/// Each step gets a meter that affords one item, the version write and, on the first step, the
/// version read. No step may use more than that, and the version only changes on the last step.
#[test]
fn runs_at_every_accepted_version_and_puts_the_produced_version_on_completion() {
	for version in 2..5 {
		ExtBuilder::default().build().execute_with(|| {
			put_version(version);
			let mut cursor = None;
			let mut steps = 0;
			loop {
				let limit = if cursor.is_none() { ITEM + read() + write() } else { ITEM + write() };
				let mut meter = WeightMeter::with_limit(limit);
				let next = Ranged::step(cursor, &mut meter).expect("the limit affords an item");
				steps += 1;
				assert!(meter.consumed().all_lte(limit), "step {steps} exceeded its limit");
				let Some(next) = next else { break };
				assert_eq!(on_chain(), version, "version changed before completion");
				cursor = Some(next);
			}
			assert_eq!(steps, ITEMS, "at version {version}");
			assert_eq!(Done::get(), ITEMS, "at version {version}");
			assert_eq!(on_chain(), 5, "at version {version}");
		});
	}
}

#[test]
fn skips_a_migration_that_is_already_applied() {
	for version in [5, 6] {
		ExtBuilder::default().build().execute_with(|| {
			put_version(version);
			let mut meter = WeightMeter::new();
			let _guard = StorageNoopGuard::new();
			assert_eq!(Ranged::step(None, &mut meter), Ok(None), "at version {version}");
			assert_eq!(meter.consumed(), read(), "at version {version}");
			assert_eq!(Done::get(), 0, "at version {version}");
		});
	}
}

#[test]
fn fails_when_a_predecessor_has_not_run() {
	for version in [0, 1] {
		ExtBuilder::default().build().execute_with(|| {
			put_version(version);
			let mut meter = WeightMeter::new();
			let _guard = StorageNoopGuard::new();
			assert_eq!(
				Ranged::step(None, &mut meter),
				Err(SteppedMigrationError::Failed),
				"at version {version}",
			);
			assert_eq!(meter.consumed(), read(), "at version {version}");
		});
	}
}

#[test]
fn passes_inner_failures_through_and_keeps_the_version() {
	ExtBuilder::default().build().execute_with(|| {
		put_version(4);
		let _guard = StorageNoopGuard::new();
		for cursor in [None, Some(0)] {
			assert_eq!(
				VersionedSteppedMigration::<2, 5, Failing<false>, Test>::step(
					cursor,
					&mut WeightMeter::new(),
				),
				Err(SteppedMigrationError::Failed),
			);
			assert_eq!(
				VersionedSteppedMigration::<2, 5, Failing<true>, Test>::step(
					cursor,
					&mut WeightMeter::new(),
				),
				Err(SteppedMigrationError::InvalidCursor),
			);
		}
		assert_eq!(on_chain(), 4);
	});
}

/// A continuation step that cannot afford the version write returns before calling the inner
/// migration and consumes nothing.
#[test]
fn continuation_step_requires_the_version_write() {
	ExtBuilder::default().build().execute_with(|| {
		put_version(4);
		let _guard = StorageNoopGuard::new();
		let limit = write().saturating_sub(Weight::from_parts(1, 0));
		let mut meter = WeightMeter::with_limit(limit);
		assert_eq!(
			Ranged::step(Some(ITEMS), &mut meter),
			Err(SteppedMigrationError::InsufficientWeight { required: write() }),
		);
		assert_eq!(meter.consumed(), Weight::zero());
		assert_eq!(on_chain(), 4);
	});
}

/// The wrapped v4 rewrites a legacy deletion-queue slot and puts version 4 when started at
/// version 0, and changes nothing when started at version 4.
#[test]
fn v4_runs_below_version_four_and_is_skipped_at_version_four() {
	let trie_id: TrieId = vec![0xAA; 16].try_into().expect("16 bytes fit a TrieId; qed");
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		put_version(0);
		v4::Unchecked::<Test>::insert_legacy_deletion_queue_item(0, trie_id.clone());
		let mut cursor = None;
		while let Some(next) =
			v4::Migration::<Test>::step(cursor, &mut WeightMeter::new()).expect("v4 completes")
		{
			cursor = Some(next);
		}
		assert_eq!(
			DeletionQueue::<Test>::get(0u32),
			Some(DeletionQueueItem::<Test>::new(trie_id.clone(), AccountId32::new([0; 32]))),
		);
		assert_eq!(on_chain(), 4);
	});
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		put_version(4);
		v4::Unchecked::<Test>::insert_legacy_deletion_queue_item(0, trie_id.clone());
		let _guard = StorageNoopGuard::new();
		assert_eq!(v4::Migration::<Test>::step(None, &mut WeightMeter::new()), Ok(None));
		assert_eq!(v4::Unchecked::<Test>::legacy_deletion_queue_item(0), Some(trie_id));
	});
}

#[test]
fn charges_the_version_read_and_write() {
	ExtBuilder::default().build().execute_with(|| {
		put_version(4);
		let mut meter = WeightMeter::new();
		assert_eq!(Ranged::step(None, &mut meter), Ok(None));
		assert_eq!(meter.consumed(), ITEM * u64::from(ITEMS) + read() + write());
		assert_eq!(on_chain(), 5);
	});
}

#[test]
fn reports_the_weight_it_needs_when_the_meter_cannot_afford_it() {
	ExtBuilder::default().build().execute_with(|| {
		put_version(4);
		let _guard = StorageNoopGuard::new();

		let mut meter = WeightMeter::with_limit(read());
		assert_eq!(
			Ranged::step(None, &mut meter),
			Err(SteppedMigrationError::InsufficientWeight { required: read() + write() }),
		);

		let mut meter = WeightMeter::with_limit(read() + write());
		assert_eq!(
			Ranged::step(None, &mut meter),
			Err(SteppedMigrationError::InsufficientWeight { required: ITEM + read() + write() }),
		);

		let mut meter = WeightMeter::with_limit(ITEM);
		assert_eq!(
			Ranged::step(Some(1), &mut meter),
			Err(SteppedMigrationError::InsufficientWeight { required: ITEM + write() }),
		);
	});
}

#[test]
fn completes_with_a_meter_that_affords_only_the_last_item_and_the_write() {
	ExtBuilder::default().build().execute_with(|| {
		put_version(4);
		let mut meter = WeightMeter::with_limit(ITEM + write());
		assert_eq!(Ranged::step(Some(ITEMS - 1), &mut meter), Ok(None));
		assert_eq!(meter.consumed(), meter.limit());
		assert_eq!(on_chain(), 5);
	});
}

/// Below `LOWEST` `pre_upgrade` fails, in range it records the inner state, and at or above `TO`
/// it records a skipped migration without calling the inner `pre_upgrade`.
#[cfg(feature = "try-runtime")]
#[test]
fn pre_upgrade_fails_below_the_range_and_records_whether_the_migration_runs() {
	for version in [0, 1] {
		ExtBuilder::default().build().execute_with(|| {
			put_version(version);
			assert!(Ranged::pre_upgrade().is_err(), "at version {version}");
		});
	}
	for version in 2..5 {
		ExtBuilder::default().build().execute_with(|| {
			put_version(version);
			let expected = Some(0u32.encode()).encode();
			assert_eq!(Ranged::pre_upgrade(), Ok(expected), "at version {version}");
		});
	}
	for version in [5, 6] {
		ExtBuilder::default().build().execute_with(|| {
			put_version(version);
			let expected = Option::<Vec<u8>>::None.encode();
			assert_eq!(Ranged::pre_upgrade(), Ok(expected), "at version {version}");
		});
	}
}

/// After a migration that ran, `post_upgrade` calls the inner check and requires exactly `TO`.
#[cfg(feature = "try-runtime")]
#[test]
fn post_upgrade_requires_the_produced_version_after_a_run() {
	ExtBuilder::default().build().execute_with(|| {
		put_version(4);
		let state = Ranged::pre_upgrade().expect("version 4 is in range");
		put_version(5);
		assert!(Ranged::post_upgrade(state.clone()).is_err(), "the inner check must run");
		Done::put(ITEMS);
		for version in [4, 6] {
			put_version(version);
			assert!(Ranged::post_upgrade(state.clone()).is_err(), "at version {version}");
		}
		put_version(5);
		assert_eq!(Ranged::post_upgrade(state), Ok(()));
	});
}

/// After a skipped migration, `post_upgrade` does not call the inner check and requires at least
/// `TO`.
#[cfg(feature = "try-runtime")]
#[test]
fn post_upgrade_requires_at_least_the_produced_version_after_a_skip() {
	ExtBuilder::default().build().execute_with(|| {
		put_version(6);
		let state = Ranged::pre_upgrade().expect("version 6 is already applied");
		for version in [5, 6] {
			put_version(version);
			assert_eq!(Ranged::post_upgrade(state.clone()), Ok(()), "at version {version}");
		}
		put_version(4);
		assert!(Ranged::post_upgrade(state).is_err());
	});
}
