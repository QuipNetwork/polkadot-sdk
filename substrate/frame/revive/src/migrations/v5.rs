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

//! # Multi-Block Migration v5
//!
//! Moves every row of `AccountInfoOf` and `NativeDepositOf` from its `Identity` key to its
//! `Blake2_128Concat` key. From storage version 5 on both maps use `Blake2_128Concat`, like
//! `System::Account`.
//!
//! With `prefix` the storage prefix of the map, `holder` and `payer` SCALE-encoded account ids,
//! and `h(x)` short for `blake2_128(x) ++ x`, the keys are:
//!
//! | Map | Before | After |
//! |---|---|---|
//! | `AccountInfoOf` | `prefix ++ address` | `prefix ++ h(address)` |
//! | `NativeDepositOf` | `prefix ++ holder ++ payer` | `prefix ++ h(holder) ++ h(payer)` |
//!
//! Phase 1 walks the keys under the `AccountInfoOf` prefix and phase 2 the keys under the
//! `NativeDepositOf` prefix, one key per iteration, each charged its own benchmarked weight. A key
//! in the layout before is moved: its value bytes are written under the key after and the key
//! before is removed. A key in the layout after is left alone. Values are moved as bytes and never
//! decoded.
//!
//! The layout of a key follows from the length of the part after the prefix: the parts before have
//! the encoded length of an address or account id, the parts after are 16 bytes longer each. The
//! account id is assumed to encode to exactly its `MaxEncodedLen` bytes, as fixed-width ids do.
//!
//! The migration fails, writing nothing for that key, on a key in neither layout and on a row
//! whose key after already holds a value. The cursor holds the last key visited, up to the length
//! of the longest key in the layout after, so a longer key under either prefix fails it too.

use super::{UncheckedSteppedMigration, VersionedSteppedMigration};
use crate::{Config, LOG_TARGET, Pallet, weights::WeightInfo};
use codec::{Decode, DecodeAll, Encode, MaxEncodedLen};
use core::marker::PhantomData;
use frame_support::{
	BoundedVec, DebugNoBound, PartialEqNoBound,
	migrations::SteppedMigrationError,
	storage::{storage_prefix, unhashed},
	traits::{Get, PalletInfoAccess},
	weights::{Weight, WeightMeter},
};
use sp_core::H160;
use sp_io::hashing::blake2_128;

extern crate alloc;
use alloc::vec::Vec;

#[cfg(feature = "try-runtime")]
use sp_runtime::TryRuntimeError;

/// Moves the rows of `AccountInfoOf` and `NativeDepositOf` to their `Blake2_128Concat` keys, at
/// on-chain storage version 4.
pub type Migration<T> = VersionedSteppedMigration<4, 5, Unchecked<T>, T>;

/// The logic of [`Migration`], without the storage version check and write.
pub struct Unchecked<T>(PhantomData<T>);

/// Length of a storage prefix: `twox128(pallet) ++ twox128(item)`.
const PREFIX_LEN: usize = 32;

/// Length of a `blake2_128` hash.
const HASH_LEN: usize = 16;

/// The length of the longest key in the layout after: a `NativeDepositOf` key.
pub struct MaxKeyLen<T>(PhantomData<T>);

impl<T: Config> Get<u32> for MaxKeyLen<T> {
	fn get() -> u32 {
		u32::try_from(Map::NativeDeposit.key_len_after::<T>()).unwrap_or(u32::MAX)
	}
}

/// A raw storage key the cursor holds.
pub type Key<T> = BoundedVec<u8, MaxKeyLen<T>>;

/// Where the migration continues.
#[derive(Encode, Decode, MaxEncodedLen, PartialEqNoBound, DebugNoBound)]
#[codec(mel_bound())]
pub enum Cursor<T: Config> {
	/// Phase 1, after this key under the `AccountInfoOf` prefix.
	AccountInfo(Key<T>),
	/// Phase 2, after this key under the `NativeDepositOf` prefix, or at its start for `None`.
	NativeDeposit(Option<Key<T>>),
}

