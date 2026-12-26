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

#![cfg(test)]

pub(crate) mod assets_transfer;
mod message_queue;

use crate::{
	aliasers_footprint,
	migration::data::NeedsMigration,
	mock::*,
	pallet::{LockedFungibles, RemoteLockedFungibles, SupportedVersion},
	xcm_helpers::find_xcm_sent_message_id,
	AuthorizedAliasers, Config, CurrentMigration, Error, ExecuteControllerWeightInfo,
	HeldAssetTraps, HeldNonFungibleAssetTraps, LatestVersionedLocation, MaxAuthorizedAliases,
	Pallet, Queries, QueryStatus, RecordedXcm, RemoteLockedFungibleRecord, ShouldRecordXcm,
	VersionDiscoveryQueue, VersionMigrationStage, VersionNotifiers, VersionNotifyTargets,
	WeightInfo,
};
// Legacy asset traps are deprecated; only the tests covering them use this.
#[allow(deprecated)]
use crate::LegacyAssetTraps;
use bounded_collections::BoundedVec;
use frame_support::{
	assert_err_ignore_postinfo, assert_noop, assert_ok, assert_storage_noop,
	traits::{ContainsPair, Currency, Hooks, OnRuntimeUpgrade, StorageVersion},
	weights::Weight,
};
use polkadot_parachain_primitives::primitives::Id as ParaId;
use sp_core::H256;
use sp_runtime::{
	traits::{AccountIdConversion, BlakeTwo256, BlockNumberProvider, Hash},
	SaturatedConversion, TokenError,
};
use xcm::{
	latest::{QueryResponseInfo, MAX_ITEMS_IN_ASSETS},
	prelude::*,
};
use xcm_builder::AllowKnownQueryResponses;
use xcm_executor::{
	traits::{
		ClaimAssets, DropAssets, Properties, QueryHandler, QueryResponseStatus, ShouldExecute,
	},
	AssetsInHolding, XcmExecutor,
};
use xcm_simulator::fake_message_hash;

const ALICE: AccountId = AccountId::new([0u8; 32]);
const BOB: AccountId = AccountId::new([1u8; 32]);
const INITIAL_BALANCE: u128 = 1000;
const SEND_AMOUNT: u128 = 10;
const FEE_AMOUNT: u128 = 2;

/// Sum of all native balances. Equals total issuance, except on a chain with asset traps made
/// before trapped assets were held by the trap account.
fn sum_of_native_balances() -> u128 {
	frame_system::Account::<Test>::iter_keys()
		.map(|who| Balances::total_balance(&who))
		.sum()
}

/// The trap account, funded with the existential deposit at genesis.
/// The fungible assets held in asset traps, as `(claimer, asset id, amount)`, sorted.
fn held_traps() -> Vec<(Location, AssetId, u128)> {
	let mut traps: Vec<_> = HeldAssetTraps::<Test>::iter()
		.map(|(claimer, id, amount)| {
			let claimer = claimer.try_into().expect("recorded in the current XCM version");
			(claimer, id.try_into().expect("recorded in the current XCM version"), amount)
		})
		.collect();
	traps.sort();
	traps
}

/// The non-fungible assets held in asset traps, as `(claimer, asset id, instance)`, sorted.
fn held_non_fungible_traps() -> Vec<(Location, AssetId, AssetInstance)> {
	let mut traps: Vec<_> = HeldNonFungibleAssetTraps::<Test>::iter_keys()
		.map(|(claimer, id, instance)| {
			let claimer = claimer.try_into().expect("recorded in the current XCM version");
			(claimer, id.try_into().expect("recorded in the current XCM version"), instance)
		})
		.collect();
	traps.sort();
	traps
}

/// The weight of trapping `assets` assets in the mock runtime, which holds one asset per
/// per-asset holding: a `DepositAsset` of each into the trap account, as the mock's
/// `FixedWeightBounds` weighs it. Recording them and their events costs nothing here, as the mock's
/// `DbWeight` is zero.
fn trap_weight(assets: u64) -> Weight {
	BaseXcmWeight::get() * assets
}

fn trap_account() -> AccountId {
	XcmPallet::trap_account().unwrap()
}

#[test]
fn report_outcome_notify_works() {
	let balances = vec![
		(ALICE, INITIAL_BALANCE),
		(ParaId::from(OTHER_PARA_ID).into_account_truncating(), INITIAL_BALANCE),
	];
	let sender: Location = AccountId32 { network: None, id: ALICE.into() }.into();
	let mut message = Xcm(vec![TransferAsset {
		assets: (Here, SEND_AMOUNT).into(),
		beneficiary: sender.clone(),
	}]);
	let call = pallet_test_notifier::Call::notification_received {
		query_id: 0,
		response: Default::default(),
	};
	let notify = RuntimeCall::TestNotifier(call);
	new_test_ext_with_balances(balances).execute_with(|| {
		XcmPallet::report_outcome_notify(
			&mut message,
			Parachain(OTHER_PARA_ID).into_location(),
			notify,
			100,
		)
		.unwrap();
		assert_eq!(
			message,
			Xcm(vec![
				SetAppendix(Xcm(vec![ReportError(QueryResponseInfo {
					destination: Parent.into(),
					query_id: 0,
					max_weight: Weight::from_parts(1_000_000, 1_000_000),
				})])),
				TransferAsset { assets: (Here, SEND_AMOUNT).into(), beneficiary: sender },
			])
		);
		let querier: Location = Here.into();
		let status = QueryStatus::Pending {
			responder: Location::from(Parachain(OTHER_PARA_ID)).into(),
			maybe_notify: Some((5, 2)),
			timeout: 100,
			maybe_match_querier: Some(querier.clone().into()),
		};
		assert_eq!(crate::Queries::<Test>::iter().collect::<Vec<_>>(), vec![(0, status)]);

		let message = Xcm(vec![QueryResponse {
			query_id: 0,
			response: Response::ExecutionResult(None),
			max_weight: Weight::from_parts(1_000_000, 1_000_000),
			querier: Some(querier),
		}]);
		let mut hash = fake_message_hash(&message);
		let r = XcmExecutor::<XcmConfig>::prepare_and_execute(
			Parachain(OTHER_PARA_ID),
			message,
			&mut hash,
			Weight::from_parts(1_000_000_000, 1_000_000_000),
			Weight::zero(),
		);
		assert_eq!(r, Outcome::Complete { used: Weight::from_parts(1_000, 1_000) });
		assert_eq!(
			last_events(2),
			vec![
				RuntimeEvent::TestNotifier(pallet_test_notifier::Event::ResponseReceived(
					Parachain(OTHER_PARA_ID).into(),
					0,
					Response::ExecutionResult(None),
				)),
				RuntimeEvent::XcmPallet(crate::Event::Notified {
					query_id: 0,
					pallet_index: 5,
					call_index: 2
				}),
			]
		);
		assert_eq!(crate::Queries::<Test>::iter().collect::<Vec<_>>(), vec![]);
	});
}

#[test]
fn report_outcome_works() {
	let balances = vec![
		(ALICE, INITIAL_BALANCE),
		(ParaId::from(OTHER_PARA_ID).into_account_truncating(), INITIAL_BALANCE),
	];
	let sender: Location = AccountId32 { network: None, id: ALICE.into() }.into();
	let mut message = Xcm(vec![TransferAsset {
		assets: (Here, SEND_AMOUNT).into(),
		beneficiary: sender.clone(),
	}]);
	new_test_ext_with_balances(balances).execute_with(|| {
		XcmPallet::report_outcome(&mut message, Parachain(OTHER_PARA_ID).into_location(), 100)
			.unwrap();
		assert_eq!(
			message,
			Xcm(vec![
				SetAppendix(Xcm(vec![ReportError(QueryResponseInfo {
					destination: Parent.into(),
					query_id: 0,
					max_weight: Weight::zero(),
				})])),
				TransferAsset { assets: (Here, SEND_AMOUNT).into(), beneficiary: sender },
			])
		);
		let querier: Location = Here.into();
		let status = QueryStatus::Pending {
			responder: Location::from(Parachain(OTHER_PARA_ID)).into(),
			maybe_notify: None,
			timeout: 100,
			maybe_match_querier: Some(querier.clone().into()),
		};
		assert_eq!(crate::Queries::<Test>::iter().collect::<Vec<_>>(), vec![(0, status)]);

		let message = Xcm(vec![QueryResponse {
			query_id: 0,
			response: Response::ExecutionResult(None),
			max_weight: Weight::zero(),
			querier: Some(querier),
		}]);
		let mut hash = fake_message_hash(&message);
		let r = XcmExecutor::<XcmConfig>::prepare_and_execute(
			Parachain(OTHER_PARA_ID),
			message,
			&mut hash,
			Weight::from_parts(1_000_000_000, 1_000_000_000),
			Weight::zero(),
		);
		assert_eq!(r, Outcome::Complete { used: Weight::from_parts(1_000, 1_000) });
		assert_eq!(
			last_event(),
			RuntimeEvent::XcmPallet(crate::Event::ResponseReady {
				query_id: 0,
				response: Response::ExecutionResult(None),
			})
		);

		let response =
			QueryResponseStatus::Ready { response: Response::ExecutionResult(None), at: 1 };
		assert_eq!(XcmPallet::take_response(0), response);
	});
}

#[test]
fn custom_querier_works() {
	let balances = vec![
		(ALICE, INITIAL_BALANCE),
		(ParaId::from(OTHER_PARA_ID).into_account_truncating(), INITIAL_BALANCE),
	];
	new_test_ext_with_balances(balances).execute_with(|| {
		let querier: Location = (Parent, AccountId32 { network: None, id: ALICE.into() }).into();

		let r = TestNotifier::prepare_new_query(RuntimeOrigin::signed(ALICE), querier.clone());
		assert_eq!(r, Ok(()));
		let status = QueryStatus::Pending {
			responder: Location::from(AccountId32 { network: None, id: ALICE.into() }).into(),
			maybe_notify: None,
			timeout: 100,
			maybe_match_querier: Some(querier.clone().into()),
		};
		assert_eq!(crate::Queries::<Test>::iter().collect::<Vec<_>>(), vec![(0, status)]);

		// Supplying no querier when one is expected will fail
		let message = Xcm(vec![QueryResponse {
			query_id: 0,
			response: Response::ExecutionResult(None),
			max_weight: Weight::zero(),
			querier: None,
		}]);
		let mut hash = fake_message_hash(&message);
		let r = XcmExecutor::<XcmConfig>::prepare_and_execute(
			AccountId32 { network: None, id: ALICE.into() },
			message,
			&mut hash,
			Weight::from_parts(1_000_000_000, 1_000_000_000),
			Weight::from_parts(1_000, 1_000),
		);
		assert_eq!(r, Outcome::Complete { used: Weight::from_parts(1_000, 1_000) });
		assert_eq!(
			last_event(),
			RuntimeEvent::XcmPallet(crate::Event::InvalidQuerier {
				origin: AccountId32 { network: None, id: ALICE.into() }.into(),
				query_id: 0,
				expected_querier: querier.clone(),
				maybe_actual_querier: None,
			}),
		);

		// Supplying the wrong querier will also fail
		let message = Xcm(vec![QueryResponse {
			query_id: 0,
			response: Response::ExecutionResult(None),
			max_weight: Weight::zero(),
			querier: Some(Location::here()),
		}]);
		let mut hash = fake_message_hash(&message);
		let r = XcmExecutor::<XcmConfig>::prepare_and_execute(
			AccountId32 { network: None, id: ALICE.into() },
			message,
			&mut hash,
			Weight::from_parts(1_000_000_000, 1_000_000_000),
			Weight::from_parts(1_000, 1_000),
		);
		assert_eq!(r, Outcome::Complete { used: Weight::from_parts(1_000, 1_000) });
		assert_eq!(
			last_event(),
			RuntimeEvent::XcmPallet(crate::Event::InvalidQuerier {
				origin: AccountId32 { network: None, id: ALICE.into() }.into(),
				query_id: 0,
				expected_querier: querier.clone(),
				maybe_actual_querier: Some(Location::here()),
			}),
		);

		// Multiple failures should not have changed the query state
		let message = Xcm(vec![QueryResponse {
			query_id: 0,
			response: Response::ExecutionResult(None),
			max_weight: Weight::zero(),
			querier: Some(querier),
		}]);
		let mut hash = fake_message_hash(&message);
		let r = XcmExecutor::<XcmConfig>::prepare_and_execute(
			AccountId32 { network: None, id: ALICE.into() },
			message,
			&mut hash,
			Weight::from_parts(1_000_000_000, 1_000_000_000),
			Weight::zero(),
		);
		assert_eq!(r, Outcome::Complete { used: Weight::from_parts(1_000, 1_000) });
		assert_eq!(
			last_event(),
			RuntimeEvent::XcmPallet(crate::Event::ResponseReady {
				query_id: 0,
				response: Response::ExecutionResult(None),
			})
		);

		let response =
			QueryResponseStatus::Ready { response: Response::ExecutionResult(None), at: 1 };
		assert_eq!(XcmPallet::take_response(0), response);
	});
}

/// Test sending an `XCM` message (`XCM::ReserveAssetDeposit`)
///
/// Asserts that the expected message is sent and the event is emitted
#[test]
fn send_works() {
	let balances = vec![
		(ALICE, INITIAL_BALANCE),
		(ParaId::from(OTHER_PARA_ID).into_account_truncating(), INITIAL_BALANCE),
	];
	new_test_ext_with_balances(balances).execute_with(|| {
		let sender: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		let message = Xcm(vec![
			ReserveAssetDeposited((Parent, SEND_AMOUNT).into()),
			ClearOrigin,
			buy_execution((Parent, SEND_AMOUNT)),
			DepositAsset { assets: AllCounted(1).into(), beneficiary: sender.clone() },
		]);

		let versioned_dest = Box::new(RelayLocation::get().into());
		let versioned_message = Box::new(VersionedXcm::from(message.clone()));
		assert_ok!(XcmPallet::send(
			RuntimeOrigin::signed(ALICE),
			versioned_dest,
			versioned_message
		));
		let sent_message = Xcm(Some(DescendOrigin(sender.clone().try_into().unwrap()))
			.into_iter()
			.chain(message.0.clone().into_iter())
			.collect());
		let id = fake_message_hash(&sent_message);
		assert_eq!(sent_xcm(), vec![(Here.into(), sent_message)]);
		assert_eq!(
			last_event(),
			RuntimeEvent::XcmPallet(crate::Event::Sent {
				origin: sender,
				destination: RelayLocation::get(),
				message,
				message_id: id,
			})
		);
	});
}

/// Test that sending an `XCM` message fails when the `XcmRouter` blocks the
/// matching message format
///
/// Asserts that `send` fails with `Error::SendFailure`
#[test]
fn send_fails_when_xcm_router_blocks() {
	use sp_tracing::{
		test_log_capture::init_log_capture,
		tracing::{subscriber, Level},
	};

	let balances = vec![
		(ALICE, INITIAL_BALANCE),
		(ParaId::from(OTHER_PARA_ID).into_account_truncating(), INITIAL_BALANCE),
	];
	new_test_ext_with_balances(balances).execute_with(|| {
		let sender: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		let message = Xcm(vec![
			ReserveAssetDeposited((Parent, SEND_AMOUNT).into()),
			buy_execution((Parent, SEND_AMOUNT)),
			DepositAsset { assets: AllCounted(1).into(), beneficiary: sender },
		]);
		let (log_capture, subscriber) = init_log_capture(Level::DEBUG, true);
		subscriber::with_default(subscriber, || {
			let result = XcmPallet::send(
				RuntimeOrigin::signed(ALICE),
				Box::new(Location::ancestor(8).into()),
				Box::new(VersionedXcm::from(message.clone())),
			);
			assert_noop!(result, Error::<Test>::SendFailure);
			assert!(log_capture
				.contains("xcm::pallet_xcm::send: XCM send failed with error error=Transport(\"Destination location full\")"));
		});
	});
}

