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

use super::{
	mock::{mk_page, versioned_xcm, EnqueuedMessages, HRMP_PARA_ID},
	*,
};
use std::collections::BTreeMap;
use XcmpMessageFormat::*;

use codec::Input;
use cumulus_primitives_core::{ParaId, XcmpMessageHandler};
use frame_support::{
	assert_err, assert_noop, assert_ok, assert_storage_noop, hypothetically,
	traits::{BatchFootprint, Hooks},
	StorageNoopGuard,
};
use mock::{new_test_ext, FirstPagePos, ParachainSystem, RuntimeOrigin as Origin, Test, XcmpQueue};
use sp_runtime::traits::{BadOrigin, Zero};
use std::iter::{once, repeat};
use xcm::{MAX_INSTRUCTIONS_TO_DECODE, MAX_XCM_DECODE_DEPTH};
use xcm_builder::InspectMessageQueues;

fn generate_mock_xcm(idx: usize) -> VersionedXcm<Test> {
	VersionedXcm::<Test>::from(Xcm::<Test>(vec![Trap(idx as u64)]))
}

fn generate_mock_xcm_batch(start_idx: usize, xcm_count: usize) -> Vec<VersionedXcm<Test>> {
	let mut batch = vec![];
	for i in 0..xcm_count {
		batch.push(generate_mock_xcm(start_idx + i));
	}
	batch
}

fn encode_xcm_batch(
	xcms: Vec<VersionedXcm<Test>>,
	xcm_encoding: XcmEncoding,
) -> Vec<BoundedVec<u8, MaxXcmpMessageLenOf<Test>>> {
	let mut data = vec![];

	for xcm in xcms {
		let xcm = match xcm_encoding {
			XcmEncoding::Simple => xcm.encode(),
			XcmEncoding::Double => xcm.encode().encode(),
		};
		data.push(BoundedVec::try_from(xcm).unwrap());
	}
	data
}

fn generate_mock_xcm_page(
	start_idx: usize,
	xcm_count: usize,
	xcm_encoding: XcmEncoding,
) -> Vec<u8> {
	let mut data: Vec<u8> = match xcm_encoding {
		XcmEncoding::Simple => ConcatenatedVersionedXcm,
		XcmEncoding::Double => ConcatenatedOpaqueVersionedXcm,
	}
	.encode();

	let xcms = generate_mock_xcm_batch(start_idx, xcm_count);
	let xcms = encode_xcm_batch(xcms, xcm_encoding);
	for xcm in xcms {
		data.extend(xcm)
	}
	data
}

fn get_outbound_status(recipient: ParaId) -> Option<OutboundChannelDetails> {
	<OutboundXcmpStatus<Test>>::get()
		.into_iter()
		.find(|item| item.recipient == recipient)
}

#[test]
fn handling_signals_works() {
	new_test_ext().execute_with(|| {
		// Suspend works;
		let page = (XcmpMessageFormat::Signals, ChannelSignal::Suspend).encode();
		XcmpQueue::handle_xcmp_messages(once((1000.into(), 1, page.as_slice())), Weight::MAX);
		let channel = get_outbound_status(1000.into()).unwrap();
		assert_eq!(channel.state, OutboundState::Suspended);

		// Resume works
		let page = (XcmpMessageFormat::Signals, ChannelSignal::Resume).encode();
		XcmpQueue::handle_xcmp_messages(once((1000.into(), 1, page.as_slice())), Weight::MAX);
		let channel = get_outbound_status(1000.into());
		assert_eq!(channel, None);

		// Only the first 3 signals are processed
		let page = (
			XcmpMessageFormat::Signals,
			ChannelSignal::Suspend,
			ChannelSignal::Resume,
			ChannelSignal::Suspend,
			ChannelSignal::Resume,
			ChannelSignal::Resume,
			ChannelSignal::Resume,
		)
			.encode();
		let (num_processed_pages, _) =
			XcmpQueue::handle_xcmp_messages(once((1000.into(), 1, page.as_slice())), Weight::MAX);
		assert_eq!(num_processed_pages, 1);
		let channel = get_outbound_status(1000.into()).unwrap();
		assert_eq!(channel.state, OutboundState::Suspended);
	})
}

#[test]
fn handling_signals_rolls_back_on_out_of_weight() {
	new_test_ext().execute_with(|| {
		let channel = get_outbound_status(1000.into());
		assert_eq!(channel, None);

		let weight = <<Test as Config>::WeightInfo>::suspend_channel() +
			<<Test as Config>::WeightInfo>::resume_channel();

		// Make sure that suspend + resume works
		let (num_processed_pages, _) = XcmpQueue::handle_xcmp_messages(
			vec![
				(1000.into(), 1, (Signals, ChannelSignal::Suspend).encode().as_slice()),
				(1000.into(), 1, (Signals, ChannelSignal::Resume).encode().as_slice()),
			]
			.into_iter(),
			weight,
		);
		assert_eq!(num_processed_pages, 2);
		let channel = get_outbound_status(1000.into());
		assert_eq!(channel, None);

		// suspend + resume + resume should return out of weight
		let (num_processed_pages, _) = XcmpQueue::handle_xcmp_messages(
			vec![
				(1000.into(), 1, (Signals, ChannelSignal::Suspend).encode().as_slice()),
				(
					1000.into(),
					1,
					(Signals, ChannelSignal::Resume, ChannelSignal::Resume).encode().as_slice(),
				),
			]
			.into_iter(),
			weight,
		);
		assert_eq!(num_processed_pages, 1);
		let channel = get_outbound_status(1000.into()).unwrap();
		assert_eq!(channel.state, OutboundState::Suspended);

		// Make sure that resume + suspend works
		let (num_processed_pages, _) = XcmpQueue::handle_xcmp_messages(
			vec![
				(1000.into(), 1, (Signals, ChannelSignal::Resume).encode().as_slice()),
				(1000.into(), 1, (Signals, ChannelSignal::Suspend).encode().as_slice()),
			]
			.into_iter(),
			weight,
		);
		assert_eq!(num_processed_pages, 2);
		let channel = get_outbound_status(1000.into()).unwrap();
		assert_eq!(channel.state, OutboundState::Suspended);

		// resume + suspend + suspend should return out of weight
		let (num_processed_pages, _) = XcmpQueue::handle_xcmp_messages(
			vec![
				(1000.into(), 1, (Signals, ChannelSignal::Resume).encode().as_slice()),
				(
					1000.into(),
					1,
					(Signals, ChannelSignal::Suspend, ChannelSignal::Suspend).encode().as_slice(),
				),
			]
			.into_iter(),
			weight,
		);
		assert_eq!(num_processed_pages, 1);
		let channel = get_outbound_status(1000.into());
		assert_eq!(channel, None);
	})
}

#[test]
fn handling_empty_concatenated_works() {
	new_test_ext().execute_with(|| {
		let page = generate_mock_xcm_page(0, 0, XcmEncoding::Simple);
		let (num_processed_pages, _) =
			XcmpQueue::handle_xcmp_messages(once((1000.into(), 1, page.as_slice())), Weight::MAX);
		assert_eq!(num_processed_pages, 1);
		assert_eq!(EnqueuedMessages::get(), vec![]);
	})
}

fn test_basic_xcm_handling(xcm_encoding: XcmEncoding) {
	new_test_ext().execute_with(|| {
		// Empty page should work
		EnqueuedMessages::set(vec![]);
		let page = generate_mock_xcm_page(0, 0, xcm_encoding);
		XcmpQueue::handle_xcmp_messages(once((1000.into(), 1, page.as_slice())), Weight::MAX);
		assert_eq!(EnqueuedMessages::get(), vec![]);

		// A page with a single message works
		EnqueuedMessages::set(vec![]);
		let page = generate_mock_xcm_page(0, 1, xcm_encoding);
		let xcms = encode_xcm_batch(generate_mock_xcm_batch(0, 1), XcmEncoding::Simple);
		XcmpQueue::handle_xcmp_messages(once((1000.into(), 1, page.as_slice())), Weight::MAX);
		assert_eq!(
			EnqueuedMessages::get(),
			xcms.into_iter().map(|xcm| (1000.into(), xcm.into_inner())).collect::<Vec<_>>()
		);

		// A page with few message (less than a batch) works
		EnqueuedMessages::set(vec![]);
		let page = generate_mock_xcm_page(0, 10, xcm_encoding);
		let xcms = encode_xcm_batch(generate_mock_xcm_batch(0, 10), XcmEncoding::Simple);
		XcmpQueue::handle_xcmp_messages(once((1000.into(), 1, page.as_slice())), Weight::MAX);
		assert_eq!(
			EnqueuedMessages::get(),
			xcms.into_iter().map(|xcm| (1000.into(), xcm.into_inner())).collect::<Vec<_>>(),
		);

		// Enqueueing multiple times works
		EnqueuedMessages::set(vec![]);
		// The drop threshold is 48 and our mock message queue enqueues 1 message per page
		let mut xcms = vec![];
		for i in 0..4 {
			let page = generate_mock_xcm_page(i * 10, 10, xcm_encoding);
			xcms.extend(encode_xcm_batch(generate_mock_xcm_batch(i * 10, 10), XcmEncoding::Simple));
			XcmpQueue::handle_xcmp_messages(once((1000.into(), 1, page.as_slice())), Weight::MAX);
			assert_eq!((i + 1) * 10, EnqueuedMessages::get().len());
		}
		assert_eq!(
			EnqueuedMessages::get(),
			xcms.into_iter().map(|xcm| (1000.into(), xcm.into_inner())).collect::<Vec<_>>()
		);
	});
}

