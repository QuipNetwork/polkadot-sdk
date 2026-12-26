// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// Cumulus is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// Cumulus is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with Cumulus. If not, see <https://www.gnu.org/licenses/>.

use super::{
	message::{CollationParts, CollatorMessage, CollatorMessageBuilder},
	resubmission::resolve_session,
};
use crate::{
	collator::{self as collator_util, BuildBlockAndImportParams, Collator, SlotClaim},
	collators::{
		check_validation_code_or_log,
		slot_based::{
			relay_chain_data_cache::RelayChainDataCache,
			scheduling::{SchedulingInfo, SchedulingProofBuilder},
			slot_timer::{SlotInfo, SlotTimer},
		},
		BackingGroupConnectionHelper, RelayHash, RelayParentData,
	},
	LOG_TARGET,
};
use codec::{Codec, Encode};
use cumulus_client_collator::service::ServiceInterface as CollatorServiceInterface;
use cumulus_client_consensus_common::{
	self as consensus_common, fetch_included_from_relay_chain, get_relay_slot,
	has_runtime_upgrade_digest, ParachainBlockImportMarker, ParentSearchParams,
};
use cumulus_client_proof_size_recording::prepare_proof_size_recording_aux_data;
use cumulus_client_resubmission_store::prepare_resubmission_aux_data;
use cumulus_primitives_aura::{AuraUnincludedSegmentApi, Slot};
use cumulus_primitives_core::{
	BlockBundleInfo, ClaimQueueOffset, CoreInfo, CoreSelector, CumulusDigestItem,
	PersistedValidationData, RelayBlockIdentifier, RelayParentOffsetApi, SchedulingV3EnabledApi,
	TargetBlockRate,
};
use cumulus_relay_chain_interface::RelayChainInterface;
use futures::prelude::*;
use polkadot_primitives::{Block as RelayBlock, CoreIndex, Header as RelayHeader, Id as ParaId};
use sc_client_api::{backend::AuxStore, BlockBackend, BlockOf, UsageProvider};
use sc_consensus::BlockImport;
use sc_consensus_aura::SlotDuration;
use sc_network_types::PeerId;
use sp_api::{ApiExt, ApiRef, CallContext, ProofRecorder, ProvideRuntimeApi, StorageProof};
use sp_application_crypto::AppPublic;
use sp_block_builder::BlockBuilder;
use sp_blockchain::HeaderBackend;
use sp_consensus::Environment;
use sp_consensus_aura::AuraApi;
use sp_core::crypto::Pair;
use sp_externalities::Extensions;
use sp_inherents::CreateInherentDataProviders;
use sp_keystore::KeystorePtr;
use sp_runtime::{
	traits::{Block as BlockT, HashingFor, Header as HeaderT, Member},
	Saturating,
};
use sp_trie::{
	proof_size_extension::{ProofSizeExt, RecordingProofSizeProvider},
	recorder::IgnoredNodes,
};
use std::{
	collections::{HashMap, VecDeque},
	marker::PhantomData,
	sync::Arc,
	time::{Duration, Instant},
};

/// Parameters for [`run_block_builder`].
pub struct BuilderTaskParams<
	Block: BlockT,
	BI,
	CIDP,
	Client,
	Backend,
	RelayClient,
	CHP,
	Proposer,
	CS,
> {
	/// Inherent data providers. Only non-consensus inherent data should be provided, i.e.
	/// the timestamp, slot, and paras inherents should be omitted, as they are set by this
	/// collator.
	pub create_inherent_data_providers: CIDP,
	/// Used to actually import blocks.
	pub block_import: BI,
	/// The underlying para client.
	pub para_client: Arc<Client>,
	/// The para client's backend, used to access the database.
	pub para_backend: Arc<Backend>,
	/// A handle to the relay-chain client.
	pub relay_client: RelayClient,
	/// A validation code hash provider, used to get the current validation code hash.
	pub code_hash_provider: CHP,
	/// The underlying keystore, which should contain Aura consensus keys.
	pub keystore: KeystorePtr,
	/// The collator network peer id.
	pub collator_peer_id: PeerId,
	/// The para's ID.
	pub para_id: ParaId,
	/// The proposer for building blocks.
	pub proposer: Proposer,
	/// The generic collator service used to plug into this consensus engine.
	pub collator_service: CS,
	/// Channel to send built blocks to the collation task.
	pub collator_sender: sc_utils::mpsc::TracingUnboundedSender<CollatorMessage<Block>>,
	/// Slot duration of the relay chain.
	pub relay_chain_slot_duration: Duration,
	/// Offset all time operations by this duration.
	///
	/// This is a time quantity that is subtracted from the actual timestamp when computing
	/// the time left to enter a new slot. In practice, this *left-shifts* the clock time with the
	/// intent to keep our "clock" slightly behind the relay chain one and thus reducing the
	/// likelihood of encountering unfavorable notification arrival timings (i.e. we don't want to
	/// wait for relay chain notifications because we woke up too early).
	pub slot_offset: Duration,
	/// The maximum percentage of the maximum PoV size that the collator can use.
	/// It will be removed once https://github.com/paritytech/polkadot-sdk/issues/6020 is fixed.
	pub max_pov_percentage: Option<u32>,
}

/// Call context for the runtime queries that shape the candidate.
///
/// Resolves `:pending_code`, the blob the proposer executes and `ValidationCodeHashProvider` names.
/// The default offchain context sees `:code` only, shaping the candidate from the outgoing runtime.
const BLOCK_PRODUCTION_CONTEXT: CallContext = CallContext::Onchain { import: false };

/// A runtime API handle set to [`BLOCK_PRODUCTION_CONTEXT`].
fn onchain_runtime_api<Block: BlockT, Client>(para_client: &Client) -> ApiRef<'_, Client::Api>
where
	Client: ProvideRuntimeApi<Block>,
	Client::Api: ApiExt<Block>,
{
	let mut api = para_client.runtime_api();
	api.set_call_context(BLOCK_PRODUCTION_CONTEXT);
	api
}

/// The scheduling values that shape the candidate, read from the runtime executing the block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SchedulingParams {
	v3_enabled: bool,
	relay_parent_offset: u32,
}

impl SchedulingParams {
	/// Read the [`SchedulingParams`] from the runtime that will execute the block.
	///
	/// Must be read at the parent we build on, not the best head: the two straddle a runtime
	/// upgrade whenever `find_parent` walks back into an unbackable segment.
	fn at<Block: BlockT, Client>(para_client: &Client, at: Block::Hash) -> Self
	where
		Client: ProvideRuntimeApi<Block>,
		Client::Api: SchedulingV3EnabledApi<Block> + RelayParentOffsetApi<Block> + ApiExt<Block>,
	{
		Self {
			v3_enabled: v3_enabled_at(para_client, at),
			relay_parent_offset: onchain_runtime_api(para_client)
				.relay_parent_offset(at)
				.unwrap_or_default(),
		}
	}
}

/// Whether the runtime at `at` has scheduling V3 enabled, i.e. whether its children run under V3.
fn v3_enabled_at<Block: BlockT, Client>(para_client: &Client, at: Block::Hash) -> bool
where
	Client: ProvideRuntimeApi<Block>,
	Client::Api: SchedulingV3EnabledApi<Block> + ApiExt<Block>,
{
	onchain_runtime_api(para_client)
		.scheduling_v3_enabled(at)
		.unwrap_or_else(|error| {
			tracing::debug!(target: LOG_TARGET, ?error, ?at, "Failed to read V3 status.");
			// V2 is the conservative reading: the parent search never resubmits such blocks.
			false
		})
}

/// Everything the builder needs for one slot, all derived from a single [`SchedulingParams`].
struct BuildingPrerequisites<Block: BlockT> {
	/// The relay block the candidate is scheduled at.
	scheduling_parent_header: RelayHeader,
	/// Whether scheduling V3 applies to this candidate.
	v3_enabled: bool,
	/// Distance from the scheduling parent down to the relay parent.
	relay_parent_offset: u32,
	/// The relay parent and the descendants linking it to the scheduling parent.
	relay_parent_data: RelayParentData,
	/// The parent to build on. Settled by the parent search in the first phase, against the para
	/// best head's parameters, and kept as-is when the second phase re-derives the context.
	best_parent_header: Block::Header,
	/// The parablocks above the relay-known head up to `best_parent_header`, oldest first: this
	/// slot's resubmission candidates.
	resubmittable_headers: Vec<Block::Header>,
	/// The included header at the execution context, i.e. at `relay_parent_data`'s relay parent.
	/// Follows whichever phase settled that context: the second one whenever the build parent's
	/// `v3_enabled` or `relay_parent_offset` disagree with the para best head's, since the first
	/// phase then took it at a scheduling parent we no longer build against.
	included_header_at_execution: Block::Header,
}

/// Whether the parachain block `para_header` was built on `relay_parent`.
///
/// Returns `false` when the header carries no relay-parent digest, leaving callers to treat an
/// unknown relay parent as "advanced".
fn is_built_on_relay_parent<Header: HeaderT>(
	relay_parent: &RelayHeader,
	para_header: &Header,
) -> bool {
	match CumulusDigestItem::find_relay_block_identifier(para_header.digest()) {
		Some(RelayBlockIdentifier::ByHash(hash)) => hash == relay_parent.hash(),
		// `parachain-system` currently emits the storage root rather than the hash. The relay
		// storage root identifies a block uniquely unless the relay author equivocated.
		Some(RelayBlockIdentifier::ByStorageRoot { storage_root, block_number }) => {
			storage_root == *relay_parent.state_root() && block_number == *relay_parent.number()
		},
		None => false,
	}
}