/// Test local execution of XCM
///
/// Asserts that the sender's balance is decreased and the beneficiary's balance
/// is increased. Verifies the expected event is emitted.
#[test]
fn execute_withdraw_to_deposit_works() {
	let balances = vec![
		(ALICE, INITIAL_BALANCE),
		(ParaId::from(OTHER_PARA_ID).into_account_truncating(), INITIAL_BALANCE),
	];
	new_test_ext_with_balances(balances).execute_with(|| {
		let weight = BaseXcmWeight::get() * 3;
		let dest: Location = Junction::AccountId32 { network: None, id: BOB.into() }.into();
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE);
		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(Xcm(vec![
				WithdrawAsset((Here, SEND_AMOUNT).into()),
				buy_execution((Here, SEND_AMOUNT)),
				DepositAsset { assets: AllCounted(1).into(), beneficiary: dest },
			]))),
			weight
		));
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE - SEND_AMOUNT);
		assert_eq!(Balances::total_balance(&BOB), SEND_AMOUNT);
		assert_eq!(
			last_event(),
			RuntimeEvent::XcmPallet(crate::Event::Attempted {
				outcome: Outcome::Complete { used: weight }
			})
		);
	});
}

/// Defense-in-depth: extrinsic failure leads to a full storage rollback, but even so, a
/// partial-fail multi-asset `WithdrawAsset` must not leak a `Credit` imbalance across the
/// transactional rollback and should preserve the `TotalIssuance == Σ balances` invariant.
///
/// The message withdraws the native asset (succeeds, producing a `NegativeImbalance`) and a
/// foreign asset that `ALICE` does not hold (fails). The whole instruction must roll back,
/// restoring `ALICE`'s balance _and_ leaving `TotalIssuance` untouched.
#[test]
fn partial_fail_withdraw_asset_preserves_total_issuance() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let weight = BaseXcmWeight::get() * 2;
		let alice_location: Location = AccountId32 { network: None, id: ALICE.into() }.into();

		let total_issuance_before = Balances::total_issuance();
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE);

		// Native `Here` asset sorts first and withdraws successfully (producing a live
		// `NegativeImbalance`); the foreign asset (which `ALICE` holds none of) is withdrawn
		// second and fails, aborting the instruction.
		let assets: Assets = vec![Asset::from((Here, SEND_AMOUNT)), ForeignAsset::get()].into();
		let message = Xcm(vec![WithdrawAsset(assets)]);
		let mut hash = fake_message_hash(&message);

		// Drive the executor directly: going through extrinsic masks the issue since extrinsic
		// fully reverts any storage changes.
		let outcome = XcmExecutor::<XcmConfig>::prepare_and_execute(
			alice_location,
			message,
			&mut hash,
			weight,
			weight, // weight credit, so `TakeWeightCredit` lets the message through the barrier
		);
		// The multi-asset withdraw must fail because `ALICE` holds none of the foreign asset.
		assert!(
			matches!(outcome, Outcome::Incomplete { .. }),
			"partial-fail withdraw must abort the instruction, got {:?}",
			outcome
		);

		// Rollback must fully restore state: `ALICE`'s native balance is untouched
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE);
		// and total issuance is preserved.
		assert_eq!(
			Balances::total_issuance(),
			total_issuance_before,
			"TotalIssuance must be preserved after a partial-fail WithdrawAsset rollback"
		);
	});
}

/// Test XCM authorized aliases.
#[test]
fn authorized_aliases_work() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		// --- alias is same as origin
		let alias: Location = AccountId32 { network: None, id: BOB.into() }.into();
		assert_eq!(
			XcmPallet::add_authorized_alias(
				RuntimeOrigin::signed(BOB),
				Box::new(alias.into()),
				None
			),
			Err(Error::<Test>::BadLocation.into())
		);

		// --- alias already expired
		let alias = Location::here();
		let expires = Some(System::current_block_number().saturated_into::<u64>());
		assert_eq!(
			XcmPallet::add_authorized_alias(
				RuntimeOrigin::signed(BOB),
				Box::new(alias.clone().into()),
				expires
			),
			Err(Error::<Test>::ExpiresInPast.into())
		);

		// --- storage deposit not covered (BOB has no funds)
		assert_eq!(
			XcmPallet::add_authorized_alias(
				RuntimeOrigin::signed(BOB),
				Box::new(alias.clone().into()),
				None
			),
			Err(sp_runtime::DispatchError::Token(TokenError::FundsUnavailable))
		);

		// --- setting single alias works
		let who = ALICE;
		let first_alias: Location = AccountId32 { network: Some(Polkadot), id: BOB.into() }.into();
		let total_balance_before = <Balances as Currency<_>>::total_balance(&who);
		let free_balance = <Balances as Currency<_>>::free_balance(&who);
		assert_eq!(free_balance, total_balance_before);
		assert_ok!(XcmPallet::add_authorized_alias(
			RuntimeOrigin::signed(who.clone()),
			Box::new(first_alias.clone().into()),
			None
		));
		let footprint = aliasers_footprint(1);
		let deposit = footprint.size + 2 * footprint.count;
		let free_balance = <Balances as Currency<_>>::free_balance(&who);
		let total_balance = <Balances as Currency<_>>::total_balance(&who);
		assert_eq!(total_balance, total_balance_before);
		assert_eq!(total_balance, free_balance + deposit as u128);

		// --- setting same alias again only updates its expiry
		assert_ok!(XcmPallet::add_authorized_alias(
			RuntimeOrigin::signed(who.clone()),
			Box::new(first_alias.clone().into()),
			Some(100)
		));
		// deposit is unchanged
		assert_eq!(total_balance - deposit as u128, <Balances as Currency<_>>::free_balance(&who));

		// --- setting max number of aliases works
		let mut aliases = vec![];
		for i in 1..MaxAuthorizedAliases::get() {
			let alias = Location::new(0, [Parachain(OTHER_PARA_ID), GeneralIndex(i as u128)]);
			assert_ok!(XcmPallet::add_authorized_alias(
				RuntimeOrigin::signed(who.clone()),
				Box::new(alias.clone().into()),
				None
			));
			let footprint = aliasers_footprint(i as usize + 1);
			let deposit = (footprint.size + 2 * footprint.count) as u128;
			assert_eq!(total_balance - deposit, <Balances as Currency<_>>::free_balance(&who));
			aliases.push(alias);
		}

		// deposit held for MaxAliases
		let footprint = aliasers_footprint(MaxAuthorizedAliases::get() as usize);
		let deposit = (footprint.size + 2 * footprint.count) as u128;
		assert_eq!(total_balance - deposit, <Balances as Currency<_>>::free_balance(&who));

		// --- adding more than max aliases is not allowed
		let alias = Location::new(
			0,
			[Parachain(OTHER_PARA_ID), GeneralIndex(MaxAuthorizedAliases::get() as u128 + 100)],
		);
		assert_eq!(
			XcmPallet::add_authorized_alias(
				RuntimeOrigin::signed(who.clone()),
				Box::new(alias.clone().into()),
				None
			),
			Err(Error::<Test>::TooManyAuthorizedAliases.into())
		);

		// --- remove one alias
		let target: Location = AccountId32 { network: None, id: who.clone().into() }.into();
		assert_ok!(XcmPallet::remove_authorized_alias(
			RuntimeOrigin::signed(who.clone()),
			Box::new(first_alias.clone().into()),
		));
		// deposit held for MaxAliases - 1
		let footprint = aliasers_footprint(MaxAuthorizedAliases::get() as usize - 1);
		let deposit = (footprint.size + 2 * footprint.count) as u128;
		assert_eq!(total_balance - deposit, <Balances as Currency<_>>::free_balance(&who));
		// de-authorization event
		assert_eq!(
			last_events(1),
			vec![RuntimeEvent::XcmPallet(crate::Event::AliasAuthorizationRemoved {
				aliaser: first_alias.into(),
				target: target.clone().into(),
			})]
		);

		// --- adding one more is now allowed
		assert_ok!(XcmPallet::add_authorized_alias(
			RuntimeOrigin::signed(who.clone()),
			Box::new(alias.clone().into()),
			None
		));
		assert_eq!(
			last_events(1),
			vec![RuntimeEvent::XcmPallet(crate::Event::AliasAuthorized {
				aliaser: alias.clone().into(),
				target: target.clone().into(),
				expiry: None,
			})]
		);

		// --- un-authorized alias is correctly filtered/denied
		assert!(!AuthorizedAliasers::<Test>::contains(&Location::here(), &target));
		// --- authorized aliases are correctly allowed
		for i in 1..MaxAuthorizedAliases::get() {
			assert!(AuthorizedAliasers::<Test>::contains(&aliases[i as usize - 1], &target));
		}
		// --- remove alias then verify no longer allowed
		assert_ok!(XcmPallet::remove_authorized_alias(
			RuntimeOrigin::signed(who.clone()),
			Box::new(aliases[0].clone().into()),
		));
		assert!(!AuthorizedAliasers::<Test>::contains(&aliases[0], &target));

		// --- remove nonexistent alias
		assert_eq!(
			XcmPallet::remove_authorized_alias(
				RuntimeOrigin::signed(ALICE),
				Box::new(Location::parent().into())
			),
			Err(Error::<Test>::AliasNotFound.into())
		);

		// --- remove nonexistent alias (BOB has no registered aliases)
		assert_eq!(
			XcmPallet::remove_authorized_alias(
				RuntimeOrigin::signed(BOB),
				Box::new(Location::parent().into()),
			),
			Err(Error::<Test>::AliasNotFound.into())
		);

		// --- remove all aliases then verify all deposit is returned
		assert_ok!(XcmPallet::remove_all_authorized_aliases(RuntimeOrigin::signed(who.clone())));
		// de-authorization event
		assert_eq!(
			last_events(1),
			vec![RuntimeEvent::XcmPallet(crate::Event::AliasesAuthorizationsRemoved {
				target: target.clone().into(),
			})]
		);
		// all deposit is returned
		assert_eq!(total_balance_before, <Balances as Currency<_>>::free_balance(&who));
	});
}

/// Test drop/claim assets.
#[test]
fn trapped_assets_can_be_claimed() {
	let balances = vec![(ALICE, INITIAL_BALANCE), (BOB, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let weight = BaseXcmWeight::get() * 6;
		let dest: Location = Junction::AccountId32 { network: None, id: BOB.into() }.into();
		let ed = ExistentialDeposit::get();

		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(Xcm(vec![
				WithdrawAsset((Here, SEND_AMOUNT).into()),
				buy_execution((Here, SEND_AMOUNT)),
				// Don't propagated the error into the result.
				SetErrorHandler(Xcm(vec![ClearError])),
				// This will make an error.
				Trap(0),
				// This would succeed, but we never get to it.
				DepositAsset { assets: AllCounted(1).into(), beneficiary: dest.clone() },
			]))),
			weight
		));
		let source: Location = Junction::AccountId32 { network: None, id: ALICE.into() }.into();
		let trapped = held_traps();
		let expected = vec![(source.clone(), AssetId(Here.into()), SEND_AMOUNT)];
		let vma = VersionedAssets::from(Assets::from((Here, SEND_AMOUNT)));
		let hash = BlakeTwo256::hash_of(&(source.clone(), vma.clone()));
		assert_eq!(
			last_events(2),
			vec![
				RuntimeEvent::XcmPallet(crate::Event::AssetsTrapped {
					hash,
					origin: source,
					assets: vma
				}),
				// The five executed instructions, plus trapping the one asset left in holding.
				RuntimeEvent::XcmPallet(crate::Event::Attempted {
					outcome: Outcome::Complete { used: BaseXcmWeight::get() * 5 + trap_weight(1) }
				}),
			]
		);
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE - SEND_AMOUNT);
		assert_eq!(Balances::total_balance(&BOB), INITIAL_BALANCE);
		assert_eq!(Balances::total_balance(&trap_account()), ed + SEND_AMOUNT);
		assert_eq!(trapped, expected);

		let weight = BaseXcmWeight::get() * 3;
		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(Xcm(vec![
				ClaimAsset { assets: (Here, SEND_AMOUNT).into(), ticket: Here.into() },
				buy_execution((Here, SEND_AMOUNT)),
				DepositAsset { assets: AllCounted(1).into(), beneficiary: dest.clone() },
			]))),
			weight
		));

		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE - SEND_AMOUNT);
		assert_eq!(Balances::total_balance(&BOB), INITIAL_BALANCE + SEND_AMOUNT);
		assert_eq!(Balances::total_balance(&trap_account()), ed);
		assert!(held_traps().is_empty());

		// Can't claim twice.
		assert_err_ignore_postinfo!(
			XcmPallet::execute(
				RuntimeOrigin::signed(ALICE),
				Box::new(VersionedXcm::from(Xcm(vec![
					ClaimAsset { assets: (Here, SEND_AMOUNT).into(), ticket: Here.into() },
					buy_execution((Here, SEND_AMOUNT)),
					DepositAsset { assets: AllCounted(1).into(), beneficiary: dest },
				]))),
				weight
			),
			Error::<Test>::LocalExecutionIncompleteWithError {
				index: 0,
				error: XcmError::UnknownClaim.into()
			}
		);
	});
}

// Like `trapped_assets_can_be_claimed` but using the `claim_assets` extrinsic.
#[test]
fn claim_assets_works() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let ed = ExistentialDeposit::get();
		// First trap some assets.
		let trapping_program =
			Xcm::<RuntimeCall>::builder_unsafe().withdraw_asset((Here, SEND_AMOUNT)).build();
		// Even though assets are trapped, the extrinsic returns success.
		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(trapping_program)),
			BaseXcmWeight::get() * 2,
		));
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE - SEND_AMOUNT);

		// Expected `AssetsTrapped` event info.
		let source: Location = Junction::AccountId32 { network: None, id: ALICE.into() }.into();
		let versioned_assets = VersionedAssets::from(Assets::from((Here, SEND_AMOUNT)));
		let hash = BlakeTwo256::hash_of(&(source.clone(), versioned_assets.clone()));

		// Assets were indeed trapped.
		assert_eq!(
			last_events(2),
			vec![
				RuntimeEvent::XcmPallet(crate::Event::AssetsTrapped {
					hash,
					origin: source,
					assets: versioned_assets
				}),
				// The executed instruction, plus trapping the one asset left in holding.
				RuntimeEvent::XcmPallet(crate::Event::Attempted {
					outcome: Outcome::Complete { used: BaseXcmWeight::get() * 1 + trap_weight(1) }
				})
			],
		);
		let alice: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		assert_eq!(held_traps(), vec![(alice, AssetId(Here.into()), SEND_AMOUNT)]);
		assert_eq!(Balances::total_balance(&trap_account()), ed + SEND_AMOUNT);

		// Now claim them with the extrinsic.
		assert_ok!(XcmPallet::claim_assets(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedAssets::from(Assets::from((Here, SEND_AMOUNT)))),
			Box::new(VersionedLocation::from(Location::from(AccountId32 {
				network: None,
				id: ALICE.clone().into()
			}))),
		));
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE);
		assert_eq!(Balances::total_balance(&trap_account()), ed);
		assert!(held_traps().is_empty());
	});
}

