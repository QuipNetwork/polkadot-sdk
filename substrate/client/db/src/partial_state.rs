// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! The database side of a state sync.
//!
//! The trie nodes of a block's state go into `STATE` chunk by chunk before the block is imported,
//! and `STATE_META` records enough for a restart to resume the download or to finish an
//! interrupted discard.

use crate::{
	columns, stats::StateUsageStats, utils::Meta, BlockImportOperation, DbHash, StorageDb,
};
use codec::{Decode, Encode};
use hash_db::EMPTY_PREFIX;
use log::{info, warn};
use parking_lot::{Mutex, MutexGuard, RwLock};
use sc_client_api::partial_state::{
	PartialStateStore, PartialStateTarget, ResumablePartialState, StateSyncChunkFor,
};
use sp_blockchain::{Error as ClientError, Result as ClientResult};
use sp_core::storage::{ChildInfo, ChildType, PrefixedStorageKey};
use sp_database::Transaction;
use sp_runtime::traits::{Block as BlockT, HashingFor, Header as HeaderT, NumberFor};
use sp_state_machine::{Backend as StateBackend, IterArgs};
use sp_trie::state_sync::{chunk_nodes, TrieNodeInfo};
use std::sync::Arc;

/// Keys in `STATE_META` that track a state sync in progress. `DbPartialState` writes them.
pub(crate) mod state_sync_keys {
	/// The block whose state we are syncing, a SCALE encoded `PartialStateTarget`.
	pub const TARGET: &[u8] = b"state_sync_target";
	/// Where the download continues: the cursor the last written chunk ended at, SCALE encoded.
	pub const CURSOR: &[u8] = b"state_sync_cursor";
	/// Set with the final chunk. The value is empty, only the presence of the key counts. Every
	/// node is in and only the block import is left, so a restart does not download the last
	/// range again.
	pub const DOWNLOADED: &[u8] = b"state_sync_downloaded";
	/// The state root of an attempt we are removing from `STATE`, SCALE encoded. A start that finds
	/// it finishes the removal. It replaces `TARGET`, the two are never found together.
	pub const DISCARDING: &[u8] = b"state_sync_discarding";
}

/// How many node removals go into one commit while discarding an attempt.
/// About 4 MiB of keys, well under parity-db's commit queue.
const DISCARD_BATCH: usize = 100_000;

/// One step of the walk that removes an attempt's nodes, see `DbPartialState::remove_nodes`.
enum DiscardStep<H: hash_db::Hasher> {
	/// Look the node up and, if present, queue its removal after its children.
	Visit(TrieNodeInfo<H>),
	/// Remove the node stored under this key.
	Remove(Vec<u8>),
}

/// Where the state sync that `STATE_META` records stands, mirrored in memory under the mutex of
/// [`DbPartialState`]. It changes right after the commit that changes the keys, and `load` reads
/// it at start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PartialStateStatus<Hash> {
	/// Neither key is set: no state sync is recorded.
	Inactive,
	/// `TARGET` is set: chunks of this block are accepted.
	Syncing { hash: Hash, state_root: Hash },
	/// `DISCARDING` is set: the attempt was abandoned, or a discard failed after its first commit.
	Discarding { state_root: Hash },
}

/// How far the recorded attempt got, read from `STATE_META`.
struct PartialStateProgress {
	/// Where the next range starts. Empty before the first chunk.
	cursor: Vec<Vec<u8>>,
	/// The final chunk is written, only the block import is left.
	complete: bool,
}

/// Decodes the `TARGET` record.
fn decode_partial_state_target<Block: BlockT>(
	raw: &[u8],
) -> ClientResult<PartialStateTarget<Block>> {
	PartialStateTarget::<Block>::decode(&mut &raw[..]).map_err(|e| {
		ClientError::Backend(format!(
			"The record of a state sync in progress does not decode ({e}): the database was \
			 written by another version. Delete it and sync again."
		))
	})
}

/// Decodes the `DISCARDING` marker.
fn decode_partial_state_marker<Block: BlockT>(raw: &[u8]) -> ClientResult<Block::Hash> {
	Block::Hash::decode(&mut &raw[..]).map_err(|e| {
		ClientError::Backend(format!(
			"The marker of an interrupted state sync discard does not decode ({e}): the database \
			 was written by another version. Delete it and sync again."
		))
	})
}

/// Removes the target, the cursor and the downloaded marker of an attempt.
fn remove_partial_state_records(transaction: &mut Transaction<DbHash>) {
	transaction.remove(columns::STATE_META, state_sync_keys::TARGET);
	transaction.remove(columns::STATE_META, state_sync_keys::CURSOR);
	transaction.remove(columns::STATE_META, state_sync_keys::DOWNLOADED);
}

/// The state sync in progress on the database, if any: its records in `STATE_META`, its status
/// in memory, and the operations that write and remove its nodes in `STATE`.
///
/// One mutex guards the status. Every operation here holds it across its commits, and
/// `Backend::try_commit_operation` holds it, through [`DbPartialState::maybe_lock`], for a whole
/// block commit as long as no finalized block has state. So a chunk write, a discard and the
/// commit of the target block never interleave, and that commit removes the records in the
/// block's own transaction ([`DbPartialState::complete`]) and clears the status in one go.
///
/// An attempt that does not complete stays on disk and can be resumed or discarded.
///
/// `abandon` removes only the records, immediately, and writes the discard
/// marker in their place, so the attempt can no longer be resumed. Its nodes are removed later:
/// by the next `begin`, by a block that commits its state by other means, or at the next start.
pub(crate) struct DbPartialState<Block: BlockT> {
	/// The backend's storage, which the trie backend reads nodes from.
	storage: Arc<StorageDb<Block>>,
	/// The backend's blockchain metadata, which says whether block state exists.
	meta: Arc<RwLock<Meta<NumberFor<Block>, Block::Hash>>>,
	/// The backend's write statistics.
	state_usage: Arc<StateUsageStats>,
	status: Mutex<PartialStateStatus<Block::Hash>>,
}

impl<Block: BlockT> DbPartialState<Block> {
	pub(crate) fn new(
		storage: Arc<StorageDb<Block>>,
		meta: Arc<RwLock<Meta<NumberFor<Block>, Block::Hash>>>,
		state_usage: Arc<StateUsageStats>,
	) -> Self {
		Self { storage, meta, state_usage, status: Mutex::new(PartialStateStatus::Inactive) }
	}

