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

use super::peers_index::{Key, PeersIndex};
use bitvec::{order::Msb0, view::BitView};
use sc_network_types::PeerId;
use sp_statement_store::{Statement, Topic};
use std::{
	cmp::Reverse,
	collections::{HashMap, HashSet},
	num::NonZeroUsize,
	time::{Duration, Instant},
};

#[derive(Debug, Clone)]
pub struct PeersTopologyConfig {
	/// Number of statement-protocol peers responsible for storing a topic.
	///
	/// The DHT-affinity decision uses this to decide whether the local node belongs to the
	/// K-closest peers for a topic according to the locally learned topology.
	pub replication_factor: NonZeroUsize,
	/// Maximum number of connected non-replica nodes that we gossip to.
	///
	/// This caps only the routing leg of `routing_targets`: connected replicas of a topic
	/// are always forwarding candidates.
	pub gossip_target: NonZeroUsize,
}

#[derive(Debug, Clone)]
struct PeerInfo {
	supports_protocol: bool,
	/// The peer speaks the protocol without the DHT path, so identify must not index it.
	without_dht: bool,
	/// A light peer stores and routes nothing, so identify must not index it.
	is_light: bool,
	/// The statement notification substream to the peer is open.
	connected: bool,
	/// Cached `peer_key`; the peer id never changes and hashing is costly.
	key: Key,
	/// Monotonic timestamp of the most recent sign of life from this peer, of its substream close,
	/// or of its discovery.
	/// The eviction key for both staleness and the capacity backstop.
	last_seen: Instant,
}

impl PeerInfo {
	fn can_join_dht(&self) -> bool {
		!self.without_dht && !self.is_light
	}
}

/// Evict a disconnected peer that gave no sign of life for this long.
const PEER_STALENESS_TTL: Duration = Duration::from_secs(2 * 60 * 60);

/// Hard cap on `discovered`; bounds memory when discovery outruns staleness eviction.
const MAX_KNOWN_PEERS: usize = 8192;

/// Event-fed local view of statement-store peers that ages out peers unseen for
/// `PEER_STALENESS_TTL`.
///
/// The topology is built from peers learned through DHT discovery, identify metadata and
/// statement notification connections. It computes XOR distances locally over that learned peer
/// set; it does not issue topic-specific Kademlia lookups.
///
/// Topic queries walk the sorted key indexes in increasing XOR distance, without sorting the full
/// peer set.
#[derive(Debug)]
pub struct PeersTopology {
	local_peer: PeerId,
	local_key: Key,
	config: PeersTopologyConfig,
	/// Known remote peers, evicted by [`PeersTopology::evict`] once stale or over
	/// `MAX_KNOWN_PEERS`.
	discovered: HashMap<PeerId, PeerInfo>,
	/// XOR-ordered index of the statement-protocol peers: the candidates for DHT storage,
	/// affinity and forwarding decisions.
	discovered_index: PeersIndex,
	/// XOR-ordered index of the connected peers, i.e. those with an open statement notification
	/// substream.
	connected: PeersIndex,
}

impl PeersTopology {
	pub fn new(local_peer: PeerId, config: PeersTopologyConfig) -> Self {
		Self {
			local_peer,
			local_key: peer_key(&local_peer),
			config,
			discovered: HashMap::new(),
			discovered_index: PeersIndex::default(),
			connected: PeersIndex::default(),
		}
	}

	/// Record `peers` discovered via the DHT.
	///
	/// Used instead of the Kademlia routing table, which is bucket-limited and holds only a
	/// fraction of discovered peers.
	///
	/// A known peer keeps its `last_seen`, because other nodes name a peer long after it left.
	pub fn on_peers_discovered(&mut self, peers: impl IntoIterator<Item = PeerId>) {
		for peer in peers {
			if !self.discovered.contains_key(&peer) {
				self.get_or_insert_peer(peer);
			}
		}
	}

	/// Record statement-protocol support from identify protocol metadata.
	///
	/// Peers that do not support the statement protocol remain known but are excluded from DHT
	/// storage and forwarding decisions.
	pub fn on_peer_identified(&mut self, peer: PeerId, supports_statement_protocol: bool) {
		let info = self.get_or_insert_peer(peer);
		let key = info.key;
		info.supports_protocol = supports_statement_protocol && info.can_join_dht();
		if info.supports_protocol {
			self.discovered_index.insert(key, peer);
		} else {
			self.discovered_index.remove(key, &peer);
		}
	}

	/// Record that the statement notification substream opened.
	///
	/// An open substream implies statement-protocol support.
	pub fn on_substream_opened(&mut self, peer: PeerId) {
		let info = self.get_or_insert_peer(peer);
		let key = info.key;
		info.supports_protocol = true;
		info.without_dht = false;
		info.connected = true;
		self.discovered_index.insert(key, peer);
		self.connected.insert(key, peer);
	}

	/// Drop `peer` from the DHT index and the connected set: it speaks the protocol without the
	/// DHT path. It returns only when identify lists Kademlia with `statement/3` or staging, or
	/// such a substream opens.
	pub fn on_peer_without_dht(&mut self, peer: PeerId) {
		let Some(info) = self.discovered.get_mut(&peer) else { return };
		let key = info.key;
		info.supports_protocol = false;
		info.without_dht = true;
		self.discovered_index.remove(key, &peer);
		self.connected.remove(key, &peer);
	}

	/// Drop the light `peer` from the DHT index until eviction: a light peer id never turns into a
	/// full node. Returns whether the DHT index changed.
	pub fn on_light_peer(&mut self, peer: PeerId) -> bool {
		let info = self.get_or_insert_peer(peer);
		let key = info.key;
		let was_indexed = info.supports_protocol;
		info.is_light = true;
		info.supports_protocol = false;
		self.discovered_index.remove(key, &peer);
		was_indexed
	}

	/// Record that the statement notification substream closed. The mark of a peer without the
	/// DHT path ends with the substream, and identify decides whether the peer joins the DHT
	/// index.
	pub fn on_substream_closed(&mut self, peer: PeerId) {
		let Some(info) = self.discovered.get_mut(&peer) else { return };
		let key = info.key;
		info.connected = false;
		info.last_seen = Instant::now();
		info.without_dht = false;
		self.connected.remove(key, &peer);
	}