// Like `claim_assets_works` but claiming a trap holding more than one asset.
#[test]
fn claim_assets_works_with_multiple_assets() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		use crate::tests::assets_transfer::set_up_foreign_asset;
		let ed = ExistentialDeposit::get();
		let foreign_amount = 100u128;
		let (_, _, foreign_asset_id_location) = set_up_foreign_asset(
			FOREIGN_ASSET_RESERVE_PARA_ID,
			Some(FOREIGN_ASSET_INNER_JUNCTION),
			ALICE,
			foreign_amount,
			true,
		);
		let assets: Assets = vec![
			(Here, SEND_AMOUNT).into(),
			(foreign_asset_id_location.clone(), foreign_amount).into(),
		]
		.into();

		// First trap both assets with a single trap.
		let trapping_program =
			Xcm::<RuntimeCall>::builder_unsafe().withdraw_asset(assets.clone()).build();
		// Even though assets are trapped, the extrinsic returns success.
		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(trapping_program)),
			BaseXcmWeight::get() * 2,
		));
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE - SEND_AMOUNT);
		assert_eq!(AssetsPallet::balance(foreign_asset_id_location.clone(), &ALICE), 0);
		// Each asset is recorded on its own.
		assert_eq!(held_traps().len(), 2);
		let trap_account = trap_account();
		assert_eq!(Balances::total_balance(&trap_account), ed + SEND_AMOUNT);
		assert_eq!(
			AssetsPallet::balance(foreign_asset_id_location.clone(), &trap_account),
			foreign_amount
		);

		// Now claim them all back with the extrinsic.
		assert_ok!(XcmPallet::claim_assets(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedAssets::from(assets)),
			Box::new(VersionedLocation::from(Location::from(AccountId32 {
				network: None,
				id: ALICE.clone().into()
			}))),
		));
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE);
		assert_eq!(
			AssetsPallet::balance(foreign_asset_id_location.clone(), &ALICE),
			foreign_amount
		);
		assert_eq!(Balances::total_balance(&trap_account), ed);
		assert_eq!(AssetsPallet::balance(foreign_asset_id_location, &trap_account), 0);
		assert!(held_traps().is_empty());
	});
}

/// Trapped assets are moved into the trap account and withdrawn from it when claimed. Total
/// issuance keeps matching the sum of balances throughout, and nothing is minted or burned.
#[test]
fn trapped_assets_are_held_by_the_trap_account() {
	let balances = vec![(ALICE, INITIAL_BALANCE), (BOB, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		use crate::tests::assets_transfer::set_up_foreign_asset;
		use frame_support::traits::fungibles::Inspect;
		let ed = ExistentialDeposit::get();
		let foreign_amount = 100u128;
		let (_, _, foreign_id) = set_up_foreign_asset(
			FOREIGN_ASSET_RESERVE_PARA_ID,
			Some(FOREIGN_ASSET_INNER_JUNCTION),
			ALICE,
			foreign_amount,
			true,
		);
		let assets: Assets =
			vec![(Here, SEND_AMOUNT).into(), (foreign_id.clone(), foreign_amount).into()].into();
		let trap_account = trap_account();
		let native_issuance = Balances::total_issuance();
		let foreign_issuance = AssetsPallet::total_issuance(foreign_id.clone());
		assert_eq!(sum_of_native_balances(), native_issuance);
		assert_ok!(XcmPallet::try_state_trap_account());

		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(Xcm(vec![WithdrawAsset(assets.clone())]))),
			BaseXcmWeight::get() * 2,
		));

		// Held by the trap account; total issuance still equals the sum of balances.
		assert_eq!(Balances::total_balance(&trap_account), ed + SEND_AMOUNT);
		assert_eq!(AssetsPallet::balance(foreign_id.clone(), &trap_account), foreign_amount);
		assert_eq!(Balances::total_issuance(), native_issuance);
		assert_eq!(AssetsPallet::total_issuance(foreign_id.clone()), foreign_issuance);
		assert_eq!(sum_of_native_balances(), native_issuance);
		let origin: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		assert_eq!(
			held_traps(),
			vec![
				(origin.clone(), AssetId(Here.into()), SEND_AMOUNT),
				(origin, AssetId(foreign_id.clone()), foreign_amount),
			]
		);

		System::reset_events();
		assert_ok!(XcmPallet::claim_assets(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedAssets::from(assets)),
			Box::new(VersionedLocation::from(Location::from(AccountId32 {
				network: None,
				id: ALICE.clone().into()
			}))),
		));

		assert_eq!(Balances::total_balance(&trap_account), ed);
		assert_eq!(AssetsPallet::balance(foreign_id.clone(), &trap_account), 0);
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE);
		assert_eq!(AssetsPallet::balance(foreign_id.clone(), &ALICE), foreign_amount);
		assert_eq!(Balances::total_issuance(), native_issuance);
		assert_eq!(AssetsPallet::total_issuance(foreign_id), foreign_issuance);
		assert_eq!(sum_of_native_balances(), native_issuance);
		assert!(held_traps().is_empty());
		assert_ok!(XcmPallet::try_state_trap_account());
		// The claim withdraws from the trap account; it does not mint a duplicate and burn it.
		assert!(!all_events().iter().any(|e| matches!(
			e,
			RuntimeEvent::Balances(
				pallet_balances::Event::Issued { .. } | pallet_balances::Event::Rescinded { .. }
			)
		)));
	});
}

/// The trap account holds the existential deposit, so amounts below the existential deposit can
/// be trapped and claimed, and claiming everything leaves the account in place.
#[test]
fn sub_existential_deposit_amounts_can_be_trapped_and_claimed() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let ed = ExistentialDeposit::get();
		let trap_account = trap_account();
		assert_eq!(System::providers(&trap_account), 1);
		assert_eq!(Balances::total_balance(&trap_account), ed);
		let native_issuance = Balances::total_issuance();

		// Trap a single unit (the existential deposit is one unit too) twice, the second
		// time together with a sub-existential-deposit foreign amount.
		let assets: Assets = (Here, 1u128).into();
		let origin: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		for _ in 0..2 {
			assert_ok!(XcmPallet::execute(
				RuntimeOrigin::signed(ALICE),
				Box::new(VersionedXcm::from(Xcm(vec![WithdrawAsset(assets.clone())]))),
				BaseXcmWeight::get() * 2,
			));
		}
		// The two traps of the same asset add up.
		let here = AssetId(Here.into());
		assert_eq!(XcmPallet::held_asset_trap(&origin, &here), 2);
		assert_eq!(Balances::total_balance(&trap_account), ed + 2);
		assert_eq!(sum_of_native_balances(), native_issuance);

		let beneficiary = Box::new(VersionedLocation::from(origin.clone()));
		for remaining in [1, 0] {
			assert_ok!(XcmPallet::claim_assets(
				RuntimeOrigin::signed(ALICE),
				Box::new(VersionedAssets::from(assets.clone())),
				beneficiary.clone(),
			));
			assert_eq!(XcmPallet::held_asset_trap(&origin, &here), remaining);
		}
		assert!(held_traps().is_empty());
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE);
		assert_eq!(Balances::total_balance(&trap_account), ed);
		assert_eq!(System::providers(&trap_account), 1);
		assert_eq!(sum_of_native_balances(), native_issuance);
		assert_ok!(XcmPallet::try_state_trap_account());
	});
}

/// An asset the trap account cannot receive (here an NFT no transactor handles) is burned
/// instead of being left counted in total issuance without a holder, still recorded for the
/// origin and reported in an `AssetsTrapFailed` event. The assets trapped alongside it are held
/// and claimable without it; the burned one cannot be claimed until the trap account holds it.
#[test]
fn asset_the_trap_account_cannot_receive_is_burned() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		use frame_support::traits::{
			fungible::Balanced,
			tokens::{Fortitude, Precision, Preservation},
		};
		let ed = ExistentialDeposit::get();
		let native_issuance = Balances::total_issuance();
		let nft: Asset = (Location::new(1, [Parachain(9999)]), AssetInstance::Index(7)).into();
		let withdraw_native = || {
			<Balances as Balanced<AccountId>>::withdraw(
				&ALICE,
				SEND_AMOUNT,
				Precision::Exact,
				Preservation::Expendable,
				Fortitude::Polite,
			)
			.unwrap()
		};
		let nft_holding =
			|| AssetsInHolding::new_from_non_fungible(nft.id.clone(), AssetInstance::Index(7));
		let mut holding =
			AssetsInHolding::new_from_fungible_credit(Here.into(), Box::new(withdraw_native()));
		holding.subsume_assets(nft_holding());
		let origin: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		let context = XcmContext { origin: Some(origin.clone()), message_id: [0; 32], topic: None };
		<XcmPallet as DropAssets>::drop_assets(&origin, holding, &context);

		// Both the held native asset and the burned NFT are recorded for the origin.
		let native: Assets = vec![(Here, SEND_AMOUNT).into()].into();
		let held_native = vec![(origin.clone(), AssetId(Here.into()), SEND_AMOUNT)];
		let held_nft = vec![(origin.clone(), nft.id.clone(), AssetInstance::Index(7))];
		assert_eq!(held_traps(), held_native);
		assert_eq!(held_non_fungible_traps(), held_nft);
		// Events identify the traps by the hash of the origin and the assets.
		let hash_of = |assets: &Assets| {
			BlakeTwo256::hash_of(&(origin.clone(), VersionedAssets::from(assets.clone())))
		};
		let (native_hash, nft_hash) = (hash_of(&native), hash_of(&vec![nft.clone()].into()));
		// The burned NFT is reported as evidence for its recovery, then the held assets.
		assert_eq!(
			last_events(2),
			vec![
				RuntimeEvent::XcmPallet(crate::Event::AssetsTrapFailed {
					hash: nft_hash,
					origin: origin.clone(),
					asset: nft.clone(),
					error: XcmError::AssetNotFound,
				}),
				RuntimeEvent::XcmPallet(crate::Event::AssetsTrapped {
					hash: native_hash,
					origin: origin.clone(),
					assets: VersionedAssets::from(native.clone()),
				}),
			]
		);
		// The native asset is held; the NFT has no holder and is not counted anywhere.
		assert_eq!(Balances::total_balance(&trap_account()), ed + SEND_AMOUNT);
		assert_eq!(Balances::total_issuance(), native_issuance);
		assert_eq!(sum_of_native_balances(), native_issuance);

		// The burned NFT cannot be claimed, alone or together with the native asset.
		let nft_assets: Assets = vec![nft.clone()].into();
		assert!(<XcmPallet as ClaimAssets>::claim_assets(
			&origin,
			&Here.into(),
			&nft_assets,
			&context
		)
		.is_none());
		let both: Assets = vec![(Here, SEND_AMOUNT).into(), nft.clone()].into();
		assert!(<XcmPallet as ClaimAssets>::claim_assets(&origin, &Here.into(), &both, &context)
			.is_none());
		assert_eq!(held_traps(), held_native);
		assert_eq!(held_non_fungible_traps(), held_nft);
		assert_eq!(Balances::total_balance(&trap_account()), ed + SEND_AMOUNT);

		// The native asset is claimable on its own, without governance.
		System::reset_events();
		assert_ok!(XcmPallet::claim_assets(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedAssets::from(native)),
			Box::new(VersionedLocation::from(origin.clone())),
		));
		assert!(held_traps().is_empty());
		assert_eq!(held_non_fungible_traps(), held_nft);
		assert_eq!(Balances::total_balance(&trap_account()), ed);
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE);
		assert_eq!(sum_of_native_balances(), native_issuance);

		// When nothing can be held, nothing is announced as trapped. The same instance is still
		// recorded once for the origin.
		System::reset_events();
		<XcmPallet as DropAssets>::drop_assets(&origin, nft_holding(), &context);
		assert_eq!(held_non_fungible_traps(), held_nft);
		assert_eq!(
			all_events(),
			vec![RuntimeEvent::XcmPallet(crate::Event::AssetsTrapFailed {
				hash: nft_hash,
				origin: origin.clone(),
				asset: nft,
				error: XcmError::AssetNotFound,
			})]
		);
	});
}

/// The account issuing the non-sufficient assets of the tests below.
const ASSET_ISSUER: AccountId = AccountId::new([9u8; 32]);

/// Creates a non-sufficient asset issued by [`ASSET_ISSUER`] and mints `amount` of it to `who`.
fn non_sufficient_asset(index: u128, min_balance: u128, who: AccountId, amount: u128) -> Location {
	let id = Location::new(1, [Parachain(FOREIGN_ASSET_RESERVE_PARA_ID), GeneralIndex(index)]);
	assert_ok!(AssetsPallet::force_create(
		RuntimeOrigin::root(),
		id.clone(),
		ASSET_ISSUER,
		false,
		min_balance
	));
	mint_asset(&id, who, amount);
	id
}

/// Has [`ASSET_ISSUER`] mint `amount` of asset `id` to `who`.
fn mint_asset(id: &Location, who: AccountId, amount: u128) {
	assert_ok!(AssetsPallet::mint(RuntimeOrigin::signed(ASSET_ISSUER), id.clone(), who, amount));
}

/// Has `who` withdraw `assets` and leave them in holding, which traps them for `who`.
fn trap_assets(who: AccountId, assets: Assets) {
	assert_ok!(XcmPallet::execute(
		RuntimeOrigin::signed(who),
		Box::new(VersionedXcm::from(Xcm(vec![WithdrawAsset(assets)]))),
		BaseXcmWeight::get() * 2,
	));
}

/// Claims `assets` for `who` and deposits them into the account of `who`, returning whether the
/// claim succeeded.
fn claim_trapped_assets(who: AccountId, assets: Assets) -> bool {
	let location: Location = AccountId32 { network: None, id: who.clone().into() }.into();
	XcmPallet::claim_assets(
		RuntimeOrigin::signed(who),
		Box::new(VersionedAssets::from(assets)),
		Box::new(VersionedLocation::from(location)),
	)
	.is_ok()
}

/// Uses up the consumer references of the trap account: `ALICE` traps one unit of as many
/// distinct non-sufficient assets as the trap account can hold through consumer references.
/// Returns how many that is.
fn fill_trap_account_consumers() -> u32 {
	use frame_support::traits::Get;
	// `pallet_assets` always leaves one consumer reference unused.
	let slots = <<Test as frame_system::Config>::MaxConsumers as Get<u32>>::get() - 1;
	for index in 0..slots {
		let id = non_sufficient_asset(1_000 + index as u128, 1, ALICE, 1);
		trap_assets(ALICE, (id, 1u128).into());
	}
	assert_eq!(System::consumers(&trap_account()), slots);
	slots
}

/// Whether an `AssetsTrapFailed` event was emitted for `amount` of asset `id` trapped by `origin`.
fn trap_failed_event_emitted(origin: &Location, id: &Location, amount: u128) -> bool {
	let expected: Asset = (id.clone(), amount).into();
	all_events().iter().any(|event| {
		matches!(
			event,
			RuntimeEvent::XcmPallet(crate::Event::AssetsTrapFailed {
				origin: event_origin,
				asset,
				error: XcmError::FailedToTransactAsset(_),
				..
			}) if event_origin == origin && asset == &expected
		)
	})
}

