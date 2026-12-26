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

//! v5 against fixed raw keys and value bytes.
//!
//! The keys are for the `Test` runtime, whose pallet is named `Contracts`. The `blake2_128` hashes
//! in the keys after are written out.

use super::{Cursor, Migration, Unchecked};
use crate::{
	Config, Pallet,
	migrations::UncheckedSteppedMigration,
	tests::{ExtBuilder, Test},
	weights::WeightInfo,
};
use frame_support::{
	StorageNoopGuard,
	migrations::{SteppedMigration, SteppedMigrationError},
	storage::unhashed,
	traits::{GetStorageVersion, StorageVersion},
	weights::{Weight, WeightMeter},
};
use hex_literal::hex;

/// `twox128("Contracts") ++ twox128("AccountInfoOf")`.
const ACCOUNT_INFO_OF: [u8; 32] =
	hex!("4342193e496fab7ec59d615ed0dc5530" "ae37ff0591fdbbcd9c2406df7147a9dc");

/// `twox128("Contracts") ++ twox128("NativeDepositOf")`.
const NATIVE_DEPOSIT_OF: [u8; 32] =
	hex!("4342193e496fab7ec59d615ed0dc5530" "64bf4d5b8dba9df44baa4afe25d75fe7");

/// `[0x11; 20]`.
const ADDRESS_11: [u8; 20] = [0x11; 20];
/// `blake2_128([0x11; 20])`.
const HASH_11: [u8; 16] = hex!("5579b3d64cf3046ecb711a93878fd5ed");
/// `[0x22; 20]`.
const ADDRESS_22: [u8; 20] = [0x22; 20];
/// `blake2_128([0x22; 20])`.
const HASH_22: [u8; 16] = hex!("48e153ff276df11c856a0ccacaace977");
/// `[0xAA; 20]`.
const ADDRESS_AA: [u8; 20] = [0xAA; 20];
/// `blake2_128([0xAA; 20])`.
const HASH_AA: [u8; 16] = hex!("3d0247be5e24f4e98ed44a4683427e81");
/// `blake2_128([7; 32])`.
const HASH_07: [u8; 16] = hex!("ddd6249d8a7334cf5ea37d21811e6671");
/// `blake2_128([8; 32])`.
const HASH_08: [u8; 16] = hex!("c731d290cfc58fa7e2a1253e0a1c3425");
/// `blake2_128([9; 32])`.
const HASH_09: [u8; 16] = hex!("c31a7a4064b2bdc1adbe1a0157befeb0");

/// A value of `AccountInfoOf`. v5 does not decode it.
const ACCOUNT_VALUE: [u8; 5] = hex!("0108000000");
/// A value of `NativeDepositOf`: 300.
const DEPOSIT_VALUE: [u8; 16] = hex!("2c010000000000000000000000000000");

/// The raw key `prefix ++ parts`.
fn key(prefix: &[u8], parts: &[&[u8]]) -> Vec<u8> {
	let mut key = prefix.to_vec();
	for part in parts {
		key.extend_from_slice(part);
	}
	key
}

/// The `AccountInfoOf` key of `[0x11; 20]` before.
fn account_11_before() -> Vec<u8> {
	key(&ACCOUNT_INFO_OF, &[&ADDRESS_11])
}

/// The `AccountInfoOf` key of `[0x11; 20]` after.
fn account_11_after() -> Vec<u8> {
	key(&ACCOUNT_INFO_OF, &[&HASH_11, &ADDRESS_11])
}

/// The `NativeDepositOf` key of holder `[7; 32]` and payer `[8; 32]` before.
fn deposit_7_8_before() -> Vec<u8> {
	key(&NATIVE_DEPOSIT_OF, &[&[7; 32], &[8; 32]])
}