/// The relay chain context `params` imply: the scheduling parent, whether V3 applies to it, and the
/// relay parent with its descendants.
async fn derive_relay_context<RelayClient>(
	relay_client: &RelayClient,
	relay_chain_data_cache: &mut RelayChainDataCache<RelayClient>,
	scheduling_info: &mut SchedulingInfo<RelayClient>,
	params: SchedulingParams,
	slot: Slot,
) -> Option<(RelayHeader, bool, RelayParentData)>
where
	RelayClient: RelayChainInterface + 'static,
{
	let Some((scheduling_parent_header, v3_enabled)) = scheduling_info
		.wait_for_scheduling_parent(relay_chain_data_cache, params.v3_enabled, slot)
		.await
	else {
		tracing::warn!(target: LOG_TARGET, "Unable to fetch the scheduling parent hash.");
		return None;
	};

	let max_relay_parent_session_age = if v3_enabled {
		relay_client
			.max_relay_parent_session_age(scheduling_parent_header.hash())
			.await
			.unwrap_or(0)
	} else {
		0
	};

	let Ok(Some(relay_parent_data)) = offset_relay_parent_find_descendants(
		relay_chain_data_cache,
		scheduling_parent_header.clone(),
		params.relay_parent_offset,
		max_relay_parent_session_age,
	)
	.await
	else {
		return None;
	};

	Some((scheduling_parent_header, v3_enabled, relay_parent_data))
}

/// Environment shared by the block-builder phases; groups the clients, caches, and per-task
/// state so phase helpers don't re-declare the task's generics.
struct BuilderEnv<Block: BlockT, P, Client, Backend, RelayClient: RelayChainInterface + Clone> {
	para_client: Arc<Client>,
	para_backend: Arc<Backend>,
	relay_client: RelayClient,
	keystore: KeystorePtr,
	para_id: ParaId,
	relay_chain_slot_duration: Duration,
	slot_offset: Duration,
	max_pov_percentage: Option<u32>,
	slot_timer: SlotTimer,
	relay_chain_data_cache: RelayChainDataCache<RelayClient>,
	scheduling_info: SchedulingInfo<RelayClient>,
	connection_helper: BackingGroupConnectionHelper,
	_phantom: PhantomData<(Block, P)>,
}

/// Everything resolved for one slot iteration, up to a successful slot claim.
struct SlotContext<Block: BlockT, Pub> {
	v3_enabled: bool,
	scheduling_parent_header: RelayHeader,
	relay_parent_offset: u32,
	relay_parent_data: RelayParentData,
	resubmittable_headers: Vec<Block::Header>,
	included_header_at_execution: Block::Header,
	initial_parent_header: Block::Header,
	para_slot_duration: SlotDuration,
	para_slot: SlotInfo,
	max_pov_size: u32,
	allowed_pov_size: usize,
	relay_slot: Slot,
	slot_claim: SlotClaim<Pub>,
}

impl<Block: BlockT, Pub> SlotContext<Block, Pub> {
	/// The relay parent header, borrowed from `relay_parent_data`.
	fn relay_parent(&self) -> &RelayHeader {
		self.relay_parent_data.relay_parent()
	}
}

// Alias that explains what is stored in the hashmap.
type PerSelectorResubmittableHeaders<Block> = HashMap<u32, Vec<<Block as BlockT>::Header>>;

/// The core/blocks plan for one slot: scheduled cores, per-core block counts, and the per-core
/// buckets of resubmittable headers.
struct CorePlan<Block: BlockT> {
	cores: Cores,
	blocks_per_cores: Vec<u32>,
	number_of_blocks: u32,
	block_time: Duration,
	resubmittable_headers: PerSelectorResubmittableHeaders<Block>,
}