/// The trap account holds each non-sufficient asset through a consumer reference, of which it
/// has a limited number. Anyone can use them all up by trapping the minimum balance of enough
/// distinct non-sufficient assets. From then on, another non-sufficient asset is burned when
/// trapped, unless an account was created for it in the trap account beforehand with
/// `touch_other`.
#[test]
fn trap_account_out_of_consumers_burns_non_sufficient_assets() {
	let balances =
		vec![(ALICE, INITIAL_BALANCE), (BOB, INITIAL_BALANCE), (ASSET_ISSUER, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let slots = fill_trap_account_consumers();
		let bob: Location = AccountId32 { network: None, id: BOB.into() }.into();

		// Two more non-sufficient assets. The issuer of the first one created its account in
		// the trap account, held by a deposit instead of a consumer reference.
		let touched = non_sufficient_asset(1, 1, BOB, 50);
		let untouched = non_sufficient_asset(2, 1, BOB, 50);
		assert_ok!(AssetsPallet::touch_other(
			RuntimeOrigin::signed(ASSET_ISSUER),
			touched.clone(),
			trap_account(),
		));
		assert_eq!(System::consumers(&trap_account()), slots);

		System::reset_events();
		trap_assets(
			BOB,
			vec![(touched.clone(), 50u128).into(), (untouched.clone(), 50u128).into()].into(),
		);

		// The touched asset is held by the trap account.
		assert_eq!(AssetsPallet::balance(touched.clone(), &trap_account()), 50);
		assert_eq!(AssetsPallet::total_supply(touched.clone()), 50);
		assert!(!trap_failed_event_emitted(&bob, &touched, 50));
		// The other one is burned: no consumer reference is left for its account. It is still
		// recorded for Bob and reported.
		assert_eq!(AssetsPallet::balance(untouched.clone(), &trap_account()), 0);
		assert_eq!(AssetsPallet::total_supply(untouched.clone()), 0);
		assert!(trap_failed_event_emitted(&bob, &untouched, 50));
		assert_eq!(XcmPallet::held_asset_trap(&bob, &AssetId(touched.clone())), 50);
		assert_eq!(XcmPallet::held_asset_trap(&bob, &AssetId(untouched.clone())), 50);
		assert_eq!(System::consumers(&trap_account()), slots);

		// The burned asset cannot be claimed; the held one can.
		assert!(!claim_trapped_assets(BOB, (untouched.clone(), 50u128).into()));
		assert_eq!(XcmPallet::held_asset_trap(&bob, &AssetId(untouched.clone())), 50);
		assert!(claim_trapped_assets(BOB, (touched.clone(), 50u128).into()));
		assert_eq!(AssetsPallet::balance(touched.clone(), &BOB), 50);
		// The touched account stays in place for the next trap of this asset.
		trap_assets(BOB, (touched.clone(), 50u128).into());
		assert_eq!(AssetsPallet::balance(touched, &trap_account()), 50);

		// Bob cannot free a consumer reference: the assets using them are recorded for Alice.
		let filler =
			Location::new(1, [Parachain(FOREIGN_ASSET_RESERVE_PARA_ID), GeneralIndex(1_000)]);
		assert!(!claim_trapped_assets(BOB, (filler.clone(), 1u128).into()));
		// Once Alice claims one of them, another non-sufficient asset can be held again.
		assert!(claim_trapped_assets(ALICE, (filler, 1u128).into()));
		assert_eq!(System::consumers(&trap_account()), slots - 1);
		mint_asset(&untouched, BOB, 50);
		trap_assets(BOB, (untouched.clone(), 50u128).into());
		assert_eq!(AssetsPallet::balance(untouched, &trap_account()), 50);
		assert_eq!(System::consumers(&trap_account()), slots);
	});
}

/// An asset burned when trapped becomes claimable by its claimer once its issuer creates the
/// trap account's account for it and mints the amount reported by `AssetsTrapFailed` into it.
#[test]
fn asset_burned_on_trap_is_claimable_once_the_trap_account_is_funded() {
	let balances =
		vec![(ALICE, INITIAL_BALANCE), (BOB, INITIAL_BALANCE), (ASSET_ISSUER, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let slots = fill_trap_account_consumers();
		let bob: Location = AccountId32 { network: None, id: BOB.into() }.into();
		let id = non_sufficient_asset(1, 1, BOB, 50);

		System::reset_events();
		trap_assets(BOB, (id.clone(), 50u128).into());
		assert!(trap_failed_event_emitted(&bob, &id, 50));
		assert_eq!(AssetsPallet::total_supply(id.clone()), 0);
		assert!(!claim_trapped_assets(BOB, (id.clone(), 50u128).into()));

		// The issuer funds the trap account with the reported amount. The account is held by
		// the issuer's deposit, as no consumer reference is left.
		assert_ok!(AssetsPallet::touch_other(
			RuntimeOrigin::signed(ASSET_ISSUER),
			id.clone(),
			trap_account(),
		));
		mint_asset(&id, trap_account(), 50);
		assert_eq!(System::consumers(&trap_account()), slots);

		// Only the claimer the asset is recorded for can claim it.
		assert!(!claim_trapped_assets(ALICE, (id.clone(), 50u128).into()));
		assert!(claim_trapped_assets(BOB, (id.clone(), 50u128).into()));
		assert_eq!(AssetsPallet::balance(id.clone(), &BOB), 50);
		assert_eq!(AssetsPallet::balance(id.clone(), &trap_account()), 0);
		assert_eq!(AssetsPallet::total_supply(id.clone()), 50);
		assert_eq!(XcmPallet::held_asset_trap(&bob, &AssetId(id)), 0);
	});
}

/// A claim is all or nothing: if one asset cannot be withdrawn from the trap account, the ones
/// already withdrawn go back, the trap stays claimable and nothing is burned.
#[test]
fn claim_is_all_or_nothing() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		use crate::tests::assets_transfer::set_up_foreign_asset;
		let ed = ExistentialDeposit::get();
		let foreign_amount = 100u128;
		let (_, _, foreign_id) = set_up_foreign_asset(
			FOREIGN_ASSET_RESERVE_PARA_ID,
			Some(FOREIGN_ASSET_INNER_JUNCTION),
			ALICE,
			foreign_amount,
			true,
		);
		let assets: Assets =
			vec![(Here, SEND_AMOUNT).into(), (foreign_id.clone(), foreign_amount).into()].into();
		let trap_account = trap_account();
		let native_issuance = Balances::total_issuance();
		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(Xcm(vec![WithdrawAsset(assets.clone())]))),
			BaseXcmWeight::get() * 2,
		));
		let origin: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		let held = vec![
			(origin.clone(), AssetId(Here.into()), SEND_AMOUNT),
			(origin.clone(), AssetId(foreign_id.clone()), foreign_amount),
		];
		assert_eq!(held_traps(), held);

		// Freezing the foreign asset makes its withdrawal from the trap account fail. The native
		// asset sorts first, so it is withdrawn before the failure and must be put back.
		assert_ok!(AssetsPallet::freeze_asset(RuntimeOrigin::signed(BOB), foreign_id.clone()));
		let context = XcmContext { origin: Some(origin.clone()), message_id: [0; 32], topic: None };
		assert!(<XcmPallet as ClaimAssets>::claim_assets(&origin, &Here.into(), &assets, &context)
			.is_none());
		assert_eq!(Balances::total_balance(&trap_account), ed + SEND_AMOUNT);
		assert_eq!(AssetsPallet::balance(foreign_id.clone(), &trap_account), foreign_amount);
		assert_eq!(held_traps(), held);
		assert_eq!(Balances::total_issuance(), native_issuance);
		assert_eq!(sum_of_native_balances(), native_issuance);

		// Once thawed, the claim goes through.
		assert_ok!(AssetsPallet::thaw_asset(RuntimeOrigin::signed(BOB), foreign_id.clone()));
		assert_ok!(XcmPallet::claim_assets(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedAssets::from(assets)),
			Box::new(VersionedLocation::from(origin)),
		));
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE);
		assert_eq!(AssetsPallet::balance(foreign_id.clone(), &ALICE), foreign_amount);
		assert_eq!(Balances::total_balance(&trap_account), ed);
		assert_eq!(AssetsPallet::balance(foreign_id, &trap_account), 0);
		assert!(held_traps().is_empty());
		assert_eq!(sum_of_native_balances(), native_issuance);
	});
}

/// Trapped amounts of the same asset add up, and a claim can take any of the assets recorded for
/// the claimer, up to the recorded amounts. A claim asking for more than is recorded, or for an
/// asset that isn't, gets nothing and changes nothing.
#[test]
fn claims_take_any_part_of_the_trapped_assets() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		use crate::tests::assets_transfer::set_up_foreign_asset;
		let ed = ExistentialDeposit::get();
		let foreign_amount = 100u128;
		let (_, _, foreign_id) = set_up_foreign_asset(
			FOREIGN_ASSET_RESERVE_PARA_ID,
			Some(FOREIGN_ASSET_INNER_JUNCTION),
			ALICE,
			foreign_amount,
			true,
		);
		let origin: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		let context = XcmContext { origin: Some(origin.clone()), message_id: [0; 32], topic: None };
		let trap = |assets: Assets| {
			assert_ok!(XcmPallet::execute(
				RuntimeOrigin::signed(ALICE),
				Box::new(VersionedXcm::from(Xcm(vec![WithdrawAsset(assets)]))),
				BaseXcmWeight::get() * 2,
			));
		};
		let claim = |assets: Assets| {
			<XcmPallet as ClaimAssets>::claim_assets(&origin, &Here.into(), &assets, &context)
		};
		let (here, foreign) = (AssetId(Here.into()), AssetId(foreign_id.clone()));

		// Two traps, one of both assets and one of the native asset only, add up per asset.
		trap(vec![(Here, SEND_AMOUNT).into(), (foreign_id.clone(), foreign_amount).into()].into());
		trap((Here, SEND_AMOUNT).into());
		let recorded = vec![
			(origin.clone(), here.clone(), 2 * SEND_AMOUNT),
			(origin.clone(), foreign.clone(), foreign_amount),
		];
		assert_eq!(held_traps(), recorded);
		assert_eq!(Balances::total_balance(&trap_account()), ed + 2 * SEND_AMOUNT);

		// More than recorded, or an asset that isn't recorded, can't be claimed.
		assert!(claim((Here, 2 * SEND_AMOUNT + 1).into()).is_none());
		assert!(claim(vec![(Here, 1u128).into(), (foreign_id.clone(), 101u128).into()].into())
			.is_none());
		assert!(claim((Location::new(1, [Parachain(9999)]), 1u128).into()).is_none());
		assert_eq!(held_traps(), recorded);
		assert_eq!(Balances::total_balance(&trap_account()), ed + 2 * SEND_AMOUNT);

		// Any part can be claimed: some of the native asset first...
		let claimed = claim((Here, 3u128).into()).expect("recorded for the claimer");
		assert!(claimed.ensure_contains(&(Here, 3u128).into()).is_ok());
		drop(claimed);
		assert_eq!(XcmPallet::held_asset_trap(&origin, &here), 2 * SEND_AMOUNT - 3);
		assert_eq!(Balances::total_balance(&trap_account()), ed + 2 * SEND_AMOUNT - 3);

		// ...then the rest of it together with part of the foreign asset.
		let rest: Assets =
			vec![(Here, 2 * SEND_AMOUNT - 3).into(), (foreign_id.clone(), 40u128).into()].into();
		let claimed = claim(rest.clone()).expect("recorded for the claimer");
		assert!(claimed.ensure_contains(&rest).is_ok());
		drop(claimed);
		assert_eq!(held_traps(), vec![(origin.clone(), foreign, foreign_amount - 40)]);
		assert_eq!(Balances::total_balance(&trap_account()), ed);
		assert_eq!(AssetsPallet::balance(foreign_id, &trap_account()), foreign_amount - 40);
	});
}

/// A claim can't take more of an asset than is recorded for the claimer by naming the same asset
/// more than once. That could happen to a claim converted from an older XCM version in which two
/// different asset ids stand for the same current one: XCM v4's `Westend` network and its
/// `ByGenesis(WESTEND_GENESIS_HASH)` both become v5's `ByGenesis(WESTEND_GENESIS_HASH)`.
/// Converting such `Assets` fails, so a message carrying them is rejected before it executes.
#[test]
fn claims_cannot_take_more_than_recorded_through_duplicate_assets() {
	use xcm::{latest::WESTEND_GENESIS_HASH, v4};
	let balances = vec![(ALICE, INITIAL_BALANCE), (BOB, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let id = Location::new(2, [GlobalConsensus(ByGenesis(WESTEND_GENESIS_HASH))]);
		assert_ok!(AssetsPallet::force_create(RuntimeOrigin::root(), id.clone(), BOB, true, 1));
		let alice: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		let bob: Location = AccountId32 { network: None, id: BOB.into() }.into();
		// Alice and Bob each trap 10 of the asset.
		for who in [ALICE, BOB] {
			assert_ok!(AssetsPallet::mint(RuntimeOrigin::signed(BOB), id.clone(), who.clone(), 10));
			assert_ok!(XcmPallet::execute(
				RuntimeOrigin::signed(who),
				Box::new(VersionedXcm::from(Xcm(vec![WithdrawAsset((id.clone(), 10u128).into())]))),
				BaseXcmWeight::get() * 2,
			));
		}
		let recorded =
			vec![(alice.clone(), AssetId(id.clone()), 10), (bob.clone(), AssetId(id.clone()), 10)];
		assert_eq!(held_traps(), recorded);
		assert_eq!(AssetsPallet::balance(id.clone(), &trap_account()), 20);

		// In XCM v4 these are two different assets, each of at most the 10 Alice trapped...
		let westend = v4::Location::new(2, [v4::Junction::GlobalConsensus(v4::NetworkId::Westend)]);
		let by_genesis = v4::Location::new(
			2,
			[v4::Junction::GlobalConsensus(v4::NetworkId::ByGenesis(WESTEND_GENESIS_HASH))],
		);
		let claim: v4::Assets = vec![(westend, 10u128).into(), (by_genesis, 9u128).into()].into();
		assert_eq!(claim.len(), 2);
		// ...which are the same asset in the current version, so they don't convert to it.
		assert!(Assets::try_from(claim.clone()).is_err());

		// Claiming both through a v4 message would take 19 of the 10 recorded for Alice. The
		// message doesn't convert to the current version: it gets nothing, and nothing changes.
		let alice_v4: v4::Location = alice.clone().try_into().expect("converts to v4");
		let message = v4::Xcm::<RuntimeCall>(vec![
			v4::Instruction::ClaimAsset { assets: claim, ticket: v4::Location::here() },
			v4::Instruction::DepositAsset {
				assets: v4::AssetFilter::Wild(v4::WildAsset::AllCounted(1)),
				beneficiary: alice_v4,
			},
		]);
		assert_err_ignore_postinfo!(
			XcmPallet::execute(
				RuntimeOrigin::signed(ALICE),
				Box::new(VersionedXcm::V4(message)),
				BaseXcmWeight::get() * 3,
			),
			Error::<Test>::BadVersion
		);
		assert_eq!(held_traps(), recorded);
		assert_eq!(AssetsPallet::balance(id.clone(), &trap_account()), 20);
		assert_eq!(AssetsPallet::balance(id.clone(), &ALICE), 0);

		// Alice can still claim what is recorded for her, and only that.
		assert_ok!(XcmPallet::claim_assets(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedAssets::from(Assets::from((id.clone(), 10u128)))),
			Box::new(VersionedLocation::from(alice)),
		));
		assert_eq!(AssetsPallet::balance(id.clone(), &ALICE), 10);
		assert_eq!(held_traps(), vec![(bob, AssetId(id.clone()), 10)]);
		assert_eq!(AssetsPallet::balance(id, &trap_account()), 10);
	});
}