/// The map a phase walks.
#[derive(Clone, Copy, Debug)]
enum Map {
	AccountInfo,
	NativeDeposit,
}

/// The layout of a key under the prefix of a [`Map`].
enum Layout {
	/// The layout before. Holds the key after.
	Before(Vec<u8>),
	/// The layout after.
	After,
	/// Neither.
	Other,
}

impl Map {
	/// The storage prefix of the map.
	fn prefix<T: Config>(self) -> [u8; PREFIX_LEN] {
		let item: &[u8] = match self {
			Self::AccountInfo => b"AccountInfoOf",
			Self::NativeDeposit => b"NativeDepositOf",
		};
		storage_prefix(Pallet::<T>::name().as_bytes(), item)
	}

	/// The number of key parts and the encoded length of each.
	fn parts<T: Config>(self) -> (usize, usize) {
		match self {
			Self::AccountInfo => (1, H160::max_encoded_len()),
			Self::NativeDeposit => (2, T::AccountId::max_encoded_len()),
		}
	}

	/// Whether `part` is a key part of the map before.
	fn decodes<T: Config>(self, part: &[u8]) -> bool {
		match self {
			Self::AccountInfo => H160::decode_all(&mut &part[..]).is_ok(),
			Self::NativeDeposit => T::AccountId::decode_all(&mut &part[..]).is_ok(),
		}
	}

	/// The length of a key in the layout after.
	fn key_len_after<T: Config>(self) -> usize {
		let (count, len) = self.parts::<T>();
		PREFIX_LEN.saturating_add(count.saturating_mul(HASH_LEN.saturating_add(len)))
	}

	/// The layout of `key`, which starts with the prefix of the map.
	fn layout<T: Config>(self, key: &[u8]) -> Layout {
		let (count, len) = self.parts::<T>();
		let suffix = &key[PREFIX_LEN.min(key.len())..];
		if suffix.len() == count * len {
			let parts = suffix.chunks(len);
			if !parts.clone().all(|part| self.decodes::<T>(part)) {
				return Layout::Other;
			}
			let mut after = self.prefix::<T>().to_vec();
			for part in parts {
				after.extend_from_slice(&blake2_128(part));
				after.extend_from_slice(part);
			}
			return Layout::Before(after);
		}
		let hashed = suffix.len() == count * (HASH_LEN + len) &&
			suffix
				.chunks(HASH_LEN + len)
				.all(|part| part[..HASH_LEN] == blake2_128(&part[HASH_LEN..]));
		if hashed { Layout::After } else { Layout::Other }
	}

	/// Move the row under `key` if it is in the layout before.
	///
	/// Fails, writing nothing, if `key` is in neither layout or its key after already holds a
	/// value.
	fn visit<T: Config>(self, key: &[u8]) -> Result<(), SteppedMigrationError> {
		match self.layout::<T>(key) {
			Layout::Before(after) => {
				if unhashed::exists(&after) {
					log::error!(target: LOG_TARGET, "v5: {self:?} key after {after:?} is taken");
					return Err(SteppedMigrationError::Failed);
				}
				if let Some(value) = unhashed::get_raw(key) {
					unhashed::put_raw(&after, &value);
					unhashed::kill(key);
				}
				Ok(())
			},
			Layout::After => Ok(()),
			Layout::Other => {
				log::error!(target: LOG_TARGET, "v5: {self:?} key {key:?} is in neither layout");
				Err(SteppedMigrationError::Failed)
			},
		}
	}

	/// The cursor after visiting `key`.
	fn cursor<T: Config>(self, key: Key<T>) -> Cursor<T> {
		match self {
			Self::AccountInfo => Cursor::AccountInfo(key),
			Self::NativeDeposit => Cursor::NativeDeposit(Some(key)),
		}
	}

	/// Every key under the prefix of the map.
	#[cfg(feature = "try-runtime")]
	fn keys<T: Config>(self) -> Vec<Vec<u8>> {
		let prefix = self.prefix::<T>();
		let mut keys = Vec::new();
		let mut last = prefix.to_vec();
		while let Some(key) = sp_io::storage::next_key(&last).filter(|key| key.starts_with(&prefix))
		{
			keys.push(key.clone());
			last = key;
		}
		keys
	}
}