/// The `NativeDepositOf` key of holder `[7; 32]` and payer `[8; 32]` after.
fn deposit_7_8_after() -> Vec<u8> {
	key(&NATIVE_DEPOSIT_OF, &[&HASH_07, &[7; 32], &HASH_08, &[8; 32]])
}

/// The number of keys under `prefix`.
fn count(prefix: &[u8]) -> usize {
	let mut count = 0;
	let mut last = prefix.to_vec();
	while let Some(key) = sp_io::storage::next_key(&last).filter(|key| key.starts_with(prefix)) {
		count += 1;
		last = key;
	}
	count
}

/// Run the inner migration to completion with an unlimited meter.
fn run() {
	let mut cursor = None;
	while let Some(next) = Unchecked::<Test>::step(cursor, &mut WeightMeter::new()).unwrap() {
		cursor = Some(next);
	}
}

/// Run the inner migration to completion with a meter for one item per step. Returns the number
/// of steps and whether one of them ended in phase 2.
fn run_one_item_per_step() -> (u32, bool) {
	let required = <Test as Config>::WeightInfo::v5_account_info_step()
		.max(<Test as Config>::WeightInfo::v5_native_deposit_step());
	let mut cursor = None;
	let (mut steps, mut phase_two) = (0, false);
	loop {
		steps += 1;
		let next = Unchecked::<Test>::step(cursor, &mut WeightMeter::with_limit(required)).unwrap();
		phase_two |= matches!(next, Some(Cursor::NativeDeposit(_)));
		match next {
			Some(next) => cursor = Some(next),
			None => return (steps, phase_two),
		}
	}
}

/// Run `Migration` to completion through the version check.
fn run_wrapped() -> Result<Option<Cursor<Test>>, SteppedMigrationError> {
	let mut cursor = None;
	loop {
		match Migration::<Test>::step(cursor, &mut WeightMeter::new()) {
			Ok(Some(next)) => cursor = Some(next),
			other => return other,
		}
	}
}

/// Rows in the layout before end up under their keys after with the same value bytes, and the
/// keys before are gone.
#[test]
fn moves_rows_to_fixed_blake2_128_concat_keys() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		unhashed::put_raw(&account_11_before(), &ACCOUNT_VALUE);
		unhashed::put_raw(&deposit_7_8_before(), &DEPOSIT_VALUE);

		run();

		assert_eq!(unhashed::get_raw(&account_11_after()), Some(ACCOUNT_VALUE.to_vec()));
		assert_eq!(unhashed::get_raw(&deposit_7_8_after()), Some(DEPOSIT_VALUE.to_vec()));
		assert_eq!(unhashed::get_raw(&account_11_before()), None);
		assert_eq!(unhashed::get_raw(&deposit_7_8_before()), None);
		assert_eq!(count(&ACCOUNT_INFO_OF), 1);
		assert_eq!(count(&NATIVE_DEPOSIT_OF), 1);
	});
}

/// Rows already in the layout after are left as they are. The keys after of the moved rows sort
/// after their keys before, so the walk also meets the rows it has just written, and leaves them.
#[test]
fn leaves_rows_in_the_layout_after_alone() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let account_22_after = key(&ACCOUNT_INFO_OF, &[&HASH_22, &ADDRESS_22]);
		let deposit_9_8_after = key(&NATIVE_DEPOSIT_OF, &[&HASH_09, &[9; 32], &HASH_08, &[8; 32]]);
		unhashed::put_raw(&account_22_after, &hex!("01ff000000"));
		unhashed::put_raw(&deposit_9_8_after, &hex!("01000000000000000000000000000000"));
		unhashed::put_raw(&account_11_before(), &ACCOUNT_VALUE);
		unhashed::put_raw(&deposit_7_8_before(), &DEPOSIT_VALUE);
		assert!(account_11_after() > account_11_before());
		assert!(deposit_7_8_after() > deposit_7_8_before());

		run();

		assert_eq!(unhashed::get_raw(&account_22_after), Some(hex!("01ff000000").to_vec()));
		assert_eq!(
			unhashed::get_raw(&deposit_9_8_after),
			Some(hex!("01000000000000000000000000000000").to_vec()),
		);
		assert_eq!(unhashed::get_raw(&account_11_after()), Some(ACCOUNT_VALUE.to_vec()));
		assert_eq!(unhashed::get_raw(&deposit_7_8_after()), Some(DEPOSIT_VALUE.to_vec()));
		assert_eq!(count(&ACCOUNT_INFO_OF), 2);
		assert_eq!(count(&NATIVE_DEPOSIT_OF), 2);
	});
}

