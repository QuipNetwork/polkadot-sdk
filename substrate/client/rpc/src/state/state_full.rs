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

//! State API backend for full nodes.

use std::{
	collections::{HashMap, HashSet},
	marker::PhantomData,
	sync::Arc,
	time::Duration,
};

use super::{
	client_err,
	error::{Error, Result},
	utils::{spawn_blocking_with_timeout, IsTimedOut, ResponseBudget},
	ChildStateBackend, StateBackend,
};
use crate::{
	utils::{spawn_subscription_task, BoundedVecDeque, PendingSubscription},
	DenyUnsafe, MaxResponseSize, SubscriptionTaskExecutor,
};

use futures::{future, stream, StreamExt};
use jsonrpsee::{
	core::async_trait,
	types::{ErrorObject, SubscriptionId, SubscriptionPayload, SubscriptionResponse},
	PendingSubscriptionSink,
};
use sc_client_api::{
	Backend, BlockBackend, BlockchainEvents, CallExecutor, ExecutorProvider, ProofProvider,
	StorageProvider,
};
use sc_rpc_api::state::ReadProof;
use sc_tracing::block::TracingExecuteBlock;
use sp_api::{CallApiAt, Metadata, ProvideRuntimeApi};
use sp_blockchain::{
	CachedHeaderMetadata, Error as ClientError, HeaderBackend, HeaderMetadata,
	Result as ClientResult,
};
use sp_core::{
	storage::{
		ChildInfo, ChildType, PrefixedStorageKey, StorageChangeSet, StorageData, StorageKey,
	},
	traits::CallContext,
	Bytes,
};
use sp_runtime::traits::Block as BlockT;
use sp_version::RuntimeVersion;

/// The maximum time allowed for an RPC call when running without unsafe RPC enabled.
const MAXIMUM_SAFE_RPC_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Removes repeated keys, keeping the first occurrence of each.
fn dedup_keys(keys: Vec<StorageKey>) -> Vec<StorageKey> {
	let mut seen = HashSet::with_capacity(keys.len());
	keys.into_iter().filter(|key| seen.insert(key.clone())).collect()
}

/// Builds the read proof of `keys` at `block` from the proof nodes `prove` returns per key.
///
/// Fails as soon as the proof doesn't fit into `max_response_size`.
fn read_proof_within_budget<Block: BlockT, Nodes: IntoIterator<Item = Vec<u8>>>(
	block: Block::Hash,
	keys: Vec<StorageKey>,
	max_response_size: MaxResponseSize,
	mut prove: impl FnMut(&[u8]) -> ClientResult<Nodes>,
) -> Result<ReadProof<Block::Hash>> {
	let mut budget = ResponseBudget::new(max_response_size);
	let mut read_proof = ReadProof { at: block, proof: Vec::new() };
	let envelope_size =
		serde_json::to_vec(&read_proof).map_err(|e| Error::Client(Box::new(e)))?.len();
	budget.consume_bytes(envelope_size)?;

	// The proof of all keys is the union of the nodes of the proofs of the single keys.
	let mut nodes = HashSet::new();
	for key in dedup_keys(keys) {
		for node in prove(&key.0).map_err(client_err)? {
			if nodes.contains(&node) {
				continue;
			}
			// The comma separating the node from the previous one.
			budget.consume_bytes(if nodes.is_empty() { 0 } else { 1 })?;
			budget.consume_hex(&node)?;
			nodes.insert(node);
		}
	}

	read_proof.proof = nodes.into_iter().map(Into::into).collect();
	Ok(read_proof)
}

/// Ranges to query in `state_queryStorage`.
struct QueryStorageRange<Block: BlockT> {
	/// Hashes of all the blocks in the range.
	pub hashes: Vec<Block::Hash>,
}

/// State API backend for full nodes.
pub struct FullState<BE, Block: BlockT, Client> {
	client: Arc<Client>,
	executor: SubscriptionTaskExecutor,
	/// Proof-size-recording block executor; `None` on nodes that do not record proof size.
	execute_block: Option<Arc<dyn TracingExecuteBlock<Block>>>,
	_phantom: PhantomData<BE>,
}