	/// Whether `peer` speaks the protocol without the DHT path. The mark lasts while its substream
	/// is open.
	pub fn is_without_dht(&self, peer: &PeerId) -> bool {
		self.discovered.get(peer).is_some_and(|info| info.without_dht)
	}

	#[cfg(test)]
	fn is_connected(&self, peer: &PeerId) -> bool {
		self.discovered.get(peer).is_some_and(|info| info.connected)
	}

	/// The connected statement-protocol peers, those with an open notification substream.
	pub fn connected_peers(&self) -> impl Iterator<Item = PeerId> + '_ {
		self.connected.peers()
	}

	/// Number of known remote peers, including peers without confirmed statement-protocol support.
	pub fn known_peers_count(&self) -> usize {
		self.discovered.len()
	}

	/// Number of known statement-protocol peers, the DHT storage, affinity and forwarding
	/// candidates.
	pub fn dht_eligible_peers_count(&self) -> usize {
		self.discovered_index.peers().count()
	}

	/// Closest known statement-protocol peers for `topic`.
	///
	/// "Closest" is computed over the locally learned statement-protocol peers, not by querying
	/// the network for the true global closest peers.
	#[cfg(test)]
	pub fn closest_known(&self, topic: Topic, limit: usize) -> Vec<PeerId> {
		self.closest_known_keyed(topic, limit)
			.into_iter()
			.map(|(peer, _)| peer)
			.collect()
	}

	/// A standalone DHT-affinity oracle, answering "is the local node a storage replica for a
	/// topic" off the handler thread.
	///
	/// Clones only the data the decision needs — the statement-protocol peer index and the local
	/// identity — not the full topology.
	///
	/// TODO: deep-copies the index on every peer-churn event that republishes the oracle.
	pub fn dht_affinity(&self) -> DhtAffinity {
		DhtAffinity {
			index: self.discovered_index.clone(),
			local_peer: self.local_peer,
			local_key: self.local_key,
			replication_factor: self.config.replication_factor,
		}
	}

	/// Connected peers to forward a statement for `topic` to: every connected replica of the
	/// topic, plus up to `gossip_target` peers closer to it than the local node (routing).
	/// Only the routing leg is capped: capping replicas would deterministically stop the
	/// replica set at `gossip_target + 1` copies instead of `replication_factor`.
	pub fn routing_targets(&self, topic: Topic) -> Vec<PeerId> {
		self.routing_targets_within(topic, self.last_replica(topic))
	}

	/// [`Self::routing_targets`] with a precomputed `last_replica`.
	fn routing_targets_within(
		&self,
		topic: Topic,
		last_replica: Option<(Distance, PeerId)>,
	) -> Vec<PeerId> {
		let local_distance = xor_distance(*topic, self.local_key);
		let gossip_target = self.config.gossip_target.get();
		let mut targets = Vec::new();
		let mut routed = 0;
		for (peer, key) in self.connected.closest(*topic) {
			let distance = xor_distance(*topic, key);
			if last_replica.map_or(true, |last| (distance, peer) <= last) {
				targets.push(peer);
			} else if distance < local_distance && routed < gossip_target {
				targets.push(peer);
				routed += 1;
			} else {
				break;
			}
		}
		targets
	}

	/// Whether `peer` is one of `routing_targets(topic)`.
	pub fn is_routing_target(&self, topic: Topic, peer: &PeerId) -> bool {
		let Some(key) = self.discovered.get(peer).map(|info| info.key) else { return false };
		if !self.connected.contains(key, peer) {
			return false;
		}

		let last_replica = self.last_replica(topic);
		let distance = xor_distance(*topic, key);
		if last_replica.map_or(true, |last| (distance, *peer) <= last) {
			return true;
		}

		if distance >= xor_distance(*topic, self.local_key) {
			return false;
		}

		self.routing_targets_within(topic, last_replica).contains(peer)
	}

	/// The farthest replica of `topic` as `(distance, peer)`. `None` means every peer is a replica.
	fn last_replica(&self, topic: Topic) -> Option<(Distance, PeerId)> {
		let k = self.config.replication_factor.get();
		let mut ranked = Vec::with_capacity(k + 1);
		ranked.extend(
			self.discovered_index
				.closest(*topic)
				.take(k)
				.map(|(peer, key)| (xor_distance(*topic, key), peer)),
		);
		let local = (xor_distance(*topic, self.local_key), self.local_peer);
		ranked.insert(ranked.partition_point(|entry| *entry < local), local);
		ranked.get(k - 1).copied()
	}

	/// The connected peers, farthest from the local node first.
	pub fn connected_farthest_first(&self) -> Vec<PeerId> {
		// The peer farthest from a key is the one closest to the key's complement.
		let opposite = self.local_key.map(|byte| !byte);
		self.connected.closest(opposite).map(|(peer, _)| peer).collect()
	}

	/// Whether the local node is one of the closest DHT storage replicas for `topic`.
	pub fn is_replica_for(&self, topic: Topic) -> bool {
		let local = (self.local_key, self.local_peer);
		let k = self.config.replication_factor.get();
		is_peer_topic_affine(&self.discovered_index, local, local, k, topic)
	}

	/// Local-only explicit-affinity connection candidates for `topics`.
	///
	/// This uses only the locally learned topology, avoiding network lookups that would reveal
	/// explicit-affinity topics, and selects few peers that together cover every topic with a
	/// usable replica.
	///
	/// A peer that `is_skipped` (unreachable or paused) is passed over, so another replica of its
	/// topic takes its place. A connected peer goes first, so the replacement keeps the topic when
	/// the skipped peer is tried again.
	pub fn peers_for_topics(
		&self,
		topics: &[Topic],
		is_skipped: impl Fn(&PeerId) -> bool,
	) -> Vec<PeerId> {
		if topics.is_empty() {
			return Vec::new();
		}

		let pool_size = self.config.replication_factor.get();

		let closest_pools = topics
			.iter()
			.map(|topic| {
				let mut pool = self.closest_known_keyed(*topic, pool_size);
				pool.retain(|(peer, _)| !is_skipped(peer));
				pool
			})
			.collect::<Vec<_>>();

		let mut uncovered = (0..topics.len()).collect::<HashSet<_>>();

		let mut selected = Vec::new();
		let limit = topics.len();
		let is_connected =
			|peer: &PeerId| self.discovered.get(peer).is_some_and(|info| info.connected);

		while !uncovered.is_empty() && selected.len() < limit {
			let Some(best_peer) =
				best_candidate(topics, &closest_pools, &uncovered, &selected, is_connected)
			else {
				break;
			};

			selected.push(best_peer);
			uncovered.retain(|topic_idx| !pool_contains(&closest_pools[*topic_idx], &best_peer));
		}

		selected
	}

	/// Known statement-protocol peers to keep connected: the `replication_factor` nearest peers,
	/// then the nearest peer of every distance bucket they leave uncovered.
	///
	/// The nearest peers are the replicas the node shares its topics with. A bucket holds the
	/// peers whose key shares a prefix of one length with the local key, as in Kademlia, so the
	/// uncovered buckets are the far ones, holding most of the network. One peer in each gives a
	/// statement for any topic a connected next hop closer to the topic.
	///
	/// A peer that `is_skipped` is passed over, so the next peer of its bucket takes its place.
	/// A bucket also keeps its nearest connected peer until a nearer chosen one connects, and the
	/// `replication_factor` nearest connected peers stay, so a replacement serves until the nearest
	/// peers themselves connect.
	pub fn peers_for_routing(&self, is_skipped: impl Fn(&PeerId) -> bool) -> Vec<PeerId> {
		let nearest = self.config.replication_factor.get();
		let mut routing = Vec::new();
		let mut last_bucket = None;
		let mut bucket_has_connected = false;
		let mut connected_chosen = 0;
		// Nearest-first order visits each bucket as one run, its first peer being its nearest.
		for (peer, key) in self.discovered_index.closest(self.local_key) {
			if is_skipped(&peer) {
				continue;
			}
			let bucket = bucket_of(self.local_key, key);
			let first_of_bucket = last_bucket != Some(bucket);
			if first_of_bucket {
				bucket_has_connected = false;
			}
			let connected = self.discovered.get(&peer).is_some_and(|info| info.connected);
			let keeps_connected =
				connected && (!bucket_has_connected || connected_chosen < nearest);
			if routing.len() < nearest || first_of_bucket || keeps_connected {
				routing.push(peer);
				bucket_has_connected |= connected;
				connected_chosen += usize::from(connected);
			}
			last_bucket = Some(bucket);
		}
		routing
	}

	/// Insert `peer` if absent, refresh its `last_seen`, and return its record.
	fn get_or_insert_peer(&mut self, peer: PeerId) -> &mut PeerInfo {
		let now = Instant::now();
		let info = self.discovered.entry(peer).or_insert_with(|| PeerInfo {
			supports_protocol: false,
			without_dht: false,
			is_light: false,
			connected: false,
			key: peer_key(&peer),
			last_seen: now,
		});
		info.last_seen = now;
		info
	}

	/// Evict disconnected peers unseen for `PEER_STALENESS_TTL` as of `now`, plus any excess over
	/// `MAX_KNOWN_PEERS`.
	/// Returns whether the DHT candidate index changed.
	pub fn evict(&mut self, now: Instant) -> bool {
		let mut changed = false;
		loop {
			let over_cap = self.discovered.len() > MAX_KNOWN_PEERS;
			let Some((victim, last_seen)) = self
				.discovered
				.iter()
				.filter(|(_, info)| !info.connected)
				.min_by_key(|(_, info)| info.last_seen)
				.map(|(peer, info)| (*peer, info.last_seen))
			else {
				return changed;
			};
			if !over_cap && now.saturating_duration_since(last_seen) < PEER_STALENESS_TTL {
				return changed;
			}
			if let Some(info) = self.discovered.remove(&victim) {
				self.discovered_index.remove(info.key, &victim);
				changed |= info.supports_protocol;
			}
		}
	}

	/// `closest_known` paired with each peer's key, so callers that compute further distances
	/// reuse the key instead of looking it up again.
	fn closest_known_keyed(&self, topic: Topic, limit: usize) -> Vec<(PeerId, Key)> {
		self.discovered_index.closest(*topic).take(limit).collect()
	}
}