#[test]
fn basic_xcm_handling_works() {
	test_basic_xcm_handling(XcmEncoding::Simple);
	test_basic_xcm_handling(XcmEncoding::Double);
}

fn test_handling_more_than_a_xcm_batch(xcm_encoding: XcmEncoding) {
	new_test_ext().execute_with(|| {
		EnqueuedMessages::set(vec![]);
		<QueueConfig<Test>>::set(QueueConfigData {
			suspend_threshold: 500,
			drop_threshold: 500,
			resume_threshold: 500,
		});

		let page = generate_mock_xcm_page(0, 300, xcm_encoding);
		let xcms = encode_xcm_batch(generate_mock_xcm_batch(0, 300), XcmEncoding::Simple);
		XcmpQueue::handle_xcmp_messages(once((1000.into(), 1, page.as_slice())), Weight::MAX);

		assert_eq!(
			EnqueuedMessages::get(),
			xcms.into_iter().map(|xcm| (1000.into(), xcm.into_inner())).collect::<Vec<_>>()
		);
	})
}

#[test]
fn test_handling_more_than_a_xcm_batch_works() {
	test_handling_more_than_a_xcm_batch(XcmEncoding::Simple);
	test_handling_more_than_a_xcm_batch(XcmEncoding::Double);
}

fn test_xcm_handling_starts_dropping_on_overflow(xcm_encoding: XcmEncoding) {
	// We use the fact that our mocked queue enqueues 1 message per page.
	new_test_ext().execute_with(|| {
		// enqueue less than a batch
		EnqueuedMessages::set(vec![]);
		<QueueConfig<Test>>::set(QueueConfigData {
			suspend_threshold: 10,
			drop_threshold: 10,
			resume_threshold: 10,
		});

		XcmpQueue::handle_xcmp_messages(
			once((1000.into(), 1, generate_mock_xcm_page(0, 11, xcm_encoding).as_slice())),
			Weight::MAX,
		);
		assert_eq!(EnqueuedMessages::get().len(), 10);

		// enqueue messages from multiple origins
		EnqueuedMessages::set(vec![]);
		XcmpQueue::handle_xcmp_messages(
			[
				(1000.into(), 1, generate_mock_xcm_page(0, 10, xcm_encoding).as_slice()),
				(2000.into(), 1, generate_mock_xcm_page(0, 10, xcm_encoding).as_slice()),
			]
			.into_iter(),
			Weight::MAX,
		);
		assert_eq!(EnqueuedMessages::get().len(), 20);

		// enqueue more than a batch
		<QueueConfig<Test>>::set(QueueConfigData {
			suspend_threshold: 300,
			drop_threshold: 300,
			resume_threshold: 300,
		});
		EnqueuedMessages::reset();
		XcmpQueue::handle_xcmp_messages(
			once((1000.into(), 1, generate_mock_xcm_page(0, 315, xcm_encoding).as_slice())),
			Weight::MAX,
		);
		assert_eq!(EnqueuedMessages::get().len(), 300);

		// enqueue messages from multiple pages
		EnqueuedMessages::reset();
		XcmpQueue::handle_xcmp_messages(
			[
				(1000.into(), 1, generate_mock_xcm_page(0, 200, xcm_encoding).as_slice()),
				(1000.into(), 1, generate_mock_xcm_page(0, 150, xcm_encoding).as_slice()),
			]
			.into_iter(),
			Weight::MAX,
		);
		assert_eq!(EnqueuedMessages::get().len(), 300);
	})
}

#[test]
fn xcm_handling_starts_dropping_on_overflow() {
	test_xcm_handling_starts_dropping_on_overflow(XcmEncoding::Simple);
	test_xcm_handling_starts_dropping_on_overflow(XcmEncoding::Double);
}

#[test]
fn xcm_enqueueing_starts_dropping_on_out_of_weight() {
	// Our mocked queue enqueues 1 message per page.
	// Let's make sure we don't hit the drop threshold.
	new_test_ext().execute_with(|| {
		<QueueConfig<Test>>::set(QueueConfigData {
			suspend_threshold: 300,
			drop_threshold: 300,
			resume_threshold: 300,
		});

		let mut total_size = 0;
		let xcms = encode_xcm_batch(generate_mock_xcm_batch(0, 10), XcmEncoding::Simple);
		for (idx, xcm) in xcms.iter().enumerate() {
			EnqueuedMessages::set(vec![]);
			total_size += xcm.len();
			let required_weight = <<Test as Config>::WeightInfo>::enqueue_xcmp_messages(
				0,
				&BatchFootprint {
					msgs_count: idx + 1,
					size_in_bytes: total_size,
					new_pages_count: idx as u32 + 1,
				},
				true,
			);

			let mut weight_meter = WeightMeter::with_limit(required_weight);
			let res = XcmpQueue::enqueue_xcmp_messages(
				1000.into(),
				&xcms.iter().map(|xcm| xcm.as_bounded_slice()).collect::<Vec<_>>(),
				true,
				&mut weight_meter,
			);
			if idx < xcms.len() - 1 {
				assert_eq!(res.has_out_of_weight_msgs, true);
			} else {
				assert_eq!(res.has_out_of_weight_msgs, false);
			}

			assert_eq!(
				EnqueuedMessages::get(),
				xcms[..idx + 1]
					.iter()
					.map(|xcm| (1000.into(), xcm.to_vec()))
					.collect::<Vec<_>>()
			);
		}
	})
}

fn test_xcm_handling_uses_correct_pov_size(xcm_encoding: XcmEncoding) {
	let first_page_pos = 100_000;
	// Our mocked queue enqueues 1 message per page.
	// Let's make sure we don't hit the drop threshold.
	new_test_ext().execute_with(|| {
		<QueueConfig<Test>>::set(QueueConfigData {
			suspend_threshold: 300,
			drop_threshold: 300,
			resume_threshold: 300,
		});
		FirstPagePos::set(BTreeMap::from([
			(1000.into(), first_page_pos),
			(2000.into(), first_page_pos),
		]));

		let page = generate_mock_xcm_page(0, 1, xcm_encoding);
		let (num_processed_pages, consumed_weight) = XcmpQueue::handle_xcmp_messages(
			[
				// For the first page for a certain sender, we should take into account the
				// `first_page_pos` in the PoV size
				(1000.into(), 1, page.as_slice()),
				// For the following pages, we shouldn't take into account the
				// `first_page_pos` in the PoV size anymore
				(1000.into(), 1, page.as_slice()),
				(1000.into(), 1, page.as_slice()),
				(1000.into(), 1, page.as_slice()),
				(1000.into(), 1, page.as_slice()),
			]
			.into_iter(),
			Weight::MAX,
		);
		assert_eq!(num_processed_pages, 5);
		assert!(consumed_weight.proof_size() > first_page_pos as u64);
		assert!(consumed_weight.proof_size() < 2 * first_page_pos as u64);

		let (num_processed_pages, consumed_weight) = XcmpQueue::handle_xcmp_messages(
			[
				// For the first page for a certain sender, we should take into account the
				// `first_page_pos` in the PoV size
				(1000.into(), 1, page.as_slice()),
				// For the first page for a different sender, we should take into account the
				// `first_page_pos` in the PoV size
				(2000.into(), 1, page.as_slice()),
				// For the following pages, we shouldn't take into account the
				// `first_page_pos` in the PoV size anymore
				(1000.into(), 1, page.as_slice()),
				(2000.into(), 1, page.as_slice()),
				(1000.into(), 1, page.as_slice()),
				(2000.into(), 1, page.as_slice()),
			]
			.into_iter(),
			Weight::MAX,
		);
		assert_eq!(num_processed_pages, 6);
		assert!(consumed_weight.proof_size() > 2 * first_page_pos as u64);
		assert!(consumed_weight.proof_size() < 3 * first_page_pos as u64);
	})
}

#[test]
fn xcm_handling_uses_correct_pov_size() {
	test_xcm_handling_uses_correct_pov_size(XcmEncoding::Simple);
	test_xcm_handling_uses_correct_pov_size(XcmEncoding::Double);
}

