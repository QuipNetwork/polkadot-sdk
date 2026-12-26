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

//! [`PolkadotSyncingStrategy`] is a proxy between [`crate::engine::SyncingEngine`]
//! and specific syncing algorithms.

use crate::{
	block_relay_protocol::BlockDownloader,
	block_request_handler::MAX_BLOCKS_IN_RESPONSE,
	service::network::NetworkServiceHandle,
	strategy::{
		chain_sync::{ChainSync, ChainSyncMode, GapSyncBodyPolicyProvider},
		state::StateStrategy,
		state_sync::{StateSync, STALE_TARGET_DISTANCE, STALE_TARGET_FAILED_REQUESTS},
		warp::{WarpSync, WarpSyncConfig},
		StrategyKey, SyncingAction, SyncingStrategy,
	},
	types::{SyncState, SyncStatus},
	LOG_TARGET,
};
use log::{debug, error, info, warn};
use prometheus_endpoint::Registry;
use sc_client_api::{BlockBackend, PartialStateImport, ProofProvider};
use sc_consensus::{BlockImportError, BlockImportStatus};
use sc_network::ProtocolName;
use sc_network_common::sync::{message::BlockAnnounce, SyncMode};
use sc_network_types::PeerId;
use sp_blockchain::{Error as ClientError, HeaderBackend, HeaderMetadata};
use sp_runtime::traits::{Block as BlockT, CheckedSub, Header, NumberFor};
use std::{any::Any, collections::HashMap, sync::Arc};

/// Corresponding `ChainSync` mode.
fn chain_sync_mode(sync_mode: SyncMode) -> ChainSyncMode {
	match sync_mode {
		SyncMode::Full => ChainSyncMode::Full,
		SyncMode::LightState => ChainSyncMode::LightState,
		SyncMode::Warp => ChainSyncMode::Full,
	}
}

/// Syncing configuration containing data for [`PolkadotSyncingStrategy`].
#[derive(Clone)]
pub struct PolkadotSyncingStrategyConfig<Block>
where
	Block: BlockT,
{
	/// Syncing mode.
	pub mode: SyncMode,
	/// The number of parallel downloads to guard against slow peers.
	pub max_parallel_downloads: u32,
	/// Maximum number of blocks to request.
	pub max_blocks_per_request: u32,
	/// Number of peers that need to be connected before warp sync is started.
	pub min_peers_to_start_warp_sync: Option<usize>,
	/// Prometheus metrics registry.
	pub metrics_registry: Option<Registry>,
	/// Protocol name used to send out state requests
	pub state_request_protocol_name: ProtocolName,
	/// Block downloader
	pub block_downloader: Arc<dyn BlockDownloader<Block>>,
	/// Resolves the gap sync body policy when a `ChainSync` instance is created.
	pub gap_sync_body_policy: GapSyncBodyPolicyProvider,
}

/// Proxy to specific syncing strategies used in Polkadot.
pub struct PolkadotSyncingStrategy<B: BlockT, Client> {
	/// Initial syncing configuration.
	config: PolkadotSyncingStrategyConfig<B>,
	/// Client used by syncing strategies.
	client: Arc<Client>,
	/// Warp strategy.
	warp: Option<WarpSync<B>>,
	/// State strategy.
	state: Option<StateStrategy<B>>,
	/// `ChainSync` strategy.`
	chain_sync: Option<ChainSync<B, Client>>,
	/// Connected peers and their best blocks used to seed a new strategy when switching to it in
	/// `PolkadotSyncingStrategy::proceed_to_next`.
	peer_best_blocks: HashMap<PeerId, (B::Hash, NumberFor<B>)>,
	/// Warp sync configuration and protocol name, needed to start the warp sync again. `Some`
	/// from a startup that resumed a state sync until `restart_warp_sync_if_stale` starts the
	/// warp sync over.
	warp_restart: Option<(WarpSyncConfig<B>, Option<ProtocolName>)>,
}

