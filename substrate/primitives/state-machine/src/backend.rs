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

//! State machine backends. These manage the code and storage of contracts.

#[cfg(feature = "std")]
use crate::trie_backend::TrieBackend;
use crate::{
	trie_backend_essence::TrieBackendStorage, ChildStorageCollection, DeltaKeyOp,
	StorageCollection, StorageKey, StorageValue, UsageInfo,
};
use alloc::{collections::BTreeMap, vec::Vec};
use codec::Encode;
use core::marker::PhantomData;
use hash_db::Hasher;
use sp_core::storage::{ChildInfo, StateVersion, TrackedStorageKey};
#[cfg(feature = "std")]
use sp_core::traits::RuntimeCode;
use sp_trie::{
	DetachedTrieDBMut, InvalidSnapshot, LayoutV0, LayoutV1, MerkleValue, PrefixedMemoryDB,
	RandomState, TrieDBMutSnapshot,
};

/// A struct containing arguments for iterating over the storage.
#[derive(Default)]
#[non_exhaustive]
pub struct IterArgs<'a> {
	/// The prefix of the keys over which to iterate.
	pub prefix: Option<&'a [u8]>,

	/// The prefix from which to start the iteration from.
	///
	/// This is inclusive and the iteration will include the key which is specified here.
	pub start_at: Option<&'a [u8]>,

	/// If this is `true` then the iteration will *not* include
	/// the key specified in `start_at`, if there is such a key.
	pub start_at_exclusive: bool,

	/// The info of the child trie over which to iterate over.
	pub child_info: Option<ChildInfo>,

	/// Whether to stop iteration when a missing trie node is reached.
	///
	/// When a missing trie node is reached the iterator will:
	///   - return an error if this is set to `false` (default)
	///   - return `None` if this is set to `true`
	pub stop_on_incomplete_database: bool,
}

/// A trait for a raw storage iterator.
pub trait StorageIterator<H>
where
	H: Hasher,
{
	/// The state backend over which the iterator is iterating.
	type Backend;

	/// The error type.
	type Error;

	/// Fetches the next key from the storage.
	fn next_key(
		&mut self,
		backend: &Self::Backend,
	) -> Option<core::result::Result<StorageKey, Self::Error>>;

	/// Fetches the next key and value from the storage.
	fn next_pair(
		&mut self,
		backend: &Self::Backend,
	) -> Option<core::result::Result<(StorageKey, StorageValue), Self::Error>>;

	/// Returns whether the end of iteration was reached without an error.
	fn was_complete(&self) -> bool;
}

/// An iterator over storage keys and values.
pub struct PairsIter<'a, H, I>
where
	H: Hasher,
	I: StorageIterator<H>,
{
	backend: Option<&'a I::Backend>,
	raw_iter: I,
	_phantom: PhantomData<H>,
}

impl<'a, H, I> Iterator for PairsIter<'a, H, I>
where
	H: Hasher,
	I: StorageIterator<H>,
{
	type Item = Result<(Vec<u8>, Vec<u8>), <I as StorageIterator<H>>::Error>;
	fn next(&mut self) -> Option<Self::Item> {
		self.raw_iter.next_pair(self.backend.as_ref()?)
	}
}

impl<'a, H, I> Default for PairsIter<'a, H, I>
where
	H: Hasher,
	I: StorageIterator<H> + Default,
{
	fn default() -> Self {
		Self {
			backend: Default::default(),
			raw_iter: Default::default(),
			_phantom: Default::default(),
		}
	}
}

impl<'a, H, I> PairsIter<'a, H, I>
where
	H: Hasher,
	I: StorageIterator<H> + Default,
{
	#[cfg(feature = "std")]
	pub(crate) fn was_complete(&self) -> bool {
		self.raw_iter.was_complete()
	}
}

/// An iterator over storage keys.
pub struct KeysIter<'a, H, I>
where
	H: Hasher,
	I: StorageIterator<H>,
{
	backend: Option<&'a I::Backend>,
	raw_iter: I,
	_phantom: PhantomData<H>,
}