fn test_xcm_handling_partially_skips_broken_page(xcm_encoding: XcmEncoding) {
	new_test_ext().execute_with(|| {
		let good_page_1_xcms =
			encode_xcm_batch(generate_mock_xcm_batch(0, 10), XcmEncoding::Simple);
		let good_page_1 = generate_mock_xcm_page(0, 10, xcm_encoding);

		let bad_page_xcms = encode_xcm_batch(generate_mock_xcm_batch(10, 5), XcmEncoding::Simple);
		let mut bad_page = generate_mock_xcm_page(10, 5, xcm_encoding);
		match xcm_encoding {
			XcmEncoding::Simple => {
				// Claim that an XCM with version 100 should follow, even if version 100 doesn't
				// exist.
				bad_page.push(100);
			},
			XcmEncoding::Double => {
				// A `Compact::<u32>` should follow. We use `Compact::<u64>::from(u64::MAX)`
				// to break the decoding
				bad_page.extend(Compact::<u64>::from(u64::MAX).encode());
			},
		};
		for xcm in encode_xcm_batch(generate_mock_xcm_batch(15, 5), xcm_encoding) {
			bad_page.extend(xcm)
		}

		let good_page_2_xcms =
			encode_xcm_batch(generate_mock_xcm_batch(20, 10), XcmEncoding::Simple);
		let good_page_2 = generate_mock_xcm_page(20, 10, xcm_encoding);

		EnqueuedMessages::reset();
		let (num_processed_pages, _) = XcmpQueue::handle_xcmp_messages(
			vec![
				(1000.into(), 1, good_page_1.as_slice()),
				(1000.into(), 1, bad_page.as_slice()),
				(1000.into(), 1, good_page_2.as_slice()),
			]
			.into_iter(),
			Weight::MAX,
		);
		assert_eq!(num_processed_pages, 3);
		assert_eq!(25, EnqueuedMessages::get().len());
		assert_eq!(
			EnqueuedMessages::get()[0..10],
			good_page_1_xcms
				.into_iter()
				.map(|xcm| (1000.into(), xcm.into_inner()))
				.collect::<Vec<_>>(),
		);
		assert_eq!(
			EnqueuedMessages::get()[10..15],
			bad_page_xcms
				.into_iter()
				.map(|xcm| (1000.into(), xcm.into_inner()))
				.collect::<Vec<_>>(),
		);
		assert_eq!(
			EnqueuedMessages::get()[15..25],
			good_page_2_xcms
				.into_iter()
				.map(|xcm| (1000.into(), xcm.into_inner()))
				.collect::<Vec<_>>(),
		);
	})
}

/// Enqueue:
/// - a page with 10 good XCMs
/// - a page with 5 good, 1 bad and then 5 good XCMs
/// - a page with 10 good XCMs
///
/// It should process the good pages completely and only the first 5 XCMs from the bad page.
#[test]
fn xcm_handling_skips_broken_page() {
	test_xcm_handling_partially_skips_broken_page(XcmEncoding::Simple);
	test_xcm_handling_partially_skips_broken_page(XcmEncoding::Double);
}

fn test_xcm_handling_processes_first_page_on_out_of_weight(xcm_encoding: XcmEncoding) {
	new_test_ext().execute_with(|| {
		let page_1_xcms = encode_xcm_batch(generate_mock_xcm_batch(0, 10), XcmEncoding::Simple);
		let mut page_1 = generate_mock_xcm_page(0, 10, xcm_encoding);

		EnqueuedMessages::reset();
		let (num_processed_pages, mut weight) = XcmpQueue::handle_xcmp_messages(
			vec![(1000.into(), 1, page_1.as_slice())].into_iter(),
			Weight::MAX,
		);
		assert_eq!(num_processed_pages, 1);
		assert_eq!(EnqueuedMessages::get().len(), 10);
		assert_eq!(
			EnqueuedMessages::get()[0..],
			page_1_xcms
				.iter()
				.map(|xcm| (1000.into(), xcm.clone().into_inner()))
				.collect::<Vec<_>>(),
		);

		EnqueuedMessages::reset();
		for xcm in encode_xcm_batch(generate_mock_xcm_batch(10, 5), xcm_encoding) {
			if xcm_encoding == XcmEncoding::Simple {
				weight +=
					<<Test as Config>::WeightInfo>::take_first_concatenated_xcm(xcm.len() as u32);
			}
			page_1.extend(xcm);
		}
		let page_2 = generate_mock_xcm_page(20, 5, xcm_encoding);

		let (num_processed_pages, _) = XcmpQueue::handle_xcmp_messages(
			vec![(1000.into(), 1, page_1.as_slice()), (1000.into(), 1, page_2.as_slice())]
				.into_iter(),
			weight,
		);
		assert_eq!(num_processed_pages, 1);
		assert_eq!(EnqueuedMessages::get().len(), 10);
		assert_eq!(
			EnqueuedMessages::get()[0..],
			page_1_xcms
				.into_iter()
				.map(|xcm| (1000.into(), xcm.into_inner()))
				.collect::<Vec<_>>(),
		);
	})
}

#[test]
fn xcm_handling_processes_first_page_on_out_of_weight() {
	test_xcm_handling_processes_first_page_on_out_of_weight(XcmEncoding::Simple);
	test_xcm_handling_processes_first_page_on_out_of_weight(XcmEncoding::Double);
}

fn test_xcm_handling_rolls_back_subsequent_page_on_out_of_weight(xcm_encoding: XcmEncoding) {
	new_test_ext().execute_with(|| {
		let page_1_xcms = encode_xcm_batch(generate_mock_xcm_batch(0, 10), XcmEncoding::Simple);
		let page_1 = generate_mock_xcm_page(0, 10, xcm_encoding);

		let mut page_2 = generate_mock_xcm_page(10, 5, xcm_encoding);

		EnqueuedMessages::reset();
		let (num_processed_pages, mut weight) = XcmpQueue::handle_xcmp_messages(
			vec![(1000.into(), 1, page_1.as_slice()), (1000.into(), 1, page_2.as_slice())]
				.into_iter(),
			Weight::MAX,
		);
		assert_eq!(num_processed_pages, 2);
		assert_eq!(15, EnqueuedMessages::get().len());

		for xcm in encode_xcm_batch(generate_mock_xcm_batch(15, 5), xcm_encoding) {
			if xcm_encoding == XcmEncoding::Simple {
				weight +=
					<<Test as Config>::WeightInfo>::take_first_concatenated_xcm(xcm.len() as u32);
			}
			page_2.extend(xcm);
		}
		let page_3 = generate_mock_xcm_page(20, 10, xcm_encoding);

		EnqueuedMessages::reset();
		let (num_processed_pages, _) = XcmpQueue::handle_xcmp_messages(
			vec![
				(1000.into(), 1, page_1.as_slice()),
				(1000.into(), 1, page_2.as_slice()),
				(1000.into(), 1, page_3.as_slice()),
			]
			.into_iter(),
			weight,
		);
		assert_eq!(num_processed_pages, 1);
		assert_eq!(EnqueuedMessages::get().len(), 10);
		assert_eq!(
			EnqueuedMessages::get(),
			page_1_xcms
				.into_iter()
				.map(|xcm| (1000.into(), xcm.into_inner()))
				.collect::<Vec<_>>(),
		);
	})
}

#[test]
fn xcm_handling_rolls_back_subsequent_page_on_out_of_weight() {
	test_xcm_handling_rolls_back_subsequent_page_on_out_of_weight(XcmEncoding::Simple);
	test_xcm_handling_rolls_back_subsequent_page_on_out_of_weight(XcmEncoding::Double);
}

/// Message blobs are not supported.
#[test]
fn blob_message_is_skipped() {
	new_test_ext().execute_with(|| {
		let data = [ConcatenatedEncodedBlob.encode(), vec![1].encode()].concat();

		assert_storage_noop!({
			let (num_processed_pages, _) = XcmpQueue::handle_xcmp_messages(
				once((1000.into(), 1, data.as_slice())),
				Weight::MAX,
			);
			assert_eq!(num_processed_pages, 1);
		});
	});
}

#[test]
fn suspend_xcm_execution_works() {
	new_test_ext().execute_with(|| {
		assert!(!XcmpQueue::is_paused(&2000.into()));
		QueueSuspended::<Test>::put(true);
		assert!(XcmpQueue::is_paused(&2000.into()));
		// System parachains can bypass suspension:
		assert!(!XcmpQueue::is_paused(&999.into()));
	});
}

#[test]
fn suspend_and_resume_xcm_execution_work() {
	new_test_ext().execute_with(|| {
		assert_noop!(XcmpQueue::suspend_xcm_execution(Origin::signed(1)), BadOrigin);
		assert_ok!(XcmpQueue::suspend_xcm_execution(Origin::root()));
		assert_noop!(
			XcmpQueue::suspend_xcm_execution(Origin::root()),
			Error::<Test>::AlreadySuspended
		);
		assert!(QueueSuspended::<Test>::get());

		assert_noop!(XcmpQueue::resume_xcm_execution(Origin::signed(1)), BadOrigin);
		assert_ok!(XcmpQueue::resume_xcm_execution(Origin::root()));
		assert_noop!(
			XcmpQueue::resume_xcm_execution(Origin::root()),
			Error::<Test>::AlreadyResumed
		);
		assert!(!QueueSuspended::<Test>::get());
	});
}