impl<B: BlockT, Client> SyncingStrategy<B> for PolkadotSyncingStrategy<B, Client>
where
	B: BlockT,
	Client: HeaderBackend<B>
		+ BlockBackend<B>
		+ HeaderMetadata<B, Error = sp_blockchain::Error>
		+ ProofProvider<B>
		+ PartialStateImport<B>
		+ Send
		+ Sync
		+ 'static,
{
	fn add_peer(&mut self, peer_id: PeerId, best_hash: B::Hash, best_number: NumberFor<B>) {
		self.peer_best_blocks.insert(peer_id, (best_hash, best_number));

		self.warp.as_mut().map(|s| s.add_peer(peer_id, best_hash, best_number));
		self.state.as_mut().map(|s| s.add_peer(peer_id, best_hash, best_number));
		self.chain_sync.as_mut().map(|s| s.add_peer(peer_id, best_hash, best_number));
	}

	fn remove_peer(&mut self, peer_id: &PeerId) {
		self.warp.as_mut().map(|s| s.remove_peer(peer_id));
		self.state.as_mut().map(|s| s.remove_peer(peer_id));
		self.chain_sync.as_mut().map(|s| s.remove_peer(peer_id));

		self.peer_best_blocks.remove(peer_id);
	}

	fn on_validated_block_announce(
		&mut self,
		is_best: bool,
		peer_id: PeerId,
		announce: &BlockAnnounce<B::Header>,
	) -> Option<(B::Hash, NumberFor<B>)> {
		let new_best = if let Some(ref mut warp) = self.warp {
			warp.on_validated_block_announce(is_best, peer_id, announce)
		} else if let Some(ref mut state) = self.state {
			state.on_validated_block_announce(is_best, peer_id, announce)
		} else if let Some(ref mut chain_sync) = self.chain_sync {
			chain_sync.on_validated_block_announce(is_best, peer_id, announce)
		} else {
			error!(target: LOG_TARGET, "No syncing strategy is active.");
			debug_assert!(false);
			Some((announce.header.hash(), *announce.header.number()))
		};

		if let Some(new_best) = new_best {
			if let Some(best) = self.peer_best_blocks.get_mut(&peer_id) {
				*best = new_best;
			} else {
				debug!(
					target: LOG_TARGET,
					"Cannot update `peer_best_blocks` as peer {peer_id} is not known to `Strategy` \
					 (already disconnected?)",
				);
			}
		}

		new_best
	}

	fn set_sync_fork_request(&mut self, peers: Vec<PeerId>, hash: &B::Hash, number: NumberFor<B>) {
		// Fork requests are only handled by `ChainSync`.
		if let Some(ref mut chain_sync) = self.chain_sync {
			chain_sync.set_sync_fork_request(peers.clone(), hash, number);
		}
	}

	fn request_justification(&mut self, hash: &B::Hash, number: NumberFor<B>) {
		// Justifications can only be requested via `ChainSync`.
		if let Some(ref mut chain_sync) = self.chain_sync {
			chain_sync.request_justification(hash, number);
		}
	}

	fn clear_justification_requests(&mut self) {
		// Justification requests can only be cleared by `ChainSync`.
		if let Some(ref mut chain_sync) = self.chain_sync {
			chain_sync.clear_justification_requests();
		}
	}

	fn on_justification_import(&mut self, hash: B::Hash, number: NumberFor<B>, success: bool) {
		// Only `ChainSync` is interested in justification import.
		if let Some(ref mut chain_sync) = self.chain_sync {
			chain_sync.on_justification_import(hash, number, success);
		}
	}

	fn on_generic_response(
		&mut self,
		peer_id: &PeerId,
		key: StrategyKey,
		protocol_name: ProtocolName,
		response: Box<dyn Any + Send>,
	) {
		match key {
			StateStrategy::<B>::STRATEGY_KEY => {
				if let Some(state) = &mut self.state {
					let Ok(response) = response.downcast::<Vec<u8>>() else {
						warn!(target: LOG_TARGET, "Failed to downcast state response");
						debug_assert!(false);
						return;
					};

					state.on_state_response(peer_id, *response);
				} else if let Some(chain_sync) = &mut self.chain_sync {
					chain_sync.on_generic_response(peer_id, key, protocol_name, response);
				} else {
					error!(
						target: LOG_TARGET,
						"`on_generic_response()` called with unexpected key {key:?} \
						 or corresponding strategy is not active.",
					);
					debug_assert!(false);
				}
			},
			WarpSync::<B>::STRATEGY_KEY => {
				if let Some(warp) = &mut self.warp {
					warp.on_generic_response(peer_id, protocol_name, response);
				} else {
					error!(
						target: LOG_TARGET,
						"`on_generic_response()` called with unexpected key {key:?} \
						 or warp strategy is not active",
					);
					debug_assert!(false);
				}
			},
			ChainSync::<B, Client>::STRATEGY_KEY => {
				if let Some(chain_sync) = &mut self.chain_sync {
					chain_sync.on_generic_response(peer_id, key, protocol_name, response);
				} else {
					error!(
						target: LOG_TARGET,
						"`on_generic_response()` called with unexpected key {key:?} \
						 or corresponding strategy is not active.",
					);
					debug_assert!(false);
				}
			},
			key => {
				warn!(
					target: LOG_TARGET,
					"Unexpected generic response strategy key {key:?}, protocol {protocol_name}",
				);
				debug_assert!(false);
			},
		}
	}

	fn on_request_failed(&mut self, peer_id: &PeerId, key: StrategyKey) {
		// `WarpSync` only learns of it when the peer is disconnected.
		if key == StateStrategy::<B>::STRATEGY_KEY {
			if let Some(state) = &mut self.state {
				state.on_request_failed(peer_id);
			}
		} else if key == ChainSync::<B, Client>::STRATEGY_KEY {
			if let Some(chain_sync) = &mut self.chain_sync {
				chain_sync.on_request_failed(peer_id, key);
			}
		}
	}

	fn on_blocks_processed(
		&mut self,
		imported: usize,
		count: usize,
		results: Vec<(Result<BlockImportStatus<NumberFor<B>>, BlockImportError>, B::Hash)>,
	) {
		// Only `StateStrategy` and `ChainSync` are interested in block processing notifications.
		if let Some(ref mut state) = self.state {
			state.on_blocks_processed(imported, count, results);
		} else if let Some(ref mut chain_sync) = self.chain_sync {
			chain_sync.on_blocks_processed(imported, count, results);
		}
	}

	fn on_block_finalized(&mut self, hash: &B::Hash, number: NumberFor<B>) {
		// Only `ChainSync` is interested in block finalization notifications.
		if let Some(ref mut chain_sync) = self.chain_sync {
			chain_sync.on_block_finalized(hash, number);
		}
	}

	fn update_chain_info(&mut self, best_hash: &B::Hash, best_number: NumberFor<B>) {
		// This is relevant to `ChainSync` only.
		if let Some(ref mut chain_sync) = self.chain_sync {
			chain_sync.update_chain_info(best_hash, best_number);
		}
	}

	fn is_major_syncing(&self) -> bool {
		self.warp.is_some() ||
			self.state.is_some() ||
			match self.chain_sync {
				Some(ref s) => s.status().state.is_major_syncing(),
				None => unreachable!("At least one syncing strategy is active; qed"),
			}
	}

	fn num_peers(&self) -> usize {
		self.peer_best_blocks.len()
	}

	fn status(&self) -> SyncStatus<B> {
		// This function presumes that strategies are executed serially and must be refactored
		// once we have parallel strategies.
		if let Some(ref warp) = self.warp {
			warp.status()
		} else if let Some(ref state) = self.state {
			state.status()
		} else if let Some(ref chain_sync) = self.chain_sync {
			chain_sync.status()
		} else {
			unreachable!("At least one syncing strategy is always active; qed")
		}
	}

	fn num_downloaded_blocks(&self) -> usize {
		self.chain_sync
			.as_ref()
			.map_or(0, |chain_sync| chain_sync.num_downloaded_blocks())
	}

	fn num_sync_requests(&self) -> usize {
		self.chain_sync.as_ref().map_or(0, |chain_sync| chain_sync.num_sync_requests())
	}

	fn actions(
		&mut self,
		network_service: &NetworkServiceHandle,
	) -> Result<Vec<SyncingAction<B>>, ClientError> {
		self.restart_warp_sync_if_stale();

		// This function presumes that strategies are executed serially and must be refactored once
		// we have parallel strategies.
		let actions: Vec<_> = if let Some(ref mut warp) = self.warp {
			warp.actions(network_service).map(Into::into).collect()
		} else if let Some(ref mut state) = self.state {
			state.actions(network_service).map(Into::into).collect()
		} else if let Some(ref mut chain_sync) = self.chain_sync {
			chain_sync.actions(network_service)?
		} else {
			unreachable!("At least one syncing strategy is always active; qed")
		};

		if actions.iter().any(SyncingAction::is_finished) {
			self.proceed_to_next()?;
		}

		Ok(actions)
	}
}

