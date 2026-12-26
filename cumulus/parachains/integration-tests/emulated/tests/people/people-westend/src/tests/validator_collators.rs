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

use crate::imports::*;
use codec::Encode;
use emulated_integration_tests_common::{
	collators,
	xcm_emulator::{pallet_aura, polkadot_primitives::AuthorityDiscoveryId},
};
use pallet_staking_async::OnEraStart;
use pallet_validator_collators::{CollatorDraw, DrawnCollators};
use parachains_common::{AccountId, AuraId};
use sp_externalities::ExternalitiesExt;
use sp_keyring::Sr25519Keyring;
use sp_keystore::{testing::MemoryKeystore, KeystoreExt};
use sp_staking::ServiceKind;
use westend_system_emulated_network::asset_hub_westend_emulated_chain::asset_hub_westend_runtime;

fn use_memory_keystore() {
	sp_externalities::with_externalities(|mut ext| {
		let _ = ext.register_extension(KeystoreExt::new(MemoryKeystore::new()));
	});
}

fn register_keys_on_asset_hub(who: &AccountId) -> AuraId {
	type Runtime = <AssetHubWestend as Chain>::Runtime;
	use_memory_keystore();
	let keys = asset_hub_westend_runtime::SessionKeys::generate(&who.encode(), None);
	let aura = keys.keys.aura.clone();
	assert_ok!(pallet_session::Pallet::<Runtime>::set_keys(
		<AssetHubWestend as Chain>::RuntimeOrigin::signed(who.clone()),
		keys.keys,
		keys.proof.encode(),
	));
	aura
}

fn register_keys_on_people(who: &AccountId) -> AuraId {
	type Runtime = <PeopleWestend as Chain>::Runtime;
	use_memory_keystore();
	let keys = people_westend_runtime::SessionKeys::generate(&who.encode(), None);
	let aura = keys.keys.aura.clone();
	assert_ok!(pallet_session::Pallet::<Runtime>::set_keys(
		<PeopleWestend as Chain>::RuntimeOrigin::signed(who.clone()),
		keys.keys,
		keys.proof.encode(),
	));
	aura
}

fn invulnerables() -> Vec<(AccountId, AuraId, AuthorityDiscoveryId)> {
	let mut invulnerables = collators::invulnerables();
	invulnerables.sort_by(|(a, _, _), (b, _, _)| a.cmp(b));
	invulnerables
}