#[test]
fn xcm_handling_backpressure_works() {
	let para: ParaId = 1000.into();
	new_test_ext().execute_with(|| {
		assert_ok!(XcmpQueue::update_resume_threshold(Origin::root(), 1));
		assert_ok!(XcmpQueue::update_suspend_threshold(Origin::root(), 3));
		assert_ok!(XcmpQueue::update_drop_threshold(Origin::root(), 5));
		let page = generate_mock_xcm_page(0, 1, XcmEncoding::Simple);

		XcmpQueue::handle_xcmp_messages(repeat((para, 1, page.as_slice())).take(2), Weight::MAX);
		assert_eq!(EnqueuedMessages::get().len(), 2);
		// Not yet suspended:
		assert!(InboundXcmpSuspended::<Test>::get().is_empty());

		XcmpQueue::handle_xcmp_messages(once((para, 1, page.as_slice())), Weight::MAX);
		// Suspended:
		assert_eq!(InboundXcmpSuspended::<Test>::get().iter().collect::<Vec<_>>(), vec![&para]);

		// We want to ignore the defensive panic :)
		let _ = std::panic::catch_unwind(|| {
			// Now enqueueing many more will only work until the drop threshold:
			XcmpQueue::handle_xcmp_messages(
				repeat((para, 1, page.as_slice())).take(10),
				Weight::MAX,
			)
		});
		assert_eq!(EnqueuedMessages::get().len(), 5);

		mock::EnqueueToLocalStorage::<Pallet<Test>>::sweep_queue(para);
		XcmpQueue::handle_xcmp_messages(once((para, 1, page.as_slice())), Weight::MAX);
		// Got resumed:
		assert!(InboundXcmpSuspended::<Test>::get().is_empty());
		// Still resumed:
		XcmpQueue::handle_xcmp_messages(once((para, 1, page.as_slice())), Weight::MAX);
		assert!(InboundXcmpSuspended::<Test>::get().is_empty());
	});
}

#[test]
fn update_suspend_threshold_works() {
	new_test_ext().execute_with(|| {
		assert_eq!(<QueueConfig<Test>>::get().suspend_threshold, 32);
		assert_noop!(XcmpQueue::update_suspend_threshold(Origin::signed(2), 49), BadOrigin);

		assert_ok!(XcmpQueue::update_suspend_threshold(Origin::root(), 33));
		assert_eq!(<QueueConfig<Test>>::get().suspend_threshold, 33);
	});
}

#[test]
fn update_drop_threshold_works() {
	new_test_ext().execute_with(|| {
		assert_eq!(<QueueConfig<Test>>::get().drop_threshold, 48);
		assert_ok!(XcmpQueue::update_drop_threshold(Origin::root(), 4000));
		assert_noop!(XcmpQueue::update_drop_threshold(Origin::signed(2), 7), BadOrigin);

		assert_eq!(<QueueConfig<Test>>::get().drop_threshold, 4000);
	});
}

#[test]
fn update_resume_threshold_works() {
	new_test_ext().execute_with(|| {
		assert_eq!(<QueueConfig<Test>>::get().resume_threshold, 8);
		assert_noop!(
			XcmpQueue::update_resume_threshold(Origin::root(), 0),
			Error::<Test>::BadQueueConfig
		);
		assert_noop!(
			XcmpQueue::update_resume_threshold(Origin::root(), 33),
			Error::<Test>::BadQueueConfig
		);
		assert_ok!(XcmpQueue::update_resume_threshold(Origin::root(), 16));
		assert_noop!(XcmpQueue::update_resume_threshold(Origin::signed(7), 3), BadOrigin);

		assert_eq!(<QueueConfig<Test>>::get().resume_threshold, 16);
	});
}

/// Validates [`validate`] for required Some(destination) and Some(message)
struct OkFixedXcmHashWithAssertingRequiredInputsSender;
impl OkFixedXcmHashWithAssertingRequiredInputsSender {
	const FIXED_XCM_HASH: [u8; 32] = [9; 32];

	fn fixed_delivery_asset() -> Assets {
		Assets::new()
	}

	fn expected_delivery_result() -> Result<(XcmHash, Assets), SendError> {
		Ok((Self::FIXED_XCM_HASH, Self::fixed_delivery_asset()))
	}
}
impl SendXcm for OkFixedXcmHashWithAssertingRequiredInputsSender {
	type Ticket = ();

	fn validate(
		destination: &mut Option<Location>,
		message: &mut Option<Xcm<()>>,
	) -> SendResult<Self::Ticket> {
		assert!(destination.is_some());
		assert!(message.is_some());
		Ok(((), OkFixedXcmHashWithAssertingRequiredInputsSender::fixed_delivery_asset()))
	}

	fn deliver(_: Self::Ticket) -> Result<XcmHash, SendError> {
		Ok(Self::FIXED_XCM_HASH)
	}
}

#[test]
fn xcmp_queue_does_not_consume_dest_or_msg_on_not_applicable() {
	// dummy message
	let message = Xcm(vec![Trap(5)]);

	// XcmpQueue - check dest is really not applicable
	let dest = (Parent, Parent, Parent);
	let mut dest_wrapper = Some(dest.into());
	let mut msg_wrapper = Some(message.clone());
	assert_eq!(
		Err(SendError::NotApplicable),
		<XcmpQueue as SendXcm>::validate(&mut dest_wrapper, &mut msg_wrapper)
	);

	// check wrapper were not consumed
	assert_eq!(Some(dest.into()), dest_wrapper.take());
	assert_eq!(Some(message.clone()), msg_wrapper.take());

	// another try with router chain with asserting sender
	assert_eq!(
		OkFixedXcmHashWithAssertingRequiredInputsSender::expected_delivery_result(),
		send_xcm::<(XcmpQueue, OkFixedXcmHashWithAssertingRequiredInputsSender)>(
			dest.into(),
			message
		)
	);
}

#[test]
fn xcmp_queue_consumes_dest_and_msg_on_ok_validate() {
	// dummy message
	let message = Xcm(vec![Trap(5)]);

	// XcmpQueue - check dest/msg is valid
	let dest: Location = (Parent, Parachain(5555)).into();
	let mut dest_wrapper = Some(dest.clone());
	let mut msg_wrapper = Some(message.clone());

	new_test_ext().execute_with(|| {
		assert!(<XcmpQueue as SendXcm>::validate(&mut dest_wrapper, &mut msg_wrapper).is_ok());

		// check wrapper were consumed
		assert_eq!(None, dest_wrapper.take());
		assert_eq!(None, msg_wrapper.take());

		// another try with router chain with asserting sender
		assert_eq!(
			Err(SendError::Transport("NoChannel")),
			send_xcm::<(XcmpQueue, OkFixedXcmHashWithAssertingRequiredInputsSender)>(
				dest.into(),
				message
			)
		);
	});
}

#[test]
fn xcmp_queue_validate_nested_xcm_works() {
	let dest = (Parent, Parachain(5555));
	// Message that is not too deeply nested:
	let mut good = Xcm(vec![ClearOrigin]);
	for _ in 0..MAX_XCM_DECODE_DEPTH - 1 {
		good = Xcm(vec![SetAppendix(good)]);
	}

	new_test_ext().execute_with(|| {
		// Check that the good message is validated:
		assert_ok!(<XcmpQueue as SendXcm>::validate(
			&mut Some(dest.into()),
			&mut Some(good.clone())
		));

		// Nesting the message one more time should reject it:
		let bad = Xcm(vec![SetAppendix(good)]);
		assert_eq!(
			Err(SendError::ExceedsMaxMessageSize),
			<XcmpQueue as SendXcm>::validate(&mut Some(dest.into()), &mut Some(bad))
		);
	});
}

#[test]
fn send_xcm_nested_works() {
	let dest = (Parent, Parachain(HRMP_PARA_ID));
	// Message that is not too deeply nested:
	let mut good = Xcm(vec![ClearOrigin]);
	for _ in 0..MAX_XCM_DECODE_DEPTH - 1 {
		good = Xcm(vec![SetAppendix(good)]);
	}

	// Check that the good message is sent:
	new_test_ext().execute_with(|| {
		assert_ok!(send_xcm::<XcmpQueue>(dest.into(), good.clone()));
		assert_eq!(
			XcmpQueue::take_outbound_messages(usize::MAX, &[]),
			vec![(
				HRMP_PARA_ID.into(),
				(XcmpMessageFormat::ConcatenatedVersionedXcm, VersionedXcm::from(good.clone()))
					.encode(),
			)]
		);
	});

	// Nesting the message one more time should not send it:
	let bad = Xcm(vec![SetAppendix(good)]);
	new_test_ext().execute_with(|| {
		assert_err!(send_xcm::<XcmpQueue>(dest.into(), bad), SendError::ExceedsMaxMessageSize);
		assert!(XcmpQueue::take_outbound_messages(usize::MAX, &[]).is_empty());
	});
}

