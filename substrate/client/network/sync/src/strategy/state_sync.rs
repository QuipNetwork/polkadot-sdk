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

//! State sync support.

use crate::{
	schema::v1::{StateRequest, StateResponse},
	LOG_TARGET,
};
use codec::{Decode, Encode};
use futures::channel::oneshot;
use log::{debug, error, info, warn};
use sc_client_api::{
	partial_state::{PartialStateTarget, ResumablePartialState, StateSyncChunkFor},
	CompactProof, PartialStateImport, ProofProvider,
};
use sc_consensus::IncomingBlock;
use smallvec::SmallVec;
use sp_runtime::{
	traits::{Block as BlockT, Header, NumberFor},
	Justifications,
};
use std::{fmt, sync::Arc};

/// A resumed target this many blocks or more below the finalized block is too old to download.
///
/// Peers keep the state of the last 256 finalized blocks by default
/// (`sc_state_db::DEFAULT_MAX_BLOCK_CONSTRAINT`) and refuse an older one. A parachain in warp
/// sync measures from the finalized head it is given at startup, fast sync from the finalized
/// block it would start a new state sync at. Fast sync resumes below half the distance only, to
/// keep the rest for the download.
pub(crate) const STALE_TARGET_DISTANCE: u32 = 256;

/// A resumed target whose state requests failed this many times in a row is too old to download.
///
/// A timeout or a closed connection counts like the refusal of a peer that no longer has the state.
pub(crate) const STALE_TARGET_FAILED_REQUESTS: u32 = 3;

/// Begins the state sync of `target` on `client` and waits for the client's task, for tests that
/// need the record in place.
#[cfg(test)]
pub(crate) fn begin_and_wait<B: BlockT>(
	client: &impl PartialStateImport<B>,
	target: PartialStateTarget<B>,
) -> sp_blockchain::Result<()> {
	futures::executor::block_on(client.begin_partial_state(target))
		.map_err(|_| sp_blockchain::Error::Backend("the task did not finish".into()))?
}

/// Generic state sync provider. Used for mocking in tests.
pub trait StateSyncProvider<B: BlockT>: Send + Sync {
	/// Validate and import a state response.
	fn import(&mut self, response: StateResponse) -> ImportResult<B>;
	/// Produce next state request.
	fn next_request(&self) -> StateRequest;
	/// The import of the target block, if the download already completed in an earlier run and
	/// only the import is left. Handed out once. A download in progress returns `None`: its
	/// import comes with the final chunk, as [`ImportResult::Import`].
	fn take_target_import(&mut self) -> Option<IncomingBlock<B>>;
	/// The result of recording the target, handed out once, when the client's task has ended:
	/// `Continue` lets the download start, `Abort` means the target could not be recorded.
	/// `None` while the task runs and after its result was handed out.
	fn poll_pending_write(&mut self) -> Option<ImportResult<B>>;
	/// The target is still being recorded. No state request goes out meanwhile.
	fn has_pending_write(&self) -> bool;
	/// Check if the state is complete.
	fn is_complete(&self) -> bool;
	/// Returns target block number.
	fn target_number(&self) -> NumberFor<B>;
	/// Returns target block hash.
	fn target_hash(&self) -> B::Hash;
	/// Returns state sync estimated progress.
	fn progress(&self) -> StateSyncProgress;
}

/// Reported state sync phase.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum StateSyncPhase {
	/// Chunks are being downloaded and written to the database.
	DownloadingState,
	/// Every chunk is in the database. The target block is being imported, which checks that the
	/// state is complete.
	ImportingState,
}

impl fmt::Display for StateSyncPhase {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		match self {
			Self::DownloadingState => write!(f, "Downloading state"),
			Self::ImportingState => write!(f, "Importing state"),
		}
	}
}

/// Reported state download progress.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct StateSyncProgress {
	/// Estimated download percentage.
	pub percentage: u32,
	/// Total state size in bytes downloaded so far.
	pub size: u64,
	/// Current state sync phase.
	pub phase: StateSyncPhase,
}

