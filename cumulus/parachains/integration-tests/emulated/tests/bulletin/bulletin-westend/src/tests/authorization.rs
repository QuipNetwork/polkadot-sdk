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

//! Storage authorization on Bulletin Westend over XCM.

use codec::Encode;
use cumulus_primitives_core::AggregateMessageOrigin;
use emulated_integration_tests_common::xcm_helpers::xcm_transact_unpaid_execution;
use frame_support::assert_ok;
use sp_keyring::Sr25519Keyring;
use sp_runtime::AccountId32;
use westend_system_emulated_network::{
	bulletin_westend_emulated_chain::{genesis::PARA_ID as BULLETIN_PARA_ID, BulletinWestend},
	coretime_westend_emulated_chain::{
		coretime_westend_runtime, genesis::PARA_ID as CORETIME_PARA_ID, CoretimeWestend,
	},
	people_westend_emulated_chain::{
		genesis::PARA_ID as PEOPLE_PARA_ID, people_westend_runtime, PeopleWestend,
	},
	WestendMockNet,
};
use xcm::{latest::prelude::*, VersionedXcm};
use xcm_emulator::{assert_expected_events, Chain, Network, TestExt};

type BulletinWestendNet = BulletinWestend<WestendMockNet>;
type CoretimeWestendNet = CoretimeWestend<WestendMockNet>;
type PeopleWestendNet = PeopleWestend<WestendMockNet>;
type TransactionStorage = bulletin_westend_runtime::TransactionStorage;

const TRANSACTION_ALLOWANCE: u32 = 2;
const BYTE_ALLOWANCE: u64 = 1024;

fn account_authorization_message(account: AccountId32) -> VersionedXcm<()> {
	let authorize_account = bulletin_westend_runtime::RuntimeCall::TransactionStorage(
		pallet_bulletin_transaction_storage::Call::<bulletin_westend_runtime::Runtime>::authorize_account {
			who: account,
			transactions: TRANSACTION_ALLOWANCE,
			bytes: BYTE_ALLOWANCE,
		},
	);
	xcm_transact_unpaid_execution(authorize_account.encode().into(), OriginKind::Xcm)
}

/// People Westend grants storage authorizations on Bulletin Westend. The Bulletin runtime tests
/// check this rule with an origin that the test constructs. This test sends the message from the
/// People Westend runtime, so it also fails when the two runtimes disagree on the call encoding,
/// the barrier or the origin conversion.
#[test]
fn people_chain_account_authorization() {
	WestendMockNet::reset();
	let account = Sr25519Keyring::Ferdie.to_account_id();

	BulletinWestendNet::execute_with(|| {
		assert_eq!(
			TransactionStorage::account_authorization_extent(account.clone()),
			Default::default()
		);
	});

	PeopleWestendNet::execute_with(|| {
		type RuntimeEvent = <PeopleWestendNet as Chain>::RuntimeEvent;

		assert_ok!(people_westend_runtime::PolkadotXcm::send(
			<PeopleWestendNet as Chain>::RuntimeOrigin::root(),
			Box::new(Location::new(1, [Parachain(BULLETIN_PARA_ID)]).into()),
			Box::new(account_authorization_message(account.clone())),
		));
		assert_expected_events!(
			PeopleWestendNet,
			vec![RuntimeEvent::PolkadotXcm(pallet_xcm::Event::Sent { .. }) => {},]
		);
	});

	BulletinWestendNet::execute_with(|| {
		type RuntimeEvent = <BulletinWestendNet as Chain>::RuntimeEvent;

		assert_expected_events!(
			BulletinWestendNet,
			vec![
				RuntimeEvent::TransactionStorage(
					pallet_bulletin_transaction_storage::Event::AccountAuthorized {
						who, transactions, bytes,
					}
				) => {
					who: *who == account,
					transactions: *transactions == TRANSACTION_ALLOWANCE,
					bytes: *bytes == BYTE_ALLOWANCE,
				},
				RuntimeEvent::MessageQueue(pallet_message_queue::Event::Processed {
					origin, success: true, ..
				}) => {
					origin: *origin == AggregateMessageOrigin::Sibling(PEOPLE_PARA_ID.into()),
				},
			]
		);

		let extent = TransactionStorage::account_authorization_extent(account);
		assert_eq!(extent.transactions_allowance, TRANSACTION_ALLOWANCE);
		assert_eq!(extent.bytes_allowance, BYTE_ALLOWANCE);
	});
}

/// Storage authorizations decide who can store data on Bulletin Westend. Over XCM only the chains
/// in `AllowedParachainIds` grant them, and that list contains People Westend alone. Coretime
/// Westend is a system chain outside the list, so the same message from it must not authorize the
/// account.
#[test]
fn coretime_chain_account_authorization_rejection() {
	WestendMockNet::reset();
	let account = Sr25519Keyring::Ferdie.to_account_id();

	CoretimeWestendNet::execute_with(|| {
		assert_ok!(coretime_westend_runtime::PolkadotXcm::send(
			<CoretimeWestendNet as Chain>::RuntimeOrigin::root(),
			Box::new(Location::new(1, [Parachain(BULLETIN_PARA_ID)]).into()),
			Box::new(account_authorization_message(account.clone())),
		));
	});

	BulletinWestendNet::execute_with(|| {
		type RuntimeEvent = <BulletinWestendNet as Chain>::RuntimeEvent;

		assert_expected_events!(
			BulletinWestendNet,
			vec![
				RuntimeEvent::MessageQueue(pallet_message_queue::Event::Processed {
					origin, success: false, ..
				}) => {
					origin: *origin == AggregateMessageOrigin::Sibling(CORETIME_PARA_ID.into()),
				},
			]
		);
		assert_eq!(TransactionStorage::account_authorization_extent(account), Default::default());
	});
}