/// Assets are recorded for the claimer the executor reports, which an XCM can set to any
/// location with `SetHints`. Only that claimer can claim them, and recording assets for a
/// claimer doesn't affect what is already recorded for it.
#[test]
fn trapped_assets_are_only_claimable_by_their_claimer() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let alice: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		let bob: Location = AccountId32 { network: None, id: BOB.into() }.into();
		let here = AssetId(Here.into());

		// Alice traps some of her assets for herself, then some for Bob.
		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(Xcm(vec![WithdrawAsset((Here, SEND_AMOUNT).into())]))),
			BaseXcmWeight::get() * 2,
		));
		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(Xcm(vec![
				SetHints {
					hints: BoundedVec::truncate_from(vec![AssetClaimer { location: bob.clone() }]),
				},
				WithdrawAsset((Here, 3u128).into()),
			]))),
			BaseXcmWeight::get() * 3,
		));
		assert_eq!(
			held_traps(),
			vec![(alice.clone(), here.clone(), SEND_AMOUNT), (bob.clone(), here.clone(), 3)]
		);

		// Neither can claim what is recorded for the other.
		let context = XcmContext { origin: None, message_id: [0; 32], topic: None };
		let claim = |claimer: &Location, amount: u128| {
			<XcmPallet as ClaimAssets>::claim_assets(
				claimer,
				&Here.into(),
				&(Here, amount).into(),
				&context,
			)
		};
		assert!(claim(&bob, SEND_AMOUNT).is_none());
		assert!(claim(&alice, SEND_AMOUNT + 3).is_none());

		// Each claims their own.
		assert!(claim(&bob, 3).is_some());
		assert!(claim(&alice, SEND_AMOUNT).is_some());
		assert!(held_traps().is_empty());
	});
}

/// Claiming no assets fails, even for a claimer with trapped assets, and leaves its traps alone.
#[test]
fn claiming_no_assets_fails() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let alice: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(Xcm(vec![WithdrawAsset((Here, SEND_AMOUNT).into())]))),
			BaseXcmWeight::get() * 2,
		));
		let traps = held_traps();
		assert_eq!(traps, vec![(alice.clone(), AssetId(Here.into()), SEND_AMOUNT)]);

		let context = XcmContext { origin: None, message_id: [0; 32], topic: None };
		assert!(<XcmPallet as ClaimAssets>::claim_assets(
			&alice,
			&Here.into(),
			&Assets::new(),
			&context,
		)
		.is_none());
		assert!(XcmPallet::claim_assets(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedAssets::from(Assets::new())),
			Box::new(VersionedLocation::from(Location::from(alice))),
		)
		.is_err());
		assert_eq!(held_traps(), traps);
	});
}

/// Trapped assets are recorded under keys encoded in the current XCM version, and a claim looks
/// them up in the version its ticket names, the current one by default.
#[test]
fn claims_look_traps_up_in_the_version_of_their_ticket() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let origin: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		let assets: Assets = (Here, SEND_AMOUNT).into();
		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(Xcm(vec![WithdrawAsset(assets.clone())]))),
			BaseXcmWeight::get() * 2,
		));
		let (claimer, id, amount) =
			HeldAssetTraps::<Test>::iter().next().expect("the trap is recorded");
		assert_eq!(claimer.identify_version(), XCM_VERSION);
		assert_eq!(id.identify_version(), XCM_VERSION);
		assert_eq!(amount, SEND_AMOUNT);

		let context = XcmContext { origin: None, message_id: [0; 32], topic: None };
		let claim = |ticket: Location| {
			<XcmPallet as ClaimAssets>::claim_assets(&origin, &ticket, &assets, &context)
		};
		// An older version's ticket doesn't find them, nor does a ticket that isn't a version.
		assert!(claim(GeneralIndex((XCM_VERSION - 1).into()).into()).is_none());
		assert!(claim(GeneralIndex(u128::MAX).into()).is_none());
		assert!(claim(Parachain(1).into()).is_none());
		assert_eq!(XcmPallet::held_asset_trap(&origin, &AssetId(Here.into())), SEND_AMOUNT);
		// The current version's ticket does.
		assert!(claim(GeneralIndex(XCM_VERSION.into()).into()).is_some());
		assert!(held_traps().is_empty());
	});
}

/// Trapping reports the weight it used: depositing each asset into the trap account, as the
/// runtime's XCM weigher charges for a `DepositAsset` of it, whether the deposit succeeds or the
/// asset is burned, plus recording the assets and their events. Trapping nothing costs nothing.
#[test]
fn drop_assets_reports_the_weight_of_trapping() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		use crate::tests::assets_transfer::set_up_foreign_asset;
		use frame_support::traits::{
			fungible::Balanced,
			tokens::{Fortitude, Precision, Preservation},
		};
		use xcm_executor::traits::{TransactAsset, WeightBounds, XcmAssetTransfers};
		let (_, _, foreign_id) = set_up_foreign_asset(
			FOREIGN_ASSET_RESERVE_PARA_ID,
			Some(FOREIGN_ASSET_INNER_JUNCTION),
			ALICE,
			100,
			true,
		);
		let origin: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		let context = XcmContext { origin: Some(origin.clone()), message_id: [0; 32], topic: None };
		let deposit_weight =
			<<Test as Config>::Weigher as WeightBounds<RuntimeCall>>::instr_weight(
				&mut DepositAsset { assets: All.into(), beneficiary: origin.clone() },
			)
			.expect("`DepositAsset` can be weighed");
		assert_eq!(trap_weight(1), deposit_weight);

		assert_eq!(
			<XcmPallet as DropAssets>::drop_assets(&origin, AssetsInHolding::new(), &context),
			Weight::zero()
		);

		// The native asset and the foreign asset are held, the NFT is burned: all three are
		// deposited, or attempted to be, and recorded.
		let native = <Balances as Balanced<AccountId>>::withdraw(
			&ALICE,
			SEND_AMOUNT,
			Precision::Exact,
			Preservation::Expendable,
			Fortitude::Polite,
		)
		.expect("Alice has enough");
		let mut holding = AssetsInHolding::new_from_fungible_credit(Here.into(), Box::new(native));
		let foreign: Asset = (foreign_id.clone(), 100u128).into();
		holding.subsume_assets(
			<<Test as Config>::XcmExecutor as XcmAssetTransfers>::AssetTransactor::withdraw_asset(
				&foreign,
				&origin,
				Some(&context),
			)
			.expect("Alice holds the foreign asset"),
		);
		let nft: Asset = (Location::new(1, [Parachain(9999)]), AssetInstance::Index(7)).into();
		holding.subsume_assets(AssetsInHolding::new_from_non_fungible(
			nft.id.clone(),
			AssetInstance::Index(7),
		));
		assert_eq!(
			<XcmPallet as DropAssets>::drop_assets(&origin, holding, &context),
			trap_weight(3)
		);
		assert_eq!(held_traps().len(), 2);
		assert_eq!(held_non_fungible_traps().len(), 1);
	});
}

/// The trap account try-state check catches a balance below the existential deposit.
#[test]
fn try_state_trap_account_checks_existential_deposit() {
	new_test_ext_with_balances(vec![(ALICE, INITIAL_BALANCE)]).execute_with(|| {
		let trap_account = trap_account();
		assert_ok!(XcmPallet::try_state_trap_account());

		assert_ok!(<Balances as Currency<_>>::transfer(
			&trap_account,
			&ALICE,
			ExistentialDeposit::get(),
			frame_support::traits::ExistenceRequirement::AllowDeath,
		));
		assert_noop!(
			XcmPallet::try_state_trap_account(),
			sp_runtime::DispatchError::Other(
				"trap account holds less than the existential deposit"
			)
		);
	});
}

/// Simulates a trap made before trapped assets were held by the trap account: the hash of
/// `(origin, assets)` as encoded at the given XCM `version` is recorded in `map`, and the native
/// amount is issued without a holder.
fn legacy_trap<Map: frame_support::StorageMap<H256, u32, Query = u32>>(
	origin: &Location,
	assets: &Assets,
	version: XcmVersion,
	count: u32,
) -> H256 {
	use frame_support::traits::fungible::Balanced;
	let versioned_assets = VersionedAssets::from(assets.clone()).into_version(version).unwrap();
	let hash = match VersionedLocation::from(origin.clone()).into_version(version).unwrap() {
		VersionedLocation::V3(origin) => BlakeTwo256::hash_of(&(origin, versioned_assets)),
		VersionedLocation::V4(origin) => BlakeTwo256::hash_of(&(origin, versioned_assets)),
		VersionedLocation::V5(origin) => BlakeTwo256::hash_of(&(origin, versioned_assets)),
	};
	Map::mutate(hash, |n| *n += count);
	for asset in assets.inner() {
		if let (AssetId(location), Fungible(amount)) = (&asset.id, &asset.fun) {
			if location == &Location::here() {
				for _ in 0..count {
					core::mem::forget(<Balances as Balanced<AccountId>>::issue(*amount));
				}
			}
		}
	}
	hash
}

/// The v2 migration leaves the existing traps in `LegacyAssetTraps` (the storage prefix they were
/// recorded under), where they stay claimable through the mint path, and funds the trap account
/// with the existential deposit, the only change it makes to total issuance.
#[test]
#[allow(deprecated)]
fn migration_to_v2_keeps_existing_traps_as_legacy_and_funds_the_trap_account() {
	use crate::migration::v2::MigrateToV2;
	use frame_support::traits::fungibles::Inspect;
	use xcm_executor::traits::TransactAsset;
	new_test_ext_with_balances(vec![(ALICE, INITIAL_BALANCE)]).execute_with(|| {
		use crate::tests::assets_transfer::set_up_foreign_asset;
		let ed = ExistentialDeposit::get();
		let trap_account = trap_account();
		// Pre-migration chain: no trap account, storage version 1.
		assert_ok!(<Balances as Currency<_>>::transfer(
			&trap_account,
			&ALICE,
			ed,
			frame_support::traits::ExistenceRequirement::AllowDeath,
		));
		assert_eq!(System::providers(&trap_account), 0);
		StorageVersion::new(1).put::<XcmPallet>();
		let foreign_amount = 100u128;
		let (_, _, foreign_id) = set_up_foreign_asset(
			FOREIGN_ASSET_RESERVE_PARA_ID,
			Some(FOREIGN_ASSET_INNER_JUNCTION),
			ALICE,
			foreign_amount,
			true,
		);
		let foreign_issuance = AssetsPallet::total_issuance(foreign_id.clone());

		// Three traps: one trapped twice under XCM v3, one native-and-foreign trap under v4 and
		// one under v5.
		let origin_a: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		let origin_b = Location::new(1, [Parachain(2000)]);
		let assets_a: Assets = (Here, SEND_AMOUNT).into();
		let assets_b: Assets =
			vec![(Here, 3 * SEND_AMOUNT).into(), (foreign_id.clone(), foreign_amount).into()]
				.into();
		let assets_c: Assets = (Here, 7u128).into();
		// Before the upgrade, these were recorded under the `AssetTraps` prefix, which
		// `LegacyAssetTraps` uses now.
		let hash_a = legacy_trap::<LegacyAssetTraps<Test>>(&origin_a, &assets_a, 3, 2);
		let hash_b = legacy_trap::<LegacyAssetTraps<Test>>(&origin_b, &assets_b, 4, 1);
		let hash_c = legacy_trap::<LegacyAssetTraps<Test>>(&origin_b, &assets_c, 5, 1);
		// The foreign amount is counted in its issuance without a holder, like the native one.
		<AssetsPallet as frame_support::traits::fungibles::Unbalanced<AccountId>>::set_total_issuance(
			foreign_id.clone(),
			foreign_issuance + foreign_amount,
		);
		let native_issuance = Balances::total_issuance();
		let trapped_native = 2 * SEND_AMOUNT + 3 * SEND_AMOUNT + 7;
		assert_eq!(sum_of_native_balances(), native_issuance - trapped_native);

		MigrateToV2::<Test>::on_runtime_upgrade();

		assert_eq!(StorageVersion::get::<XcmPallet>(), 2);
		assert!(HeldAssetTraps::<Test>::iter().next().is_none());
		let mut legacy = LegacyAssetTraps::<Test>::iter().collect::<Vec<_>>();
		legacy.sort();
		let mut expected = vec![(hash_a, 2), (hash_b, 1), (hash_c, 1)];
		expected.sort();
		assert_eq!(legacy, expected);
		// Only the existential deposit was issued; the trapped amounts stay unheld until claimed.
		assert_eq!(Balances::total_balance(&trap_account), ed);
		assert_eq!(Balances::total_issuance(), native_issuance + ed);
		assert_eq!(sum_of_native_balances(), native_issuance + ed - trapped_native);
		assert_ok!(XcmPallet::try_state_trap_account());

		// Running it again is a no-op.
		MigrateToV2::<Test>::on_runtime_upgrade();
		assert_eq!(Balances::total_issuance(), native_issuance + ed);
		assert_eq!(LegacyAssetTraps::<Test>::iter().count(), 3);

		// Every legacy trap is claimable through its original version ticket, by minting.
		let beneficiary = Box::new(VersionedLocation::from(origin_a.clone()));
		for remaining in [1, 0] {
			assert_ok!(XcmPallet::claim_assets(
				RuntimeOrigin::signed(ALICE),
				Box::new(VersionedAssets::from(assets_a.clone()).into_version(3).unwrap()),
				beneficiary.clone(),
			));
			assert_eq!(LegacyAssetTraps::<Test>::get(hash_a), remaining);
		}
		// Alice also received the deposit moved out of the trap account above.
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE + ed + 2 * SEND_AMOUNT);
		// Claiming mints back the amounts the traps kept counted in total issuance, so total
		// issuance doesn't change.
		assert_eq!(Balances::total_issuance(), native_issuance + ed);

		// The other two traps are claimed directly and the claimed assets deposited to Alice, as
		// a `DepositAsset` following the `ClaimAsset` instruction would.
		let context =
			XcmContext { origin: Some(origin_b.clone()), message_id: [0; 32], topic: None };
		let deposit_to_alice = |claimed: AssetsInHolding| {
			for single in claimed.into_per_asset_holdings() {
				<AssetTransactors as TransactAsset>::deposit_asset(
					single,
					&origin_a,
					Some(&context),
				)
				.map_err(|(_, error)| error)
				.expect("claimed assets can be deposited to Alice");
			}
		};
		let alice_foreign = AssetsPallet::balance(foreign_id.clone(), &ALICE);
		let ticket_v4: Location = GeneralIndex(4).into();
		let claimed =
			<XcmPallet as ClaimAssets>::claim_assets(&origin_b, &ticket_v4, &assets_b, &context)
				.expect("the v4 legacy trap is claimable");
		assert!(claimed.ensure_contains(&assets_b).is_ok());
		assert_eq!(LegacyAssetTraps::<Test>::get(hash_b), 0);
		assert_eq!(Balances::total_issuance(), native_issuance + ed);
		assert_eq!(
			AssetsPallet::total_issuance(foreign_id.clone()),
			foreign_issuance + foreign_amount
		);
		deposit_to_alice(claimed);
		assert_eq!(Balances::total_issuance(), native_issuance + ed);
		assert_eq!(
			AssetsPallet::total_issuance(foreign_id.clone()),
			foreign_issuance + foreign_amount
		);
		assert_eq!(
			AssetsPallet::balance(foreign_id.clone(), &ALICE),
			alice_foreign + foreign_amount
		);
		let ticket_v5: Location = GeneralIndex(5).into();
		let claimed =
			<XcmPallet as ClaimAssets>::claim_assets(&origin_b, &ticket_v5, &assets_c, &context)
				.expect("the v5 legacy trap is claimable");
		assert!(claimed.ensure_contains(&assets_c).is_ok());
		assert_eq!(Balances::total_issuance(), native_issuance + ed);
		deposit_to_alice(claimed);
		assert!(LegacyAssetTraps::<Test>::iter().next().is_none());
		// Every claimed legacy amount was deposited, so total issuance never changed and the
		// sum of balances matches it again.
		assert_eq!(
			Balances::total_balance(&ALICE),
			INITIAL_BALANCE + ed + 2 * SEND_AMOUNT + 3 * SEND_AMOUNT + 7
		);
		assert_eq!(Balances::total_issuance(), native_issuance + ed);
		assert_eq!(sum_of_native_balances(), Balances::total_issuance());
		assert_eq!(
			AssetsPallet::total_issuance(foreign_id.clone()),
			foreign_issuance + foreign_amount
		);
		assert_eq!(Balances::total_balance(&trap_account), ed);
		assert_ok!(XcmPallet::try_state_trap_account());

		// Nothing is claimable twice.
		assert!(<XcmPallet as ClaimAssets>::claim_assets(
			&origin_b, &ticket_v5, &assets_c, &context
		)
		.is_none());
	});
}

