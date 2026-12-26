// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Cumulus.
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

//! The fetch protocol: off-chain wire types and their verifier.
//!
//! The relay chain decodes none of this; it only matches the `StreamsRoot` commitments in the UMP
//! signals. The two ends of the fetch protocol are different chains' collators, so the encodings
//! and error variant indices are normative for interoperability.
//!
//! - [`MessagesRequest`] / [`MessagesResponse`] and [`FetchError`] are the single request/response
//! pair for all off-chain reads: ordered channel consumption, lossy head reads,
//! range reads and proofs-only lift material (`max_bytes: 0`).
//! - [`verify_messages`] authenticates a [`MessagesResponse`] against its [`MessagesRequest`].

use alloc::vec::Vec;
use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use scale_info::TypeInfo;
use sp_core::ConstU32;
use sp_runtime::BoundedVec;

use cumulus_primitives_spec_messaging::{
	mmr::{
		leaf_hash, MessagePosition, MmrExtensionProof, MmrFrontier, MmrRoot, ProofError,
		MAX_MMR_LEAF_COUNT,
	},
	stream::StreamId,
	streams_root::{streams_root_from_proof, StreamProof, StreamsRoot},
};

/// Why verifying a [`MessagesResponse`] failed. [`RootMismatch`](VerifyError::RootMismatch) is
/// benign when a peer served under a different root; the rest indicate a malformed or forged
/// response.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VerifyError {
	/// The embedded MMR extension proof did not verify.
	Proof(ProofError),
	/// The `StreamsRoot` keyed-tree walk (`tree_proof`) did not resolve.
	TreeProof,
	/// Everything verified, but the recomputed `StreamsRoot` is not the requested `under`.
	RootMismatch,
	/// For a range starting at `pos`, the response's `frontier.leaf_count()` is not `pos`.
	UnexpectedBase,
	/// For an inbound channel fetch, the response's `frontier` does not match the receiver's
	/// local stored frontier.
	FrontierMismatch,
	/// The response variant differs from the request.
	UnexpectedResponse,
	/// The payloads total more than the request's `max_bytes`, or `max_bytes == 0` and the
	/// response carries any payload, even an empty one.
	ExceedsBudget,
	/// A payload exceeded the protocol's single-message bound ([`MAX_SPECULATIVE_MESSAGE_LEN`]).
	PayloadTooLarge,
	/// The response is structurally malformed independently of its proofs (e.g. `frontier +
	/// payloads` overflows `MAX_MMR_LEAF_COUNT`).
	MalformedResponse,
}

impl From<ProofError> for VerifyError {
	fn from(e: ProofError) -> Self {
		VerifyError::Proof(e)
	}
}

/// Maximum size in bytes of a single speculative message payload.
pub const MAX_SPECULATIVE_MESSAGE_LEN: u32 = 102_400;

/// Maximum payloads in one [`MessagesResponse`], enforced at decode. The byte budget does not bound
/// the count: an empty payload costs one wire byte and no budget, yet is hashed into a leaf, so
/// without this bound one response could carry millions. A consumer fetches the rest under a later
/// request.
pub const MAX_MESSAGES_PER_RESPONSE: u32 = 1024;

/// A read of a stream under a known commitment.
#[derive(Clone, Encode, Decode, DecodeWithMemTracking, PartialEq, Eq, Debug, TypeInfo)]
pub enum MessagesRequest {
	/// A zero-byte budget requests only the proofs from `start`.
	#[codec(index = 0)]
	Range { stream: StreamId, under: StreamsRoot, start: MessagePosition, max_bytes: u32 },
	/// The last leaf committed under `under`.
	#[codec(index = 1)]
	Head { stream: StreamId, under: StreamsRoot },
}

impl MessagesRequest {
	pub fn stream(&self) -> StreamId {
		match self {
			Self::Range { stream, .. } | Self::Head { stream, .. } => *stream,
		}
	}
	pub fn under(&self) -> StreamsRoot {
		match self {
			Self::Range { under, .. } | Self::Head { under, .. } => *under,
		}
	}
}

#[derive(Clone, Encode, Decode, DecodeWithMemTracking, PartialEq, Eq, Debug, TypeInfo)]
pub enum MessagesResponse {
	#[codec(index = 0)]
	Range(RangeResponse),
	#[codec(index = 1)]
	Head(HeadResponse),
}

impl MessagesResponse {
	pub fn frontier(&self) -> &MmrFrontier {
		match self {
			Self::Range(range) => &range.frontier,
			Self::Head(head) => &head.frontier,
		}
	}
}

#[derive(Clone, Encode, Decode, DecodeWithMemTracking, PartialEq, Eq, Debug, TypeInfo)]
pub struct HeadResponse {
	/// The frontier immediately before the head payload.
	pub frontier: MmrFrontier,
	pub payload: BoundedVec<u8, ConstU32<MAX_SPECULATIVE_MESSAGE_LEN>>,
	pub tree_proof: StreamProof,
}