/// A connected peer before any other, then the peer covering the most uncovered topics, breaking
/// ties by the smallest distance to a covered topic, then by the smallest peer id.
fn best_candidate(
	topics: &[Topic],
	pools: &[Vec<(PeerId, Key)>],
	uncovered: &HashSet<usize>,
	selected: &[PeerId],
	is_connected: impl Fn(&PeerId) -> bool,
) -> Option<PeerId> {
	uncovered
		.iter()
		.flat_map(|topic_idx| pools[*topic_idx].iter().copied())
		.filter(|(peer, _)| !selected.contains(peer))
		.collect::<HashSet<_>>()
		.into_iter()
		.map(|(peer, key)| {
			let (covered_count, best_distance) = uncovered
				.iter()
				.filter(|topic_idx| pool_contains(&pools[**topic_idx], &peer))
				.map(|topic_idx| xor_distance(*topics[*topic_idx], key))
				.fold((0usize, [u8::MAX; 32]), |(count, best), distance| {
					(count + 1, best.min(distance))
				});
			(peer, covered_count, best_distance)
		})
		.min_by_key(|&(peer, covered_count, best_distance)| {
			(Reverse(is_connected(&peer)), Reverse(covered_count), best_distance, peer)
		})
		.map(|(peer, ..)| peer)
}

fn pool_contains(pool: &[(PeerId, Key)], peer: &PeerId) -> bool {
	pool.iter().any(|(candidate, _)| candidate == peer)
}

/// Map a peer id into the 32-byte topic key space.
///
/// Blake2b-256 spreads peer ids uniformly over the key space. The keys only need to be
/// consistent across statement-store nodes, which all derive them here; they need not match
/// litep2p's SHA-256 Kademlia keys because the topology never queries Kademlia by topic.
fn peer_key(peer: &PeerId) -> Key {
	sp_crypto_hashing::blake2_256(&peer.to_bytes())
}

/// Number of leading bits `a` and `b` share: the distance bucket of `b` as seen from `a`.
fn bucket_of(a: Key, b: Key) -> usize {
	xor_distance(a, b).view_bits::<Msb0>().leading_zeros()
}