/// A legacy trap and a new, held trap of the same origin and assets are both claimable, each
/// through its own path: the held one first, by withdrawing from the trap account, then the
/// legacy one, by minting back the forgotten amount. Nothing is ever added to `LegacyAssetTraps`.
#[test]
#[allow(deprecated)]
fn legacy_and_held_traps_of_the_same_assets_are_both_claimable() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let ed = ExistentialDeposit::get();
		let trap_account = trap_account();
		let native_issuance = Balances::total_issuance();
		let origin: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		let assets: Assets = (Here, SEND_AMOUNT).into();
		let beneficiary = Box::new(VersionedLocation::from(origin.clone()));

		let hash = legacy_trap::<LegacyAssetTraps<Test>>(&origin, &assets, XCM_VERSION, 1);
		assert_eq!(Balances::total_issuance(), native_issuance + SEND_AMOUNT);
		assert_eq!(sum_of_native_balances(), native_issuance);

		// The same origin traps the same assets again, now held by the trap account.
		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(Xcm(vec![WithdrawAsset(assets.clone())]))),
			BaseXcmWeight::get() * 2,
		));
		let here = AssetId(Here.into());
		assert_eq!(XcmPallet::held_asset_trap(&origin, &here), SEND_AMOUNT);
		assert_eq!(LegacyAssetTraps::<Test>::get(hash), 1);
		assert_eq!(Balances::total_balance(&trap_account), ed + SEND_AMOUNT);
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE - SEND_AMOUNT);

		// The first claim is served from the trap account.
		assert_ok!(XcmPallet::claim_assets(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedAssets::from(assets.clone())),
			beneficiary.clone(),
		));
		assert_eq!(XcmPallet::held_asset_trap(&origin, &here), 0);
		assert_eq!(LegacyAssetTraps::<Test>::get(hash), 1);
		assert_eq!(Balances::total_balance(&trap_account), ed);
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE);
		assert_eq!(Balances::total_issuance(), native_issuance + SEND_AMOUNT);
		assert_eq!(sum_of_native_balances(), native_issuance);

		// The second one mints the forgotten amount back, which closes the gap.
		assert_ok!(XcmPallet::claim_assets(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedAssets::from(assets.clone())),
			beneficiary.clone(),
		));
		assert_eq!(LegacyAssetTraps::<Test>::get(hash), 0);
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE + SEND_AMOUNT);
		assert_eq!(Balances::total_issuance(), native_issuance + SEND_AMOUNT);
		assert_eq!(sum_of_native_balances(), native_issuance + SEND_AMOUNT);

		// Nothing left in either map.
		let context = XcmContext { origin: Some(origin.clone()), message_id: [0; 32], topic: None };
		assert!(<XcmPallet as ClaimAssets>::claim_assets(&origin, &Here.into(), &assets, &context)
			.is_none());
	});
}

/// `LegacyAssetTraps` reads the traps recorded under the `AssetTraps` storage prefix before the
/// trap account existed, so they become legacy traps without being moved. New traps are recorded
/// in `HeldAssetTraps` and `HeldNonFungibleAssetTraps`.
#[test]
#[allow(deprecated)]
fn legacy_asset_traps_use_the_previous_asset_traps_prefix() {
	use frame_support::{
		storage::{storage_prefix, unhashed},
		traits::PalletInfoAccess,
	};
	new_test_ext_with_balances(vec![]).execute_with(|| {
		let pallet = <XcmPallet as PalletInfoAccess>::name().as_bytes();
		let hash = H256::repeat_byte(7);
		// The key of a trap recorded before the upgrade: the `AssetTraps` prefix followed by the
		// identity-hashed trap hash.
		let mut key = storage_prefix(pallet, b"AssetTraps").to_vec();
		key.extend_from_slice(hash.as_bytes());
		unhashed::put(&key, &3u32);

		assert_eq!(LegacyAssetTraps::<Test>::hashed_key_for(hash), key);
		assert_eq!(LegacyAssetTraps::<Test>::get(hash), 3);
		assert!(held_traps().is_empty());
	});
}

/// `claim_assets` weight must grow with the number of claimed assets, otherwise a
/// many-asset claim is underweighted and can be used to build overweight blocks.
#[test]
fn claim_assets_weight_scales_with_number_of_assets() {
	use frame_support::dispatch::GetDispatchInfo;
	let beneficiary = Box::new(VersionedLocation::from(Location::from(AccountId32 {
		network: None,
		id: ALICE.clone().into(),
	})));
	let one_asset: Assets = (Here, SEND_AMOUNT).into();
	let many_assets: Assets = (0..MAX_ITEMS_IN_ASSETS as u128)
		.map(|i| (Location::new(0, [GeneralIndex(i)]), SEND_AMOUNT).into())
		.collect::<Vec<Asset>>()
		.into();
	let claim_one = crate::Call::<Test>::claim_assets {
		assets: Box::new(VersionedAssets::from(one_asset)),
		beneficiary: beneficiary.clone(),
	};
	let claim_many = crate::Call::<Test>::claim_assets {
		assets: Box::new(VersionedAssets::from(many_assets)),
		beneficiary,
	};
	assert!(
		claim_many.get_dispatch_info().call_weight.ref_time() >
			claim_one.get_dispatch_info().call_weight.ref_time()
	);
}

/// Test failure to complete execution reverts intermediate side-effects.
///
/// XCM program will withdraw and deposit some assets, then fail execution of a further withdraw.
/// Assert that the previous instructions effects are reverted.
#[test]
fn incomplete_execute_reverts_side_effects() {
	let balances = vec![(ALICE, INITIAL_BALANCE), (BOB, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let weight = BaseXcmWeight::get() * 4;
		let dest: Location = Junction::AccountId32 { network: None, id: BOB.into() }.into();
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE);
		let amount_to_send = INITIAL_BALANCE - ExistentialDeposit::get();
		let assets: Assets = (Here, amount_to_send).into();
		let result = XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(Xcm(vec![
				// Withdraw + BuyExec + Deposit should work
				WithdrawAsset(assets.clone()),
				buy_execution(assets.inner()[0].clone()),
				DepositAsset { assets: assets.clone().into(), beneficiary: dest },
				// Withdrawing once more will fail because of InsufficientBalance, and we expect to
				// revert the effects of the above instructions as well
				WithdrawAsset(assets),
			]))),
			weight,
		);
		// all effects are reverted and balances unchanged for either sender or receiver
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE);
		assert_eq!(Balances::total_balance(&BOB), INITIAL_BALANCE);

		assert_eq!(
			result,
			Err(sp_runtime::DispatchErrorWithPostInfo {
				post_info: frame_support::dispatch::PostDispatchInfo {
					actual_weight: Some(
						<Pallet<Test> as ExecuteControllerWeightInfo>::execute() + weight
					),
					pays_fee: frame_support::dispatch::Pays::Yes,
				},
				error: sp_runtime::DispatchError::from(
					Error::<Test>::LocalExecutionIncompleteWithError {
						index: 3,
						error: XcmError::FailedToTransactAsset("").into()
					}
				)
			})
		);
	});
}

/// A failed delivery rolls back the failing instruction, but its `SendFailed` event must survive
/// the rollback and be emitted right before `ProcessXcmError`.
#[test]
fn send_failure_event_survives_instruction_rollback() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let origin: Location = AccountId32 { network: None, id: ALICE.into() }.into();
		let dest: Location = Parachain(OTHER_PARA_ID).into();
		let dest_sovereign: AccountId = ParaId::from(OTHER_PARA_ID).into_account_truncating();
		// `TestSendXcm` fails to deliver any message carrying this instruction.
		let undeliverable = Xcm(vec![ExpectError(Some((1, XcmError::Unimplemented)))]);
		let message = Xcm(vec![TransferReserveAsset {
			assets: (Here, SEND_AMOUNT).into(),
			dest: dest.clone(),
			xcm: undeliverable,
		}]);
		let mut hash = fake_message_hash(&message);
		let weight = Weight::from_parts(1_000_000_000, 1_000_000_000);

		let outcome = XcmExecutor::<XcmConfig>::prepare_and_execute(
			origin.clone(),
			message,
			&mut hash,
			weight,
			weight,
		);

		let error = XcmError::Transport("Intentional deliver failure used in tests");
		assert_eq!(outcome.ensure_complete(), Err(InstructionError { index: 0, error }));
		// The transfer to the reserve was rolled back...
		assert_eq!(Balances::total_balance(&ALICE), INITIAL_BALANCE);
		assert_eq!(Balances::total_balance(&dest_sovereign), 0);
		assert!(sent_xcm().is_empty());
		// ...but both failure events were emitted. The `Transport` message is not encoded, so it
		// is lost once the event is stored.
		assert_eq!(
			last_events(2),
			vec![
				RuntimeEvent::XcmPallet(crate::Event::SendFailed {
					origin: origin.clone(),
					destination: dest,
					error: SendError::Transport(""),
					message_id: hash,
				}),
				RuntimeEvent::XcmPallet(crate::Event::ProcessXcmError {
					origin,
					error: XcmError::Transport(""),
					message_id: hash,
				}),
			]
		);
	});
}

#[test]
fn fake_latest_versioned_location_works() {
	use codec::Encode;
	let remote: Location = Parachain(1000).into();
	let versioned_remote = LatestVersionedLocation(&remote);
	assert_eq!(versioned_remote.encode(), remote.into_versioned().encode());
}

#[test]
fn basic_subscription_works() {
	new_test_ext_with_balances(vec![]).execute_with(|| {
		let remote: Location = Parachain(1000).into();
		assert_ok!(XcmPallet::force_subscribe_version_notify(
			RuntimeOrigin::root(),
			Box::new(remote.clone().into()),
		));

		assert_eq!(
			Queries::<Test>::iter().collect::<Vec<_>>(),
			vec![(
				0,
				QueryStatus::VersionNotifier { origin: remote.clone().into(), is_active: false }
			)]
		);
		assert_eq!(
			VersionNotifiers::<Test>::iter().collect::<Vec<_>>(),
			vec![(XCM_VERSION, remote.clone().into(), 0)]
		);

		assert_eq!(
			take_sent_xcm(),
			vec![(
				remote.clone(),
				Xcm(vec![SubscribeVersion { query_id: 0, max_response_weight: Weight::zero() }]),
			),]
		);

		let weight = BaseXcmWeight::get();
		let mut message = Xcm::<()>(vec![
			// Remote supports XCM v3
			QueryResponse {
				query_id: 0,
				max_weight: Weight::zero(),
				response: Response::Version(3),
				querier: None,
			},
		]);
		assert_ok!(AllowKnownQueryResponses::<XcmPallet>::should_execute(
			&remote,
			message.inner_mut(),
			weight,
			&mut Properties { weight_credit: Weight::zero(), message_id: None },
		));
	});
}

#[test]
fn subscriptions_increment_id() {
	new_test_ext_with_balances(vec![]).execute_with(|| {
		let remote: Location = Parachain(1000).into();
		assert_ok!(XcmPallet::force_subscribe_version_notify(
			RuntimeOrigin::root(),
			Box::new(remote.clone().into()),
		));

		let remote2: Location = Parachain(1001).into();
		assert_ok!(XcmPallet::force_subscribe_version_notify(
			RuntimeOrigin::root(),
			Box::new(remote2.clone().into()),
		));

		assert_eq!(
			take_sent_xcm(),
			vec![
				(
					remote,
					Xcm(vec![SubscribeVersion {
						query_id: 0,
						max_response_weight: Weight::zero()
					}]),
				),
				(
					remote2,
					Xcm(vec![SubscribeVersion {
						query_id: 1,
						max_response_weight: Weight::zero()
					}]),
				),
			]
		);
	});
}

#[test]
fn double_subscription_fails() {
	new_test_ext_with_balances(vec![]).execute_with(|| {
		let remote: Location = Parachain(1000).into();
		assert_ok!(XcmPallet::force_subscribe_version_notify(
			RuntimeOrigin::root(),
			Box::new(remote.clone().into()),
		));
		assert_noop!(
			XcmPallet::force_subscribe_version_notify(
				RuntimeOrigin::root(),
				Box::new(remote.into())
			),
			Error::<Test>::AlreadySubscribed,
		);
	})
}

#[test]
fn unsubscribe_works() {
	new_test_ext_with_balances(vec![]).execute_with(|| {
		let remote: Location = Parachain(1000).into();
		assert_ok!(XcmPallet::force_subscribe_version_notify(
			RuntimeOrigin::root(),
			Box::new(remote.clone().into()),
		));
		assert_ok!(XcmPallet::force_unsubscribe_version_notify(
			RuntimeOrigin::root(),
			Box::new(remote.clone().into())
		));
		assert_noop!(
			XcmPallet::force_unsubscribe_version_notify(
				RuntimeOrigin::root(),
				Box::new(remote.clone().into())
			),
			Error::<Test>::NoSubscription,
		);

		assert_eq!(
			take_sent_xcm(),
			vec![
				(
					remote.clone(),
					Xcm(vec![SubscribeVersion {
						query_id: 0,
						max_response_weight: Weight::zero()
					}]),
				),
				(remote.clone(), Xcm(vec![UnsubscribeVersion]),),
			]
		);
	});
}

/// Parachain 1000 is asking us for a version subscription.
#[test]
fn subscription_side_works() {
	new_test_ext_with_balances(vec![]).execute_with(|| {
		AdvertisedXcmVersion::set(1);

		let remote: Location = Parachain(1000).into();
		let weight = BaseXcmWeight::get();
		let message =
			Xcm(vec![SubscribeVersion { query_id: 0, max_response_weight: Weight::zero() }]);
		let mut hash = fake_message_hash(&message);
		let r = XcmExecutor::<XcmConfig>::prepare_and_execute(
			remote.clone(),
			message,
			&mut hash,
			weight,
			Weight::zero(),
		);
		assert_eq!(r, Outcome::Complete { used: weight });

		let instr = QueryResponse {
			query_id: 0,
			max_weight: Weight::zero(),
			response: Response::Version(1),
			querier: None,
		};
		assert_eq!(take_sent_xcm(), vec![(remote.clone(), Xcm(vec![instr]))]);

		// A runtime upgrade which doesn't alter the version sends no notifications.
		CurrentMigration::<Test>::put(VersionMigrationStage::default());
		XcmPallet::on_initialize(1);
		assert_eq!(take_sent_xcm(), vec![]);

		// New version.
		AdvertisedXcmVersion::set(2);

		// A runtime upgrade which alters the version does send notifications.
		CurrentMigration::<Test>::put(VersionMigrationStage::default());
		XcmPallet::on_initialize(2);
		let instr = QueryResponse {
			query_id: 0,
			max_weight: Weight::zero(),
			response: Response::Version(2),
			querier: None,
		};
		assert_eq!(take_sent_xcm(), vec![(remote, Xcm(vec![instr]))]);
	});
}