impl<Block, P, Client, Backend, RelayClient> BuilderEnv<Block, P, Client, Backend, RelayClient>
where
	Block: BlockT,
	Client: ProvideRuntimeApi<Block>
		+ UsageProvider<Block>
		+ BlockOf
		+ AuxStore
		+ HeaderBackend<Block>
		+ BlockBackend<Block>
		+ Send
		+ Sync
		+ 'static,
	Client::Api: AuraApi<Block, P::Public>
		+ RelayParentOffsetApi<Block>
		+ AuraUnincludedSegmentApi<Block>
		+ TargetBlockRate<Block>
		+ BlockBuilder<Block>
		+ cumulus_primitives_core::KeyToIncludeInRelayProof<Block>
		+ SchedulingV3EnabledApi<Block>,
	Backend: sc_client_api::Backend<Block> + 'static,
	RelayClient: RelayChainInterface + Clone + 'static,
	P: Pair + Send + Sync + 'static,
	P::Public: AppPublic + Member + Codec,
	P::Signature: TryFrom<Vec<u8>> + Member + Codec,
{
	/// Fetch the included header at the execution context, i.e. at `relay_parent_hash`.
	///
	/// The runtime does the matching unincluded-segment checks in the `set_validation_data`
	/// inherent, using the same relay parent context.
	///
	/// Takes `&mut self` although nothing is mutated: a shared borrow held across the await
	/// would require the whole env — including the best-block stream — to be `Sync`.
	async fn included_header_at_execution(
		&mut self,
		relay_parent_hash: RelayHash,
	) -> Option<Block::Header> {
		match fetch_included_from_relay_chain(
			&self.relay_client,
			&*self.para_backend,
			relay_parent_hash,
			self.para_id,
		)
		.await
		{
			Ok(Some((header, _))) => Some(header),
			Ok(None) => {
				tracing::error!(
					target: LOG_TARGET,
					"Failed to fetch the included header at execution from the relay chain."
				);
				None
			},
			Err(error) => {
				tracing::error!(
					target: LOG_TARGET,
					?error,
					"Failed to fetch the included header at execution from the relay chain."
				);
				None
			},
		}
	}

	/// The claim-queue offset for this slot's lookup.
	///
	/// V3 looks up at the scheduling parent (fresh RC tip), so the offset is just
	/// `max_claim_queue_offset`. V1/V2 look up at the relay parent, which is
	/// `relay_parent_offset` blocks behind the tip, so the offset compensates for that.
	/// `max_claim_queue_offset` defaults to 2 (V3) or 0 (V1/V2) for backwards compatibility
	/// when the runtime API is not implemented.
	fn claim_queue_offset(&self, cx: &SlotContext<Block, P::Public>) -> u32 {
		let max_claim_queue_offset = onchain_runtime_api(&*self.para_client)
			.max_claim_queue_offset(cx.initial_parent_header.hash())
			.map(|offset| offset as u32);
		if cx.v3_enabled {
			max_claim_queue_offset.unwrap_or(2)
		} else {
			cx.relay_parent_offset + max_claim_queue_offset.unwrap_or(0)
		}
	}

	/// The PoV size budget for a block: `max_pov_percentage` of the maximum, defaulting to 85%.
	fn allowed_pov_size(&self, max_pov_size: u32) -> usize {
		let allowed_pov_size = if let Some(max_pov_percentage) = self.max_pov_percentage {
			max_pov_size * max_pov_percentage / 100
		} else {
			// Set the block limit to 85% of the maximum PoV size.
			//
			// Once https://github.com/paritytech/polkadot-sdk/issues/6020 issue is
			// fixed, this should be removed.
			max_pov_size * 85 / 100
		};
		allowed_pov_size as usize
	}

	/// Refresh the backing-group connections for the authorities at `parent`, logging on failure.
	async fn update_backing_connections(&mut self, slot: Slot, parent: Block::Hash) {
		match onchain_runtime_api(&*self.para_client).authorities(parent) {
			Ok(authorities) => self.connection_helper.update::<P>(slot, &authorities).await,
			Err(error) => tracing::warn!(
				target: LOG_TARGET,
				?error,
				"Failed to fetch authorities for backing-group connections.",
			),
		}
	}

	/// Derive the [`BuildingPrerequisites`] for the current slot. `None` means the slot is skipped.
	///
	/// The relay chain context follows the [`SchedulingParams`] of the runtime that executes the
	/// block, which is only known once the parent is settled. So the first phase derives the
	/// context from the para best head in order to run the parent search, and the second
	/// re-derives it from the chosen parent whenever the two disagree, keeping the parent the
	/// first phase settled on.
	async fn building_prerequisites(&mut self, slot: Slot) -> Option<BuildingPrerequisites<Block>> {
		let best_hash = self.para_client.info().best_hash;
		let best_params = SchedulingParams::at(&*self.para_client, best_hash);

		let (scheduling_parent_header, v3_enabled, relay_parent_data) = derive_relay_context(
			&self.relay_client,
			&mut self.relay_chain_data_cache,
			&mut self.scheduling_info,
			best_params,
			slot,
		)
		.await?;

		let search_params = ParentSearchParams::new(
			v3_enabled,
			scheduling_parent_header.hash(),
			relay_parent_data.relay_parent().hash(),
		);
		let parent_search_result = crate::collators::find_parent(
			&self.relay_client,
			&*self.para_backend,
			self.para_id,
			search_params,
			// Per block from the para runtime: the relay enables the V3 node feature earlier.
			|hash| v3_enabled_at(&*self.para_client, hash),
			|parent| {
				// Never build on a "middle block" that isn't the last block in a core. Without the
				// digest we run in compatibility mode and all parents are valid.
				CumulusDigestItem::is_last_block_in_core(parent.digest()).unwrap_or(true)
			},
		)
		.await?;

		let build_parent_hash = parent_search_result.best_parent_header.hash();
		let build_params = SchedulingParams::at(&*self.para_client, build_parent_hash);
		let build_parent_agrees = build_parent_hash == best_hash || build_params == best_params;

		let (scheduling_parent_header, v3_enabled, relay_parent_offset, relay_parent_data) =
			if build_parent_agrees {
				(
					scheduling_parent_header,
					v3_enabled,
					best_params.relay_parent_offset,
					relay_parent_data,
				)
			} else {
				tracing::info!(
					target: LOG_TARGET,
					best = ?best_hash,
					?build_parent_hash,
					"Build parent's runtime disagrees with the para best's, re-deriving the relay \
					chain context from the build parent.",
				);

				let (scheduling_parent_header, v3_enabled, relay_parent_data) =
					derive_relay_context(
						&self.relay_client,
						&mut self.relay_chain_data_cache,
						&mut self.scheduling_info,
						build_params,
						slot,
					)
					.await?;

				(
					scheduling_parent_header,
					v3_enabled,
					build_params.relay_parent_offset,
					relay_parent_data,
				)
			};

		let best_parent_header = parent_search_result.best_parent_header;
		// The whole resubmittable prefix is adopted here and later resubmitted under the tip's
		// claimed author.
		// TODO(https://github.com/paritytech/polkadot-sdk/issues/13631): across an aura authority-set
		// change, a block built by the old set cannot be resubmitted by the new set, because its
		// PVF checks the scheduling signature against the old authorities and the current slot.
		let resubmittable_headers = parent_search_result.resubmittable_segment;

		// Building on a parent that already sits on our relay parent would put two blocks on the
		// same one, so the prerequisites are not met for this slot.
		if is_built_on_relay_parent(relay_parent_data.relay_parent(), &best_parent_header) {
			tracing::debug!(
				target: LOG_TARGET,
				relay_parent = ?relay_parent_data.relay_parent().hash(),
				relay_parent_num = %relay_parent_data.relay_parent().number(),
				parent = ?best_parent_header.hash(),
				"Relay parent did not advance past the parent block's, skipping slot."
			);
			return None;
		}

		// The parent search's snapshot of the included head only holds while its own context
		// survives, and only for V2, whose scheduling parent is the relay parent the block
		// executes against. Otherwise take it at the settled relay parent.
		let included_header_at_execution = if build_parent_agrees && !v3_enabled {
			parent_search_result.included_at_scheduling
		} else {
			self.included_header_at_execution(relay_parent_data.relay_parent().hash())
				.await?
		};

		Some(BuildingPrerequisites {
			scheduling_parent_header,
			v3_enabled,
			relay_parent_offset,
			relay_parent_data,
			best_parent_header,
			resubmittable_headers,
			included_header_at_execution,
		})
	}

	/// Resolve everything needed to author in the current slot, up to a successful slot claim.
	/// Returns `None` when this slot should be skipped.
	async fn prepare_slot(&mut self, slot: Slot) -> Option<SlotContext<Block, P::Public>> {
		// The relay chain context and the parent to build on. Reads the scheduling parameters from
		// the runtime that will execute the block, so unlike a plain read at the para best head
		// this stays correct when a runtime upgrade rides in on an unincluded candidate.
		let BuildingPrerequisites {
			scheduling_parent_header,
			v3_enabled,
			relay_parent_offset,
			relay_parent_data,
			best_parent_header,
			resubmittable_headers,
			included_header_at_execution,
		} = self.building_prerequisites(slot).await?;

		// Set after the derive: a context re-derived from the build parent's runtime can flip
		// `v3_enabled`, and the timer offset must follow the final value.
		self.slot_timer.set_offset_by_scheduling_version(v3_enabled, self.slot_offset);

		let relay_parent_header = relay_parent_data.relay_parent();
		let relay_parent_hash = relay_parent_header.hash();

		let initial_parent_hash = best_parent_header.hash();
		let initial_parent_header = best_parent_header;
		let unincluded_segment_len_at_execution = initial_parent_header
			.number()
			.saturating_sub(*included_header_at_execution.number());

		let Ok(para_slot_duration) =
			crate::slot_duration_at(&*self.para_client, initial_parent_hash)
		else {
			tracing::error!(target: LOG_TARGET, "Failed to fetch slot duration from runtime.");
			return None;
		};

		// Use the slot calculated from the relay parent.
		let para_slot = adjust_para_to_relay_parent_slot(
			relay_parent_data.relay_parent(),
			self.relay_chain_slot_duration,
			para_slot_duration,
		)?;

		let max_pov_size = self
			.relay_chain_data_cache
			.get_by_hash(relay_parent_hash)
			.await
			.map(|d| d.max_pov_size)
			.ok()?;

		let allowed_pov_size = self.allowed_pov_size(max_pov_size);

		let relay_slot = get_relay_slot(relay_parent_header)?;

		let included_hash_at_execution = included_header_at_execution.hash();

		self.update_backing_connections(para_slot.slot, initial_parent_hash).await;

		let Some(slot_claim) = crate::collators::claim_slot::<_, _, P>(
			para_slot.slot,
			para_slot.timestamp,
			initial_parent_hash,
			&*self.para_client,
			&self.keystore,
		)
		.await
		else {
			tracing::debug!(
				target: LOG_TARGET,
				?unincluded_segment_len_at_execution,
				relay_parent = ?relay_parent_hash,
				relay_parent_num = %relay_parent_header.number(),
				?included_hash_at_execution,
				included_num_at_execution = %included_header_at_execution.number(),
				initial_parent = ?initial_parent_hash,
				slot = ?para_slot.slot,
				"Not eligible to claim slot."
			);
			return None;
		};

		tracing::debug!(
			target: LOG_TARGET,
			?unincluded_segment_len_at_execution,
			relay_parent = ?relay_parent_hash,
			relay_parent_num = %relay_parent_header.number(),
			relay_parent_offset,
			?included_hash_at_execution,
			included_num_at_execution = %included_header_at_execution.number(),
			initial_parent = ?initial_parent_hash,
			slot = ?para_slot.slot,
			"Claiming slot."
		);

		Some(SlotContext {
			v3_enabled,
			scheduling_parent_header,
			relay_parent_offset,
			relay_parent_data,
			resubmittable_headers,
			included_header_at_execution,
			initial_parent_header,
			para_slot_duration,
			para_slot,
			max_pov_size,
			allowed_pov_size,
			relay_slot,
			slot_claim,
		})
	}

	/// Resolve the claim queue and plan this slot's core usage: which cores, how many blocks per
	/// core, and the per-core buckets of resubmittable headers. `Ok(None)` skips the
	/// slot, `Err(())` is fatal.
	async fn plan_cores(
		&mut self,
		cx: &SlotContext<Block, P::Public>,
	) -> Result<Option<CorePlan<Block>>, ()> {
		let initial_parent_hash = cx.initial_parent_header.hash();
		let claim_queue_offset = self.claim_queue_offset(cx);
		// V3 looks up at the scheduling parent (fresh RC tip); V1/V2 at the relay parent.
		let claim_queue_relay_block =
			if cx.v3_enabled { &cx.scheduling_parent_header } else { cx.relay_parent() };
		let mut cores = match determine_cores(
			&mut self.relay_chain_data_cache,
			claim_queue_relay_block,
			self.para_id,
			claim_queue_offset,
		)
		.await
		{
			Ok(Some(core)) => core,
			Ok(None) => {
				tracing::debug!(
					target: LOG_TARGET,
					relay_parent = ?cx.relay_parent().hash(),
					"No cores scheduled."
				);
				return Ok(None);
			},
			Err(()) => {
				tracing::error!(
					target: LOG_TARGET,
					relay_parent = ?cx.relay_parent().hash(),
					"Failed to determine cores."
				);
				return Err(());
			},
		};

		let number_of_blocks =
			match self.para_client.runtime_api().target_block_rate(initial_parent_hash) {
				Ok(interval) => interval,
				Err(error) => {
					tracing::debug!(
						target: LOG_TARGET,
						block = ?initial_parent_hash,
						?error,
						"Failed to fetch `slot_schedule`, assuming one block per core"
					);

					// Backwards compatible we use the number of cores as number of blocks.
					cores.total_cores()
				},
			};

		// In total we want to have at max `number_of_blocks` cores to use.
		cores.truncate_cores(number_of_blocks);
		let raw_blocks_per_core = (number_of_blocks / cores.total_cores()).max(1);
		let left_over_blocks = number_of_blocks % cores.total_cores();
		let blocks_per_cores = (0..cores.total_cores())
			.map(|i| {
				// We distribute the left over blocks across the cores.
				raw_blocks_per_core + u32::from(i < left_over_blocks)
			})
			.collect::<Vec<_>>();

		let resubmittable_headers =
			bucket_by_selector::<Block>(&cx.resubmittable_headers, cores.total_cores());
		cores.visit_least_queued_first::<Block>(&resubmittable_headers);

		tracing::debug!(
			target: LOG_TARGET,
			?blocks_per_cores,
			visiting_order = ?cores.visiting_order(),
			"Core configuration",
		);

		Ok(Some(CorePlan {
			block_time: self.relay_chain_slot_duration / number_of_blocks,
			cores,
			blocks_per_cores,
			number_of_blocks,
			resubmittable_headers,
		}))
	}
}