impl<B: BlockT, Client> PolkadotSyncingStrategy<B, Client>
where
	B: BlockT,
	Client: HeaderBackend<B>
		+ BlockBackend<B>
		+ HeaderMetadata<B, Error = sp_blockchain::Error>
		+ ProofProvider<B>
		+ PartialStateImport<B>
		+ Send
		+ Sync
		+ 'static,
{
	/// Initialize a new syncing strategy.
	pub fn new(
		mut config: PolkadotSyncingStrategyConfig<B>,
		client: Arc<Client>,
		warp_sync_config: Option<WarpSyncConfig<B>>,
		warp_sync_protocol_name: Option<ProtocolName>,
	) -> Result<Self, ClientError> {
		if config.max_blocks_per_request > MAX_BLOCKS_IN_RESPONSE as u32 {
			info!(
				target: LOG_TARGET,
				"clamping maximum blocks per request to {MAX_BLOCKS_IN_RESPONSE}",
			);
			config.max_blocks_per_request = MAX_BLOCKS_IN_RESPONSE as u32;
		}

		if let SyncMode::Warp = config.mode {
			// An interrupted state sync is resumed as recorded. No warp proof is downloaded again,
			// so no authority set change above its target is imported header-only, and the target
			// never moves. If the target turns out too old, the warp sync starts over.
			if let Some(resumable) = client.resumable_partial_state()? {
				let state = StateStrategy::new_with_provider(
					Box::new(StateSync::resume(client.clone(), resumable)),
					std::iter::empty(),
					config.state_request_protocol_name.clone(),
				);
				return Ok(Self {
					config,
					client,
					warp: None,
					state: Some(state),
					chain_sync: None,
					peer_best_blocks: Default::default(),
					warp_restart: warp_sync_config.zip(Some(warp_sync_protocol_name)),
				});
			}
			let warp_sync_config = warp_sync_config
				.expect("Warp sync configuration must be supplied in warp sync mode.");
			let warp_sync = WarpSync::new(
				client.clone(),
				warp_sync_config,
				warp_sync_protocol_name,
				config.block_downloader.clone(),
				config.min_peers_to_start_warp_sync,
			);
			Ok(Self {
				config,
				client,
				warp: Some(warp_sync),
				state: None,
				chain_sync: None,
				peer_best_blocks: Default::default(),
				warp_restart: None,
			})
		} else {
			let chain_sync = ChainSync::new(
				chain_sync_mode(config.mode),
				client.clone(),
				config.max_parallel_downloads,
				config.max_blocks_per_request,
				config.state_request_protocol_name.clone(),
				config.block_downloader.clone(),
				(config.gap_sync_body_policy)()?,
				config.metrics_registry.as_ref(),
				std::iter::empty(),
			)?;
			Ok(Self {
				config,
				client,
				warp: None,
				state: None,
				chain_sync: Some(chain_sync),
				peer_best_blocks: Default::default(),
				warp_restart: None,
			})
		}
	}

	/// Start the warp sync over if the resumed state sync has a target too old to download.
	///
	/// A parachain is given its finalized head at startup, and the target is too old when it is
	/// [`STALE_TARGET_DISTANCE`] blocks or more below that head. Other chains do not know the
	/// finalized block of their peers: there the target is too old once
	/// [`STALE_TARGET_FAILED_REQUESTS`] state requests in a row failed.
	///
	/// The old attempt is abandoned first, so no later start resumes it. Its nodes stay in the
	/// database until the state sync that follows the warp sync begins, which removes them.
	fn restart_warp_sync_if_stale(&mut self) {
		// Only a state sync resumed at startup is checked.
		let (Some(state), Some((warp_sync_config, _))) = (&self.state, &self.warp_restart) else {
			return;
		};
		// A download with every chunk written is idle: it needs no peer, only the import is left.
		let SyncState::Downloading { target } = state.status().state else { return };
		let stale = match warp_sync_config {
			WarpSyncConfig::WithTarget(finalized) => finalized
				.number()
				.checked_sub(&target)
				.is_some_and(|distance| distance >= STALE_TARGET_DISTANCE.into()),
			WarpSyncConfig::WithProvider(_) => {
				state.failed_requests() >= STALE_TARGET_FAILED_REQUESTS
			},
		};
		// Recent enough: the resumed state sync goes on.
		if !stale {
			return;
		}
		// The record goes first, from here on no start resumes this target.
		// If that fails, the state sync goes on and the next call tries again.
		if let Err(e) = self.client.abandon_partial_state() {
			warn!(
				target: LOG_TARGET,
				"Failed to abandon the state sync of #{target}, it goes on: {e}",
			);
			return;
		}
		let Some((warp_sync_config, warp_sync_protocol_name)) = self.warp_restart.take() else {
			return;
		};
		info!(
			target: LOG_TARGET,
			"The resumed state sync of #{target} is too old for the peers to serve. Starting the \
			 warp sync over.",
		);
		// Too old: a new warp sync replaces the state sync and takes over its peers.
		let mut warp_sync = WarpSync::new(
			self.client.clone(),
			warp_sync_config,
			warp_sync_protocol_name,
			self.config.block_downloader.clone(),
			self.config.min_peers_to_start_warp_sync,
		);
		for (peer_id, (best_hash, best_number)) in &self.peer_best_blocks {
			warp_sync.add_peer(*peer_id, *best_hash, *best_number);
		}
		self.state = None;
		self.warp = Some(warp_sync);
	}

	/// Proceed with the next strategy if the active one finished. A state sync that failed is an
	/// error: the database has no state for a block sync to start from.
	pub fn proceed_to_next(&mut self) -> Result<(), ClientError> {
		// The strategies are switched as `WarpSync` -> `StateStrategy` -> `ChainSync`.
		if let Some(ref mut warp) = self.warp {
			match warp.take_result() {
				Some(res) => {
					info!(
						target: LOG_TARGET,
						"Warp sync is complete, continuing with state sync."
					);
					let peers = self
						.peer_best_blocks
						.iter()
						.map(|(peer_id, (_, best_number))| (*peer_id, *best_number));
					let state_sync = StateStrategy::new(
						self.client.clone(),
						res.target_header,
						res.target_body,
						res.target_justifications,
						peers,
						self.config.state_request_protocol_name.clone(),
					);

					self.warp = None;
					self.state = Some(state_sync);
					Ok(())
				},
				None => {
					error!(
						target: LOG_TARGET,
						"Warp sync failed. Continuing with full sync."
					);
					let chain_sync = match ChainSync::new(
						chain_sync_mode(self.config.mode),
						self.client.clone(),
						self.config.max_parallel_downloads,
						self.config.max_blocks_per_request,
						self.config.state_request_protocol_name.clone(),
						self.config.block_downloader.clone(),
						(self.config.gap_sync_body_policy)()?,
						self.config.metrics_registry.as_ref(),
						self.peer_best_blocks.iter().map(|(peer_id, (best_hash, best_number))| {
							(*peer_id, *best_hash, *best_number)
						}),
					) {
						Ok(chain_sync) => chain_sync,
						Err(e) => {
							error!(target: LOG_TARGET, "Failed to start `ChainSync`.");
							return Err(e);
						},
					};

					self.warp = None;
					self.chain_sync = Some(chain_sync);
					Ok(())
				},
			}
		} else if let Some(state) = &self.state {
			if state.is_succeeded() {
				info!(target: LOG_TARGET, "State sync is complete, continuing with block sync.");
			} else {
				// The record of a download survives a failed import, so that a restart imports
				// again without downloading. A run that starts from a completed download is that
				// second try. If its import fails, the record goes and the next start warp syncs
				// from scratch. Otherwise the same import would fail at every start.
				if state.resumed_complete() {
					match self.client.abandon_partial_state() {
						Ok(()) => warn!(
							target: LOG_TARGET,
							"The target block of the state sync completed earlier failed to \
							 import again. Its download is dropped, the next start warp syncs \
							 from scratch.",
						),
						Err(e) => warn!(
							target: LOG_TARGET,
							"Failed to abandon the state sync whose target block does not \
							 import, the next start tries the import again: {e}",
						),
					}
				}
				// Warp sync leaves the database without any state, the genesis one included, so a
				// block sync has nothing to execute blocks on. The error ends the syncing engine,
				// and the node stops.
				error!(
					target: LOG_TARGET,
					"State sync failed and the database has no state to sync blocks from. Restart \
					 the node to try again.",
				);
				return Err(ClientError::Backend("State sync failed".into()));
			}
			let chain_sync = match ChainSync::new(
				chain_sync_mode(self.config.mode),
				self.client.clone(),
				self.config.max_parallel_downloads,
				self.config.max_blocks_per_request,
				self.config.state_request_protocol_name.clone(),
				self.config.block_downloader.clone(),
				(self.config.gap_sync_body_policy)()?,
				self.config.metrics_registry.as_ref(),
				self.peer_best_blocks.iter().map(|(peer_id, (best_hash, best_number))| {
					(*peer_id, *best_hash, *best_number)
				}),
			) {
				Ok(chain_sync) => chain_sync,
				Err(e) => {
					error!(target: LOG_TARGET, "Failed to start `ChainSync`.");
					return Err(e);
				},
			};

			self.state = None;
			self.chain_sync = Some(chain_sync);
			Ok(())
		} else {
			unreachable!("Only warp & state strategies can finish; qed")
		}
	}
}