#[derive(Clone, Encode, Decode, DecodeWithMemTracking, PartialEq, Eq, Debug, TypeInfo)]
pub struct RangeResponse {
	/// The stream just before the first leaf served. Its `leaf_count()` is the start position.
	/// Decodes through [`MmrFrontier::from_parts`].
	pub frontier: MmrFrontier,
	/// The payloads, in MMR order; payload `i` sits at position `frontier.leaf_count() + i`. At
	/// most [`MAX_MESSAGES_PER_RESPONSE`], rejected at the length prefix.
	pub payloads: BoundedVec<Vec<u8>, ConstU32<MAX_MESSAGES_PER_RESPONSE>>,
	/// Binds the frontier after the last returned payload to the requested commitment.
	pub lift: Lift,
}

/// The proofs that bind one stream endpoint to its source commitment.
#[derive(Clone, Encode, Decode, DecodeWithMemTracking, PartialEq, Eq, Debug, TypeInfo)]
pub struct Lift {
	/// The identity extension when the endpoint already reaches the committed head.
	pub extension: MmrExtensionProof,
	/// From the stream's root to `under`.
	pub tree_proof: StreamProof,
}

/// What the fetch server sends back for one [`MessagesRequest`].
pub type FetchResponse = Result<MessagesResponse, FetchError>;

/// Typed refusal returned by the fetch server when it cannot serve a [`MessagesRequest`].
#[derive(
	Clone,
	Copy,
	Encode,
	Decode,
	DecodeWithMemTracking,
	MaxEncodedLen,
	PartialEq,
	Eq,
	Debug,
	TypeInfo,
)]
pub enum FetchError {
	/// The stream has no entry under `under`.
	#[codec(index = 0)]
	UnknownStream,
	/// The server does not know `under` (not yet seen, or pruned).
	#[codec(index = 1)]
	UnknownRoot,
	/// `start` is below the server's retention boundary; `lowest` is the first position it can
	/// serve.
	#[codec(index = 2)]
	OutsideHorizon { lowest: MessagePosition },
	/// `start` is past the stream's leaf count under `under`.
	#[codec(index = 3)]
	BeyondHead,
}

/// Bind a range or head to the requested stream and commitment.
pub fn verify_messages(req: &MessagesRequest, resp: &MessagesResponse) -> Result<(), VerifyError> {
	match (req, resp) {
		(
			MessagesRequest::Range { stream, under, start, max_bytes },
			MessagesResponse::Range(range),
		) => {
			if range.frontier.leaf_count() != start.0 {
				return Err(VerifyError::UnexpectedBase);
			}
			let total =
				range.payloads.iter().map(|p| p.len() as u64).fold(0u64, u64::saturating_add);
			if total > u64::from(*max_bytes) || (*max_bytes == 0 && !range.payloads.is_empty()) {
				return Err(VerifyError::ExceedsBudget);
			}
			verify_range_response(*stream, *under, range)
		},
		(MessagesRequest::Head { stream, under }, MessagesResponse::Head(head)) => {
			let mut end = head.frontier.clone();
			end.try_append(leaf_hash(&head.payload))
				.map_err(|_| VerifyError::MalformedResponse)?;
			bind_under(*stream, *under, end.root(), &head.tree_proof)
		},
		_ => Err(VerifyError::UnexpectedResponse),
	}
}

/// Verify a [`MessagesResponse`] for an inbound channel stream against its [`MessagesRequest`] and
/// the receiver's local stored frontier (from `consumed_streams()`).
///
/// Ensures `resp.frontier == *stored_frontier` (both leaf count and peaks) before verifying the
/// response against `under`.
pub fn verify_channel_messages(
	req: &MessagesRequest,
	resp: &MessagesResponse,
	stored_frontier: &MmrFrontier,
) -> Result<(), VerifyError> {
	if resp.frontier() != stored_frontier {
		return Err(VerifyError::FrontierMismatch);
	}
	verify_messages(req, resp)
}

/// Bind the range endpoint to the same commitment that verifies its requires-lift.
fn verify_range_response(
	stream: StreamId,
	under: StreamsRoot,
	resp: &RangeResponse,
) -> Result<(), VerifyError> {
	let mut frontier = resp.frontier.clone();
	// The frontier after the payloads must stay within `MAX_MMR_LEAF_COUNT`, or it would not
	// decode. Checked up front; `try_append` refuses it too.
	frontier
		.leaf_count()
		.checked_add(resp.payloads.len() as u64)
		.filter(|end| *end <= MAX_MMR_LEAF_COUNT)
		.ok_or(VerifyError::MalformedResponse)?;
	// Defense-in-depth against a crafted response inflating the hashed input; the transport also
	// caps total response size.
	resp.payloads.iter().try_for_each(|p| check_payload_len(p))?;

	for payload in &resp.payloads {
		frontier
			.try_append(leaf_hash(payload))
			.map_err(|_| VerifyError::MalformedResponse)?;
	}

	let current = resp.lift.extension.calculate_root(&frontier)?;
	bind_under(stream, under, current, &resp.lift.tree_proof)
}

