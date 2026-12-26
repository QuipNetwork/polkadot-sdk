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

//! DHT-targeted gossip path for the statement protocol.

mod explicit_affinity;
mod metrics;
mod peer_steering;
mod peers_index;
pub(crate) mod peers_topology;

pub(crate) use metrics::DhtMetrics;

use crate::{affinity::AffinityFilter, LOG_TARGET};
use explicit_affinity::{AffinitySource, ExplicitAffinity, TopicAffinity};
use peer_steering::{score, PeerSteering};
use peers_topology::{DhtAffinity, PeersTopology, PeersTopologyConfig};
use sc_network::{types::ProtocolName, NetworkPeers};
use sc_network_types::PeerId;
use sp_statement_store::{Hash, Statement, SubmitResult, Topic};
use std::{
	cell::RefCell,
	collections::{HashMap, HashSet},
	num::NonZeroUsize,
	sync::{Arc, RwLock},
	time::{Duration, Instant},
};

/// How long the node must stay out of major sync before it re-advertises its filter, so a sync
/// that flaps around its threshold asks peers for one replay, not one per flap.
const MAJOR_SYNC_SETTLE_PERIOD: Duration = Duration::from_secs(5);

/// The reasons a received statement is retained, as a bitmask of independent flags.
///
/// Each set bit records one reason the local node keeps the statement (DHT affinity, explicit
/// affinity). A non-empty mask persists the statement under the normal retention rules. An empty
/// mask marks it transient: admitted like any other statement and removed by the maintenance sweep
/// once propagated, with the usual re-acceptance ban, unless affinity has arrived by then.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RetentionReasonMask(u8);

impl RetentionReasonMask {
	/// No reason to persist: the store keeps the statement only until the first maintenance sweep
	/// after its propagation.
	pub const TRANSIENT: RetentionReasonMask = RetentionReasonMask(0b00);
	/// The local node is one of the closest DHT replicas for one of the statement's topics.
	pub const DHT_AFFINITY: RetentionReasonMask = RetentionReasonMask(0b01);
	/// The local node has explicit affinity for one of the topics.
	pub const EXPLICIT_AFFINITY: RetentionReasonMask = RetentionReasonMask(0b10);

	/// A mask with every reason set.
	pub fn persistent() -> Self {
		RetentionReasonMask(u8::MAX)
	}

	/// Add `reason` to the mask.
	pub fn insert(&mut self, reason: RetentionReasonMask) {
		self.0 |= reason.0;
	}

	/// Whether `reason` is set.
	pub fn contains(&self, reason: RetentionReasonMask) -> bool {
		self.0 & reason.0 == reason.0 && reason.0 != 0
	}

	/// Whether the statement should be persisted.
	pub fn is_persistent(&self) -> bool {
		self.0 != 0
	}

	pub fn label(&self) -> &'static str {
		if *self == Self::persistent() {
			return "persistent";
		}
		match (self.contains(Self::DHT_AFFINITY), self.contains(Self::EXPLICIT_AFFINITY)) {
			(false, false) => "transient",
			(true, false) => "dht",
			(false, true) => "explicit",
			(true, true) => "both",
		}
	}
}

/// Shared affinity view to derive a statement's retention mask.
#[derive(Clone)]
pub(crate) struct RetentionHandle {
	dht_affinity: Arc<RwLock<DhtAffinity>>,
	/// Topics the node has explicit affinity for.
	topic_affinity: Arc<RwLock<TopicAffinity>>,
}

impl RetentionHandle {
	/// A handle seeded with an empty topology, so its resolver persists every statement carrying a
	/// topic until the orchestrator publishes the learned affinity.
	pub(crate) fn new(local_peer: PeerId, replication_factor: NonZeroUsize) -> Self {
		Self {
			dht_affinity: Arc::new(RwLock::new(DhtAffinity::empty(local_peer, replication_factor))),
			topic_affinity: Arc::new(RwLock::new(TopicAffinity::default())),
		}
	}

	/// The resolver the store calls to derive a statement's retention mask.
	pub(crate) fn resolver(&self) -> Box<dyn Fn(&Statement) -> RetentionReasonMask + Send + Sync> {
		let dht_affinity = self.dht_affinity.clone();
		let topic_affinity = self.topic_affinity.clone();
		Box::new(move |stmt| {
			let (Ok(dht), Ok(topics)) = (dht_affinity.read(), topic_affinity.read()) else {
				log::error!(
					target: LOG_TARGET,
					"dht: retention affinity lock poisoned; persisting statement defensively",
				);
				return RetentionReasonMask::persistent();
			};
			let mut mask = RetentionReasonMask::TRANSIENT;
			if dht.is_affine(stmt) {
				mask.insert(RetentionReasonMask::DHT_AFFINITY);
			}
			if topics.is_affine(stmt) {
				mask.insert(RetentionReasonMask::EXPLICIT_AFFINITY);
			}
			mask
		})
	}

	/// Replace the DHT-affinity oracle
	fn set_dht_affinity(&self, dht_affinity: DhtAffinity) {
		if let Ok(mut cell) = self.dht_affinity.write() {
			*cell = dht_affinity;
		}
	}

	/// Replace the explicit topic-affinity oracle
	fn set_topic_affinity(&self, topic_affinity: TopicAffinity) {
		if let Ok(mut cell) = self.topic_affinity.write() {
			*cell = topic_affinity;
		}
	}
}

/// Where a batch of statements goes.
pub(crate) struct PropagationPlan {
	/// For each connected peer, the indices of the statements it should receive.
	pub(crate) targets: Vec<(PeerId, Vec<usize>)>,
	/// Indices of the statements at a dead end: the node is no replica for their topics and has
	/// no routing target ready to receive them.
	pub(crate) dead_ends: Vec<usize>,
}

/// Coordinates the DHT-affinity statement gossip path.
pub(crate) struct DhtOrchestrator {
	/// Local view of statement-store peers known and connected through network topology events.
	peers_topology: PeersTopology,
	/// Tracks the local node's topic affinity and the filters peers advertise.
	explicit_affinity: ExplicitAffinity,
	/// Keeps the connected peer set aligned with the peers the node needs connected.
	peer_steering: PeerSteering,
	/// Shared affinity view the store reads to decide statement retention.
	retention: Option<RetentionHandle>,
	/// Prometheus metrics.
	metrics: Option<DhtMetrics>,
	/// When the node was last seen major-syncing.
	major_sync_seen_at: Option<Instant>,
}