impl<T: Config> UncheckedSteppedMigration for Unchecked<T> {
	type Cursor = Cursor<T>;

	fn step(
		mut cursor: Option<Self::Cursor>,
		meter: &mut WeightMeter,
	) -> Result<Option<Self::Cursor>, SteppedMigrationError> {
		let required = <T as Config>::WeightInfo::v5_account_info_step()
			.max(<T as Config>::WeightInfo::v5_native_deposit_step());
		if !meter.can_consume(required) {
			return Err(SteppedMigrationError::InsufficientWeight { required });
		}

		loop {
			if meter.try_consume(Self::iteration_weight(&cursor)).is_err() {
				break;
			}
			cursor = Self::step_once(cursor)?;
			if cursor.is_none() {
				break;
			}
		}
		Ok(cursor)
	}

	/// Records, for both maps, the number of keys under the prefix and every row in the layout
	/// before with its value bytes. Fails on every key the migration would fail on.
	#[cfg(feature = "try-runtime")]
	fn pre_upgrade() -> Result<Vec<u8>, TryRuntimeError> {
		let mut state: Vec<(u32, Vec<(Vec<u8>, Vec<u8>)>)> = Vec::new();
		for map in [Map::AccountInfo, Map::NativeDeposit] {
			let keys = map.keys::<T>();
			let mut rows = Vec::new();
			for key in &keys {
				match map.layout::<T>(key) {
					Layout::Before(after) if unhashed::exists(&after) => {
						log::error!(target: LOG_TARGET, "v5: {map:?} key after {after:?} is taken");
						return Err("v5: the key after of a row already holds a value".into());
					},
					Layout::Before(_) => {
						if let Some(value) = unhashed::get_raw(key) {
							rows.push((key.clone(), value));
						}
					},
					Layout::After => {},
					Layout::Other => {
						log::error!(
							target: LOG_TARGET,
							"v5: {map:?} key {key:?} is in neither layout",
						);
						return Err("v5: a key is in neither layout".into());
					},
				}
			}
			state.push((u32::try_from(keys.len()).unwrap_or(u32::MAX), rows));
		}
		Ok(state.encode())
	}

	/// Checks, for both maps, that every recorded row is under its key after with the same value
	/// bytes, that no key in the layout before is left, and that the number of keys is unchanged.
	#[cfg(feature = "try-runtime")]
	fn post_upgrade(state: Vec<u8>) -> Result<(), TryRuntimeError> {
		let state = Vec::<(u32, Vec<(Vec<u8>, Vec<u8>)>)>::decode_all(&mut &state[..])
			.map_err(|_| "v5: pre_upgrade state does not decode")?;
		for (map, (count, rows)) in [Map::AccountInfo, Map::NativeDeposit].into_iter().zip(state) {
			for (before, value) in rows {
				let Layout::Before(after) = map.layout::<T>(&before) else {
					return Err("v5: a recorded key is not in the layout before".into());
				};
				if unhashed::get_raw(&after).as_ref() != Some(&value) {
					log::error!(target: LOG_TARGET, "v5: {map:?} row {before:?} not moved intact");
					return Err("v5: a row is missing or altered under its key after".into());
				}
			}
			let keys = map.keys::<T>();
			if keys.iter().any(|key| matches!(map.layout::<T>(key), Layout::Before(_))) {
				return Err("v5: a key in the layout before is left".into());
			}
			if u32::try_from(keys.len()).unwrap_or(u32::MAX) != count {
				log::error!(target: LOG_TARGET, "v5: {map:?} has {} keys, had {count}", keys.len());
				return Err("v5: the number of keys changed".into());
			}
		}
		Ok(())
	}
}

impl<T: Config> Unchecked<T> {
	/// The weight of the next iteration from `cursor`.
	fn iteration_weight(cursor: &Option<Cursor<T>>) -> Weight {
		match cursor {
			None | Some(Cursor::AccountInfo(_)) => {
				<T as Config>::WeightInfo::v5_account_info_step()
			},
			Some(Cursor::NativeDeposit(_)) => <T as Config>::WeightInfo::v5_native_deposit_step(),
		}
	}