#[test]
fn hrmp_signals_are_prioritized() {
	let message = Xcm(vec![Trap(5)]);

	let sibling_para_id = ParaId::from(12345);
	let dest = (Parent, Parachain(sibling_para_id.into()));
	let mut dest_wrapper = Some(dest.into());
	let mut msg_wrapper = Some(message.clone());

	new_test_ext().execute_with(|| {
		frame_system::Pallet::<Test>::set_block_number(1);
		<XcmpQueue as SendXcm>::validate(&mut dest_wrapper, &mut msg_wrapper).unwrap();

		// check wrapper were consumed
		assert_eq!(None, dest_wrapper.take());
		assert_eq!(None, msg_wrapper.take());

		ParachainSystem::open_custom_outbound_hrmp_channel_for_benchmarks_or_tests(
			sibling_para_id,
			cumulus_primitives_core::AbridgedHrmpChannel {
				max_capacity: 128,
				max_total_size: 1 << 16,
				max_message_size: 128,
				msg_count: 0,
				total_size: 0,
				mqc_head: None,
			},
		);

		let taken = XcmpQueue::take_outbound_messages(130, &[]);
		assert_eq!(taken, vec![]);

		// Enqueue some messages
		let num_events = frame_system::Pallet::<Test>::events().len();
		for _ in 0..256 {
			assert_ok!(send_xcm::<XcmpQueue>(dest.into(), message.clone()));
		}
		assert_eq!(num_events + 256, frame_system::Pallet::<Test>::events().len());

		// Without a signal we get the messages in order:
		let mut expected_msg = XcmpMessageFormat::ConcatenatedVersionedXcm.encode();
		for _ in 0..31 {
			expected_msg.extend(VersionedXcm::from(message.clone()).encode());
		}

		hypothetically!({
			let taken = XcmpQueue::take_outbound_messages(usize::MAX, &[]);
			assert_eq!(taken, vec![(sibling_para_id.into(), expected_msg,)]);
		});

		// But a signal gets prioritized instead of the messages:
		assert_ok!(XcmpQueue::send_signal(sibling_para_id.into(), ChannelSignal::Suspend));

		let taken = XcmpQueue::take_outbound_messages(130, &[]);
		assert_eq!(
			taken,
			vec![(
				sibling_para_id.into(),
				(XcmpMessageFormat::Signals, ChannelSignal::Suspend).encode()
			)]
		);
	});
}

#[test]
fn messages_page_is_sent_only_if_it_fits() {
	new_test_ext().execute_with(|| {
		let peer = ParaId::from(1000);
		let page = generate_mock_xcm_page(0, 1, XcmEncoding::Simple);
		let stored_page =
			WeakBoundedVec::<_, <Test as Config>::MaxPageSize>::try_from(page.clone())
				.expect("test page fits the storage bound");
		OutboundXcmpMessages::<Test>::insert(peer, 0, stored_page);
		OutboundXcmpStatus::<Test>::mutate(|statuses| {
			let mut details = OutboundChannelDetails::new(peer);
			details.last_index = 1;
			details.queued_bytes = page.len() as u32;
			// Otherwise the opaque notification would be sent instead when the page doesn't fit.
			details.flags.notice_concatenated_opaque_versioned_xcm_notification_sent();
			statuses.try_push(details).expect("one channel fits");
		});

		// The channel is one byte short of fitting the page.
		open_opaque_notification_test_channel(peer, page.len() as u32 - 1, 0);
		let status = <Test as Config>::ChannelInfo::get_channel_status(peer);
		assert!(matches!(status, ChannelStatus::Ready(now, _) if now == page.len() - 1));

		assert!(XcmpQueue::take_outbound_messages(1, &[]).is_empty());
		assert_eq!(&OutboundXcmpMessages::<Test>::get(peer, 0)[..], page.as_slice());
		let after = get_outbound_status(peer).expect("open channel remains");
		assert_eq!((after.first_index, after.last_index), (0, 1));
		assert_eq!(after.queued_bytes, page.len() as u32);

		// The channel has exactly enough space left for the page.
		open_opaque_notification_test_channel(peer, page.len() as u32, 0);
		let status = <Test as Config>::ChannelInfo::get_channel_status(peer);
		assert!(matches!(status, ChannelStatus::Ready(now, _) if now == page.len()));

		assert_eq!(XcmpQueue::take_outbound_messages(1, &[]), vec![(peer, page)]);
		assert!(OutboundXcmpMessages::<Test>::get(peer, 0).is_empty());
		let after = get_outbound_status(peer).expect("open channel remains");
		assert_eq!((after.first_index, after.last_index), (0, 0));
		assert_eq!(after.queued_bytes, 0);
	});
}

#[test]
fn signals_page_is_sent_only_if_it_fits() {
	new_test_ext().execute_with(|| {
		let peer = ParaId::from(1000);
		let signal_page = (XcmpMessageFormat::Signals, ChannelSignal::Suspend).encode();
		assert_ok!(XcmpQueue::send_signal(peer, ChannelSignal::Suspend));

		// The channel is one byte short of fitting the signal page.
		open_opaque_notification_test_channel(peer, signal_page.len() as u32 - 1, 0);
		let status = <Test as Config>::ChannelInfo::get_channel_status(peer);
		assert!(matches!(status, ChannelStatus::Ready(now, _) if now == signal_page.len() - 1));

		// Signals are expected to always fit, so this triggers a defensive failure, which panics
		// only when debug assertions are enabled.
		if let Ok(res) = std::panic::catch_unwind(|| XcmpQueue::take_outbound_messages(1, &[])) {
			assert_eq!(res, vec![]);
		}
		let after = get_outbound_status(peer).expect("open channel remains");
		assert!(after.signals_exist);

		// The channel has exactly enough space left for the signal page.
		open_opaque_notification_test_channel(peer, signal_page.len() as u32, 0);
		let status = <Test as Config>::ChannelInfo::get_channel_status(peer);
		assert!(matches!(status, ChannelStatus::Ready(now, _) if now == signal_page.len()));

		assert_eq!(XcmpQueue::take_outbound_messages(1, &[]), vec![(peer, signal_page)]);
		assert!(SignalMessages::<Test>::get(peer).is_empty());
		let after = get_outbound_status(peer).expect("open channel remains");
		assert!(!after.signals_exist);
	});
}

#[test]
fn maybe_double_encoded_versioned_xcm_works() {
	// pre conditions
	assert_eq!(VersionedXcm::<()>::V3(Default::default()).encode(), &[3, 0]);
	assert_eq!(VersionedXcm::<()>::V4(Default::default()).encode(), &[4, 0]);
	assert_eq!(VersionedXcm::<()>::V5(Default::default()).encode(), &[5, 0]);
}

// Now also testing a page instead of just concat messages.
#[test]
fn maybe_double_encoded_versioned_xcm_decode_page_works() {
	let page = mk_page();

	let newer_xcm_version = xcm::prelude::XCM_VERSION;
	let older_xcm_version = newer_xcm_version - 1;

	// Now try to decode the page.
	let input = &mut &page[..];
	for i in 0..100 {
		match (i % 2, VersionedXcm::<()>::decode(input)) {
			(0, Ok(xcm)) => {
				assert_eq!(xcm, versioned_xcm(older_xcm_version));
			},
			(1, Ok(xcm)) => {
				assert_eq!(xcm, versioned_xcm(newer_xcm_version));
			},
			unexpected => unreachable!("{:?}", unexpected),
		}
	}

	assert_eq!(input.remaining_len(), Ok(Some(0)), "All data consumed");
}

/// Check that `take_first_concatenated_xcm` correctly splits a page into its XCMs.
#[test]
fn take_first_concatenated_xcm_works() {
	let page = mk_page();
	let input = &mut &page[..];

	let newer_xcm_version = xcm::prelude::XCM_VERSION;
	let older_xcm_version = newer_xcm_version - 1;

	for i in 0..100 {
		let xcm = XcmpQueue::take_first_concatenated_xcm(input, &mut WeightMeter::new()).unwrap();
		match i % 2 {
			0 => {
				assert_eq!(xcm.to_vec(), versioned_xcm(older_xcm_version).encode());
			},
			1 => {
				assert_eq!(xcm.to_vec(), versioned_xcm(newer_xcm_version).encode());
			},
			unexpected => unreachable!("{:?}", unexpected),
		}
	}
	assert_eq!(input.remaining_len(), Ok(Some(0)), "All data consumed");
}

/// A message that is not too deeply nested will be accepted by `take_first_concatenated_xcm`.
#[test]
fn take_first_concatenated_xcm_good_recursion_depth_works() {
	let mut good = Xcm::<()>(vec![ClearOrigin]);
	for _ in 0..MAX_XCM_DECODE_DEPTH - 1 {
		good = Xcm(vec![SetAppendix(good)]);
	}
	let good = VersionedXcm::from(good);

	let page = good.encode();
	assert_ok!(XcmpQueue::take_first_concatenated_xcm(&mut &page[..], &mut WeightMeter::new()));
}