/// Group resubmittable headers by build selector, keyed `selector % total_cores`.
///
/// Core affinity serves two purposes: spread resubmission work over the assigned cores instead of
/// piling it on one, and keep each resubmittable block on a single core so it is not refetched by
/// another. The second holds only while the assigned cores keep their order across slots; when it
/// shifts, a duplicate refetch is possible if the block is re-advertised within ~4s.
pub(super) fn bucket_by_selector<Block: BlockT>(
	headers: &[Block::Header],
	total_cores: u32,
) -> PerSelectorResubmittableHeaders<Block> {
	let mut buckets: PerSelectorResubmittableHeaders<Block> = HashMap::new();
	if total_cores == 0 {
		return buckets;
	}
	for header in headers {
		let Some(core_info) = CumulusDigestItem::find_core_info(header.digest()) else {
			tracing::warn!(
				target: LOG_TARGET,
				block_hash = ?header.hash(),
				"Skipping resubmittable entry without CoreInfo digest.",
			);
			continue;
		};
		buckets
			.entry((core_info.selector.0 as u32) % total_cores)
			.or_default()
			.push(header.clone());
	}
	buckets
}

/// Run block-builder.
pub fn run_block_builder<Block, P, BI, CIDP, Client, Backend, RelayClient, CHP, Proposer, CS>(
	params: BuilderTaskParams<Block, BI, CIDP, Client, Backend, RelayClient, CHP, Proposer, CS>,
) -> impl Future<Output = ()> + Send + 'static
where
	Block: BlockT,
	Client: ProvideRuntimeApi<Block>
		+ UsageProvider<Block>
		+ BlockOf
		+ AuxStore
		+ HeaderBackend<Block>
		+ BlockBackend<Block>
		+ Send
		+ Sync
		+ 'static,
	Client::Api: AuraApi<Block, P::Public>
		+ RelayParentOffsetApi<Block>
		+ AuraUnincludedSegmentApi<Block>
		+ TargetBlockRate<Block>
		+ BlockBuilder<Block>
		+ cumulus_primitives_core::KeyToIncludeInRelayProof<Block>
		+ SchedulingV3EnabledApi<Block>,
	Backend: sc_client_api::Backend<Block> + 'static,
	RelayClient: RelayChainInterface + Clone + 'static,
	CIDP: CreateInherentDataProviders<Block, ()> + 'static,
	CIDP::InherentDataProviders: Send,
	BI: BlockImport<Block> + ParachainBlockImportMarker + Send + Sync + 'static,
	Proposer: Environment<Block> + Send + Sync + 'static,
	CS: CollatorServiceInterface<Block> + Send + Sync + 'static,
	CHP: consensus_common::ValidationCodeHashProvider<Block::Hash> + Send + Sync + 'static,
	P: Pair + Send + Sync + 'static,
	P::Public: AppPublic + Member + Codec,
	P::Signature: TryFrom<Vec<u8>> + Member + Codec,
{
	async move {
		tracing::info!(target: LOG_TARGET, "Starting slot-based block-builder task.");
		let BuilderTaskParams {
			relay_client,
			create_inherent_data_providers,
			para_client,
			keystore,
			block_import,
			collator_peer_id,
			para_id,
			proposer,
			collator_service,
			collator_sender,
			code_hash_provider,
			relay_chain_slot_duration,
			para_backend,
			slot_offset,
			max_pov_percentage,
		} = params;

		let slot_timer = SlotTimer::new_with_offset(slot_offset, relay_chain_slot_duration);

		let mut collator = {
			let params = collator_util::Params {
				create_inherent_data_providers,
				block_import,
				relay_client: relay_client.clone(),
				keystore: keystore.clone(),
				collator_peer_id,
				para_id,
				proposer,
				collator_service,
			};

			Collator::<Block, P, _, _, _, _, _>::new(params)
		};

		let connection_helper = BackingGroupConnectionHelper::new(
			keystore.clone(),
			relay_client
				.overseer_handle()
				// Should never fail. If it fails, then providing collations to relay chain
				// doesn't work either. So it is fine to panic here.
				.expect("Relay chain interface must provide overseer handle."),
		);
		let mut env: BuilderEnv<Block, P, Client, Backend, RelayClient> = BuilderEnv {
			relay_chain_data_cache: RelayChainDataCache::new(relay_client.clone(), para_id),
			scheduling_info: SchedulingInfo::new(relay_chain_slot_duration, slot_offset),
			connection_helper,
			para_client,
			para_backend,
			relay_client,
			keystore,
			para_id,
			relay_chain_slot_duration,
			slot_offset,
			max_pov_percentage,
			slot_timer,
			_phantom: PhantomData,
		};

		// The slot-timer offset is adjusted by `prepare_slot` from the second iteration on; only
		// the very first wait runs with the constructor's offset.
		loop {
			let _ = env
				.scheduling_info
				.ensure_initialized(&env.relay_client, &mut env.relay_chain_data_cache)
				.await;

			// We wait here until the next slot arrives.
			let Ok(slot_time) = env.slot_timer.wait_until_next_slot().await else {
				tracing::error!(target: LOG_TARGET, "Unable to wait for next slot.");
				return;
			};

			let Some(cx) = env.prepare_slot(slot_time.relay_slot()).await else { continue };

			// Informational; warns at genesis on a mismatch with on-chain data.
			collator
				.collator_service()
				.check_block_status(cx.initial_parent_header.hash(), &cx.initial_parent_header);

			let plan = match env.plan_cores(&cx).await {
				Ok(Some(plan)) => plan,
				Ok(None) => continue,
				Err(()) => break,
			};
			let CorePlan {
				mut cores,
				blocks_per_cores,
				number_of_blocks,
				block_time,
				mut resubmittable_headers,
			} = plan;
			let total_cores = cores.total_cores();
			let mut pov_parent_header = cx.initial_parent_header.clone();
			let mut scheduling_changed = false;

			for blocks_per_core in blocks_per_cores {
				let core_info = cores.core_info();
				let this_core_index = cores.core_index();
				let bucket_idx = (core_info.selector.0 as u32) % total_cores;
				let time_for_core = slot_time.time_left() / cores.cores_left();

				// For V3, strip the relay-parent descendants (only needed for V2) so the block
				// built below sees the V3-correct inherent, and keep them for the scheduling
				// proof assembled after the build — if this core submits anything at all.
				let mut rp_data = cx.relay_parent_data.clone();
				let v3_descendants: Option<Vec<RelayHeader>> =
					cx.v3_enabled.then(|| rp_data.take_descendants());

				// Time the core build so we can pace after submitting (send early, then sleep).
				let core_start = Instant::now();
				// `cx` predates a scheduling-params change, so later cores only resubmit.
				let maybe_parts = if scheduling_changed {
					None
				} else {
					match build_collation_parts_for_core(BuildCollationParams {
						pov_parent_header: pov_parent_header.clone(),
						relay_parent_header: cx.relay_parent(),
						max_pov_size: cx.max_pov_size,
						para_id,
						relay_client: &env.relay_client,
						code_hash_provider: &code_hash_provider,
						slot_claim: &cx.slot_claim,
						collator: &mut collator,
						allowed_pov_size: cx.allowed_pov_size,
						core_info: core_info.clone(),
						core_index: this_core_index,
						block_time,
						blocks_per_core,
						time_for_core,
						is_last_core_in_parachain_slot: cores.is_last_core() &&
							slot_time
								.is_parachain_slot_ending(cx.para_slot_duration.as_duration()),
						collator_peer_id,
						relay_parent_data: rp_data,
						total_number_of_blocks: number_of_blocks,
						included_hash_at_execution: cx.included_header_at_execution.hash(),
						relay_slot: cx.relay_slot,
						para_slot: cx.para_slot.slot,
						para_client: &*env.para_client,
					})
					.await
					{
						Ok(maybe_parts) => maybe_parts,
						Err(()) => return,
					}
				};

				let has_fresh = maybe_parts.is_some();

				// Chain the next core's PoV parent onto the freshly-built tip. No fresh block this
				// slot (resubmit-only) is fine; built parts with no blocks are not — the builder
				// never produces that, so treat it as a bug and skip the core.
				if let Some(parts) = &maybe_parts {
					let Some(tip_header) = parts.tip_header() else {
						tracing::error!(
							target: LOG_TARGET,
							core_index = ?this_core_index,
							"Built collation parts carry no blocks; skipping the core.",
						);
						break;
					};
					pov_parent_header = tip_header.clone();
					// Bundle building stops after an upgrade, so only the tip can carry it. Only a
					// change to the scheduling params invalidates `cx` for later cores.
					scheduling_changed = has_runtime_upgrade_digest(tip_header) &&
						SchedulingParams::at(&*env.para_client, tip_header.hash()) !=
							SchedulingParams {
								v3_enabled: cx.v3_enabled,
								relay_parent_offset: cx.relay_parent_offset,
							};
				}

				// Breaking here assumes the next cores will not be able to build a new block
				// either, while the empty resubmittable headers map means there is nothing to
				// resubmit for them too.
				if !has_fresh && resubmittable_headers.is_empty() {
					tracing::debug!(
						target: LOG_TARGET,
						core_index = ?this_core_index,
						"No fresh block and no resubmittable headers for the remaining cores; stopping core iteration for this slot.",
					);
					break;
				}

				// V3: this core's resubmitted bucket plus the freshly-built bundle (or the bucket
				// alone); V2: a single collation, only when a fresh block was built.
				let resubmittable_headers_for_core =
					resubmittable_headers.remove(&bucket_idx).unwrap_or_default();
				let is_resubmitting = !resubmittable_headers_for_core.is_empty();
				let mut builder = CollatorMessageBuilder::new(this_core_index)
					.with_resubmittable_headers(resubmittable_headers_for_core);
				if let Some(parts) = maybe_parts {
					builder = builder.with_bundle(parts);
				}

				let submission = assemble_core_submission::<Block, P>(
					builder,
					v3_descendants,
					is_resubmitting,
					cx.relay_parent(),
					&core_info,
					collator_peer_id,
					cx.slot_claim.author_pub(),
					&env.keystore,
					this_core_index,
				);

				match submission {
					Some(submission) => {
						if collator_sender.unbounded_send(submission).is_err() {
							tracing::error!(
								target: LOG_TARGET,
								"Unable to send collation to the collation task.",
							);
							return;
						}
					},
					None => tracing::debug!(
						target: LOG_TARGET,
						core_index = ?this_core_index,
						has_fresh,
						"Nothing to submit for this core.",
					),
				}

				// Pace only when a fresh block was built (nothing to pace on resubmit-only).
				if has_fresh {
					if let Some(sleep) = time_for_core.checked_sub(core_start.elapsed()) {
						tokio::time::sleep(sleep).await;
					}
				}

				if !cores.advance() {
					break;
				}
			}
		}
	}
}