#[test]
fn subscription_side_upgrades_work_with_notify() {
	new_test_ext_with_balances(vec![]).execute_with(|| {
		AdvertisedXcmVersion::set(1);

		// An entry from a previous runtime with v3 XCM.
		let v3_location = VersionedLocation::V3(xcm::v3::Junction::Parachain(1001).into());
		VersionNotifyTargets::<Test>::insert(3, v3_location, (70, Weight::zero(), 3));
		let v4_location = Parachain(1003).into_versioned();
		VersionNotifyTargets::<Test>::insert(4, v4_location, (72, Weight::zero(), 3));

		// New version.
		AdvertisedXcmVersion::set(4);

		// A runtime upgrade which alters the version does send notifications.
		CurrentMigration::<Test>::put(VersionMigrationStage::default());
		XcmPallet::on_initialize(1);

		let instr1 = QueryResponse {
			query_id: 70,
			max_weight: Weight::zero(),
			response: Response::Version(4),
			querier: None,
		};
		let instr3 = QueryResponse {
			query_id: 72,
			max_weight: Weight::zero(),
			response: Response::Version(4),
			querier: None,
		};
		let mut sent = take_sent_xcm();
		sent.sort_by_key(|k| match (k.1).0[0] {
			QueryResponse { query_id: q, .. } => q,
			_ => 0,
		});
		assert_eq!(
			sent,
			vec![
				(Parachain(1001).into(), Xcm(vec![instr1])),
				(Parachain(1003).into(), Xcm(vec![instr3])),
			]
		);

		let mut contents = VersionNotifyTargets::<Test>::iter().collect::<Vec<_>>();
		contents.sort_by_key(|k| k.2 .0);
		assert_eq!(
			contents,
			vec![
				(XCM_VERSION, Parachain(1001).into_versioned(), (70, Weight::zero(), 4)),
				(XCM_VERSION, Parachain(1003).into_versioned(), (72, Weight::zero(), 4)),
			]
		);
	});
}

#[test]
fn subscription_side_upgrades_work_without_notify() {
	new_test_ext_with_balances(vec![]).execute_with(|| {
		// An entry from a previous runtime with v3 XCM.
		let v3_location = VersionedLocation::V3(xcm::v3::Junction::Parachain(1001).into());
		VersionNotifyTargets::<Test>::insert(3, v3_location, (70, Weight::zero(), 3));
		let v4_location = Parachain(1003).into_versioned();
		VersionNotifyTargets::<Test>::insert(4, v4_location, (72, Weight::zero(), 3));

		// A runtime upgrade which alters the version does send notifications.
		CurrentMigration::<Test>::put(VersionMigrationStage::default());
		XcmPallet::on_initialize(1);

		let mut contents = VersionNotifyTargets::<Test>::iter().collect::<Vec<_>>();
		contents.sort_by_key(|k| k.2 .0);
		assert_eq!(
			contents,
			vec![
				(XCM_VERSION, Parachain(1001).into_versioned(), (70, Weight::zero(), 4)),
				(XCM_VERSION, Parachain(1003).into_versioned(), (72, Weight::zero(), 4)),
			]
		);
	});
}

#[test]
fn subscriber_side_subscription_works() {
	new_test_ext_with_balances_and_xcm_version(vec![], Some(XCM_VERSION), vec![]).execute_with(
		|| {
			let remote: Location = Parachain(1000).into();
			assert_ok!(XcmPallet::force_subscribe_version_notify(
				RuntimeOrigin::root(),
				Box::new(remote.clone().into()),
			));
			assert_eq!(XcmPallet::get_version_for(&remote), None);
			take_sent_xcm();

			// Assume subscription target is working ok.

			let weight = BaseXcmWeight::get();
			let message = Xcm(vec![
				// Remote supports XCM v3
				QueryResponse {
					query_id: 0,
					max_weight: Weight::zero(),
					response: Response::Version(3),
					querier: None,
				},
			]);
			let mut hash = fake_message_hash(&message);
			let r = XcmExecutor::<XcmConfig>::prepare_and_execute(
				remote.clone(),
				message,
				&mut hash,
				weight,
				Weight::zero(),
			);
			assert_eq!(r, Outcome::Complete { used: weight });
			assert_eq!(take_sent_xcm(), vec![]);
			assert_eq!(XcmPallet::get_version_for(&remote), Some(3));

			// This message will be sent as v3.
			let v4_msg = xcm::v4::Xcm::<()>(vec![xcm::v4::Instruction::Trap(0)]);
			assert_eq!(
				XcmPallet::wrap_version(&remote, v4_msg.clone()),
				Ok(VersionedXcm::V3(xcm::v3::Xcm(vec![xcm::v3::Instruction::Trap(0)])))
			);

			let message = Xcm(vec![
				// Remote upgraded to XCM v4
				QueryResponse {
					query_id: 0,
					max_weight: Weight::zero(),
					response: Response::Version(4),
					querier: None,
				},
			]);
			let mut hash = fake_message_hash(&message);
			let r = XcmExecutor::<XcmConfig>::prepare_and_execute(
				remote.clone(),
				message,
				&mut hash,
				weight,
				Weight::zero(),
			);
			assert_eq!(r, Outcome::Complete { used: weight });
			assert_eq!(take_sent_xcm(), vec![]);
			assert_eq!(XcmPallet::get_version_for(&remote), Some(4));

			// This message is now sent as v4.
			assert_eq!(
				XcmPallet::wrap_version(&remote, v4_msg.clone()),
				Ok(VersionedXcm::from(v4_msg))
			);
		},
	);
}

/// We should auto-subscribe when we don't know the remote's version.
#[test]
fn auto_subscription_works() {
	new_test_ext_with_balances_and_xcm_version(vec![], None, vec![]).execute_with(|| {
		let remote_v3: Location = Parachain(1000).into();
		let remote_v4: Location = Parachain(1001).into();

		assert_ok!(XcmPallet::force_default_xcm_version(RuntimeOrigin::root(), Some(3)));

		// Wrapping a version for a destination we don't know elicits a subscription.
		let msg_v3 = xcm::v3::Xcm::<()>(vec![xcm::v3::Instruction::Trap(0)]);
		let msg_v4 = xcm::v4::Xcm::<()>(vec![xcm::v4::Instruction::ClearTopic]);
		assert_eq!(
			XcmPallet::wrap_version(&remote_v3, msg_v3.clone()),
			Ok(VersionedXcm::from(msg_v3.clone())),
		);
		assert_eq!(
			XcmPallet::wrap_version(&remote_v3, msg_v4.clone()),
			Ok(VersionedXcm::V3(xcm::v3::Xcm(vec![xcm::v3::Instruction::ClearTopic])))
		);

		let expected = vec![(remote_v3.clone().into(), 2)];
		assert_eq!(VersionDiscoveryQueue::<Test>::get().into_inner(), expected);

		assert_eq!(
			XcmPallet::wrap_version(&remote_v4, msg_v3.clone()),
			Ok(VersionedXcm::from(msg_v3.clone())),
		);
		assert_eq!(
			XcmPallet::wrap_version(&remote_v4, msg_v4.clone()),
			Ok(VersionedXcm::V3(xcm::v3::Xcm(vec![xcm::v3::Instruction::ClearTopic])))
		);

		let expected = vec![(remote_v3.clone().into(), 2), (remote_v4.clone().into(), 2)];
		assert_eq!(VersionDiscoveryQueue::<Test>::get().into_inner(), expected);

		XcmPallet::on_initialize(1);
		assert_eq!(
			take_sent_xcm(),
			vec![(
				remote_v4.clone(),
				Xcm(vec![SubscribeVersion { query_id: 0, max_response_weight: Weight::zero() }]),
			)]
		);

		// Assume remote_v4 is working ok and XCM version 4.

		let weight = BaseXcmWeight::get();
		let message = Xcm(vec![
			// Remote supports XCM v4
			QueryResponse {
				query_id: 0,
				max_weight: Weight::zero(),
				response: Response::Version(4),
				querier: None,
			},
		]);
		let mut hash = fake_message_hash(&message);
		let r = XcmExecutor::<XcmConfig>::prepare_and_execute(
			remote_v4.clone(),
			message,
			&mut hash,
			weight,
			Weight::zero(),
		);
		assert_eq!(r, Outcome::Complete { used: weight });

		// V3 messages can be sent to remote_v4 under XCM v4.
		assert_eq!(
			XcmPallet::wrap_version(&remote_v4, msg_v3.clone()),
			Ok(VersionedXcm::from(msg_v3.clone()).into_version(4).unwrap()),
		);
		// This message can now be sent to remote_v4 as it's v4.
		assert_eq!(
			XcmPallet::wrap_version(&remote_v4, msg_v4.clone()),
			Ok(VersionedXcm::from(msg_v4.clone()))
		);

		XcmPallet::on_initialize(2);
		assert_eq!(
			take_sent_xcm(),
			vec![(
				remote_v3.clone(),
				Xcm(vec![SubscribeVersion { query_id: 1, max_response_weight: Weight::zero() }]),
			)]
		);

		// Assume remote_v3 is working ok and XCM version 3.

		let weight = BaseXcmWeight::get();
		let message = Xcm(vec![
			// Remote supports XCM v3
			QueryResponse {
				query_id: 1,
				max_weight: Weight::zero(),
				response: Response::Version(3),
				querier: None,
			},
		]);
		let mut hash = fake_message_hash(&message);
		let r = XcmExecutor::<XcmConfig>::prepare_and_execute(
			remote_v3.clone(),
			message,
			&mut hash,
			weight,
			Weight::zero(),
		);
		assert_eq!(r, Outcome::Complete { used: weight });

		// v4 messages cannot be sent to remote_v3...
		assert_eq!(
			XcmPallet::wrap_version(&remote_v3, msg_v3.clone()),
			Ok(VersionedXcm::V3(msg_v3))
		);
		assert_eq!(
			XcmPallet::wrap_version(&remote_v3, msg_v4.clone()),
			Ok(VersionedXcm::V3(xcm::v3::Xcm(vec![xcm::v3::Instruction::ClearTopic])))
		);
	})
}

#[test]
fn subscription_side_upgrades_work_with_multistage_notify() {
	new_test_ext_with_balances(vec![]).execute_with(|| {
		AdvertisedXcmVersion::set(1);

		// An entry from a previous runtime with v0 XCM.
		let v3_location = VersionedLocation::V3(xcm::v3::Junction::Parachain(1001).into());
		VersionNotifyTargets::<Test>::insert(3, v3_location, (70, Weight::zero(), 3));
		let v3_location = VersionedLocation::V3(xcm::v3::Junction::Parachain(1002).into());
		VersionNotifyTargets::<Test>::insert(3, v3_location, (71, Weight::zero(), 3));
		let v4_location = Parachain(1003).into_versioned();
		VersionNotifyTargets::<Test>::insert(4, v4_location, (72, Weight::zero(), 3));

		// New version.
		AdvertisedXcmVersion::set(4);

		// A runtime upgrade which alters the version does send notifications.
		CurrentMigration::<Test>::put(VersionMigrationStage::default());
		let mut maybe_migration = CurrentMigration::<Test>::take();
		let mut counter = 0;
		while let Some(migration) = maybe_migration.take() {
			counter += 1;
			let (_, m) = XcmPallet::lazy_migration(migration, Weight::zero());
			maybe_migration = m;
		}
		assert_eq!(counter, 4);

		let instr1 = QueryResponse {
			query_id: 70,
			max_weight: Weight::zero(),
			response: Response::Version(4),
			querier: None,
		};
		let instr2 = QueryResponse {
			query_id: 71,
			max_weight: Weight::zero(),
			response: Response::Version(4),
			querier: None,
		};
		let instr3 = QueryResponse {
			query_id: 72,
			max_weight: Weight::zero(),
			response: Response::Version(4),
			querier: None,
		};
		let mut sent = take_sent_xcm();
		sent.sort_by_key(|k| match (k.1).0[0] {
			QueryResponse { query_id: q, .. } => q,
			_ => 0,
		});
		assert_eq!(
			sent,
			vec![
				(Parachain(1001).into(), Xcm(vec![instr1])),
				(Parachain(1002).into(), Xcm(vec![instr2])),
				(Parachain(1003).into(), Xcm(vec![instr3])),
			]
		);

		let mut contents = VersionNotifyTargets::<Test>::iter().collect::<Vec<_>>();
		contents.sort_by_key(|k| k.2 .0);
		assert_eq!(
			contents,
			vec![
				(XCM_VERSION, Parachain(1001).into_versioned(), (70, Weight::zero(), 4)),
				(XCM_VERSION, Parachain(1002).into_versioned(), (71, Weight::zero(), 4)),
				(XCM_VERSION, Parachain(1003).into_versioned(), (72, Weight::zero(), 4)),
			]
		);
	});
}

#[test]
fn get_and_wrap_version_works() {
	let remote_a: Location = Parachain(1000).into();
	let remote_b: Location = Parachain(1001).into();
	let remote_c: Location = Parachain(1002).into();
	let remote_d: Location = Parachain(1003).into();

	new_test_ext_with_balances_and_xcm_version(vec![], None, vec![(remote_d.clone(), XCM_VERSION)])
		.execute_with(|| {
			// Versioned XCM location for `remote_d` was set in the genesis state
			assert_eq!(XcmPallet::get_version_for(&remote_d), Some(XCM_VERSION));

			// no `safe_xcm_version` version at `GenesisConfig`
			assert_eq!(XcmPallet::get_version_for(&remote_a), None);
			assert_eq!(XcmPallet::get_version_for(&remote_b), None);
			assert_eq!(XcmPallet::get_version_for(&remote_c), None);
			assert_eq!(XcmPallet::get_version_for(&remote_d), Some(XCM_VERSION));
			assert_eq!(VersionDiscoveryQueue::<Test>::get().into_inner(), vec![]);

			// set default XCM version (a.k.a. `safe_xcm_version`)
			assert_ok!(XcmPallet::force_default_xcm_version(RuntimeOrigin::root(), Some(1)));
			assert_eq!(XcmPallet::get_version_for(&remote_a), None);
			assert_eq!(XcmPallet::get_version_for(&remote_b), None);
			assert_eq!(XcmPallet::get_version_for(&remote_c), None);
			assert_eq!(XcmPallet::get_version_for(&remote_d), Some(XCM_VERSION));
			assert_eq!(VersionDiscoveryQueue::<Test>::get().into_inner(), vec![]);

			// set XCM version only for `remote_a`
			assert_ok!(XcmPallet::force_xcm_version(
				RuntimeOrigin::root(),
				Box::new(remote_a.clone()),
				XCM_VERSION
			));
			assert_eq!(XcmPallet::get_version_for(&remote_a), Some(XCM_VERSION));
			assert_eq!(XcmPallet::get_version_for(&remote_b), None);
			assert_eq!(XcmPallet::get_version_for(&remote_c), None);
			assert_eq!(XcmPallet::get_version_for(&remote_d), Some(XCM_VERSION));
			assert_eq!(VersionDiscoveryQueue::<Test>::get().into_inner(), vec![]);

			let xcm = Xcm::<()>::default();

			// wrap version - works because remote_a has `XCM_VERSION`
			assert_eq!(
				XcmPallet::wrap_version(&remote_a, xcm.clone()),
				Ok(VersionedXcm::from(xcm.clone()))
			);
			// does not work because remote_b has unknown version and default is set to 1, and
			// `XCM_VERSION` cannot be wrapped to the `1`
			assert_eq!(XcmPallet::wrap_version(&remote_b, xcm.clone()), Err(()));
			assert_eq!(
				VersionDiscoveryQueue::<Test>::get().into_inner(),
				vec![(remote_b.clone().into(), 1)]
			);

			// set default to the `XCM_VERSION`
			assert_ok!(XcmPallet::force_default_xcm_version(
				RuntimeOrigin::root(),
				Some(XCM_VERSION)
			));
			assert_eq!(XcmPallet::get_version_for(&remote_b), None);
			assert_eq!(XcmPallet::get_version_for(&remote_c), None);
			assert_eq!(XcmPallet::get_version_for(&remote_d), Some(XCM_VERSION));

			// now works, because default is `XCM_VERSION`
			assert_eq!(
				XcmPallet::wrap_version(&remote_b, xcm.clone()),
				Ok(VersionedXcm::from(xcm.clone()))
			);
			assert_eq!(
				VersionDiscoveryQueue::<Test>::get().into_inner(),
				vec![(remote_b.clone().into(), 2)]
			);

			// change remote_c to `1`
			assert_ok!(XcmPallet::force_xcm_version(
				RuntimeOrigin::root(),
				Box::new(remote_c.clone()),
				1
			));

			// does not work because remote_c has `1` and default is `XCM_VERSION` which cannot be
			// wrapped to the `1`
			assert_eq!(XcmPallet::wrap_version(&remote_c, xcm.clone()), Err(()));
			assert_eq!(
				VersionDiscoveryQueue::<Test>::get().into_inner(),
				vec![(remote_b.into(), 2)]
			);
		})
}