#[cfg(test)]
mod test {
	use super::*;
	use crate::{
		mock::MockBlockDownloader,
		service::network::NetworkServiceProvider,
		strategy::{
			chain_sync::{test::client_knowing_header_only, GapSyncBodyPolicy},
			state_sync::begin_and_wait,
			warp::test::MockWarpSyncProvider,
		},
	};
	use sc_client_api::partial_state::{PartialStateTarget, ResumablePartialState};
	use substrate_test_runtime_client::{
		runtime::{Block, Header as TestHeader},
		DefaultTestClientBuilderExt, TestClientBuilder, TestClientBuilderExt,
	};

	fn header(number: u64) -> TestHeader {
		TestHeader::new(
			number,
			Default::default(),
			Default::default(),
			Default::default(),
			Default::default(),
		)
	}

	fn warp_mode_config() -> PolkadotSyncingStrategyConfig<Block> {
		PolkadotSyncingStrategyConfig {
			mode: SyncMode::Warp,
			max_parallel_downloads: 1,
			max_blocks_per_request: 64,
			min_peers_to_start_warp_sync: None,
			metrics_registry: None,
			state_request_protocol_name: ProtocolName::from("/state/2"),
			block_downloader: Arc::new(MockBlockDownloader::new()),
			gap_sync_body_policy: Arc::new(|| Ok(GapSyncBodyPolicy::HeadersOnly)),
		}
	}