/// Parameters for [`build_collation_parts_for_core`].
struct BuildCollationParams<
	'a,
	Block: BlockT,
	P: Pair,
	RelayClient,
	BI,
	CIDP,
	Proposer,
	CS,
	CHP,
	Client,
> {
	pov_parent_header: Block::Header,
	relay_parent_header: &'a RelayHeader,
	max_pov_size: u32,
	para_id: ParaId,
	relay_client: &'a RelayClient,
	code_hash_provider: &'a CHP,
	slot_claim: &'a SlotClaim<P::Public>,
	collator: &'a mut Collator<Block, P, BI, CIDP, RelayClient, Proposer, CS>,
	allowed_pov_size: usize,
	core_info: CoreInfo,
	core_index: CoreIndex,
	block_time: Duration,
	blocks_per_core: u32,
	/// Time allocated for the core.
	time_for_core: Duration,
	is_last_core_in_parachain_slot: bool,
	collator_peer_id: PeerId,
	relay_parent_data: RelayParentData,
	total_number_of_blocks: u32,
	included_hash_at_execution: Block::Hash,
	relay_slot: cumulus_primitives_aura::Slot,
	para_slot: cumulus_primitives_aura::Slot,
	para_client: &'a Client,
}

/// Attach the scheduling proof (V3) and build the core's submission message. `None` skips the core:
/// nothing to submit, or (for a resubmission) the scheduling info could not be signed.
///
/// V2 carries no proof. V3 signs only for a resubmission — validators require the signature there,
/// and reject an unsigned resubmission — while a fresh V3 submission goes out unsigned.
fn assemble_core_submission<Block, P>(
	builder: CollatorMessageBuilder<Block>,
	v3_descendants: Option<Vec<RelayHeader>>,
	is_resubmitting: bool,
	relay_parent_header: &RelayHeader,
	core_info: &CoreInfo,
	collator_peer_id: PeerId,
	author_pub: &P::Public,
	keystore: &KeystorePtr,
	core_index: CoreIndex,
) -> Option<CollatorMessage<Block>>
where
	Block: BlockT,
	P: Pair,
	P::Public: AppPublic,
{
	let Some(descendants) = v3_descendants else {
		// V2: no scheduling proof.
		return builder.build();
	};

	let proof_builder = SchedulingProofBuilder::<P>::new(relay_parent_header.clone())
		.descendants(descendants)
		.for_core(core_info)
		.crediting_peer(collator_peer_id)
		.keystore(keystore);

	let scheduling_proof = if is_resubmitting {
		match proof_builder.build_with_signed_payload(author_pub) {
			Ok(scheduling_proof) => scheduling_proof,
			Err(err) => {
				tracing::error!(
					target: LOG_TARGET,
					?err,
					?core_index,
					core_selector = ?core_info.selector,
					"Could not sign the scheduling info; skipping the core.",
				);

				return None;
			},
		}
	} else {
		proof_builder.build()
	};

	tracing::debug!(
		target: LOG_TARGET,
		?core_index,
		relay_parent = ?relay_parent_header.hash(),
		scheduling_parent = ?scheduling_proof.scheduling_parent(),
		header_chain_len = scheduling_proof.header_chain.len(),
		"Submitting V3 segment with scheduling proof",
	);

	builder.with_scheduling_proof(scheduling_proof).build()
}

/// Build one core's collation (possibly multiple blocks) and return its [`CollationParts`].
///
/// The caller submits the message and chains the next core's PoV parent off
/// [`tip_header`](CollationParts::tip_header).
async fn build_collation_parts_for_core<
	Block: BlockT,
	P,
	RelayClient,
	BI,
	CIDP,
	Proposer,
	CS,
	CHP,
	Client,