#[test]
fn era_start_on_asset_hub_makes_validators_with_keys_collators_on_both_chains() {
	let alice = Sr25519Keyring::Alice.to_account_id();
	let bob = Sr25519Keyring::Bob.to_account_id();
	let charlie = Sr25519Keyring::Charlie.to_account_id();
	let validators = vec![alice.clone(), bob.clone(), charlie];
	let mut with_keys = vec![alice.clone(), bob.clone()];
	with_keys.sort();
	// The validators follow the invulnerables in drawn order.
	let expected = |drawn: &[AccountId]| {
		invulnerables()
			.into_iter()
			.map(|(who, _, _)| who)
			.chain(drawn.iter().cloned())
			.collect::<Vec<_>>()
	};
	let expected_authorities = |alice_aura: AuraId, bob_aura: AuraId| {
		let alice = alice.clone();
		move |drawn: &[AccountId]| {
			let aura_of =
				|who: &AccountId| if *who == alice { alice_aura.clone() } else { bob_aura.clone() };
			invulnerables()
				.into_iter()
				.map(|(_, aura, _)| aura)
				.chain(drawn.iter().map(aura_of))
				.collect::<Vec<_>>()
		}
	};

	// GIVEN Alice and Bob registered collator keys on both chains, Charlie did not, and root
	// removed the default cap of zero
	let asset_hub_authorities = AssetHubWestend::execute_with(|| {
		type Runtime = <AssetHubWestend as Chain>::Runtime;
		assert_ok!(pallet_validator_collators::Pallet::<Runtime>::set_max_collators(
			<AssetHubWestend as Chain>::RuntimeOrigin::root(),
			CollatorDraw::All,
		));
		expected_authorities(register_keys_on_asset_hub(&alice), register_keys_on_asset_hub(&bob))
	});
	let people_authorities = PeopleWestend::execute_with(|| {
		type Runtime = <PeopleWestend as Chain>::Runtime;
		assert_ok!(pallet_validator_collators::Pallet::<Runtime>::set_max_collators(
			<PeopleWestend as Chain>::RuntimeOrigin::root(),
			CollatorDraw::All,
		));
		expected_authorities(register_keys_on_people(&alice), register_keys_on_people(&bob))
	});
	let people_session_before = PeopleWestend::execute_with(|| {
		pallet_session::Pallet::<<PeopleWestend as Chain>::Runtime>::current_index()
	});

	let people = PeopleWestend::para_id();

	// WHEN Asset Hub starts era 1 with Alice, Bob and Charlie
	let asset_hub_session_before = AssetHubWestend::execute_with(|| {
		type RuntimeEvent = <AssetHubWestend as Chain>::RuntimeEvent;
		type Runtime = <AssetHubWestend as Chain>::Runtime;
		asset_hub_westend_runtime::staking::AnnounceValidatorSet::on_era_start(1, &validators);
		assert_expected_events!(
			AssetHubWestend,
			vec![
				RuntimeEvent::ValidatorCollators(
					pallet_validator_collators::Event::ValidatorSetReceived { era: 1, count: 3 }
				) => {},
				RuntimeEvent::ValidatorSetAnnouncer(
					pallet_validator_set_announcer::Event::AnnouncementSent { era: 1, .. }
				) => {},
			]
		);
		assert!(!<AssetHubWestend as Chain>::events().iter().any(|event| matches!(
			event,
			RuntimeEvent::ValidatorSetAnnouncer(
				pallet_validator_set_announcer::Event::AnnouncementFailed { destination, .. }
			) if *destination == people
		)));
		// AND both chains record the arrival of the set to time the report before the era end
		assert!(pallet_validator_collators::ExternalSetReceivedAt::<Runtime>::get().is_some());
		pallet_session::Pallet::<Runtime>::current_index()
	});
	PeopleWestend::execute_with(|| {
		type RuntimeEvent = <PeopleWestend as Chain>::RuntimeEvent;
		assert_expected_events!(
			PeopleWestend,
			vec![
				RuntimeEvent::ValidatorCollators(
					pallet_validator_collators::Event::ValidatorSetReceived { era: 1, count: 3 }
				) => {},
			]
		);
		type Runtime = <PeopleWestend as Chain>::Runtime;
		assert!(pallet_validator_collators::ExternalSetReceivedAt::<Runtime>::get().is_some());
	});

	// THEN after two forced rotations both chains collate with the invulnerables, Alice and Bob
	// Every `execute_with` runs one block, and the rotations run in the two blocks after the one
	// that received the set.
	AssetHubWestend::execute_with(|| {});
	AssetHubWestend::execute_with(|| {
		type Session = pallet_session::Pallet<<AssetHubWestend as Chain>::Runtime>;
		let drawn = DrawnCollators::<<AssetHubWestend as Chain>::Runtime>::get().unwrap().collators;
		let mut sorted = drawn.to_vec();
		sorted.sort();
		assert_eq!(sorted, with_keys);
		assert_eq!(Session::current_index(), asset_hub_session_before + 2);
		assert_eq!(Session::validators(), expected(&drawn));
		assert_eq!(
			pallet_aura::Authorities::<<AssetHubWestend as Chain>::Runtime>::get().into_inner(),
			asset_hub_authorities(&drawn)
		);
	});
	PeopleWestend::execute_with(|| {});
	PeopleWestend::execute_with(|| {
		type Session = pallet_session::Pallet<<PeopleWestend as Chain>::Runtime>;
		let drawn = DrawnCollators::<<PeopleWestend as Chain>::Runtime>::get().unwrap().collators;
		let mut sorted = drawn.to_vec();
		sorted.sort();
		assert_eq!(sorted, with_keys);
		assert_eq!(Session::current_index(), people_session_before + 2);
		assert_eq!(Session::validators(), expected(&drawn));
		assert_eq!(
			pallet_aura::Authorities::<<PeopleWestend as Chain>::Runtime>::get().into_inner(),
			people_authorities(&drawn)
		);
	});
}