impl<'a, H, I> Iterator for KeysIter<'a, H, I>
where
	H: Hasher,
	I: StorageIterator<H>,
{
	type Item = Result<Vec<u8>, <I as StorageIterator<H>>::Error>;
	fn next(&mut self) -> Option<Self::Item> {
		self.raw_iter.next_key(self.backend.as_ref()?)
	}
}

impl<'a, H, I> Default for KeysIter<'a, H, I>
where
	H: Hasher,
	I: StorageIterator<H> + Default,
{
	fn default() -> Self {
		Self {
			backend: Default::default(),
			raw_iter: Default::default(),
			_phantom: Default::default(),
		}
	}
}

/// The transaction type used by [`Backend`].
///
/// This transaction contains all the changes that need to be applied to the backend to create the
/// state for a new block.
pub type BackendTransaction<H> = PrefixedMemoryDB<H>;

/// In-memory trie kept across PoV size estimation calls, so removals accumulate.
pub enum EstimationTrie<H: Hasher> {
	/// The trie of a chain with state version 0.
	V0(DetachedTrieDBMut<LayoutV0<H>>),
	/// The trie of a chain with state version 1.
	V1(DetachedTrieDBMut<LayoutV1<H>>),
}

/// A point an [`EstimationTrie`] can be rolled back to.
pub enum EstimationTrieSnapshot<H: Hasher> {
	/// A snapshot of an [`EstimationTrie::V0`].
	V0(TrieDBMutSnapshot<LayoutV0<H>>),
	/// A snapshot of an [`EstimationTrie::V1`].
	V1(TrieDBMutSnapshot<LayoutV1<H>>),
}

impl<H: Hasher> EstimationTrie<H> {
	/// The trie at `root` without in-memory nodes, in the layout of `state_version`.
	pub fn new(state_version: StateVersion, root: H::Out) -> Self {
		match state_version {
			StateVersion::V0 => Self::V0(DetachedTrieDBMut::new(root)),
			StateVersion::V1 => Self::V1(DetachedTrieDBMut::new(root)),
		}
	}

	/// Take a snapshot to roll back to, see [`DetachedTrieDBMut::snapshot`].
	pub fn snapshot(&mut self) -> EstimationTrieSnapshot<H> {
		match self {
			Self::V0(trie) => EstimationTrieSnapshot::V0(trie.snapshot()),
			Self::V1(trie) => EstimationTrieSnapshot::V1(trie.snapshot()),
		}
	}

	/// Roll back to `snapshot`, see [`DetachedTrieDBMut::rollback_to`].
	///
	/// Panics if the snapshot was taken from a trie with a different layout.
	pub fn rollback_to(
		&mut self,
		snapshot: &EstimationTrieSnapshot<H>,
	) -> Result<(), InvalidSnapshot> {
		match (self, snapshot) {
			(Self::V0(trie), EstimationTrieSnapshot::V0(snapshot)) => trie.rollback_to(snapshot),
			(Self::V1(trie), EstimationTrieSnapshot::V1(snapshot)) => trie.rollback_to(snapshot),
			_ => unreachable!(
				"a snapshot is taken from the trie it is rolled back to, and a trie keeps its \
				 layout for its whole life; qed"
			),
		}
	}

	/// Discard `snapshot` and every later one, see [`DetachedTrieDBMut::discard_from`].
	///
	/// Panics if the snapshot was taken from a trie with a different layout.
	pub fn discard_from(
		&mut self,
		snapshot: &EstimationTrieSnapshot<H>,
	) -> Result<(), InvalidSnapshot> {
		match (self, snapshot) {
			(Self::V0(trie), EstimationTrieSnapshot::V0(snapshot)) => trie.discard_from(snapshot),
			(Self::V1(trie), EstimationTrieSnapshot::V1(snapshot)) => trie.discard_from(snapshot),
			_ => unreachable!(
				"a snapshot is taken from the trie it is discarded from, and a trie keeps its \
				 layout for its whole life; qed"
			),
		}
	}
}

/// A state backend is used to read state data and can have changes committed
/// to it.
///
/// The clone operation (if implemented) should be cheap.
pub trait Backend<H: Hasher>: core::fmt::Debug {
	/// An error type when fetching data is not possible.
	type Error: super::Error;