/// Import state chunk result.
pub enum ImportResult<B: BlockT> {
	/// The whole state is in the database. Import the target block.
	Import(IncomingBlock<B>),
	/// Continue downloading.
	Continue,
	/// Bad state chunk.
	BadResponse,
	/// The database did not take the target or a chunk. Give up on this target.
	Abort,
}

struct StateSyncMetadata<B: BlockT> {
	last_key: SmallVec<[Vec<u8>; 2]>,
	target_header: B::Header,
	target_body: Option<Vec<B::Extrinsic>>,
	target_justifications: Option<Justifications>,
	complete: bool,
	/// The download completed in an earlier run and `take_target_import` was not called yet.
	import_pending: bool,
	imported_bytes: u64,
}

impl<B: BlockT> StateSyncMetadata<B> {
	fn target_hash(&self) -> B::Hash {
		self.target_header.hash()
	}

	/// Returns target block number.
	fn target_number(&self) -> NumberFor<B> {
		*self.target_header.number()
	}

	fn target_root(&self) -> B::Hash {
		*self.target_header.state_root()
	}

	fn next_request(&self) -> StateRequest {
		StateRequest {
			block: self.target_hash().encode(),
			start: self.last_key.clone().into_vec(),
			// Proofs are mandatory now. The field only stays for peers on older releases.
			no_proof: false,
		}
	}

	/// The target block as the import queue takes it: its state comes from the download, nothing
	/// is executed, and importing it is fine even if the block is already known.
	fn target_block(&self) -> IncomingBlock<B> {
		IncomingBlock {
			hash: self.target_hash(),
			header: Some(self.target_header.clone()),
			body: self.target_body.clone(),
			justifications: self.target_justifications.clone(),
			origin: None,
			allow_missing_state: true,
			import_existing: true,
			skip_execution: true,
			state_synced: true,
		}
	}

	fn progress(&self) -> StateSyncProgress {
		let cursor = *self.last_key.get(0).and_then(|last| last.get(0)).unwrap_or(&0u8);
		// Once complete, the cursor is stuck at the start of the final range: report 100 instead.
		let percent_done = if self.complete { 100 } else { cursor as u32 * 100 / 256 };
		StateSyncProgress {
			percentage: percent_done,
			size: self.imported_bytes,
			phase: if self.complete {
				StateSyncPhase::ImportingState
			} else {
				StateSyncPhase::DownloadingState
			},
		}
	}
}

/// State sync state machine.
///
/// Every verified chunk goes straight to the database, and the cursor only moves once that write
/// succeeded. No chunk stays in memory between two responses, and a failed write ends the sync.
pub struct StateSync<B: BlockT, Client> {
	metadata: StateSyncMetadata<B>,
	client: Arc<Client>,
	/// Gets the result of the task in which the client records the target, see
	/// [`StateSync::new`]. `None` once `poll_pending_write` has taken that result.
	begin: Option<oneshot::Receiver<sp_blockchain::Result<()>>>,
}