impl<BE, Block: BlockT, Client> FullState<BE, Block, Client>
where
	BE: Backend<Block>,
	Client: StorageProvider<Block, BE>
		+ HeaderBackend<Block>
		+ BlockBackend<Block>
		+ HeaderMetadata<Block, Error = sp_blockchain::Error>,
	Block: BlockT + 'static,
{
	/// Create new state API backend for full nodes.
	pub fn new(
		client: Arc<Client>,
		executor: SubscriptionTaskExecutor,
		execute_block: Option<Arc<dyn TracingExecuteBlock<Block>>>,
	) -> Self {
		Self { client, executor, execute_block, _phantom: PhantomData }
	}

	/// Returns given block hash or best block hash if None is passed.
	fn block_or_best(&self, hash: Option<Block::Hash>) -> ClientResult<Block::Hash> {
		Ok(hash.unwrap_or_else(|| self.client.info().best_hash))
	}

	/// Validates block range.
	fn query_storage_range(
		&self,
		from: Block::Hash,
		to: Option<Block::Hash>,
	) -> Result<QueryStorageRange<Block>> {
		let to = self
			.block_or_best(to)
			.map_err(|e| invalid_block::<Block>(from, to, e.to_string()))?;

		let invalid_block_err =
			|e: ClientError| invalid_block::<Block>(from, Some(to), e.to_string());
		let from_meta = self.client.header_metadata(from).map_err(invalid_block_err)?;
		let to_meta = self.client.header_metadata(to).map_err(invalid_block_err)?;

		if from_meta.number > to_meta.number {
			return Err(invalid_block_range(
				&from_meta,
				&to_meta,
				"from number > to number".to_owned(),
			));
		}

		// check if we can get from `to` to `from` by going through parent_hashes.
		let from_number = from_meta.number;
		let hashes = {
			let mut hashes = vec![to_meta.hash];
			let mut last = to_meta.clone();
			while last.number > from_number {
				let header_metadata = self
					.client
					.header_metadata(last.parent)
					.map_err(|e| invalid_block_range::<Block>(&last, &to_meta, e.to_string()))?;
				hashes.push(header_metadata.hash);
				last = header_metadata;
			}
			if last.hash != from_meta.hash {
				return Err(invalid_block_range(
					&from_meta,
					&to_meta,
					"from and to are on different forks".to_owned(),
				));
			}
			hashes.reverse();
			hashes
		};

		Ok(QueryStorageRange { hashes })
	}

	/// Builds the initial notification of `state_subscribeStorage` from the values of `keys` at
	/// the best block.
	///
	/// Fails as soon as the notification doesn't fit into `max_response_size` or the read timed
	/// out.
	fn initial_storage_changes(
		client: &Client,
		keys: Vec<StorageKey>,
		method: &str,
		subscription: SubscriptionId,
		max_response_size: MaxResponseSize,
		is_timed_out: &IsTimedOut,
	) -> Result<StorageChangeSet<Block::Hash>> {
		let block = client.info().best_hash;
		let mut initial = StorageChangeSet { block, changes: Vec::new() };
		let mut budget = ResponseBudget::new(max_response_size);

		// The notification without any changes.
		let envelope = SubscriptionResponse::new(
			method.into(),
			SubscriptionPayload { subscription, result: &initial },
		);
		let envelope_size =
			serde_json::to_vec(&envelope).map_err(|e| Error::Client(Box::new(e)))?.len();
		budget.consume_bytes(envelope_size)?;
		// The commas between the changes.
		budget.consume_bytes(keys.len().saturating_sub(1))?;

		for key in keys {
			is_timed_out.check_if_timed_out().map_err(|e| Error::Client(Box::new(e)))?;
			budget.consume_bytes(b"[,]".len())?;
			budget.consume_hex(&key.0)?;
			let value = client.storage(block, &key).ok().flatten();
			budget.consume_value(value.as_ref())?;
			initial.changes.push((key, value));
		}

		Ok(initial)
	}

	/// Iterates through range.unfiltered_range and check each block for changes of keys' values.
	///
	/// Fails as soon as the changes don't fit into `budget`.
	fn query_storage_unfiltered(
		&self,
		range: &QueryStorageRange<Block>,
		keys: &[StorageKey],
		last_values: &mut HashMap<StorageKey, Option<StorageData>>,
		changes: &mut Vec<StorageChangeSet<Block::Hash>>,
		budget: &mut ResponseBudget,
	) -> Result<()> {
		for block_hash in &range.hashes {
			let mut block_changes = StorageChangeSet { block: *block_hash, changes: Vec::new() };
			for key in keys {
				let (has_changed, data) = {
					let curr_data = self.client.storage(*block_hash, key).map_err(client_err)?;
					match last_values.get(key) {
						Some(prev_data) => (curr_data != *prev_data, curr_data),
						None => (true, curr_data),
					}
				};
				if has_changed {
					budget.consume_bytes(b"[,]".len())?;
					budget.consume_hex(&key.0)?;
					budget.consume_value(data.as_ref())?;
					block_changes.changes.push((key.clone(), data.clone()));
				}
				last_values.insert(key.clone(), data);
			}
			if !block_changes.changes.is_empty() {
				changes.push(block_changes);
			}
		}
		Ok(())
	}
}