fn check_payload_len(payload: &[u8]) -> Result<(), VerifyError> {
	if payload.len() as u64 > MAX_SPECULATIVE_MESSAGE_LEN as u64 {
		return Err(VerifyError::PayloadTooLarge);
	}
	Ok(())
}

/// Walk `tree_proof` from `stream_root` to a `StreamsRoot` and require it to be `under`:
/// [`TreeProof`](VerifyError::TreeProof) if the walk is malformed,
/// [`RootMismatch`](VerifyError::RootMismatch) if it ends elsewhere.
fn bind_under(
	stream: StreamId,
	under: StreamsRoot,
	stream_root: MmrRoot,
	tree_proof: &StreamProof,
) -> Result<(), VerifyError> {
	let root =
		streams_root_from_proof(stream, stream_root.0, tree_proof).ok_or(VerifyError::TreeProof)?;
	(root == under).then_some(()).ok_or(VerifyError::RootMismatch)
}

#[cfg(test)]
mod tests {
	use super::*;
	use alloc::collections::BTreeMap;
	use codec::Encode;
	use cumulus_primitives_spec_messaging::{
		lift::{build_requires, ConsumptionRecord, Interval, LiftsBySource, RequiresLift},
		mmr::{MmrRoot, SpecMerge},
		streams_root::{gen_stream_proof, streams_root, TreeStep},
	};
	use mmr_lib::{
		helper::get_peak_map,
		util::{MemMMR, MemStore},
	};
	use polkadot_core_primitives::Hash;
	use polkadot_parachain_primitives::primitives::Id as ParaId;
	use sp_core::H256;

	fn ch(recipient: u32) -> StreamId {
		StreamId::Channel { recipient: recipient.into(), domain: 0, num: 0 }
	}

	fn claimable_counts() -> impl Iterator<Item = u64> {
		(1..=1024)
			.chain((1 << 47)..(1 << 47) + 64)
			.chain(MAX_MMR_LEAF_COUNT - 64..=MAX_MMR_LEAF_COUNT)
	}

	fn frontier_at(all: &[Hash], k: usize) -> MmrFrontier {
		let mut frontier = MmrFrontier::new();
		for leaf in &all[..k] {
			frontier.append(*leaf);
		}
		frontier
	}

	fn mmr_size(k: usize) -> u64 {
		if k == 0 {
			0
		} else {
			mmr_lib::leaf_index_to_mmr_size(k as u64 - 1)
		}
	}

	/// The head read's `frontier` leaf count. A lossy head read takes the frontier
	/// at `m - 1` and appends the head payload to reach `m`. If a peer claims the `k` peaks of `m -
	/// 1` leaves sit at a different count with `k` set bits, appending the head payload produces a
	/// frontier at a forged position whose root does not match the committed `StreamsRoot`.
	#[test]
	fn forged_head_frontier_never_moves_a_leaf() {
		let stream = StreamId::Channel { recipient: 2000.into(), domain: 0, num: 0 };
		let payloads: Vec<Vec<u8>> = (0..13u8).map(|i| vec![i; 4]).collect();
		let all: Vec<Hash> = payloads.iter().map(|p| leaf_hash(p)).collect();
		for m in 1..=all.len() {
			let committed_stream_root = frontier_at(&all, m).root();
			let entries = BTreeMap::from([(stream, committed_stream_root.0)]);
			let (under, tree_proof) = gen_stream_proof(&entries, stream).unwrap();
			let req = MessagesRequest::Head { stream, under };
			let honest_frontier = frontier_at(&all, m - 1);
			let head = |frontier| {
				MessagesResponse::Head(HeadResponse {
					frontier,
					payload: payloads[m - 1].clone().try_into().unwrap(),
					tree_proof: tree_proof.clone(),
				})
			};
			assert_eq!(verify_messages(&req, &head(honest_frontier.clone())), Ok(()));

			for count in claimable_counts()
				.filter(|count| *count != (m - 1) as u64 && *count < MAX_MMR_LEAF_COUNT)
			{
				let Some(forged_frontier) =
					MmrFrontier::from_parts(honest_frontier.peaks().to_vec(), count)
				else {
					continue;
				};
				assert_eq!(
					verify_messages(&req, &head(forged_frontier)),
					Err(VerifyError::RootMismatch)
				);
			}
			if let Some(ceiling_frontier) =
				MmrFrontier::from_parts(honest_frontier.peaks().to_vec(), MAX_MMR_LEAF_COUNT)
			{
				assert_eq!(
					verify_messages(&req, &head(ceiling_frontier)),
					Err(VerifyError::MalformedResponse)
				);
			}
		}

		// Specifically: the single peak of 2 leaves, claimed as `2^47` leaves, puts the head at
		// position `2^47`. The frontier after appending leaf 2 has `2^47 + 1` leaves, and its root
		// is not the committed 3-leaf root.
		let mut forged = MmrFrontier::from_parts(frontier_at(&all, 2).peaks().to_vec(), 1 << 47)
			.expect("2^47 has one set bit, matching 2 leaves; qed");
		forged.append(all[2]);
		assert_eq!(forged.leaf_count(), (1 << 47) + 1);
		assert_ne!(forged.root(), frontier_at(&all, 3).root());
	}