	/// Locks the status for a whole block commit, but only while a state sync may be in progress.
	///
	/// Once a finalized block has state, `begin` refuses, so nothing is recorded, nothing is
	/// locked and `None` comes back. Under the lock, a state commit other than the target's own
	/// import discards a recorded attempt first.
	pub(crate) fn maybe_lock(
		&self,
		operation: &BlockImportOperation<Block>,
	) -> ClientResult<Option<MutexGuard<'_, PartialStateStatus<Block::Hash>>>> {
		// With finalized block state no sync is in progress, nor can one begin: nothing to lock.
		if self.meta.read().finalized_state.is_some() {
			return Ok(None);
		}
		let mut status = self.status.lock();
		let recorded = *status != PartialStateStatus::Inactive;
		if operation.commit_state && !operation.synced_state && recorded {
			self.discard(&mut status)?;
		}
		Ok(Some(status))
	}

	/// Removes the sync's records in the target block's own transaction.
	///
	/// Called from the commit of the target block, with the guard `maybe_lock` gave. The caller
	/// clears the status once the commit is through. Refused unless `hash` is the recorded
	/// target: a synced state never lands on the wrong attempt, a discarded one, or none at all.
	pub(crate) fn complete(
		&self,
		status: &Option<MutexGuard<'_, PartialStateStatus<Block::Hash>>>,
		hash: Block::Hash,
		transaction: &mut Transaction<DbHash>,
	) -> ClientResult<()> {
		match status.as_deref() {
			Some(PartialStateStatus::Syncing { hash: target, .. }) if *target == hash => {
				remove_partial_state_records(transaction);
				Ok(())
			},
			Some(PartialStateStatus::Syncing { hash: target, .. }) => {
				Err(ClientError::Backend(format!(
					"Block {hash:?} imports with a synced state while the recorded state sync \
					 targets {target:?}"
				)))
			},
			Some(PartialStateStatus::Discarding { .. }) => Err(ClientError::Backend(format!(
				"Block {hash:?} imports with a synced state while the recorded state sync is \
				 being discarded"
			))),
			// Never happens: the mark presumes a completeness check, which needs the record.
			Some(PartialStateStatus::Inactive) | None => Err(ClientError::Backend(format!(
				"Block {hash:?} imports with a synced state while no state sync is recorded"
			))),
		}
	}

	/// Picks up a state sync left by the previous run. If a discard was interrupted, the marker
	/// is there instead of the target, and the removal is finished now. A record that does not
	/// decode was written by another version, and the database is refused.
	pub(crate) fn load(&self) -> ClientResult<()> {
		let mut status = self.status.lock();
		match (
			self.storage.db.get(columns::STATE_META, state_sync_keys::DISCARDING),
			self.storage.db.get(columns::STATE_META, state_sync_keys::TARGET),
		) {
			(Some(_), Some(_)) => {
				return Err(ClientError::Backend(
					"The database records a state sync in progress and the discard of one at \
					 once, which never happens: it was written by another version. Delete it \
					 and sync again."
						.into(),
				))
			},
			(Some(raw), None) => {
				let state_root = decode_partial_state_marker::<Block>(&raw)?;
				*status = PartialStateStatus::Discarding { state_root };
				self.discard(&mut status)?;
			},
			(None, Some(raw)) => {
				let target = decode_partial_state_target::<Block>(&raw)?;
				*status = PartialStateStatus::Syncing {
					hash: target.header.hash(),
					state_root: *target.header.state_root(),
				};
			},
			(None, None) => {},
		}
		Ok(())
	}

	/// True once any block state was committed. From then on `STATE` is shared with real block
	/// state, so a state sync can neither start nor be discarded.
	fn holds_block_state(&self) -> bool {
		self.meta.read().finalized_state.is_some() || !self.storage.state_db.is_empty()
	}

	/// Reads the cursor and the downloaded marker of the recorded attempt.
	fn progress(&self) -> ClientResult<PartialStateProgress> {
		let cursor = match self.storage.db.get(columns::STATE_META, state_sync_keys::CURSOR) {
			Some(raw) => Vec::<Vec<u8>>::decode(&mut &raw[..]).map_err(|e| {
				ClientError::Backend(format!(
					"The cursor of a state sync in progress does not decode ({e}): the database \
					 was written by another version. Delete it and sync again."
				))
			})?,
			None => Vec::new(),
		};
		let complete =
			self.storage.db.get(columns::STATE_META, state_sync_keys::DOWNLOADED).is_some();
		Ok(PartialStateProgress { cursor, complete })
	}

	/// Fails unless `state_root` is the recorded target's. The caller holds the mutex.
	fn ensure_syncing(
		status: &PartialStateStatus<Block::Hash>,
		state_root: Block::Hash,
	) -> ClientResult<()> {
		match *status {
			PartialStateStatus::Syncing { state_root: recorded_root, .. }
				if recorded_root == state_root =>
			{
				Ok(())
			},
			PartialStateStatus::Syncing { hash, state_root: recorded_root } => {
				Err(ClientError::Backend(format!(
					"State root {state_root:?} is not the recorded state sync target's: \
					 {hash:?} has state root {recorded_root:?}"
				)))
			},
			PartialStateStatus::Discarding { .. } => Err(ClientError::Backend(format!(
				"State root {state_root:?} is not the recorded state sync target's: the recorded \
				 attempt is being discarded"
			))),
			PartialStateStatus::Inactive => Err(ClientError::Backend(format!(
				"State root {state_root:?} is not the recorded state sync target's: none is \
				 recorded"
			))),
		}
	}

	/// The first commit of a discard: swaps the records for the state root under `DISCARDING`.
	/// From here on the attempt is not resumable. If we crash or fail after this point, the next
	/// start or the next discard removes the nodes from the marker. The caller holds the mutex.
	fn mark_discarding(
		&self,
		status: &mut PartialStateStatus<Block::Hash>,
		state_root: Block::Hash,
	) -> ClientResult<()> {
		let mut transaction = Transaction::new();
		remove_partial_state_records(&mut transaction);
		transaction.set_from_vec(
			columns::STATE_META,
			state_sync_keys::DISCARDING,
			state_root.encode(),
		);
		self.storage.db.commit(transaction)?;
		*status = PartialStateStatus::Discarding { state_root };
		Ok(())
	}

	/// Removes the recorded attempt and its nodes from `STATE`. The caller holds the mutex and
	/// passes its guard. On return the status matches the database again: `Inactive` when
	/// everything is gone, `Discarding` when a commit failed after the marker was written.
	pub(crate) fn discard(&self, status: &mut PartialStateStatus<Block::Hash>) -> ClientResult<()> {
		let state_root = match *status {
			PartialStateStatus::Inactive => {
				return Err(ClientError::Backend(
					"Cannot discard the partial state: no state sync is recorded".into(),
				))
			},
			PartialStateStatus::Syncing { state_root, .. } |
			PartialStateStatus::Discarding { state_root } => state_root,
		};
		// The walk below removes every node it reaches, so `STATE` must hold nothing but the
		// attempt. That is always the case here, this is a sanity check.
		if self.holds_block_state() {
			return Err(ClientError::Backend(
				"Cannot discard the partial state: the database holds block state next to the \
				 record of a state sync in progress, which never happens. Delete the database and \
				 sync again."
					.into(),
			));
		}
		// The removal takes several commits, so a marker brackets it. If the attempt was abandoned,
		// or an earlier discard failed after writing the marker, it is there and we start from it.
		if matches!(*status, PartialStateStatus::Syncing { .. }) {
			self.mark_discarding(status, state_root)?;
		}

		let start = std::time::Instant::now();
		let removed = self.remove_nodes(state_root)?;
		*status = PartialStateStatus::Inactive;
		if let Err(e) = self.storage.db.optimize_db_col(columns::STATE) {
			warn!(target: "db", "Failed to optimize the database after discarding partial state: {e:?}");
		}
		info!(
			target: "db",
			"Discarded the partial state of state root {state_root:?}: {removed} nodes in {:?}",
			start.elapsed()
		);
		Ok(())
	}

	/// Removes every node of the trie under `state_root` from `STATE`.
	///
	/// Walks the trie through what `STATE` holds and removes the nodes it finds, children first,
	/// in commits of `DISCARD_BATCH` removals. The last commit also drops the `DISCARDING`
	/// marker. Returns how many nodes went.
	///
	/// The walk is a work-around for parity-db, which cannot clear a column of an open database.
	/// It goes away with the parity-db update, see
	/// <https://github.com/paritytech/polkadot-sdk/issues/13946>.
	fn remove_nodes(&self, state_root: Block::Hash) -> ClientResult<u64> {
		let walk_err = |e: sp_trie::state_sync::Error| {
			ClientError::Backend(format!(
				"Cannot discard the partial state of state root {state_root:?}: {e}"
			))
		};
		let root_key = self.storage.state_key(&state_root, EMPTY_PREFIX).into_owned();
		let mut stack: Vec<DiscardStep<HashingFor<Block>>> =
			vec![DiscardStep::Visit(TrieNodeInfo::root(state_root))];
		let mut transaction = Transaction::new();
		let (mut removed, mut pending) = (0u64, 0usize);
		while let Some(step) = stack.pop() {
			match step {
				DiscardStep::Visit(info) => {
					let prefix = info.db_prefix().map_err(walk_err)?;
					let key = self.storage.state_key(&info.hash, prefix.as_prefix()).into_owned();
					// A missing node was never downloaded, or an interrupted walk already removed
					// it. Children go before parents, so an earlier walk left nothing we need here.
					if let Some(encoded) = self.storage.db.get(columns::STATE, &key) {
						// Queue the removal before the children, so it pops after them. This
						// makes the root the last node removed, which the wait below relies on.
						stack.push(DiscardStep::Remove(key));
						let (_, children) = info.expand(&encoded).map_err(walk_err)?;
						stack.extend(children.into_iter().map(DiscardStep::Visit));
					}
				},
				DiscardStep::Remove(key) => {
					// On a database that counts references, a node at two trie positions holds two
					// references, one per write. The walk reaches both positions and so
					// dereferences it twice.
					transaction.remove(columns::STATE, &key);
					removed += 1;
					pending += 1;
					if pending == DISCARD_BATCH {
						let batch = std::mem::replace(&mut transaction, Transaction::new());
						self.storage.db.commit(batch)?;
						pending = 0;
					}
				},
			}
		}
		// The marker goes with the last batch. Once it is gone, the removal is complete.
		transaction.remove(columns::STATE_META, state_sync_keys::DISCARDING);
		self.storage.db.commit(transaction)?;

		// The next attempt must not see nodes of this one. So wait until the removal lands.
		//
		// On parity-db, `commit` returns before anything is written: a worker thread writes the
		// transactions later, in order, and until it has, a removal from a reference-counted
		// column such as `STATE` still reads as present. On rocksdb, `commit` writes before
		// returning, so the first read below misses and the loop ends at once.
		//
		// Polling the root is enough: it is the last node removed, and commits are written in
		// order, so once the root reads as gone, everything removed before it is gone too.
		//
		// This wait is a work-around for parity-db having no way to wait for queued commits. It
		// goes away with the parity-db update, see
		// https://github.com/paritytech/polkadot-sdk/issues/13946.
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
		while self.storage.db.get(columns::STATE, &root_key).is_some() {
			if std::time::Instant::now() > deadline {
				warn!(
					target: "db",
					"The root of the discarded partial state still reads as present after 30 s"
				);
				break;
			}
			std::thread::sleep(std::time::Duration::from_millis(1));
		}
		Ok(removed)
	}

	/// Reads every key and value of the state at `state_root`, child tries included, from what
	/// `STATE` holds. Fails on the first missing node.
	fn check_trie_complete(&self, state_root: Block::Hash) -> ClientResult<()> {
		let state = crate::DbStateBuilder::new(self.storage.clone(), state_root).build();
		// Pairs, not keys: under state version 1 a large value is a node of its own, which only a
		// value read fetches.
		for kv in state.pairs(IterArgs::default()).map_err(ClientError::Storage)? {
			let (key, _value) = kv.map_err(ClientError::Storage)?;
			let child_info = match ChildType::from_prefixed_key(PrefixedStorageKey::new_ref(&key)) {
				Some((ChildType::ParentKeyId, key)) => ChildInfo::new_default(key),
				None => continue,
			};
			let mut iter_args = IterArgs::default();
			iter_args.child_info = Some(child_info);
			for kv in state.pairs(iter_args).map_err(ClientError::Storage)? {
				let _ = kv.map_err(ClientError::Storage)?;
			}
		}
		Ok(())
	}
}