	/// Visit the next key after `cursor`, returning the cursor to continue from or `None` once
	/// both phases are done.
	///
	/// Fails if the next key is longer than [`MaxKeyLen`], is in neither layout, or is a row whose
	/// key after already holds a value.
	pub fn step_once(
		cursor: Option<Cursor<T>>,
	) -> Result<Option<Cursor<T>>, SteppedMigrationError> {
		let (map, last) = match cursor {
			None => (Map::AccountInfo, None),
			Some(Cursor::AccountInfo(key)) => (Map::AccountInfo, Some(key)),
			Some(Cursor::NativeDeposit(key)) => (Map::NativeDeposit, key),
		};
		let prefix = map.prefix::<T>();
		let last = last.map_or_else(|| prefix.to_vec(), Key::<T>::into_inner);
		let Some(key) = sp_io::storage::next_key(&last).filter(|key| key.starts_with(&prefix))
		else {
			return Ok(match map {
				Map::AccountInfo => Some(Cursor::NativeDeposit(None)),
				Map::NativeDeposit => None,
			});
		};
		let key = Key::<T>::try_from(key).map_err(|key| {
			log::error!(target: LOG_TARGET, "v5: {map:?} key {key:?} is too long for the cursor");
			SteppedMigrationError::Failed
		})?;
		map.visit::<T>(&key)?;
		Ok(Some(map.cursor(key)))
	}
}

#[cfg(any(feature = "runtime-benchmarks", test))]
impl<T: Config> Unchecked<T> {
	/// Remove every key under the prefixes of both maps. Test/benchmark helper.
	pub fn clear() {
		for map in [Map::AccountInfo, Map::NativeDeposit] {
			let _ = unhashed::clear_prefix(&map.prefix::<T>(), None, None);
		}
	}

	/// Store `value` for `address` in the `AccountInfoOf` layout before. Test/benchmark helper.
	pub fn insert_account_info_before(address: H160, value: &[u8]) {
		unhashed::put_raw(&Self::key(Map::AccountInfo, &[address.as_bytes()]), value);
	}

	/// Store `value` for `holder` and `payer` in the `NativeDepositOf` layout before.
	/// Test/benchmark helper.
	pub fn insert_native_deposit_before(holder: &T::AccountId, payer: &T::AccountId, value: &[u8]) {
		unhashed::put_raw(
			&Self::key(Map::NativeDeposit, &[&holder.encode(), &payer.encode()]),
			value,
		);
	}

	/// Whether the `AccountInfoOf` row of `address` is under its key after and not under its key
	/// before. Test/benchmark helper.
	pub fn account_info_is_moved(address: H160) -> bool {
		Self::is_moved(Map::AccountInfo, &[address.as_bytes()])
	}

	/// Whether the `NativeDepositOf` row of `holder` and `payer` is under its key after and not
	/// under its key before. Test/benchmark helper.
	pub fn native_deposit_is_moved(holder: &T::AccountId, payer: &T::AccountId) -> bool {
		Self::is_moved(Map::NativeDeposit, &[&holder.encode(), &payer.encode()])
	}

	/// The key before of `parts` under the prefix of `map`.
	fn key(map: Map, parts: &[&[u8]]) -> Vec<u8> {
		let mut key = map.prefix::<T>().to_vec();
		for part in parts {
			key.extend_from_slice(part);
		}
		key
	}

	/// Whether the row of `parts` under the prefix of `map` is under its key after and not under
	/// its key before.
	fn is_moved(map: Map, parts: &[&[u8]]) -> bool {
		let mut after = map.prefix::<T>().to_vec();
		for part in parts {
			after.extend_from_slice(&blake2_128(part));
			after.extend_from_slice(part);
		}
		unhashed::exists(&after) && !unhashed::exists(&Self::key(map, parts))
	}
}

#[cfg(test)]
mod tests;