	/// Type of trie backend storage.
	type TrieBackendStorage: TrieBackendStorage<H>;

	/// Type of the raw storage iterator.
	type RawIter: StorageIterator<H, Backend = Self, Error = Self::Error>;

	/// Get keyed storage or None if there is nothing associated.
	fn storage(&self, key: &[u8]) -> Result<Option<StorageValue>, Self::Error>;

	/// Get keyed storage value hash or None if there is nothing associated.
	fn storage_hash(&self, key: &[u8]) -> Result<Option<H::Out>, Self::Error>;

	/// Get the merkle value or None if there is nothing associated.
	fn closest_merkle_value(&self, key: &[u8]) -> Result<Option<MerkleValue<H::Out>>, Self::Error>;

	/// Get the child merkle value or None if there is nothing associated.
	fn child_closest_merkle_value(
		&self,
		child_info: &ChildInfo,
		key: &[u8],
	) -> Result<Option<MerkleValue<H::Out>>, Self::Error>;

	/// Get child keyed child storage or None if there is nothing associated.
	fn child_storage(
		&self,
		child_info: &ChildInfo,
		key: &[u8],
	) -> Result<Option<StorageValue>, Self::Error>;

	/// Get child keyed storage value hash or None if there is nothing associated.
	fn child_storage_hash(
		&self,
		child_info: &ChildInfo,
		key: &[u8],
	) -> Result<Option<H::Out>, Self::Error>;

	/// true if a key exists in storage.
	fn exists_storage(&self, key: &[u8]) -> Result<bool, Self::Error> {
		Ok(self.storage_hash(key)?.is_some())
	}

	/// true if a key exists in child storage.
	fn exists_child_storage(
		&self,
		child_info: &ChildInfo,
		key: &[u8],
	) -> Result<bool, Self::Error> {
		Ok(self.child_storage_hash(child_info, key)?.is_some())
	}

	/// Return the next key in storage in lexicographic order or `None` if there is no value.
	fn next_storage_key(&self, key: &[u8]) -> Result<Option<StorageKey>, Self::Error>;

	/// Return the next key in child storage in lexicographic order or `None` if there is no value.
	fn next_child_storage_key(
		&self,
		child_info: &ChildInfo,
		key: &[u8],
	) -> Result<Option<StorageKey>, Self::Error>;