impl<Block: BlockT> PartialStateStore<Block> for DbPartialState<Block> {
	fn begin(&self, target: PartialStateTarget<Block>) -> ClientResult<()> {
		let hash = target.header.hash();
		let mut status = self.status.lock();
		if self.holds_block_state() {
			return Err(ClientError::Backend(format!(
				"Cannot begin the state sync of {hash:?}: the database holds block state, and a \
				 state sync only ever runs on one that holds none. Start with `--sync full`, or \
				 delete the database to sync its state again."
			)));
		}
		if *status != PartialStateStatus::Inactive {
			// A new target replaces an attempt that never completed. Its nodes go first, while
			// `STATE` holds nothing else.
			self.discard(&mut status)?;
		}
		let mut transaction = Transaction::new();
		transaction.set_from_vec(columns::STATE_META, state_sync_keys::TARGET, target.encode());
		transaction.remove(columns::STATE_META, state_sync_keys::CURSOR);
		transaction.remove(columns::STATE_META, state_sync_keys::DOWNLOADED);
		self.storage.db.commit(transaction)?;
		*status = PartialStateStatus::Syncing { hash, state_root: *target.header.state_root() };
		Ok(())
	}

	fn import(&self, chunk: &StateSyncChunkFor<Block>) -> ClientResult<()> {
		let block_hash = chunk.block_hash;
		let refused = |what: String| {
			sp_blockchain::Error::Storage(format!("state chunk of {block_hash:?} {what}"))
		};
		// Held across the commit, so no discard can run in between.
		let status = self.status.lock();
		let state_root = match *status {
			PartialStateStatus::Syncing { hash, state_root } if hash == block_hash => state_root,
			PartialStateStatus::Syncing { hash, .. } => {
				return Err(refused(format!(
					"does not belong to the recorded state sync target {hash:?}"
				)))
			},
			PartialStateStatus::Discarding { .. } => {
				return Err(refused(
					"arrives while the recorded state sync is being discarded".into(),
				))
			},
			PartialStateStatus::Inactive => {
				return Err(refused("arrives while no state sync is recorded".into()))
			},
		};
		if chunk.state_root != state_root {
			return Err(refused(format!(
				"is for state root {:?} while the recorded target's is {state_root:?}",
				chunk.state_root
			)));
		}
		// We only accept the next range in order. Writing a position twice would raise its
		// reference count for good on a database that counts references, and a range written
		// over a hole could never complete.
		let progress = self.progress()?;
		if progress.complete {
			return Err(refused("arrives after the final chunk: the download is complete".into()));
		}
		if progress.cursor != chunk.start {
			return Err(refused(format!(
				"starts at {:?} while the recorded cursor is {:?}",
				chunk.start, progress.cursor
			)));
		}
		// The end becomes the cursor, so it must come after the start, or the next chunks would
		// write positions a second time.
		//
		// A child trie is stored under a top key, whose value is the child's root. The download
		// reads top keys in order, and when it meets a child's top key it reads that child's keys
		// right after it, then carries on in the top trie. So a cursor at the child's top key
		// alone stands after every cursor inside that child. With top keys `A`, `K`, `Z` and a
		// child trie under `K`:
		//
		// [A]  <  [K, c1]  <  [K, c2]  <  [K, c3]  <  [K]  <  [Z]
		//
		// In `order`, `past_child_trie` is what puts `[K, c3]` before `[K]`.
		if let Some(end) = &chunk.end {
			let start = &chunk.start;
			let order = |cursor: &[Vec<u8>]| {
				let (top_key, child_key) = (cursor.first().cloned(), cursor.get(1).cloned());
				let past_child_trie = child_key.is_none();
				(top_key, past_child_trie, child_key)
			};
			if order(end) <= order(start) {
				return Err(refused(format!("ends at {end:?}, not after its start {start:?}")));
			}
		}
		// The nodes go straight into `STATE`, bypassing state-db. They belong to no block until
		// the target block is imported with the state complete. They are keyed exactly as
		// `StorageDb::get` looks nodes up, so reads find them.
		let nodes = chunk_nodes(chunk, |hash, prefix| {
			self.storage.db.get(columns::STATE, &self.storage.state_key(hash, prefix))
		})
		.map_err(|e| {
			sp_blockchain::Error::Storage(format!(
				"state chunk of {block_hash:?} does not decode: {e}"
			))
		})?;

		let mut transaction = Transaction::new();
		let (mut ops, mut bytes) = (0u64, 0u64);
		for node in nodes {
			let key = self.storage.state_key(&node.hash, node.prefix.as_prefix());
			ops += 1;
			bytes += (key.len() + node.encoded.len()) as u64;
			transaction.set_from_vec(columns::STATE, &key, node.encoded);
		}
		// The cursor is committed together with the nodes, so after a restart the download
		// continues exactly where the last committed chunk ended. The final chunk has no end and
		// sets the downloaded marker instead, so its range is not fetched again.
		match &chunk.end {
			Some(end) => {
				transaction.set_from_vec(columns::STATE_META, state_sync_keys::CURSOR, end.encode())
			},
			None => transaction.set(columns::STATE_META, state_sync_keys::DOWNLOADED, &[]),
		}
		self.storage.db.commit(transaction)?;
		self.state_usage.tally_writes_nodes(ops, bytes);
		Ok(())
	}