>(
	BuildCollationParams {
		pov_parent_header,
		relay_parent_header,
		max_pov_size,
		para_id,
		relay_client,
		code_hash_provider,
		slot_claim,
		collator,
		allowed_pov_size,
		core_info,
		core_index,
		block_time,
		blocks_per_core,
		time_for_core: slot_time_for_core,
		is_last_core_in_parachain_slot,
		collator_peer_id,
		relay_parent_data,
		total_number_of_blocks,
		included_hash_at_execution,
		relay_slot,
		para_slot,
		para_client,
	}: BuildCollationParams<'_, Block, P, RelayClient, BI, CIDP, Proposer, CS, CHP, Client>,
) -> Result<Option<CollationParts<Block>>, ()>
where
	RelayClient: RelayChainInterface + 'static,
	P: Pair,
	P::Public: AppPublic + Member + Codec,
	P::Signature: TryFrom<Vec<u8>> + Member + Codec,
	CIDP: CreateInherentDataProviders<Block, ()> + 'static,
	CIDP::InherentDataProviders: Send,
	BI: BlockImport<Block> + ParachainBlockImportMarker + Send + Sync + 'static,
	Proposer: Environment<Block> + Send + Sync + 'static,
	CS: CollatorServiceInterface<Block> + Send + Sync + 'static,
	CHP: consensus_common::ValidationCodeHashProvider<Block::Hash> + Send + Sync + 'static,
	Client: ProvideRuntimeApi<Block>,
	Client::Api: AuraUnincludedSegmentApi<Block>
		+ ApiExt<Block>
		+ cumulus_primitives_core::KeyToIncludeInRelayProof<Block>,
{
	let core_start = Instant::now();

	let pov_parent_hash = pov_parent_header.hash();
	let relay_parent_hash = relay_parent_header.hash();

	let validation_data = PersistedValidationData {
		parent_head: pov_parent_header.encode().into(),
		relay_parent_number: *relay_parent_header.number(),
		relay_parent_storage_root: *relay_parent_header.state_root(),
		max_pov_size,
	};

	let Some(validation_code_hash) = code_hash_provider.code_hash_at(pov_parent_hash) else {
		tracing::error!(
			target: LOG_TARGET,
			?pov_parent_hash,
			"Could not fetch validation code hash",
		);

		return Err(());
	};

	check_validation_code_or_log(&validation_code_hash, para_id, relay_client, relay_parent_hash)
		.await;

	let session = resolve_session(relay_client, relay_parent_hash)
		.await
		.inspect_err(|err| {
			tracing::warn!(
				target: LOG_TARGET,
				?relay_parent_hash,
				?err,
				"Could not resolve relay-parent session; resubmission entry will be skipped.",
			);
		})
		.ok();

	let mut blocks = Vec::new();
	let mut proofs = Vec::new();
	let mut ignored_nodes = IgnoredNodes::default();

	let mut parent_hash = pov_parent_hash;
	let mut parent_header = pov_parent_header.clone();

	for block_index in 0..blocks_per_core {
		// Check if we can build the next block
		if !crate::collators::can_build_upon::<Block, Client>(
			parent_hash,
			included_hash_at_execution,
			relay_slot,
			para_slot,
			para_client,
		)
		.await
		{
			tracing::debug!(
				target: LOG_TARGET,
				?parent_hash,
				?included_hash_at_execution,
				"Cannot build next block due to unincluded segment constraints, skipping entire bundle. Will continue at the next slot."
			);

			return Ok(None);
		}

		// Create schedule for this block to determine timing decisions
		let schedule = BlockProductionSchedule::new(
			block_index,
			blocks_per_core,
			total_number_of_blocks,
			is_last_core_in_parachain_slot,
		);

		if schedule.should_skip_production() {
			tracing::debug!(
				target: LOG_TARGET,
				"Skipping block production so that the next node is able to import all blocks before its slot."
			);
			break;
		}

		tracing::trace!(
			target: LOG_TARGET,
			%block_index,
			core_index = %core_index.0,
			"Preparing to build block"
		);

		let (parachain_inherent_data, other_inherent_data) = match collator
			.create_inherent_data_with_rp_offset(
				relay_parent_hash,
				&validation_data,
				parent_hash,
				slot_claim.timestamp(),
				Some(relay_parent_data.clone()),
				crate::collators::get_relay_proof_request(para_client, parent_hash),
				collator_peer_id,
			)
			.await
		{
			Err(err) => {
				tracing::error!(target: LOG_TARGET, ?err, "Failed to create inherent data.");
				return Ok(None);
			},
			Ok(x) => x,
		};

		let storage_proof_recorder =
			ProofRecorder::<Block>::with_ignored_nodes(ignored_nodes.clone());

		let proof_size_recorder = RecordingProofSizeProvider::new(storage_proof_recorder.clone());

		let mut extra_extensions = Extensions::default();
		extra_extensions.register(ProofSizeExt::new(proof_size_recorder.clone()));

		let block_production_start = Instant::now();
		// The time we have left to spent for the block.
		let time_left_for_block = slot_time_for_core.saturating_sub(core_start.elapsed()) /
			(blocks_per_core - block_index) as u32;

		// The first block on a multi-block core gets the full remaining core time so that the
		// runtime's `FullCore` weight mode can actually be utilized. Subsequent blocks are
		// capped at `block_time` because they only carry fractional weight.
		//
		// Single-block cores (blocks_per_core == 1) go through schedule.authoring_duration()
		// so that slot handover adjustments (e.g., Shorten) are applied on the last core.
		let authoring_duration = if block_index == 0 && blocks_per_core > 1 {
			slot_time_for_core.saturating_sub(core_start.elapsed())
		} else {
			schedule.authoring_duration(time_left_for_block, block_time)
		};

		tracing::trace!(
			target: LOG_TARGET,
			?authoring_duration,
			"Building block"
		);

		let Ok(Some((built_block, mut import_block))) = collator
			.build_block(BuildBlockAndImportParams {
				parent_header: &parent_header,
				slot_claim,
				additional_pre_digest: vec![
					CumulusDigestItem::CoreInfo(core_info.clone()).to_digest_item(),
					CumulusDigestItem::BlockBundleInfo(BlockBundleInfo {
						index: block_index as u8,
						is_last: schedule.block_ends_bundle(),
					})
					.to_digest_item(),
				],
				parachain_inherent_data,
				extra_inherent_data: other_inherent_data,
				proposal_duration: authoring_duration,
				max_pov_size: allowed_pov_size,
				storage_proof_recorder: storage_proof_recorder.into(),
				extra_extensions,
			})
			.await
		else {
			tracing::error!(target: LOG_TARGET, "Unable to build block at slot.");
			return Ok(None);
		};

		parent_hash = built_block.block.header().hash();
		parent_header = built_block.block.header().clone();

		// Extract and add proof size recordings to the import block
		let recorded_sizes = proof_size_recorder
			.recorded_estimations()
			.into_iter()
			.map(|size| size as u32)
			.collect::<Vec<u32>>();

		if !recorded_sizes.is_empty() {
			prepare_proof_size_recording_aux_data(parent_hash, recorded_sizes).for_each(
				|(k, v)| {
					import_block.auxiliary.push((k, Some(v)));
				},
			);
		}

		let proof = Arc::new(built_block.proof);
		if let Some(relay_parent_session) = session {
			prepare_resubmission_aux_data::<Block>(
				built_block.block.header().hash(),
				proof.clone(),
				relay_parent_header.clone(),
				relay_parent_session,
				max_pov_size,
			)
			.for_each(|(k, v)| {
				import_block.auxiliary.push((k, Some(v)));
			});
		}

		if let Err(error) = collator.import_block(import_block).await {
			tracing::error!(target: LOG_TARGET, ?error, "Failed to import built block.");
			return Ok(None);
		}

		// Announce the newly built block to our peers.
		collator.collator_service().announce_block(parent_hash, None);

		blocks.push(built_block.block);
		proofs.push(Arc::unwrap_or_clone(proof));

		let full_core_digest = CumulusDigestItem::contains_use_full_core(parent_header.digest());
		let runtime_upgrade_digest = has_runtime_upgrade_digest(&parent_header);

		if full_core_digest || runtime_upgrade_digest {
			tracing::trace!(
				target: LOG_TARGET,
				block_hash = ?parent_hash,
				time_used_by_block_in_secs = %block_production_start.elapsed().as_secs_f32(),
				%full_core_digest,
				%runtime_upgrade_digest,
				"Stopping block production for core",
			);
			break;
		}

		ignored_nodes.extend(IgnoredNodes::from_storage_proof::<HashingFor<Block>>(
			proofs.last().expect("We just pushed the proof into the vector; qed"),
		));
		ignored_nodes.extend(IgnoredNodes::from_memory_db(built_block.backend_transaction));

		// If there is still time left for the block in the slot, we sleep the rest of the time.
		// This ensures that we have some steady block rate.
		if let Some(sleep) = time_left_for_block
			.checked_sub(block_production_start.elapsed())
			// Let's not sleep for the last block here, to send out the collation as early as
			// possible.
			.filter(|_| !schedule.is_effective_last_block())
		{
			tokio::time::sleep(sleep).await;
		}
	}

	if blocks.is_empty() {
		tracing::debug!(
			target: LOG_TARGET,
			?core_index,
			relay_parent = ?relay_parent_hash,
			"Did not build any blocks, returning"
		);

		return Ok(None);
	}

	let proof = StorageProof::merge(proofs);

	tracing::trace!(
		target: LOG_TARGET,
		?core_index,
		relay_parent = ?relay_parent_hash,
		blocks = ?blocks.iter().map(|b| b.hash()).collect::<Vec<_>>(),
		"Sending out PoV"
	);

	// The session is resolved once, above, for the resubmission-store write; reuse it here so the
	// collation task does not re-query. Without it the entry can't be resubmitted anyway, so skip
	// the fresh collation for this slot.
	let Some(relay_parent_session) = session else {
		return Ok(None);
	};

	// Return the parts; the caller submits and paces the core.
	Ok(Some(CollationParts {
		relay_parent: relay_parent_hash,
		parent_header: pov_parent_header.clone(),
		blocks,
		proof,
		validation_code_hash,
		validation_data,
		relay_parent_session,
	}))
}

/// Translate the slot of the relay parent to the slot of the parachain.
fn adjust_para_to_relay_parent_slot(
	relay_header: &RelayHeader,
	relay_chain_slot_duration: Duration,
	para_slot_duration: SlotDuration,
) -> Option<SlotInfo> {
	let relay_slot = sc_consensus_babe::find_pre_digest::<RelayBlock>(&relay_header)
		.map(|babe_pre_digest| babe_pre_digest.slot())
		.ok()?;
	let new_slot = Slot::from_timestamp(
		relay_slot
			.timestamp(SlotDuration::from_millis(relay_chain_slot_duration.as_millis() as u64))?,
		para_slot_duration,
	);
	let para_slot = SlotInfo { slot: new_slot, timestamp: new_slot.timestamp(para_slot_duration)? };
	tracing::debug!(
		target: LOG_TARGET,
		timestamp = ?para_slot.timestamp,
		slot = ?para_slot.slot,
		"Parachain slot adjusted to relay chain.",
	);
	Some(para_slot)
}

/// Finds a relay chain parent block at a specified offset from the best block, collecting its
/// descendants.
///
/// # Returns
/// * `Ok(RelayParentData)` - Contains the target relay parent and its ordered list of descendants
/// * `Err(())` - If any relay chain block header cannot be retrieved
///
/// The function traverses backwards from the best block until it finds the block at the specified
/// offset, collecting all blocks in between to maintain the chain of ancestry.
pub async fn offset_relay_parent_find_descendants<RelayClient>(
	relay_chain_data_cache: &mut RelayChainDataCache<RelayClient>,
	scheduling_parent: RelayHeader,
	relay_parent_offset: u32,
	max_relay_parent_session_age: u32,
) -> Result<Option<RelayParentData>, ()>
where
	RelayClient: RelayChainInterface + 'static,
{
	let scheduling_parent_hash = scheduling_parent.hash();
	let mut current_relay_header = scheduling_parent;

	let mut relay_parent_descendants: VecDeque<RelayHeader> = Default::default();
	let mut relay_parent_session_age = 0;
	loop {
		if current_relay_header.number == 0 {
			return Ok(None);
		}

		if relay_parent_session_age > max_relay_parent_session_age {
			tracing::debug!(target: LOG_TARGET,
				?scheduling_parent_hash,
				ancestor = %current_relay_header.hash(),
				ancestor_block_number = current_relay_header.number(),
				"max_relay_parent_session_age exceeded."
			);
			return Ok(None);
		}
		// If the header contains an epoch change log, it means that it's the first block
		// of a new session. So, at the next iteration, we will be at the previous session.
		if sc_consensus_babe::contains_epoch_change::<RelayBlock>(&current_relay_header) {
			relay_parent_session_age += 1;
		}

		if relay_parent_descendants.len() == relay_parent_offset as usize {
			break;
		}
		relay_parent_descendants.push_front(current_relay_header.clone());

		let next_relay_block =
			relay_chain_data_cache.get_by_hash(*current_relay_header.parent_hash()).await?;
		let next_relay_header = next_relay_block.relay_header.clone();

		current_relay_header = next_relay_header;
	}

	tracing::debug!(
		target: LOG_TARGET,
		relay_parent_hash = %current_relay_header.hash(),
		relay_parent_num = current_relay_header.number(),
		num_descendant = relay_parent_descendants.len(),
		"Relay parent descendants."
	);

	Ok(Some(RelayParentData::new_with_descendants(
		current_relay_header,
		relay_parent_descendants.into(),
	)))
}

/// Return value of [`determine_cores`].
pub struct Cores {
	order: Vec<u8>,
	position: usize,
	claim_queue_offset: ClaimQueueOffset,
	core_indices: Vec<CoreIndex>,
}

impl Cores {
	/// Visit `core_indices` in selector order.
	pub(super) fn new(core_indices: Vec<CoreIndex>, claim_queue_offset: ClaimQueueOffset) -> Self {
		let order = (0..core_indices.len()).map(|s| s as u8).collect();
		Self { order, position: 0, claim_queue_offset, core_indices }
	}