#[test]
fn multistage_migration_works() {
	new_test_ext_with_balances(vec![]).execute_with(|| {
		// An entry from a previous runtime with v3 XCM.
		let v3_location = VersionedLocation::V3(xcm::v3::Junction::Parachain(1001).into());
		let v3_version = xcm::v3::VERSION;
		SupportedVersion::<Test>::insert(v3_version, v3_location.clone(), v3_version);
		VersionNotifiers::<Test>::insert(v3_version, v3_location.clone(), 1);
		VersionNotifyTargets::<Test>::insert(
			v3_version,
			v3_location,
			(70, Weight::zero(), v3_version),
		);
		// A version to advertise.
		AdvertisedXcmVersion::set(4);

		// check `try-state`
		assert!(Pallet::<Test>::do_try_state().is_err());

		// closure simulates a multistage migration process
		let migrate = |expected_cycle_count| {
			// A runtime upgrade which alters the version does send notifications.
			CurrentMigration::<Test>::put(VersionMigrationStage::default());
			let mut maybe_migration = CurrentMigration::<Test>::take();
			let mut counter = 0;
			let mut weight_used = Weight::zero();
			while let Some(migration) = maybe_migration.take() {
				counter += 1;
				let (w, m) = XcmPallet::lazy_migration(migration, Weight::zero());
				maybe_migration = m;
				weight_used.saturating_accrue(w);
			}
			assert_eq!(counter, expected_cycle_count);
			weight_used
		};

		// run migration for the first time
		let _ = migrate(4);

		// check xcm sent
		assert_eq!(
			take_sent_xcm(),
			vec![(
				Parachain(1001).into(),
				Xcm(vec![QueryResponse {
					query_id: 70,
					max_weight: Weight::zero(),
					response: Response::Version(AdvertisedXcmVersion::get()),
					querier: None,
				}])
			),]
		);

		// check migrated data
		assert_eq!(
			SupportedVersion::<Test>::iter().collect::<Vec<_>>(),
			vec![(XCM_VERSION, Parachain(1001).into_versioned(), v3_version),]
		);
		assert_eq!(
			VersionNotifiers::<Test>::iter().collect::<Vec<_>>(),
			vec![(XCM_VERSION, Parachain(1001).into_versioned(), 1),]
		);
		assert_eq!(
			VersionNotifyTargets::<Test>::iter().collect::<Vec<_>>(),
			vec![(XCM_VERSION, Parachain(1001).into_versioned(), (70, Weight::zero(), 4)),]
		);

		// run migration again to check it can run multiple time without any harm or double sending
		// messages.
		let weight_used = migrate(1);
		assert_eq!(weight_used, 1_u8 * <Test as Config>::WeightInfo::already_notified_target());

		// check no xcm sent
		assert_eq!(take_sent_xcm(), vec![]);

		// check `try-state`
		assert!(Pallet::<Test>::do_try_state().is_ok());
	})
}

#[test]
fn migrate_data_to_xcm_version_works() {
	new_test_ext_with_balances(vec![]).execute_with(|| {
		// check `try-state`
		assert!(Pallet::<Test>::do_try_state().is_ok());

		let latest_version = XCM_VERSION;
		let previous_version = XCM_VERSION - 1;

		// `Queries` migration
		{
			let origin = VersionedLocation::from(Location::parent());
			let query_id1 = 0;
			let query_id2 = 2;
			let query_as_latest =
				QueryStatus::VersionNotifier { origin: origin.clone(), is_active: true };
			let query_as_previous = QueryStatus::VersionNotifier {
				origin: origin.into_version(previous_version).unwrap(),
				is_active: true,
			};
			assert_ne!(query_as_latest, query_as_previous);
			assert!(!query_as_latest.needs_migration(latest_version));
			assert!(!query_as_latest.needs_migration(previous_version));
			assert!(query_as_previous.needs_migration(latest_version));
			assert!(!query_as_previous.needs_migration(previous_version));

			// store two queries: migrated and not migrated
			Queries::<Test>::insert(query_id1, query_as_latest.clone());
			Queries::<Test>::insert(query_id2, query_as_previous);
			assert!(Pallet::<Test>::do_try_state().is_ok());

			// trigger migration
			Pallet::<Test>::migrate_data_to_xcm_version(&mut Weight::zero(), latest_version);

			// no change for query_id1
			assert_eq!(Queries::<Test>::get(query_id1), Some(query_as_latest.clone()));
			// change for query_id2
			assert_eq!(Queries::<Test>::get(query_id2), Some(query_as_latest));
			assert!(Pallet::<Test>::do_try_state().is_ok());
		}

		// `LockedFungibles` migration
		{
			let account1 = AccountId::new([13u8; 32]);
			let account2 = AccountId::new([58u8; 32]);
			let unlocker = VersionedLocation::from(Location::parent());
			let lockeds_as_latest = BoundedVec::truncate_from(vec![(0, unlocker.clone())]);
			let lockeds_as_previous = BoundedVec::truncate_from(vec![(
				0,
				unlocker.into_version(previous_version).unwrap(),
			)]);
			assert_ne!(lockeds_as_latest, lockeds_as_previous);
			assert!(!lockeds_as_latest.needs_migration(latest_version));
			assert!(!lockeds_as_latest.needs_migration(previous_version));
			assert!(lockeds_as_previous.needs_migration(latest_version));
			assert!(!lockeds_as_previous.needs_migration(previous_version));

			// store two lockeds: migrated and not migrated
			LockedFungibles::<Test>::insert(&account1, lockeds_as_latest.clone());
			LockedFungibles::<Test>::insert(&account2, lockeds_as_previous);
			assert!(Pallet::<Test>::do_try_state().is_ok());

			// trigger migration
			Pallet::<Test>::migrate_data_to_xcm_version(&mut Weight::zero(), latest_version);

			// no change for account1
			assert_eq!(LockedFungibles::<Test>::get(&account1), Some(lockeds_as_latest.clone()));
			// change for account2
			assert_eq!(LockedFungibles::<Test>::get(&account2), Some(lockeds_as_latest));
			assert!(Pallet::<Test>::do_try_state().is_ok());
		}

		// `RemoteLockedFungibles` migration
		{
			let account1 = AccountId::new([13u8; 32]);
			let account2 = AccountId::new([58u8; 32]);
			let account3 = AccountId::new([97u8; 32]);
			let asset_id = VersionedAssetId::from(AssetId(Location::parent()));
			let owner = VersionedLocation::from(Location::parent());
			let locker = VersionedLocation::from(Location::parent());
			let key1_as_latest = (latest_version, account1, asset_id.clone());
			let key2_as_latest = (latest_version, account2, asset_id.clone());
			let key3_as_previous = (
				previous_version,
				account3.clone(),
				asset_id.clone().into_version(previous_version).unwrap(),
			);
			let expected_key3_as_latest = (latest_version, account3, asset_id);
			let data_as_latest = RemoteLockedFungibleRecord {
				amount: Default::default(),
				owner: owner.clone(),
				locker: locker.clone(),
				consumers: Default::default(),
			};
			let data_as_previous = RemoteLockedFungibleRecord {
				amount: Default::default(),
				owner: owner.into_version(previous_version).unwrap(),
				locker: locker.into_version(previous_version).unwrap(),
				consumers: Default::default(),
			};
			assert_ne!(data_as_latest.owner, data_as_previous.owner);
			assert_ne!(data_as_latest.locker, data_as_previous.locker);
			assert!(!key1_as_latest.needs_migration(latest_version));
			assert!(!key1_as_latest.needs_migration(previous_version));
			assert!(!key2_as_latest.needs_migration(latest_version));
			assert!(!key2_as_latest.needs_migration(previous_version));
			assert!(key3_as_previous.needs_migration(latest_version));
			assert!(!key3_as_previous.needs_migration(previous_version));
			assert!(!expected_key3_as_latest.needs_migration(latest_version));
			assert!(!expected_key3_as_latest.needs_migration(previous_version));
			assert!(!data_as_latest.needs_migration(latest_version));
			assert!(!data_as_latest.needs_migration(previous_version));
			assert!(data_as_previous.needs_migration(latest_version));
			assert!(!data_as_previous.needs_migration(previous_version));

			// store three lockeds:
			// fully migrated
			RemoteLockedFungibles::<Test>::insert(&key1_as_latest, data_as_latest.clone());
			// only key migrated
			RemoteLockedFungibles::<Test>::insert(&key2_as_latest, data_as_previous.clone());
			// neither key nor data migrated
			RemoteLockedFungibles::<Test>::insert(&key3_as_previous, data_as_previous);
			assert!(Pallet::<Test>::do_try_state().is_ok());

			// trigger migration
			Pallet::<Test>::migrate_data_to_xcm_version(&mut Weight::zero(), latest_version);

			let assert_locked_eq =
				|left: Option<RemoteLockedFungibleRecord<_, _>>,
				 right: Option<RemoteLockedFungibleRecord<_, _>>| {
					match (left, right) {
						(None, Some(_)) | (Some(_), None) => {
							assert!(false, "Received unexpected message")
						},
						(None, None) => (),
						(Some(l), Some(r)) => {
							assert_eq!(l.owner, r.owner);
							assert_eq!(l.locker, r.locker);
						},
					}
				};

			// no change
			assert_locked_eq(
				RemoteLockedFungibles::<Test>::get(&key1_as_latest),
				Some(data_as_latest.clone()),
			);
			// change - data migrated
			assert_locked_eq(
				RemoteLockedFungibles::<Test>::get(&key2_as_latest),
				Some(data_as_latest.clone()),
			);
			// fully migrated
			assert_locked_eq(RemoteLockedFungibles::<Test>::get(&key3_as_previous), None);
			assert_locked_eq(
				RemoteLockedFungibles::<Test>::get(&expected_key3_as_latest),
				Some(data_as_latest.clone()),
			);
			assert!(Pallet::<Test>::do_try_state().is_ok());
		}
	})
}

#[test]
fn record_xcm_works() {
	let balances = vec![(ALICE, INITIAL_BALANCE)];
	new_test_ext_with_balances(balances).execute_with(|| {
		let message = Xcm::<RuntimeCall>::builder()
			.withdraw_asset((Here, SEND_AMOUNT))
			.buy_execution((Here, SEND_AMOUNT), Unlimited)
			.deposit_asset(AllCounted(1), Junction::AccountId32 { network: None, id: BOB.into() })
			.build();
		// Test default values.
		assert_eq!(ShouldRecordXcm::<Test>::get(), false);
		assert_eq!(RecordedXcm::<Test>::get(), None);

		// By default the message won't be recorded.
		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(message.clone())),
			BaseXcmWeight::get() * 3,
		));
		assert_eq!(RecordedXcm::<Test>::get(), None);

		// We explicitly set the record flag to true so we record the XCM.
		ShouldRecordXcm::<Test>::put(true);
		assert_ok!(XcmPallet::execute(
			RuntimeOrigin::signed(ALICE),
			Box::new(VersionedXcm::from(message.clone())),
			BaseXcmWeight::get() * 3,
		));
		assert_eq!(RecordedXcm::<Test>::get(), Some(message.into()));
	});
}

#[test]
fn execute_initiate_transfer_and_check_sent_event() {
	use crate::Event;
	use sp_tracing::{
		test_log_capture::init_log_capture,
		tracing::{subscriber, Level},
	};

	let (log_capture, subscriber) = init_log_capture(Level::TRACE, true);
	subscriber::with_default(subscriber, || {
		let balances = vec![(ALICE, INITIAL_BALANCE)];
		new_test_ext_with_balances(balances).execute_with(|| {
			let beneficiary: Location =
				Location::new(1, [AccountId32 { network: None, id: BOB.into() }]);
			let fee_asset: Asset = (Parent, SEND_AMOUNT).into();

			let message = Xcm(vec![InitiateReserveWithdraw {
				assets: Wild(All),
				reserve: Parent.into(),
				xcm: Xcm(vec![
					BuyExecution { fees: fee_asset.clone(), weight_limit: Unlimited },
					DepositAsset { assets: All.into(), beneficiary: beneficiary.clone() },
				]),
			}]);

			let result = XcmPallet::execute(
				RuntimeOrigin::signed(ALICE),
				Box::new(VersionedXcm::from(message.clone())),
				BaseXcmWeight::get() * 3,
			);
			assert_ok!(result);

			let sent_msg_id = find_xcm_sent_message_id::<Test>(all_events()).unwrap();
			let sent_message: Xcm<()> = Xcm(vec![
				WithdrawAsset(Assets::new()),
				ClearOrigin,
				BuyExecution { fees: fee_asset.clone(), weight_limit: Unlimited },
				DepositAsset { assets: All.into(), beneficiary: beneficiary.clone() },
				SetTopic(sent_msg_id),
			]);
			assert!(log_capture
				.contains(format!("xcm::send: Sending msg msg={:?}", sent_message).as_str()));

			let origin: Location = AccountId32 { network: None, id: ALICE.into() }.into();
			assert_eq!(
				last_events(2),
				vec![
					RuntimeEvent::XcmPallet(Event::Sent {
						origin,
						destination: Parent.into(),
						message: Xcm::default(),
						message_id: sent_msg_id,
					}),
					RuntimeEvent::XcmPallet(Event::Attempted {
						outcome: Outcome::Complete { used: Weight::from_parts(1_000, 1_000) }
					}),
				]
			);
		})
	});
}

#[test]
fn deliver_failure_with_expect_error() {
	use sp_tracing::{
		test_log_capture::init_log_capture,
		tracing::{subscriber, Level},
	};

	let (log_capture, subscriber) = init_log_capture(Level::TRACE, true);
	subscriber::with_default(subscriber, || {
		let balances = vec![(ALICE, INITIAL_BALANCE)];

		new_test_ext_with_balances(balances).execute_with(|| {
			let message = Xcm(vec![InitiateReserveWithdraw {
				assets: Wild(All),
				reserve: Parent.into(),
				xcm: Xcm(vec![
					ExpectError(Some((1, xcm::latest::Error::Unimplemented)))
				]),
			}]);

			let result = XcmPallet::execute(
				RuntimeOrigin::signed(ALICE),
				Box::new(VersionedXcm::from(message.clone())),
				BaseXcmWeight::get() * 3,
			);

			// Expect an error from the send operation
			assert!(result.is_err());

			// Check logs for send attempt and failure
			assert!(log_capture.contains("xcm::send: Sending msg msg=Xcm([WithdrawAsset(Assets([])), ClearOrigin, ExpectError(Some((1, Unimplemented))), SetTopic("));
			assert!(log_capture.contains("xcm::send: XCM failed to deliver with error error=Transport(\"Intentional deliver failure used in tests\")"));
		})
	});
}

#[test]
fn query_weight_to_asset_fee_noop() {
	new_test_ext_with_balances(vec![]).execute_with(|| {
		let weight = Weight::from_parts(4_000_000_000, 3800);
		let asset_id = AssetId(Location::here());

		assert_storage_noop!(XcmPallet::query_weight_to_asset_fee::<Trader>(
			weight,
			asset_id.into()
		)
		.unwrap());
	})
}