	/// Calculate the storage root, with given delta over what is already stored in
	/// the backend, and produce a "transaction" that can be used to commit.
	/// Does not include child storage updates.
	fn storage_root<'a>(
		&self,
		delta: impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)>,
		state_version: StateVersion,
	) -> (H::Out, BackendTransaction<H>)
	where
		H::Out: Ord;

	/// Calculate the child storage root, with given delta over what is already stored in
	/// the backend, and produce a "transaction" that can be used to commit. The second argument
	/// is true if child storage root equals default storage root.
	fn child_storage_root<'a>(
		&self,
		child_info: &ChildInfo,
		delta: impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)>,
		state_version: StateVersion,
	) -> (H::Out, bool, BackendTransaction<H>)
	where
		H::Out: Ord;

	/// Updates the recorder's proof size by recording trie nodes for a given delta.
	///
	/// Does not include child storage updates. The `estimation_trie` carries the removals of
	/// earlier calls, see [`EstimationTrie`].
	fn record_proof_for_dirty_keys<'a>(
		&self,
		delta: impl Iterator<Item = (&'a [u8], DeltaKeyOp)>,
		estimation_trie: &mut Option<EstimationTrie<H>>,
		state_version: StateVersion,
	) where
		H::Out: Ord;

	/// Updates the recorder's proof size by recording child trie nodes for a given delta.
	fn record_proof_for_child_dirty_keys<'a>(
		&self,
		child_info: &ChildInfo,
		delta: impl Iterator<Item = (&'a [u8], DeltaKeyOp)>,
		estimation_trie: &mut Option<EstimationTrie<H>>,
		state_version: StateVersion,
	) where
		H::Out: Ord;

	/// Returns a lifetimeless raw storage iterator.
	fn raw_iter(&self, args: IterArgs) -> Result<Self::RawIter, Self::Error>;

	/// Get an iterator over key/value pairs.
	fn pairs<'a>(&'a self, args: IterArgs) -> Result<PairsIter<'a, H, Self::RawIter>, Self::Error> {
		Ok(PairsIter {
			backend: Some(self),
			raw_iter: self.raw_iter(args)?,
			_phantom: Default::default(),
		})
	}

	/// Get an iterator over keys.
	fn keys<'a>(&'a self, args: IterArgs) -> Result<KeysIter<'a, H, Self::RawIter>, Self::Error> {
		Ok(KeysIter {
			backend: Some(self),
			raw_iter: self.raw_iter(args)?,
			_phantom: Default::default(),
		})
	}

	/// Calculate the storage root, with given delta over what is already stored
	/// in the backend, and produce a "transaction" that can be used to commit.
	/// Does include child storage updates.
	fn full_storage_root<'a>(
		&self,
		delta: impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)>,
		child_deltas: impl Iterator<
			Item = (&'a ChildInfo, impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)>),
		>,
		state_version: StateVersion,
	) -> (H::Out, BackendTransaction<H>)
	where
		H::Out: Ord + Encode,
	{
		let (root, txs, _) =
			self.full_storage_root_with_child_roots(delta, child_deltas, state_version);
		(root, txs)
	}

	/// Like [`Self::full_storage_root`], but also returns the root of every child trie in
	/// `child_deltas`, keyed by its storage key.
	fn full_storage_root_with_child_roots<'a>(
		&self,
		delta: impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)>,
		child_deltas: impl Iterator<
			Item = (&'a ChildInfo, impl Iterator<Item = (&'a [u8], Option<&'a [u8]>)>),
		>,
		state_version: StateVersion,
	) -> (H::Out, BackendTransaction<H>, BTreeMap<StorageKey, H::Out>)
	where
		H::Out: Ord + Encode,
	{
		let mut txs = BackendTransaction::with_hasher(RandomState::default());
		let mut child_roots: Vec<_> = Default::default();
		let mut child_roots_by_storage_key = BTreeMap::new();
		// child first
		for (child_info, child_delta) in child_deltas {
			let (child_root, empty, child_txs) =
				self.child_storage_root(child_info, child_delta, state_version);
			let prefixed_storage_key = child_info.prefixed_storage_key();
			txs.consolidate(child_txs);
			if empty {
				child_roots.push((prefixed_storage_key.into_inner(), None));
			} else {
				child_roots.push((prefixed_storage_key.into_inner(), Some(child_root.encode())));
			}
			child_roots_by_storage_key.insert(child_info.storage_key().to_vec(), child_root);
		}
		let (root, parent_txs) = self.storage_root(
			delta
				.map(|(k, v)| (k, v.as_ref().map(|v| &v[..])))
				.chain(child_roots.iter().map(|(k, v)| (&k[..], v.as_ref().map(|v| &v[..])))),
			state_version,
		);
		txs.consolidate(parent_txs);

		(root, txs, child_roots_by_storage_key)
	}

	/// Register stats from overlay of state machine.
	///
	/// By default nothing is registered.
	fn register_overlay_stats(&self, _stats: &crate::stats::StateMachineStats);

	/// Query backend usage statistics (i/o, memory)
	///
	/// Not all implementations are expected to be able to do this. In the
	/// case when they don't, empty statistics is returned.
	fn usage_info(&self) -> UsageInfo;

	/// Wipe the state database.
	fn wipe(&self) -> Result<(), Self::Error> {
		unimplemented!()
	}

	/// Commit given transaction to storage.
	fn commit(
		&self,
		_: H::Out,
		_: BackendTransaction<H>,
		_: StorageCollection,
		_: ChildStorageCollection,
	) -> Result<(), Self::Error> {
		unimplemented!()
	}

	/// Get the read/write count of the db
	fn read_write_count(&self) -> (u32, u32, u32, u32) {
		unimplemented!()
	}

	/// Get the read/write count of the db
	fn reset_read_write_count(&self) {
		unimplemented!()
	}

	/// Get the whitelist for tracking db reads/writes
	fn get_whitelist(&self) -> Vec<TrackedStorageKey> {
		Default::default()
	}

	/// Update the whitelist for tracking db reads/writes
	fn set_whitelist(&self, _: Vec<TrackedStorageKey>) {}

	/// Estimate proof size
	fn proof_size(&self) -> Option<u32> {
		unimplemented!()
	}

	/// Extend storage info for benchmarking db
	fn get_read_and_written_keys(&self) -> Vec<(Vec<u8>, u32, u32, bool)> {
		unimplemented!()
	}
}