impl<B, Client> StateSync<B, Client>
where
	B: BlockT,
	Client: ProofProvider<B> + PartialStateImport<B> + Send + Sync + 'static,
{
	/// Create a new instance.
	///
	/// The client records the target so a restart can resume the download, and first drops any
	/// earlier attempt that never completed. Dropping one can take tens of seconds on a large
	/// state, so the client does all of this in a task of its own and `new` returns at once.
	/// Until that task has ended the sync reports a pending write: no state request goes out and a
	/// response is ignored. Then [`StateSyncProvider::poll_pending_write`] lets the download start,
	/// or aborts the sync if the target could not be recorded.
	pub fn new(
		client: Arc<Client>,
		target_header: B::Header,
		target_body: Option<Vec<B::Extrinsic>>,
		target_justifications: Option<Justifications>,
	) -> Self {
		let target = PartialStateTarget {
			header: target_header.clone(),
			body: target_body.clone(),
			justifications: target_justifications.clone(),
		};
		let begin = client.begin_partial_state(target);
		let mut sync = Self::with_cursor(
			client,
			target_header,
			target_body,
			target_justifications,
			SmallVec::default(),
		);
		sync.begin = Some(begin);
		sync
	}

	/// Continue the attempt an earlier run recorded, from its cursor. If every chunk was already
	/// written there is nothing to download: [`StateSyncProvider::take_target_import`] hands out
	/// the target import instead. Nothing is recorded again.
	///
	/// The age of the target is not checked here. Peers can stop serving it,
	/// so the two callers must check the age.
	pub fn resume(client: Arc<Client>, resumable: ResumablePartialState<B>) -> Self {
		let ResumablePartialState { target, cursor, complete } = resumable;
		info!(
			target: LOG_TARGET,
			"Resuming the state sync of #{} ({}) interrupted earlier{}.",
			target.header.number(),
			target.header.hash(),
			if complete { ", every chunk is in the database: importing the block" } else { "" },
		);
		let mut sync = Self::with_cursor(
			client,
			target.header,
			target.body,
			target.justifications,
			SmallVec::from_vec(cursor),
		);
		sync.metadata.complete = complete;
		sync.metadata.import_pending = complete;
		sync
	}

	fn with_cursor(
		client: Arc<Client>,
		target_header: B::Header,
		target_body: Option<Vec<B::Extrinsic>>,
		target_justifications: Option<Justifications>,
		last_key: SmallVec<[Vec<u8>; 2]>,
	) -> Self {
		Self {
			client,
			metadata: StateSyncMetadata {
				last_key,
				target_header,
				target_body,
				target_justifications,
				complete: false,
				import_pending: false,
				imported_bytes: 0,
			},
			begin: None,
		}
	}

	/// Waits for the task of `new` and returns what `poll_pending_write` makes of its result,
	/// so tests need not poll.
	#[cfg(test)]
	pub(crate) fn wait_for_begin(&mut self) -> Option<ImportResult<B>> {
		loop {
			let result = self.poll_pending_write();
			if self.begin.is_none() {
				return result;
			}
			std::thread::yield_now();
		}
	}
}