	/// The stream root of an `mmr_lib` MMR: its bag bound to the leaf count.
	fn bound(mmr_size: u64, bag: Hash) -> Hash {
		MmrRoot::from_bag(get_peak_map(mmr_size), bag).0
	}

	/// The stream root over the first `n` leaves.
	fn current_root(leaves: &[Hash], n: usize) -> Hash {
		let store = MemStore::<Hash>::default();
		let mut mmr = MemMMR::<Hash, SpecMerge>::new(0, &store);
		for l in &leaves[..n] {
			mmr.push(*l).unwrap();
		}
		bound(mmr.mmr_size(), mmr.get_root().unwrap())
	}

	/// O(log n) ancestry extension from `k` leaves to `n` leaves.
	fn ancestry(leaves: &[Hash], k: usize, n: usize) -> MmrExtensionProof {
		let store = MemStore::<Hash>::default();
		let mut mmr = MemMMR::<Hash, SpecMerge>::new(0, &store);
		for l in &leaves[..n] {
			mmr.push(*l).unwrap();
		}
		let ap = mmr.gen_ancestry_proof(mmr_size(k)).unwrap();
		MmrExtensionProof {
			leaf_count: n as u64,
			connecting_nodes: BoundedVec::truncate_from(
				ap.prev_peaks_proof.proof_items().iter().map(|(_, h)| *h).collect::<Vec<_>>(),
			),
		}
	}

	/// A 6-message stream commits a `StreamsRoot`; a partial fetch (messages 2..3, extension 4→6)
	/// verifies under it, and consuming the same messages lifts to the same root through
	/// `build_requires`. Fetch and lift run the same `extension` + `tree_proof` check.
	#[test]
	fn composition_fetch_verify_then_build_requires() {
		let source = ParaId::from(1000);
		let stream = ch(2000);

		let payloads: Vec<Vec<u8>> = (0..6u8).map(|i| vec![i, i.wrapping_add(10)]).collect();
		let leaves: Vec<Hash> = payloads.iter().map(|p| leaf_hash(p)).collect();

		// Sender's current stream root (6 leaves) and the StreamsRoot committing it.
		let r_current = current_root(&leaves, 6);
		let under = streams_root(&BTreeMap::from([(stream, r_current)])).unwrap();
		let (_r, tree_proof) =
			gen_stream_proof(&BTreeMap::from([(stream, r_current)]), stream).unwrap();

		// Fetch: frontier at 2, payloads [2,3] only → a real extension (4 → 6).
		let resp = RangeResponse {
			frontier: frontier_at(&leaves, 2),
			payloads: vec![payloads[2].clone(), payloads[3].clone()].try_into().unwrap(),
			lift: Lift { extension: ancestry(&leaves, 4, 6), tree_proof: tree_proof.clone() },
		};
		assert_eq!(verify_range_response(stream, under, &resp), Ok(()));

		// Requires: receiver consumed messages 2,3 (frontier 2 → 4); lift the endpoint (4 → 6).
		let record = ConsumptionRecord {
			entries: BTreeMap::from([(
				source,
				vec![(
					stream,
					Interval {
						start: frontier_at(&leaves, 2).root(),
						end: frontier_at(&leaves, 4),
					},
				)],
			)]),
		};
		let mut lifts = BTreeMap::new();
		lifts.insert(
			source,
			vec![RequiresLift {
				advances: Vec::new(),
				extension: ancestry(&leaves, 4, 6),
				tree_proof,
			}],
		);

		let lifts = LiftsBySource::try_from(lifts).unwrap();
		let requires = build_requires(&[record], &lifts).unwrap().expect("consumed, so a set");
		// The fetch and the requires resolve to the SAME committed StreamsRoot.
		assert_eq!(requires.get(source), Some(&under));
	}

	/// A response for the whole stream from `frontier = empty` verifies under the committed root.
	#[test]
	fn messages_response_round_trips_under_streams_root() {
		let payloads: Vec<Vec<u8>> = (0..4u8).map(|i| vec![i, i + 1, i + 2]).collect();

		let store = MemStore::<Hash>::default();
		let mut src = MemMMR::<Hash, SpecMerge>::new(0, &store);
		for p in &payloads {
			src.push(leaf_hash(p)).unwrap();
		}
		let stream_root = bound(src.mmr_size(), src.get_root().unwrap());

		let stream = ch(2000);
		let entries = BTreeMap::from([(stream, stream_root)]);
		let under = streams_root(&entries).unwrap();
		let (_r, tree_proof) = gen_stream_proof(&entries, stream).unwrap();

		let resp = RangeResponse {
			frontier: MmrFrontier::new(),
			payloads: payloads.clone().try_into().unwrap(),
			lift: Lift { extension: identity_after(&MmrFrontier::new(), &payloads), tree_proof },
		};

		assert_eq!(verify_range_response(stream, under, &resp), Ok(()));
		let mut mmr = MmrFrontier::new();
		for p in &resp.payloads {
			mmr.append(leaf_hash(p));
		}
		assert_eq!(mmr.root().0, stream_root);
	}