	/// A warp-syncing node that finds a recorded state sync resumes it as it was: no warp phase,
	/// so the warp target cannot replace the recorded one. Without a record it warp syncs.
	#[test]
	fn warp_mode_resumes_a_recorded_state_sync_without_a_warp_phase() {
		let client = Arc::new(TestClientBuilder::new().set_no_genesis().build());
		begin_and_wait(
			&*client,
			PartialStateTarget { header: header(1), body: None, justifications: None },
		)
		.unwrap();
		let strategy = PolkadotSyncingStrategy::new(
			warp_mode_config(),
			client,
			Some(WarpSyncConfig::WithTarget(header(5))),
			None,
		)
		.unwrap();
		assert!(strategy.warp.is_none() && strategy.state.is_some());
		assert_eq!(
			strategy.status().best_seen_block,
			Some(1),
			"the recorded target, not the warp one"
		);

		let client = Arc::new(TestClientBuilder::new().set_no_genesis().build());
		let strategy = PolkadotSyncingStrategy::new(
			warp_mode_config(),
			client,
			Some(WarpSyncConfig::WithTarget(header(5))),
			None,
		)
		.unwrap();
		assert!(strategy.warp.is_some() && strategy.state.is_none());
	}

	/// A resumed state sync starts the warp sync over when its target is too old. A parachain
	/// tells by the finalized head it is given: `STALE_TARGET_DISTANCE` blocks or more past the
	/// target. Other chains tell by `STALE_TARGET_FAILED_REQUESTS` state requests failing in a row.
	#[test]
	fn warp_mode_restarts_the_warp_sync_when_the_resumed_target_is_too_old() {
		let network_provider = NetworkServiceProvider::new();
		let network_handle = network_provider.handle();
		// Resume the state sync of block 1.
		let resumed = |warp_sync_config| {
			let client = Arc::new(TestClientBuilder::new().set_no_genesis().build());
			begin_and_wait(
				&*client,
				PartialStateTarget { header: header(1), body: None, justifications: None },
			)
			.unwrap();
			PolkadotSyncingStrategy::new(warp_mode_config(), client, Some(warp_sync_config), None)
				.unwrap()
		};
		let stale = 1 + STALE_TARGET_DISTANCE as u64;

		let mut strategy = resumed(WarpSyncConfig::WithTarget(header(stale - 1)));
		strategy.actions(&network_handle).unwrap();
		assert!(strategy.warp.is_none() && strategy.state.is_some(), "recent enough");
		assert!(strategy.client.resumable_partial_state().unwrap().is_some(), "still recorded");

		let mut strategy = resumed(WarpSyncConfig::WithTarget(header(stale)));
		strategy.actions(&network_handle).unwrap();
		assert!(strategy.warp.is_some() && strategy.state.is_none(), "too old");
		assert!(strategy.client.resumable_partial_state().unwrap().is_none(), "abandoned");

		// Without a finalized head the best block of a peer does not count, however far it is.
		// Each peer is asked for the state, its request fails and it is dropped. That counts once.
		let provider = Arc::new(MockWarpSyncProvider::<Block>::new());
		let mut strategy = resumed(WarpSyncConfig::WithProvider(provider));
		for _ in 0..STALE_TARGET_FAILED_REQUESTS {
			// A bad answer in between does not show that the target is still served.
			strategy.on_generic_response(
				&PeerId::random(),
				StateStrategy::<Block>::STRATEGY_KEY,
				ProtocolName::from("/state/2"),
				Box::new(Vec::<u8>::new()),
			);
			let peer_id = PeerId::random();
			strategy.add_peer(peer_id, Default::default(), stale);
			strategy.actions(&network_handle).unwrap();
			assert!(strategy.warp.is_none() && strategy.state.is_some(), "still asking");
			strategy.on_request_failed(&peer_id, StateStrategy::<Block>::STRATEGY_KEY);
			strategy.remove_peer(&peer_id);
		}
		strategy.actions(&network_handle).unwrap();
		assert!(strategy.warp.is_some() && strategy.state.is_none(), "no peer serves it");
		assert!(strategy.client.resumable_partial_state().unwrap().is_none(), "abandoned");
	}