/// A message that is too deeply nested will be rejected by `take_first_concatenated_xcm`.
#[test]
fn take_first_concatenated_xcm_checks_decoding_depth() {
	let mut bad = Xcm::<()>(vec![ClearOrigin]);
	for _ in 0..MAX_XCM_DECODE_DEPTH {
		bad = Xcm(vec![SetAppendix(bad)]);
	}
	let bad = VersionedXcm::from(bad);

	let page = bad.encode();
	assert_eq!(
		XcmpQueue::take_first_concatenated_xcm(&mut &page[..], &mut WeightMeter::new()),
		Err(TakeXcmError::InvalidData)
	);
}

fn test_take_first_concatenated_xcms(xcm_encoding: XcmEncoding) {
	// Should return correctly when can't fill a full batch
	let page = generate_mock_xcm_page(0, 9, xcm_encoding);
	let xcms = encode_xcm_batch(generate_mock_xcm_batch(0, 9), XcmEncoding::Simple);
	let data = &mut &page[1..];
	assert_eq!(
		XcmpQueue::take_first_concatenated_xcms(data, xcm_encoding, 5, &mut WeightMeter::new()),
		Ok(xcms[0..5].iter().map(|xcm| xcm.as_bounded_slice()).collect())
	);
	assert_eq!(
		XcmpQueue::take_first_concatenated_xcms(data, xcm_encoding, 5, &mut WeightMeter::new()),
		Ok(xcms[5..9].iter().map(|xcm| xcm.as_bounded_slice()).collect())
	);

	// Should return partial batch on error
	let mut page = generate_mock_xcm_page(0, 5, xcm_encoding);
	match xcm_encoding {
		XcmEncoding::Simple => {
			// Claim that an XCM with version 100 should follow, even if version 100 doesn't exist.
			page.push(100);
		},
		XcmEncoding::Double => {
			// Claim that an 1 byte XCM should follow, even if it doesn't.
			page.extend(Compact::<u32>::from(1).encode());
		},
	}
	assert_eq!(
		XcmpQueue::take_first_concatenated_xcms(
			&mut &page[1..],
			xcm_encoding,
			10,
			&mut WeightMeter::new()
		),
		Err((
			TakeXcmError::InvalidData,
			xcms[0..5].iter().map(|xcm| xcm.as_bounded_slice()).collect()
		))
	);
}

#[test]
fn take_first_concatenated_xcms_works() {
	test_take_first_concatenated_xcms(XcmEncoding::Simple);
	test_take_first_concatenated_xcms(XcmEncoding::Double);
}

#[test]
fn lazy_migration_works() {
	use crate::migration::v3::*;

	new_test_ext().execute_with(|| {
		EnqueuedMessages::set(vec![]);
		let _g = StorageNoopGuard::default(); // No storage is leaked.

		let mut channels = vec![];
		for i in 0..20 {
			let para = ParaId::from(i);
			let mut message_metadata = vec![];
			for block in 0..30 {
				message_metadata.push((block, XcmpMessageFormat::ConcatenatedVersionedXcm));
				InboundXcmpMessages::<Test>::insert(para, block, vec![(i + block) as u8]);
			}

			channels.push(InboundChannelDetails {
				sender: para,
				state: InboundState::Ok,
				message_metadata,
			});
		}
		InboundXcmpStatus::<Test>::set(Some(channels));

		for para in 0..20u32 {
			assert_eq!(InboundXcmpStatus::<Test>::get().unwrap().len() as u32, 20 - para);
			assert_eq!(InboundXcmpMessages::<Test>::iter_prefix(ParaId::from(para)).count(), 30);

			for block in 0..30 {
				XcmpQueue::on_idle(0u32.into(), Weight::MAX);
				assert_eq!(
					EnqueuedMessages::get(),
					vec![(para.into(), vec![(29 - block + para) as u8])]
				);
				EnqueuedMessages::set(vec![]);
			}
			// One more to jump to the next channel:
			XcmpQueue::on_idle(0u32.into(), Weight::MAX);

			assert_eq!(InboundXcmpStatus::<Test>::get().unwrap().len() as u32, 20 - para - 1);
			assert_eq!(InboundXcmpMessages::<Test>::iter_prefix(ParaId::from(para)).count(), 0);
		}
		// One more for the cleanup:
		XcmpQueue::on_idle(0u32.into(), Weight::MAX);

		assert!(!InboundXcmpStatus::<Test>::exists());
		assert_eq!(InboundXcmpMessages::<Test>::iter().count(), 0);
		EnqueuedMessages::set(vec![]);
	});
}

#[test]
fn lazy_migration_noop_when_out_of_weight() {
	use crate::migration::v3::*;
	assert!(!XcmpQueue::on_idle_weight().is_zero(), "pre condition");

	new_test_ext().execute_with(|| {
		let _g = StorageNoopGuard::default(); // No storage is leaked.
		let block = 5;
		let para = ParaId::from(4);
		let message_metadata = vec![(block, XcmpMessageFormat::ConcatenatedVersionedXcm)];

		InboundXcmpMessages::<Test>::insert(para, block, vec![123u8]);
		InboundXcmpStatus::<Test>::set(Some(vec![InboundChannelDetails {
			sender: para,
			state: InboundState::Ok,
			message_metadata,
		}]));

		// Hypothetically, it would do something with enough weight limit:
		hypothetically!({
			XcmpQueue::on_idle(0u32.into(), Weight::MAX);
			assert_eq!(EnqueuedMessages::get(), vec![(para, vec![123u8])]);
		});
		// But does not, since the limit is zero:
		assert_storage_noop!({ XcmpQueue::on_idle(0u32.into(), Weight::zero()) });

		InboundXcmpMessages::<Test>::remove(para, block);
		InboundXcmpStatus::<Test>::kill();
	});
}

#[test]
fn xcmp_queue_send_xcm_works() {
	new_test_ext().execute_with(|| {
		let sibling_para_id = ParaId::from(12345);
		let dest: Location = (Parent, Parachain(sibling_para_id.into())).into();
		let msg = Xcm(vec![ClearOrigin]);

		// try to send without opened HRMP channel to the sibling_para_id
		assert_eq!(
			send_xcm::<XcmpQueue>(dest.clone(), msg.clone()),
			Err(SendError::Transport("NoChannel")),
		);

		// open HRMP channel to the sibling_para_id
		ParachainSystem::open_outbound_hrmp_channel_for_benchmarks_or_tests(sibling_para_id);

		// check empty outbound queue
		assert!(XcmpQueue::take_outbound_messages(usize::MAX, &[]).is_empty());

		// now send works
		assert_ok!(send_xcm::<XcmpQueue>(dest, msg));

		// check outbound queue contains message/page for sibling_para_id
		assert!(XcmpQueue::take_outbound_messages(usize::MAX, &[])
			.iter()
			.any(|(para_id, _)| para_id == &sibling_para_id));
	})
}

#[test]
fn xcmp_queue_send_too_big_xcm_fails() {
	new_test_ext().execute_with(|| {
		let sibling_para_id = ParaId::from(12345);
		let dest = (Parent, Parachain(sibling_para_id.into())).into();

		let max_message_size = 100_u32;

		// open HRMP channel to the sibling_para_id with a set `max_message_size`
		ParachainSystem::open_custom_outbound_hrmp_channel_for_benchmarks_or_tests(
			sibling_para_id,
			cumulus_primitives_core::AbridgedHrmpChannel {
				max_message_size,
				max_capacity: 10,
				max_total_size: 10_000_000_u32,
				msg_count: 0,
				total_size: 0,
				mqc_head: None,
			},
		);

		// Message is crafted to exceed `max_message_size`
		let mut message = Xcm::builder_unsafe();
		for _ in 0..97 {
			message = message.clear_origin();
		}
		let message = message.build();
		let encoded_message_size = message.encode().len();
		let versioned_size = 1; // VersionedXcm enum is added by `send_xcm` and it add one additional byte
		assert_eq!(encoded_message_size, max_message_size as usize - versioned_size);

		// check empty outbound queue
		assert!(XcmpQueue::take_outbound_messages(usize::MAX, &[]).is_empty());

		// Message is too big because after adding the VersionedXcm enum, it would reach
		// `max_message_size` Then, adding the format, which is the worst case scenario in which a
		// new page is needed, would get it over the limit
		assert_eq!(send_xcm::<XcmpQueue>(dest, message), Err(SendError::Transport("TooBig")),);

		// outbound queue is still empty
		assert!(XcmpQueue::take_outbound_messages(usize::MAX, &[]).is_empty());
	});
}

fn open_opaque_notification_test_channel(peer: ParaId, free_bytes: u32, msg_count: u32) {
	ParachainSystem::open_custom_outbound_hrmp_channel_for_benchmarks_or_tests(
		peer,
		cumulus_primitives_core::AbridgedHrmpChannel {
			max_capacity: 8,
			max_total_size: 32,
			max_message_size: 32,
			msg_count,
			total_size: 32 - free_bytes,
			mqc_head: None,
		},
	);
}