	fn resumable(&self) -> ClientResult<Option<ResumablePartialState<Block>>> {
		// Under the mutex, so the three keys are read as one consistent record.
		let _status = self.status.lock();
		let Some(raw) = self.storage.db.get(columns::STATE_META, state_sync_keys::TARGET) else {
			return Ok(None);
		};
		let target = decode_partial_state_target::<Block>(&raw)?;
		let PartialStateProgress { cursor, complete } = self.progress()?;
		Ok(Some(ResumablePartialState { target, cursor, complete }))
	}

	fn abandon(&self) -> ClientResult<()> {
		let mut status = self.status.lock();
		match *status {
			PartialStateStatus::Syncing { state_root, .. } => {
				self.mark_discarding(&mut status, state_root)
			},
			// Nothing is recorded, or the marker is already there.
			PartialStateStatus::Inactive | PartialStateStatus::Discarding { .. } => Ok(()),
		}
	}

	fn check_complete(&self, state_root: Block::Hash) -> ClientResult<()> {
		// Held across the walk, so no discard can run in between.
		let mut status = self.status.lock();
		Self::ensure_syncing(&status, state_root)?;
		if let Err(e) = self.check_trie_complete(state_root) {
			// Every chunk was written and still a node is missing. The attempt cannot complete,
			// so its nodes go now, before anything else writes `STATE`.
			self.discard(&mut status).map_err(|discard| {
				ClientError::Backend(format!("{e}; discarding its state failed too: {discard}"))
			})?;
			return Err(e);
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		tests::{reopen_backend, Block},
		Backend, BlocksPruning, DatabaseSource, DatabaseType,
	};
	use hash_db::HashDB;
	use sc_client_api::{
		backend::{Backend as BTrait, BlockImportOperation as Op, NewBlockState},
		TrieCacheContext,
	};
	use sp_database::Database;
	use sp_runtime::{testing::Header, StateVersion, Storage};
	use sp_trie::{state_sync::StateSyncChunk, LayoutV0, MemoryDB, TrieDBMutBuilder, TrieMut};

	/// A backend on a fresh in-memory database that records every write to `STATE`.
	fn test_backend() -> (Backend<Block>, Arc<RecordingDb>) {
		let db = Arc::new(RecordingDb {
			inner: sp_database::as_database(kvdb_memorydb::create(crate::utils::NUM_COLUMNS)),
			state_writes: Default::default(),
		});
		(backend_on(db.clone()), db)
	}

	/// A backend on a fresh parity-db, which counts references and stores a node once, by hash,
	/// see `StorageDb::state_key`. The directory must outlive the database.
	fn parity_db_backend() -> (Backend<Block>, Arc<dyn Database<DbHash>>, tempfile::TempDir) {
		let tmp = tempfile::TempDir::new().unwrap();
		let db = crate::parity_db::open::<DbHash>(tmp.path(), DatabaseType::Full, true, false)
			.expect("parity-db open succeeds in test");
		(backend_on(db.clone()), db, tmp)
	}

	/// A backend on a fresh RocksDB, which stores a node once per trie position and leaves the
	/// counting of references to state-db. The directory must outlive the database.
	fn rocksdb_backend() -> (Backend<Block>, Arc<dyn Database<DbHash>>, tempfile::TempDir) {
		let tmp = tempfile::TempDir::new().unwrap();
		let mut config = kvdb_rocksdb::DatabaseConfig::with_columns(crate::utils::NUM_COLUMNS);
		config.create_if_missing = true;
		let db = kvdb_rocksdb::Database::open(&config, tmp.path())
			.expect("rocksdb open succeeds in test");
		let db = sp_database::as_database(db);
		(backend_on(db.clone()), db, tmp)
	}

	fn backend_on(db: Arc<dyn Database<DbHash>>) -> Backend<Block> {
		Backend::<Block>::new_test_with_tx_storage_source(
			BlocksPruning::Some(10),
			10,
			// A fresh database: the create flag makes `Backend::new` initialise the state-db meta.
			DatabaseSource::Custom { db, require_create_flag: true },
			Default::default(),
		)
	}

	/// The record `begin` takes for `header`, as fast sync begins it.
	fn partial_state_target(header: &Header) -> PartialStateTarget<Block> {
		PartialStateTarget { header: header.clone(), body: None, justifications: None }
	}

	/// The key `STATE` holds the root node of `header`'s state under.
	fn root_key(backend: &Backend<Block>, header: &Header) -> Vec<u8> {
		backend.storage.state_key(&header.state_root, EMPTY_PREFIX).to_vec()
	}

	/// Puts a whole (empty) state in a block import operation, returning its root.
	type SetWholeState =
		fn(&mut crate::BlockImportOperation<Block>) -> ClientResult<<Block as BlockT>::Hash>;

	/// Commits block 0 with the state `set_state` puts in the operation.
	fn commit_block_0(backend: &Backend<Block>, set_state: SetWholeState) -> ClientResult<Header> {
		let mut op = backend.begin_operation()?;
		let state_root = set_state(&mut op)?;
		let header = Header {
			number: 0,
			parent_hash: Default::default(),
			state_root,
			digest: Default::default(),
			extrinsics_root: Default::default(),
		};
		op.set_block_data(header.clone(), Some(vec![]), None, NewBlockState::Final, true)?;
		backend.commit_operation(op)?;
		Ok(header)
	}

	/// The child tries of the download test: two with the same content, one different.
	const DOWNLOAD_CHILD_TRIES: [(&[u8], u8); 3] = [(b"alpha", 1), (b"bravo", 1), (b"charlie", 2)];

	/// A state with a dozen top keys and the child tries above, as a peer serves it, and the
	/// header of the block that has it.
	fn download_state() -> (sp_state_machine::InMemoryBackend<HashingFor<Block>>, Header) {
		let mut remote = sp_state_machine::new_in_mem::<HashingFor<Block>>();
		let top: sp_state_machine::StorageCollection =
			(0u8..12).map(|i| (vec![i; 20], Some(vec![i; 40]))).collect();
		let child = |fill: u8| -> sp_state_machine::StorageCollection {
			(0u8..4).map(|i| (vec![fill, i], Some(vec![fill; 33 + i as usize]))).collect()
		};
		let mut changes = vec![(None, top)];
		for (name, fill) in DOWNLOAD_CHILD_TRIES {
			changes.push((Some(ChildInfo::new_default(name)), child(fill)));
		}
		remote.insert(changes, StateVersion::V1);
		let header = Header {
			number: 1,
			parent_hash: Default::default(),
			state_root: *remote.root(),
			digest: Default::default(),
			extrinsics_root: Default::default(),
		};
		(remote, header)
	}

	/// Downloads `header`'s state from `remote` into `backend`.
	///
	/// Each chunk is a range the range prover cuts at `size_limit` bytes, read back by the
	/// verifier. After the first chunk, unless it is also the last, the backend is closed and
	/// reopened on `db`, and the download goes on from the recorded cursor. Returns the backend
	/// with the number of chunks and of child trie copies reported.
	fn download(
		remote: &sp_state_machine::InMemoryBackend<HashingFor<Block>>,
		header: &Header,
		mut backend: Backend<Block>,
		db: &Arc<RecordingDb>,
		size_limit: usize,
	) -> (Backend<Block>, usize, usize) {
		let root = header.state_root;
		let mut cursor = smallvec::SmallVec::<[Vec<u8>; 2]>::new();
		let (mut chunks, mut copies) = (0, 0);
		loop {
			let (proof, _) =
				sp_state_machine::prove_range_read_with_child_with_size_on_trie_backend(
					remote, size_limit, &cursor,
				)
				.unwrap();
			let (values, completed) = sp_state_machine::read_range_proof_check_with_child::<
				HashingFor<Block>,
			>(root, proof.clone(), &cursor)
			.unwrap();
			let complete = completed == 0;
			let mut next = cursor.clone();
			if !complete {
				assert!(values.update_last_key(completed, &mut next));
			}
			copies += values.child_trie_copies().len();
			backend
				.partial_state
				.import(&StateSyncChunk {
					block_hash: header.hash(),
					state_root: root,
					nodes: proof.into_memory_db(),
					start: cursor.to_vec(),
					end: (!complete).then(|| next.to_vec()),
					child_trie_copies: values.child_trie_copies(),
				})
				.unwrap();
			chunks += 1;
			if complete {
				break;
			}
			if chunks == 1 {
				drop(backend);
				backend = reopen_backend(db.clone(), BlocksPruning::Some(10));
				let resumable = backend.partial_state.resumable().unwrap().expect("recorded");
				assert_eq!(resumable.cursor, next.to_vec());
				assert!(!resumable.complete);
			}
			cursor = next;
		}
		(backend, chunks, copies)
	}

	/// Every position of `remote`'s state as the in-memory database keys it, prefix and hash, once
	/// per position. Sorted, for a comparison with the keys a download wrote.
	fn expected_state_keys(
		remote: &sp_state_machine::InMemoryBackend<HashingFor<Block>>,
	) -> Vec<Vec<u8>> {
		let mut keys: Vec<Vec<u8>> = remote
			.backend_storage()
			.clone()
			.drain()
			.into_iter()
			.filter(|(_, (_, rc))| *rc > 0)
			.map(|(key, _)| key)
			.collect();
		keys.sort();
		keys
	}

	/// A real download writes every position of the state exactly once.
	///
	/// That matters on parity-db, where a second write of a node raises its reference count for
	/// good. The download goes chunk by chunk as the range prover cuts it, for several size
	/// limits, with a restart after the first chunk and one after the last. `begin` records the
	/// target, and the chunks write the twin child trie's positions too, which come from the first
	/// twin's nodes. After the second restart the download is complete and nothing is written
	/// again. The block completes, the records are gone and every key reads back.
	///
	/// The limits give a range per key, then ranges where one resumes inside the first twin,
	/// reaches the second and takes the nodes it skipped from the first twin's, then a single
	/// range.
	#[test]
	fn download_writes_each_position_once() {
		let (remote, header) = download_state();
		for size_limit in [1usize, 550, usize::MAX] {
			let (backend, db) = test_backend();
			assert_eq!(backend.partial_state.resumable().unwrap(), None);
			backend.partial_state.begin(partial_state_target(&header)).unwrap();
			assert_eq!(
				backend.partial_state.resumable().unwrap(),
				Some(ResumablePartialState {
					target: partial_state_target(&header),
					cursor: vec![],
					complete: false
				}),
			);
			let (backend, chunks, copies) = download(&remote, &header, backend, &db, size_limit);
			assert!(size_limit != 1 || chunks > 10, "a limit of one byte cuts a range per key");
			// A response that reads both twins skips the second one and reports it as a copy.
			assert!(size_limit == 1 || copies == 1, "the twin is reported as a copy");
			assert!(size_limit != 550 || chunks > 2, "the twins are read by a resumed range");

			let mut writes = db.state_writes.lock().clone();
			writes.sort();
			assert_eq!(
				writes,
				expected_state_keys(&remote),
				"size limit {size_limit}: each position is written exactly once"
			);

			drop(backend);
			let backend = reopen_backend(db.clone(), BlocksPruning::Some(10));
			let resumable = backend.partial_state.resumable().unwrap().expect("recorded");
			assert!(resumable.complete);
			assert_eq!(db.state_writes.lock().len(), writes.len(), "nothing is written again");

			import_synced_block(&backend, &header).unwrap();
			assert_eq!(backend.partial_state.resumable().unwrap(), None);
			assert_eq!(db.get(columns::STATE_META, state_sync_keys::DOWNLOADED), None);
			let state = backend.state_at(header.hash(), TrieCacheContext::Untrusted).unwrap();
			for (name, fill) in DOWNLOAD_CHILD_TRIES {
				let child_info = ChildInfo::new_default(name);
				for i in 0u8..4 {
					assert_eq!(
						state.child_storage(&child_info, &[fill, i]).unwrap(),
						Some(vec![fill; 33 + i as usize])
					);
				}
			}
		}
	}

	/// A chunk is written only for the recorded target, from its cursor, and never after the
	/// final chunk: anything else would write nodes the discard cannot reach, leave a hole, or
	/// raise a reference count for good. A refused chunk changes nothing.
	#[test]
	fn chunks_out_of_order_are_refused() {
		let key_values = vec![(vec![0u8; 40], vec![0u8; 1])];
		let (nodes, header) = partial_state_chunk(&key_values);
		let (other_nodes, other) = partial_state_chunk(&[(vec![2u8; 40], vec![2u8; 1])]);
		let (backend, db) = test_backend();
		let from = |start: &[Vec<u8>]| {
			let mut next = chunk(&header, nodes.clone());
			next.start = start.to_vec();
			next
		};

		assert!(backend.partial_state.import(&from(&[])).is_err(), "nothing recorded");
		backend.partial_state.begin(partial_state_target(&header)).unwrap();
		assert!(backend.partial_state.import(&chunk(&other, other_nodes)).is_err(), "other block");
		let mut wrong_root = from(&[]);
		wrong_root.state_root = other.state_root;
		assert!(backend.partial_state.import(&wrong_root).is_err(), "other state root");
		assert!(backend.partial_state.import(&from(&[vec![0x80]])).is_err(), "past the cursor");
		assert!(db.state_writes.lock().is_empty(), "nothing was written");

		backend.partial_state.import(&with_end(from(&[]), &[vec![0x80]])).unwrap();
		assert!(backend.partial_state.import(&from(&[])).is_err(), "the first range again");
		// An end before the cursor, at it, or inside the child trie it stands after.
		for end in [vec![vec![0x40]], vec![vec![0x80]], vec![vec![0x80], vec![1]]] {
			let back = with_end(from(&[vec![0x80]]), &end);
			assert!(backend.partial_state.import(&back).is_err(), "end {end:?} is not after");
		}
		assert_eq!(
			backend.partial_state.resumable().unwrap().map(|record| record.cursor),
			Some(vec![vec![0x80]]),
			"the cursor is untouched"
		);

		backend.partial_state.import(&from(&[vec![0x80]])).unwrap();
		assert!(backend.partial_state.resumable().unwrap().is_some_and(|record| record.complete));
		let writes = db.state_writes.lock().len();
		assert!(
			backend.partial_state.import(&from(&[vec![0x80]])).is_err(),
			"after the final chunk"
		);
		assert_eq!(db.state_writes.lock().len(), writes, "nothing was written");

		import_synced_block(&backend, &header).unwrap();
		assert_eq!(state_pairs(&backend, &header), key_values);
	}

	/// The first real state commit discards the attempt it finds recorded.
	///
	/// The discard has to happen then, because afterwards `STATE` is shared with block state and
	/// could never be emptied. A whole state arrives either as the genesis state a `--sync full`
	/// restart writes, or through `reset_storage`, which only tests use; both discard.
	#[test]
	fn first_state_commit_discards_a_recorded_attempt() {
		let whole_state_commits: [SetWholeState; 2] = [
			|op| op.set_genesis_state(Storage::default(), true, StateVersion::V0),
			|op| op.reset_storage(Storage::default(), StateVersion::V0),
		];
		for set_state in whole_state_commits {
			let (nodes, header) = partial_state_chunk(&[(vec![0u8; 40], vec![0u8; 1])]);
			let (backend, db) = test_backend();
			backend.partial_state.begin(partial_state_target(&header)).unwrap();
			backend
				.partial_state
				.import(&with_end(chunk(&header, nodes), &[vec![0x80]]))
				.unwrap();
			let root_key = root_key(&backend, &header);

			let block_0 = commit_block_0(&backend, set_state).unwrap();
			assert_eq!(backend.partial_state.resumable().unwrap(), None);
			assert!(db.get(columns::STATE, &root_key).is_none(), "the attempt's nodes are gone");
			assert!(db.get(columns::STATE_META, state_sync_keys::TARGET).is_none());
			assert!(backend.have_state_at(block_0.hash(), 0));
			// From now on a state sync only ever runs on a database that holds no block state.
			assert!(backend.partial_state.begin(partial_state_target(&header)).is_err());
			assert!(
				commit_synced_block(&backend, &header).is_err(),
				"nothing recorded, lock skipped"
			);

			drop(backend);
			let backend = reopen_backend(db.clone(), BlocksPruning::Some(10));
			assert!(backend.have_state_at(block_0.hash(), 0), "the block state is intact");
		}
	}

	/// Every chunk was written and still a node is missing: the attempt cannot complete and is
	/// discarded, nodes and records.
	#[test]
	fn failed_completion_discards_the_attempt() {
		let (nodes, header) =
			partial_state_chunk(&[(vec![0u8; 40], vec![0u8; 1]), (vec![1u8; 40], vec![1u8; 1])]);
		let mut root_only = MemoryDB::default();
		root_only.insert(EMPTY_PREFIX, &nodes.get(&header.state_root, EMPTY_PREFIX).unwrap());
		let (backend, db) = test_backend();
		backend.partial_state.begin(partial_state_target(&header)).unwrap();
		backend
			.partial_state
			.import(&with_end(chunk(&header, root_only), &[vec![0x80]]))
			.unwrap();
		let root_key = root_key(&backend, &header);

		assert!(import_synced_block(&backend, &header).is_err());
		assert_eq!(backend.partial_state.resumable().unwrap(), None);
		assert!(db.get(columns::STATE, &root_key).is_none());
	}

	/// An abandoned attempt, like a discard interrupted after its first commit, leaves the marker
	/// and the nodes. It is no longer resumable, and the next start finishes the removal from the
	/// marker.
	#[test]
	fn interrupted_discard_is_finished_at_the_next_start() {
		let (nodes, header) = partial_state_chunk(&[(vec![0u8; 40], vec![0u8; 1])]);
		let (backend, db) = test_backend();
		backend.partial_state.begin(partial_state_target(&header)).unwrap();
		backend
			.partial_state
			.import(&with_end(chunk(&header, nodes), &[vec![0x80]]))
			.unwrap();
		let root_key = root_key(&backend, &header);

		// What abandoning leaves behind, and a crash between the two commits of a discard too:
		// the records swapped for the marker, the nodes still there.
		backend.partial_state.abandon().unwrap();
		assert_eq!(backend.partial_state.resumable().unwrap(), None);
		assert!(db.get(columns::STATE_META, state_sync_keys::DISCARDING).is_some());
		assert!(db.get(columns::STATE, &root_key).is_some());
		drop(backend);

		let backend = reopen_backend(db.clone(), BlocksPruning::Some(10));
		assert_eq!(backend.partial_state.resumable().unwrap(), None);
		assert!(db.get(columns::STATE, &root_key).is_none(), "the removal was finished");
		assert!(db.get(columns::STATE_META, state_sync_keys::DISCARDING).is_none());
		backend.partial_state.begin(partial_state_target(&header)).unwrap();
	}

	/// A block other than the recorded target cannot complete the attempt.
	///
	/// With another state root neither the check nor a commit marked as synced accepts it. With
	/// the same state root the check passes and the commit refuses. Neither failure discards
	/// anything: the recorded target still completes. With nothing recorded, the synced commit is
	/// refused too.
	#[test]
	fn completion_by_another_block_is_an_error() {
		let key_values = vec![(vec![0u8; 40], vec![0u8; 1])];
		let (nodes, header) = partial_state_chunk(&key_values);
		let (_, other) = partial_state_chunk(&[(vec![2u8; 40], vec![2u8; 1])]);
		let (backend, db) = test_backend();
		assert!(commit_synced_block(&backend, &header).is_err(), "none recorded");
		backend.partial_state.begin(partial_state_target(&header)).unwrap();
		backend.partial_state.import(&chunk(&header, nodes)).unwrap();
		let root_key = root_key(&backend, &header);

		assert!(backend.partial_state.check_complete(other.state_root).is_err());
		assert!(commit_synced_block(&backend, &other).is_err());
		assert!(import_synced_block(&backend, &other).is_err());
		let same_root = Header { number: 2, ..header.clone() };
		assert!(import_synced_block(&backend, &same_root).is_err());
		assert!(
			backend.partial_state.resumable().unwrap().is_some_and(|record| record.complete),
			"the attempt is untouched"
		);
		assert!(db.get(columns::STATE, &root_key).is_some(), "its nodes are untouched");

		import_synced_block(&backend, &header).unwrap();
		assert_eq!(state_pairs(&backend, &header), key_values);
	}

	/// A trie whose two leaves are one node: the keys differ in their first nibble only and hold
	/// the same value, so the leaves have the same partial key and hash, under two prefixes.
	fn shared_leaf_chunk() -> (MemoryDB<HashingFor<Block>>, Header) {
		let key = |first: u8| [vec![first], vec![0u8; 40]].concat();
		partial_state_chunk(&[(key(0x10), vec![1u8]), (key(0x20), vec![1u8])])
	}

	/// The keys `STATE` holds `chunk`'s nodes under, one per trie position, as a download writes
	/// them.
	fn chunk_keys(
		backend: &Backend<Block>,
		chunk: StateSyncChunk<HashingFor<Block>>,
	) -> Result<Vec<Vec<u8>>, sp_trie::state_sync::Error> {
		Ok(chunk_nodes(&chunk, |_, _| None)?
			.into_iter()
			.map(|node| backend.storage.state_key(&node.hash, node.prefix.as_prefix()).into_owned())
			.collect())
	}

	/// A new target replaces an attempt that never completed. Its nodes are gone, and only the new
	/// target is recorded. On parity-db a node at two trie positions is stored once, by hash, and
	/// written once per position holds two references. The discard reaches both positions and
	/// every reference goes.
	#[test]
	fn discard_removes_a_node_shared_by_two_positions() {
		let (nodes, header) = shared_leaf_chunk();
		let (_, other) = partial_state_chunk(&[(vec![2u8; 40], vec![2u8; 1])]);
		let (backend, db, _tmp) = parity_db_backend();
		let keys = chunk_keys(&backend, chunk(&header, nodes.clone())).unwrap();
		assert_eq!(keys.len(), 3, "the root and the leaf at two positions");
		backend.partial_state.begin(partial_state_target(&header)).unwrap();
		backend.partial_state.import(&chunk(&header, nodes)).unwrap();
		for key in &keys {
			assert!(db.get(columns::STATE, key).is_some());
		}

		backend.partial_state.begin(partial_state_target(&other)).unwrap();
		assert_eq!(
			backend.partial_state.resumable().unwrap(),
			Some(ResumablePartialState {
				target: partial_state_target(&other),
				cursor: vec![],
				complete: false
			}),
		);
		for key in &keys {
			assert!(db.get(columns::STATE, key).is_none(), "every reference is gone");
		}
		assert!(db.get(columns::STATE_META, state_sync_keys::DISCARDING).is_none());
	}

	/// Imports eleven finalized blocks on `parent` and returns the last.
	///
	/// The first sets `key` to `[2]`, the others change nothing. Their change sets go through
	/// state-db, as any block's after a state sync. The test backends keep a pruning window of
	/// ten blocks, so on return the first block has left it and the nodes it replaced are removed.
	fn import_and_prune(
		backend: &Backend<Block>,
		parent: &Header,
		key: &[u8],
	) -> ClientResult<Header> {
		let mut head = parent.clone();
		for block in 0..11 {
			let mut op = backend.begin_operation()?;
			backend.begin_state_operation(&mut op, head.hash())?;
			let change = (block == 0).then_some((key, Some(&[2u8][..])));
			let (state_root, nodes) =
				op.old_state.storage_root(change.into_iter(), StateVersion::V0);
			op.update_db_storage(nodes)?;
			head = Header {
				number: head.number + 1,
				parent_hash: head.hash(),
				state_root,
				digest: Default::default(),
				extrinsics_root: Default::default(),
			};
			op.set_block_data(head.clone(), Some(vec![]), None, NewBlockState::Final, true)?;
			backend.commit_operation(op)?;
		}
		Ok(head)
	}

	/// Waits until `key` is gone from `STATE`. parity-db applies a commit on a worker thread, and
	/// a removed node reads as present until then, see `DbPartialState::remove_nodes`.
	fn wait_gone(db: &dyn Database<DbHash>, key: &[u8]) {
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
		while db.get(columns::STATE, key).is_some() {
			assert!(std::time::Instant::now() < deadline, "{key:?} is still in `STATE`");
			std::thread::sleep(std::time::Duration::from_millis(1));
		}
	}

	/// Pruning removes the nodes of a synced state as it removes any block's, on both databases.
	///
	/// The download writes the nodes past state-db, and the target block commits an empty change
	/// set. Pruning needs no more: it removes the keys that later blocks list as deleted, and the
	/// download stored each node under the key those lists name, once per trie position.
	///
	/// Here a leaf sits at two positions. That is two entries on RocksDB, and one entry holding
	/// two references on parity-db. The leaf outlives the pruning of the block that replaced its
	/// first position and goes with the block that replaced the second. Then nothing of the
	/// synced state is left, and the state of the head still reads in full.
	#[test]
	fn pruning_removes_synced_nodes() {
		let key = |first: u8| [vec![first], vec![0u8; 40]].concat();
		for (backend, db, _tmp) in [rocksdb_backend(), parity_db_backend()] {
			let (nodes, target) = shared_leaf_chunk();
			let nodes_keys = chunk_keys(&backend, chunk(&target, nodes.clone())).unwrap();
			let root_key = root_key(&backend, &target);
			backend.partial_state.begin(partial_state_target(&target)).unwrap();
			backend.partial_state.import(&chunk(&target, nodes)).unwrap();
			import_synced_block(&backend, &target).unwrap();
			backend.finalize_block(target.hash(), None).unwrap();

			// The first key changes, which replaces the root and the leaf at the first position.
			let head = import_and_prune(&backend, &target, &key(0x10)).unwrap();
			// The root goes in the same commit as the leaf's first position.
			wait_gone(&*db, &root_key);
			// A reopened backend reads the database, where the first one may answer from its trie
			// cache. The pruning window comes back from its journal.
			drop(backend);
			let backend = reopen_backend(db.clone(), BlocksPruning::Some(10));
			assert_eq!(
				state_pairs(&backend, &head),
				vec![(key(0x10), vec![2]), (key(0x20), vec![1])],
				"the leaf at the second position is intact"
			);

			// The second key changes, which replaces the leaf at the second position too.
			let head = import_and_prune(&backend, &head, &key(0x20)).unwrap();
			for node_key in &nodes_keys {
				wait_gone(&*db, node_key);
			}
			drop(backend);
			let backend = reopen_backend(db.clone(), BlocksPruning::Some(10));
			assert_eq!(
				state_pairs(&backend, &head),
				vec![(key(0x10), vec![2]), (key(0x20), vec![2])],
			);
		}
	}

	/// Builds a one-level trie holding `key_values` and returns its nodes as a state-sync chunk
	/// would carry them, together with a header whose state root is the trie root.
	fn partial_state_chunk(
		key_values: &[(Vec<u8>, Vec<u8>)],
	) -> (MemoryDB<HashingFor<Block>>, Header) {
		let mut nodes = MemoryDB::default();
		let mut state_root: <Block as BlockT>::Hash = Default::default();
		let mut trie =
			TrieDBMutBuilder::<LayoutV0<HashingFor<Block>>>::new(&mut nodes, &mut state_root)
				.build();
		for (k, v) in key_values {
			trie.insert(k, v).unwrap();
		}
		trie.commit();
		drop(trie);

		let header = Header {
			number: 1,
			parent_hash: Default::default(),
			state_root,
			digest: Default::default(),
			extrinsics_root: Default::default(),
		};
		(nodes, header)
	}

	/// A chunk of the whole state of `header`: from the start, with no range end and no copies.
	fn chunk(header: &Header, nodes: MemoryDB<HashingFor<Block>>) -> StateSyncChunkFor<Block> {
		StateSyncChunk {
			block_hash: header.hash(),
			state_root: header.state_root,
			nodes,
			start: vec![],
			end: None,
			child_trie_copies: vec![],
		}
	}

	/// `chunk` with `end` as the cursor its range ends with.
	fn with_end(
		mut chunk: StateSyncChunk<HashingFor<Block>>,
		end: &[Vec<u8>],
	) -> StateSyncChunk<HashingFor<Block>> {
		chunk.end = Some(end.to_vec());
		chunk
	}

	/// Imports `header` as the block whose state was delivered through `import`,
	/// returning the outcome of the block's commit.
	fn import_synced_block(backend: &Backend<Block>, header: &Header) -> ClientResult<()> {
		backend.partial_state.check_complete(header.state_root)?;
		commit_synced_block(backend, header)
	}

	/// Commits `header` marked as having its state from a state sync, without the completeness
	/// check `import_synced_block` makes first: what the commit itself refuses.
	fn commit_synced_block(backend: &Backend<Block>, header: &Header) -> ClientResult<()> {
		let mut op = backend.begin_operation()?;
		op.set_block_data(header.clone(), None, None, NewBlockState::Normal, true)?;
		op.mark_state_synced()?;
		backend.commit_operation(op)
	}

	fn state_pairs(backend: &Backend<Block>, header: &Header) -> Vec<(Vec<u8>, Vec<u8>)> {
		backend
			.state_at(header.hash(), TrieCacheContext::Untrusted)
			.unwrap()
			.pairs(Default::default())
			.unwrap()
			.map(Result::unwrap)
			.collect()
	}

	/// The in-memory database, recording the key of every write to the `STATE` column. The
	/// defaults of the other methods are the in-memory database's own answers.
	struct RecordingDb {
		inner: Arc<dyn Database<DbHash>>,
		state_writes: Mutex<Vec<Vec<u8>>>,
	}

	impl Database<DbHash> for RecordingDb {
		fn commit(&self, transaction: Transaction<DbHash>) -> sp_database::error::Result<()> {
			for change in &transaction.0 {
				if let sp_database::Change::Set(col, key, _) = change {
					if *col == columns::STATE {
						self.state_writes.lock().push(key.clone());
					}
				}
			}
			self.inner.commit(transaction)
		}

		fn get(&self, col: sp_database::ColumnId, key: &[u8]) -> Option<Vec<u8>> {
			self.inner.get(col, key)
		}
	}
}