	/// A failed request reaches `ChainSync` as well. Fast sync counts the failed state requests of
	/// a target it resumed, and abandons the target once peers no longer serve it.
	#[test]
	fn fast_mode_abandons_a_resumed_target_that_peers_no_longer_serve() {
		let network_provider = NetworkServiceProvider::new();
		let network_handle = network_provider.handle();
		let target = header(1);
		let client = client_knowing_header_only(&target);
		begin_and_wait(
			&*client,
			PartialStateTarget { header: target.clone(), body: None, justifications: None },
		)
		.unwrap();
		let config =
			PolkadotSyncingStrategyConfig { mode: SyncMode::LightState, ..warp_mode_config() };
		let mut strategy =
			PolkadotSyncingStrategy::new(config, client.clone(), None, None).unwrap();
		for _ in 0..STALE_TARGET_FAILED_REQUESTS {
			strategy.add_peer(PeerId::random(), target.hash(), 1);
		}
		// The finalized block starts the state sync, which resumes the recorded target.
		strategy.on_block_finalized(&target.hash(), 1);

		for _ in 0..STALE_TARGET_FAILED_REQUESTS {
			assert!(client.resumable_partial_state().unwrap().is_some(), "still asking");
			let actions = strategy.actions(&network_handle).unwrap();
			let (peer_id, key) = actions
				.iter()
				.find_map(|action| match action {
					SyncingAction::StartRequest { peer_id, key, .. } => Some((*peer_id, *key)),
					_ => None,
				})
				.expect("a peer is asked for the state");
			strategy.on_request_failed(&peer_id, key);
		}
		assert!(client.resumable_partial_state().unwrap().is_none(), "abandoned");
	}