/// XOR of two keys; compares as a big-endian number, smaller is closer.
type Distance = [u8; 32];

fn xor_distance(a: Key, b: Key) -> Distance {
	let mut distance = [0; 32];
	for ((distance, a), b) in distance.iter_mut().zip(a).zip(b) {
		*distance = a ^ b;
	}
	distance
}

/// Whether `candidate` is among the `k` closest to `topic`, ranked against the peers in `index`
/// plus the local node — i.e. topic-affine, a DHT storage replica for the topic.
fn is_peer_topic_affine(
	index: &PeersIndex,
	local: (Key, PeerId),
	candidate: (Key, PeerId),
	k: usize,
	topic: Topic,
) -> bool {
	let candidate_distance = (xor_distance(*topic, candidate.0), candidate.1);
	let local_node_is_closer = (xor_distance(*topic, local.0), local.1) < candidate_distance;
	let mut closer = index
		.closest(*topic)
		.take_while(|(peer, key)| (xor_distance(*topic, *key), *peer) < candidate_distance)
		.take(k)
		.count();
	// The local node is not in `index`, so count its slot here when it outranks the candidate.
	// For the oracle's self query (`candidate == local`) this never fires: a node never outranks
	// itself.
	if local_node_is_closer {
		closer += 1;
	}
	closer < k
}

/// Standalone DHT-affinity oracle: the minimal snapshot needed to answer "is the local node a
/// storage replica for a topic", shared with the store so it decides retention without the full
/// [`PeersTopology`].
#[derive(Clone)]
pub struct DhtAffinity {
	index: PeersIndex,
	local_peer: PeerId,
	local_key: Key,
	replication_factor: NonZeroUsize,
}

impl DhtAffinity {
	/// An oracle that knows no peers yet, so the local node is the sole replica for every topic.
	pub fn empty(local_peer: PeerId, replication_factor: NonZeroUsize) -> Self {
		Self {
			index: PeersIndex::default(),
			local_peer,
			local_key: peer_key(&local_peer),
			replication_factor,
		}
	}

	/// Whether the local node is one of the closest DHT storage replicas for any of the statement's
	/// topics, over the locally learned statement-store peers.
	pub fn is_affine(&self, stmt: &Statement) -> bool {
		stmt.topics().iter().any(|topic| self.is_topic_affine(*topic))
	}

