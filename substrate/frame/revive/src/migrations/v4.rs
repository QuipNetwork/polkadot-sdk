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

//! # Multi-Block Migration v4
//!
//! Rewrites the [`crate::DeletionQueue`] entries from their old `TrieId` value into the
//! `DeletionQueueItem` layout, which also names the contract account. A legacy entry gets the
//! zero account: contracts terminated before this layout have no [`crate::NativeDepositOf`] rows
//! for the deletion processor to clear. Entries already in the new layout, queued by contracts
//! terminated after the runtime upgrade but before this migration ran, are left as they are: they
//! name the real contract account whose rows the deletion processor must clear.
//!
//! v4 runs on every runtime, whatever its [`crate::Config::Deposit`], and does not touch deposits.
//! A runtime with `PGasDeposit` converts native deposits with
//! [`crate::migrations::native_to_pgas`].
//!
//! Every iteration of a step visits one deletion-queue slot and is charged its own benchmarked
//! weight. The cursor is the key of the last slot visited.
//!
//! Whether v4 runs is decided by the storage version check of
//! [`crate::migrations::VersionedSteppedMigration`]: it runs at any on-chain version below 4 and
//! is skipped at 4 or above. Its steps return no error other than `InsufficientWeight`.
//!
//! Its id is `{version_from: 0, version_to: 4}`. A chain that completed the earlier v4, whose id
//! is `{3, 4}`, runs v4 again: it finds every deletion-queue slot in the new layout, changes none
//! and puts version 4.
//!
//! v4 declares the storage items of this pallet it reads and writes itself.

use super::{UncheckedSteppedMigration, VersionedSteppedMigration};
use crate::{Config, LOG_TARGET, weights::WeightInfo};
use codec::{Decode, DecodeAll};
use core::marker::PhantomData;
use frame_support::{migrations::SteppedMigrationError, weights::WeightMeter};
use layout::{DeletionQueue, DeletionQueueItem, TrieId, legacy};
use sp_runtime::traits::TrailingZeroInput;

#[cfg(feature = "try-runtime")]
use alloc::{collections::btree_map::BTreeMap, vec::Vec};
#[cfg(feature = "try-runtime")]
use codec::Encode;

extern crate alloc;

/// Rewrites the deletion queue into the layout that names the contract account, at any on-chain
/// storage version below 4.
pub type Migration<T> = VersionedSteppedMigration<0, 4, Unchecked<T>, T>;

/// The logic of [`Migration`], without the storage version check and write.
pub struct Unchecked<T>(PhantomData<T>);

impl<T: Config> UncheckedSteppedMigration for Unchecked<T> {
	/// The key of the last deletion-queue slot visited.
	type Cursor = u32;

	fn step(
		mut cursor: Option<Self::Cursor>,
		meter: &mut WeightMeter,
	) -> Result<Option<Self::Cursor>, SteppedMigrationError> {
		let required = <T as Config>::WeightInfo::v4_deletion_queue_step();
		if !meter.can_consume(required) {
			return Err(SteppedMigrationError::InsufficientWeight { required });
		}

		loop {
			if meter.try_consume(required).is_err() {
				break;
			}
			cursor = Self::step_once(cursor);
			if cursor.is_none() {
				break;
			}
		}
		Ok(cursor)
	}

	/// Records, per deletion-queue slot, the item expected after the migration. A legacy slot gets
	/// the zero placeholder, a slot already in the new layout keeps its contract account.
	#[cfg(feature = "try-runtime")]
	fn pre_upgrade() -> Result<Vec<u8>, sp_runtime::TryRuntimeError> {
		let deletion_queue: BTreeMap<u32, DeletionQueueItem<T>> =
			legacy::DeletionQueue::<T>::iter_keys()
				.filter_map(|key| match Self::legacy_trie_id(key) {
					Some(trie_id) => {
						Some((key, DeletionQueueItem::new(trie_id, Self::zero_account())))
					},
					None => DeletionQueue::<T>::get(key).map(|item| (key, item)),
				})
				.collect();
		Ok(deletion_queue.encode())
	}

	/// Checks every recorded deletion-queue slot.
	#[cfg(feature = "try-runtime")]
	fn post_upgrade(prev: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
		let deletion_queue = BTreeMap::<u32, DeletionQueueItem<T>>::decode_all(&mut &prev[..])
			.map_err(|_| "v4: pre_upgrade state does not decode")?;
		for (key, expected) in deletion_queue {
			let got = DeletionQueue::<T>::get(key);
			if got.as_ref() != Some(&expected) {
				log::error!(
					target: LOG_TARGET,
					"v4: DeletionQueue[{key}] = {got:?}, expected {expected:?}",
				);
				return Err("v4: DeletionQueue entry does not match the expected item".into());
			}
		}
		Ok(())
	}
}

/// The storage item v4 reads and writes and the layout of its value, as v4 writes it.
/// [`legacy`](layout::legacy) has the layout before v4.
mod layout {
	use crate::{AccountIdOf, Config, Pallet};
	use codec::{Decode, Encode};
	use frame_support::{
		BoundedVec, DebugNoBound, PartialEqNoBound, Twox64Concat, pallet_prelude::ConstU32,
		storage_alias,
	};

