// Copyright (C) Parity Technologies (UK) Ltd.
// This file is part of Polkadot.

// Polkadot is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// Polkadot is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with Polkadot.  If not, see <http://www.gnu.org/licenses/>.

//! Tests that run XCM messages through the real message queue, `ProcessXcmMessage` and
//! `XcmExecutor`.

use crate::{
	mock::*,
	tests::{ALICE, BOB},
};
use codec::Encode;
use frame_support::{
	assert_ok,
	traits::{EnqueueMessage, ServiceQueues},
	weights::Weight,
	BoundedSlice,
};
use polkadot_parachain_primitives::primitives::Id as ParaId;
use sp_runtime::traits::{AccountIdConversion, Dispatchable};
use xcm::{prelude::*, VersionedXcm};
use xcm_executor::traits::WeightBounds;

const SENDER_PARA_ID: u32 = 2000;
const INITIAL_BALANCE: u128 = 100_000;
const TRANSFER_AMOUNT: u128 = 10_000;

fn sender_origin() -> Junction {
	Parachain(SENDER_PARA_ID)
}

fn new_test_ext() -> sp_io::TestExternalities {
	new_test_ext_with_balances(vec![
		(ALICE, INITIAL_BALANCE),
		(BOB, INITIAL_BALANCE),
		(ParaId::from(SENDER_PARA_ID).into_account_truncating(), INITIAL_BALANCE),
	])
}

/// Enqueues a message from the sender parachain that pays BOB from the parachain's sovereign
/// account, and services the queue with too little weight, so the message is marked as
/// permanently overweight.
fn enqueue_overweight_payment_to_bob() {
	let message = Xcm::<RuntimeCall>(vec![
		WithdrawAsset((Here, TRANSFER_AMOUNT).into()),
		buy_execution((Here, TRANSFER_AMOUNT)),
		DepositAsset {
			assets: AllCounted(1).into(),
			beneficiary: AccountId32 { network: None, id: BOB.into() }.into(),
		},
	]);
	let encoded = VersionedXcm::from(message).encode();
	<MessageQueue as EnqueueMessage<Junction>>::enqueue_message(
		BoundedSlice::truncate_from(&encoded[..]),
		sender_origin(),
	);

	// Each instruction weighs `BaseXcmWeight`, so this is less than the message needs.
	MessageQueue::service_queues(BaseXcmWeight::get());

	assert!(all_events().iter().any(|event| matches!(
		event,
		RuntimeEvent::MessageQueue(pallet_message_queue::Event::OverweightEnqueued { .. })
	)));
	assert_eq!(Balances::free_balance(BOB), INITIAL_BALANCE);
}

fn execute_overweight_call() -> RuntimeCall {
	RuntimeCall::MessageQueue(pallet_message_queue::Call::execute_overweight {
		message_origin: sender_origin(),
		page: 0,
		index: 0,
		weight_limit: Weight::from_parts(1_000_000, 1_000_000),
	})
}

/// An `EncodedXcm::execute` call that `Transact`s `call` and, if given, expects that status.
///
/// The message is passed encoded, so every nesting level is decoded on its own and the nesting
/// is not limited by `MAX_XCM_DECODE_DEPTH`.
fn execute_transact(call: RuntimeCall, expected_status: Option<MaybeErrorCode>) -> RuntimeCall {
	let mut message = Xcm(vec![Transact {
		origin_kind: OriginKind::SovereignAccount,
		call: call.encode().into(),
		fallback_max_weight: None,
	}]);
	message.inner_mut().extend(expected_status.map(ExpectTransactStatus));
	let max_weight =
		<XcmConfig as xcm_executor::Config>::Weigher::weight(&mut message, Weight::MAX)
			.expect("message can be weighed; qed");
	RuntimeCall::EncodedXcm(pallet_encoded_xcm::Call::execute {
		message: VersionedXcm::from(message).encode(),
		max_weight,
	})
}

/// Wraps `call` in `depth` nested [`execute_transact`] calls that each expect success, so a
/// failure at any level fails the outermost call.
fn nest_in_execute(call: RuntimeCall, depth: u32) -> RuntimeCall {
	(0..depth).fold(call, |call, _| execute_transact(call, Some(MaybeErrorCode::Success)))
}

fn dispatch_as_alice(call: RuntimeCall) {
	assert_ok!(call.dispatch(RuntimeOrigin::signed(ALICE)));
}

#[test]
fn overweight_message_executes_through_nested_execute() {
	new_test_ext().execute_with(|| {
		enqueue_overweight_payment_to_bob();

		dispatch_as_alice(nest_in_execute(execute_overweight_call(), 1));

		assert!(Balances::free_balance(BOB) > INITIAL_BALANCE);
		assert!(all_events().iter().any(|event| matches!(
			event,
			RuntimeEvent::MessageQueue(pallet_message_queue::Event::Processed {
				success: true,
				..
			})
		)));
	});
}

/// Executing an overweight message from deep enough inside nested XCM executions hits the
/// recursion limit before its first instruction runs. `execute_overweight` must then fail with
/// `TemporarilyUnprocessable` and leave the message in the queue instead of dropping it.
///
/// The innermost execution expects exactly that error and every outer one expects success, so
/// the outer call succeeds only if `execute_overweight` failed that way.
#[test]
fn recursion_limit_makes_overweight_message_temporarily_unprocessable() {
	new_test_ext().execute_with(|| {
		enqueue_overweight_payment_to_bob();

		let expected_error: sp_runtime::DispatchError =
			pallet_message_queue::Error::<Test>::TemporarilyUnprocessable.into();
		let innermost =
			execute_transact(execute_overweight_call(), Some(expected_error.encode().into()));
		dispatch_as_alice(nest_in_execute(innermost, xcm::RECURSION_LIMIT as u32 - 1));

		// The failed `execute_overweight` dispatch also rolled back its own `ProcessingFailed`
		// event.
		assert!(!all_events().iter().any(|event| matches!(
			event,
			RuntimeEvent::MessageQueue(pallet_message_queue::Event::Processed { .. })
		)));
		assert_eq!(Balances::free_balance(BOB), INITIAL_BALANCE);

		// The message is still in the queue and can be executed later.
		dispatch_as_alice(execute_overweight_call());
		assert!(Balances::free_balance(BOB) > INITIAL_BALANCE);
	});
}