const OPAQUE_NOTIFICATION_SENT: OutboundChannelFlags =
	OutboundChannelFlags::CONCATENATED_OPAQUE_VERSIONED_XCM_NOTIFICATION_SENT;

#[test]
fn opaque_notification_waits_without_byte_capacity() {
	new_test_ext().execute_with(|| {
		let peer = ParaId::from(1000);
		// A free message slot does not make a byte-full channel usable.
		open_opaque_notification_test_channel(peer, 0, 1);
		let status = <Test as Config>::ChannelInfo::get_channel_status(peer);
		assert!(matches!(status, ChannelStatus::Ready(0, 32)));
		assert_ok!(OutboundXcmpStatus::<Test>::try_append(OutboundChannelDetails::new(peer)));

		let output = XcmpQueue::take_outbound_messages(1, &[]);
		let flags = get_outbound_status(peer).expect("open channel remains").flags;
		let sent = flags.contains(OPAQUE_NOTIFICATION_SENT);
		assert!(output.is_empty(), "byte-full channel exported {output:?}, SENT = {sent}");
		assert!(!sent);
		assert!(flags.should_send_concatenated_opaque_versioned_xcm_notification());

		open_opaque_notification_test_channel(peer, 32, 0);
		assert_eq!(
			XcmpQueue::take_outbound_messages(1, &[]),
			vec![(peer, ConcatenatedOpaqueVersionedXcm.encode())],
		);
		let flags = get_outbound_status(peer).expect("open channel remains").flags;
		assert!(flags.contains(OPAQUE_NOTIFICATION_SENT));
		assert!(XcmpQueue::take_outbound_messages(1, &[]).is_empty());
	});
}

#[test]
fn opaque_notification_sends_on_exact_fit_only_once() {
	new_test_ext().execute_with(|| {
		let peer = ParaId::from(1000);
		let notification = ConcatenatedOpaqueVersionedXcm.encode();
		let exact_fit = notification.len();
		// Unlike queued pages, the notification does not need spare bytes after export.
		open_opaque_notification_test_channel(peer, exact_fit as u32, 1);
		let status = <Test as Config>::ChannelInfo::get_channel_status(peer);
		assert!(matches!(status, ChannelStatus::Ready(now, 32) if now == exact_fit));
		assert_ok!(OutboundXcmpStatus::<Test>::try_append(OutboundChannelDetails::new(peer)));

		assert_eq!(XcmpQueue::take_outbound_messages(1, &[]), vec![(peer, notification)]);
		let flags = get_outbound_status(peer).expect("open channel remains").flags;
		assert!(flags.contains(OPAQUE_NOTIFICATION_SENT));
		assert!(!flags.should_send_concatenated_opaque_versioned_xcm_notification());

		open_opaque_notification_test_channel(peer, 32, 0);
		assert!(XcmpQueue::take_outbound_messages(1, &[]).is_empty());
		let flags = get_outbound_status(peer).expect("open channel remains").flags;
		assert!(flags.contains(OPAQUE_NOTIFICATION_SENT));
		assert!(XcmpQueue::take_outbound_messages(1, &[]).is_empty());
	});
}

#[test]
fn opaque_notification_waits_when_message_slots_are_full() {
	new_test_ext().execute_with(|| {
		let peer = ParaId::from(1000);
		// Spare bytes do not help when all message slots are occupied.
		open_opaque_notification_test_channel(peer, 24, 8);
		let status = <Test as Config>::ChannelInfo::get_channel_status(peer);
		assert!(matches!(status, ChannelStatus::Full));
		assert_ok!(OutboundXcmpStatus::<Test>::try_append(OutboundChannelDetails::new(peer)));

		assert!(XcmpQueue::take_outbound_messages(1, &[]).is_empty());
		let flags = get_outbound_status(peer).expect("open channel remains").flags;
		assert!(!flags.contains(OPAQUE_NOTIFICATION_SENT));
		assert!(flags.should_send_concatenated_opaque_versioned_xcm_notification());

		open_opaque_notification_test_channel(peer, 32, 0);
		assert_eq!(
			XcmpQueue::take_outbound_messages(1, &[]),
			vec![(peer, ConcatenatedOpaqueVersionedXcm.encode())],
		);
		let flags = get_outbound_status(peer).expect("open channel remains").flags;
		assert!(flags.contains(OPAQUE_NOTIFICATION_SENT));
		assert!(XcmpQueue::take_outbound_messages(1, &[]).is_empty());
	});
}

#[test]
fn opaque_notification_waits_when_queued_page_does_not_fit() {
	new_test_ext().execute_with(|| {
		let peer = ParaId::from(1000);
		// Byte-full with free message slots: Ready(0, 32).
		open_opaque_notification_test_channel(peer, 0, 1);

		let page = generate_mock_xcm_page(0, 1, XcmEncoding::Simple);
		let stored_page =
			WeakBoundedVec::<_, <Test as Config>::MaxPageSize>::try_from(page.clone())
				.expect("test page fits the storage bound");
		OutboundXcmpMessages::<Test>::insert(peer, 0, stored_page);
		OutboundXcmpStatus::<Test>::mutate(|statuses| {
			let mut details = OutboundChannelDetails::new(peer);
			details.last_index = 1;
			details.queued_bytes = page.len() as u32;
			statuses.try_push(details).expect("one channel fits");
		});
		let sent = OutboundChannelFlags::CONCATENATED_OPAQUE_VERSIONED_XCM_NOTIFICATION_SENT;

		let output = XcmpQueue::take_outbound_messages(1, &[]);
		assert!(output.is_empty(), "byte-full channel exported {output:?}");
		let after = get_outbound_status(peer).expect("open channel remains");
		assert!(!after.flags.contains(sent));
		assert_eq!((after.first_index, after.last_index), (0, 1));
		assert_eq!(after.queued_bytes, page.len() as u32);
		assert_eq!(&OutboundXcmpMessages::<Test>::get(peer, 0)[..], page.as_slice());

		// With capacity restored, the queued page must go first.
		open_opaque_notification_test_channel(peer, 32, 0);
		assert_eq!(XcmpQueue::take_outbound_messages(1, &[]), vec![(peer, page)]);
		let after = get_outbound_status(peer).expect("open channel remains");
		assert!(!after.flags.contains(sent));

		assert_eq!(
			XcmpQueue::take_outbound_messages(1, &[]),
			vec![(peer, ConcatenatedOpaqueVersionedXcm.encode())],
		);
		assert!(XcmpQueue::take_outbound_messages(1, &[]).is_empty());
	});
}

#[test]
fn concatenated_opaque_version_xcm_negotiation_works() {
	new_test_ext().execute_with(|| {
		let sibling_para_id = ParaId::from(1000);
		// open HRMP channel to the sibling_para_id
		ParachainSystem::open_outbound_hrmp_channel_for_benchmarks_or_tests(sibling_para_id);

		let dest: Location = (Parent, Parachain(sibling_para_id.into())).into();
		let msg = Xcm::<()>(vec![ClearOrigin]);

		// If there is a message in the queue, the notification is not sent
		assert_ok!(send_xcm::<XcmpQueue>(dest.clone(), msg.clone()));
		assert_eq!(
			XcmpQueue::take_outbound_messages(usize::MAX, &[]),
			vec![(
				sibling_para_id,
				[ConcatenatedVersionedXcm.encode(), VersionedXcm::V5(msg.clone()).encode()]
					.concat()
			)]
		);

		// The queue is empty. The notification should be sent.
		assert_eq!(
			XcmpQueue::take_outbound_messages(usize::MAX, &[]),
			vec![(sibling_para_id, ConcatenatedOpaqueVersionedXcm.encode())]
		);

		// The notification should not be sent again
		assert!(XcmpQueue::take_outbound_messages(usize::MAX, &[]).is_empty());

		// The recipient parachain still uses the `ConcatenatedVersionedXcm`.
		let page = generate_mock_xcm_page(0, 1, XcmEncoding::Simple);
		XcmpQueue::handle_xcmp_messages(once((1000.into(), 1, page.as_slice())), Weight::MAX);
		// The next message is still sent using the `ConcatenatedVersionedXcm` format.
		assert_ok!(send_xcm::<XcmpQueue>(dest.clone(), msg.clone()));
		assert_eq!(
			XcmpQueue::take_outbound_messages(usize::MAX, &[]),
			vec![(
				sibling_para_id,
				[ConcatenatedVersionedXcm.encode(), VersionedXcm::V5(msg.clone()).encode()]
					.concat()
			)]
		);

		// The recipient switched to using `ConcatenatedOpaqueVersionedXcm`
		let page = generate_mock_xcm_page(0, 0, XcmEncoding::Double);
		XcmpQueue::handle_xcmp_messages(once((1000.into(), 1, page.as_slice())), Weight::MAX);
		// The next message is sent using the `ConcatenatedOpaqueVersionedXcm` format.
		assert_ok!(send_xcm::<XcmpQueue>(dest, msg.clone()));
		assert_eq!(
			XcmpQueue::take_outbound_messages(usize::MAX, &[]),
			vec![(
				sibling_para_id,
				[ConcatenatedOpaqueVersionedXcm.encode(), VersionedXcm::V5(msg).encode().encode()]
					.concat()
			)]
		);
	})
}