	/// Terminated contracts that await cleanup, in the layout v4 writes.
	#[storage_alias]
	pub type DeletionQueue<T: Config> =
		StorageMap<Pallet<T>, Twox64Concat, u32, DeletionQueueItem<T>>;

	/// The id of a contract's child trie.
	pub type TrieId = BoundedVec<u8, ConstU32<128>>;

	/// The value of [`DeletionQueue`].
	#[derive(Encode, Decode, PartialEqNoBound, DebugNoBound)]
	pub struct DeletionQueueItem<T: Config> {
		pub trie_id: TrieId,
		pub account_id: AccountIdOf<T>,
	}

	impl<T: Config> DeletionQueueItem<T> {
		/// The item for `trie_id` and `account_id`.
		pub fn new(trie_id: TrieId, account_id: AccountIdOf<T>) -> Self {
			Self { trie_id, account_id }
		}
	}

	/// `DeletionQueue` in the layout before v4.
	pub mod legacy {
		use super::TrieId;
		use crate::{Config, Pallet};
		use frame_support::{Twox64Concat, storage_alias};

		/// The slots of [`super::DeletionQueue`] in the layout before v4: a bare [`TrieId`] with
		/// no contract account. v4 rewrites each slot in the layout v4 writes.
		#[storage_alias]
		pub type DeletionQueue<T: Config> = StorageMap<Pallet<T>, Twox64Concat, u32, TrieId>;
	}
}

impl<T: Config> Unchecked<T> {
	/// Rewrite the next [`DeletionQueue`] slot after `last` from the old `TrieId`-only layout
	/// into the new [`DeletionQueueItem`] layout. Pre-v4 entries had no
	/// [`crate::NativeDepositOf`] rows, so the recorded `account_id` is a zero placeholder; the
	/// deletion processor clears an empty prefix on it. Slots already in the new layout are left
	/// unchanged. Returns the key of the visited slot, or `None` when no slot is left.
	///
	/// The legacy and the new layout share their slots: the insert overwrites the legacy value
	/// with the new encoding.
	pub fn step_once(last: Option<u32>) -> Option<u32> {
		let mut keys = match last {
			Some(last) => legacy::DeletionQueue::<T>::iter_keys_from(
				legacy::DeletionQueue::<T>::hashed_key_for(last),
			),
			None => legacy::DeletionQueue::<T>::iter_keys(),
		};

		let key = keys.next()?;
		if let Some(trie_id) = Self::legacy_trie_id(key) {
			DeletionQueue::<T>::insert(
				key,
				DeletionQueueItem::<T>::new(trie_id, Self::zero_account()),
			);
		}
		Some(key)
	}

	/// The [`TrieId`] stored at `DeletionQueue[key]` if the slot is still in the legacy layout,
	/// or `None` if it is already a [`DeletionQueueItem`] (or holds neither).
	///
	/// The value is decoded with `decode_all`. A plain `decode` as `TrieId` accepts a new-layout
	/// item and drops its trailing account. The layouts cannot be confused: a legacy value is
	/// one `AccountId` short of a `DeletionQueueItem`, and a `DeletionQueueItem` leaves the
	/// account bytes over when decoded as a `TrieId`.
	fn legacy_trie_id(key: u32) -> Option<TrieId> {
		let raw =
			frame_support::storage::unhashed::get_raw(&DeletionQueue::<T>::hashed_key_for(key))?;
		if DeletionQueueItem::<T>::decode_all(&mut &raw[..]).is_ok() {
			return None;
		}
		let trie_id = TrieId::decode_all(&mut &raw[..]);
		if trie_id.is_err() {
			log::error!(target: LOG_TARGET, "v4: DeletionQueue[{key}] decodes in neither layout");
		}
		trie_id.ok()
	}

	/// The placeholder account recorded for legacy deletion-queue entries.
	fn zero_account() -> T::AccountId {
		T::AccountId::decode(&mut TrailingZeroInput::zeroes())
			.expect("zero input decodes to a valid AccountId; qed")
	}
}

#[cfg(any(feature = "runtime-benchmarks", test))]
impl<T: Config> Unchecked<T> {
	/// Whether the deletion-queue slot `key` holds an item in the layout v4 writes.
	/// Test/benchmark helper.
	pub fn has_deletion_queue_item(key: u32) -> bool {
		DeletionQueue::<T>::get(key).is_some()
	}

	/// Remove every deletion-queue slot, in either layout. Test/benchmark helper.
	pub fn clear_deletion_queue() {
		let _ = legacy::DeletionQueue::<T>::clear(u32::MAX, None);
	}

	/// Store `trie_id` at deletion-queue slot `key` in the layout before v4. Test/benchmark
	/// helper.
	pub fn insert_legacy_deletion_queue_item(key: u32, trie_id: TrieId) {
		legacy::DeletionQueue::<T>::insert(key, trie_id);
	}

	/// The value at deletion-queue slot `key` decoded as a bare trie id. Test/benchmark helper.
	///
	/// The decode is not exhaustive: a slot in the layout v4 writes also returns `Some`, with the
	/// account bytes dropped. Callers use it on slots in the layout before v4 only.
	pub fn legacy_deletion_queue_item(key: u32) -> Option<TrieId> {
		legacy::DeletionQueue::<T>::get(key)
	}
}

#[cfg(test)]
mod layout_tests;

#[cfg(test)]
mod tests;