/// The key after of `[0xAA; 20]` sorts before its key before, so it is written behind the walk,
/// and the key after of `[0x11; 20]` sorts ahead of it. Phase 1 visits `[0x11; 20]`, its key
/// after, `[0xAA; 20]` and the lookup that ends the phase, and phase 2 the lookup that ends the
/// migration: five steps of one item, each row moved once.
#[test]
fn moves_each_row_once_whether_its_key_after_sorts_behind_or_ahead() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		let account_aa_before = key(&ACCOUNT_INFO_OF, &[&ADDRESS_AA]);
		let account_aa_after = key(&ACCOUNT_INFO_OF, &[&HASH_AA, &ADDRESS_AA]);
		unhashed::put_raw(&account_11_before(), &ACCOUNT_VALUE);
		unhashed::put_raw(&account_aa_before, &hex!("01aa000000"));
		assert!(account_aa_after < account_aa_before);
		assert!(account_11_after() > account_11_before());

		assert_eq!(run_one_item_per_step(), (5, true));

		assert_eq!(unhashed::get_raw(&account_11_after()), Some(ACCOUNT_VALUE.to_vec()));
		assert_eq!(unhashed::get_raw(&account_aa_after), Some(hex!("01aa000000").to_vec()));
		assert_eq!(count(&ACCOUNT_INFO_OF), 2);
	});
}

/// With a meter for one item per step, every step visits one key: in phase 1 both rows, the two
/// keys after they were moved to and the lookup that ends the phase, in phase 2 the row, its key
/// after and the lookup that ends the migration. A meter below one item makes no progress.
#[test]
fn visits_one_key_per_item_across_both_phases() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		unhashed::put_raw(&account_11_before(), &ACCOUNT_VALUE);
		unhashed::put_raw(&key(&ACCOUNT_INFO_OF, &[&ADDRESS_22]), &ACCOUNT_VALUE);
		unhashed::put_raw(&deposit_7_8_before(), &DEPOSIT_VALUE);
		let required = <Test as Config>::WeightInfo::v5_account_info_step()
			.max(<Test as Config>::WeightInfo::v5_native_deposit_step());

		assert_eq!(
			Unchecked::<Test>::step(None, &mut WeightMeter::with_limit(Weight::zero())),
			Err(SteppedMigrationError::InsufficientWeight { required }),
		);

		assert_eq!(run_one_item_per_step(), (8, true));

		assert_eq!(unhashed::get_raw(&account_11_after()), Some(ACCOUNT_VALUE.to_vec()));
		assert_eq!(
			unhashed::get_raw(&key(&ACCOUNT_INFO_OF, &[&HASH_22, &ADDRESS_22])),
			Some(ACCOUNT_VALUE.to_vec()),
		);
		assert_eq!(unhashed::get_raw(&deposit_7_8_after()), Some(DEPOSIT_VALUE.to_vec()));
		assert_eq!(count(&ACCOUNT_INFO_OF), 2);
		assert_eq!(count(&NATIVE_DEPOSIT_OF), 1);
	});
}