#[test]
fn verify_fee_factor_increase_and_decrease() {
	use cumulus_primitives_core::AbridgedHrmpChannel;
	use sp_runtime::FixedU128;

	let sibling_para_id = ParaId::from(12345);
	let destination: Location = (Parent, Parachain(sibling_para_id.into())).into();
	let xcm = Xcm(vec![ClearOrigin; 100]);
	let versioned_xcm = VersionedXcm::from(xcm.clone());
	let mut xcmp_message = XcmpMessageFormat::ConcatenatedVersionedXcm.encode();
	xcmp_message.extend(versioned_xcm.encode());

	new_test_ext().execute_with(|| {
		let initial = Pallet::<Test>::MIN_FEE_FACTOR;
		assert_eq!(Pallet::<Test>::get_fee_factor(sibling_para_id), initial);

		// Open channel so messages can actually be sent
		ParachainSystem::open_custom_outbound_hrmp_channel_for_benchmarks_or_tests(
			sibling_para_id,
			AbridgedHrmpChannel {
				max_capacity: 10,
				max_total_size: 1000,
				max_message_size: 104,
				msg_count: 0,
				total_size: 0,
				mqc_head: None,
			},
		);

		// Fee factor is only increased in `send_fragment`, which is called by `send_xcm`.
		// When queue is not congested, fee factor doesn't change.
		assert_ok!(send_xcm::<XcmpQueue>(destination.clone(), xcm.clone())); // Size 104
		assert_ok!(send_xcm::<XcmpQueue>(destination.clone(), xcm.clone())); // Size 208
		assert_ok!(send_xcm::<XcmpQueue>(destination.clone(), xcm.clone())); // Size 312
		assert_ok!(send_xcm::<XcmpQueue>(destination.clone(), xcm.clone())); // Size 416
		assert_eq!(DeliveryFeeFactor::<Test>::get(sibling_para_id), initial);

		// Sending the message right now is cheap
		let (_, delivery_fees) = validate_send::<XcmpQueue>(destination.clone(), xcm.clone())
			.expect("message can be sent; qed");
		let Fungible(delivery_fee_amount) = delivery_fees.inner()[0].fun else {
			unreachable!("asset is fungible; qed");
		};
		assert_eq!(delivery_fee_amount, 402_000_000);

		let smaller_xcm = Xcm(vec![ClearOrigin; 30]);

		// When we get to half of `max_total_size`, because `THRESHOLD_FACTOR` is 2,
		// then the fee factor starts to increase.
		assert_ok!(send_xcm::<XcmpQueue>(destination.clone(), xcm.clone())); // Size 520
		assert_eq!(DeliveryFeeFactor::<Test>::get(sibling_para_id), FixedU128::from_float(1.05));

		for _ in 0..12 {
			// We finish at size 929
			assert_ok!(send_xcm::<XcmpQueue>(destination.clone(), smaller_xcm.clone()));
		}
		assert!(DeliveryFeeFactor::<Test>::get(sibling_para_id) > FixedU128::from_float(1.88));

		// Sending the message right now is expensive
		let (_, delivery_fees) = validate_send::<XcmpQueue>(destination.clone(), xcm.clone())
			.expect("message can be sent; qed");
		let Fungible(delivery_fee_amount) = delivery_fees.inner()[0].fun else {
			unreachable!("asset is fungible; qed");
		};
		assert_eq!(delivery_fee_amount, 758_030_955);

		// Fee factor only decreases in `take_outbound_messages`
		for _ in 0..5 {
			// We take 5 100 byte pages
			XcmpQueue::take_outbound_messages(1, &[]);
		}
		assert!(DeliveryFeeFactor::<Test>::get(sibling_para_id) < FixedU128::from_float(1.72));
		XcmpQueue::take_outbound_messages(1, &[]);
		assert!(DeliveryFeeFactor::<Test>::get(sibling_para_id) < FixedU128::from_float(1.63));
	});
}

#[test]
fn get_messages_works() {
	new_test_ext().execute_with(|| {
		let sibling_para_id = ParaId::from(2001);
		ParachainSystem::open_outbound_hrmp_channel_for_benchmarks_or_tests(sibling_para_id);
		let destination: Location = (Parent, Parachain(sibling_para_id.into())).into();
		let other_sibling_para_id = ParaId::from(2002);
		let other_destination: Location = (Parent, Parachain(other_sibling_para_id.into())).into();
		let message = Xcm(vec![ClearOrigin]);
		assert_ok!(send_xcm::<XcmpQueue>(destination.clone(), message.clone()));
		assert_ok!(send_xcm::<XcmpQueue>(destination.clone(), message.clone()));
		assert_ok!(send_xcm::<XcmpQueue>(destination.clone(), message.clone()));
		ParachainSystem::open_outbound_hrmp_channel_for_benchmarks_or_tests(other_sibling_para_id);
		assert_ok!(send_xcm::<XcmpQueue>(other_destination.clone(), message.clone()));
		assert_ok!(send_xcm::<XcmpQueue>(other_destination.clone(), message));
		let queued_messages = XcmpQueue::get_messages();
		assert_eq!(
			queued_messages,
			vec![
				(
					VersionedLocation::from(other_destination),
					vec![
						VersionedXcm::from(Xcm(vec![ClearOrigin])),
						VersionedXcm::from(Xcm(vec![ClearOrigin])),
					],
				),
				(
					VersionedLocation::from(destination),
					vec![
						VersionedXcm::from(Xcm(vec![ClearOrigin])),
						VersionedXcm::from(Xcm(vec![ClearOrigin])),
						VersionedXcm::from(Xcm(vec![ClearOrigin])),
					],
				),
			],
		);
	});
}

/// We try to send a fragment that will not fit into the currently active page. This should
/// therefore not modify the current page but instead create a new one.
#[test]
fn page_not_modified_when_fragment_does_not_fit() {
	new_test_ext().execute_with(|| {
		let sibling = ParaId::from(2001);
		ParachainSystem::open_outbound_hrmp_channel_for_benchmarks_or_tests(sibling);

		let destination: Location = (Parent, Parachain(sibling.into())).into();
		let message = Xcm(vec![ClearOrigin; MAX_INSTRUCTIONS_TO_DECODE as usize]);

		loop {
			let old_page_zero = OutboundXcmpMessages::<Test>::get(sibling, 0);
			assert_ok!(send_xcm::<XcmpQueue>(destination.clone(), message.clone()));

			// If a new page was created by this send_xcm call, then page_zero was not also
			// modified:
			let num_pages = OutboundXcmpMessages::<Test>::iter_prefix(sibling).count();
			if num_pages == 2 {
				let new_page_zero = OutboundXcmpMessages::<Test>::get(sibling, 0);
				assert_eq!(old_page_zero, new_page_zero);
				break;
			} else if num_pages > 2 {
				panic!("Too many pages created");
			}
		}
	});
}

fn actual_queued_bytes(para: ParaId, status: &OutboundChannelDetails) -> u32 {
	(status.first_index..status.last_index)
		.map(|i| OutboundXcmpMessages::<Test>::get(para, i).len() as u32)
		.sum()
}

fn status_for(para: ParaId) -> OutboundChannelDetails {
	OutboundXcmpStatus::<Test>::get()
		.into_iter()
		.find(|s| s.recipient == para)
		.expect("channel exists")
}

#[test]
fn queued_bytes_tracks_send_and_take() {
	new_test_ext().execute_with(|| {
		let sibling = ParaId::from(2001);
		ParachainSystem::open_outbound_hrmp_channel_for_benchmarks_or_tests(sibling);
		let destination: Location = (Parent, Parachain(sibling.into())).into();
		let message = Xcm(vec![ClearOrigin]);

		for _ in 0..5 {
			assert_ok!(send_xcm::<XcmpQueue>(destination.clone(), message.clone()));
			let status = status_for(sibling);
			assert_eq!(status.queued_bytes, actual_queued_bytes(sibling, &status));
		}

		while !XcmpQueue::take_outbound_messages(1, &[]).is_empty() {
			if let Some(status) =
				OutboundXcmpStatus::<Test>::get().into_iter().find(|s| s.recipient == sibling)
			{
				assert_eq!(status.queued_bytes, actual_queued_bytes(sibling, &status));
			}
		}

		let drained = status_for(sibling);
		assert_eq!(drained.first_index, 0);
		assert_eq!(drained.last_index, 0);
		assert_eq!(drained.queued_bytes, 0);
	});
}