#[async_trait]
impl<BE, Block, Client> StateBackend<Block, Client> for FullState<BE, Block, Client>
where
	Block: BlockT + 'static,
	Block::Hash: Unpin,
	BE: Backend<Block> + 'static,
	Client: ExecutorProvider<Block>
		+ StorageProvider<Block, BE>
		+ ProofProvider<Block>
		+ HeaderBackend<Block>
		+ HeaderMetadata<Block, Error = sp_blockchain::Error>
		+ BlockchainEvents<Block>
		+ CallApiAt<Block>
		+ ProvideRuntimeApi<Block>
		+ BlockBackend<Block>
		+ Send
		+ Sync
		+ 'static,
	Client::Api: Metadata<Block>,
{
	fn call(
		&self,
		block: Option<Block::Hash>,
		method: String,
		call_data: Bytes,
	) -> std::result::Result<Bytes, Error> {
		self.block_or_best(block)
			.and_then(|block| {
				self.client
					.executor()
					.call(block, &method, &call_data, CallContext::Offchain)
					.map(Into::into)
			})
			.map_err(client_err)
	}

	// TODO: This is horribly broken; either remove it, or make it streaming.
	fn storage_keys(
		&self,
		block: Option<Block::Hash>,
		prefix: StorageKey,
	) -> std::result::Result<Vec<StorageKey>, Error> {
		// TODO: Remove the `.collect`.
		self.block_or_best(block)
			.and_then(|block| self.client.storage_keys(block, Some(&prefix), None))
			.map(|iter| iter.collect())
			.map_err(client_err)
	}

	// TODO: This is horribly broken; either remove it, or make it streaming.
	fn storage_pairs(
		&self,
		block: Option<Block::Hash>,
		prefix: StorageKey,
	) -> std::result::Result<Vec<(StorageKey, StorageData)>, Error> {
		// TODO: Remove the `.collect`.
		self.block_or_best(block)
			.and_then(|block| self.client.storage_pairs(block, Some(&prefix), None))
			.map(|iter| iter.collect())
			.map_err(client_err)
	}

	fn storage_keys_paged(
		&self,
		block: Option<Block::Hash>,
		prefix: Option<StorageKey>,
		count: u32,
		start_key: Option<StorageKey>,
	) -> std::result::Result<Vec<StorageKey>, Error> {
		self.block_or_best(block)
			.and_then(|block| self.client.storage_keys(block, prefix.as_ref(), start_key.as_ref()))
			.map(|iter| iter.take(count as usize).collect())
			.map_err(client_err)
	}

	fn storage(
		&self,
		block: Option<Block::Hash>,
		key: StorageKey,
	) -> std::result::Result<Option<StorageData>, Error> {
		self.block_or_best(block)
			.and_then(|block| self.client.storage(block, &key))
			.map_err(client_err)
	}

	async fn storage_size(
		&self,
		block: Option<Block::Hash>,
		key: StorageKey,
		deny_unsafe: DenyUnsafe,
	) -> std::result::Result<Option<u64>, Error> {
		let block = match self.block_or_best(block) {
			Ok(b) => b,
			Err(e) => return Err(client_err(e)),
		};

		let client = self.client.clone();
		let timeout = match deny_unsafe {
			DenyUnsafe::Yes => Some(MAXIMUM_SAFE_RPC_CALL_TIMEOUT),
			DenyUnsafe::No => None,
		};

		super::utils::spawn_blocking_with_timeout(timeout, move |is_timed_out| {
			// Does the key point to a concrete entry in the database?
			match client.storage(block, &key) {
				Ok(Some(d)) => return Ok(Ok(Some(d.0.len() as u64))),
				Err(e) => return Ok(Err(client_err(e))),
				Ok(None) => {},
			}

			// The key doesn't point to anything, so it's probably a prefix.
			let iter = match client.storage_keys(block, Some(&key), None).map_err(client_err) {
				Ok(iter) => iter,
				Err(e) => return Ok(Err(e)),
			};

			let mut sum = 0;
			for storage_key in iter {
				let value = client.storage(block, &storage_key).ok().flatten().unwrap_or_default();
				sum += value.0.len() as u64;

				is_timed_out.check_if_timed_out()?;
			}

			if sum > 0 {
				Ok(Ok(Some(sum)))
			} else {
				Ok(Ok(None))
			}
		})
		.await
		.map_err(|error| Error::Client(Box::new(error)))?
	}

	fn storage_hash(
		&self,
		block: Option<Block::Hash>,
		key: StorageKey,
	) -> std::result::Result<Option<Block::Hash>, Error> {
		self.block_or_best(block)
			.and_then(|block| self.client.storage_hash(block, &key))
			.map_err(client_err)
	}

	fn metadata(&self, block: Option<Block::Hash>) -> std::result::Result<Bytes, Error> {
		self.block_or_best(block).map_err(client_err).and_then(|block| {
			self.client
				.runtime_api()
				.metadata(block)
				.map(Into::into)
				.map_err(|e| Error::Client(Box::new(e)))
		})
	}

	fn runtime_version(
		&self,
		block: Option<Block::Hash>,
	) -> std::result::Result<RuntimeVersion, Error> {
		self.block_or_best(block).map_err(client_err).and_then(|block| {
			self.client
				.runtime_version_at(block, CallContext::Offchain)
				.map_err(|e| Error::Client(Box::new(e)))
		})
	}

	fn query_storage(
		&self,
		from: Block::Hash,
		to: Option<Block::Hash>,
		keys: Vec<StorageKey>,
		max_response_size: MaxResponseSize,
	) -> std::result::Result<Vec<StorageChangeSet<Block::Hash>>, Error> {
		let call_fn = move || {
			let range = self.query_storage_range(from, to)?;
			// Repeated keys don't change the result.
			let keys = dedup_keys(keys);
			let mut changes = Vec::new();
			let mut last_values = HashMap::new();
			let mut budget = ResponseBudget::new(max_response_size);
			self.query_storage_unfiltered(
				&range,
				&keys,
				&mut last_values,
				&mut changes,
				&mut budget,
			)?;
			Ok(changes)
		};
		call_fn()
	}

	fn query_storage_at(
		&self,
		keys: Vec<StorageKey>,
		at: Option<Block::Hash>,
		max_response_size: MaxResponseSize,
	) -> std::result::Result<Vec<StorageChangeSet<Block::Hash>>, Error> {
		let at = at.unwrap_or_else(|| self.client.info().best_hash);
		self.query_storage(at, Some(at), keys, max_response_size)
	}

	fn read_proof(
		&self,
		block: Option<Block::Hash>,
		keys: Vec<StorageKey>,
		max_response_size: MaxResponseSize,
	) -> std::result::Result<ReadProof<Block::Hash>, Error> {
		let block = self.block_or_best(block).map_err(client_err)?;
		read_proof_within_budget::<Block, _>(block, keys, max_response_size, |key| {
			self.client
				.read_proof(block, &mut std::iter::once(key))
				.map(|proof| proof.into_iter_nodes())
		})
	}

	fn subscribe_runtime_version(&self, pending: PendingSubscriptionSink) {
		let initial = match self
			.block_or_best(None)
			.and_then(|block| {
				self.client.runtime_version_at(block, CallContext::Offchain).map_err(Into::into)
			})
			.map_err(|e| Error::Client(Box::new(e)))
		{
			Ok(initial) => initial,
			Err(e) => {
				spawn_subscription_task(&self.executor, pending.reject(e));
				return;
			},
		};

		let mut previous_version = initial.clone();
		let client = self.client.clone();

		// A stream of new versions
		let version_stream = client
			.import_notification_stream()
			.filter(|n| future::ready(n.is_new_best))
			.filter_map(move |n| {
				let version = client
					.runtime_version_at(n.hash, CallContext::Offchain)
					.map_err(|e| Error::Client(Box::new(e)));

				match version {
					Ok(version) if version != previous_version => {
						previous_version = version.clone();
						future::ready(Some(version))
					},
					_ => future::ready(None),
				}
			});

		let stream = futures::stream::once(future::ready(initial)).chain(version_stream);
		spawn_subscription_task(
			&self.executor,
			PendingSubscription::from(pending).pipe_from_stream(stream, BoundedVecDeque::default()),
		);
	}

	fn subscribe_storage(
		&self,
		pending: PendingSubscriptionSink,
		keys: Option<Vec<StorageKey>>,
		deny_unsafe: DenyUnsafe,
		max_response_size: MaxResponseSize,
	) {
		if keys.is_none() {
			if let Err(err) = deny_unsafe.check_if_safe() {
				spawn_subscription_task(&self.executor, pending.reject(ErrorObject::from(err)));
				return;
			}
		}

		// Changes are notified once per key, also when the key was passed more than once.
		let keys = keys.map(dedup_keys);

		let stream = match self.client.storage_changes_notification_stream(keys.as_deref(), None) {
			Ok(stream) => stream,
			Err(blockchain_err) => {
				spawn_subscription_task(
					&self.executor,
					pending.reject(Error::Client(Box::new(blockchain_err))),
				);
				return;
			},
		};

		let client = self.client.clone();
		let method = pending.method_name().to_owned();
		let subscription = pending.subscription_id();
		let timeout = match deny_unsafe {
			DenyUnsafe::Yes => Some(MAXIMUM_SAFE_RPC_CALL_TIMEOUT),
			DenyUnsafe::No => None,
		};
		let initial = async move {
			// Without keys there is no initial notification.
			let Some(keys) = keys.filter(|keys| !keys.is_empty()) else { return Ok(None) };

			// Reading storage blocks, so it must not run on the async threads.
			spawn_blocking_with_timeout(timeout, move |is_timed_out| {
				Ok(Self::initial_storage_changes(
					&client,
					keys,
					&method,
					subscription,
					max_response_size,
					&is_timed_out,
				))
			})
			.await
			.map_err(|e| Error::Client(Box::new(e)))?
			.map(Some)
		};

		let storage_stream = stream.map(|storage_notif| StorageChangeSet {
			block: storage_notif.block,
			changes: storage_notif
				.changes
				.iter()
				.filter_map(|(o_sk, k, v)| o_sk.is_none().then(|| (k.clone(), v.cloned())))
				.collect(),
		});

		spawn_subscription_task(&self.executor, async move {
			let initial = match initial.await {
				Ok(initial) => initial,
				Err(err) => return pending.reject(err).await,
			};
			let stream = stream::iter(initial)
				.chain(storage_stream)
				.filter(|storage| future::ready(!storage.changes.is_empty()));

			PendingSubscription::from(pending)
				.pipe_from_stream(stream, BoundedVecDeque::default())
				.await
		});
	}

	fn trace_block(
		&self,
		block: Block::Hash,
		targets: Option<String>,
		storage_keys: Option<String>,
		methods: Option<String>,
	) -> std::result::Result<sp_rpc::tracing::TraceBlockResponse, Error> {
		sc_tracing::block::BlockExecutor::new(
			self.client.clone(),
			block,
			targets,
			storage_keys,
			methods,
			self.execute_block.clone(),
		)
		.trace_block()
		.map_err(|e| invalid_block::<Block>(block, None, e.to_string()))
	}

	fn call_recorded(
		&self,
		block: Block::Hash,
		method: String,
		call_data: Bytes,
	) -> std::result::Result<Bytes, Error> {
		let execute_block = self.execute_block.as_ref().ok_or(Error::CallRecordedUnsupported)?;
		execute_block
			.call_recorded(block, &method, &call_data.0)
			.map(Into::into)
			.map_err(|e| match e {
				sp_blockchain::Error::Application(ref inner)
					if inner
						.downcast_ref::<sc_tracing::block::CallRecordedUnsupported>()
						.is_some() =>
				{
					Error::CallRecordedUnsupported
				},
				e => Error::Client(Box::new(e)),
			})
	}
}