#[test]
fn cap_on_people_draws_from_the_set_at_the_first_forced_rotation() {
	type Runtime = <PeopleWestend as Chain>::Runtime;
	type RuntimeOrigin = <PeopleWestend as Chain>::RuntimeOrigin;
	type ValidatorCollators = pallet_validator_collators::Pallet<Runtime>;
	type Session = pallet_session::Pallet<Runtime>;
	let alice = Sr25519Keyring::Alice.to_account_id();
	let bob = Sr25519Keyring::Bob.to_account_id();

	// GIVEN Alice and Bob registered collator keys and a cap of 1 set by root
	PeopleWestend::execute_with(|| {
		register_keys_on_people(&alice);
		register_keys_on_people(&bob);
		assert_ok!(ValidatorCollators::set_max_collators(
			RuntimeOrigin::root(),
			CollatorDraw::UpTo(1)
		));
	});

	// WHEN a set with both arrives
	let session_before = PeopleWestend::execute_with(|| {
		assert_ok!(ValidatorCollators::set_validators(
			RuntimeOrigin::root(),
			1,
			[alice.clone(), bob.clone()]
				.into_iter()
				.collect::<std::collections::BTreeSet<_>>()
				.try_into()
				.unwrap(),
		));
		Session::current_index()
	});

	// THEN the first forced rotation draws one of them with the randomness the pallet cached as
	// `OnSystemEvent`, which is a zero value in the emulator's relay state proof
	let drawn = PeopleWestend::execute_with(|| {
		assert_eq!(pallet_validator_collators::EpochRandomness::<Runtime>::get(), Some([0; 32]));
		let drawn = pallet_validator_collators::DrawnCollators::<Runtime>::get()
			.map(|drawn| drawn.collators.into_inner())
			.unwrap_or_default();
		assert_eq!(drawn.len(), 1);
		assert!(drawn[0] == alice || drawn[0] == bob);
		type RuntimeEvent = <PeopleWestend as Chain>::RuntimeEvent;
		assert_expected_events!(
			PeopleWestend,
			vec![
				RuntimeEvent::ValidatorCollators(
					pallet_validator_collators::Event::CollatorsDrawn {
						era: 1,
						external_len: 2,
						drawn_len: 1,
						new_external: true,
					}
				) => {},
			]
		);
		drawn
	});

	// AND after the second forced rotation only the drawn validator collates next to the
	// invulnerables
	PeopleWestend::execute_with(|| {
		let expected = invulnerables()
			.into_iter()
			.map(|(who, _, _)| who)
			.chain(drawn)
			.collect::<Vec<_>>();
		assert_eq!(Session::current_index(), session_before + 2);
		assert_eq!(Session::validators(), expected);
	});
}

#[test]
fn asset_hub_caches_the_relay_epoch_randomness_from_the_next_block() {
	type EpochRandomness =
		pallet_validator_collators::EpochRandomness<<AssetHubWestend as Chain>::Runtime>;

	// GIVEN Asset Hub has no cached relay chain epoch randomness
	AssetHubWestend::execute_with(|| EpochRandomness::kill());

	// WHEN the next block processes its relay chain state proof
	// THEN the pallet, wired as `OnSystemEvent`, caches the randomness, which is a zero value in
	// the emulator's relay state proof
	AssetHubWestend::execute_with(|| assert_eq!(EpochRandomness::get(), Some([0; 32])));
}