impl<B, Client> StateSyncProvider<B> for StateSync<B, Client>
where
	B: BlockT,
	Client: ProofProvider<B> + PartialStateImport<B> + Send + Sync + 'static,
{
	///  Validate and import a state response.
	fn import(&mut self, response: StateResponse) -> ImportResult<B> {
		if self.metadata.complete {
			// A late answer to the final request (another peer answered it first). Everything is
			// in the database already, nothing left to verify or write.
			debug!(target: LOG_TARGET, "Ignoring a state response after the download completed");
			return ImportResult::Continue;
		}
		if self.has_pending_write() {
			// No request is out while the target is being recorded: this answers a cancelled one,
			// or one of an earlier state sync.
			debug!(target: LOG_TARGET, "Ignoring a state response while a write is pending");
			return ImportResult::Continue;
		}
		if response.proof.is_empty() {
			debug!(target: LOG_TARGET, "Missing proof");
			return ImportResult::BadResponse;
		}
		debug!(target: LOG_TARGET, "Verifying a state proof of {} bytes", response.proof.len());
		let proof_size = response.proof.len() as u64;
		let proof = match CompactProof::decode(&mut response.proof.as_ref()) {
			Ok(proof) => proof,
			Err(e) => {
				debug!(target: LOG_TARGET, "Error decoding proof: {:?}", e);
				return ImportResult::BadResponse;
			},
		};
		let (values, completed, nodes) = match self.client.verify_range_proof(
			self.metadata.target_root(),
			proof,
			self.metadata.last_key.as_slice(),
		) {
			Err(e) => {
				debug!(
					target: LOG_TARGET,
					"StateResponse failed proof verification: {}",
					e,
				);
				return ImportResult::BadResponse;
			},
			Ok(values) => values,
		};
		debug!(target: LOG_TARGET, "Verified state response with {} keys", values.len());

		// A chunk that is not the last one must move the cursor. An honest server always puts at
		// least one key after the start of the range, and any key moves it. Without this check a
		// response that makes no progress (a range we already have, one out of order, a root-only
		// proof) would be asked from the same peer forever. Leaving a child trie that has no key
		// left moves the cursor up one level, so that counts as progress too.
		let complete = completed == 0;
		let mut next_key = self.metadata.last_key.clone();
		if !complete &&
			(!values.update_last_key(completed, &mut next_key) ||
				next_key == self.metadata.last_key)
		{
			warn!(target: LOG_TARGET, "State response makes no progress at depth {completed}");
			return ImportResult::BadResponse;
		}

		// Write the chunk before moving the cursor. The chunk carries the range it proves, and its
		// end becomes the cursor a restart continues from.
		let chunk = StateSyncChunkFor::<B> {
			block_hash: self.metadata.target_hash(),
			state_root: self.metadata.target_root(),
			nodes,
			start: self.metadata.last_key.to_vec(),
			end: (!complete).then(|| next_key.to_vec()),
			child_trie_copies: values.child_trie_copies(),
		};
		// TODO: the write could run in a blocking task while the next range is requested, see
		// https://github.com/paritytech/polkadot-sdk/issues/13948
		if let Err(e) = self.client.import_partial_state(&chunk) {
			// Not retried. A chunk the store refuses is refused again, and after a failed commit
			// the database usually takes no more writes until the node restarts. Nothing was
			// written and the cursor stays, so the next attempt continues from it.
			error!(
				target: LOG_TARGET,
				"Failed to write a state chunk to the database, giving up on the state sync: {e}",
			);
			return ImportResult::Abort;
		}
		self.metadata.imported_bytes += proof_size;
		match chunk.end {
			Some(end) => {
				self.metadata.last_key = SmallVec::from_vec(end);
				ImportResult::Continue
			},
			None => {
				// Everything is in the database. The block import now checks that the state is
				// complete and marks it as available.
				self.metadata.complete = true;
				ImportResult::Import(self.metadata.target_block())
			},
		}
	}

	fn poll_pending_write(&mut self) -> Option<ImportResult<B>> {
		let recorded = self.begin.as_mut()?.try_recv().transpose()?;
		self.begin = None;
		// The sender is gone without a result: the task panicked or was never run.
		let recorded = recorded.unwrap_or_else(|_| {
			Err(sp_blockchain::Error::Backend("the task recording it did not finish".into()))
		});
		Some(match recorded {
			Ok(()) => ImportResult::Continue,
			Err(e) => {
				error!(
					target: LOG_TARGET,
					"Failed to record the state sync target #{} ({}), giving up on the state \
					 sync: {e}",
					self.metadata.target_number(),
					self.metadata.target_hash(),
				);
				ImportResult::Abort
			},
		})
	}

	fn has_pending_write(&self) -> bool {
		self.begin.is_some()
	}

	/// Produce next state request.
	fn next_request(&self) -> StateRequest {
		self.metadata.next_request()
	}

	fn take_target_import(&mut self) -> Option<IncomingBlock<B>> {
		// Only `resume` sets this, for a download that completed before the restart.
		std::mem::take(&mut self.metadata.import_pending).then(|| self.metadata.target_block())
	}

	/// Check if the state is complete.
	fn is_complete(&self) -> bool {
		self.metadata.complete
	}

	/// Returns target block number.
	fn target_number(&self) -> NumberFor<B> {
		self.metadata.target_number()
	}

	/// Returns target block hash.
	fn target_hash(&self) -> B::Hash {
		self.metadata.target_hash()
	}

	/// Returns state sync estimated progress.
	fn progress(&self) -> StateSyncProgress {
		self.metadata.progress()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use sc_client_api::Backend as _;
	use sp_blockchain::HeaderBackend;
	use sp_runtime::traits::Header as HeaderT;
	use substrate_test_runtime_client::{
		runtime::{Block, Header},
		DefaultTestClientBuilderExt, TestClient, TestClientBuilder, TestClientBuilderExt,
	};

	/// A node holding the genesis state, which serves the proofs, and the header of that state:
	/// the target of the sync.
	fn remote() -> (TestClient, Header) {
		let remote = TestClientBuilder::new().build();
		let header = remote.expect_header(remote.info().genesis_hash).expect("genesis is there");
		(remote, header)
	}

	/// A node without state, as one that state-syncs starts, with a sync of `header` begun.
	fn syncing(header: &Header) -> (Arc<TestClient>, StateSync<Block, TestClient>) {
		let client = Arc::new(TestClientBuilder::new().set_no_genesis().build());
		let mut sync = StateSync::new(client.clone(), header.clone(), None, None);
		assert!(
			matches!(sync.wait_for_begin(), Some(ImportResult::Continue)),
			"an empty database records any target"
		);
		(client, sync)
	}

	/// `remote`'s answer to the request starting at `start`, holding about `limit` bytes of
	/// proof. A limit of one byte stops the range at its first key.
	fn response(
		remote: &TestClient,
		header: &Header,
		start: &[Vec<u8>],
		limit: usize,
	) -> StateResponse {
		let (proof, _) = remote
			.read_proof_collection(header.hash(), start, limit)
			.expect("the remote holds the state");
		StateResponse { entries: vec![], proof: proof.encode() }
	}

	fn target(header: &Header) -> PartialStateTarget<Block> {
		PartialStateTarget { header: header.clone(), body: None, justifications: None }
	}

	/// A target with `header`'s state root under another hash. Recorded on the syncing node, it
	/// makes the database refuse the chunks of `header`'s sync.
	fn other_target(header: &Header) -> PartialStateTarget<Block> {
		let other = Header::new(
			1,
			Default::default(),
			*header.state_root(),
			header.hash(),
			Default::default(),
		);
		target(&other)
	}

	/// The sync the syncing node's database recorded.
	fn record(client: &TestClient) -> ResumablePartialState<Block> {
		client
			.resumable_partial_state()
			.expect("the database can be read")
			.expect("a sync is recorded")
	}

	/// A download in chunks: each chunk's end becomes the cursor the database records and the
	/// next request starts from, the final chunk yields the target import. A chunk already
	/// written, or a late answer after the final one, changes nothing.
	#[test]
	fn download_in_chunks_ends_with_the_target_import() {
		let (remote, header) = remote();
		let (client, mut sync) = syncing(&header);
		let no_proof = StateResponse { entries: vec![], proof: vec![] };
		assert!(matches!(sync.import(no_proof), ImportResult::BadResponse));

		let first = response(&remote, &header, &[], 1);
		assert!(matches!(sync.import(first.clone()), ImportResult::Continue));
		let cursor = sync.next_request().start;
		assert!(!cursor.is_empty(), "the state did not fit in one chunk");
		assert_eq!(record(&client).cursor, cursor);
		assert_eq!(sync.progress().phase, StateSyncPhase::DownloadingState);

		// Already written: its range ends at the cursor, so it makes no progress.
		assert!(matches!(sync.import(first), ImportResult::BadResponse));
		assert_eq!(record(&client).cursor, cursor, "nothing was written");

		match sync.import(response(&remote, &header, &cursor, usize::MAX)) {
			ImportResult::Import(block) => {
				assert_eq!(block.hash, header.hash());
				assert_eq!(block.header, Some(header.clone()));
				assert!(block.state_synced && block.import_existing && block.skip_execution);
				assert!(block.allow_missing_state);
			},
			_ => panic!("expected the target block import"),
		}
		assert!(sync.is_complete() && record(&client).complete);
		assert_eq!(sync.progress().percentage, 100);
		assert_eq!(sync.progress().phase, StateSyncPhase::ImportingState);
		assert!(sync.take_target_import().is_none(), "the import went with the final chunk");

		// A late answer to the final request, another peer answered it first.
		let late = response(&remote, &header, &cursor, usize::MAX);
		assert!(matches!(sync.import(late), ImportResult::Continue));
	}

	/// A chunk the database refuses ends the sync at once: nothing is written and the cursor stays.
	#[test]
	fn refused_chunk_aborts_the_sync() {
		let (remote, header) = remote();
		let (client, mut sync) = syncing(&header);
		// Another target recorded under the sync's feet: the database refuses its chunks.
		begin_and_wait(&*client, other_target(&header)).unwrap();

		assert!(matches!(sync.import(response(&remote, &header, &[], 1)), ImportResult::Abort));
		assert!(!sync.is_complete());
		assert!(sync.next_request().start.is_empty(), "the cursor did not move");
		let untouched = ResumablePartialState {
			target: other_target(&header),
			cursor: vec![],
			complete: false,
		};
		assert_eq!(record(&client), untouched, "nothing was written");
	}

	/// `new` returns before the target is recorded: the client records it on another thread, after
	/// dropping the attempt an earlier run left. Until that thread has ended the sync reports a
	/// pending write and ignores responses. A target that cannot be recorded aborts the sync.
	#[test]
	fn target_is_recorded_on_another_thread() {
		let (remote, header) = remote();
		let (client, backend) = TestClientBuilder::new().set_no_genesis().build_with_backend();
		let client = Arc::new(client);
		begin_and_wait(&*client, other_target(&header)).unwrap();

		// The thread waits for the import lock, as it would be busy removing a large attempt.
		let import_lock = backend.get_import_lock().write();
		let mut sync = StateSync::new(client.clone(), header.clone(), None, None);
		assert!(sync.has_pending_write());
		assert!(sync.poll_pending_write().is_none(), "the thread has not ended");
		// Not even decoded: with nothing pending a missing proof is a bad response.
		let no_proof = StateResponse { entries: vec![], proof: vec![] };
		assert!(matches!(sync.import(no_proof), ImportResult::Continue), "ignored while pending");
		assert_eq!(record(&client).target, other_target(&header), "nothing is recorded yet");

		drop(import_lock);
		assert!(matches!(sync.wait_for_begin(), Some(ImportResult::Continue)));
		assert!(!sync.has_pending_write());
		assert_eq!(record(&client).target, target(&header), "the earlier attempt is replaced");
		let whole_state = response(&remote, &header, &[], usize::MAX);
		assert!(matches!(sync.import(whole_state), ImportResult::Import(_)));

		// A database that holds block state refuses any target.
		let mut sync = StateSync::new(Arc::new(remote), header, None, None);
		assert!(matches!(sync.wait_for_begin(), Some(ImportResult::Abort)));
		assert!(!sync.has_pending_write());
	}

	/// A sync dropped while the client's task still waits records nothing: the task finds its
	/// receiver gone and leaves the earlier attempt as it was.
	#[test]
	fn dropped_sync_records_nothing() {
		let (_, header) = remote();
		let (client, backend) = TestClientBuilder::new().set_no_genesis().build_with_backend();
		let client = Arc::new(client);
		begin_and_wait(&*client, other_target(&header)).unwrap();

		// The task waits for the import lock, and holds a backend of its own until it ends.
		let import_lock = backend.get_import_lock().write();
		let holders = Arc::strong_count(&backend);
		drop(StateSync::new(client.clone(), header.clone(), None, None));
		drop(import_lock);
		while Arc::strong_count(&backend) > holders {
			std::thread::yield_now();
		}
		assert_eq!(record(&client).target, other_target(&header), "the earlier attempt stays");
	}

	/// `new` records the target, `resume` never records again: it continues from the cursor the
	/// database holds. A record left after the final chunk hands out the target import, once.
	#[test]
	fn resume_continues_from_the_recorded_cursor() {
		let (remote, header) = remote();
		let (client, mut sync) = syncing(&header);
		let begun =
			ResumablePartialState { target: target(&header), cursor: vec![], complete: false };
		assert_eq!(record(&client), begun);
		assert!(matches!(sync.import(response(&remote, &header, &[], 1)), ImportResult::Continue));
		let interrupted = record(&client);
		assert!(!interrupted.cursor.is_empty());

		// A restart mid-download.
		let mut sync = StateSync::resume(client.clone(), interrupted.clone());
		assert_eq!(record(&client), interrupted, "nothing is recorded again");
		assert!(sync.take_target_import().is_none(), "the download is not complete");
		assert_eq!(sync.next_request().start, interrupted.cursor);
		let rest = response(&remote, &header, &interrupted.cursor, usize::MAX);
		assert!(matches!(sync.import(rest), ImportResult::Import(_)));

		// A restart after the final chunk, before the target import landed.
		let complete = record(&client);
		assert!(complete.complete);
		let mut sync = StateSync::resume(client, complete);
		assert!(sync.is_complete());
		assert_eq!(sync.progress().percentage, 100);
		assert!(sync.take_target_import().is_some_and(|block| block.hash == header.hash()));
		assert!(sync.take_target_import().is_none(), "handed out once");
	}
}