impl DhtOrchestrator {
	pub(crate) fn new(
		configured_topics: &[Topic],
		bloom_seed: Option<u128>,
		bloom_false_pos: f64,
		local_peer: PeerId,
		peers_topology_config: PeersTopologyConfig,
		protocol: ProtocolName,
		metrics: Option<DhtMetrics>,
	) -> Self {
		Self {
			peers_topology: PeersTopology::new(local_peer, peers_topology_config),
			explicit_affinity: ExplicitAffinity::new(
				configured_topics,
				bloom_seed,
				bloom_false_pos,
			),
			peer_steering: PeerSteering::new(protocol),
			retention: None,
			metrics,
			major_sync_seen_at: None,
		}
	}

	/// Install the handle the store reads to decide statement retention.
	pub(crate) fn set_retention_handle(&mut self, handle: RetentionHandle) {
		self.retention = Some(handle);
		// Seed both oracles from the current state so configured topics and the learned topology
		// drive retention before the first peer or subscription event publishes them.
		self.publish_dht_affinity();
		self.publish_topic_affinity();
	}

	/// The resolver the store calls to derive a statement's retention mask, if retention is wired.
	pub(crate) fn retention_resolver(
		&self,
	) -> Option<Box<dyn Fn(&Statement) -> RetentionReasonMask + Send + Sync>> {
		self.retention.as_ref().map(RetentionHandle::resolver)
	}

	/// Refresh the store's DHT-affinity oracle
	fn publish_dht_affinity(&self) {
		if let Some(handle) = &self.retention {
			handle.set_dht_affinity(self.peers_topology.dht_affinity());
		}
	}

	/// Refresh the store's explicit topic-affinity oracle
	fn publish_topic_affinity(&self) {
		if let Some(handle) = &self.retention {
			handle.set_topic_affinity(self.explicit_affinity.topic_affinity());
		}
	}

	fn report_topology_size(&self) {
		if let Some(metrics) = &self.metrics {
			metrics.set_topology_size(
				self.peers_topology.known_peers_count(),
				self.peers_topology.connected_peers().count(),
				self.peers_topology.dht_eligible_peers_count(),
			);
		}
	}

	pub(crate) fn on_peers_discovered(&mut self, peers: impl IntoIterator<Item = PeerId>) {
		self.peers_topology.on_peers_discovered(peers);
		self.report_topology_size();
	}

	pub(crate) fn on_peer_identified(&mut self, peer: PeerId, supports_statement_protocol: bool) {
		self.peers_topology.on_peer_identified(peer, supports_statement_protocol);
		// Changes the DHT peer index, hence affinity.
		self.publish_dht_affinity();
		self.report_topology_size();
	}

	// === RPC-subscription source ===

	/// Refresh the topics the node has affinity for through its active RPC subscriptions.
	pub(crate) fn set_rpc_subscription_topics(&mut self, topics: &HashSet<Topic>) {
		if self
			.explicit_affinity
			.replace_source_topics(AffinitySource::RpcSubscription, topics)
		{
			self.publish_topic_affinity();
		}
	}

	// === Advertise own filter ===

	/// The [`AffinityFilter`] for a newly connected peer, the one that every peer holds.
	pub(crate) fn advertised_filter(&self) -> AffinityFilter {
		self.explicit_affinity.advertised_filter()
	}

	/// The filters due for a broadcast, in sending order. After major sync the advertised filter
	/// goes ahead of a changed one.
	pub(crate) fn take_filters_to_broadcast(&mut self) -> Vec<AffinityFilter> {
		self.explicit_affinity.take_filters_to_broadcast()
	}

	// === Notification-substream events ===

	pub(crate) fn on_substream_opened(&mut self, peer: PeerId) {
		self.peers_topology.on_substream_opened(peer);
		self.peer_steering.on_substream_opened(peer);
		// Adds the peer to the DHT index, hence affinity.
		self.publish_dht_affinity();
		self.report_topology_size();
		log::trace!(target: LOG_TARGET, "dht: on_substream_opened {peer}");
	}

	pub(crate) fn on_substream_closed(&mut self, peer: PeerId) {
		self.peers_topology.on_substream_closed(peer);
		self.peer_steering.on_substream_closed(peer);
		// The filter arrived over this substream, so it lives exactly as long.
		self.explicit_affinity.on_substream_closed(peer);
		self.report_topology_size();
		log::trace!(target: LOG_TARGET, "dht: on_substream_closed {peer}");
	}

	pub(crate) fn on_peer_filter_update(&mut self, peer: PeerId, filter: AffinityFilter) {
		self.explicit_affinity.on_peer_filter_update(peer, filter);
	}

	/// Exclude `peer` from the DHT index but keep its filter: steering would otherwise dial it and
	/// routing would count it as a replica, while the propagation plan must still serve it.
	pub(crate) fn on_peer_without_dht(&mut self, peer: PeerId) {
		self.peers_topology.on_peer_without_dht(peer);
		// Changes the DHT peer index, hence affinity.
		self.publish_dht_affinity();
		self.report_topology_size();
	}

	/// Exclude the light `peer` from the DHT index: steering would otherwise dial it and routing
	/// would count it as a replica.
	pub(crate) fn on_light_peer(&mut self, peer: PeerId) {
		if self.peers_topology.on_light_peer(peer) {
			self.publish_dht_affinity();
		}
		self.report_topology_size();
	}

	// === Forward decision ===