	#[test]
	fn verify_messages_binds_base_to_request_start() {
		let payloads: Vec<Vec<u8>> = (0..4u8).map(|i| vec![i, i + 1]).collect();
		let store = MemStore::<Hash>::default();
		let mut src = MemMMR::<Hash, SpecMerge>::new(0, &store);
		for p in &payloads {
			src.push(leaf_hash(p)).unwrap();
		}
		let stream = ch(2000);
		let entries = BTreeMap::from([(stream, bound(src.mmr_size(), src.get_root().unwrap()))]);
		let under = streams_root(&entries).unwrap();
		let (_r, tree_proof) = gen_stream_proof(&entries, stream).unwrap();

		let resp = RangeResponse {
			frontier: MmrFrontier::new(),
			payloads: payloads.clone().try_into().unwrap(),
			lift: Lift { extension: identity_after(&MmrFrontier::new(), &payloads), tree_proof },
		};

		let total_bytes = payloads.iter().map(|p| p.len() as u32).sum::<u32>();

		// A range at position zero fits the budget.
		let req = MessagesRequest::Range {
			stream,
			under,
			start: MessagePosition(0),
			max_bytes: total_bytes,
		};
		assert_eq!(verify_messages(&req, &MessagesResponse::Range(resp.clone())), Ok(()));

		// start != frontier.leaf_count() → rejected up front (before any crypto).
		let req_wrong = MessagesRequest::Range {
			stream,
			under,
			start: MessagePosition(2),
			max_bytes: total_bytes,
		};
		assert_eq!(
			verify_messages(&req_wrong, &MessagesResponse::Range(resp.clone())),
			Err(VerifyError::UnexpectedBase)
		);

		// Payloads exceed the byte budget → ExceedsBudget.
		let req_tight = MessagesRequest::Range {
			stream,
			under,
			start: MessagePosition(0),
			max_bytes: total_bytes - 1,
		};
		assert_eq!(
			verify_messages(&req_tight, &MessagesResponse::Range(resp.clone())),
			Err(VerifyError::ExceedsBudget)
		);

		// `max_bytes == 0` requests a payload-free (lift-material) proof, so any payload trips it.
		let req_liftonly =
			MessagesRequest::Range { stream, under, start: MessagePosition(0), max_bytes: 0 };
		assert_eq!(
			verify_messages(&req_liftonly, &MessagesResponse::Range(resp.clone())),
			Err(VerifyError::ExceedsBudget)
		);
	}

	#[test]
	fn verify_channel_messages_enforces_stored_frontier_equality() {
		let t = two_streams();
		let (stream, ref payloads, ref leaves, ref tree_proof) = t.streams[0];

		let stored_frontier = frontier_at(leaves, 2);
		let honest_resp = RangeResponse {
			frontier: stored_frontier.clone(),
			payloads: vec![payloads[2].clone(), payloads[3].clone()].try_into().unwrap(),
			lift: Lift { extension: ancestry(leaves, 4, 6), tree_proof: tree_proof.clone() },
		};
		let req = MessagesRequest::Range {
			stream,
			under: t.under,
			start: MessagePosition(2),
			max_bytes: 1024,
		};

		// Exact match passes.
		assert_eq!(
			verify_channel_messages(
				&req,
				&MessagesResponse::Range(honest_resp.clone()),
				&stored_frontier
			),
			Ok(())
		);

		// Different leaf count fails.
		let other_count_frontier = frontier_at(leaves, 1);
		assert_eq!(
			verify_channel_messages(
				&req,
				&MessagesResponse::Range(honest_resp.clone()),
				&other_count_frontier
			),
			Err(VerifyError::FrontierMismatch)
		);

		// Same leaf count but different peaks (e.g. from an alternate branch/fork) fails.
		let alt_leaves = vec![H256::repeat_byte(0xAA), H256::repeat_byte(0xBB)];
		let alt_frontier = frontier_at(&alt_leaves, 2);
		assert_eq!(stored_frontier.leaf_count(), alt_frontier.leaf_count());
		assert_ne!(stored_frontier.peaks(), alt_frontier.peaks());
		assert_eq!(
			verify_channel_messages(
				&req,
				&MessagesResponse::Range(honest_resp.clone()),
				&alt_frontier
			),
			Err(VerifyError::FrontierMismatch)
		);
	}