/// With either prefix empty its phase is the one lookup that ends it.
#[test]
fn completes_when_either_prefix_is_empty() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		unhashed::put_raw(&deposit_7_8_before(), &DEPOSIT_VALUE);

		assert_eq!(run_one_item_per_step(), (4, true));

		assert_eq!(unhashed::get_raw(&deposit_7_8_after()), Some(DEPOSIT_VALUE.to_vec()));
		assert_eq!(count(&ACCOUNT_INFO_OF), 0);
		assert_eq!(count(&NATIVE_DEPOSIT_OF), 1);
	});
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		unhashed::put_raw(&account_11_before(), &ACCOUNT_VALUE);

		assert_eq!(run_one_item_per_step(), (4, true));

		assert_eq!(unhashed::get_raw(&account_11_after()), Some(ACCOUNT_VALUE.to_vec()));
		assert_eq!(count(&ACCOUNT_INFO_OF), 1);
		assert_eq!(count(&NATIVE_DEPOSIT_OF), 0);
	});
}

/// A key whose part after the prefix has neither length fails the migration under either prefix,
/// and storage is left as it was.
#[test]
fn fails_on_a_key_in_neither_layout() {
	for odd in [key(&ACCOUNT_INFO_OF, &[&[0xAB; 5]]), key(&NATIVE_DEPOSIT_OF, &[&[0xAB; 33]])] {
		ExtBuilder::default().genesis_config(None).build().execute_with(|| {
			unhashed::put_raw(&odd, &hex!("aa"));
			let _guard = StorageNoopGuard::new();

			assert_eq!(
				Unchecked::<Test>::step(None, &mut WeightMeter::new()),
				Err(SteppedMigrationError::Failed),
			);
		});
	}
}

/// A row whose key after already holds a value fails the migration under either prefix, and both
/// rows are left as they were.
#[test]
fn fails_when_a_row_is_already_under_its_key_after() {
	let rows =
		[(account_11_before(), account_11_after()), (deposit_7_8_before(), deposit_7_8_after())];
	for (before, after) in rows {
		ExtBuilder::default().genesis_config(None).build().execute_with(|| {
			unhashed::put_raw(&before, &hex!("01"));
			unhashed::put_raw(&after, &hex!("02"));
			let _guard = StorageNoopGuard::new();

			assert_eq!(
				Unchecked::<Test>::step(None, &mut WeightMeter::new()),
				Err(SteppedMigrationError::Failed),
			);
		});
	}
}

/// A key longer than the cursor holds fails the migration under either prefix.
#[test]
fn fails_on_a_key_longer_than_the_cursor_holds() {
	for long in [key(&ACCOUNT_INFO_OF, &[&[0xAB; 200]]), key(&NATIVE_DEPOSIT_OF, &[&[0xAB; 200]])] {
		ExtBuilder::default().genesis_config(None).build().execute_with(|| {
			unhashed::put_raw(&long, &hex!("aa"));
			let _guard = StorageNoopGuard::new();

			assert_eq!(
				Unchecked::<Test>::step(None, &mut WeightMeter::new()),
				Err(SteppedMigrationError::Failed),
			);
		});
	}
}

/// Through the version check: at version 4 v5 runs and puts 5, at version 3 it fails without
/// touching storage, and at version 5 it does nothing.
#[test]
fn runs_only_at_storage_version_four() {
	for (version, expected) in
		[(3, Err(SteppedMigrationError::Failed)), (4, Ok(None)), (5, Ok(None))]
	{
		ExtBuilder::default().genesis_config(None).build().execute_with(|| {
			StorageVersion::new(version).put::<Pallet<Test>>();
			unhashed::put_raw(&account_11_before(), &ACCOUNT_VALUE);
			let moves = version == 4;
			let guard = (!moves).then(StorageNoopGuard::new);

			assert_eq!(run_wrapped(), expected, "at version {version}");

			drop(guard);
			assert_eq!(unhashed::get_raw(&account_11_after()).is_some(), moves);
			assert_eq!(unhashed::get_raw(&account_11_before()).is_some(), !moves);
			let after = if moves { 5 } else { version };
			assert_eq!(Pallet::<Test>::on_chain_storage_version(), after, "at version {version}");
		});
	}
}