#[test]
fn people_reports_authored_blocks_to_asset_hub() {
	type AssetHubRuntime = <AssetHubWestend as Chain>::Runtime;
	type PeopleRuntime = <PeopleWestend as Chain>::Runtime;
	type PeopleValidatorCollators = pallet_validator_collators::Pallet<PeopleRuntime>;
	let alice = Sr25519Keyring::Alice.to_account_id();
	let bob = Sr25519Keyring::Bob.to_account_id();
	let invulnerable = invulnerables()[0].0.clone();
	let people = PeopleWestend::para_id();

	// GIVEN era 1 is active on Asset Hub with Alice and Bob exposed
	// AND each People block earns 5 points
	AssetHubWestend::execute_with(|| {
		pallet_staking_async::ActiveEra::<AssetHubRuntime>::put(
			pallet_staking_async::ActiveEraInfo { index: 1, start: Some(0) },
		);
		for who in [&alice, &bob] {
			pallet_staking_async::session_rotation::Eras::<AssetHubRuntime>::upsert_exposure(
				1,
				who,
				pallet_staking_async::Exposure { total: 1, own: 1, others: vec![] },
			);
		}
		assert_ok!(pallet_staking_async_points_converter::Pallet::<AssetHubRuntime>::set_points_per_service(
			<AssetHubWestend as Chain>::RuntimeOrigin::root(),
			people,
			ServiceKind::Collation,
			5,
		));
	});

	// AND People stores the set of Alice and Bob and draws Alice only
	// AND Alice authored 3 blocks, Bob 1 and an invulnerable 2
	// AND the next block is a report block
	// Only Alice's blocks are counted, since only Alice is drawn.
	PeopleWestend::execute_with(|| {
		assert_ok!(PeopleValidatorCollators::set_validators(
			<PeopleWestend as Chain>::RuntimeOrigin::root(),
			1,
			[alice.clone(), bob.clone()]
				.into_iter()
				.collect::<std::collections::BTreeSet<_>>()
				.try_into()
				.unwrap(),
		));
		DrawnCollators::<PeopleRuntime>::put(pallet_validator_collators::EraCollators {
			era: 1,
			collators: vec![alice.clone()].try_into().unwrap(),
		});
		let note = |who: &AccountId, blocks: u32| {
			(0..blocks).for_each(|_| {
				<PeopleValidatorCollators as pallet_authorship::EventHandler<_, _>>::note_author(
					who.clone(),
				)
			})
		};
		note(&alice, 3);
		note(&bob, 1);
		note(&invulnerable, 2);
		let next = <PeopleWestend as Chain>::System::block_number() + 1;
		assert_ok!(PeopleValidatorCollators::set_report_period(
			<PeopleWestend as Chain>::RuntimeOrigin::root(),
			next,
		));
	});

	// WHEN People reaches the report block, whose `on_poll` the emulator does not run
	PeopleWestend::execute_with(|| {
		type RuntimeEvent = <PeopleWestend as Chain>::RuntimeEvent;
		<PeopleValidatorCollators as frame_support::traits::Hooks<_>>::on_poll(
			<PeopleWestend as Chain>::System::block_number(),
			&mut frame_support::weights::WeightMeter::new(),
		);
		assert_expected_events!(
			PeopleWestend,
			vec![
				RuntimeEvent::ValidatorCollators(
					pallet_validator_collators::Event::BlocksReported { authors: 1, reported: 1 }
				) => {},
			]
		);
		assert_eq!(pallet_validator_collators::AuthoredBlocks::<PeopleRuntime>::count(), 0);
	});

	// THEN Asset Hub credits Alice's blocks with People's points per service
	// AND credits nobody else
	AssetHubWestend::execute_with(|| {
		type RuntimeEvent = <AssetHubWestend as Chain>::RuntimeEvent;
		assert_expected_events!(
			AssetHubWestend,
			vec![
				RuntimeEvent::StakingPointsConverter(
					pallet_staking_async_points_converter::Event::BlocksCredited { source, blocks: 3 }
				) => { source: *source == people, },
				RuntimeEvent::Staking(
					pallet_staking_async::Event::ServicePointsCredited {
						service: ServiceKind::Collation,
						era: 1,
						credited: 1,
						dropped: 0,
					}
				) => {},
			]
		);
		let points = pallet_staking_async::ErasRewardPoints::<AssetHubRuntime>::get(1);
		assert_eq!(points.individual.into_iter().collect::<Vec<_>>(), vec![(alice.clone(), 15)]);
		assert_eq!(points.total, 15);
		// AND they are recorded as collation points only
		let by_service = |service| {
			let points =
				pallet_staking_async::ErasRewardPointsByService::<AssetHubRuntime>::get(1, service);
			(points.total, points.individual.into_iter().collect::<Vec<_>>())
		};
		assert_eq!(by_service(ServiceKind::Collation), (15, vec![(alice, 15)]));
		assert_eq!(by_service(ServiceKind::RelayConsensus), (0, vec![]));
	});
}

#[test]
fn people_report_call_decodes_on_asset_hub() {
	// GIVEN the largest call People sends to report blocks
	type MaxEntries =
		<people_westend_runtime::Runtime as pallet_validator_collators::Config>::MaxValidators;
	let max_entries = <MaxEntries as frame_support::traits::Get<u32>>::get();
	let blocks = (0..max_entries)
		.map(|i| {
			let mut account = [0u8; 32];
			account[..4].copy_from_slice(&i.to_le_bytes());
			(AccountId::from(account), i + 1)
		})
		.collect::<Vec<_>>();
	let encoded = people_westend_runtime::ReportBlocksToAssetHub::encoded_call(&blocks);
	// WHEN Asset Hub decodes it
	let call = <asset_hub_westend_runtime::RuntimeCall as codec::Decode>::decode(&mut &encoded[..]);
	// THEN it is `report_authored_blocks` of `pallet-staking-async-points-converter` with the
	// same entries
	match call {
		Ok(asset_hub_westend_runtime::RuntimeCall::StakingPointsConverter(
			pallet_staking_async_points_converter::Call::report_authored_blocks { blocks: decoded },
		)) => assert_eq!(decoded, blocks),
		other => panic!("People's report decodes on Asset Hub as {other:?}"),
	}
}

#[test]
fn people_full_report_fits_the_message_queue_of_asset_hub() {
	// GIVEN the largest report People sends, all credited
	type MaxEntries =
		<people_westend_runtime::Runtime as pallet_validator_collators::Config>::MaxValidators;
	let max_entries = <MaxEntries as frame_support::traits::Get<u32>>::get();
	let message = asset_hub_westend_runtime::StakingPointsConverter::report_authored_blocks_weight(
		max_entries,
	);
	// WHEN Asset Hub processes it from its message queue
	// THEN it fits the service weight, so it is not set aside as overweight
	let service_weight = asset_hub_westend_runtime::MessageQueueServiceWeight::get();
	assert!(
		service_weight.all_gte(message),
		"a full report of {max_entries} entries weighs {message:?}",
	);
}