	#[test]
	fn verify_head_binds_the_last_leaf_and_response_variant() {
		let t = two_streams();
		let (stream, ref payloads, ref leaves, ref proof) = t.streams[0];
		let head = |at: usize| {
			MessagesResponse::Head(HeadResponse {
				frontier: frontier_at(leaves, at),
				payload: payloads[at].clone().try_into().unwrap(),
				tree_proof: proof.clone(),
			})
		};
		let wrong_root = MessagesRequest::Head { stream, under: StreamsRoot(H256::zero()) };
		assert_eq!(verify_messages(&wrong_root, &head(5)), Err(VerifyError::RootMismatch));
		let req = MessagesRequest::Head { stream, under: t.under };
		assert_eq!(verify_messages(&req, &head(5)), Ok(()));
		assert_eq!(verify_messages(&req, &head(3)), Err(VerifyError::RootMismatch));
		let range = MessagesResponse::Range(fetch(&t.streams[0], 5, 6));
		assert_eq!(verify_messages(&req, &range), Err(VerifyError::UnexpectedResponse));
		let req = MessagesRequest::Range {
			stream,
			under: t.under,
			start: MessagePosition(5),
			max_bytes: 1024,
		};
		assert_eq!(verify_messages(&req, &head(5)), Err(VerifyError::UnexpectedResponse));
	}

	#[test]
	fn zero_budget_refuses_even_empty_payloads() {
		let payloads: Vec<Vec<u8>> = vec![Vec::new(), Vec::new()];
		let stream = ch(2000);
		let entries = BTreeMap::from([(
			stream,
			frontier_at(&payloads.iter().map(|p| leaf_hash(p)).collect::<Vec<_>>(), 2)
				.root()
				.0,
		)]);
		let under = streams_root(&entries).unwrap();
		let (_r, tree_proof) = gen_stream_proof(&entries, stream).unwrap();
		let resp = RangeResponse {
			frontier: MmrFrontier::new(),
			payloads: payloads.clone().try_into().unwrap(),
			lift: Lift { extension: identity_after(&MmrFrontier::new(), &payloads), tree_proof },
		};
		let req = |max_bytes| MessagesRequest::Range {
			stream,
			under,
			start: MessagePosition(0),
			max_bytes,
		};
		assert_eq!(verify_messages(&req(1), &MessagesResponse::Range(resp.clone())), Ok(()));
		assert_eq!(
			verify_messages(&req(0), &MessagesResponse::Range(resp.clone())),
			Err(VerifyError::ExceedsBudget)
		);
	}

	#[test]
	fn a_response_past_the_payload_cap_fails_to_decode() {
		let cap = MAX_MESSAGES_PER_RESPONSE as usize;
		let encoded = |count: usize| {
			(
				MmrFrontier::new(),
				vec![Vec::<u8>::new(); count],
				MmrExtensionProof::identity(&MmrFrontier::new()),
				StreamProof { steps: Default::default() },
			)
				.encode()
		};
		assert!(RangeResponse::decode(&mut &encoded(cap)[..]).is_ok());
		assert!(RangeResponse::decode(&mut &encoded(cap + 1)[..]).is_err());
	}

	#[test]
	fn messages_response_rejects_wrong_root_or_tampered_payload() {
		let payloads: Vec<Vec<u8>> = (0..3u8).map(|i| vec![i]).collect();
		let store = MemStore::<Hash>::default();
		let mut src = MemMMR::<Hash, SpecMerge>::new(0, &store);
		for p in &payloads {
			src.push(leaf_hash(p)).unwrap();
		}
		let stream = ch(2000);
		let entries = BTreeMap::from([(stream, bound(src.mmr_size(), src.get_root().unwrap()))]);
		let under = streams_root(&entries).unwrap();
		let (_r, tree_proof) = gen_stream_proof(&entries, stream).unwrap();

		let resp = RangeResponse {
			frontier: MmrFrontier::new(),
			payloads: payloads.clone().try_into().unwrap(),
			lift: Lift { extension: identity_after(&MmrFrontier::new(), &payloads), tree_proof },
		};

		// Wrong `under` → recomputed root doesn't match the requested one.
		assert_eq!(
			verify_range_response(stream, StreamsRoot(H256::repeat_byte(0xff)), &resp),
			Err(VerifyError::RootMismatch),
		);
		// Tampered payload → recomputed root diverges → also a mismatch against `under`.
		let mut bad = resp.clone();
		bad.payloads[0] = vec![0xAA];
		assert_eq!(verify_range_response(stream, under, &bad), Err(VerifyError::RootMismatch));
	}

	#[test]
	fn frontier_at_ceiling_rejects_extra_payload_without_panicking() {
		let stream = ch(2000);
		let under = StreamsRoot(H256::repeat_byte(0xff));

		// A frontier at `MAX_MMR_LEAF_COUNT` is a valid frontier, but appending a payload would
		// carry the count past the ceiling. Rejected before anything is appended.
		let at_ceiling = RangeResponse {
			frontier: MmrFrontier::from_parts(vec![H256::zero(); 1], MAX_MMR_LEAF_COUNT).unwrap(),
			payloads: vec![vec![0x01]].try_into().unwrap(),
			lift: Lift {
				extension: MmrExtensionProof::identity(
					&MmrFrontier::from_parts(vec![H256::zero(); 1], MAX_MMR_LEAF_COUNT).unwrap(),
				),
				tree_proof: StreamProof { steps: Default::default() },
			},
		};
		assert_eq!(
			verify_range_response(stream, under, &at_ceiling),
			Err(VerifyError::MalformedResponse),
		);
	}