	/// Visit the cores with the fewest queued candidates first, ties by selector.
	///
	/// Cores get room in the unincluded segment in visiting order. Always starting at selector 0
	/// lets the first core keep extra queued candidates, which delay every later block for good.
	/// Counting candidates (one per bundle) keeps the selector order while queues are level.
	pub(super) fn visit_least_queued_first<Block: BlockT>(
		&mut self,
		queued: &PerSelectorResubmittableHeaders<Block>,
	) {
		let candidates = |selector: u8| {
			queued.get(&(selector as u32)).map_or(0, |headers| {
				headers
					.iter()
					.filter(|h| {
						CumulusDigestItem::is_last_block_in_core(h.digest()).unwrap_or(true)
					})
					.count()
			})
		};
		self.order.sort_by_key(|s| (candidates(*s), *s));
	}

	fn selector(&self) -> CoreSelector {
		CoreSelector(self.order[self.position])
	}

	/// Returns the current [`CoreInfo`].
	pub fn core_info(&self) -> CoreInfo {
		CoreInfo {
			selector: self.selector(),
			claim_queue_offset: self.claim_queue_offset,
			number_of_cores: (self.core_indices.len() as u16).into(),
		}
	}

	/// Core indices in visiting order.
	fn visiting_order(&self) -> Vec<CoreIndex> {
		self.order.iter().map(|s| self.core_indices[*s as usize]).collect()
	}

	/// Returns the current [`CoreIndex`].
	pub fn core_index(&self) -> CoreIndex {
		self.core_indices[self.selector().0 as usize]
	}

	/// Advance to the next available core.
	///
	/// Returns `false` if there is no core left.
	pub(super) fn advance(&mut self) -> bool {
		if self.position + 1 < self.order.len() {
			self.position += 1;
			true
		} else {
			false
		}
	}

	/// Returns the total number of cores.
	pub fn total_cores(&self) -> u32 {
		self.core_indices.len() as u32
	}

	/// Truncate `cores` to `max_cores`.
	pub fn truncate_cores(&mut self, max_cores: u32) {
		self.core_indices.truncate(max_cores as usize);
		self.order.retain(|s| (*s as usize) < self.core_indices.len());
	}

	/// Returns the number of cores left.
	fn cores_left(&self) -> u32 {
		(self.order.len() - self.position) as u32
	}

	/// Returns if the current core is the last core.
	pub(super) fn is_last_core(&self) -> bool {
		self.cores_left() == 1
	}
}

/// Slot handover adjustment strategy based on total block rate.
///
/// These adjustments exist because without transaction streaming, the next author
/// must sequentially import all blocks before building their own. Each variant
/// uses a different strategy to provide import buffer time.
// TODO: Once transaction streaming is implemented, this can be removed.
#[derive(Debug, Clone, Copy)]
enum SlotHandoverAdjustment {
	/// 0-1 blocks per slot - no adjustment needed.
	/// The next author has plenty of time to import.
	None,

	/// 2-3 blocks per slot (~2-3s block time) - shorten authoring time.
	Shorten {
		/// Time adjustment factor of last block authoring time.
		time_factor: f32,
	},

	/// >3 blocks per slot (<2s block time) - skip last block.
	///
	/// Block time is too fast for time reduction alone, so we skip
	/// producing the last block in each parachain slot entirely.
	Skip,
}

impl SlotHandoverAdjustment {
	/// Determine the appropriate adjustment based on total blocks per relay slot and blocks per
	/// core.
	fn from_total_blocks(total_blocks: u32, blocks_per_core: u32) -> Self {
		match total_blocks {
			0..=1 => Self::None,
			2..=3 if blocks_per_core == 1 || blocks_per_core == total_blocks => {
				Self::Shorten { time_factor: 0.5 }
			},
			_ => Self::Skip,
		}
	}

	/// Whether this adjustment skips the last block (vs adjusting time).
	fn skips_last_block(&self) -> bool {
		matches!(self, Self::Skip)
	}
}

/// Policy object that determines block production timing decisions.
///
/// Encapsulates the complex timing logic for block production, making decisions
/// about when to skip blocks, how long to spend authoring, and when to sleep.
#[derive(Debug, Clone, Copy)]
struct BlockProductionSchedule {
	mode: SlotHandoverAdjustment,
	block_index: u32,
	blocks_per_core: u32,
	is_last_core_in_parachain_slot: bool,
}

impl BlockProductionSchedule {
	fn new(
		block_index: u32,
		blocks_per_core: u32,
		total_blocks: u32,
		is_last_core_in_parachain_slot: bool,
	) -> Self {
		Self {
			mode: SlotHandoverAdjustment::from_total_blocks(total_blocks, blocks_per_core),
			block_index,
			blocks_per_core,
			is_last_core_in_parachain_slot,
		}
	}

	/// Whether this is the actual last block index in the core.
	fn is_last_block_in_core(&self) -> bool {
		self.block_index + 1 == self.blocks_per_core
	}

	/// Whether this is the second-to-last block index.
	fn is_second_to_last(&self) -> bool {
		self.block_index + 2 == self.blocks_per_core
	}

	/// Whether to skip producing this block entirely.
	///
	/// In Bundling mode, we skip the last block in the parachain slot
	/// to give the next author time to import all previous blocks.
	fn should_skip_production(&self) -> bool {
		self.mode.skips_last_block() &&
			self.is_last_block_in_core() &&
			self.is_last_core_in_parachain_slot
	}

	/// Whether this is effectively the last block we'll produce for this core.
	///
	/// Used for `BundleInfo { is_last }` - validators need to know which
	/// block might be final. Also used for sleep decisions - we don't sleep
	/// after the last or second-to-last block to speed up the final stretch.
	///
	/// The second-to-last block is always included because:
	/// 1. In Bundling mode on the last core, we skip the actual last block
	/// 2. Even when not skipping, avoiding sleep on the last two blocks speeds things up
	fn is_effective_last_block(&self) -> bool {
		self.is_last_block_in_core() || self.is_second_to_last()
	}

	/// Whether the node stops block production after this block for this bundle.
	///
	/// Returns `true` when:
	/// - This is the last block in the core, OR
	/// - This is the second-to-last and the actual last will be skipped (Skip mode on the last core
	///   of the parachain slot).
	fn block_ends_bundle(&self) -> bool {
		self.is_last_block_in_core() ||
			(self.is_second_to_last() &&
				self.mode.skips_last_block() &&
				self.is_last_core_in_parachain_slot)
	}

	/// Compute the authoring duration given available time.
	fn authoring_duration(&self, time_left: Duration, block_time: Duration) -> Duration {
		let adjusted = match &self.mode {
			SlotHandoverAdjustment::Shorten { time_factor }
				if self.is_last_core_in_parachain_slot =>
			{
				time_left.mul_f32(*time_factor)
			},
			_ => time_left,
		};

		block_time.min(adjusted)
	}
}

/// Determine the cores for the given `para_id`.
///
/// Takes into account the `parent` core to find the next available cores.
pub async fn determine_cores<RI: RelayChainInterface + 'static>(
	relay_chain_data_cache: &mut RelayChainDataCache<RI>,
	scheduling_parent: &RelayHeader,
	para_id: ParaId,
	relay_parent_offset: u32,
) -> Result<Option<Cores>, ()> {
	let claim_queue =
		&relay_chain_data_cache.get_by_hash(scheduling_parent.hash()).await?.claim_queue;

	let core_indices = claim_queue
		.iter_claims_at_depth_for_para(relay_parent_offset as _, para_id)
		.collect::<Vec<_>>();

	Ok((!core_indices.is_empty())
		.then(|| Cores::new(core_indices, ClaimQueueOffset(relay_parent_offset as u8))))
}

#[cfg(test)]
mod block_production_schedule_tests {
	use super::*;

	mod mode_tests {
		use super::*;

		#[test]
		fn mode_selection_from_total_blocks() {
			// 0-1 blocks = None
			assert!(matches!(
				SlotHandoverAdjustment::from_total_blocks(0, 1),
				SlotHandoverAdjustment::None
			));
			assert!(matches!(
				SlotHandoverAdjustment::from_total_blocks(1, 1),
				SlotHandoverAdjustment::None
			));

			// 2-3 blocks = Shorten with half time
			assert!(matches!(
				SlotHandoverAdjustment::from_total_blocks(2, 1),
				SlotHandoverAdjustment::Shorten { time_factor: 0.5 }
			));
			assert!(matches!(
				SlotHandoverAdjustment::from_total_blocks(3, 1),
				SlotHandoverAdjustment::Shorten { time_factor: 0.5 }
			));

			assert!(matches!(
				SlotHandoverAdjustment::from_total_blocks(3, 2),
				SlotHandoverAdjustment::Skip
			));

			// >3 blocks = Skip
			assert!(matches!(
				SlotHandoverAdjustment::from_total_blocks(4, 2),
				SlotHandoverAdjustment::Skip
			));
			assert!(matches!(
				SlotHandoverAdjustment::from_total_blocks(12, 4),
				SlotHandoverAdjustment::Skip
			));
		}

		#[test]
		fn mode_behavior_flags() {
			assert!(!SlotHandoverAdjustment::None.skips_last_block());

			let shorten = SlotHandoverAdjustment::Shorten { time_factor: 0.5 };
			assert!(!shorten.skips_last_block());

			assert!(SlotHandoverAdjustment::Skip.skips_last_block());
		}
	}