	/// A state sync that fails is an error, which stops the node: there is no state for a block
	/// sync to start from. Here the target cannot be recorded, as this database holds block state.
	#[test]
	fn failed_state_sync_is_an_error() {
		let network_provider = NetworkServiceProvider::new();
		let network_handle = network_provider.handle();
		let client = Arc::new(TestClientBuilder::new().build());
		let mut strategy = PolkadotSyncingStrategy::new(
			warp_mode_config(),
			client.clone(),
			Some(WarpSyncConfig::WithTarget(header(5))),
			None,
		)
		.unwrap();
		strategy.warp = None;
		strategy.state = Some(StateStrategy::new(
			client,
			header(1),
			None,
			None,
			std::iter::empty(),
			ProtocolName::from("/state/2"),
		));

		// Nothing happens until the client's task has ended.
		let result = loop {
			match strategy.actions(&network_handle) {
				Ok(actions) if actions.is_empty() => std::thread::yield_now(),
				result => break result,
			}
		};
		assert!(result.is_err());
	}

	/// The record of a download outlives a failed import of its target block, so a restart tries
	/// the import again. If the import of a download completed by an earlier run fails, the
	/// record is abandoned: the next start warp syncs from scratch and does not fail the same
	/// import forever.
	#[test]
	fn failed_import_abandons_a_download_completed_by_an_earlier_run() {
		let network_provider = NetworkServiceProvider::new();
		let network_handle = network_provider.handle();
		// Resume the recorded state sync of block 1 and fail the import of its target.
		let fail_import = |complete| {
			let client = Arc::new(TestClientBuilder::new().set_no_genesis().build());
			let target = PartialStateTarget { header: header(1), body: None, justifications: None };
			begin_and_wait(&*client, target.clone()).unwrap();
			let mut strategy = PolkadotSyncingStrategy::new(
				warp_mode_config(),
				client.clone(),
				Some(WarpSyncConfig::WithTarget(header(5))),
				None,
			)
			.unwrap();
			strategy.state = Some(StateStrategy::new_with_provider(
				Box::new(StateSync::resume(
					client.clone(),
					ResumablePartialState { target, cursor: vec![], complete },
				)),
				std::iter::empty(),
				ProtocolName::from("/state/2"),
			));

			// A download completed earlier has only the import left, and queues it at once.
			let actions = strategy.actions(&network_handle).unwrap();
			assert_eq!(
				actions
					.iter()
					.any(|action| matches!(action, SyncingAction::ImportBlocks { .. })),
				complete,
			);
			strategy.on_blocks_processed(
				0,
				1,
				vec![(
					Err(BlockImportError::VerificationFailed(None, String::from("test-error"))),
					header(1).hash(),
				)],
			);
			assert!(strategy.actions(&network_handle).is_err(), "the node stops either way");
			client
		};

		let client = fail_import(false);
		assert!(
			client.resumable_partial_state().unwrap().is_some(),
			"the next start imports again"
		);

		let client = fail_import(true);
		assert!(client.resumable_partial_state().unwrap().is_none(), "abandoned");
	}
}