	#[test]
	fn fetch_error_variant_indices_are_frozen() {
		assert_eq!(FetchError::UnknownStream.encode(), vec![0x00]);
		assert_eq!(FetchError::UnknownRoot.encode(), vec![0x01]);
		assert_eq!(
			FetchError::OutsideHorizon { lowest: MessagePosition(7) }.encode(),
			vec![0x02, 0x07, 0, 0, 0, 0, 0, 0, 0],
		);
		assert_eq!(FetchError::BeyondHead.encode(), vec![0x03]);
	}

	#[test]
	fn fetch_wire_frozen_layout() {
		fn check<T: Encode + codec::DecodeAll + PartialEq + core::fmt::Debug>(
			value: T,
			bytes: Vec<u8>,
		) {
			assert_eq!(value.encode(), bytes);
			assert_eq!(T::decode_all(&mut bytes.as_slice()).unwrap(), value);
		}
		let stream = ch(2000);
		let under = StreamsRoot(H256::repeat_byte(0x11));
		let body = [vec![0x00, 0xD0, 0x07, 0, 0, 0, 0, 0], vec![0x11; 32]].concat();
		check(
			MessagesRequest::Range { stream, under, start: MessagePosition(5), max_bytes: 1024 },
			[vec![0], body.clone(), vec![5, 0, 0, 0, 0, 0, 0, 0, 0, 4, 0, 0]].concat(),
		);
		check(MessagesRequest::Head { stream, under }, [vec![1], body].concat());

		let response = RangeResponse {
			frontier: MmrFrontier::from_parts(vec![H256::repeat_byte(0x22)], 1).unwrap(),
			payloads: BoundedVec::truncate_from(vec![vec![0xAA]]),
			lift: Lift {
				extension: MmrExtensionProof {
					leaf_count: 3,
					connecting_nodes: BoundedVec::truncate_from(vec![H256::repeat_byte(0x33)]),
				},
				tree_proof: StreamProof {
					steps: BoundedVec::truncate_from(vec![TreeStep {
						split_bit: 7,
						sibling: H256::repeat_byte(0x44),
					}]),
				},
			},
		};
		let mut frontier = vec![1, 0, 0, 0, 0, 0, 0, 0, 4];
		frontier.extend([0x22; 32]);
		let proof = [vec![4, 7], vec![0x44; 32]].concat();
		let head = HeadResponse {
			frontier: response.frontier.clone(),
			payload: vec![0xaa].try_into().unwrap(),
			tree_proof: response.lift.tree_proof.clone(),
		};
		check(
			FetchResponse::Ok(MessagesResponse::Head(head)),
			[vec![0, 1], frontier.clone(), vec![4, 0xaa], proof.clone()].concat(),
		);
		check(
			FetchResponse::Ok(MessagesResponse::Range(response)),
			[vec![0, 0], frontier, vec![4, 4, 0xaa, 0x0c, 4], vec![0x33; 32], proof].concat(),
		);
		let oversized =
			(0u8, 1u8, MmrFrontier::new(), codec::Compact(MAX_SPECULATIVE_MESSAGE_LEN + 1))
				.encode();
		let mut bytes = oversized;
		bytes.extend(vec![0; MAX_SPECULATIVE_MESSAGE_LEN as usize + 1]);
		bytes.push(0); // empty tree proof
		assert!(FetchResponse::decode(&mut bytes.as_slice()).is_err());
		let refused: FetchResponse = Err(FetchError::BeyondHead);
		assert_eq!(refused.encode(), vec![0x01, 0x03]);
	}

	/// The identity extension of `frontier` after `payloads` are appended.
	fn identity_after(frontier: &MmrFrontier, payloads: &[Vec<u8>]) -> MmrExtensionProof {
		let mut end = frontier.clone();
		payloads.iter().for_each(|p| end.append(leaf_hash(p)));
		MmrExtensionProof::identity(&end)
	}

	/// Two committed 6-leaf streams with distinct payloads, and the `StreamsRoot` over both.
	struct TwoStreams {
		under: StreamsRoot,
		/// Per stream: payloads, leaves, tree proof.
		streams: [(StreamId, Vec<Vec<u8>>, Vec<Hash>, StreamProof); 2],
	}

	fn two_streams() -> TwoStreams {
		let ids = [ch(2000), ch(3000)];
		let payloads: [Vec<Vec<u8>>; 2] =
			core::array::from_fn(|s| (0..6u8).map(|i| vec![s as u8, i]).collect());
		let leaves: [Vec<Hash>; 2] =
			core::array::from_fn(|s| payloads[s].iter().map(|p| leaf_hash(p)).collect());
		let entries: BTreeMap<_, _> =
			(0..2).map(|s| (ids[s], frontier_at(&leaves[s], 6).root().0)).collect();
		let under = streams_root(&entries).unwrap();
		let streams = core::array::from_fn(|s| {
			let (_, proof) = gen_stream_proof(&entries, ids[s]).unwrap();
			(ids[s], payloads[s].clone(), leaves[s].clone(), proof)
		});
		TwoStreams { under, streams }
	}