	/// Whether `peer` is a DHT routing target for a statement.
	///
	/// Checking a topic scans the peer index, so the answer is cached per topic for the
	/// predicate's lifetime.
	pub(crate) fn dht_target_predicate(&self, peer: PeerId) -> impl Fn(&Statement) -> bool + '_ {
		let topics = RefCell::new(HashMap::new());
		move |stmt: &Statement| {
			stmt.topics().iter().any(|topic| {
				*topics
					.borrow_mut()
					.entry(*topic)
					.or_insert_with(|| self.peers_topology.is_routing_target(*topic, &peer))
			})
		}
	}

	// === Post-submit hook ===

	/// Score peer on the outcome of importing a statement it sent: a valid statement rewards it, an
	/// invalid one punishes it, a resend of a removed and banned statement (`KnownExpired`) costs
	/// it a little, and our-side outcomes (`Rejected`, `InternalError`) leave it untouched.
	pub(crate) fn on_statement_imported(&mut self, peer: PeerId, result: &SubmitResult) {
		let change = match result {
			SubmitResult::New | SubmitResult::Known => score::GOOD_ACTION,
			SubmitResult::Invalid(_) => score::BAD_ACTION,
			SubmitResult::KnownExpired => score::WASTEFUL_ACTION,
			SubmitResult::Rejected(_) | SubmitResult::InternalError(_) => return,
		};
		self.peer_steering.update_score(peer, change);
	}

	/// Punish peer for a protocol-level fault detected before import: a duplicate statement or an
	/// undecodable message.
	pub(crate) fn on_peer_misbehaved(&mut self, peer: PeerId) {
		self.peer_steering.update_score(peer, score::BAD_ACTION);
	}

	// === Periodic ticks & post-iteration hooks ===

	/// Plan where each of `statements` goes. A statement with topics is also a dead end when the
	/// node is no replica for it and none of its routing targets `can_receive`, even if a filter
	/// matches it.
	///
	/// A peer is a target for a statement when it is a DHT routing target for one of the
	/// statement's topics ([`PeersTopology::routing_targets`]) or its advertised filter matches the
	/// statement ([`ExplicitAffinity::peers_with_explicit_affinity`]).
	pub(crate) fn propagation_plan(
		&self,
		statements: &[(u64, Hash, Statement)],
		can_receive: impl Fn(&PeerId) -> bool,
	) -> PropagationPlan {
		let mut statements_by_peer: HashMap<PeerId, Vec<usize>> = HashMap::new();
		let mut dead_ends = Vec::new();

		for (index, (_seq, _hash, statement)) in statements.iter().enumerate() {
			let topics = statement.topics();
			let mut targets = self.routing_targets(topics);
			if !topics.is_empty() &&
				!targets.iter().any(&can_receive) &&
				!self.is_replica_for(topics)
			{
				dead_ends.push(index);
			}
			targets.extend(self.explicit_affinity.peers_with_explicit_affinity(statement));

			for peer_id in targets {
				statements_by_peer.entry(peer_id).or_default().push(index);
			}
		}

		PropagationPlan { targets: statements_by_peer.into_iter().collect(), dead_ends }
	}

	/// The DHT routing targets of a statement on `topics`.
	pub(crate) fn routing_targets(&self, topics: &[Topic]) -> HashSet<PeerId> {
		topics
			.iter()
			.flat_map(|topic| self.peers_topology.routing_targets(*topic))
			.collect()
	}

	/// The connected DHT peers, farthest from the local node first.
	pub(crate) fn peers_farthest_first(&self) -> Vec<PeerId> {
		self.peers_topology.connected_farthest_first()
	}

	/// Whether the local node is a DHT replica for one of `topics`.
	pub(crate) fn is_replica_for(&self, topics: &[Topic]) -> bool {
		topics.iter().any(|topic| self.peers_topology.is_replica_for(*topic))
	}

	/// Recompute the peers the node needs connected, those covering its topics, its routing peers
	/// and the reserved peers without the DHT path, and hand them to peer steering.
	pub(crate) fn on_pending_affinities(&mut self) {
		self.on_pending_affinities_at(Instant::now());
	}

	fn on_pending_affinities_at(&mut self, now: Instant) {
		self.peer_steering.update_unreachable_peers(now);
		self.peer_steering.update_paused_peers(now);
		let topics = self.explicit_affinity.topics();
		let is_skipped = |peer: &PeerId| {
			self.peer_steering.is_unreachable(peer) || self.peer_steering.is_paused(peer)
		};
		let mut desired = self.peers_topology.peers_for_topics(&topics, &is_skipped);
		desired.extend(self.peers_topology.peers_for_routing(&is_skipped));
		// A reserved peer without the DHT path stays reserved: releasing a peer this node dialed
		// closes its substream, and steering dials no peer outside the index again.
		desired.extend(
			self.peer_steering
				.reserved_peers()
				.filter(|peer| self.peers_topology.is_without_dht(peer)),
		);
		self.peer_steering.update_peers_needing_connections(desired);
		if let Some(metrics) = &self.metrics {
			metrics.set_desired_unconnected_peers(self.peer_steering.peers_to_connect().len());
			metrics.set_unreachable_peers(self.peer_steering.unreachable_count());
		}
	}

	/// Reserve the peers the node needs connected and release the rest, through the statement
	/// protocol's reserved set on `network`.
	pub(crate) fn refresh_connections<N: NetworkPeers>(&mut self, network: &N) {
		self.peer_steering.refresh_connections(network);
	}

	/// Release `peer` from the reserved set so the next disconnect closes its substream: litep2p
	/// ignores disconnects of reserved peers.
	pub(crate) fn release_reserved_peer<N: NetworkPeers>(&mut self, network: &N, peer: PeerId) {
		if self.peer_steering.is_reserved(&peer) {
			self.peer_steering.release_peer(network, peer);
		}
	}

	/// Keep `peer` away for [`peer_steering::DISCONNECT_PAUSE`]: steering leaves it unreserved and
	/// the handler rejects its inbound substream.
	pub(crate) fn pause_peer(&mut self, peer: PeerId) {
		self.peer_steering.pause_peer(peer, Instant::now());
	}

	/// Whether `peer` is paused after a disconnect for its behavior.
	pub(crate) fn is_paused(&self, peer: &PeerId) -> bool {
		self.peer_steering.is_paused(peer)
	}

	/// Whether peer steering holds `peer` in the statement protocol's reserved set.
	pub(crate) fn is_reserved(&self, peer: &PeerId) -> bool {
		self.peer_steering.is_reserved(peer)
	}

	#[cfg(test)]
	pub(crate) fn update_peers_needing_connections(
		&mut self,
		peers: impl IntoIterator<Item = PeerId>,
	) {
		self.peer_steering.update_peers_needing_connections(peers);
	}

	pub(crate) fn evict_stale_peers(&mut self) {
		if self.peers_topology.evict(Instant::now()) {
			self.publish_dht_affinity();
		}
		self.report_topology_size();
	}

	pub(crate) fn on_major_sync(&mut self) {
		self.major_sync_seen_at = Some(Instant::now());
		self.explicit_affinity.mark_local_filter_stale();
	}

	/// Whether the node has stayed out of major sync for `MAJOR_SYNC_SETTLE_PERIOD`.
	pub(crate) fn major_sync_settled(&self) -> bool {
		self.major_sync_seen_at
			.is_none_or(|seen_at| seen_at.elapsed() >= MAJOR_SYNC_SETTLE_PERIOD)
	}
}
#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		config::DEFAULT_BLOOM_FALSE_POS_RATE,
		test_helpers::{filter_over, nz, peer, statement_on, topic, topology_config},
	};
	use peer_steering::{DISCONNECT_PAUSE, UNREACHABLE_AFTER, UNREACHABLE_RETRY_AFTER};
	use sp_statement_store::{InvalidReason, RejectionReason};

	fn orchestrator() -> DhtOrchestrator {
		DhtOrchestrator::new(
			&[],
			None,
			DEFAULT_BLOOM_FALSE_POS_RATE,
			PeerId::random(),
			topology_config(20, 3),
			"/statement/test".into(),
			None,
		)
	}

	/// Like [`orchestrator`] but with a deterministic local identity, so the XOR routing
	/// distances the propagation tests assert on stay reproducible across runs.
	fn orchestrator_with(local_seed: u8, config: PeersTopologyConfig) -> DhtOrchestrator {
		DhtOrchestrator::new(
			&[],
			None,
			DEFAULT_BLOOM_FALSE_POS_RATE,
			peer(local_seed),
			config,
			"/statement/test".into(),
			None,
		)
	}

	fn statement(seed: u8, topics: &[Topic]) -> (u64, Hash, Statement) {
		let mut statement = Statement::new();
		statement.set_plain_data(vec![seed]);
		for (index, topic) in topics.iter().enumerate() {
			statement.set_topic(index, *topic);
		}
		(seed as u64, statement.hash(), statement)
	}

	/// Routing targets `propagation_plan` is expected to reach for `topics`, taken from the
	/// already-tested [`PeersTopology::routing_targets`] rather than recomputed from XOR distances.
	fn routing_targets(orchestrator: &DhtOrchestrator, topics: &[Topic]) -> Vec<PeerId> {
		let mut targets: Vec<PeerId> = topics
			.iter()
			.flat_map(|topic| orchestrator.peers_topology.routing_targets(*topic))
			.collect();
		targets.sort();
		targets.dedup();
		targets
	}

	#[test]
	fn routes_a_statement_to_the_union_of_its_topics_routing_targets_once() {
		let mut orchestrator = orchestrator_with(1, topology_config(20, 3));
		for seed in 2u8..=60 {
			let peer = peer(seed);
			orchestrator.on_peers_discovered([peer]);
			orchestrator.on_peer_identified(peer, /* supports_statement_protocol */ true);
			orchestrator.on_substream_opened(peer);
		}
		let topics = [Topic([7; 32]), Topic([42; 32])];
		let expected = routing_targets(&orchestrator, &topics);
		assert!(!expected.is_empty(), "fixture must yield routing targets");

		let plan = orchestrator.propagation_plan(&[statement(1, &topics)], |_| true).targets;

		let mut planned: Vec<PeerId> = plan.iter().map(|(peer, _)| *peer).collect();
		planned.sort();
		assert_eq!(planned, expected);
		assert!(
			plan.iter().all(|(_, indices)| indices == &[0]),
			"a target receives the statement once however many of its topics route there"
		);
	}

	#[test]
	fn batches_statements_bound_for_the_same_peer() {
		let mut orchestrator = orchestrator_with(1, topology_config(20, 3));
		for seed in 2u8..=60 {
			let peer = peer(seed);
			orchestrator.on_peers_discovered([peer]);
			orchestrator.on_peer_identified(peer, /* supports_statement_protocol */ true);
			orchestrator.on_substream_opened(peer);
		}
		let topic = Topic([7; 32]);
		let target = *routing_targets(&orchestrator, &[topic])
			.first()
			.expect("fixture must yield a routing target");

		let plan = orchestrator
			.propagation_plan(&[statement(1, &[topic]), statement(2, &[topic])], |_| true)
			.targets;

		let batch = plan
			.iter()
			.find(|(peer, _)| *peer == target)
			.map(|(_, indices)| indices.clone())
			.expect("the shared target must be planned");
		assert_eq!(batch, vec![0, 1]);
	}

	/// A DHT-affinity oracle from many peers with one replica per topic, leaving the local node
	/// non-affine for most topics, paired with one such non-affine topic.
	fn dht_without_local_affinity() -> (DhtAffinity, Topic) {
		let mut topology = PeersTopology::new(peer(1), topology_config(1, 1));
		let peers: Vec<_> = (2u8..=200).map(peer).collect();
		topology.on_peers_discovered(peers.clone());
		for peer in &peers {
			topology.on_peer_identified(*peer, /* supports_statement_protocol */ true);
		}
		let dht = topology.dht_affinity();
		let topic = (0u8..=255)
			.map(topic)
			.find(|topic| !dht.is_affine(&statement_on(*topic)))
			.expect("199 peers leave some topic without local DHT affinity");
		(dht, topic)
	}

	#[test]
	fn resolver_persists_with_an_empty_seeded_topology() {
		// Knowing no peers, the local node is the sole replica for every topic, so it persists.
		assert!(RetentionHandle::new(peer(1), nz(1)).resolver()(&statement_on(topic(1)))
			.is_persistent());
	}

	#[test]
	fn resolver_marks_explicit_affinity() {
		let (dht, topic) = dht_without_local_affinity();
		let handle = RetentionHandle::new(peer(1), nz(1));
		handle.set_dht_affinity(dht);
		handle.set_topic_affinity(
			ExplicitAffinity::new(&[topic], None, DEFAULT_BLOOM_FALSE_POS_RATE).topic_affinity(),
		);

		let mask = handle.resolver()(&statement_on(topic));

		assert!(mask.contains(RetentionReasonMask::EXPLICIT_AFFINITY));
		assert!(!mask.contains(RetentionReasonMask::DHT_AFFINITY));
		assert!(mask.is_persistent());
	}

	#[test]
	fn resolver_marks_dht_affinity_when_local_is_a_replica() {
		// An empty topology makes the local node a replica for every topic.
		let handle = RetentionHandle::new(peer(1), nz(1));
		handle.set_dht_affinity(PeersTopology::new(peer(1), topology_config(20, 1)).dht_affinity());

		let mask = handle.resolver()(&statement_on(topic(9)));

		assert!(mask.contains(RetentionReasonMask::DHT_AFFINITY));
		assert!(!mask.contains(RetentionReasonMask::EXPLICIT_AFFINITY));
	}

	#[test]
	fn resolver_is_transient_without_any_affinity() {
		let (dht, topic) = dht_without_local_affinity();
		let handle = RetentionHandle::new(peer(1), nz(1));
		handle.set_dht_affinity(dht);

		assert_eq!(handle.resolver()(&statement_on(topic)), RetentionReasonMask::TRANSIENT);
	}

	#[test]
	fn publish_dht_affinity_reflects_the_orchestrator_topology() {
		let mut orchestrator = DhtOrchestrator::new(
			&[],
			None,
			DEFAULT_BLOOM_FALSE_POS_RATE,
			peer(1),
			topology_config(1, 1),
			"/statement/test".into(),
			None,
		);
		let handle = RetentionHandle::new(peer(1), nz(1));
		orchestrator.set_retention_handle(handle.clone());

		// Identify enough peers that the local node loses DHT affinity for some topic; each
		// `on_peer_identified` refreshes the published oracle.
		let peers: Vec<_> = (2u8..=200).map(peer).collect();
		orchestrator.on_peers_discovered(peers.clone());
		for peer in &peers {
			orchestrator.on_peer_identified(*peer, /* supports_statement_protocol */ true);
		}

		let dht = orchestrator.peers_topology.dht_affinity();
		let non_affine = (0u8..=255)
			.map(topic)
			.find(|topic| !dht.is_affine(&statement_on(*topic)))
			.expect("199 peers leave some topic without local DHT affinity");
		assert_eq!(handle.resolver()(&statement_on(non_affine)), RetentionReasonMask::TRANSIENT);
	}

	#[test]
	fn evicting_peers_refreshes_published_dht_affinity() {
		let mut orchestrator = orchestrator_with(1, topology_config(1, 1));
		let handle = RetentionHandle::new(peer(1), nz(1));
		orchestrator.set_retention_handle(handle.clone());

		let remote = peer(2);
		let statement = statement_on(Topic(sp_crypto_hashing::blake2_256(&remote.to_bytes())));
		orchestrator.on_peer_identified(remote, true);
		orchestrator.on_substream_opened(remote);
		orchestrator.on_substream_closed(remote);
		assert_eq!(handle.resolver()(&statement), RetentionReasonMask::TRANSIENT);

		// Exceed the 8192-peer cap using discovery alone
		orchestrator.on_peers_discovered((0u64..8192).map(|seed| {
			let mut bytes = [0u8; 34];
			bytes[1] = 32;
			bytes[2..10].copy_from_slice(&seed.to_le_bytes());
			PeerId::from_bytes(&bytes).expect("identity multihash peer id; qed")
		}));
		assert_eq!(orchestrator.peers_topology.known_peers_count(), 8193);
		assert_eq!(orchestrator.peers_topology.dht_eligible_peers_count(), 1);

		orchestrator.evict_stale_peers();

		assert_eq!(orchestrator.peers_topology.known_peers_count(), 8192);
		assert_eq!(orchestrator.peers_topology.dht_eligible_peers_count(), 0);
		assert!(orchestrator.peers_topology.dht_affinity().is_affine(&statement));
		assert_eq!(handle.resolver()(&statement), RetentionReasonMask::DHT_AFFINITY);
	}

	#[test]
	fn set_retention_handle_publishes_configured_topics() {
		// Configured topics must drive retention from the moment the handle is installed, before
		// any peer or subscription event.
		let mut orchestrator = DhtOrchestrator::new(
			&[topic(1)],
			None,
			DEFAULT_BLOOM_FALSE_POS_RATE,
			peer(1),
			topology_config(1, 1),
			"/statement/test".into(),
			None,
		);
		let handle = RetentionHandle::new(peer(1), nz(1));
		orchestrator.set_retention_handle(handle.clone());

		assert!(handle.resolver()(&statement_on(topic(1)))
			.contains(RetentionReasonMask::EXPLICIT_AFFINITY));
	}

	#[test]
	fn set_rpc_subscription_topics_publishes_topic_affinity() {
		let mut orchestrator = DhtOrchestrator::new(
			&[],
			None,
			DEFAULT_BLOOM_FALSE_POS_RATE,
			peer(1),
			topology_config(1, 1),
			"/statement/test".into(),
			None,
		);
		let handle = RetentionHandle::new(peer(1), nz(1));
		orchestrator.set_retention_handle(handle.clone());
		assert!(!handle.resolver()(&statement_on(topic(1)))
			.contains(RetentionReasonMask::EXPLICIT_AFFINITY));

		// A subscription change reaches the store's oracle.
		orchestrator.set_rpc_subscription_topics(&HashSet::from([topic(1)]));

		assert!(handle.resolver()(&statement_on(topic(1)))
			.contains(RetentionReasonMask::EXPLICIT_AFFINITY));
	}

	#[test]
	fn resolver_marks_both_affinities() {
		// An empty topology makes the local node a DHT replica for every topic; configure the same
		// topic so both retention reasons hold at once.
		let handle = RetentionHandle::new(peer(1), nz(1));
		handle.set_dht_affinity(PeersTopology::new(peer(1), topology_config(20, 1)).dht_affinity());
		handle.set_topic_affinity(
			ExplicitAffinity::new(&[topic(9)], None, DEFAULT_BLOOM_FALSE_POS_RATE).topic_affinity(),
		);

		let mask = handle.resolver()(&statement_on(topic(9)));

		assert!(mask.contains(RetentionReasonMask::DHT_AFFINITY));
		assert!(mask.contains(RetentionReasonMask::EXPLICIT_AFFINITY));
		assert!(mask.is_persistent());
	}

	#[test]
	fn on_peer_filter_update_stores_the_filter() {
		let mut orchestrator = orchestrator();
		let peer = PeerId::random();

		orchestrator.on_peer_filter_update(peer, filter_over(&[topic(1)]));

		assert!(orchestrator
			.explicit_affinity
			.peer_has_explicit_affinity(peer, &statement_on(topic(1))));
		assert!(!orchestrator
			.explicit_affinity
			.peer_has_explicit_affinity(peer, &statement_on(topic(2))));
	}

	#[test]
	fn plans_a_light_peer_by_its_filter_alone() {
		let mut orchestrator = orchestrator();
		let light_peer = PeerId::random();
		orchestrator.on_peer_filter_update(light_peer, filter_over(&[topic(1)]));
		let statements = [statement(1, &[topic(1)]), statement(2, &[topic(2)])];

		let plan = orchestrator.propagation_plan(&statements, |_| true).targets;

		assert_eq!(plan, vec![(light_peer, vec![0])]);
	}

	#[test]
	fn plan_reports_a_dead_end_without_a_routing_target_off_the_replica_set() {
		let topic_at = |peer: PeerId| Topic(sp_crypto_hashing::blake2_256(&peer.to_bytes()));
		let mut orchestrator = orchestrator_with(1, topology_config(1, 1));
		let remote = peer(2);
		orchestrator.on_peer_identified(remote, true);
		// The remote peer is the replica of the first topic, the local node of the second.
		let statements = [
			statement(1, &[topic_at(remote)]),
			statement(2, &[topic_at(peer(1))]),
			statement(3, &[]),
		];

		assert_eq!(orchestrator.propagation_plan(&statements, |_| true).dead_ends, vec![0]);

		orchestrator.on_substream_opened(remote);
		assert_eq!(orchestrator.propagation_plan(&statements, |_| false).dead_ends, vec![0]);
		assert!(orchestrator.propagation_plan(&statements, |_| true).dead_ends.is_empty());
	}

	#[test]
	fn a_peer_without_dht_leaves_routing_but_keeps_its_filter() {
		let mut orchestrator = orchestrator();
		let peer = PeerId::random();
		orchestrator.on_substream_opened(peer);
		orchestrator.on_peer_filter_update(peer, AffinityFilter::match_all(0));
		let statements = [statement(1, &[topic(1)])];

		orchestrator.on_peer_without_dht(peer);

		assert_eq!(orchestrator.peers_topology.connected_peers().count(), 0);
		assert!(orchestrator.peers_topology.routing_targets(topic(1)).is_empty());
		assert_eq!(
			orchestrator.propagation_plan(&statements, |_| true).targets,
			vec![(peer, vec![0])]
		);
	}

	#[test]
	fn a_peer_without_dht_stays_out_of_the_index_until_identify_lists_it() {
		let mut orchestrator = orchestrator_with(1, topology_config(1, 1));
		let handle = RetentionHandle::new(peer(1), nz(1));
		orchestrator.set_retention_handle(handle.clone());
		let remote = peer(2);
		let statement = statement_on(Topic(sp_crypto_hashing::blake2_256(&remote.to_bytes())));
		orchestrator.on_substream_opened(remote);
		orchestrator.on_peer_without_dht(remote);
		assert_eq!(handle.resolver()(&statement), RetentionReasonMask::DHT_AFFINITY);

		orchestrator.on_substream_closed(remote);
		assert_eq!(handle.resolver()(&statement), RetentionReasonMask::DHT_AFFINITY);

		orchestrator.on_peer_identified(remote, true);
		assert_eq!(handle.resolver()(&statement), RetentionReasonMask::TRANSIENT);
	}

	#[test]
	fn a_peer_without_dht_returns_to_the_index_on_a_statement_3_substream() {
		let mut orchestrator = orchestrator_with(1, topology_config(1, 1));
		let handle = RetentionHandle::new(peer(1), nz(1));
		orchestrator.set_retention_handle(handle.clone());
		let remote = peer(2);
		let statement = statement_on(Topic(sp_crypto_hashing::blake2_256(&remote.to_bytes())));
		orchestrator.on_substream_opened(remote);
		orchestrator.on_peer_without_dht(remote);
		orchestrator.on_substream_closed(remote);
		assert_eq!(handle.resolver()(&statement), RetentionReasonMask::DHT_AFFINITY);

		orchestrator.on_substream_opened(remote);
		assert_eq!(handle.resolver()(&statement), RetentionReasonMask::TRANSIENT);
	}

	#[test]
	fn an_identified_light_peer_is_no_replica() {
		let mut orchestrator = orchestrator_with(1, topology_config(1, 1));
		let handle = RetentionHandle::new(peer(1), nz(1));
		orchestrator.set_retention_handle(handle.clone());
		let remote = peer(2);
		let statement = statement_on(Topic(sp_crypto_hashing::blake2_256(&remote.to_bytes())));
		orchestrator.on_peer_identified(remote, true);
		assert_eq!(handle.resolver()(&statement), RetentionReasonMask::TRANSIENT);

		orchestrator.on_light_peer(remote);
		assert_eq!(handle.resolver()(&statement), RetentionReasonMask::DHT_AFFINITY);

		orchestrator.on_peer_identified(remote, true);
		assert_eq!(handle.resolver()(&statement), RetentionReasonMask::DHT_AFFINITY);
	}

	#[test]
	fn a_reserved_peer_without_dht_stays_reserved() {
		let mut orchestrator = orchestrator();
		let dialed = peer(2);
		let dialed_in = peer(3);
		let no_longer_needed = peer(4);
		for remote in [dialed, dialed_in] {
			orchestrator.on_substream_opened(remote);
			orchestrator.on_peer_without_dht(remote);
		}
		orchestrator.peer_steering.reserve([dialed, no_longer_needed]);

		orchestrator.on_pending_affinities();

		assert_eq!(orchestrator.peer_steering.peers_to_release(), vec![no_longer_needed]);
		assert!(orchestrator.peer_steering.peers_to_reserve().is_empty());
	}

	#[test]
	fn substream_close_drops_the_filter() {
		let mut orchestrator = orchestrator();
		let peer = PeerId::random();
		orchestrator.on_substream_opened(peer);
		orchestrator.on_peer_filter_update(peer, filter_over(&[topic(1)]));

		orchestrator.on_substream_closed(peer);

		assert!(!orchestrator
			.explicit_affinity
			.peer_has_explicit_affinity(peer, &statement_on(topic(1))));
	}

	#[test]
	fn take_filters_to_broadcast_reflects_subscription_topics() {
		let mut orchestrator = orchestrator();
		assert!(orchestrator.take_filters_to_broadcast().is_empty());

		orchestrator.set_rpc_subscription_topics(&HashSet::from([topic(1)]));
		let filters = orchestrator.take_filters_to_broadcast();
		assert_eq!(filters.len(), 1, "a subscription topic marks the filter changed");
		assert!(filters[0].contains(&topic(1)));
		assert!(orchestrator.take_filters_to_broadcast().is_empty());
	}

	#[test]
	fn subscription_changes_during_major_sync_repeat_the_filter_from_before_the_sync() {
		let mut orchestrator = orchestrator();
		orchestrator.set_rpc_subscription_topics(&HashSet::from([topic(1)]));
		let before_sync = orchestrator.take_filters_to_broadcast().remove(0);

		orchestrator.on_major_sync();
		orchestrator.set_rpc_subscription_topics(&HashSet::from([topic(1), topic(2)]));
		orchestrator.on_major_sync();
		orchestrator.set_rpc_subscription_topics(&HashSet::from([topic(2), topic(3)]));
		assert_eq!(orchestrator.advertised_filter(), before_sync);

		let filters = orchestrator.take_filters_to_broadcast();
		assert_eq!(filters.len(), 2);
		assert_eq!(filters[0], before_sync);
		assert!(filters[1].contains(&topic(3)));
		assert_eq!(orchestrator.advertised_filter(), filters[1]);
	}

	#[test]
	fn affinity_tick_marks_coverage_peers_for_connection() {
		let mut orchestrator = DhtOrchestrator::new(
			&[topic(1)],
			None,
			DEFAULT_BLOOM_FALSE_POS_RATE,
			peer(1),
			topology_config(1, 3),
			"/statement/test".into(),
			None,
		);

		for seed in 2..=30 {
			orchestrator.on_peers_discovered([peer(seed)]);
			orchestrator.on_peer_identified(peer(seed), true);
		}

		// The tick turns the configured topic into a coverage target. With k=1 the routing peers
		// are few, so the test needs a coverage peer outside them.
		orchestrator.on_pending_affinities();
		let routing = orchestrator.peers_topology.peers_for_routing(|_| false);
		let coverage = orchestrator.peers_topology.peers_for_topics(&[topic(1)], |_| false);
		assert!(coverage.iter().any(|peer| !routing.contains(peer)));

		// Every coverage peer is queued for a connection, since none are connected yet.
		let connect = orchestrator.peer_steering.peers_to_connect();
		assert!(coverage.iter().all(|peer| connect.contains(peer)));
	}

	#[test]
	fn affinity_tick_marks_routing_peers_for_connection() {
		let mut orchestrator = orchestrator_with(1, topology_config(3, 3));
		for seed in 2..=6 {
			orchestrator.on_peers_discovered([peer(seed)]);
			orchestrator.on_peer_identified(peer(seed), true);
		}

		// Without topics the desired set is the routing peers alone, none connected yet.
		orchestrator.on_pending_affinities();
		let mut routing = orchestrator.peers_topology.peers_for_routing(|_| false);
		let mut connect = orchestrator.peer_steering.peers_to_connect();
		routing.sort();
		connect.sort();
		assert!(routing.len() >= 3, "the three nearest, plus the far buckets they leave uncovered");
		assert_eq!(connect, routing);
	}

	#[test]
	fn a_paused_peer_gives_its_place_to_the_next_until_the_pause_ends() {
		let mut orchestrator = DhtOrchestrator::new(
			&[topic(1)],
			None,
			DEFAULT_BLOOM_FALSE_POS_RATE,
			peer(1),
			topology_config(2, 3),
			"/statement/test".into(),
			None,
		);
		for seed in 2..=30 {
			orchestrator.on_peers_discovered([peer(seed)]);
			orchestrator.on_peer_identified(peer(seed), true);
		}
		let start = Instant::now();
		let routing = orchestrator.peers_topology.peers_for_routing(|_| false)[0];
		let coverage = orchestrator.peers_topology.peers_for_topics(&[topic(1)], |_| false)[0];
		orchestrator.on_pending_affinities_at(start);
		let places = orchestrator.peer_steering.peers_to_reserve().len();

		orchestrator.peer_steering.pause_peer(routing, start);
		orchestrator.peer_steering.pause_peer(coverage, start);

		// A dial-in leaves the pause running.
		orchestrator.on_substream_opened(routing);
		orchestrator.on_substream_closed(routing);
		orchestrator.on_pending_affinities_at(start + DISCONNECT_PAUSE - Duration::from_secs(1));
		let reserve = orchestrator.peer_steering.peers_to_reserve();
		for paused in [routing, coverage] {
			assert!(orchestrator.is_paused(&paused));
			assert!(!reserve.contains(&paused));
		}
		assert!(reserve.len() >= places, "the next candidates took the places");

		orchestrator.on_pending_affinities_at(start + DISCONNECT_PAUSE);
		let reserve = orchestrator.peer_steering.peers_to_reserve();
		for paused in [routing, coverage] {
			assert!(!orchestrator.is_paused(&paused));
			assert!(reserve.contains(&paused));
		}
	}

	#[test]
	fn affinity_tick_replaces_routing_peers_that_never_connect() {
		let mut orchestrator = orchestrator_with(1, topology_config(1, 3));
		for seed in 2..=30 {
			orchestrator.on_peers_discovered([peer(seed)]);
			orchestrator.on_peer_identified(peer(seed), true);
		}
		// An open substream keeps the marks, which the first substream after none would clear.
		orchestrator.on_substream_opened(peer(2));
		let start = Instant::now();
		orchestrator.on_pending_affinities_at(start);
		let unreachable = orchestrator.peer_steering.peers_to_connect();
		assert!(!unreachable.is_empty());
		orchestrator.peer_steering.reserve(unreachable.iter().copied());

		orchestrator.on_pending_affinities_at(start);
		let marked_at = start + UNREACHABLE_AFTER;
		orchestrator.on_pending_affinities_at(marked_at);

		let replacements = orchestrator.peer_steering.peers_to_connect();
		assert!(!replacements.is_empty());
		assert!(replacements.iter().all(|peer| !unreachable.contains(peer)));
		let mut release = orchestrator.peer_steering.peers_to_release();
		let mut sorted_unreachable = unreachable.clone();
		release.sort();
		sorted_unreachable.sort();
		assert_eq!(release, sorted_unreachable);

		orchestrator.peer_steering.reserve(replacements.iter().copied());
		for replacement in replacements {
			orchestrator.on_substream_opened(replacement);
		}

		// The retry dials the unreachable peers again, and the replacements serve meanwhile.
		let retried_at = marked_at + UNREACHABLE_RETRY_AFTER;
		orchestrator.on_pending_affinities_at(retried_at);
		let mut connect = orchestrator.peer_steering.peers_to_connect();
		connect.sort();
		assert_eq!(connect, sorted_unreachable);

		orchestrator.on_pending_affinities_at(retried_at + UNREACHABLE_AFTER);
		assert!(orchestrator.peer_steering.peers_to_connect().is_empty());
	}

	#[test]
	fn affinity_tick_replaces_a_coverage_peer_that_never_connects() {
		let mut orchestrator = DhtOrchestrator::new(
			&[topic(1)],
			None,
			DEFAULT_BLOOM_FALSE_POS_RATE,
			peer(1),
			topology_config(2, 3),
			"/statement/test".into(),
			None,
		);
		for seed in 2..=30 {
			orchestrator.on_peers_discovered([peer(seed)]);
			orchestrator.on_peer_identified(peer(seed), true);
		}
		let topology = &orchestrator.peers_topology;
		let unreachable = topology.peers_for_topics(&[topic(1)], |_| false)[0];
		let replacement = topology.peers_for_topics(&[topic(1)], |peer| *peer == unreachable)[0];
		// A routing peer is dialed anyway, so the replacement must come from coverage alone.
		assert!(!topology.peers_for_routing(|_| false).contains(&replacement));

		let start = Instant::now();
		orchestrator.on_pending_affinities_at(start);
		assert!(!orchestrator.peer_steering.peers_to_connect().contains(&replacement));
		orchestrator.peer_steering.reserve([unreachable]);

		orchestrator.on_pending_affinities_at(start);
		orchestrator.on_pending_affinities_at(start + UNREACHABLE_AFTER);

		let connect = orchestrator.peer_steering.peers_to_connect();
		assert!(connect.contains(&replacement));
		assert!(!connect.contains(&unreachable));
	}

	#[test]
	fn valid_statements_reward_the_sender() {
		let mut orchestrator = orchestrator_with(1, topology_config(20, 3));
		let peer = peer(2);
		orchestrator.on_substream_opened(peer);

		// A new statement and one we already hold are both honest relays, each rewarded.
		orchestrator.on_statement_imported(peer, &SubmitResult::New);
		orchestrator.on_statement_imported(peer, &SubmitResult::Known);

		assert_eq!(orchestrator.peer_steering.score_of(&peer), Some(2 * score::GOOD_ACTION));
	}

	#[test]
	fn faults_punish_the_peer() {
		let mut orchestrator = orchestrator_with(1, topology_config(20, 3));
		let peer = peer(2);
		orchestrator.on_substream_opened(peer);

		// An invalid statement and a pre-import fault (duplicate or bad message) both punish.
		orchestrator.on_statement_imported(peer, &SubmitResult::Invalid(InvalidReason::BadProof));
		orchestrator.on_peer_misbehaved(peer);

		assert_eq!(orchestrator.peer_steering.score_of(&peer), Some(2 * score::BAD_ACTION));
	}

	#[test]
	fn resent_banned_statement_costs_the_sender_a_little() {
		let mut orchestrator = orchestrator_with(1, topology_config(20, 3));
		let peer = peer(2);
		orchestrator.on_substream_opened(peer);

		// A forwarded transient statement comes back after the store swept and banned it.
		orchestrator.on_statement_imported(peer, &SubmitResult::KnownExpired);

		let peer_score = orchestrator.peer_steering.score_of(&peer);
		assert_eq!(peer_score, Some(score::WASTEFUL_ACTION));
		assert!(peer_score.is_some_and(|value| score::BAD_ACTION < value && value < 0));
	}

	#[test]
	fn our_side_outcomes_leave_the_score_unchanged() {
		let mut orchestrator = orchestrator_with(1, topology_config(20, 3));
		let peer = peer(2);
		orchestrator.on_substream_opened(peer);

		// A full store is our condition, not the peer's fault, so no score moves.
		orchestrator
			.on_statement_imported(peer, &SubmitResult::Rejected(RejectionReason::StoreFull));

		assert_eq!(orchestrator.peer_steering.score_of(&peer), Some(0));
	}

	#[test]
	fn connected_coverage_peer_is_never_disconnected() {
		let mut orchestrator = DhtOrchestrator::new(
			&[topic(1)],
			None,
			DEFAULT_BLOOM_FALSE_POS_RATE,
			peer(1),
			topology_config(1, 3),
			"/statement/test".into(),
			None,
		);

		for seed in 2..=30 {
			orchestrator.on_peers_discovered([peer(seed)]);
			orchestrator.on_peer_identified(peer(seed), true);
		}

		// The first tick selects the coverage peers and queues them for connection. With k=1 the
		// routing peers are few, so the test needs a coverage peer outside them.
		orchestrator.on_pending_affinities();
		let routing = orchestrator.peers_topology.peers_for_routing(|_| false);
		let coverage = orchestrator.peers_topology.peers_for_topics(&[topic(1)], |_| false);
		assert!(coverage.iter().any(|peer| !routing.contains(peer)));

		// The desired peers connect, then the next tick recomputes the target.
		for peer in orchestrator.peer_steering.peers_to_reserve() {
			orchestrator.on_substream_opened(peer);
			orchestrator.peer_steering.reserve([peer]);
		}
		orchestrator.on_pending_affinities();

		// The connected coverage peers stay desired, so peer steering keeps them: nothing left to
		// reserve, nothing to release.
		assert!(orchestrator.peer_steering.peers_to_reserve().is_empty());
		assert!(orchestrator.peer_steering.peers_to_release().is_empty());
	}

	#[test]
	fn default_mask_is_transient() {
		assert_eq!(RetentionReasonMask::default(), RetentionReasonMask::TRANSIENT);
		assert!(!RetentionReasonMask::TRANSIENT.is_persistent());
		assert!(!RetentionReasonMask::TRANSIENT.contains(RetentionReasonMask::DHT_AFFINITY));
	}

	#[test]
	fn persistent_mask_holds_every_reason() {
		let mask = RetentionReasonMask::persistent();
		assert!(mask.is_persistent());
		assert!(mask.contains(RetentionReasonMask::DHT_AFFINITY));
		assert!(mask.contains(RetentionReasonMask::EXPLICIT_AFFINITY));
	}

	#[test]
	fn insert_sets_one_reason_at_a_time() {
		let mut mask = RetentionReasonMask::default();
		mask.insert(RetentionReasonMask::EXPLICIT_AFFINITY);
		assert!(mask.is_persistent());
		assert!(mask.contains(RetentionReasonMask::EXPLICIT_AFFINITY));
		assert!(!mask.contains(RetentionReasonMask::DHT_AFFINITY));
	}
}