impl<BE, Block, Client> ChildStateBackend<Block, Client> for FullState<BE, Block, Client>
where
	Block: BlockT + 'static,
	BE: Backend<Block> + 'static,
	Client: ExecutorProvider<Block>
		+ StorageProvider<Block, BE>
		+ ProofProvider<Block>
		+ HeaderBackend<Block>
		+ BlockBackend<Block>
		+ HeaderMetadata<Block, Error = sp_blockchain::Error>
		+ BlockchainEvents<Block>
		+ CallApiAt<Block>
		+ ProvideRuntimeApi<Block>
		+ Send
		+ Sync
		+ 'static,
	Client::Api: Metadata<Block>,
{
	fn read_child_proof(
		&self,
		block: Option<Block::Hash>,
		storage_key: PrefixedStorageKey,
		keys: Vec<StorageKey>,
		max_response_size: MaxResponseSize,
	) -> std::result::Result<ReadProof<Block::Hash>, Error> {
		let child_info = match ChildType::from_prefixed_key(&storage_key) {
			Some((ChildType::ParentKeyId, storage_key)) => ChildInfo::new_default(storage_key),
			None => return Err(client_err(sp_blockchain::Error::InvalidChildStorageKey)),
		};
		let block = self.block_or_best(block).map_err(client_err)?;
		read_proof_within_budget::<Block, _>(block, keys, max_response_size, |key| {
			self.client
				.read_child_proof(block, &child_info, &mut std::iter::once(key))
				.map(|proof| proof.into_iter_nodes())
		})
	}

	fn storage_keys(
		&self,
		block: Option<Block::Hash>,
		storage_key: PrefixedStorageKey,
		prefix: StorageKey,
	) -> std::result::Result<Vec<StorageKey>, Error> {
		// TODO: Remove the `.collect`.
		self.block_or_best(block)
			.and_then(|block| {
				let child_info = match ChildType::from_prefixed_key(&storage_key) {
					Some((ChildType::ParentKeyId, storage_key)) => {
						ChildInfo::new_default(storage_key)
					},
					None => return Err(sp_blockchain::Error::InvalidChildStorageKey),
				};
				self.client.child_storage_keys(block, child_info, Some(&prefix), None)
			})
			.map(|iter| iter.collect())
			.map_err(client_err)
	}

	fn storage_keys_paged(
		&self,
		block: Option<Block::Hash>,
		storage_key: PrefixedStorageKey,
		prefix: Option<StorageKey>,
		count: u32,
		start_key: Option<StorageKey>,
	) -> std::result::Result<Vec<StorageKey>, Error> {
		self.block_or_best(block)
			.and_then(|block| {
				let child_info = match ChildType::from_prefixed_key(&storage_key) {
					Some((ChildType::ParentKeyId, storage_key)) => {
						ChildInfo::new_default(storage_key)
					},
					None => return Err(sp_blockchain::Error::InvalidChildStorageKey),
				};
				self.client.child_storage_keys(
					block,
					child_info,
					prefix.as_ref(),
					start_key.as_ref(),
				)
			})
			.map(|iter| iter.take(count as usize).collect())
			.map_err(client_err)
	}

	fn storage(
		&self,
		block: Option<Block::Hash>,
		storage_key: PrefixedStorageKey,
		key: StorageKey,
	) -> std::result::Result<Option<StorageData>, Error> {
		self.block_or_best(block)
			.and_then(|block| {
				let child_info = match ChildType::from_prefixed_key(&storage_key) {
					Some((ChildType::ParentKeyId, storage_key)) => {
						ChildInfo::new_default(storage_key)
					},
					None => return Err(sp_blockchain::Error::InvalidChildStorageKey),
				};
				self.client.child_storage(block, &child_info, &key)
			})
			.map_err(client_err)
	}

	fn storage_entries(
		&self,
		block: Option<Block::Hash>,
		storage_key: PrefixedStorageKey,
		keys: Vec<StorageKey>,
		max_response_size: MaxResponseSize,
	) -> std::result::Result<Vec<Option<StorageData>>, Error> {
		let child_info = if let Some((ChildType::ParentKeyId, storage_key)) =
			ChildType::from_prefixed_key(&storage_key)
		{
			Arc::new(ChildInfo::new_default(storage_key))
		} else {
			return Err(client_err(sp_blockchain::Error::InvalidChildStorageKey));
		};
		let block = self.block_or_best(block).map_err(client_err)?;
		let client = self.client.clone();
		let mut budget = ResponseBudget::new(max_response_size);
		// The brackets of the result and the commas between its entries.
		budget.consume_bytes(b"[]".len() + keys.len().saturating_sub(1))?;

		keys.into_iter()
			.map(move |key| {
				let value =
					client.clone().child_storage(block, &child_info, &key).map_err(client_err)?;
				budget.consume_value(value.as_ref())?;
				Ok(value)
			})
			.collect()
	}

	fn storage_hash(
		&self,
		block: Option<Block::Hash>,
		storage_key: PrefixedStorageKey,
		key: StorageKey,
	) -> std::result::Result<Option<Block::Hash>, Error> {
		self.block_or_best(block)
			.and_then(|block| {
				let child_info = match ChildType::from_prefixed_key(&storage_key) {
					Some((ChildType::ParentKeyId, storage_key)) => {
						ChildInfo::new_default(storage_key)
					},
					None => return Err(sp_blockchain::Error::InvalidChildStorageKey),
				};
				self.client.child_storage_hash(block, &child_info, &key)
			})
			.map_err(client_err)
	}
}

fn invalid_block_range<B: BlockT>(
	from: &CachedHeaderMetadata<B>,
	to: &CachedHeaderMetadata<B>,
	details: String,
) -> Error {
	let to_string = |h: &CachedHeaderMetadata<B>| format!("{} ({:?})", h.number, h.hash);

	Error::InvalidBlockRange { from: to_string(from), to: to_string(to), details }
}

fn invalid_block<B: BlockT>(from: B::Hash, to: Option<B::Hash>, details: String) -> Error {
	Error::InvalidBlockRange { from: format!("{:?}", from), to: format!("{:?}", to), details }
}