/// `pre_upgrade` rejects every key the migration would fail on: a key in neither layout and a
/// row whose key after already holds a value, under either prefix.
#[cfg(feature = "try-runtime")]
#[test]
fn pre_upgrade_rejects_keys_the_migration_fails_on() {
	let states = [
		vec![(key(&ACCOUNT_INFO_OF, &[&[0xAB; 5]]), hex!("aa").to_vec())],
		vec![(key(&NATIVE_DEPOSIT_OF, &[&[0xAB; 33]]), hex!("aa").to_vec())],
		vec![(account_11_before(), hex!("01").to_vec()), (account_11_after(), hex!("02").to_vec())],
		vec![
			(deposit_7_8_before(), hex!("01").to_vec()),
			(deposit_7_8_after(), hex!("02").to_vec()),
		],
	];
	for state in states {
		ExtBuilder::default().genesis_config(None).build().execute_with(|| {
			for (key, value) in &state {
				unhashed::put_raw(key, value);
			}

			assert!(<Unchecked<Test> as UncheckedSteppedMigration>::pre_upgrade().is_err());
		});
	}
}

/// `post_upgrade` passes after a full run, and fails when a moved row is missing or altered, when
/// a key in the layout before is left, and when the number of keys under a prefix changed.
#[cfg(feature = "try-runtime")]
#[test]
fn post_upgrade_checks_every_moved_row() {
	let post_upgrade = |state| <Unchecked<Test> as UncheckedSteppedMigration>::post_upgrade(state);
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		unhashed::put_raw(&account_11_before(), &ACCOUNT_VALUE);
		unhashed::put_raw(&deposit_7_8_before(), &DEPOSIT_VALUE);
		let state = <Unchecked<Test> as UncheckedSteppedMigration>::pre_upgrade().unwrap();
		run();
		assert_eq!(post_upgrade(state.clone()), Ok(()));

		unhashed::put_raw(&account_11_before(), &ACCOUNT_VALUE);
		assert_eq!(
			post_upgrade(state.clone()),
			Err("v5: a key in the layout before is left".into()),
		);
		unhashed::kill(&account_11_before());

		let account_22_after = key(&ACCOUNT_INFO_OF, &[&HASH_22, &ADDRESS_22]);
		unhashed::put_raw(&account_22_after, &ACCOUNT_VALUE);
		assert_eq!(post_upgrade(state.clone()), Err("v5: the number of keys changed".into()));
		unhashed::kill(&account_22_after);

		unhashed::put_raw(&deposit_7_8_after(), &hex!("2d010000000000000000000000000000"));
		assert_eq!(
			post_upgrade(state.clone()),
			Err("v5: a row is missing or altered under its key after".into()),
		);

		unhashed::kill(&deposit_7_8_after());
		assert_eq!(
			post_upgrade(state),
			Err("v5: a row is missing or altered under its key after".into()),
		);
	});
}

/// `pre_upgrade` and `post_upgrade` of `Migration` pass around a full run from version 4.
#[cfg(feature = "try-runtime")]
#[test]
fn pre_and_post_upgrade_pass_through_the_version_check() {
	ExtBuilder::default().genesis_config(None).build().execute_with(|| {
		StorageVersion::new(4).put::<Pallet<Test>>();
		unhashed::put_raw(&account_11_before(), &ACCOUNT_VALUE);
		unhashed::put_raw(&deposit_7_8_before(), &DEPOSIT_VALUE);

		let state = Migration::<Test>::pre_upgrade().unwrap();
		assert_eq!(run_wrapped(), Ok(None));
		assert_eq!(Migration::<Test>::post_upgrade(state), Ok(()));
		assert_eq!(Pallet::<Test>::on_chain_storage_version(), 5);
	});
}