/// Something that can be converted into a [`TrieBackend`].
#[cfg(feature = "std")]
pub trait AsTrieBackend<H: Hasher, C = sp_trie::cache::LocalTrieCache<H>> {
	/// Type of trie backend storage.
	type TrieBackendStorage: TrieBackendStorage<H>;

	/// Return the type as [`TrieBackend`].
	fn as_trie_backend(&self) -> &TrieBackend<Self::TrieBackendStorage, H, C>;
}

/// Whether to take `:pending_code` into account
/// when fetching the runtime code.
///
/// We want to use `:pending_code` in block production and import
/// but avoid using it in runtime api calls.
#[cfg(feature = "std")]
pub enum TryPendingCode {
	/// Used by runtime api calls.
	No,
	/// Used by block import and block production.
	Yes,
}

#[cfg(feature = "std")]
impl From<sp_core::traits::CallContext> for TryPendingCode {
	fn from(context: sp_core::traits::CallContext) -> Self {
		match context {
			sp_core::traits::CallContext::Onchain { .. } => TryPendingCode::Yes,
			sp_core::traits::CallContext::Offchain => TryPendingCode::No,
		}
	}
}

/// Wrapper to create a [`RuntimeCode`] from a type that implements [`Backend`].
#[cfg(feature = "std")]
pub struct BackendRuntimeCode<'a, B, H> {
	backend: &'a B,
	try_pending_code: TryPendingCode,
	_marker: PhantomData<H>,
}

#[cfg(feature = "std")]
impl<'a, B: Backend<H>, H: Hasher> sp_core::traits::FetchRuntimeCode
	for BackendRuntimeCode<'a, B, H>
{
	fn fetch_runtime_code(&self) -> Option<std::borrow::Cow<'_, [u8]>> {
		if matches!(self.try_pending_code, TryPendingCode::Yes) {
			let pending_code = self
				.backend
				.storage(sp_core::storage::well_known_keys::PENDING_CODE)
				.ok()
				.flatten()
				.map(Into::into);

			if pending_code.is_some() {
				return pending_code;
			}
		}
		self.backend
			.storage(sp_core::storage::well_known_keys::CODE)
			.ok()
			.flatten()
			.map(Into::into)
	}
}

#[cfg(feature = "std")]
impl<'a, B: Backend<H>, H: Hasher> BackendRuntimeCode<'a, B, H>
where
	H::Out: Encode,
{
	/// Create a new instance.
	pub fn new(backend: &'a B, try_pending_code: TryPendingCode) -> Self {
		Self { backend, try_pending_code, _marker: PhantomData }
	}

	/// Return [`RuntimeCode`] build from the wrapped `backend`.
	///
	/// This method takes `:pending_code` into account.
	pub fn runtime_code(&self) -> Result<RuntimeCode<'_>, &'static str> {
		let maybe_pending_code_hash = match self.try_pending_code {
			TryPendingCode::No => None,
			TryPendingCode::Yes => self
				.backend
				.storage_hash(sp_core::storage::well_known_keys::PENDING_CODE)
				.ok()
				.flatten(),
		};
		let hash = if let Some(pending_code_hash) = maybe_pending_code_hash {
			pending_code_hash.encode()
		} else {
			self.backend
				.storage_hash(sp_core::storage::well_known_keys::CODE)
				.ok()
				.flatten()
				.ok_or("`:code` hash not found")?
				.encode()
		};
		let heap_pages = self
			.backend
			.storage(sp_core::storage::well_known_keys::HEAP_PAGES)
			.ok()
			.flatten()
			.and_then(|d| codec::Decode::decode(&mut &d[..]).ok());

		Ok(RuntimeCode { code_fetcher: self, hash, heap_pages })
	}
}