	/// Whether the local node is one of the closest DHT storage replicas for `topic`.
	fn is_topic_affine(&self, topic: Topic) -> bool {
		let local = (self.local_key, self.local_peer);
		is_peer_topic_affine(&self.index, local, local, self.replication_factor.get(), topic)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::test_helpers::{peer, statement_on, topic, topology_config};
	use rand::{rngs::StdRng, Rng, SeedableRng};
	use std::cmp::Ordering;

	fn distance_to(topic: Topic, peer: &PeerId) -> [u8; 32] {
		xor_distance(*topic, peer_key(peer))
	}

	fn cmp_distance_then_peer(topic: Topic, a: &PeerId, b: &PeerId) -> Ordering {
		distance_to(topic, a).cmp(&distance_to(topic, b)).then_with(|| a.cmp(b))
	}

	fn topology(local_seed: u8) -> PeersTopology {
		PeersTopology::new(peer(local_seed), topology_config(2, 2))
	}

	fn dht_peer(topology: &mut PeersTopology, peer: PeerId) {
		topology.on_peers_discovered([peer]);
		topology.on_peer_identified(peer, true);
	}

	fn known_dht_peers(topology: &PeersTopology, topic: Topic) -> Vec<PeerId> {
		topology.closest_known(topic, topology.known_peers_count())
	}

	#[test]
	fn new_topology_starts_empty() {
		let topology = topology(1);

		assert_eq!(topology.known_peers_count(), 0);
		assert!(topology.routing_targets(topic(1)).is_empty());
		assert!(!topology.is_connected(&peer(2)));
	}

	#[test]
	fn lifecycle_mutators_are_idempotent_and_filter_protocol_support() {
		let mut topology = topology(1);
		let supported = peer(2);
		let unsupported = peer(3);

		dht_peer(&mut topology, supported);
		dht_peer(&mut topology, supported);
		topology.on_peers_discovered([unsupported]);
		topology.on_peer_identified(unsupported, false);

		assert_eq!(topology.known_peers_count(), 2);
		assert_eq!(known_dht_peers(&topology, topic(9)), vec![supported]);

		topology.on_substream_opened(supported);
		assert!(topology.is_connected(&supported));

		topology.on_peer_identified(supported, false);
		assert!(known_dht_peers(&topology, topic(9)).is_empty());

		topology.on_substream_closed(supported);
		assert!(!topology.is_connected(&supported));
		assert_eq!(topology.known_peers_count(), 2);
	}

	#[test]
	fn a_peer_without_dht_stays_out_of_the_index_while_its_substream_is_open() {
		let mut topology = topology(1);
		let peer = peer(2);
		topology.on_substream_opened(peer);

		topology.on_peer_without_dht(peer);
		assert!(topology.is_connected(&peer));
		assert_eq!(topology.connected_peers().count(), 0);
		assert_eq!(topology.dht_eligible_peers_count(), 0);

		topology.on_peer_identified(peer, true);
		assert_eq!(topology.dht_eligible_peers_count(), 0);

		topology.on_substream_closed(peer);
		assert!(!topology.is_connected(&peer));
		assert_eq!(topology.dht_eligible_peers_count(), 0);

		topology.on_peer_identified(peer, true);
		assert_eq!(topology.dht_eligible_peers_count(), 1);
		assert!(topology.evict(Instant::now() + PEER_STALENESS_TTL));
	}

	#[test]
	fn identify_keeps_a_light_peer_out_of_the_index() {
		let mut topology = topology(1);
		let peer = peer(2);

		assert!(!topology.on_light_peer(peer));
		topology.on_peer_identified(peer, true);

		assert_eq!(topology.known_peers_count(), 1);
		assert_eq!(topology.dht_eligible_peers_count(), 0);
	}

	#[test]
	fn an_indexed_light_peer_leaves_the_index_until_eviction() {
		let mut topology = topology(1);
		let peer = peer(2);
		topology.on_peer_identified(peer, true);
		assert_eq!(topology.dht_eligible_peers_count(), 1);

		assert!(topology.on_light_peer(peer));
		assert_eq!(topology.dht_eligible_peers_count(), 0);

		topology.on_substream_closed(peer);
		topology.on_peer_identified(peer, true);
		assert_eq!(topology.dht_eligible_peers_count(), 0);

		assert!(!topology.evict(Instant::now() + PEER_STALENESS_TTL));
		assert_eq!(topology.known_peers_count(), 0);
	}

	#[test]
	fn substream_lifecycle_drives_routing_targets() {
		let mut topology = topology(1);
		let topic = topic(1);
		let self_distance = distance_to(topic, &peer(1));
		let peer = (2..=80)
			.map(peer)
			.find(|candidate| distance_to(topic, candidate) < self_distance)
			.expect("test peer fixture must include a peer closer than self");

		topology.on_peers_discovered([peer]);
		topology.on_peer_identified(peer, true);

		assert_eq!(topology.known_peers_count(), 1);
		assert_eq!(topology.closest_known(topic, 1), vec![peer]);
		assert!(topology.routing_targets(topic).is_empty());

		topology.on_substream_opened(peer);
		assert_eq!(topology.routing_targets(topic), vec![peer]);
		assert_eq!(topology.closest_known(topic, 1), vec![peer]);

		topology.on_substream_closed(peer);
		assert!(topology.routing_targets(topic).is_empty());
	}

	#[test]
	fn storage_affinity_uses_known_dht_peers_and_self() {
		let mut topology = topology(10);
		let peers = (11..=20).map(peer).collect::<Vec<_>>();

		for peer in &peers {
			dht_peer(&mut topology, *peer);
		}

		let topic = topic(42);
		let mut responsible = known_dht_peers(&topology, topic);
		responsible.push(peer(10));
		responsible.sort_by(|a, b| cmp_distance_then_peer(topic, a, b));
		let expected = responsible.into_iter().take(2).any(|p| p == peer(10));

		assert_eq!(topology.dht_affinity().is_affine(&statement_on(topic)), expected);
	}

	#[test]
	fn closest_known_returns_k_closest_peers_for_topic() {
		let mut topology = topology(1);
		let peers = (2..=20).map(peer).collect::<Vec<_>>();
		let topic = topic(42);

		for peer in &peers {
			dht_peer(&mut topology, *peer);
		}

		let mut expected = peers.clone();
		expected.sort_by(|a, b| cmp_distance_then_peer(topic, a, b));
		expected.truncate(5);

		assert_eq!(topology.closest_known(topic, 5), expected);
	}

	#[test]
	fn routing_targets_are_co_replicas_plus_capped_closer_peers() {
		// replication_factor = 2, gossip_target = 2. Of the three connected peers closer than
		// self, the two closest are the topic's replicas (included as such) and the
		// third consumes one routing slot; farther non-replica peers are never targets.
		let mut topology = topology(1);
		let topic = topic(7);
		let self_distance = distance_to(topic, &peer(1));
		let mut closer = Vec::new();
		let mut farther = Vec::new();

		for seed in 2..=80 {
			let candidate = peer(seed);
			let distance = distance_to(topic, &candidate);
			if distance < self_distance && closer.len() < 3 {
				closer.push(candidate);
			} else if distance > self_distance && farther.len() < 3 {
				farther.push(candidate);
			}
		}
		assert_eq!(closer.len(), 3, "test peer fixture must include peers closer than self");
		assert_eq!(farther.len(), 3, "test peer fixture must include peers farther than self");

		for peer in closer.iter().chain(&farther) {
			dht_peer(&mut topology, *peer);
			topology.on_substream_opened(*peer);
		}

		let expected = {
			let mut peers = closer;
			peers.sort_by(|a, b| cmp_distance_then_peer(topic, a, b));
			peers
		};

		assert_eq!(topology.routing_targets(topic), expected);
	}

	#[test]
	fn connected_peers_are_listed_farthest_from_the_local_node_first() {
		let local = peer(1);
		let mut topology = topology(1);
		let mut peers: Vec<PeerId> = (2..=6).map(peer).collect();
		for peer in &peers {
			topology.on_substream_opened(*peer);
		}

		let local_key = Topic(peer_key(&local));
		peers.sort_by(|a, b| cmp_distance_then_peer(local_key, b, a));

		assert_eq!(topology.connected_farthest_first(), peers);
	}

	#[test]
	fn routing_targets_saturate_the_replica_set_beyond_gossip_target() {
		// Regression: with K replicas and a smaller gossip_target, every connected
		// replica must still be a forwarding target, otherwise the replica set
		// deterministically saturates at gossip_target + 1 nodes instead of K.
		let local = peer(1);
		let mut topology = PeersTopology::new(local, topology_config(8, 3));
		let topic = topic(42);
		let self_distance = distance_to(topic, &local);

		// 12 peers closer than self: the closest 8 are the topic's replicas, the other 4
		// compete for the 3 routing slots.
		let mut peers = (2..=200)
			.map(peer)
			.filter(|candidate| distance_to(topic, candidate) < self_distance)
			.take(12)
			.collect::<Vec<_>>();
		assert_eq!(peers.len(), 12, "test peer fixture must include 12 peers closer than self");

		for peer in &peers {
			dht_peer(&mut topology, *peer);
			topology.on_substream_opened(*peer);
		}

		peers.sort_by(|a, b| cmp_distance_then_peer(topic, a, b));
		// All 8 co-replicas plus exactly gossip_target routing extras, never the 12th
		// closer peer.
		peers.truncate(11);

		assert_eq!(topology.routing_targets(topic), peers);
	}

	#[test]
	fn replica_forwards_to_a_farther_co_replica_but_not_to_non_replicas() {
		let mut topology = topology(1); // replication_factor = 2, gossip_target = 2
		let topic = topic(7);
		let self_distance = distance_to(topic, &peer(1));

		// Connected peers all farther from the topic than the local node, so the local node is the
		// closest and, with k=2, only the single nearest of them is its co-replica.
		let mut farther: Vec<PeerId> = (2..=80)
			.map(peer)
			.filter(|candidate| distance_to(topic, candidate) > self_distance)
			.take(3)
			.collect();
		assert_eq!(farther.len(), 3, "test peer fixture must include peers farther than self");
		farther.sort_by(|a, b| cmp_distance_then_peer(topic, a, b));

		for peer in &farther {
			dht_peer(&mut topology, *peer);
			topology.on_substream_opened(*peer);
		}

		// The co-replica (nearest farther peer) is forwarded to even though it is farther than
		// self; the farther non-replicas are not, so a replica does not spray every connected
		// peer.
		assert_eq!(topology.routing_targets(topic), vec![farther[0]]);
	}

	#[test]
	fn peers_for_topics_keeps_connected_coverage_peer() {
		let mut topology = topology(1);
		let topic = topic(9);

		for peer in (2..=10).map(peer) {
			dht_peer(&mut topology, peer);
		}

		let connected = topology.closest_known(topic, 1)[0];
		let before = topology.peers_for_topics(&[topic], |_| false);
		topology.on_substream_opened(connected);

		assert_eq!(topology.peers_for_topics(&[topic], |_| false), before);
		assert!(topology.peers_for_topics(&[topic], |_| false).contains(&connected));
	}

	#[test]
	fn peers_for_topics_replaces_an_unreachable_coverage_peer() {
		let mut topology = topology(1);
		let topic = topic(9);
		for peer in (2..=10).map(peer) {
			dht_peer(&mut topology, peer);
		}
		let pool = topology.closest_known(topic, 2);
		let (unreachable, replacement) = (pool[0], pool[1]);
		assert_eq!(topology.peers_for_topics(&[topic], |_| false), vec![unreachable]);

		let skipped = topology.peers_for_topics(&[topic], |peer| *peer == unreachable);
		assert_eq!(skipped, vec![replacement]);

		// The mark of the unreachable peer ends, and the connected replacement keeps the topic.
		topology.on_substream_opened(replacement);
		assert_eq!(topology.peers_for_topics(&[topic], |_| false), vec![replacement]);
	}

	#[test]
	fn peers_for_topics_leaves_a_topic_uncovered_when_every_replica_is_unreachable() {
		let mut topology = topology(1);
		let topic = topic(9);
		for peer in (2..=10).map(peer) {
			dht_peer(&mut topology, peer);
		}
		let pool = topology.closest_known(topic, 2);

		assert!(topology.peers_for_topics(&[topic], |peer| pool.contains(peer)).is_empty());
	}

	#[test]
	fn peers_for_topics_is_independent_of_discovery_order() {
		let peers = (2..=30).map(peer).collect::<Vec<_>>();
		let topics = [topic(1), topic(9), topic(17)];

		let mut forward = topology(1);
		for peer in &peers {
			dht_peer(&mut forward, *peer);
		}
		let mut reverse = topology(1);
		for peer in peers.iter().rev() {
			dht_peer(&mut reverse, *peer);
		}

		let selected = forward.peers_for_topics(&topics, |_| false);
		assert_eq!(selected, reverse.peers_for_topics(&topics, |_| false));
		assert!(!selected.is_empty());
		assert!(selected.len() <= topics.len());

		// The cover is complete: every topic's candidate pool contains a selected peer.
		let pool_size = forward.config.replication_factor.get();
		for topic in topics {
			let pool = forward.closest_known(topic, pool_size);
			assert!(pool.iter().any(|peer| selected.contains(peer)));
		}

		// Peer ids and their blake2 keys are fixed, so the greedy cover must pick the same
		// peers in every process.
		let selected_seeds = selected
			.iter()
			.map(|selected| {
				(2..=30)
					.find(|seed| peer(*seed) == *selected)
					.expect("selected peer is a fixture peer")
			})
			.collect::<Vec<u8>>();
		assert_eq!(selected_seeds, vec![13]);
	}

	#[test]
	fn peers_for_routing_takes_the_nearest_then_one_peer_per_uncovered_bucket() {
		let local = peer(1);
		let local_key = peer_key(&local);
		let mut topology = PeersTopology::new(local, topology_config(10, 3));
		let mut candidates = Vec::new();
		for seed in 2..=200 {
			let peer = peer(seed);
			dht_peer(&mut topology, peer);
			candidates.push(peer);
		}
		candidates.sort_by(|a, b| cmp_distance_then_peer(Topic(local_key), a, b));

		// Naive model: the 10 nearest, then the nearest peer of every bucket without one of them.
		let bucket_of = |peer: &PeerId| bucket_of(local_key, peer_key(peer));
		let mut expected: Vec<PeerId> = candidates[..10].to_vec();
		let mut buckets: std::collections::HashSet<usize> =
			expected.iter().map(bucket_of).collect();
		for peer in &candidates[10..] {
			if buckets.insert(bucket_of(peer)) {
				expected.push(*peer);
			}
		}
		assert!(expected.len() > 10, "the far buckets add peers beyond the nearest");
		// The 10th nearest peer sits mid-bucket, so an off-by-one in the nearest bound changes
		// the result.
		assert_eq!(bucket_of(&candidates[9]), bucket_of(&candidates[10]));

		let mut routing = topology.peers_for_routing(|_| false);
		routing.sort();
		expected.sort();
		assert_eq!(routing, expected);
	}

	#[test]
	fn peers_for_routing_takes_every_known_peer_below_k() {
		let mut topology = PeersTopology::new(peer(1), topology_config(12, 3));
		for seed in 2..=6 {
			dht_peer(&mut topology, peer(seed));
		}
		assert_eq!(topology.peers_for_routing(|_| false).len(), 5);
	}

	/// A topology with 12 peers in the farthest bucket and 12 nearer ones, and a topic that only
	/// a peer of the farthest bucket is closer to than the local node.
	fn topology_with_far_bucket() -> (PeersTopology, Topic) {
		let local = peer(1);
		let local_key = peer_key(&local);
		let mut topology = PeersTopology::new(local, topology_config(8, 3));
		let in_far_bucket = |peer: &PeerId| bucket_of(local_key, peer_key(peer)) == 0;
		let peers: Vec<PeerId> = (2..=255).map(peer).collect();
		let far = peers.iter().copied().filter(|peer| in_far_bucket(peer)).take(12);
		let near = peers.iter().copied().filter(|peer| !in_far_bucket(peer)).take(12);
		for peer in far.chain(near) {
			dht_peer(&mut topology, peer);
		}
		let mut topic_key = local_key;
		topic_key[0] ^= 0x80;
		(topology, Topic(topic_key))
	}

	fn far_bucket_routing_peers(
		topology: &PeersTopology,
		is_unreachable: impl Fn(&PeerId) -> bool,
	) -> Vec<PeerId> {
		topology
			.peers_for_routing(is_unreachable)
			.into_iter()
			.filter(|peer| bucket_of(topology.local_key, peer_key(peer)) == 0)
			.collect()
	}

	#[test]
	fn peers_for_routing_replaces_an_unreachable_peer_with_the_next_of_its_bucket() {
		let (mut topology, topic) = topology_with_far_bucket();
		let unreachable = far_bucket_routing_peers(&topology, |_| false);
		assert_eq!(unreachable.len(), 1);
		for peer in topology.peers_for_routing(|_| false) {
			if peer != unreachable[0] {
				topology.on_substream_opened(peer);
			}
		}
		assert!(topology.routing_targets(topic).is_empty());

		let replacement = far_bucket_routing_peers(&topology, |peer| *peer == unreachable[0]);
		assert_eq!(replacement.len(), 1);
		assert_ne!(replacement, unreachable);
		topology.on_substream_opened(replacement[0]);
		assert_eq!(topology.routing_targets(topic), replacement);
	}

	#[test]
	fn peers_for_routing_keeps_a_connected_peer_until_a_nearer_one_of_its_bucket_connects() {
		let (mut topology, _) = topology_with_far_bucket();
		let nearest = far_bucket_routing_peers(&topology, |_| false)[0];
		let replacement = far_bucket_routing_peers(&topology, |peer| *peer == nearest)[0];
		for peer in topology.peers_for_routing(|peer| *peer == nearest) {
			topology.on_substream_opened(peer);
		}

		// The nearest peer is tried again while the replacement still serves the bucket.
		assert_eq!(far_bucket_routing_peers(&topology, |_| false), vec![nearest, replacement]);

		topology.on_substream_opened(nearest);
		assert_eq!(far_bucket_routing_peers(&topology, |_| false), vec![nearest]);
	}

	#[test]
	fn peers_for_routing_keeps_a_connected_peer_until_the_nearest_ones_connect() {
		// With 10 nearest peers the 10th sits mid-bucket, so the 11th is chosen only in its place.
		let mut topology = PeersTopology::new(peer(1), topology_config(10, 3));
		for seed in 2..=200 {
			dht_peer(&mut topology, peer(seed));
		}
		let chosen = topology.peers_for_routing(|_| false);
		let nearest = chosen[0];
		let with_replacement = topology.peers_for_routing(|peer| *peer == nearest);
		let replacement: Vec<PeerId> =
			with_replacement.iter().copied().filter(|peer| !chosen.contains(peer)).collect();
		assert_eq!(replacement.len(), 1);
		for peer in with_replacement {
			topology.on_substream_opened(peer);
		}

		// The nearest peer is tried again while the replacement still fills its place.
		let retried = topology.peers_for_routing(|_| false);
		assert!(retried.contains(&nearest));
		assert!(retried.contains(&replacement[0]));

		topology.on_substream_opened(nearest);
		assert!(!topology.peers_for_routing(|_| false).contains(&replacement[0]));
	}

	#[test]
	fn queries_match_naive_recomputation() {
		let local = peer(1);
		let mut topology = PeersTopology::new(local, topology_config(5, 3));
		let mut records = Vec::new();

		for seed in 2..=220 {
			let peer = peer(seed);
			let supports = seed % 3 != 0;
			let connected = seed % 4 == 0;
			topology.on_peers_discovered([peer]);
			if connected {
				topology.on_substream_opened(peer);
			}
			// Identify after the substream opens: a connected peer may withdraw protocol
			// support yet must remain a routing candidate.
			topology.on_peer_identified(peer, supports);
			records.push((peer, supports, connected));
		}
		let dht = topology.dht_affinity();

		for topic_seed in 0..32 {
			let topic = topic(topic_seed);

			let mut candidates = records
				.iter()
				.filter(|(_, supports, _)| *supports)
				.map(|(peer, ..)| *peer)
				.collect::<Vec<_>>();
			candidates.sort_by(|a, b| cmp_distance_then_peer(topic, a, b));
			assert_eq!(
				topology.closest_known(topic, 7),
				candidates.iter().copied().take(7).collect::<Vec<_>>()
			);

			let mut with_local = candidates.clone();
			with_local.push(local);
			with_local.sort_by(|a, b| cmp_distance_then_peer(topic, a, b));
			let expected_affine = with_local.iter().take(5).any(|peer| *peer == local);
			assert_eq!(dht.is_affine(&statement_on(topic)), expected_affine);

			let local_distance = distance_to(topic, &local);
			let mut connected = records
				.iter()
				.filter(|(_, _, connected)| *connected)
				.map(|(peer, ..)| *peer)
				.collect::<Vec<_>>();
			connected.sort_by(|a, b| cmp_distance_then_peer(topic, a, b));
			// Naive model of routing_targets: every connected co-replica (fewer than K
			// supporting peers or the local node strictly closer), plus up to gossip_target
			// closer non-replica peers, in distance order.
			let mut expected = Vec::new();
			let mut routed = 0;
			for peer in connected {
				let closer_entries = candidates
					.iter()
					.filter(|q| **q != peer)
					.filter(|q| cmp_distance_then_peer(topic, q, &peer) == Ordering::Less)
					.count() + usize::from(
					cmp_distance_then_peer(topic, &local, &peer) == Ordering::Less,
				);
				if closer_entries < 5 {
					expected.push(peer);
				} else if distance_to(topic, &peer) < local_distance {
					if routed < 3 {
						expected.push(peer);
						routed += 1;
					}
				} else {
					break;
				}
			}
			assert_eq!(topology.routing_targets(topic), expected);
			for (peer, ..) in &records {
				assert_eq!(topology.is_routing_target(topic, peer), expected.contains(peer));
			}
			assert!(!topology.is_routing_target(topic, &local));
		}
	}

	#[test]
	fn is_routing_target_matches_routing_targets() {
		fn random_peer(rng: &mut StdRng) -> PeerId {
			let mut bytes = [0u8; 34];
			bytes[1] = 32;
			rng.fill(&mut bytes[2..]);
			PeerId::from_bytes(&bytes).expect("identity multihash peer id")
		}

		let mut rng = StdRng::seed_from_u64(13980);
		let (mut as_replica, mut as_non_replica) = (0, 0);
		let (mut targets, mut non_targets) = (0, 0);
		let mut beyond_gossip_target = 0;

		for _ in 0..200 {
			let local = random_peer(&mut rng);
			let config = topology_config(rng.gen_range(1..=6), rng.gen_range(1..=4));
			let mut topology = PeersTopology::new(local, config);
			let peers: Vec<PeerId> =
				(0..rng.gen_range(0..60)).map(|_| random_peer(&mut rng)).collect();

			for peer in &peers {
				for _ in 0..rng.gen_range(1..=4) {
					match rng.gen_range(0..7) {
						0 => topology.on_peers_discovered([*peer]),
						1 => topology.on_peer_identified(*peer, true),
						2 => topology.on_peer_identified(*peer, false),
						3 => topology.on_substream_opened(*peer),
						4 => topology.on_substream_closed(*peer),
						5 => topology.on_peer_without_dht(*peer),
						_ => {
							topology.on_light_peer(*peer);
						},
					}
				}
			}

			for _ in 0..16 {
				let topic = Topic(rng.gen());
				let expected = topology.routing_targets(topic);
				if topology.is_replica_for(topic) {
					as_replica += 1;
				} else {
					as_non_replica += 1;
				}
				let local_distance = distance_to(topic, &local);
				for peer in peers.iter().chain([&local]) {
					let is_target = expected.contains(peer);
					assert_eq!(topology.is_routing_target(topic, peer), is_target);
					if is_target {
						targets += 1;
					} else {
						non_targets += 1;
						if topology.connected_peers().any(|connected| connected == *peer) &&
							distance_to(topic, peer) < local_distance
						{
							beyond_gossip_target += 1;
						}
					}
				}
				assert!(!topology.is_routing_target(topic, &random_peer(&mut rng)));
			}
		}

		assert!(as_replica > 100 && as_non_replica > 100, "{as_replica} {as_non_replica}");
		assert!(targets > 1000 && non_targets > 1000, "{targets} {non_targets}");
		assert!(beyond_gossip_target > 100, "{beyond_gossip_target}");
	}

	#[test]
	fn eviction_bounds_known_peers_at_capacity() {
		let mut topology = topology(1);

		for _ in 0..(MAX_KNOWN_PEERS + 50) {
			dht_peer(&mut topology, PeerId::random());
		}

		// Insertion no longer evicts; the periodic sweep bounds the set.
		assert!(topology.evict(Instant::now()));

		assert_eq!(topology.known_peers_count(), MAX_KNOWN_PEERS);
	}

	#[test]
	fn eviction_removes_least_recently_seen_first() {
		let mut topology = topology(1);
		let oldest = PeerId::random();
		let next_oldest = PeerId::random();
		dht_peer(&mut topology, oldest);
		dht_peer(&mut topology, next_oldest);
		for _ in 2..MAX_KNOWN_PEERS {
			dht_peer(&mut topology, PeerId::random());
		}

		// Re-seeing the oldest peer makes the next-oldest the least-recently-seen instead.
		topology.on_peer_identified(oldest, true);

		// One new peer puts the set one over capacity; the sweep drops a single peer.
		dht_peer(&mut topology, PeerId::random());
		topology.evict(Instant::now());

		assert_eq!(topology.known_peers_count(), MAX_KNOWN_PEERS);
		let known = known_dht_peers(&topology, topic(7));
		assert!(known.contains(&oldest));
		assert!(!known.contains(&next_oldest));
	}

	#[test]
	fn staleness_keeps_peers_seen_within_the_ttl() {
		let mut topology = topology(1);
		let peer = peer(2);
		dht_peer(&mut topology, peer);

		let last_seen = topology.discovered[&peer].last_seen;
		assert!(!topology.evict(last_seen + PEER_STALENESS_TTL - Duration::from_secs(1)));

		assert_eq!(topology.known_peers_count(), 1);
	}

	#[test]
	fn staleness_drops_a_peer_that_discovery_keeps_naming() {
		let mut topology = topology(1);
		let peer = peer(2);
		dht_peer(&mut topology, peer);
		let deadline = Instant::now() + PEER_STALENESS_TTL;

		std::thread::sleep(Duration::from_millis(1));
		topology.on_peers_discovered([peer]);

		assert!(topology.evict(deadline));
		assert_eq!(topology.known_peers_count(), 0);
	}

	#[test]
	fn discovery_returns_an_evicted_peer_outside_the_dht_index() {
		let mut topology = topology(1);
		let peer = peer(2);
		dht_peer(&mut topology, peer);
		assert!(topology.evict(Instant::now() + PEER_STALENESS_TTL));

		topology.on_peers_discovered([peer]);

		assert_eq!(topology.known_peers_count(), 1);
		assert_eq!(topology.dht_eligible_peers_count(), 0);
	}

	#[test]
	fn eviction_reports_only_dht_candidate_removal() {
		for has_candidate in [false, true] {
			let mut topology = topology(1);
			if has_candidate {
				topology.on_peer_identified(peer(2), true);
			}
			topology.on_peers_discovered([peer(3)]);

			assert_eq!(topology.evict(Instant::now() + PEER_STALENESS_TTL), has_candidate);
			assert_eq!(topology.known_peers_count(), 0);
		}
	}

	#[test]
	fn staleness_never_drops_connected_peers() {
		let mut topology = topology(1);
		let live = peer(2);
		let idle = peer(3);
		dht_peer(&mut topology, live);
		topology.on_substream_opened(live);
		dht_peer(&mut topology, idle);

		let now = Instant::now() + PEER_STALENESS_TTL + Duration::from_secs(1);
		assert!(topology.evict(now));

		assert!(topology.is_connected(&live));
		assert_eq!(topology.known_peers_count(), 1);
		assert!(!known_dht_peers(&topology, topic(7)).contains(&idle));
		assert!(!topology.evict(now));
	}
}