	mod schedule_tests {
		use super::*;

		#[test]
		fn skip_production_only_in_fast_mode_last_core_last_block() {
			// Should skip: Fast mode, last core, last block
			assert!(BlockProductionSchedule::new(0, 1, 4, true).should_skip_production());

			// Should NOT skip: not last core in parachain slot
			assert!(!BlockProductionSchedule::new(0, 1, 4, false).should_skip_production());

			// Should NOT skip: Medium mode (uses time adjustment instead)
			assert!(!BlockProductionSchedule::new(0, 1, 3, true).should_skip_production());

			// Should NOT skip: not last block in core
			assert!(!BlockProductionSchedule::new(0, 2, 4, true).should_skip_production());

			// Should skip: Fast mode, last core, last block
			assert!(BlockProductionSchedule::new(3, 4, 12, true).should_skip_production());
			// Should skip: Fast mode, last core, second to last block
			assert!(!BlockProductionSchedule::new(2, 4, 12, true).should_skip_production());

			// Should NOT skip: Fast mode, not last core, last block
			assert!(!BlockProductionSchedule::new(3, 4, 12, false).should_skip_production());
			assert!(!BlockProductionSchedule::new(2, 4, 12, false).should_skip_production());
		}

		#[test]
		fn effective_last_block_includes_second_to_last() {
			// block_index 2 is second-to-last (2+2 == 4), always effective last
			let schedule = BlockProductionSchedule::new(2, 4, 12, true);
			assert!(schedule.is_effective_last_block());
			assert!(!schedule.is_last_block_in_core());
			assert!(schedule.is_second_to_last());

			// Same config but not last core - second-to-last is STILL effective last
			// (original logic doesn't gate on is_last_core_in_parachain_slot)
			let schedule = BlockProductionSchedule::new(2, 4, 12, false);
			assert!(schedule.is_effective_last_block());

			let schedule = BlockProductionSchedule::new(3, 4, 12, false);
			assert!(schedule.is_effective_last_block());

			// First block is not effective last
			let schedule = BlockProductionSchedule::new(0, 4, 12, true);
			assert!(!schedule.is_effective_last_block());

			// With only 1 block per core, there's no second-to-last
			let schedule = BlockProductionSchedule::new(0, 1, 3, true);
			assert!(schedule.is_effective_last_block()); // actual last
			assert!(!schedule.is_second_to_last());
		}

		#[test]
		fn authoring_duration_halved_in_medium_mode() {
			let time_left = Duration::from_millis(2000);
			let block_time = Duration::from_millis(3000);

			// Medium mode, last block, 1 block per core -> halved
			let schedule = BlockProductionSchedule::new(0, 1, 2, true);
			assert_eq!(
				schedule.authoring_duration(time_left, block_time),
				Duration::from_millis(1000) // halved, capped by time_left/2
			);

			// Medium mode but NOT last block -> full time
			let schedule = BlockProductionSchedule::new(0, 2, 2, true);
			assert_eq!(
				schedule.authoring_duration(time_left, block_time),
				Duration::from_millis(1000) // halved
			);

			// Fast mode -> no time adjustment (uses skip instead)
			let schedule = BlockProductionSchedule::new(0, 1, 4, true);
			assert_eq!(
				schedule.authoring_duration(time_left, block_time),
				Duration::from_millis(2000)
			);
		}

		#[test]
		fn block_ends_bundle_only_on_true_last_block() {
			// 6 blocks per core, Skip mode, last core:
			// only the actual last (index 5) and second-to-last (index 4, because last
			// will be skipped) should return true.
			assert!(!BlockProductionSchedule::new(0, 6, 12, true).block_ends_bundle());
			assert!(!BlockProductionSchedule::new(3, 6, 12, true).block_ends_bundle());
			assert!(BlockProductionSchedule::new(4, 6, 12, true).block_ends_bundle());
			assert!(BlockProductionSchedule::new(5, 6, 12, true).block_ends_bundle());

			// Same config but NOT last core: second-to-last must NOT end the bundle
			// (skip only applies on last core).
			assert!(!BlockProductionSchedule::new(4, 6, 12, false).block_ends_bundle());
			assert!(BlockProductionSchedule::new(5, 6, 12, false).block_ends_bundle());

			// Shorten mode (2 blocks, 1 per core, last core): no skipping, so only the
			// actual last block ends the bundle.
			assert!(BlockProductionSchedule::new(0, 1, 2, true).block_ends_bundle());

			// None mode (1 block total): trivially the last.
			assert!(BlockProductionSchedule::new(0, 1, 1, true).block_ends_bundle());
			assert!(BlockProductionSchedule::new(0, 1, 1, false).block_ends_bundle());

			// 2 blocks on 1 core (Shorten mode): only index 1 ends the bundle.
			assert!(!BlockProductionSchedule::new(0, 2, 2, true).block_ends_bundle());
			assert!(BlockProductionSchedule::new(1, 2, 2, true).block_ends_bundle());
		}

		/// This test verifies that the new schedule logic matches the original inline logic
		/// for various block/core configurations.
		#[test]
		fn schedule_matches_original_logic() {
			// Test various configurations to ensure schedule matches original behavior
			let test_cases = [
				// (block_index, blocks_per_core, total_blocks, is_last_core)
				(0, 1, 1, false), // Normal: 1 block, not last core
				(0, 1, 1, true),  // Normal: 1 block, last core
				(0, 1, 2, true),  // Medium: 2 blocks, last core
				(0, 1, 3, true),  // Medium: 3 blocks, last core
				(0, 1, 4, true),  // Fast: 4 blocks, last core (should skip)
				(0, 1, 4, false), // Fast: 4 blocks, not last core
				(0, 2, 6, true),  // Fast: 6 blocks, 2 per core, block 0
				(1, 2, 6, true),  // Fast: 6 blocks, 2 per core, block 1 (last)
				(0, 4, 12, true), // Fast: 12 blocks, 4 per core, block 0
				(2, 4, 12, true), // Fast: 12 blocks, 4 per core, block 2 (second-to-last)
				(3, 4, 12, true), // Fast: 12 blocks, 4 per core, block 3 (last, should skip)
			];

			for (block_index, blocks_per_core, total_blocks, is_last_core) in test_cases {
				let schedule = BlockProductionSchedule::new(
					block_index,
					blocks_per_core,
					total_blocks,
					is_last_core,
				);

				// Original is_last_block_in_core logic
				let original_is_last = block_index + 1 == blocks_per_core ||
					(block_index + 2 == blocks_per_core && blocks_per_core > 1);

				// Original skip logic
				let original_skip =
					block_index + 1 == blocks_per_core && total_blocks > 3 && is_last_core;

				assert_eq!(
					schedule.is_effective_last_block(),
					original_is_last,
					"is_effective_last_block mismatch for ({}, {}, {}, {})",
					block_index,
					blocks_per_core,
					total_blocks,
					is_last_core
				);

				assert_eq!(
					schedule.should_skip_production(),
					original_skip,
					"should_skip_production mismatch for ({}, {}, {}, {})",
					block_index,
					blocks_per_core,
					total_blocks,
					is_last_core
				);
			}
		}
	}
}

#[cfg(test)]
mod relay_parent_advance_tests {
	use super::*;
	use cumulus_primitives_core::rpsr_digest::relay_parent_storage_root_item;
	use sp_runtime::generic::Digest;

	fn relay_parent(number: u32, state_root: RelayHash) -> RelayHeader {
		RelayHeader {
			parent_hash: Default::default(),
			number,
			state_root,
			extrinsics_root: Default::default(),
			digest: Digest::default(),
		}
	}

	fn para_header_with_digest(digest: Digest) -> RelayHeader {
		RelayHeader { digest, ..relay_parent(1, Default::default()) }
	}

	#[test]
	fn detects_same_relay_parent_by_hash() {
		let relay = relay_parent(64, RelayHash::repeat_byte(1));
		let mut digest = Digest::default();
		digest.push(CumulusDigestItem::RelayParent(relay.hash()).to_digest_item());

		assert!(is_built_on_relay_parent(&relay, &para_header_with_digest(digest)));
	}

	#[test]
	fn detects_advanced_relay_parent_by_hash() {
		let relay = relay_parent(64, RelayHash::repeat_byte(1));
		let mut digest = Digest::default();
		digest.push(CumulusDigestItem::RelayParent(RelayHash::repeat_byte(9)).to_digest_item());

		assert!(!is_built_on_relay_parent(&relay, &para_header_with_digest(digest)));
	}

	#[test]
	fn detects_same_relay_parent_by_storage_root() {
		let state_root = RelayHash::repeat_byte(2);
		let relay = relay_parent(64, state_root);
		let mut digest = Digest::default();
		digest.push(relay_parent_storage_root_item(state_root, 64u32));

		assert!(is_built_on_relay_parent(&relay, &para_header_with_digest(digest)));
	}

	#[test]
	fn storage_root_match_still_requires_same_block_number() {
		let state_root = RelayHash::repeat_byte(2);
		let relay = relay_parent(64, state_root);
		let mut digest = Digest::default();
		digest.push(relay_parent_storage_root_item(state_root, 65u32));

		assert!(!is_built_on_relay_parent(&relay, &para_header_with_digest(digest)));
	}

	#[test]
	fn missing_digest_is_treated_as_advanced() {
		let relay = relay_parent(64, RelayHash::repeat_byte(1));

		assert!(!is_built_on_relay_parent(&relay, &para_header_with_digest(Digest::default())));
	}
}