	/// The honest fetch of `payloads[base..end]` with a real extension from `end` to 6.
	fn fetch(
		(_, payloads, leaves, tree_proof): &(StreamId, Vec<Vec<u8>>, Vec<Hash>, StreamProof),
		base: usize,
		end: usize,
	) -> RangeResponse {
		let extension = if end == 6 {
			MmrExtensionProof::identity(&frontier_at(leaves, 6))
		} else {
			ancestry(leaves, end, 6)
		};
		RangeResponse {
			frontier: frontier_at(leaves, base),
			payloads: payloads[base..end].to_vec().try_into().unwrap(),
			lift: Lift { extension, tree_proof: tree_proof.clone() },
		}
	}

	#[test]
	fn a_forged_tail_after_a_genuine_prefix_does_not_verify() {
		let t = two_streams();
		let (stream, ..) = t.streams[0];
		let honest = fetch(&t.streams[0], 2, 4);
		assert_eq!(verify_range_response(stream, t.under, &honest), Ok(()));

		// Leaf 2 is genuine and leaf 3 forged; the extension from 4 to 6 is the real one.
		let mut forged = honest.clone();
		forged.payloads[1] = vec![0xAA];
		assert_eq!(verify_range_response(stream, t.under, &forged), Err(VerifyError::RootMismatch));

		// A forged leaf appended past the genuine ones, with the real extension from 5 to 6.
		let mut appended = fetch(&t.streams[0], 2, 4);
		appended.payloads.try_push(vec![0xAA]).unwrap();
		appended.lift.extension = ancestry(&t.streams[0].2, 5, 6);
		assert_eq!(
			verify_range_response(stream, t.under, &appended),
			Err(VerifyError::RootMismatch)
		);
	}

	#[test]
	fn a_messages_payload_past_the_bound_is_too_large() {
		let t = two_streams();
		let (stream, ..) = t.streams[0];
		let mut resp = fetch(&t.streams[0], 2, 4);
		resp.payloads[1] = vec![0; MAX_SPECULATIVE_MESSAGE_LEN as usize + 1];
		let req = MessagesRequest::Range {
			stream,
			under: t.under,
			start: MessagePosition(2),
			max_bytes: u32::MAX,
		};
		assert_eq!(
			verify_messages(&req, &MessagesResponse::Range(resp.clone())),
			Err(VerifyError::PayloadTooLarge)
		);

		// At the bound the size check passes; the forged payload then fails the proof.
		resp.payloads[1].pop();
		assert_eq!(
			verify_messages(&req, &MessagesResponse::Range(resp.clone())),
			Err(VerifyError::RootMismatch)
		);
	}

	#[test]
	fn material_of_another_stream_is_a_root_mismatch() {
		let t = two_streams();
		let (a, ..) = t.streams[0];
		let (b, ..) = t.streams[1];

		// Stream A's payloads and MMR proofs with stream B's tree proof.
		let mut resp = fetch(&t.streams[0], 2, 4);
		resp.lift.tree_proof = t.streams[1].3.clone();
		assert_eq!(verify_range_response(a, t.under, &resp), Err(VerifyError::RootMismatch));

		// Stream B's whole response, offered as stream A.
		let resp = fetch(&t.streams[1], 2, 4);
		assert_eq!(verify_range_response(b, t.under, &resp), Ok(()));
		assert_eq!(verify_range_response(a, t.under, &resp), Err(VerifyError::RootMismatch));
	}

	#[test]
	fn a_response_without_payloads_verifies_and_advances_nothing() {
		// Valid lift material, so a server can always answer this way; the consumer's frontier
		// stays at `base`, and it must fetch again.
		let t = two_streams();
		let (stream, ..) = t.streams[0];
		let resp = fetch(&t.streams[0], 2, 2);
		assert!(resp.payloads.is_empty());
		for max_bytes in [0, u32::MAX] {
			let req = MessagesRequest::Range {
				stream,
				under: t.under,
				start: MessagePosition(2),
				max_bytes,
			};
			assert_eq!(verify_messages(&req, &MessagesResponse::Range(resp.clone())), Ok(()));
		}
	}

	#[test]
	fn tree_proof_failure_surfaces_as_treeproof() {
		let t = two_streams();
		let (stream, ..) = t.streams[0];
		let mut resp = fetch(&t.streams[0], 5, 6);
		resp.lift.tree_proof = StreamProof {
			steps: vec![TreeStep { split_bit: 255, sibling: H256::zero() }].try_into().unwrap(),
		};
		assert_eq!(verify_range_response(stream, t.under, &resp), Err(VerifyError::TreeProof));
	}
}
