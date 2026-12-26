// This file is part of Cumulus.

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

//! Tests for the Westmint (Westend Assets Hub) chain.

use alloy_core::{
	primitives::{IntoLogData, U256},
	sol_types::{sol_data, SolCall, SolType},
};
use approx::assert_relative_eq;
use asset_hub_westend_runtime::{
	staking, xcm_config,
	xcm_config::{
		bridging, CheckingAccount, LocationToAccountId, StakingPot,
		TrustBackedAssetsPalletLocation, UniquesConvertedConcreteId, UniquesPalletLocation,
		WestendLocation, XcmConfig,
	},
	AllPalletsWithoutSystem, AssetRewards, Assets, Balances, Block, Dap, Executive,
	ExistentialDeposit, ForeignAssets, ForeignAssetsInstance, MetadataDepositBase,
	MetadataDepositPerByte, ParachainSystem, PolkadotXcm, PoolAssets, Proxy, Revive, Runtime,
	RuntimeBlockWeights, RuntimeCall, RuntimeEvent, RuntimeOrigin, SessionKeys,
	ToRococoXcmRouterInstance, TrustBackedAssetsInstance, TxExtension, UncheckedExtrinsic, Uniques,
	WeightToFee, XcmpQueue, OUTSIDE_FRAME_LOGS_CAP_ONCE_ENABLED, TRUST_BACKED_ASSETS_PRECOMPILE,
};
pub use asset_hub_westend_runtime::{AssetConversion, AssetDeposit, CollatorSelection, System};
use asset_test_utils::{
	test_cases::exchange_asset_on_asset_hub_works, test_cases_over_bridge::TestBridgingConfig,
	CollatorSessionKey, CollatorSessionKeys, ExtBuilder, GovernanceOrigin, SlotDurations,
};
use assets_common::local_and_foreign_assets::ForeignAssetReserveData;
use codec::{Decode, Encode};
use ethereum_standards::{IERC20, IERC20::IERC20Events};
use frame_support::{
	assert_err, assert_noop, assert_ok, parameter_types,
	traits::{
		fungible::{self, Inspect, Mutate},
		fungibles::{
			self, Create, Inspect as FungiblesInspect, InspectEnumerable, Mutate as FungiblesMutate,
		},
		tokens::asset_ops::{
			common_strategies::{Bytes, Owner},
			Inspect as InspectUniqueAsset,
		},
		ContainsPair, Hooks, SignedTransactionBuilder,
	},
	weights::{Weight, WeightToFee as WeightToFeeT},
};
use hex_literal::hex;
use pallet_assets_precompiles::{AssetPrecompileConfig, InlineIdConfig};
use pallet_revive::{
	evm::{fees::InfoT as _, HashesOrTransactionInfos},
	test_utils::builder::{BareCallBuilder, BareInstantiateBuilder, Contract, EthCallBuilder},
	AddressMapper, Code, TransactionLimits,
};
use pallet_revive_fixtures::{compile_module, compile_module_with_type, FixtureType};
use pallet_uniques::{asset_ops::Item, asset_strategies::Attribute};
use parachains_common::{AccountId, AssetIdForTrustBackedAssets, AuraId, Balance};
use sp_authority_discovery::AuthorityId as AuthorityDiscoveryId;
use sp_consensus_aura::SlotDuration;
use sp_core::{crypto::Ss58Codec, H160, H256};
use sp_keyring::Sr25519Keyring;
use sp_runtime::{
	generic::Era,
	traits::{MaybeEquivalence, TryConvertInto},
	Either, MultiAddress, MultiSignature,
};
use sp_staking::budget::IssuanceCurve;
use sp_tracing::capture_test_logs;
use std::convert::Into;
use testnet_parachains_constants::westend::{
	consensus::*,
	currency::{CENTS, UNITS},
};
use westend_runtime_constants::system_parachain::ASSET_HUB_ID;
use xcm::{
	latest::{
		prelude::{Assets as XcmAssets, *},
		ROCOCO_GENESIS_HASH,
	},
	VersionedXcm,
};
use xcm_builder::{
	unique_instances::UniqueInstancesAdapter as NewNftAdapter, MatchInClassInstances, NoChecking,
	NonFungiblesAdapter as OldNftAdapter, WithLatestLocationConverter,
};
use xcm_executor::{
	traits::{ConvertLocation, TransactAsset, WeightTrader},
	AssetsInHolding,
};
use xcm_runtime_apis::conversions::LocationToAccountHelper;

use sp_runtime::traits::OpaqueKeys;

const ALICE: [u8; 32] = [1u8; 32];
const BOB: [u8; 32] = [2u8; 32];
const SOME_ASSET_ADMIN: [u8; 32] = [5u8; 32];
const MILLISECONDS_PER_HOUR: u64 = 60 * 60 * 1000;

parameter_types! {
	pub Governance: GovernanceOrigin<RuntimeOrigin> = GovernanceOrigin::Origin(RuntimeOrigin::root());
}

type AssetIdForTrustBackedAssetsConvert =
	assets_common::AssetIdForTrustBackedAssetsConvert<TrustBackedAssetsPalletLocation>;

type RuntimeHelper = asset_test_utils::RuntimeHelper<Runtime, AllPalletsWithoutSystem>;

fn collator_session_key(account: [u8; 32]) -> CollatorSessionKey<Runtime> {
	CollatorSessionKey::new(
		AccountId::from(account),
		AccountId::from(account),
		SessionKeys {
			aura: AuraId::from(sp_core::sr25519::Public::from_raw(account)),
			authority_discovery: AuthorityDiscoveryId::from(sp_core::sr25519::Public::from_raw(
				account,
			)),
		},
	)
}

fn collator_session_keys() -> CollatorSessionKeys<Runtime> {
	CollatorSessionKeys::default().add(collator_session_key(ALICE))
}

fn slot_durations() -> SlotDurations {
	SlotDurations {
		relay: SlotDuration::from_millis(RELAY_CHAIN_SLOT_DURATION_MILLIS.into()),
		para: SlotDuration::from_millis(SLOT_DURATION),
	}
}

/// Build a bare_instantiate call.
fn bare_instantiate(origin: &AccountId, code: Vec<u8>) -> BareInstantiateBuilder<Runtime> {
	let origin = RuntimeOrigin::signed(origin.clone());
	BareInstantiateBuilder::<Runtime>::bare_instantiate(origin, Code::Upload(code))
}

fn construct_extrinsic(sender: Sr25519Keyring, call: RuntimeCall) -> UncheckedExtrinsic {
	let nonce = frame_system::Pallet::<Runtime>::account(&AccountId::from(sender.public())).nonce;
	construct_extrinsic_with_nonce(sender, call, nonce)
}

fn construct_extrinsic_with_nonce(
	sender: Sr25519Keyring,
	call: RuntimeCall,
	nonce: u32,
) -> UncheckedExtrinsic {
	let account_id = AccountId::from(sender.public());
	let tx_ext: TxExtension = (
		frame_system::AuthorizeCall::<Runtime>::new(),
		frame_system::CheckNonZeroSender::<Runtime>::new(),
		frame_system::CheckSpecVersion::<Runtime>::new(),
		frame_system::CheckTxVersion::<Runtime>::new(),
		frame_system::CheckGenesis::<Runtime>::new(),
		frame_system::CheckEra::<Runtime>::from(Era::immortal()),
		frame_system::CheckNonce::<Runtime>::from(nonce),
		frame_system::CheckWeight::<Runtime>::new(),
		pallet_pgas_allowance::ChargePGAS::<
			Runtime,
			pallet_asset_conversion_tx_payment::ChargeAssetTxPayment<Runtime>,
		>::from(pallet_asset_conversion_tx_payment::ChargeAssetTxPayment::<Runtime>::from(
			0, None,
		)),
		frame_metadata_hash_extension::CheckMetadataHash::new(false),
		Default::default(),
	)
		.into();
	let payload = sp_runtime::generic::SignedPayload::new(call.clone(), tx_ext.clone()).unwrap();
	let signature = payload.using_encoded(|e| sender.sign(e));
	UncheckedExtrinsic::new_signed_transaction(
		call,
		account_id.into(),
		MultiSignature::Sr25519(signature),
		tx_ext,
	)
}

#[test]
fn test_buy_and_refund_weight_in_native() {
	ExtBuilder::<Runtime>::default()
		.with_tracing()
		.with_collators(vec![AccountId::from(ALICE)])
		.with_session_keys(collator_session_keys().session_keys())
		.build()
		.execute_with(|| {
			let bob: AccountId = SOME_ASSET_ADMIN.into();
			let staking_pot = CollatorSelection::account_id();
			let native_location = WestendLocation::get();
			let initial_balance = 200 * UNITS;

			assert_ok!(Balances::mint_into(&bob, initial_balance));
			assert_ok!(Balances::mint_into(&staking_pot, initial_balance));

			// prepare input to buy weight.
			let weight = Weight::from_parts(4_000_000_000, 0);
			let fee = WeightToFee::weight_to_fee(&weight);
			let extra_amount = 100;
			let ctx = XcmContext { origin: None, message_id: XcmHash::default(), topic: None };
			let payment: Asset = (native_location.clone(), fee + extra_amount).into();

			// Withdraw from bob to create proper AssetsInHolding with imbalances
			let bob_location: Location =
				Junction::AccountId32 { network: None, id: bob.into() }.into();
			let payment_holding =
				<XcmConfig as xcm_executor::Config>::AssetTransactor::withdraw_asset(
					&payment,
					&bob_location,
					Some(&ctx),
				)
				.expect("Failed to withdraw payment");

			// init trader and buy weight.
			let mut trader = <XcmConfig as xcm_executor::Config>::Trader::new();
			let unused_asset =
				trader.buy_weight(weight, payment_holding, &ctx).expect("Expected Ok");

			// assert.
			let unused_amount = unused_asset
				.fungible
				.get(&native_location.clone().into())
				.map_or(0, |a| a.amount());
			assert_eq!(unused_amount, extra_amount);

			// Record total_issuance after withdraw for accurate final comparison
			let total_issuance_after_withdraw = Balances::total_issuance();

			// prepare input to refund weight.
			let refund_weight = Weight::from_parts(1_000_000_000, 0);
			let refund = WeightToFee::weight_to_fee(&refund_weight);

			// refund.
			let actual_refund = trader.refund_weight(refund_weight, &ctx).unwrap();
			let actual_refund_amount = actual_refund
				.fungible
				.get(&native_location.clone().into())
				.map_or(0, |a| a.amount());
			assert_eq!(actual_refund_amount, refund);

			// assert.
			assert_eq!(Balances::balance(&staking_pot), initial_balance);
			// only after `trader` is dropped we expect the fee to be resolved into the treasury
			// account.
			drop(trader);
			assert_eq!(Balances::balance(&staking_pot), initial_balance + fee - refund);
			// With imbalance accounting, total_issuance should match what it was after withdraw
			assert_eq!(Balances::total_issuance(), total_issuance_after_withdraw);
		})
}

#[test]
fn test_buy_and_refund_weight_with_swap_local_asset_xcm_trader() {
	ExtBuilder::<Runtime>::default()
		.with_tracing()
		.with_collators(vec![AccountId::from(ALICE)])
		.with_session_keys(collator_session_keys().session_keys())
		.build()
		.execute_with(|| {
			let bob: AccountId = SOME_ASSET_ADMIN.into();
			let staking_pot = CollatorSelection::account_id();
			let asset_1: u32 = 1;
			let native_location = WestendLocation::get();
			let asset_1_location =
				AssetIdForTrustBackedAssetsConvert::convert_back(&asset_1).unwrap();
			// bob's initial balance for native and `asset1` assets.
			let initial_balance = 200 * UNITS;
			// liquidity for both arms of (native, asset1) pool.
			let pool_liquidity = 100 * UNITS;

			// init asset, balances and pool.
			assert_ok!(<Assets as Create<_>>::create(asset_1, bob.clone(), true, 10));

			assert_ok!(Assets::mint_into(asset_1, &bob, initial_balance));
			assert_ok!(Balances::mint_into(&bob, initial_balance));
			assert_ok!(Balances::mint_into(&staking_pot, initial_balance));

			assert_ok!(AssetConversion::create_pool(
				RuntimeHelper::origin_of(bob.clone()),
				Box::new(
					xcm::v5::Location::try_from(native_location.clone()).expect("conversion works")
				),
				Box::new(
					xcm::v5::Location::try_from(asset_1_location.clone())
						.expect("conversion works")
				)
			));

			assert_ok!(AssetConversion::add_liquidity(
				RuntimeHelper::origin_of(bob.clone()),
				Box::new(
					xcm::v5::Location::try_from(native_location.clone()).expect("conversion works")
				),
				Box::new(
					xcm::v5::Location::try_from(asset_1_location.clone())
						.expect("conversion works")
				),
				pool_liquidity,
				pool_liquidity,
				1,
				1,
				bob.clone(),
			));

			// keep initial total issuance to assert later.
			let native_total_issuance = Balances::total_issuance();

			// prepare input to buy weight.
			let weight = Weight::from_parts(4_000_000_000, 0);
			let fee = WeightToFee::weight_to_fee(&weight);
			let asset_fee = AssetConversion::get_amount_in(
				<Runtime as pallet_asset_conversion::Config>::LPFee::get(),
				&fee,
				&pool_liquidity,
				&pool_liquidity,
			)
			.unwrap();
			let extra_amount = 100;
			let ctx = XcmContext { origin: None, message_id: XcmHash::default(), topic: None };
			let payment: Asset = (asset_1_location.clone(), asset_fee + extra_amount).into();

			// Withdraw from bob to create proper AssetsInHolding with imbalances
			let bob_location: Location =
				Junction::AccountId32 { network: None, id: bob.into() }.into();
			let payment_holding =
				<XcmConfig as xcm_executor::Config>::AssetTransactor::withdraw_asset(
					&payment,
					&bob_location,
					Some(&ctx),
				)
				.expect("Failed to withdraw payment");

			// init trader and buy weight.
			let mut trader = <XcmConfig as xcm_executor::Config>::Trader::new();
			let unused_asset =
				trader.buy_weight(weight, payment_holding, &ctx).expect("Expected Ok");

			// assert.
			let unused_amount = unused_asset
				.fungible
				.get(&asset_1_location.clone().into())
				.map_or(0, |a| a.amount());
			assert_eq!(unused_amount, extra_amount);

			// Record total issuance after withdraw for accurate final comparison
			let asset_total_issuance_after_withdraw = Assets::total_issuance(asset_1);

			// prepare input to refund weight.
			let refund_weight = Weight::from_parts(1_000_000_000, 0);
			let refund = WeightToFee::weight_to_fee(&refund_weight);
			let (reserve1, reserve2) = AssetConversion::get_reserves(
				xcm::v5::Location::try_from(native_location).expect("conversion works"),
				xcm::v5::Location::try_from(asset_1_location.clone()).expect("conversion works"),
			)
			.unwrap();
			let asset_refund = AssetConversion::get_amount_out(
				<Runtime as pallet_asset_conversion::Config>::LPFee::get(),
				&refund,
				&reserve1,
				&reserve2,
			)
			.unwrap();

			// refund.
			let actual_refund = trader.refund_weight(refund_weight, &ctx).unwrap();
			let actual_refund_amount = actual_refund
				.fungible
				.get(&asset_1_location.clone().into())
				.map_or(0, |a| a.amount());
			assert_eq!(actual_refund_amount, asset_refund);

			// assert.
			assert_eq!(Balances::balance(&staking_pot), initial_balance);
			// only after `trader` is dropped we expect the fee to be resolved into the treasury
			// account.
			drop(trader);
			assert_eq!(Balances::balance(&staking_pot), initial_balance + fee - refund);
			// With imbalance accounting, total_issuance should match what it was after withdraw
			assert_eq!(Assets::total_issuance(asset_1), asset_total_issuance_after_withdraw);
			assert_eq!(Balances::total_issuance(), native_total_issuance);
		})
}

#[test]
fn test_buy_and_refund_weight_with_swap_foreign_asset_xcm_trader() {
	ExtBuilder::<Runtime>::default()
		.with_tracing()
		.with_collators(vec![AccountId::from(ALICE)])
		.with_session_keys(collator_session_keys().session_keys())
		.build()
		.execute_with(|| {
			let bob: AccountId = SOME_ASSET_ADMIN.into();
			let staking_pot = CollatorSelection::account_id();
			let native_location =
				xcm::v5::Location::try_from(WestendLocation::get()).expect("conversion works");
			let foreign_location = xcm::v5::Location {
				parents: 1,
				interior: (
					xcm::v5::Junction::Parachain(1234),
					xcm::v5::Junction::GeneralIndex(12345),
				)
					.into(),
			};
			// bob's initial balance for native and `asset1` assets.
			let initial_balance = 200 * UNITS;
			// liquidity for both arms of (native, asset1) pool.
			let pool_liquidity = 100 * UNITS;

			// init asset, balances and pool.
			assert_ok!(<ForeignAssets as Create<_>>::create(
				foreign_location.clone(),
				bob.clone(),
				true,
				10
			));

			assert_ok!(ForeignAssets::mint_into(foreign_location.clone(), &bob, initial_balance));
			assert_ok!(Balances::mint_into(&bob, initial_balance));
			assert_ok!(Balances::mint_into(&staking_pot, initial_balance));

			assert_ok!(AssetConversion::create_pool(
				RuntimeHelper::origin_of(bob.clone()),
				Box::new(native_location.clone()),
				Box::new(foreign_location.clone())
			));

			assert_ok!(AssetConversion::add_liquidity(
				RuntimeHelper::origin_of(bob.clone()),
				Box::new(native_location.clone()),
				Box::new(foreign_location.clone()),
				pool_liquidity,
				pool_liquidity,
				1,
				1,
				bob.clone(),
			));

			// keep initial total issuance to assert later.
			let native_total_issuance = Balances::total_issuance();

			// prepare input to buy weight.
			let weight = Weight::from_parts(4_000_000_000, 0);
			let fee = WeightToFee::weight_to_fee(&weight);
			let asset_fee = AssetConversion::get_amount_in(
				<Runtime as pallet_asset_conversion::Config>::LPFee::get(),
				&fee,
				&pool_liquidity,
				&pool_liquidity,
			)
			.unwrap();
			let extra_amount = 100;
			let ctx = XcmContext { origin: None, message_id: XcmHash::default(), topic: None };
			let payment: Asset = (foreign_location.clone(), asset_fee + extra_amount).into();

			// Withdraw from bob to create proper AssetsInHolding with imbalances
			let bob_location: Location =
				Junction::AccountId32 { network: None, id: bob.into() }.into();
			let payment_holding =
				<XcmConfig as xcm_executor::Config>::AssetTransactor::withdraw_asset(
					&payment,
					&bob_location,
					Some(&ctx),
				)
				.expect("Failed to withdraw payment");

			// init trader and buy weight.
			let mut trader = <XcmConfig as xcm_executor::Config>::Trader::new();
			let unused_asset =
				trader.buy_weight(weight, payment_holding, &ctx).expect("Expected Ok");

			// assert.
			let unused_amount = unused_asset
				.fungible
				.get(&foreign_location.clone().into())
				.map_or(0, |a| a.amount());
			assert_eq!(unused_amount, extra_amount);

			// Record total issuance after withdraw for accurate final comparison
			let asset_total_issuance_after_withdraw =
				ForeignAssets::total_issuance(foreign_location.clone());

			// prepare input to refund weight.
			let refund_weight = Weight::from_parts(1_000_000_000, 0);
			let refund = WeightToFee::weight_to_fee(&refund_weight);
			let (reserve1, reserve2) =
				AssetConversion::get_reserves(native_location, foreign_location.clone()).unwrap();
			let asset_refund = AssetConversion::get_amount_out(
				<Runtime as pallet_asset_conversion::Config>::LPFee::get(),
				&refund,
				&reserve1,
				&reserve2,
			)
			.unwrap();

			// refund.
			let actual_refund = trader.refund_weight(refund_weight, &ctx).unwrap();
			let actual_refund_amount = actual_refund
				.fungible
				.get(&foreign_location.clone().into())
				.map_or(0, |a| a.amount());
			assert_eq!(actual_refund_amount, asset_refund);

			// assert.
			assert_eq!(Balances::balance(&staking_pot), initial_balance);
			// only after `trader` is dropped we expect the fee to be resolved into the treasury
			// account.
			drop(trader);
			assert_eq!(Balances::balance(&staking_pot), initial_balance + fee - refund);
			// With imbalance accounting, total_issuance should match what it was after withdraw
			assert_eq!(
				ForeignAssets::total_issuance(foreign_location),
				asset_total_issuance_after_withdraw
			);
			assert_eq!(Balances::total_issuance(), native_total_issuance);
		})
}

#[test]
fn test_asset_xcm_take_first_trader_refund_not_possible_since_amount_less_than_ed() {
	ExtBuilder::<Runtime>::default()
		.with_tracing()
		.with_collators(vec![AccountId::from(ALICE)])
		.with_session_keys(collator_session_keys().session_keys())
		.build()
		.execute_with(|| {
			// We need root origin to create a sufficient asset
			// We set existential deposit to be identical to the one for Balances first
			assert_ok!(Assets::force_create(
				RuntimeHelper::root_origin(),
				1.into(),
				AccountId::from(ALICE).into(),
				true,
				ExistentialDeposit::get()
			));

			let mut trader = <XcmConfig as xcm_executor::Config>::Trader::new();
			let ctx = XcmContext { origin: None, message_id: XcmHash::default(), topic: None };

			// Set Alice as block author, who will receive fees
			RuntimeHelper::run_to_block(2, AccountId::from(ALICE));

			// We are going to buy small amount
			let bought = Weight::from_parts(500_000_000u64, 0);

			let asset_location = AssetIdForTrustBackedAssetsConvert::convert_back(&1).unwrap();

			let amount_bought = WeightToFee::weight_to_fee(&bought);

			assert!(
				amount_bought < ExistentialDeposit::get(),
				"we are testing what happens when the amount does not exceed ED"
			);

			let asset: Asset = (asset_location.clone(), amount_bought).into();

			// Mint the asset to alice so we can withdraw it
			// Need to mint at least ED to satisfy minimum balance requirement
			let mint_amount = amount_bought.max(ExistentialDeposit::get() + 1);
			assert_ok!(Assets::mint(
				RuntimeHelper::origin_of(AccountId::from(ALICE)),
				1.into(),
				AccountId::from(ALICE).into(),
				mint_amount
			));

			// Withdraw to create proper AssetsInHolding
			let alice_location: Location =
				Junction::AccountId32 { network: None, id: ALICE.into() }.into();
			let asset_holding =
				<XcmConfig as xcm_executor::Config>::AssetTransactor::withdraw_asset(
					&asset,
					&alice_location,
					Some(&ctx),
				)
				.expect("Failed to withdraw asset");

			// Buy weight should return an error (asset is returned in error)
			let result = trader.buy_weight(bought, asset_holding, &ctx);
			assert!(result.is_err());
			if let Err((returned_asset, xcm_error)) = result {
				assert_eq!(xcm_error, XcmError::TooExpensive);
				// The asset should be returned (we minted mint_amount, so expect that back)
				assert_eq!(
					returned_asset.fungible.get(&asset_location.into()).map_or(0, |a| a.amount()),
					mint_amount
				);
			}

			// not credited since the ED is higher than this value
			assert_eq!(Assets::balance(1, AccountId::from(ALICE)), 0);

			// We also need to ensure the total supply did not increase
			assert_eq!(Assets::total_supply(1), 0);
		});
}

#[test]
fn test_asset_xcm_take_first_trader_not_possible_for_non_sufficient_assets() {
	ExtBuilder::<Runtime>::default()
		.with_tracing()
		.with_collators(vec![AccountId::from(ALICE)])
		.with_session_keys(collator_session_keys().session_keys())
		.build()
		.execute_with(|| {
			// Create a non-sufficient asset with specific existential deposit
			let minimum_asset_balance = 1_000_000_u128;
			assert_ok!(Assets::force_create(
				RuntimeHelper::root_origin(),
				1.into(),
				AccountId::from(ALICE).into(),
				false,
				minimum_asset_balance
			));

			// We first mint enough asset for the account to exist for assets
			assert_ok!(Assets::mint(
				RuntimeHelper::origin_of(AccountId::from(ALICE)),
				1.into(),
				AccountId::from(ALICE).into(),
				minimum_asset_balance
			));

			let mut trader = <XcmConfig as xcm_executor::Config>::Trader::new();
			let ctx = XcmContext { origin: None, message_id: XcmHash::default(), topic: None };

			// Set Alice as block author, who will receive fees
			RuntimeHelper::run_to_block(2, AccountId::from(ALICE));

			// We are going to buy 4e9 weight
			let bought = Weight::from_parts(4_000_000_000u64, 0);

			// lets calculate amount needed
			let asset_amount_needed = WeightToFee::weight_to_fee(&bought);

			let asset_location = AssetIdForTrustBackedAssetsConvert::convert_back(&1).unwrap();

			let asset: Asset = (asset_location.clone(), asset_amount_needed).into();

			// Mint additional asset to alice for this test
			assert_ok!(Assets::mint(
				RuntimeHelper::origin_of(AccountId::from(ALICE)),
				1.into(),
				AccountId::from(ALICE).into(),
				asset_amount_needed
			));

			// Withdraw to create proper AssetsInHolding
			let alice_location: Location =
				Junction::AccountId32 { network: None, id: ALICE.into() }.into();
			let asset_holding =
				<XcmConfig as xcm_executor::Config>::AssetTransactor::withdraw_asset(
					&asset,
					&alice_location,
					Some(&ctx),
				)
				.expect("Failed to withdraw asset");

			// Make sure buy_weight returns an error (asset is returned in error)
			let result = trader.buy_weight(bought, asset_holding, &ctx);
			assert!(result.is_err());
			if let Err((returned_asset, xcm_error)) = result {
				assert_eq!(xcm_error, XcmError::TooExpensive);
				// The asset should be returned
				assert_eq!(
					returned_asset.fungible.get(&asset_location.into()).map_or(0, |a| a.amount()),
					asset_amount_needed
				);
			}

			// Drop trader
			drop(trader);

			// Make sure author(Alice) has NOT received the amount
			assert_eq!(Assets::balance(1, AccountId::from(ALICE)), minimum_asset_balance);

			// We also need to ensure the total supply NOT increased
			assert_eq!(Assets::total_supply(1), minimum_asset_balance);
		});
}

fn test_nft_asset_transactor_works<T: TransactAsset>() {
	ExtBuilder::<Runtime>::default()
		.with_tracing()
		.with_collators(vec![AccountId::from(ALICE)])
		.with_session_keys(collator_session_keys().session_keys())
		.build()
		.execute_with(|| {
			let collection_id = 42;
			let item_id = 101;

			let alice = AccountId::from(ALICE);
			let bob = AccountId::from(BOB);
			let ctx = XcmContext { origin: None, message_id: XcmHash::default(), topic: None };

			assert_ok!(Balances::mint_into(&alice, 2 * UNITS));

			assert_ok!(Uniques::create(
				RuntimeHelper::origin_of(alice.clone()),
				collection_id,
				MultiAddress::Id(alice.clone()),
			));

			assert_ok!(Uniques::mint(
				RuntimeHelper::origin_of(alice.clone()),
				collection_id,
				item_id,
				MultiAddress::Id(bob.clone()),
			));

			let attr_key = vec![0xA, 0xA, 0xB, 0xB];
			let attr_value = vec![0xC, 0x0, 0x0, 0x1, 0xF, 0x0, 0x0, 0xD];

			assert_ok!(Uniques::set_attribute(
				RuntimeHelper::origin_of(alice.clone()),
				collection_id,
				Some(item_id),
				attr_key.clone().try_into().unwrap(),
				attr_value.clone().try_into().unwrap(),
			));

			let collection_location = UniquesPalletLocation::get()
				.appended_with(GeneralIndex(collection_id.into()))
				.unwrap();
			let item_asset: Asset =
				(collection_location.clone(), AssetInstance::Index(item_id.into())).into();

			let alice_account_location: Location = alice.clone().into();
			let bob_account_location: Location = bob.clone().into();

			// Can't deposit the token that isn't withdrawn - create AssetsInHolding for NFT
			let item_holding = AssetsInHolding::new_from_non_fungible(
				collection_location.clone().into(),
				AssetInstance::Index(item_id.into()),
			);
			let deposit_result =
				T::deposit_asset(item_holding, &alice_account_location, Some(&ctx));
			assert!(matches!(deposit_result, Err((_, XcmError::FailedToTransactAsset(_)))));

			// Alice isn't the owner, she can't withdraw the token
			assert_noop!(
				T::withdraw_asset(&item_asset, &alice_account_location, Some(&ctx),),
				XcmError::FailedToTransactAsset("NoPermission")
			);

			// Bob, the owner, can withdraw the token
			let withdrawn_holding =
				T::withdraw_asset(&item_asset, &bob_account_location, Some(&ctx))
					.expect("Withdraw should succeed");

			// The token is withdrawn
			assert_eq!(
				Item::<Uniques>::inspect(&(collection_id, item_id), Owner::default()),
				Err(pallet_uniques::Error::<Runtime>::UnknownItem.into()),
			);

			// But the attribute data is preserved as the pallet-uniques works that way.
			assert_eq!(
				Item::<Uniques>::inspect(
					&(collection_id, item_id),
					Bytes(Attribute(attr_key.as_slice()))
				),
				Ok(attr_value.clone()),
			);

			// Can't withdraw the already withdrawn token
			assert_err!(
				T::withdraw_asset(&item_asset, &bob_account_location, Some(&ctx),),
				XcmError::FailedToTransactAsset("UnknownCollection")
			);

			// Deposit the token to alice using the withdrawn holding
			assert_ok!(T::deposit_asset(withdrawn_holding, &alice_account_location, Some(&ctx),));

			// The token is deposited
			assert_eq!(
				Item::<Uniques>::inspect(&(collection_id, item_id), Owner::default()),
				Ok(alice.clone()),
			);

			// The attribute data is the same
			assert_eq!(
				Item::<Uniques>::inspect(
					&(collection_id, item_id),
					Bytes(Attribute(attr_key.as_slice()))
				),
				Ok(attr_value.clone()),
			);

			// Can't deposit the token twice - create new AssetsInHolding for NFT
			let item_holding_again = AssetsInHolding::new_from_non_fungible(
				collection_location.clone().into(),
				AssetInstance::Index(item_id.into()),
			);
			let deposit_twice_result =
				T::deposit_asset(item_holding_again, &alice_account_location, Some(&ctx));
			assert!(matches!(deposit_twice_result, Err((_, XcmError::FailedToTransactAsset(_)))));

			// Transfer the token directly
			assert_ok!(T::transfer_asset(
				&item_asset,
				&alice_account_location,
				&bob_account_location,
				&ctx,
			));

			// The token's owner has changed
			assert_eq!(
				Item::<Uniques>::inspect(&(collection_id, item_id), Owner::default()),
				Ok(bob.clone()),
			);

			// The attribute data is the same
			assert_eq!(
				Item::<Uniques>::inspect(
					&(collection_id, item_id),
					Bytes(Attribute(attr_key.as_slice()))
				),
				Ok(attr_value.clone()),
			);
		});
}

#[test]
fn test_new_nft_config_works_as_the_old_one() {
	type OldNftTransactor = OldNftAdapter<
		Uniques,
		UniquesConvertedConcreteId,
		LocationToAccountId,
		AccountId,
		NoChecking,
		CheckingAccount,
	>;

	type NewNftTransactor = NewNftAdapter<
		AccountId,
		LocationToAccountId,
		MatchInClassInstances<UniquesConvertedConcreteId>,
		Item<Uniques>,
	>;

	test_nft_asset_transactor_works::<OldNftTransactor>();
	test_nft_asset_transactor_works::<NewNftTransactor>();
}

#[test]
fn test_assets_balances_api_works() {
	use assets_common::runtime_api::runtime_decl_for_fungibles_api::FungiblesApi;

	ExtBuilder::<Runtime>::default()
		.with_tracing()
		.with_collators(vec![AccountId::from(ALICE)])
		.with_session_keys(collator_session_keys().session_keys())
		.build()
		.execute_with(|| {
			let local_asset_id = 1;
			let foreign_asset_id_location = xcm::v5::Location {
				parents: 1,
				interior: [
					xcm::v5::Junction::Parachain(1234),
					xcm::v5::Junction::GeneralIndex(12345),
				]
				.into(),
			};

			// check before
			assert_eq!(Assets::balance(local_asset_id, AccountId::from(ALICE)), 0);
			assert_eq!(
				ForeignAssets::balance(foreign_asset_id_location.clone(), AccountId::from(ALICE)),
				0
			);
			assert_eq!(Balances::free_balance(AccountId::from(ALICE)), 0);
			assert!(Runtime::query_account_balances(AccountId::from(ALICE))
				.unwrap()
				.try_as::<XcmAssets>()
				.unwrap()
				.is_none());

			// Drip some balance
			use frame_support::traits::fungible::Mutate;
			let some_currency = ExistentialDeposit::get();
			Balances::mint_into(&AccountId::from(ALICE), some_currency).unwrap();

			// We need root origin to create a sufficient asset
			let minimum_asset_balance = 3333333_u128;
			assert_ok!(Assets::force_create(
				RuntimeHelper::root_origin(),
				local_asset_id.into(),
				AccountId::from(ALICE).into(),
				true,
				minimum_asset_balance
			));

			// We first mint enough asset for the account to exist for assets
			assert_ok!(Assets::mint(
				RuntimeHelper::origin_of(AccountId::from(ALICE)),
				local_asset_id.into(),
				AccountId::from(ALICE).into(),
				minimum_asset_balance
			));

			// create foreign asset
			let foreign_asset_minimum_asset_balance = 3333333_u128;
			assert_ok!(ForeignAssets::force_create(
				RuntimeHelper::root_origin(),
				foreign_asset_id_location.clone(),
				AccountId::from(SOME_ASSET_ADMIN).into(),
				false,
				foreign_asset_minimum_asset_balance
			));

			// We first mint enough asset for the account to exist for assets
			assert_ok!(ForeignAssets::mint(
				RuntimeHelper::origin_of(AccountId::from(SOME_ASSET_ADMIN)),
				foreign_asset_id_location.clone(),
				AccountId::from(ALICE).into(),
				6 * foreign_asset_minimum_asset_balance
			));

			// check after
			assert_eq!(
				Assets::balance(local_asset_id, AccountId::from(ALICE)),
				minimum_asset_balance
			);
			assert_eq!(
				ForeignAssets::balance(foreign_asset_id_location.clone(), AccountId::from(ALICE)),
				6 * minimum_asset_balance
			);
			assert_eq!(Balances::free_balance(AccountId::from(ALICE)), some_currency);

			let result: XcmAssets = Runtime::query_account_balances(AccountId::from(ALICE))
				.unwrap()
				.try_into()
				.unwrap();
			assert_eq!(result.len(), 3);

			// check currency
			assert!(result.inner().iter().any(|asset| {
				asset.eq(
				&assets_common::fungible_conversion::convert_balance::<WestendLocation, Balance>(
					some_currency
				)
				.unwrap()
			)
			}));
			// check trusted asset
			assert!(result.inner().iter().any(|asset| {
				asset.eq(&(
					AssetIdForTrustBackedAssetsConvert::convert_back(&local_asset_id).unwrap(),
					minimum_asset_balance,
				)
					.into())
			}));
			// check foreign asset
			assert!(result.inner().iter().any(|asset| {
				asset.eq(&(
					WithLatestLocationConverter::<xcm::v5::Location>::convert_back(
						&foreign_asset_id_location,
					)
					.unwrap(),
					6 * foreign_asset_minimum_asset_balance,
				)
					.into())
			}));
		});
}

#[test]
fn authorized_aliases_work() {
	ExtBuilder::<Runtime>::default()
		.with_tracing()
		.with_collators(vec![AccountId::from(ALICE)])
		.with_session_keys(collator_session_keys().session_keys())
		.build()
		.execute_with(|| {
			let alice: AccountId = ALICE.into();
			let local_alice = Location::new(0, AccountId32 { network: None, id: ALICE });
			let alice_on_sibling_para =
				Location::new(1, [Parachain(42), AccountId32 { network: None, id: ALICE }]);
			let alice_on_relay = Location::new(1, AccountId32 { network: None, id: ALICE });
			let bob_on_relay = Location::new(1, AccountId32 { network: None, id: [42_u8; 32] });

			assert_ok!(Balances::mint_into(&alice, 2 * UNITS));

			// neither `alice_on_sibling_para`, `alice_on_relay`, `bob_on_relay` are allowed to
			// alias into `local_alice`
			for aliaser in [&alice_on_sibling_para, &alice_on_relay, &bob_on_relay] {
				assert!(!<XcmConfig as xcm_executor::Config>::Aliasers::contains(
					aliaser,
					&local_alice
				));
			}

			// Alice explicitly authorizes `alice_on_sibling_para` to alias her local account
			assert_ok!(PolkadotXcm::add_authorized_alias(
				RuntimeHelper::origin_of(alice.clone()),
				Box::new(alice_on_sibling_para.clone().into()),
				None
			));

			// `alice_on_sibling_para` now explicitly allowed to alias into `local_alice`
			assert!(<XcmConfig as xcm_executor::Config>::Aliasers::contains(
				&alice_on_sibling_para,
				&local_alice
			));
			// as expected, `alice_on_relay` and `bob_on_relay` still can't alias into `local_alice`
			for aliaser in [&alice_on_relay, &bob_on_relay] {
				assert!(!<XcmConfig as xcm_executor::Config>::Aliasers::contains(
					aliaser,
					&local_alice
				));
			}

			// Alice explicitly authorizes `alice_on_relay` to alias her local account
			assert_ok!(PolkadotXcm::add_authorized_alias(
				RuntimeHelper::origin_of(alice.clone()),
				Box::new(alice_on_relay.clone().into()),
				None
			));
			// Now both `alice_on_relay` and `alice_on_sibling_para` can alias into her local
			// account
			for aliaser in [&alice_on_relay, &alice_on_sibling_para] {
				assert!(<XcmConfig as xcm_executor::Config>::Aliasers::contains(
					aliaser,
					&local_alice
				));
			}

			// Alice removes authorization for `alice_on_relay` to alias her local account
			assert_ok!(PolkadotXcm::remove_authorized_alias(
				RuntimeHelper::origin_of(alice.clone()),
				Box::new(alice_on_relay.clone().into())
			));

			// `alice_on_relay` no longer allowed to alias into `local_alice`
			assert!(!<XcmConfig as xcm_executor::Config>::Aliasers::contains(
				&alice_on_relay,
				&local_alice
			));

			// `alice_on_sibling_para` still allowed to alias into `local_alice`
			assert!(<XcmConfig as xcm_executor::Config>::Aliasers::contains(
				&alice_on_sibling_para,
				&local_alice
			));
		})
}

asset_test_utils::include_teleports_for_native_asset_works!(
	Runtime,
	AllPalletsWithoutSystem,
	XcmConfig,
	CheckingAccount,
	WeightToFee,
	ParachainSystem,
	collator_session_keys(),
	slot_durations(),
	ExistentialDeposit::get(),
	Box::new(|runtime_event_encoded: Vec<u8>| {
		match RuntimeEvent::decode(&mut &runtime_event_encoded[..]) {
			Ok(RuntimeEvent::PolkadotXcm(event)) => Some(event),
			_ => None,
		}
	}),
	1000
);

asset_test_utils::include_teleports_for_foreign_assets_works!(
	Runtime,
	AllPalletsWithoutSystem,
	XcmConfig,
	CheckingAccount,
	WeightToFee,
	ParachainSystem,
	LocationToAccountId,
	ForeignAssetsInstance,
	collator_session_keys(),
	slot_durations(),
	ExistentialDeposit::get(),
	Box::new(|runtime_event_encoded: Vec<u8>| {
		match RuntimeEvent::decode(&mut &runtime_event_encoded[..]) {
			Ok(RuntimeEvent::PolkadotXcm(event)) => Some(event),
			_ => None,
		}
	}),
	Box::new(|runtime_event_encoded: Vec<u8>| {
		match RuntimeEvent::decode(&mut &runtime_event_encoded[..]) {
			Ok(RuntimeEvent::XcmpQueue(event)) => Some(event),
			_ => None,
		}
	})
);

asset_test_utils::include_asset_transactor_transfer_with_local_consensus_currency_works!(
	Runtime,
	XcmConfig,
	collator_session_keys(),
	ExistentialDeposit::get(),
	Box::new(|| {
		assert!(Assets::asset_ids().collect::<Vec<_>>().is_empty());
		assert!(ForeignAssets::asset_ids().collect::<Vec<_>>().is_empty());
	}),
	Box::new(|| {
		assert!(Assets::asset_ids().collect::<Vec<_>>().is_empty());
		assert!(ForeignAssets::asset_ids().collect::<Vec<_>>().is_empty());
	})
);

asset_test_utils::include_asset_transactor_transfer_with_pallet_assets_instance_works!(
	asset_transactor_transfer_with_trust_backed_assets_works,
	Runtime,
	XcmConfig,
	TrustBackedAssetsInstance,
	AssetIdForTrustBackedAssets,
	AssetIdForTrustBackedAssetsConvert,
	collator_session_keys(),
	ExistentialDeposit::get(),
	12345,
	Box::new(|| {
		assert!(ForeignAssets::asset_ids().collect::<Vec<_>>().is_empty());
	}),
	Box::new(|| {
		assert!(ForeignAssets::asset_ids().collect::<Vec<_>>().is_empty());
	})
);

asset_test_utils::include_asset_transactor_transfer_with_pallet_assets_instance_works!(
	asset_transactor_transfer_with_foreign_assets_works,
	Runtime,
	XcmConfig,
	ForeignAssetsInstance,
	xcm::v5::Location,
	TryConvertInto,
	collator_session_keys(),
	ExistentialDeposit::get(),
	xcm::v5::Location {
		parents: 1,
		interior: [xcm::v5::Junction::Parachain(1313), xcm::v5::Junction::GeneralIndex(12345)]
			.into()
	},
	Box::new(|| {
		assert!(Assets::asset_ids().collect::<Vec<_>>().is_empty());
	}),
	Box::new(|| {
		assert!(Assets::asset_ids().collect::<Vec<_>>().is_empty());
	})
);

asset_test_utils::include_create_and_manage_foreign_assets_for_local_consensus_parachain_assets_works!(
	Runtime,
	XcmConfig,
	WeightToFee,
	LocationToAccountId,
	ForeignAssetsInstance,
	xcm::v5::Location,
	WithLatestLocationConverter<xcm::v5::Location>,
	collator_session_keys(),
	ExistentialDeposit::get(),
	AssetDeposit::get(),
	MetadataDepositBase::get(),
	MetadataDepositPerByte::get(),
	Box::new(|pallet_asset_call| RuntimeCall::ForeignAssets(pallet_asset_call).encode()),
	Box::new(|runtime_event_encoded: Vec<u8>| {
		match RuntimeEvent::decode(&mut &runtime_event_encoded[..]) {
			Ok(RuntimeEvent::ForeignAssets(pallet_asset_event)) => Some(pallet_asset_event),
			_ => None,
		}
	}),
	Box::new(|| {
		assert!(Assets::asset_ids().collect::<Vec<_>>().is_empty());
		assert!(ForeignAssets::asset_ids().collect::<Vec<_>>().is_empty());
	}),
	Box::new(|| {
		assert!(Assets::asset_ids().collect::<Vec<_>>().is_empty());
		assert_eq!(ForeignAssets::asset_ids().collect::<Vec<_>>().len(), 1);
	})
);

fn bridging_to_asset_hub_rococo() -> TestBridgingConfig {
	let _ = PolkadotXcm::force_xcm_version(
		RuntimeOrigin::root(),
		Box::new(bridging::to_rococo::AssetHubRococo::get()),
		XCM_VERSION,
	)
	.expect("version saved!");
	TestBridgingConfig {
		bridged_network: bridging::to_rococo::RococoNetwork::get(),
		local_bridge_hub_para_id: bridging::SiblingBridgeHubParaId::get(),
		local_bridge_hub_location: bridging::SiblingBridgeHub::get(),
		bridged_target_location: bridging::to_rococo::AssetHubRococo::get(),
	}
}

#[test]
fn limited_reserve_transfer_assets_for_native_asset_to_asset_hub_rococo_works() {
	asset_test_utils::test_cases_over_bridge::limited_reserve_transfer_assets_for_native_asset_works::<
		Runtime,
		AllPalletsWithoutSystem,
		XcmConfig,
		ParachainSystem,
		XcmpQueue,
		LocationToAccountId,
	>(
		collator_session_keys(),
		slot_durations(),
		ExistentialDeposit::get(),
		AccountId::from(ALICE),
		Box::new(|runtime_event_encoded: Vec<u8>| {
			match RuntimeEvent::decode(&mut &runtime_event_encoded[..]) {
				Ok(RuntimeEvent::PolkadotXcm(event)) => Some(event),
				_ => None,
			}
		}),
		Box::new(|runtime_event_encoded: Vec<u8>| {
			match RuntimeEvent::decode(&mut &runtime_event_encoded[..]) {
				Ok(RuntimeEvent::XcmpQueue(event)) => Some(event),
				_ => None,
			}
		}),
		bridging_to_asset_hub_rococo,
		WeightLimit::Unlimited,
		None,
		Some(xcm_config::DapStagingAccount::get()),
	)
}

#[test]
fn receive_reserve_asset_deposited_roc_from_asset_hub_rococo_fees_paid_by_pool_swap_works() {
	const BLOCK_AUTHOR_ACCOUNT: [u8; 32] = [13; 32];
	let block_author_account = AccountId::from(BLOCK_AUTHOR_ACCOUNT);
	let staking_pot = StakingPot::get();

	let foreign_asset_id_location =
		Location::new(2, [GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH))]);
	let reserve_location =
		Location::new(2, [GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH)), Parachain(1000)]);
	let foreign_asset_reserve_data =
		ForeignAssetReserveData { reserve: reserve_location, teleportable: false };
	let foreign_asset_id_minimum_balance = 1_000_000_000;
	// sovereign account as foreign asset owner (can be whoever for this scenario)
	let foreign_asset_owner = LocationToAccountId::convert_location(&Location::parent()).unwrap();
	let foreign_asset_create_params = (
		foreign_asset_owner.clone(),
		foreign_asset_id_location.clone(),
		foreign_asset_reserve_data,
		foreign_asset_id_minimum_balance,
	);
	let pool_params =
		(foreign_asset_owner, foreign_asset_id_location.clone(), foreign_asset_id_minimum_balance);

	asset_test_utils::test_cases_over_bridge::receive_reserve_asset_deposited_from_different_consensus_works::<
			Runtime,
			AllPalletsWithoutSystem,
			XcmConfig,
			ForeignAssetsInstance,
		>(
			collator_session_keys().add(collator_session_key(BLOCK_AUTHOR_ACCOUNT)),
			ExistentialDeposit::get(),
			AccountId::from([73; 32]),
			block_author_account.clone(),
			// receiving ROCs
			foreign_asset_create_params,
			1000000000000,
			|| {
				// setup pool for paying fees to touch `SwapFirstAssetTrader`
				asset_test_utils::test_cases::setup_pool_for_paying_fees_with_foreign_assets::<Runtime, RuntimeOrigin>(ExistentialDeposit::get(), pool_params);
				// staking pot account for collecting local native fees from `BuyExecution`
				let _ = Balances::force_set_balance(RuntimeOrigin::root(), StakingPot::get().into(), ExistentialDeposit::get());
				// prepare bridge configuration
				bridging_to_asset_hub_rococo()
			},
			(
				[PalletInstance(bp_bridge_hub_westend::WITH_BRIDGE_WESTEND_TO_ROCOCO_MESSAGES_PALLET_INDEX)].into(),
				GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH)),
				[Parachain(1000)].into()
			),
			|| {
				// check staking pot for ED
				assert_eq!(Balances::free_balance(&staking_pot), ExistentialDeposit::get());
				// check now foreign asset for staking pot
				assert_eq!(
					ForeignAssets::balance(
						foreign_asset_id_location.clone().into(),
						&staking_pot
					),
					0
				);
			},
			|| {
				// `SwapFirstAssetTrader` - staking pot receives xcm fees in ROCs
				assert!(
					Balances::free_balance(&staking_pot) > ExistentialDeposit::get()
				);
				// staking pot receives no foreign assets
				assert_eq!(
					ForeignAssets::balance(
						foreign_asset_id_location.clone().into(),
						&staking_pot
					),
					0
				);
			}
		)
}

#[test]
fn receive_reserve_asset_deposited_roc_from_asset_hub_rococo_fees_paid_by_sufficient_asset_works() {
	const BLOCK_AUTHOR_ACCOUNT: [u8; 32] = [13; 32];
	let block_author_account = AccountId::from(BLOCK_AUTHOR_ACCOUNT);
	let staking_pot = StakingPot::get();

	let foreign_asset_id_location =
		Location::new(2, [GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH))]);
	let reserve_location =
		Location::new(2, [GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH)), Parachain(1000)]);
	let foreign_asset_reserve_data =
		ForeignAssetReserveData { reserve: reserve_location, teleportable: false };
	let foreign_asset_id_minimum_balance = 1_000_000_000;
	// sovereign account as foreign asset owner (can be whoever for this scenario)
	let foreign_asset_owner = LocationToAccountId::convert_location(&Location::parent()).unwrap();
	let foreign_asset_create_params = (
		foreign_asset_owner.clone(),
		foreign_asset_id_location.clone(),
		foreign_asset_reserve_data,
		foreign_asset_id_minimum_balance,
	);
	let pool_params =
		(foreign_asset_owner, foreign_asset_id_location.clone(), foreign_asset_id_minimum_balance);

	asset_test_utils::test_cases_over_bridge::receive_reserve_asset_deposited_from_different_consensus_works::<
		Runtime,
		AllPalletsWithoutSystem,
		XcmConfig,
		ForeignAssetsInstance,
	>(
		collator_session_keys().add(collator_session_key(BLOCK_AUTHOR_ACCOUNT)),
		ExistentialDeposit::get(),
		AccountId::from([73; 32]),
		block_author_account.clone(),
		// receiving ROCs
		foreign_asset_create_params,
		1000000000000,
		|| {
			asset_test_utils::test_cases::setup_pool_for_paying_fees_with_foreign_assets::<Runtime, RuntimeOrigin>(ExistentialDeposit::get(), pool_params);
			bridging_to_asset_hub_rococo()
		},
		(
			[PalletInstance(bp_bridge_hub_westend::WITH_BRIDGE_WESTEND_TO_ROCOCO_MESSAGES_PALLET_INDEX)].into(),
			GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH)),
			[Parachain(1000)].into()
		),
		|| {
			// check block author before
			assert_eq!(
				ForeignAssets::balance(
					foreign_asset_id_location.clone().into(),
					&block_author_account
				),
				0
			);
		},
		|| {
			// check staking pot has at least ED
			assert!(Balances::free_balance(&staking_pot) >= ExistentialDeposit::get());
			// check now foreign asset for staking pot
			assert_eq!(
				ForeignAssets::balance(
					foreign_asset_id_location.clone().into(),
					&staking_pot
				),
				0
			);
		}
	)
}

#[test]
fn report_bridge_status_from_xcm_bridge_router_for_rococo_works() {
	asset_test_utils::test_cases_over_bridge::report_bridge_status_from_xcm_bridge_router_works::<
		Runtime,
		AllPalletsWithoutSystem,
		XcmConfig,
		LocationToAccountId,
		ToRococoXcmRouterInstance,
	>(
		collator_session_keys(),
		bridging_to_asset_hub_rococo,
		|| bp_asset_hub_westend::build_congestion_message(Default::default(), true).into(),
		|| bp_asset_hub_westend::build_congestion_message(Default::default(), false).into(),
	)
}

#[test]
fn test_report_bridge_status_call_compatibility() {
	// if this test fails, make sure `bp_asset_hub_rococo` has valid encoding
	assert_eq!(
		RuntimeCall::ToRococoXcmRouter(pallet_xcm_bridge_hub_router::Call::report_bridge_status {
			bridge_id: Default::default(),
			is_congested: true,
		})
		.encode(),
		bp_asset_hub_westend::Call::ToRococoXcmRouter(
			bp_asset_hub_westend::XcmBridgeHubRouterCall::report_bridge_status {
				bridge_id: Default::default(),
				is_congested: true,
			}
		)
		.encode()
	)
}

#[test]
fn check_sane_weight_report_bridge_status() {
	use pallet_xcm_bridge_hub_router::WeightInfo;
	let actual = <Runtime as pallet_xcm_bridge_hub_router::Config<
		ToRococoXcmRouterInstance,
	>>::WeightInfo::report_bridge_status();
	let max_weight = bp_asset_hub_westend::XcmBridgeHubRouterTransactCallMaxWeight::get();
	assert!(
		actual.all_lte(max_weight),
		"max_weight: {:?} should be adjusted to actual {:?}",
		max_weight,
		actual
	);
}

#[test]
fn change_xcm_bridge_hub_router_byte_fee_by_governance_works() {
	asset_test_utils::test_cases::change_storage_constant_by_governance_works::<
		Runtime,
		bridging::XcmBridgeHubRouterByteFee,
		Balance,
	>(
		collator_session_keys(),
		1000,
		Governance::get(),
		|| {
			(
				bridging::XcmBridgeHubRouterByteFee::key().to_vec(),
				bridging::XcmBridgeHubRouterByteFee::get(),
			)
		},
		|old_value| {
			if let Some(new_value) = old_value.checked_add(1) {
				new_value
			} else {
				old_value.checked_sub(1).unwrap()
			}
		},
	)
}

#[test]
fn change_xcm_bridge_hub_router_base_fee_by_governance_works() {
	asset_test_utils::test_cases::change_storage_constant_by_governance_works::<
		Runtime,
		bridging::XcmBridgeHubRouterBaseFee,
		Balance,
	>(
		collator_session_keys(),
		1000,
		Governance::get(),
		|| {
			tracing::error!(
				target: "bridges::estimate",
				actual_value=%bridging::XcmBridgeHubRouterBaseFee::get(),
				runtime=%<Runtime as frame_system::Config>::Version::get(),
				"`bridging::XcmBridgeHubRouterBaseFee`"
			);
			(
				bridging::XcmBridgeHubRouterBaseFee::key().to_vec(),
				bridging::XcmBridgeHubRouterBaseFee::get(),
			)
		},
		|old_value| {
			if let Some(new_value) = old_value.checked_add(1) {
				new_value
			} else {
				old_value.checked_sub(1).unwrap()
			}
		},
	)
}

#[test]
fn reserve_transfer_native_asset_to_non_teleport_para_works() {
	asset_test_utils::test_cases::reserve_transfer_native_asset_to_non_teleport_para_works::<
		Runtime,
		AllPalletsWithoutSystem,
		XcmConfig,
		ParachainSystem,
		XcmpQueue,
		LocationToAccountId,
	>(
		collator_session_keys(),
		slot_durations(),
		ExistentialDeposit::get(),
		AccountId::from(ALICE),
		Box::new(|runtime_event_encoded: Vec<u8>| {
			match RuntimeEvent::decode(&mut &runtime_event_encoded[..]) {
				Ok(RuntimeEvent::PolkadotXcm(event)) => Some(event),
				_ => None,
			}
		}),
		Box::new(|runtime_event_encoded: Vec<u8>| {
			match RuntimeEvent::decode(&mut &runtime_event_encoded[..]) {
				Ok(RuntimeEvent::XcmpQueue(event)) => Some(event),
				_ => None,
			}
		}),
		WeightLimit::Unlimited,
	);
}

#[test]
fn location_conversion_works() {
	// the purpose of hardcoded values is to catch an unintended location conversion logic change.
	struct TestCase {
		description: &'static str,
		location: Location,
		expected_account_id_str: &'static str,
	}

	let test_cases = vec![
		// DescribeTerminus
		TestCase {
			description: "DescribeTerminus Parent",
			location: Location::new(1, Here),
			expected_account_id_str: "5Dt6dpkWPwLaH4BBCKJwjiWrFVAGyYk3tLUabvyn4v7KtESG",
		},
		TestCase {
			description: "DescribeTerminus Sibling",
			location: Location::new(1, [Parachain(1111)]),
			expected_account_id_str: "5Eg2fnssmmJnF3z1iZ1NouAuzciDaaDQH7qURAy3w15jULDk",
		},
		// DescribePalletTerminal
		TestCase {
			description: "DescribePalletTerminal Parent",
			location: Location::new(1, [PalletInstance(50)]),
			expected_account_id_str: "5CnwemvaAXkWFVwibiCvf2EjqwiqBi29S5cLLydZLEaEw6jZ",
		},
		TestCase {
			description: "DescribePalletTerminal Sibling",
			location: Location::new(1, [Parachain(1111), PalletInstance(50)]),
			expected_account_id_str: "5GFBgPjpEQPdaxEnFirUoa51u5erVx84twYxJVuBRAT2UP2g",
		},
		// DescribeAccountId32Terminal
		TestCase {
			description: "DescribeAccountId32Terminal Parent",
			location: Location::new(
				1,
				[AccountId32 { network: None, id: AccountId::from(ALICE).into() }],
			),
			expected_account_id_str: "5DN5SGsuUG7PAqFL47J9meViwdnk9AdeSWKFkcHC45hEzVz4",
		},
		TestCase {
			description: "DescribeAccountId32Terminal Sibling",
			location: Location::new(
				1,
				[
					Parachain(1111),
					Junction::AccountId32 { network: None, id: AccountId::from(ALICE).into() },
				],
			),
			expected_account_id_str: "5DGRXLYwWGce7wvm14vX1Ms4Vf118FSWQbJkyQigY2pfm6bg",
		},
		// DescribeAccountKey20Terminal
		TestCase {
			description: "DescribeAccountKey20Terminal Parent",
			location: Location::new(1, [AccountKey20 { network: None, key: [0u8; 20] }]),
			expected_account_id_str: "5F5Ec11567pa919wJkX6VHtv2ZXS5W698YCW35EdEbrg14cg",
		},
		TestCase {
			description: "DescribeAccountKey20Terminal Sibling",
			location: Location::new(
				1,
				[Parachain(1111), AccountKey20 { network: None, key: [0u8; 20] }],
			),
			expected_account_id_str: "5CB2FbUds2qvcJNhDiTbRZwiS3trAy6ydFGMSVutmYijpPAg",
		},
		// DescribeTreasuryVoiceTerminal
		TestCase {
			description: "DescribeTreasuryVoiceTerminal Parent",
			location: Location::new(1, [Plurality { id: BodyId::Treasury, part: BodyPart::Voice }]),
			expected_account_id_str: "5CUjnE2vgcUCuhxPwFoQ5r7p1DkhujgvMNDHaF2bLqRp4D5F",
		},
		TestCase {
			description: "DescribeTreasuryVoiceTerminal Sibling",
			location: Location::new(
				1,
				[Parachain(1111), Plurality { id: BodyId::Treasury, part: BodyPart::Voice }],
			),
			expected_account_id_str: "5G6TDwaVgbWmhqRUKjBhRRnH4ry9L9cjRymUEmiRsLbSE4gB",
		},
		// DescribeBodyTerminal
		TestCase {
			description: "DescribeBodyTerminal Parent",
			location: Location::new(1, [Plurality { id: BodyId::Unit, part: BodyPart::Voice }]),
			expected_account_id_str: "5EBRMTBkDisEXsaN283SRbzx9Xf2PXwUxxFCJohSGo4jYe6B",
		},
		TestCase {
			description: "DescribeBodyTerminal Sibling",
			location: Location::new(
				1,
				[Parachain(1111), Plurality { id: BodyId::Unit, part: BodyPart::Voice }],
			),
			expected_account_id_str: "5DBoExvojy8tYnHgLL97phNH975CyT45PWTZEeGoBZfAyRMH",
		},
		// ExternalConsensusLocationsConverterFor
		TestCase {
			description: "Describe Ethereum Location",
			location: Location::new(2, [GlobalConsensus(Ethereum { chain_id: 11155111 })]),
			expected_account_id_str: "5GjRnmh5o3usSYzVmsxBWzHEpvJyHK4tKNPhjpUR3ASrruBy",
		},
		TestCase {
			description: "Describe Ethereum AccountKey",
			location: Location::new(
				2,
				[
					GlobalConsensus(Ethereum { chain_id: 11155111 }),
					AccountKey20 {
						network: None,
						key: hex!("87d1f7fdfEe7f651FaBc8bFCB6E086C278b77A7d"),
					},
				],
			),
			expected_account_id_str: "5HV4j4AsqT349oLRZmTjhGKDofPBWmWaPUfWGaRkuvzkjW9i",
		},
		TestCase {
			description: "Describe Rococo Location",
			location: Location::new(2, [GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH))]),
			expected_account_id_str: "5FfpYGrFybJXFsQk7dabr1vEbQ5ycBBu85vrDjPJsF3q4A8P",
		},
		TestCase {
			description: "Describe Rococo AccountID",
			location: Location::new(
				2,
				[
					GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH)),
					AccountId32 { network: None, id: AccountId::from(ALICE).into() },
				],
			),
			expected_account_id_str: "5CXVYinTeQKQGWAP9RqaPhitk7ybrqBZf66kCJmtAjV4Xwbg",
		},
		TestCase {
			description: "Describe Rococo AccountKey",
			location: Location::new(
				2,
				[
					GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH)),
					AccountKey20 { network: None, key: [0u8; 20] },
				],
			),
			expected_account_id_str: "5GbRhbJWb2hZY7TCeNvTqZXaP3x3UY5xt4ccxpV1ZtJS1gFL",
		},
		TestCase {
			description: "Describe Rococo Treasury Plurality",
			location: Location::new(
				2,
				[
					GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH)),
					Plurality { id: BodyId::Treasury, part: BodyPart::Voice },
				],
			),
			expected_account_id_str: "5EGi9NgJNGoMawY8ubnCDLmbdEW6nt2W2U2G3j9E3jXmspT7",
		},
		TestCase {
			description: "Describe Rococo Parachain Location",
			location: Location::new(
				2,
				[GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH)), Parachain(1000)],
			),
			expected_account_id_str: "5CQeLKM7XC1xNBiQLp26Wa948cudjYRD5VzvaTG3BjnmUvLL",
		},
		TestCase {
			description: "Describe Rococo Parachain AccountID",
			location: Location::new(
				2,
				[
					GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH)),
					Parachain(1000),
					AccountId32 { network: None, id: AccountId::from(ALICE).into() },
				],
			),
			expected_account_id_str: "5H8HsK17dV7i7J8fZBNd438rvwd7rHviZxJqyZpLEGJn6vb6",
		},
		TestCase {
			description: "Describe Rococo Parachain AccountKey",
			location: Location::new(
				2,
				[
					GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH)),
					Parachain(1000),
					AccountKey20 { network: None, key: [0u8; 20] },
				],
			),
			expected_account_id_str: "5G121Rtddxn6zwMD2rZZGXxFHZ2xAgzFUgM9ki4A8wMGo4e2",
		},
		TestCase {
			description: "Describe Rococo Parachain Treasury Plurality",
			location: Location::new(
				2,
				[
					GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH)),
					Parachain(1000),
					Plurality { id: BodyId::Treasury, part: BodyPart::Voice },
				],
			),
			expected_account_id_str: "5FNk7za2pQ71NHnN1jA63hJxJwdQywiVGnK6RL3nYjCdkWDF",
		},
		TestCase {
			description: "Describe Rococo USDT Location",
			location: Location::new(
				2,
				[
					GlobalConsensus(ByGenesis(ROCOCO_GENESIS_HASH)),
					Parachain(1000),
					PalletInstance(50),
					GeneralIndex(1984),
				],
			),
			expected_account_id_str: "5HNfT779KHeAL7PaVBTQDVxrT6dfJZJoQMTScxLSahBc9kxF",
		},
	];

	ExtBuilder::<Runtime>::default()
		.with_collators(collator_session_keys().collators())
		.with_session_keys(collator_session_keys().session_keys())
		.with_para_id(1000.into())
		.build()
		.execute_with(|| {
			for tc in test_cases {
				let expected = AccountId::from_string(tc.expected_account_id_str)
					.expect("Invalid AccountId string");
				let got =
					LocationToAccountHelper::<AccountId, LocationToAccountId>::convert_location(
						tc.location.into(),
					)
					.unwrap();

				assert_eq!(got, expected, "{}", tc.description);
			}
		});
}

#[test]
fn xcm_payment_api_works() {
	parachains_runtimes_test_utils::test_cases::xcm_payment_api_with_native_token_works::<
		Runtime,
		RuntimeCall,
		RuntimeOrigin,
		Block,
		WeightToFee,
	>();
	asset_test_utils::test_cases::xcm_payment_api_with_pools_works::<
		Runtime,
		RuntimeCall,
		RuntimeOrigin,
		Block,
		WeightToFee,
	>();

	asset_test_utils::test_cases::xcm_payment_api_foreign_asset_pool_works::<
		Runtime,
		RuntimeCall,
		RuntimeOrigin,
		LocationToAccountId,
		Block,
		WeightToFee,
	>(ExistentialDeposit::get(), ROCOCO_GENESIS_HASH);
}

#[test]
fn governance_authorize_upgrade_works() {
	use westend_runtime_constants::system_parachain::COLLECTIVES_ID;

	// no - random para
	assert_err!(
		parachains_runtimes_test_utils::test_cases::can_governance_authorize_upgrade::<
			Runtime,
			RuntimeOrigin,
		>(GovernanceOrigin::Location(Location::new(1, Parachain(12334)))),
		Either::Right(InstructionError { index: 0, error: XcmError::Barrier })
	);
	// ok - AssetHub (itself)
	assert_ok!(parachains_runtimes_test_utils::test_cases::can_governance_authorize_upgrade::<
		Runtime,
		RuntimeOrigin,
	>(GovernanceOrigin::Origin(RuntimeOrigin::root())));
	// no - Collectives
	assert_err!(
		parachains_runtimes_test_utils::test_cases::can_governance_authorize_upgrade::<
			Runtime,
			RuntimeOrigin,
		>(GovernanceOrigin::Location(Location::new(1, Parachain(COLLECTIVES_ID)))),
		Either::Right(InstructionError { index: 1, error: XcmError::BadOrigin })
	);
	// no - Collectives Voice of Fellows plurality
	assert_err!(
		parachains_runtimes_test_utils::test_cases::can_governance_authorize_upgrade::<
			Runtime,
			RuntimeOrigin,
		>(GovernanceOrigin::LocationAndDescendOrigin(
			Location::new(1, Parachain(COLLECTIVES_ID)),
			Plurality { id: BodyId::Technical, part: BodyPart::Voice }.into()
		)),
		Either::Right(InstructionError { index: 2, error: XcmError::BadOrigin })
	);

	// ok - relaychain
	assert_ok!(parachains_runtimes_test_utils::test_cases::can_governance_authorize_upgrade::<
		Runtime,
		RuntimeOrigin,
	>(GovernanceOrigin::Location(Location::parent())));
}

#[test]
fn weight_of_message_increases_when_dealing_with_erc20s() {
	use xcm::VersionedXcm;
	use xcm_runtime_apis::fees::runtime_decl_for_xcm_payment_api::XcmPaymentApiV2;
	let message = Xcm::<()>::builder_unsafe().withdraw_asset((Parent, 100u128)).build();
	let versioned = VersionedXcm::<()>::V5(message);
	let regular_asset_weight = Runtime::query_xcm_weight(versioned).unwrap();

	let message = Xcm::<()>::builder_unsafe()
		.withdraw_asset((AccountKey20 { network: None, key: [1u8; 20] }, 100u128))
		.build();
	let versioned = VersionedXcm::<()>::V5(message);
	let weight = Runtime::query_xcm_weight(versioned).unwrap();
	assert!(
		weight.ref_time() > regular_asset_weight.ref_time()
			// The proof size really blows up.
			&& weight.proof_size() > 10 * regular_asset_weight.proof_size()
	);
	assert_eq!(weight, crate::xcm_config::ERC20TransferGasLimit::get());
}

#[test]
fn withdraw_and_deposit_erc20s() {
	let sender: AccountId = ALICE.into();
	let beneficiary: AccountId = BOB.into();
	let revive_account = pallet_revive::Pallet::<Runtime>::account_id();
	let checking_account =
		asset_hub_westend_runtime::xcm_config::ERC20TransfersCheckingAccount::get();
	let initial_wnd_amount = 100_000_000_000_000_000u128;
	sp_tracing::init_for_tests();

	ExtBuilder::<Runtime>::default().build().execute_with(|| {
		put_revive_storage_version();
		// Bring the revive account to life.
		assert_ok!(Balances::mint_into(&revive_account, initial_wnd_amount));
		// Fund all accounts involved.
		assert_ok!(Balances::mint_into(&sender, initial_wnd_amount));
		assert_ok!(Balances::mint_into(&beneficiary, initial_wnd_amount));
		assert_ok!(Balances::mint_into(&checking_account, initial_wnd_amount));

		let code = compile_module_with_type("MyToken", FixtureType::Resolc)
			.expect("compile ERC20")
			.0;

		let initial_amount_u256 = U256::from(1_000_000_000_000u128);
		let constructor_data = sol_data::Uint::<256>::abi_encode(&initial_amount_u256);
		let Contract { addr: erc20_address, .. } = bare_instantiate(&sender, code)
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: Weight::from_parts(500_000_000_000, 10 * 1024 * 1024),
				deposit_limit: Balance::MAX,
			})
			.data(constructor_data)
			.build_and_unwrap_contract();

		let sender_balance_before = <Balances as fungible::Inspect<_>>::balance(&sender);

		let erc20_transfer_amount = 100u128;
		let wnd_amount_for_fees = 10_000_000_000_000u128;
		// Actual XCM to execute locally.
		let message = Xcm::<RuntimeCall>::builder()
			.withdraw_asset((Parent, wnd_amount_for_fees))
			.pay_fees((Parent, wnd_amount_for_fees))
			.withdraw_asset((
				AccountKey20 { key: erc20_address.into(), network: None },
				erc20_transfer_amount,
			))
			.deposit_asset(AllCounted(1), beneficiary.clone())
			.refund_surplus()
			.deposit_asset(AllCounted(1), sender.clone())
			.build();
		assert_ok!(PolkadotXcm::execute(
			RuntimeOrigin::signed(sender.clone()),
			Box::new(VersionedXcm::V5(message)),
			Weight::from_parts(600_000_000_000, 15 * 1024 * 1024),
		));

		// Revive is not taking any fees.
		let sender_balance_after = <Balances as fungible::Inspect<_>>::balance(&sender);
		// Balance after is larger than the difference between balance before and transferred
		// amount because of the refund.
		assert!(sender_balance_after > sender_balance_before - wnd_amount_for_fees);

		// Beneficiary receives the ERC20.
		let beneficiary_amount =
			<Revive as fungibles::Inspect<_>>::balance(erc20_address, &beneficiary);
		assert_eq!(beneficiary_amount, erc20_transfer_amount);
	});
}

#[test]
fn non_existent_erc20_will_error() {
	let sender: AccountId = ALICE.into();
	let beneficiary: AccountId = BOB.into();
	let revive_account = pallet_revive::Pallet::<Runtime>::account_id();
	let checking_account =
		asset_hub_westend_runtime::xcm_config::ERC20TransfersCheckingAccount::get();
	let initial_wnd_amount = 10_000_000_000_000u128;
	// We try to withdraw an ERC20 token but the address doesn't exist.
	let non_existent_contract_address = [1u8; 20];

	ExtBuilder::<Runtime>::default().build().execute_with(|| {
		put_revive_storage_version();
		// Bring the revive account to life.
		assert_ok!(Balances::mint_into(&revive_account, initial_wnd_amount));
		// Fund all accounts involved.
		assert_ok!(Balances::mint_into(&sender, initial_wnd_amount));
		assert_ok!(Balances::mint_into(&beneficiary, initial_wnd_amount));
		assert_ok!(Balances::mint_into(&checking_account, initial_wnd_amount));

		let wnd_amount_for_fees = 1_000_000_000_000u128;
		let erc20_transfer_amount = 100u128;
		let message = Xcm::<RuntimeCall>::builder()
			.withdraw_asset((Parent, wnd_amount_for_fees))
			.pay_fees((Parent, wnd_amount_for_fees))
			.withdraw_asset((
				AccountKey20 { key: non_existent_contract_address, network: None },
				erc20_transfer_amount,
			))
			.deposit_asset(AllCounted(1), beneficiary.clone())
			.build();
		// Execution fails but doesn't panic.
		assert!(PolkadotXcm::execute(
			RuntimeOrigin::signed(sender.clone()),
			Box::new(VersionedXcm::V5(message)),
			Weight::from_parts(2_500_000_000, 120_000),
		)
		.is_err());
	});
}

#[test]
fn smart_contract_not_erc20_will_error() {
	let sender: AccountId = ALICE.into();
	let beneficiary: AccountId = BOB.into();
	let revive_account = pallet_revive::Pallet::<Runtime>::account_id();
	let checking_account =
		asset_hub_westend_runtime::xcm_config::ERC20TransfersCheckingAccount::get();
	let initial_wnd_amount = 10_000_000_000_000u128;

	ExtBuilder::<Runtime>::default().build().execute_with(|| {
		put_revive_storage_version();
		// Bring the revive account to life.
		assert_ok!(Balances::mint_into(&revive_account, initial_wnd_amount));

		// Fund all accounts involved.
		assert_ok!(Balances::mint_into(&sender, initial_wnd_amount));
		assert_ok!(Balances::mint_into(&beneficiary, initial_wnd_amount));
		assert_ok!(Balances::mint_into(&checking_account, initial_wnd_amount));

		let (code, _) = compile_module("dummy").unwrap();

		let Contract { addr: non_erc20_address, .. } = bare_instantiate(&sender, code)
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: Weight::from_parts(500_000_000_000, 10 * 1024 * 1024),
				deposit_limit: Balance::MAX,
			})
			.build_and_unwrap_contract();

		let wnd_amount_for_fees = 1_000_000_000_000u128;
		let erc20_transfer_amount = 100u128;
		let message = Xcm::<RuntimeCall>::builder()
			.withdraw_asset((Parent, wnd_amount_for_fees))
			.pay_fees((Parent, wnd_amount_for_fees))
			.withdraw_asset((
				AccountKey20 { key: non_erc20_address.into(), network: None },
				erc20_transfer_amount,
			))
			.deposit_asset(AllCounted(1), beneficiary.clone())
			.build();
		// Execution fails but doesn't panic.
		assert!(PolkadotXcm::execute(
			RuntimeOrigin::signed(sender.clone()),
			Box::new(VersionedXcm::V5(message)),
			Weight::from_parts(2_500_000_000, 120_000),
		)
		.is_err());
	});
}

// Here the contract returns a number but because it can be cast to true
// it still succeeds.
#[test]
fn smart_contract_does_not_return_bool_fails() {
	let sender: AccountId = ALICE.into();
	let beneficiary: AccountId = BOB.into();
	let revive_account = pallet_revive::Pallet::<Runtime>::account_id();
	let checking_account =
		asset_hub_westend_runtime::xcm_config::ERC20TransfersCheckingAccount::get();
	let initial_wnd_amount = 10_000_000_000_000u128;

	ExtBuilder::<Runtime>::default().build().execute_with(|| {
		put_revive_storage_version();
		// Bring the revive account to life.
		assert_ok!(Balances::mint_into(&revive_account, initial_wnd_amount));

		// Fund all accounts involved.
		assert_ok!(Balances::mint_into(&sender, initial_wnd_amount));
		assert_ok!(Balances::mint_into(&beneficiary, initial_wnd_amount));
		assert_ok!(Balances::mint_into(&checking_account, initial_wnd_amount));

		// This contract implements the ERC20 interface for `transfer` except it returns a uint256.
		let code = compile_module_with_type("MyTokenFake", FixtureType::Resolc)
			.expect("compile ERC20")
			.0;

		let initial_amount_u256 = U256::from(1_000_000_000_000u128);
		let constructor_data = sol_data::Uint::<256>::abi_encode(&initial_amount_u256);

		let Contract { addr: non_erc20_address, .. } = bare_instantiate(&sender, code)
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: Weight::from_parts(500_000_000_000, 10 * 1024 * 1024),
				deposit_limit: Balance::MAX,
			})
			.data(constructor_data)
			.build_and_unwrap_contract();

		let wnd_amount_for_fees = 1_000_000_000_000u128;
		let erc20_transfer_amount = 100u128;
		let message = Xcm::<RuntimeCall>::builder()
			.withdraw_asset((Parent, wnd_amount_for_fees))
			.pay_fees((Parent, wnd_amount_for_fees))
			.withdraw_asset((
				AccountKey20 { key: non_erc20_address.into(), network: None },
				erc20_transfer_amount,
			))
			.deposit_asset(AllCounted(1), beneficiary.clone())
			.build();
		// Execution fails but doesn't panic.
		assert!(PolkadotXcm::execute(
			RuntimeOrigin::signed(sender.clone()),
			Box::new(VersionedXcm::V5(message)),
			Weight::from_parts(2_500_000_000, 220_000),
		)
		.is_err());
	});
}

#[test]
fn expensive_erc20_runs_out_of_gas() {
	let sender: AccountId = ALICE.into();
	let beneficiary: AccountId = BOB.into();
	let revive_account = pallet_revive::Pallet::<Runtime>::account_id();
	let checking_account =
		asset_hub_westend_runtime::xcm_config::ERC20TransfersCheckingAccount::get();
	let initial_wnd_amount = 10_000_000_000_000u128;

	ExtBuilder::<Runtime>::default().build().execute_with(|| {
		put_revive_storage_version();
		// Bring the revive account to life.
		assert_ok!(Balances::mint_into(&revive_account, initial_wnd_amount));

		// Fund all accounts involved.
		assert_ok!(Balances::mint_into(&sender, initial_wnd_amount));
		assert_ok!(Balances::mint_into(&beneficiary, initial_wnd_amount));
		assert_ok!(Balances::mint_into(&checking_account, initial_wnd_amount));

		// This contract does a lot more storage writes in `transfer`.
		let code = compile_module_with_type("MyTokenExpensive", FixtureType::Resolc)
			.expect("compile ERC20")
			.0;

		let initial_amount_u256 = U256::from(1_000_000_000_000u128);
		let constructor_data = sol_data::Uint::<256>::abi_encode(&initial_amount_u256);
		let Contract { addr: non_erc20_address, .. } = bare_instantiate(&sender, code)
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: Weight::from_parts(500_000_000_000, 10 * 1024 * 1024),
				deposit_limit: Balance::MAX,
			})
			.data(constructor_data)
			.build_and_unwrap_contract();

		let wnd_amount_for_fees = 1_000_000_000_000u128;
		let erc20_transfer_amount = 100u128;
		let message = Xcm::<RuntimeCall>::builder()
			.withdraw_asset((Parent, wnd_amount_for_fees))
			.pay_fees((Parent, wnd_amount_for_fees))
			.withdraw_asset((
				AccountKey20 { key: non_erc20_address.into(), network: None },
				erc20_transfer_amount,
			))
			.deposit_asset(AllCounted(1), beneficiary.clone())
			.build();
		// Execution fails but doesn't panic.
		assert!(PolkadotXcm::execute(
			RuntimeOrigin::signed(sender.clone()),
			Box::new(VersionedXcm::V5(message)),
			Weight::from_parts(2_500_000_000, 120_000),
		)
		.is_err());
	});
}

/// Puts the in-code storage version of revive, as the genesis of a chain does.
///
/// `ExtBuilder` and the genesis configs these tests build storage from do not run the genesis
/// hooks. That leaves the storage version of revive at 0, and revive refuses calls below its
/// in-code storage version.
fn put_revive_storage_version() {
	use frame_support::traits::GetStorageVersion;
	Revive::in_code_storage_version().put::<Revive>();
}

fn erc20_mirror_ext() -> sp_io::TestExternalities {
	let mut ext = ExtBuilder::<Runtime>::default()
		.with_collators(vec![AccountId::from(ALICE)])
		.with_session_keys(vec![(
			AccountId::from(ALICE),
			AccountId::from(ALICE),
			SessionKeys {
				aura: AuraId::from(sp_core::sr25519::Public::from_raw(ALICE)),
				authority_discovery: AuthorityDiscoveryId::from(
					sp_core::sr25519::Public::from_raw(ALICE),
				),
			},
		)])
		.build();
	ext.execute_with(put_revive_storage_version);
	ext
}

/// Assert the `Transfer` log mirrored for `from -> to` lands at an address that this instance's
/// `ERC20` precompile actually serves.
///
/// `Erc20TransferLogsCallback` derives the token address from the `PrecompileConfig` it is wired
/// with, and the precompile has no visibility into that wiring: a callback carrying the wrong
/// prefix, or the right prefix against the wrong `pallet-assets` instance, still compiles and still
/// emits — just into an address space where no token lives.
///
/// The check closes the loop through behaviour rather than comparing the two configs. Comparing the
/// wired `MATCHER` against the deployed one would only compare a runtime constant to itself, since
/// both sites name the same const. Here the topics identify the transfer, the address is read off
/// the emitted log, and the balance is read back through whatever precompile serves that address.
///
/// Callers must seed the same asset id in every other instance sharing this instance's id type,
/// holding a different balance. Without that the wrong-instance case would only be caught because
/// the other instance happens to be empty, and would start passing the moment a test seeded it.
fn assert_mirrored_log_resolves_to_live_token(
	from: &AccountId,
	to: &AccountId,
	amount: Balance,
	expected_recipient_balance: Balance,
) {
	let from_addr = <Runtime as pallet_revive::Config>::AddressMapper::to_address(from);
	let to_addr = <Runtime as pallet_revive::Config>::AddressMapper::to_address(to);

	// Rebuild the log from the same ABI the precompile serves, so only the address is under test.
	let (topics, data) = IERC20Events::Transfer(IERC20::Transfer {
		from: from_addr.0.into(),
		to: to_addr.0.into(),
		value: U256::from(amount),
	})
	.into_log_data()
	.split();
	let topics = topics.into_iter().map(|topic| H256(topic.0)).collect::<Vec<_>>();
	let data = data.to_vec();

	let tokens = System::events()
		.into_iter()
		.filter_map(|record| match record.event {
			RuntimeEvent::Revive(pallet_revive::Event::ContractEmitted {
				contract,
				topics: emitted_topics,
				data: emitted_data,
			}) if emitted_topics == topics && emitted_data == data => Some(contract),
			_ => None,
		})
		.collect::<Vec<_>>();
	assert_eq!(
		tokens.len(),
		1,
		"expected exactly one mirrored Transfer log, got {tokens:?} — none means the callback is \
		 not wired, several mean it is wired more than once"
	);
	let token = tokens[0];

	// A prefix no precompile serves returns nothing at all; a prefix belonging to another instance
	// resolves, but reports that instance's balance for the same id, which callers seed to a
	// deliberately different value.
	let returned =
		BareCallBuilder::<Runtime>::bare_call(RuntimeOrigin::signed(from.clone()), token)
			.data(IERC20::balanceOfCall { account: to_addr.0.into() }.abi_encode())
			.build_and_unwrap_result();
	assert!(
		!returned.did_revert() && !returned.data.is_empty(),
		"no ERC20 precompile serves the mirrored log address {token:?}"
	);
	assert_eq!(
		IERC20::balanceOfCall::abi_decode_returns(&returned.data).unwrap(),
		U256::from(expected_recipient_balance),
		"token at the mirrored log address {token:?} reports a balance the asset instance does not"
	);
}

#[test]
fn mirrored_transfer_log_resolves_to_the_trust_backed_token() {
	erc20_mirror_ext().execute_with(|| {
		let owner = AccountId::from(ALICE);
		let recipient = AccountId::from(BOB);
		Balances::mint_into(&owner, 100 * UNITS).unwrap();

		let asset_id: AssetIdForTrustBackedAssets = 1;
		assert_ok!(Assets::force_create(
			RuntimeHelper::root_origin(),
			asset_id.into(),
			owner.clone().into(),
			true,
			1
		));
		assert_ok!(Assets::mint(
			RuntimeHelper::origin_of(owner.clone()),
			asset_id.into(),
			owner.clone().into(),
			1_000
		));

		// Same id in the other inline instance, holding a different balance, so a callback wired to
		// the pool prefix is caught by the value it reports rather than by that instance being
		// empty.
		assert_ok!(PoolAssets::force_create(
			RuntimeHelper::root_origin(),
			asset_id,
			owner.clone().into(),
			true,
			1
		));
		assert_ok!(PoolAssets::mint(
			RuntimeHelper::origin_of(owner.clone()),
			asset_id,
			recipient.clone().into(),
			111
		));

		assert_ok!(Assets::transfer(
			RuntimeHelper::origin_of(owner.clone()),
			asset_id.into(),
			recipient.clone().into(),
			400
		));

		assert_mirrored_log_resolves_to_live_token(&owner, &recipient, 400, 400);
	});
}

// The trust-backed test's pool decoy is a mint, which the helper's filter discards, so it says
// nothing about where a pool mirror lands. This is the guard for the pool instance's wiring.
#[test]
fn mirrored_transfer_log_resolves_to_the_pool_token() {
	erc20_mirror_ext().execute_with(|| {
		let owner = AccountId::from(ALICE);
		let recipient = AccountId::from(BOB);
		Balances::mint_into(&owner, 100 * UNITS).unwrap();

		let pool_asset_id = 1;
		assert_ok!(PoolAssets::force_create(
			RuntimeHelper::root_origin(),
			pool_asset_id,
			owner.clone().into(),
			true,
			1
		));
		assert_ok!(PoolAssets::mint(
			RuntimeHelper::origin_of(owner.clone()),
			pool_asset_id,
			owner.clone().into(),
			1_000
		));

		// Same id in the other inline instance, holding a different balance, see the trust-backed
		// test.
		assert_ok!(Assets::force_create(
			RuntimeHelper::root_origin(),
			pool_asset_id.into(),
			owner.clone().into(),
			true,
			1
		));
		assert_ok!(Assets::mint(
			RuntimeHelper::origin_of(owner.clone()),
			pool_asset_id.into(),
			recipient.clone().into(),
			222
		));

		assert_ok!(PoolAssets::transfer(
			RuntimeHelper::origin_of(owner.clone()),
			pool_asset_id,
			recipient.clone().into(),
			400
		));

		assert_mirrored_log_resolves_to_live_token(&owner, &recipient, 400, 400);
	});
}

// The foreign instance additionally exercises the asset-index map: unlike an inline id, the token
// address is only derivable once `created` has allocated an index for the `Location`.
//
// It needs no decoy in another instance. The callback requires
// `AssetId: Into<<PrecompileConfig::AssetIdExtractor as AssetIdExtractor>::AssetId>`, and neither
// `Location: Into<u32>` nor `u32: Into<Location>` holds, so pairing a foreign instance with an
// inline config (or the reverse) does not compile. Only inline-to-inline can be mis-wired.
#[test]
fn mirrored_transfer_log_resolves_to_the_foreign_token() {
	erc20_mirror_ext().execute_with(|| {
		let owner = AccountId::from(ALICE);
		let recipient = AccountId::from(BOB);
		Balances::mint_into(&owner, 100 * UNITS).unwrap();

		let asset_location = xcm::v5::Location {
			parents: 1,
			interior: [xcm::v5::Junction::Parachain(1234), xcm::v5::Junction::GeneralIndex(12345)]
				.into(),
		};
		assert_ok!(ForeignAssets::force_create(
			RuntimeHelper::root_origin(),
			asset_location.clone(),
			owner.clone().into(),
			true,
			1
		));
		assert_ok!(ForeignAssets::mint(
			RuntimeHelper::origin_of(owner.clone()),
			asset_location.clone(),
			owner.clone().into(),
			1_000
		));

		assert_ok!(ForeignAssets::transfer(
			RuntimeHelper::origin_of(owner.clone()),
			asset_location,
			recipient.clone().into(),
			400
		));

		assert_mirrored_log_resolves_to_live_token(&owner, &recipient, 400, 400);
	});
}

// The mirror's main path: an EVM `transfer()` inside an ethereum transaction. The precompile no
// longer emits a `Transfer` itself, so the mirrored log has to land on that transaction's receipt,
// or `eth_getTransactionReceipt` serves an EVM transfer with no logs at all. A mirror that missed
// the open receipt would be buffered instead and surface as the block's synthetic transaction.
#[test]
fn mirrored_transfer_log_lands_on_the_ethereum_transaction() {
	erc20_mirror_ext().execute_with(|| {
		let owner = AccountId::from(ALICE);
		let recipient = AccountId::from(BOB);
		Balances::mint_into(&owner, 100 * UNITS).unwrap();
		// The ethereum path burns the round-up of the fee, which `Dap` resolves into its staging
		// account — so that account has to exist before the transaction runs.
		Balances::mint_into(&Dap::staging_account(), ExistentialDeposit::get()).unwrap();
		// Dispatching the extrinsic directly skips `ChargeTransactionPayment`, so seed the fee pot
		// the storage deposit is settled against.
		<Runtime as pallet_revive::Config>::FeeInfo::deposit_txfee(
			<Balances as fungible::Balanced<AccountId>>::issue(UNITS),
		);

		let asset_id: AssetIdForTrustBackedAssets = 1;
		assert_ok!(Assets::force_create(
			RuntimeHelper::root_origin(),
			asset_id.into(),
			owner.clone().into(),
			true,
			1
		));
		assert_ok!(Assets::mint(
			RuntimeHelper::origin_of(owner.clone()),
			asset_id.into(),
			owner.clone().into(),
			1_000
		));

		// The mint is mirrored too, and with no ethereum transaction open it buffers for its
		// block's synthetic transaction — so drain it and leave that block behind. `run_to_block`
		// finalizes `frame_system` only, hence the explicit `on_finalize` here.
		Revive::on_finalize(System::block_number());
		RuntimeHelper::run_to_block(2, owner.clone());

		let mut token =
			<InlineIdConfig<{ TRUST_BACKED_ASSETS_PRECOMPILE }> as AssetPrecompileConfig>::MATCHER
				.base_address();
		token[..4].copy_from_slice(&asset_id.to_be_bytes());
		let recipient_addr =
			<Runtime as pallet_revive::Config>::AddressMapper::to_address(&recipient);
		let data = IERC20::transferCall { to: recipient_addr.0.into(), value: U256::from(400) }
			.abi_encode();

		assert_ok!(EthCallBuilder::<Runtime>::eth_call(
			pallet_revive::Origin::<Runtime>::EthTransaction(owner.clone()).into(),
			H160::from(token)
		)
		.data(data)
		.build());
		// The transfer ran rather than reverted — a reverted frame rolls its logs back too.
		assert_eq!(Assets::balance(asset_id, &owner), 600);

		Revive::on_finalize(System::block_number());

		// One transaction in the block and no synthetic one: the log took the receipt of the
		// transaction that caused it, and the bloom the header commits to carries it.
		let block = Revive::eth_block();
		let hashes = match block.transactions {
			HashesOrTransactionInfos::Hashes(hashes) => hashes,
			_ => panic!("expected transaction hashes"),
		};
		assert_eq!(hashes.len(), 1, "the mirrored log added a transaction to the block");
		assert!(
			Revive::eth_synthetic_transaction().is_none(),
			"the mirrored log was buffered instead of taking the open receipt"
		);
		assert_ne!(block.logs_bloom.0, [0u8; 256], "the mirrored log never reached the bloom");
	});
}

// A mirrored transfer inside a `batch_all` that rolls back: the balance change and its event are
// gone, and the receipt of the `eth_substrate_call` around it, which succeeds since `batch` returns
// `Ok` on an interrupted inner call, must not keep the `Transfer` either.
#[test]
fn rolled_back_batch_all_keeps_a_mirrored_transfer_off_the_receipt() {
	erc20_mirror_ext().execute_with(|| {
		let owner = AccountId::from(ALICE);
		let recipient = AccountId::from(BOB);
		Balances::mint_into(&owner, 100 * UNITS).unwrap();

		let asset_id: AssetIdForTrustBackedAssets = 1;
		assert_ok!(Assets::force_create(
			RuntimeHelper::root_origin(),
			asset_id.into(),
			owner.clone().into(),
			true,
			1
		));
		assert_ok!(Assets::mint(
			RuntimeHelper::origin_of(owner.clone()),
			asset_id.into(),
			owner.clone().into(),
			1_000
		));
		Revive::on_finalize(System::block_number());
		RuntimeHelper::run_to_block(2, owner.clone());

		let transfer = |amount| {
			RuntimeCall::Assets(pallet_assets::Call::transfer {
				id: asset_id.into(),
				target: recipient.clone().into(),
				amount,
			})
		};
		let call = RuntimeCall::Utility(pallet_utility::Call::batch {
			calls: vec![RuntimeCall::Utility(pallet_utility::Call::batch_all {
				// 700 exceeds the balance only after the first transfer debited 400; a no-op
				// first transfer would let it succeed and fail the balance assertion below.
				calls: vec![transfer(400).into(), transfer(700).into()],
			})
			.into()],
		});
		assert_ok!(Revive::eth_substrate_call(
			pallet_revive::Origin::<Runtime>::EthTransaction(owner.clone()).into(),
			Box::new(call.into()),
			vec![],
		));
		assert_eq!(Assets::balance(asset_id, &owner), 1_000, "the first transfer rolled back");
		assert!(
			System::events().iter().any(|record| matches!(
				&record.event,
				RuntimeEvent::Utility(pallet_utility::Event::BatchInterrupted { index: 0, error })
					if *error ==
						pallet_assets::Error::<Runtime, TrustBackedAssetsInstance>::BalanceLow
							.into()
			)),
			"the batch_all was interrupted, which needs the first transfer's debit"
		);
		assert!(
			!System::events().iter().any(|record| matches!(
				record.event,
				RuntimeEvent::Revive(pallet_revive::Event::EthExtrinsicRevert { .. })
			)),
			"and the transaction still succeeded"
		);

		Revive::on_finalize(System::block_number());

		let block = Revive::eth_block();
		let hashes = match block.transactions {
			HashesOrTransactionInfos::Hashes(hashes) => hashes,
			_ => panic!("expected transaction hashes"),
		};
		assert_eq!(hashes.len(), 1, "the transaction is in the block");
		assert_eq!(block.logs_bloom.0, [0u8; 256], "with no log in its receipt");
		assert!(Revive::eth_synthetic_transaction().is_none());
	});
}

// A plain asset transfer dispatched through `eth_substrate_call` runs with a receipt open, so its
// mirrored `Transfer` goes onto that receipt rather than into the buffer.
#[test]
fn a_transfer_under_eth_substrate_call_puts_its_mirror_on_the_receipt() {
	erc20_mirror_ext().execute_with(|| {
		let owner = AccountId::from(ALICE);
		let recipient = AccountId::from(BOB);
		Balances::mint_into(&owner, 100 * UNITS).unwrap();

		let asset_id: AssetIdForTrustBackedAssets = 1;
		assert_ok!(Assets::force_create(
			RuntimeHelper::root_origin(),
			asset_id.into(),
			owner.clone().into(),
			true,
			1
		));
		assert_ok!(Assets::mint(
			RuntimeHelper::origin_of(owner.clone()),
			asset_id.into(),
			owner.clone().into(),
			1_000
		));
		Revive::on_finalize(System::block_number());
		RuntimeHelper::run_to_block(2, owner.clone());

		let transfer = RuntimeCall::Assets(pallet_assets::Call::transfer {
			id: asset_id.into(),
			target: recipient.clone().into(),
			amount: 400,
		});
		assert_ok!(Revive::eth_substrate_call(
			pallet_revive::Origin::<Runtime>::EthTransaction(owner.clone()).into(),
			Box::new(transfer.into()),
			vec![],
		));
		assert_eq!(Assets::balance(asset_id, &recipient), 400, "the transfer ran");

		Revive::on_finalize(System::block_number());

		let block = Revive::eth_block();
		let hashes = match block.transactions {
			HashesOrTransactionInfos::Hashes(hashes) => hashes,
			_ => panic!("expected transaction hashes"),
		};
		assert_eq!(hashes.len(), 1, "the transaction is in the block, and no synthetic one");
		assert_ne!(block.logs_bloom.0, [0u8; 256], "with the mirrored `Transfer` in its receipt");
		assert!(Revive::eth_synthetic_transaction().is_none());
	});
}

// Buffering a log registers at least its encoded bytes as proof size, whatever admitted it: an
// assets extrinsic, a storage deposit settled by a contract frame, an XCM fee swap, a batch. The
// entries never reach the proof, the buffer is written and taken within the block, but the
// unchecked registration stays in `BlockWeight` through reclaim, so the proof budget admits only so
// many entries with no per-producer weight. The bound is taken at the smallest entry any producer
// could write rather than at the mirror's `Transfer` log.
#[test]
fn a_block_cannot_buffer_enough_logs_to_reach_the_cap_once_enabled() {
	let smallest_entry_bytes = pallet_revive::OutsideFrameLog {
		event_index: 0,
		contract: H160::zero(),
		topics: Vec::new(),
		data: Vec::new(),
	}
	.encoded_size() as u64;

	let proof_budget = RuntimeBlockWeights::get().max_block.proof_size();
	let most_logs_a_block_can_buffer = proof_budget / smallest_entry_bytes;
	let cap = OUTSIDE_FRAME_LOGS_CAP_ONCE_ENABLED as u64;
	assert!(
		most_logs_a_block_can_buffer < cap,
		"a {proof_budget}-byte proof holds up to {most_logs_a_block_can_buffer} logs of \
		 {smallest_entry_bytes} bytes, so a cap of {cap} is reachable"
	);
}

// Until every eth-rpc reads receipt data V2 the buffer stays off: a mirrored balance change is an
// event and nothing else, so a block's transaction list matches what any eth-rpc can serve.
#[test]
fn mirrored_logs_are_not_buffered_until_the_rollout_enables_them() {
	use frame_support::traits::Get;
	assert_eq!(<<Runtime as pallet_revive::Config>::MaxOutsideFrameLogs as Get<u32>>::get(), 0);

	erc20_mirror_ext().execute_with(|| {
		let owner = AccountId::from(ALICE);
		Balances::mint_into(&owner, 100 * UNITS).unwrap();
		let asset_id: AssetIdForTrustBackedAssets = 1;
		assert_ok!(Assets::force_create(
			RuntimeHelper::root_origin(),
			asset_id.into(),
			owner.clone().into(),
			true,
			1
		));
		assert_ok!(Assets::mint(
			RuntimeHelper::origin_of(owner.clone()),
			asset_id.into(),
			owner.clone().into(),
			1_000
		));
		assert!(
			System::events().iter().any(|record| matches!(
				record.event,
				RuntimeEvent::Revive(pallet_revive::Event::ContractEmitted { .. })
			)),
			"the mint is mirrored as an event"
		);

		Revive::on_finalize(System::block_number());

		assert!(Revive::eth_synthetic_transaction().is_none());
		assert_eq!(Revive::eth_block().transactions.len(), 0);
	});
}

#[test]
fn staking_inflation_correct_single_era() {
	let total = staking::IssuanceCurve::issue(0, MILLISECONDS_PER_HOUR);
	// Total per hour is ~47.6 WND
	assert_relative_eq!(total as f64, (4_760 * CENTS) as f64, max_relative = 0.001);
}

#[test]
fn staking_inflation_correct_longer_era() {
	// Twice the era duration means twice the emission:
	let total_1x = staking::IssuanceCurve::issue(0, MILLISECONDS_PER_HOUR);
	let total_2x = staking::IssuanceCurve::issue(0, 2 * MILLISECONDS_PER_HOUR);
	assert_relative_eq!(total_2x as f64, total_1x as f64 * 2.0, max_relative = 0.001);
}

#[test]
fn staking_inflation_correct_whole_year() {
	let yearly_emission =
		staking::IssuanceCurve::issue(0, (36525 * 24 * MILLISECONDS_PER_HOUR) / 100);
	// Our yearly emissions is about 417k WND:
	assert_relative_eq!(yearly_emission as f64, (417_307 * UNITS) as f64, max_relative = 0.001);
}

// 10 years into the future, our values do not overflow.
#[test]
fn staking_inflation_correct_not_overflow() {
	let ten_year_emission =
		staking::IssuanceCurve::issue(0, (36525 * 24 * MILLISECONDS_PER_HOUR) / 10);
	let initial_ti: i128 = 5_216_342_402_773_185_773;
	let projected_total_issuance = ten_year_emission as i128 + initial_ti;

	// In 2034, there will be about 9.39 million WND in existence.
	assert_relative_eq!(
		projected_total_issuance as f64,
		(9_390_000 * UNITS) as f64,
		max_relative = 0.001
	);
}

// Print percent per year, just as convenience.
#[test]
fn staking_inflation_correct_print_percent() {
	let yearly_emission =
		staking::IssuanceCurve::issue(0, (36525 * 24 * MILLISECONDS_PER_HOUR) / 100);
	let mut ti: i128 = 5_216_342_402_773_185_773;

	for y in 0..10 {
		let new_ti = ti + yearly_emission as i128;
		let inflation = 100.0 * (new_ti - ti) as f64 / ti as f64;
		println!("Year {y} inflation: {inflation}%");
		ti = new_ti;

		assert!(inflation <= 8.0 && inflation > 2.0, "sanity check");
	}
}

#[test]
fn exchange_asset_success() {
	exchange_asset_on_asset_hub_works::<
		Runtime,
		RuntimeCall,
		RuntimeOrigin,
		Block,
		ForeignAssetsInstance,
	>(
		collator_session_keys(),
		ASSET_HUB_ID,
		AccountId::from(ALICE),
		WestendLocation::get(),
		true,
		500 * UNITS,
		665 * UNITS,
		None,
	);
}

#[test]
fn exchange_asset_insufficient_liquidity() {
	let log_capture = capture_test_logs!({
		exchange_asset_on_asset_hub_works::<
			Runtime,
			RuntimeCall,
			RuntimeOrigin,
			Block,
			ForeignAssetsInstance,
		>(
			collator_session_keys(),
			ASSET_HUB_ID,
			AccountId::from(ALICE),
			WestendLocation::get(),
			true,
			1_000 * UNITS,
			2_000 * UNITS,
			Some(xcm::v5::InstructionError { index: 1, error: xcm::v5::Error::NoDeal }),
		);
	});
	assert!(log_capture.contains("NoDeal"));
}

#[test]
fn exchange_asset_insufficient_balance() {
	let log_capture = capture_test_logs!({
		exchange_asset_on_asset_hub_works::<
			Runtime,
			RuntimeCall,
			RuntimeOrigin,
			Block,
			ForeignAssetsInstance,
		>(
			collator_session_keys(),
			ASSET_HUB_ID,
			AccountId::from(ALICE),
			WestendLocation::get(),
			true,
			5_000 * UNITS, // This amount will be greater than initial balance
			1_665 * UNITS,
			Some(xcm::v5::InstructionError {
				index: 0,
				error: xcm::v5::Error::FailedToTransactAsset(""),
			}),
		);
	});
	assert!(log_capture.contains("Funds are unavailable"));
}

#[test]
fn exchange_asset_pool_not_created() {
	exchange_asset_on_asset_hub_works::<
		Runtime,
		RuntimeCall,
		RuntimeOrigin,
		Block,
		ForeignAssetsInstance,
	>(
		collator_session_keys(),
		ASSET_HUB_ID,
		AccountId::from(ALICE),
		WestendLocation::get(),
		false, // Pool not created
		500 * UNITS,
		665 * UNITS,
		Some(xcm::v5::InstructionError { index: 1, error: xcm::v5::Error::NoDeal }),
	);
}

#[test]
fn exchange_asset_from_penpal_via_asset_hub_back_to_penpal() {
	exchange_asset_on_asset_hub_works::<
		Runtime,
		RuntimeCall,
		RuntimeOrigin,
		Block,
		ForeignAssetsInstance,
	>(
		collator_session_keys(),
		ASSET_HUB_ID,
		AccountId::from(ALICE),
		WestendLocation::get(),
		true,
		100_000_000_000u128,
		1_000_000_000u128,
		None,
	);
}

/// Verify that AssetHub's `RelayChainSessionKeys` is compatible with Westend's `SessionKeys`.
#[test]
fn session_keys_are_compatible_between_ah_and_rc() {
	use asset_hub_westend_runtime::staking::RelayChainSessionKeys;

	// Verify the key type IDs match in order.
	// This ensures that when keys are encoded on AssetHub and decoded on Westend (or vice versa),
	// they map to the correct key types.
	assert_eq!(
		RelayChainSessionKeys::key_ids(),
		westend_runtime::SessionKeys::key_ids(),
		"Session key type IDs must match between AssetHub and Westend"
	);
}

#[test]
fn staking_proxy_can_manage_staking_operator() {
	use asset_hub_westend_runtime::ProxyType;
	use frame_support::traits::InstanceFilter;

	// GIVEN: Staking proxy type
	let staking_proxy = ProxyType::Staking;

	// WHEN: checking if Staking can add/remove StakingOperator proxies
	let add_call = RuntimeCall::Proxy(pallet_proxy::Call::add_proxy {
		delegate: AccountId::from(BOB).into(),
		proxy_type: ProxyType::StakingOperator,
		delay: 0,
	});
	let remove_call = RuntimeCall::Proxy(pallet_proxy::Call::remove_proxy {
		delegate: AccountId::from(BOB).into(),
		proxy_type: ProxyType::StakingOperator,
		delay: 0,
	});

	// THEN: Staking proxy can manage StakingOperator proxies and is its superset
	assert!(staking_proxy.filter(&add_call));
	assert!(staking_proxy.filter(&remove_call));
	assert!(staking_proxy.is_superset(&ProxyType::StakingOperator));
}

/// Every `ProxyType` variant.
///
/// Listed exhaustively (rather than derived) so that adding a variant forces this list to be
/// updated, keeping [`proxy_type_superset_relation_matches_call_filters`] complete.
fn all_proxy_types() -> Vec<asset_hub_westend_runtime::ProxyType> {
	use asset_hub_westend_runtime::ProxyType;

	let all = vec![
		ProxyType::Any,
		ProxyType::NonTransfer,
		ProxyType::CancelProxy,
		ProxyType::Assets,
		ProxyType::AssetOwner,
		ProxyType::AssetManager,
		ProxyType::Collator,
		ProxyType::Governance,
		ProxyType::Staking,
		ProxyType::NominationPools,
		ProxyType::OldSudoBalances,
		ProxyType::OldIdentityJudgement,
		ProxyType::OldAuction,
		ProxyType::OldParaRegistration,
		ProxyType::StakingOperator,
	];

	// Exhaustiveness guard: a new variant added to `ProxyType` breaks this `match`, which is the
	// signal to also add it above.
	for proxy_type in all.iter() {
		match proxy_type {
			ProxyType::Any |
			ProxyType::NonTransfer |
			ProxyType::CancelProxy |
			ProxyType::Assets |
			ProxyType::AssetOwner |
			ProxyType::AssetManager |
			ProxyType::Collator |
			ProxyType::Governance |
			ProxyType::Staking |
			ProxyType::NominationPools |
			ProxyType::OldSudoBalances |
			ProxyType::OldIdentityJudgement |
			ProxyType::OldAuction |
			ProxyType::OldParaRegistration |
			ProxyType::StakingOperator => (),
		}
	}

	all
}

/// At least one call from every pallet family referenced by the `InstanceFilter<RuntimeCall>`
/// implementation for `ProxyType`, so that the lattice check below actually exercises the
/// boundaries the filters draw.
fn representative_proxy_calls() -> Vec<RuntimeCall> {
	let remark = || RuntimeCall::System(frame_system::Call::remark { remark: vec![] });

	vec![
		remark(),
		RuntimeCall::Balances(pallet_balances::Call::transfer_keep_alive {
			dest: AccountId::from(BOB).into(),
			value: 1,
		}),
		// Admitted by `AssetOwner`.
		RuntimeCall::Assets(pallet_assets::Call::<Runtime, TrustBackedAssetsInstance>::create {
			id: codec::Compact(1),
			admin: AccountId::from(BOB).into(),
			min_balance: 1,
		}),
		// Admitted by `AssetManager`.
		RuntimeCall::Assets(pallet_assets::Call::<Runtime, TrustBackedAssetsInstance>::mint {
			id: codec::Compact(1),
			beneficiary: AccountId::from(BOB).into(),
			amount: 1,
		}),
		// Admitted by neither `AssetOwner` nor `AssetManager`, only by `Assets`.
		RuntimeCall::Assets(pallet_assets::Call::<Runtime, TrustBackedAssetsInstance>::transfer {
			id: codec::Compact(1),
			target: AccountId::from(BOB).into(),
			amount: 1,
		}),
		RuntimeCall::Nfts(pallet_nfts::Call::set_collection_max_supply {
			collection: 1,
			max_supply: 1,
		}),
		RuntimeCall::Nfts(pallet_nfts::Call::lock_item_transfer { collection: 1, item: 1 }),
		RuntimeCall::Uniques(pallet_uniques::Call::set_collection_max_supply {
			collection: 1,
			max_supply: 1,
		}),
		RuntimeCall::Uniques(pallet_uniques::Call::freeze { collection: 1, item: 1 }),
		RuntimeCall::NftFractionalization(pallet_nft_fractionalization::Call::unify {
			nft_collection_id: 1,
			nft_id: 1,
			asset_id: 1,
			beneficiary: AccountId::from(BOB).into(),
		}),
		RuntimeCall::Scheduler(pallet_scheduler::Call::cancel { when: 1, index: 0 }),
		RuntimeCall::Treasury(pallet_treasury::Call::void_spend { index: 0 }),
		RuntimeCall::Vesting(pallet_vesting::Call::vest {}),
		RuntimeCall::ConvictionVoting(pallet_conviction_voting::Call::remove_vote {
			class: None,
			index: 0,
		}),
		RuntimeCall::Referenda(pallet_referenda::Call::refund_decision_deposit { index: 0 }),
		RuntimeCall::Whitelist(pallet_whitelist::Call::remove_whitelisted_call {
			call_hash: Default::default(),
		}),
		RuntimeCall::Proxy(pallet_proxy::Call::reject_announcement {
			delegate: AccountId::from(BOB).into(),
			call_hash: Default::default(),
		}),
		RuntimeCall::Proxy(pallet_proxy::Call::add_proxy {
			delegate: AccountId::from(BOB).into(),
			proxy_type: asset_hub_westend_runtime::ProxyType::StakingOperator,
			delay: 0,
		}),
		RuntimeCall::Utility(pallet_utility::Call::batch { calls: vec![] }),
		RuntimeCall::Utility(pallet_utility::Call::as_derivative {
			index: 0,
			call: Box::new(remark().into()),
		}),
		RuntimeCall::Multisig(pallet_multisig::Call::as_multi_threshold_1 {
			other_signatories: vec![],
			call: Box::new(remark().into()),
		}),
		RuntimeCall::CollatorSelection(pallet_collator_selection::Call::set_desired_candidates {
			max: 1,
		}),
		RuntimeCall::Session(pallet_session::Call::purge_keys {}),
		RuntimeCall::Staking(pallet_staking_async::Call::chill {}),
		RuntimeCall::Staking(pallet_staking_async::Call::nominate { targets: vec![] }),
		RuntimeCall::StakingRcClient(pallet_staking_async_rc_client::Call::purge_keys {
			max_delivery_and_remote_execution_fee: None,
		}),
		RuntimeCall::NominationPools(pallet_nomination_pools::Call::chill { pool_id: 0 }),
		RuntimeCall::VoterList(
			pallet_bags_list::Call::<Runtime, pallet_bags_list::Instance1>::rebag {
				dislocated: AccountId::from(BOB).into(),
			},
		),
	]
}

/// `pallet_proxy` authorizes `add_proxy`/`remove_proxy` through `ProxyType::is_superset`, so a
/// proxy type that *declares* itself a superset of another must also *admit* every call that other
/// type admits. Otherwise the "smaller" type is reachable as an escalation: the declared superset
/// can grant itself the subset proxy and thereby gain permissions its own filter denies.
///
/// This checks that property across the whole lattice rather than a single pair, so the class of
/// bug cannot silently reappear on another edge.
#[test]
fn proxy_type_superset_relation_matches_call_filters() {
	use frame_support::traits::InstanceFilter;

	let calls = representative_proxy_calls();

	for superset in all_proxy_types() {
		for subset in all_proxy_types() {
			if !superset.is_superset(&subset) {
				continue;
			}

			for call in calls.iter() {
				if subset.filter(call) {
					assert!(
						superset.filter(call),
						"lattice violated: {superset:?} declares itself a superset of {subset:?}, \
						 but rejects {call:?} which {subset:?} admits",
					);
				}
			}
		}
	}
}

/// Regression test for <https://github.com/paritytech/polkadot-sdk/issues/12724>.
///
/// `NonTransfer` used to claim `Governance` as a subset while denying the `Treasury`,
/// `ConvictionVoting`, `Referenda` and `Whitelist` calls that `Governance` admits, which let a
/// `NonTransfer` proxy add a `Governance` proxy and widen its own permissions.
#[test]
fn non_transfer_proxy_is_not_a_superset_of_governance() {
	use asset_hub_westend_runtime::ProxyType;
	use frame_support::traits::InstanceFilter;

	// `NonTransfer` denies every governance call family that `Governance` admits, except `Utility`.
	for call in [
		RuntimeCall::Treasury(pallet_treasury::Call::void_spend { index: 0 }),
		RuntimeCall::ConvictionVoting(pallet_conviction_voting::Call::remove_vote {
			class: None,
			index: 0,
		}),
		RuntimeCall::Referenda(pallet_referenda::Call::refund_decision_deposit { index: 0 }),
		RuntimeCall::Whitelist(pallet_whitelist::Call::remove_whitelisted_call {
			call_hash: Default::default(),
		}),
	] {
		assert!(ProxyType::Governance.filter(&call), "Governance must admit {call:?}");
		assert!(!ProxyType::NonTransfer.filter(&call), "NonTransfer must deny {call:?}");
	}

	// So it must not declare itself a superset of it. This is what stops a `NonTransfer` proxy
	// from granting itself a `Governance` proxy: `pallet_proxy` gates `add_proxy`/`remove_proxy`
	// on `is_superset` before it ever consults `filter`, which by itself does not deny `Proxy`
	// calls.
	assert!(!ProxyType::NonTransfer.is_superset(&ProxyType::Governance));

	// The other declared `NonTransfer` subsets are unaffected.
	for subset in [
		ProxyType::Collator,
		ProxyType::Staking,
		ProxyType::NominationPools,
		ProxyType::StakingOperator,
	] {
		assert!(ProxyType::NonTransfer.is_superset(&subset));
	}
}

/// A location usable as an asset id for the `xcm::v5::Location`-keyed pallets.
fn some_asset_location() -> xcm::v5::Location {
	xcm::v5::Location::new(1, [xcm::v5::Junction::Parachain(1000)])
}

/// Calls that move the delegator's funds or assets, and so must be denied to a `NonTransfer`
/// proxy. Each is labelled so a failure names the call that slipped through.
fn value_moving_calls() -> Vec<(&'static str, RuntimeCall)> {
	vec![
		(
			"ForeignAssets::transfer",
			RuntimeCall::ForeignAssets(
				pallet_assets::Call::<Runtime, ForeignAssetsInstance>::transfer {
					id: some_asset_location(),
					target: AccountId::from(BOB).into(),
					amount: 1,
				},
			),
		),
		(
			"PoolAssets::transfer",
			RuntimeCall::PoolAssets(pallet_assets::Call::<
				Runtime,
				asset_hub_westend_runtime::PoolAssetsInstance,
			>::transfer {
				id: 1,
				target: AccountId::from(BOB).into(),
				amount: 1,
			}),
		),
		(
			"AssetConversion::swap_exact_tokens_for_tokens",
			RuntimeCall::AssetConversion(
				pallet_asset_conversion::Call::swap_exact_tokens_for_tokens {
					path: vec![Box::new(some_asset_location()), Box::new(some_asset_location())],
					amount_in: 1,
					amount_out_min: 1,
					send_to: AccountId::from(BOB),
					keep_alive: false,
				},
			),
		),
		(
			"Psm::mint",
			RuntimeCall::Psm(pallet_psm::Call::mint {
				internal_asset: some_asset_location(),
				external_asset: some_asset_location(),
				external_amount: 1,
				max_fee: sp_runtime::Permill::zero(),
			}),
		),
		(
			"PolkadotXcm::transfer_assets",
			RuntimeCall::PolkadotXcm(pallet_xcm::Call::transfer_assets {
				dest: Box::new(xcm::VersionedLocation::from(some_asset_location())),
				beneficiary: Box::new(xcm::VersionedLocation::from(some_asset_location())),
				assets: Box::new(xcm::VersionedAssets::from(XcmAssets::new())),
				fee_asset_item: 0,
				weight_limit: WeightLimit::Unlimited,
			}),
		),
		(
			"Revive::call",
			RuntimeCall::Revive(pallet_revive::Call::call {
				dest: Default::default(),
				value: 1,
				weight_limit: Weight::zero(),
				storage_deposit_limit: 0,
				data: vec![],
			}),
		),
		(
			"Indices::transfer",
			RuntimeCall::Indices(pallet_indices::Call::transfer {
				new: AccountId::from(BOB).into(),
				index: 0,
			}),
		),
	]
}

/// Regression test for <https://github.com/paritytech/polkadot-sdk/issues/12466>.
///
/// `ProxyType::NonTransfer` is documented as permitting "any call that does not transfer funds or
/// assets", but it is implemented as a deny-list and so fails open. `ForeignAssets` and
/// `PoolAssets` transfers were reachable, as were swaps, XCM transfers, contract calls carrying a
/// value, and index transfers (which repatriate the reserved deposit).
#[test]
fn non_transfer_proxy_rejects_value_moving_calls() {
	use asset_hub_westend_runtime::ProxyType;
	use frame_support::traits::InstanceFilter;

	// Collected rather than asserted one by one, so a regression reports every call that slipped
	// through instead of only the first.
	let mut leaked = Vec::new();
	for (name, call) in value_moving_calls() {
		if ProxyType::NonTransfer.filter(&call) {
			leaked.push(name);
		}
		// The call is otherwise well-formed and reachable by a fully permissioned proxy.
		assert!(ProxyType::Any.filter(&call), "Any must permit {name}");
	}

	assert!(
		leaked.is_empty(),
		"NonTransfer must reject calls that move funds or assets, but permitted: {leaked:?}",
	);
}

/// The deny-list above must not over-reach: calls that do not move value stay available, including
/// the ones backing the proxy types `NonTransfer` declares as its subsets.
#[test]
fn non_transfer_proxy_still_permits_non_value_moving_calls() {
	use asset_hub_westend_runtime::ProxyType;
	use frame_support::traits::InstanceFilter;

	let permitted = vec![
		("Indices::claim", RuntimeCall::Indices(pallet_indices::Call::claim { index: 0 })),
		("Indices::freeze", RuntimeCall::Indices(pallet_indices::Call::freeze { index: 0 })),
		("Vesting::vest", RuntimeCall::Vesting(pallet_vesting::Call::vest {})),
		("Staking::chill", RuntimeCall::Staking(pallet_staking_async::Call::chill {})),
		("Session::purge_keys", RuntimeCall::Session(pallet_session::Call::purge_keys {})),
		(
			"NominationPools::chill",
			RuntimeCall::NominationPools(pallet_nomination_pools::Call::chill { pool_id: 0 }),
		),
		(
			"CollatorSelection::set_desired_candidates",
			RuntimeCall::CollatorSelection(
				pallet_collator_selection::Call::set_desired_candidates { max: 1 },
			),
		),
		("System::remark", RuntimeCall::System(frame_system::Call::remark { remark: vec![] })),
	];

	for (name, call) in permitted {
		assert!(ProxyType::NonTransfer.filter(&call), "NonTransfer must still permit {name}");
	}
}

/// Verifies StakingOperator filter allows validator operations and session key management,
/// but forbids fund management.
#[test]
fn staking_operator_filter_allows_validator_ops_and_session_keys() {
	use asset_hub_westend_runtime::ProxyType;
	use frame_support::traits::InstanceFilter;
	use pallet_staking_async::{Call as StakingCall, RewardDestination, ValidatorPrefs};
	use pallet_staking_async_rc_client::Call as RcClientCall;

	let operator = ProxyType::StakingOperator;

	// StakingOperator can perform validator operations
	assert!(operator
		.filter(&RuntimeCall::Staking(StakingCall::validate { prefs: ValidatorPrefs::default() })));
	assert!(operator.filter(&RuntimeCall::Staking(StakingCall::chill {})));
	assert!(operator.filter(&RuntimeCall::Staking(StakingCall::kick { who: vec![] })));

	// StakingOperator can manage session keys
	assert!(operator.filter(&RuntimeCall::StakingRcClient(RcClientCall::set_keys {
		keys: Default::default(),
		proof: Default::default(),
		max_delivery_and_remote_execution_fee: None,
	})));
	assert!(operator.filter(&RuntimeCall::StakingRcClient(RcClientCall::purge_keys {
		max_delivery_and_remote_execution_fee: None,
	})));

	// StakingOperator can manage the session keys of this chain, to collate here
	assert!(operator.filter(&RuntimeCall::Session(pallet_session::Call::set_keys {
		keys: SessionKeys {
			aura: AuraId::from(sp_core::sr25519::Public::from_raw(ALICE)),
			authority_discovery: AuthorityDiscoveryId::from(sp_core::sr25519::Public::from_raw(
				ALICE,
			)),
		},
		proof: vec![],
	})));
	assert!(operator.filter(&RuntimeCall::Session(pallet_session::Call::purge_keys {})));

	// StakingOperator can batch operations
	assert!(operator.filter(&RuntimeCall::Utility(pallet_utility::Call::batch { calls: vec![] })));
	assert!(
		operator.filter(&RuntimeCall::Utility(pallet_utility::Call::batch_all { calls: vec![] }))
	);
	assert!(
		operator.filter(&RuntimeCall::Utility(pallet_utility::Call::force_batch { calls: vec![] }))
	);

	// StakingOperator cannot use non-batching utility calls
	assert!(!operator.filter(&RuntimeCall::Utility(pallet_utility::Call::as_derivative {
		index: 0,
		call: Box::new(RuntimeCall::System(frame_system::Call::remark { remark: vec![] }).into()),
	})));
	assert!(!operator.filter(&RuntimeCall::Utility(pallet_utility::Call::dispatch_as {
		as_origin: Box::new(asset_hub_westend_runtime::OriginCaller::system(
			frame_system::RawOrigin::Root,
		)),
		call: Box::new(RuntimeCall::System(frame_system::Call::remark { remark: vec![] }).into()),
	})));
	assert!(!operator.filter(&RuntimeCall::Utility(pallet_utility::Call::with_weight {
		call: Box::new(RuntimeCall::System(frame_system::Call::remark { remark: vec![] }).into()),
		weight: Default::default(),
	})));

	// StakingOperator cannot manage funds or nominations
	assert!(!operator.filter(&RuntimeCall::Staking(StakingCall::bond {
		value: 100,
		payee: RewardDestination::Staked
	})));
	assert!(!operator.filter(&RuntimeCall::Staking(StakingCall::unbond { value: 100 })));
	assert!(!operator.filter(&RuntimeCall::Staking(StakingCall::nominate { targets: vec![] })));
	assert!(!operator.filter(&RuntimeCall::Staking(StakingCall::set_payee {
		payee: RewardDestination::Staked
	})));
}

/// Test that a pure proxy stash can delegate to a StakingOperator
/// who can then call validate, chill, and manage session keys.
#[test]
fn pure_proxy_stash_can_delegate_to_staking_operator() {
	use asset_hub_westend_runtime::ProxyType;

	let controller: AccountId = ALICE.into();
	let operator: AccountId = BOB.into();

	ExtBuilder::<Runtime>::default()
		.with_collators(vec![AccountId::from(ALICE)])
		.with_session_keys(collator_session_keys().session_keys())
		.build()
		.execute_with(|| {
			// GIVEN: fund controller and operator
			assert_ok!(Balances::mint_into(&controller, 100 * UNITS));
			assert_ok!(Balances::mint_into(&operator, 100 * UNITS));

			// WHEN: controller creates a pure proxy stash with Staking proxy type
			assert_ok!(Proxy::create_pure(
				RuntimeOrigin::signed(controller.clone()),
				ProxyType::Staking,
				0,
				0
			));
			let pure_stash = Proxy::pure_account(&controller, &ProxyType::Staking, 0, None);

			// Fund the pure proxy stash
			assert_ok!(Balances::mint_into(&pure_stash, 100 * UNITS));

			// WHEN: controller (via Staking proxy) adds StakingOperator proxy for the operator
			let add_operator_call = RuntimeCall::Proxy(pallet_proxy::Call::add_proxy {
				delegate: operator.clone().into(),
				proxy_type: ProxyType::StakingOperator,
				delay: 0,
			});
			assert_ok!(Proxy::proxy(
				RuntimeOrigin::signed(controller.clone()),
				pure_stash.clone().into(),
				None,
				Box::new(add_operator_call.into()),
			));

			// THEN: operator can call chill on behalf of pure proxy stash
			let chill_call = RuntimeCall::Staking(pallet_staking_async::Call::chill {});
			assert_ok!(Proxy::proxy(
				RuntimeOrigin::signed(operator.clone()),
				pure_stash.clone().into(),
				None,
				Box::new(chill_call.into()),
			));

			// THEN: operator can call validate on behalf of pure proxy stash
			let validate_call = RuntimeCall::Staking(pallet_staking_async::Call::validate {
				prefs: Default::default(),
			});
			assert_ok!(Proxy::proxy(
				RuntimeOrigin::signed(operator.clone()),
				pure_stash.clone().into(),
				None,
				Box::new(validate_call.into()),
			));

			// THEN: operator can call purge_keys (session key management on AssetHub)
			let purge_keys_call =
				RuntimeCall::StakingRcClient(pallet_staking_async_rc_client::Call::purge_keys {
					max_delivery_and_remote_execution_fee: None,
				});
			assert_ok!(Proxy::proxy(
				RuntimeOrigin::signed(operator.clone()),
				pure_stash.clone().into(),
				None,
				Box::new(purge_keys_call.into()),
			));

			// THEN: operator CANNOT call bond (fund management is forbidden)
			// Note: Proxy::proxy returns Ok(()) even when the proxied call fails due to filter.
			// The actual result is emitted as a ProxyExecuted event.
			let bond_call = RuntimeCall::Staking(pallet_staking_async::Call::bond {
				value: 10 * UNITS,
				payee: pallet_staking_async::RewardDestination::Staked,
			});
			assert_ok!(Proxy::proxy(
				RuntimeOrigin::signed(operator.clone()),
				pure_stash.clone().into(),
				None,
				Box::new(bond_call.into()),
			));
			// Check that the proxied call failed due to filter (CallFiltered error)
			System::assert_last_event(
				pallet_proxy::Event::ProxyExecuted {
					result: Err(frame_system::Error::<Runtime>::CallFiltered.into()),
				}
				.into(),
			);
		});
}

mod remote_test {
	use super::*;

	/// Runs the revive migrations v4, v5, v6 and `native_to_pgas` on live Westend Asset Hub state,
	/// after the runtime's `CreatePGASAsset` single-block migration, the way an upgrade runs them,
	/// and then the pallet's `try_state` check.
	///
	/// - `CreatePGASAsset` creates the PGAS asset if the state lacks it, as the upgrade does before
	///   the multi-block migrations start.
	/// - v4, v5, v6 and `native_to_pgas` run in that order as `pallet-migrations` runs them: in
	///   transactional steps of at most `MbmServiceWeight` each, between their own `pre_upgrade`
	///   and `post_upgrade` checks.
	/// - The test prints the state the migrations find and leave, the blocks each migration takes
	///   and the number of holders whose native deposit `native_to_pgas` swapped to PGAS.
	/// - It runs the `try_state` check of `pallet_revive` on the migrated state.
	/// - It then removes one code blob whose owner had no native row before the migrations and
	///   checks the refund: the owner's row after `native_to_pgas` in native, the rest at
	///   `PGasRefundPercent` in PGAS.
	///
	/// Only the pallets the migrations touch are scraped, without child tries. `SNAP` names a
	/// snapshot file: it is written on the first run and read on later ones. `WS` overrides the
	/// RPC endpoint of the first run.
	///
	/// ```bash
	/// SNAP=<PATH> cargo test -r -p asset-hub-westend-runtime --features try-runtime \
	///   --test tests revive_migrations_on_live_state -- --ignored --nocapture
	/// ```
	#[cfg(feature = "try-runtime")]
	#[tokio::test]
	#[ignore]
	async fn revive_migrations_on_live_state() {
		use asset_hub_westend_runtime::{
			AssetsHolder, CreatePGASAsset, MbmServiceWeight, PGASAssetId, PGasRefundPercent,
			RuntimeHoldReason,
		};
		use frame_support::{
			migrations::SteppedMigration,
			pallet_prelude::ValueQuery,
			storage::{storage_prefix, PrefixIterator},
			storage_alias,
			traits::{
				fungible::{Inspect as _, InspectHold as _},
				fungibles, OnRuntimeUpgrade, TryState, TryStateSelect,
			},
			weights::{Weight, WeightMeter},
			Blake2_128Concat, Identity,
		};
		use pallet_revive::{migrations::native_to_pgas, AddressMapper, HoldReason};
		use remote_externalities::{Builder, Mode, OfflineConfig, OnlineConfig, SnapshotConfig};
		use std::collections::{BTreeMap, BTreeSet};

		/// Leading fields of `pallet_revive::CodeInfo`, which is not exported.
		#[derive(Encode, Decode)]
		struct CodeInfoHead {
			owner: AccountId,
			#[codec(compact)]
			deposit: Balance,
			#[codec(compact)]
			refcount: u64,
		}
		#[storage_alias]
		type CodeInfoOf = StorageMap<Revive, Identity, H256, CodeInfoHead>;
		/// `NativeDepositOf` before v5.
		mod before {
			use frame_support::{pallet_prelude::ValueQuery, storage_alias, Identity};
			use parachains_common::{AccountId, Balance};

			#[storage_alias]
			pub type NativeDepositOf = StorageDoubleMap<
				Revive,
				Identity,
				AccountId,
				Identity,
				AccountId,
				Balance,
				ValueQuery,
			>;
		}
		/// `NativeDepositOf` from v5 on.
		#[storage_alias]
		type NativeDepositOf = StorageDoubleMap<
			Revive,
			Blake2_128Concat,
			AccountId,
			Blake2_128Concat,
			AccountId,
			Balance,
			ValueQuery,
		>;

		/// Every `(key suffix, value)` of a Revive storage map, undecoded.
		fn raw_map(item: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
			let prefix = storage_prefix(b"Revive", item).to_vec();
			PrefixIterator::<(Vec<u8>, Vec<u8>)>::new(prefix.clone(), prefix, |k, v| {
				Ok((k.to_vec(), v.to_vec()))
			})
			.collect()
		}
		fn native(reason: HoldReason, who: &AccountId) -> Balance {
			Balances::balance_on_hold(&RuntimeHoldReason::from(reason), who)
		}
		fn pgas(reason: HoldReason, who: &AccountId) -> Balance {
			<AssetsHolder as fungibles::InspectHold<AccountId>>::balance_on_hold(
				PGASAssetId::get(),
				&RuntimeHoldReason::from(reason),
				who,
			)
		}
		/// `(address, account, AccountType variant)` of every revive account before v5: 0 is a
		/// contract, 1 a plain EOA and 2 an EIP-7702 delegated EOA.
		fn revive_accounts() -> Vec<(H160, AccountId, u8)> {
			raw_map(b"AccountInfoOf")
				.into_iter()
				.map(|(k, v)| {
					let addr = H160::from_slice(&k[..20]);
					(
						addr,
						<Runtime as pallet_revive::Config>::AddressMapper::to_account_id(&addr),
						v[0],
					)
				})
				.collect()
		}
		/// `(legacy, new)` counts of `DeletionQueue` slots: a legacy slot is a bare `TrieId`, a
		/// new one is followed by a 32 byte account.
		fn deletion_queue() -> (usize, usize) {
			let mut counts = (0, 0);
			for (_, v) in raw_map(b"DeletionQueue") {
				let len = codec::Compact::<u32>::decode(&mut &v[..]).expect("trie id length").0;
				let prefix = codec::Compact(len).encode().len();
				match v.len() - prefix - len as usize {
					0 => counts.0 += 1,
					32 => counts.1 += 1,
					other => panic!("DeletionQueue slot with {other} trailing bytes"),
				}
			}
			counts
		}
		/// Holders whose native hold under `reason` differs from the sum of their rows, with
		/// `(native held, rows)`.
		fn mismatches(
			reason: HoldReason,
			holders: &[AccountId],
			rows: &BTreeMap<AccountId, (u32, Balance)>,
		) -> Vec<(AccountId, Balance, Balance)> {
			holders
				.iter()
				.filter_map(|h| {
					let held = native(reason, h);
					let owed = rows.get(h).map_or(0, |r| r.1);
					(held != owed).then(|| (h.clone(), held, owed))
				})
				.collect()
		}
		/// `(row count, sum)` per holder, from `(holder, payer, amount)` rows.
		fn by_holder(
			rows: impl Iterator<Item = (AccountId, AccountId, Balance)>,
		) -> BTreeMap<AccountId, (u32, Balance)> {
			let mut by_holder: BTreeMap<AccountId, (u32, Balance)> = BTreeMap::new();
			for (holder, _payer, amount) in rows {
				let entry = by_holder.entry(holder).or_default();
				entry.0 += 1;
				entry.1 += amount;
			}
			by_holder
		}
		/// Runs `M` as `pallet-migrations` does, between its `pre_upgrade` and `post_upgrade`,
		/// and returns the result of `post_upgrade`. Prints the blocks it took, the heaviest
		/// block and the cursor variants it passed through.
		fn run<M: SteppedMigration>(name: &str) -> Result<(), sp_runtime::TryRuntimeError>
		where
			M::Cursor: core::fmt::Debug,
		{
			let state = M::pre_upgrade();
			println!("== {name}\npre_upgrade: {:?}", state.as_ref().map(|_| ()));
			let state = state.expect("pre_upgrade");
			let limit = MbmServiceWeight::get();
			let mut cursor = None;
			let mut blocks = 0u32;
			let mut heaviest = Weight::zero();
			let mut phases = BTreeSet::new();
			loop {
				blocks += 1;
				let mut meter = WeightMeter::with_limit(limit);
				let next = M::transactional_step(cursor, &mut meter).expect("step");
				heaviest = heaviest.max(meter.consumed());
				match next {
					Some(next) => {
						let name = format!("{next:?}");
						phases.insert(name.split('(').next().unwrap_or_default().to_string());
						cursor = Some(next);
					},
					None => break,
				}
			}
			println!("{blocks} blocks; cursor phases {phases:?}");
			println!("heaviest block {heaviest:?} of limit {limit:?}");
			let post = M::post_upgrade(state);
			println!("post_upgrade: {post:?}");
			post
		}

		sp_tracing::try_init_simple();
		let snap = std::env::var("SNAP").expect("SNAP env var not set");
		let mode = if std::path::Path::new(&snap).exists() {
			Mode::Offline(OfflineConfig { state_snapshot: SnapshotConfig::new(snap) })
		} else {
			Mode::Online(OnlineConfig {
				transport_uris: vec![std::env::var("WS")
					.unwrap_or_else(|_| "wss://westend-asset-hub-rpc.polkadot.io:443".into())],
				pallets: [
					"System",
					"Balances",
					"Revive",
					"Assets",
					"AssetsHolder",
					"AssetsFreezer",
				]
				.map(String::from)
				.to_vec(),
				child_trie: false,
				disable_root_check: true,
				state_snapshot: Some(SnapshotConfig::new(snap)),
				..Default::default()
			})
		};
		let mut ext = Builder::<Block>::new().mode(mode).build().await.expect("state");

		ext.execute_with(|| {
			let code = HoldReason::CodeUploadDepositReserve;
			let storage = HoldReason::StorageDepositReserve;
			let pallet_account = Revive::account_id();
			let accounts = revive_accounts();
			let of_kind = |kind: u8| -> Vec<AccountId> {
				accounts.iter().filter(|a| a.2 == kind).map(|a| a.1.clone()).collect()
			};
			let (contracts, delegated) = (of_kind(0), of_kind(2));
			let sum = |reason: HoldReason,
			           f: fn(HoldReason, &AccountId) -> Balance,
			           who: &[AccountId]|
			 -> Balance { who.iter().map(|w| f(reason, w)).sum() };
			let asset_exists =
				|| <Assets as fungibles::Inspect<AccountId>>::asset_exists(PGASAssetId::get());
			let pgas_issuance =
				|| <Assets as fungibles::Inspect<AccountId>>::total_issuance(PGASAssetId::get());

			println!("== CreatePGASAsset");
			println!("PGAS asset registered: {}", asset_exists());
			let created = CreatePGASAsset::on_runtime_upgrade();
			let created_post = CreatePGASAsset::post_upgrade(Vec::new());
			println!("weight {created:?}; post_upgrade: {created_post:?}");
			created_post.expect("CreatePGASAsset post_upgrade");

			let rows = by_holder(before::NativeDepositOf::iter());
			let code_infos: Vec<(H256, CodeInfoHead)> = CodeInfoOf::iter().collect();
			let issuance_before = Balances::total_issuance();
			let pgas_issuance_before = pgas_issuance();
			let code_native_before = native(code, &pallet_account);
			let code_pgas_before = pgas(code, &pallet_account);
			let holders: Vec<(HoldReason, AccountId)> =
				core::iter::once((code, pallet_account.clone()))
					.chain(contracts.iter().chain(&delegated).map(|who| (storage, who.clone())))
					.collect();
			let native_holds_before: Vec<Balance> =
				holders.iter().map(|(reason, who)| native(*reason, who)).collect();
			println!("== before the migrations");
			println!("PGAS asset registered: {}", asset_exists());
			println!(
				"pallet account: code native {code_native_before}, code PGAS {code_pgas_before}, \
				 rows {:?}; CodeInfoOf {} entries, deposits {}",
				rows.get(&pallet_account),
				code_infos.len(),
				code_infos.iter().map(|c| c.1.deposit).sum::<Balance>(),
			);
			println!(
				"accounts: {} contracts, {} plain EOAs, {} delegated EOAs",
				contracts.len(),
				of_kind(1).len(),
				delegated.len(),
			);
			println!(
				"contracts: native {} PGAS {}; {} with rows",
				sum(storage, native, &contracts),
				sum(storage, pgas, &contracts),
				contracts.iter().filter(|c| rows.contains_key(*c)).count(),
			);
			println!(
				"delegated EOAs: native {} PGAS {}; {} with a native hold, {} with rows",
				sum(storage, native, &delegated),
				sum(storage, pgas, &delegated),
				delegated.iter().filter(|d| native(storage, d) > 0).count(),
				delegated.iter().filter(|d| rows.contains_key(*d)).count(),
			);
			let max_rows = rows.iter().max_by_key(|r| r.1 .0);
			println!(
				"NativeDepositOf: {} rows over {} holders; most rows on one holder: {:?}",
				rows.values().map(|r| r.0).sum::<u32>(),
				rows.len(),
				max_rows.map(|r| r.1 .0),
			);
			let over =
				mismatches(storage, &contracts, &rows).into_iter().filter(|m| m.2 > m.1).count();
			println!("contracts whose rows already exceed their native hold: {over}");
			println!("DeletionQueue (legacy, new): {:?}", deletion_queue());

			let legacy = code_infos
				.iter()
				.find(|(_, info)| {
					info.refcount == 0 &&
						info.deposit > 0 && before::NativeDepositOf::get(&pallet_account, &info.owner) ==
						0
				})
				.map(|(hash, info)| (*hash, info.owner.clone(), info.deposit));

			run::<pallet_revive::migrations::v4::Migration<Runtime>>("v4")
				.expect("v4 post_upgrade");
			println!("DeletionQueue (legacy, new): {:?}", deletion_queue());
			run::<pallet_revive::migrations::v5::Migration<Runtime>>("v5")
				.expect("v5 post_upgrade");
			let issuance_before_v6 = (Balances::total_issuance(), Balances::active_issuance());
			let refs = |c: &AccountId| (System::providers(c), System::consumers(c));
			let refs_before_v6: Vec<(u32, u32)> = contracts.iter().map(refs).collect();
			let without_consumer = refs_before_v6.iter().filter(|r| r.1 == 0).count();
			run::<pallet_revive::migrations::v6::Migration<Runtime>>("v6")
				.expect("v6 post_upgrade");
			for (contract, (providers, consumers)) in contracts.iter().zip(&refs_before_v6) {
				assert_eq!(
					refs(contract),
					(providers + 1, (*consumers).max(1)),
					"v6 adds one provider, and a consumer where there was none, to {contract:?}",
				);
			}
			println!(
				"v6: contract accounts with two providers {} of {}; {without_consumer} took a \
				 consumer, {} have one now; (total, active) issuance {issuance_before_v6:?} -> {:?}",
				contracts.iter().filter(|c| System::providers(c) >= 2).count(),
				contracts.len(),
				contracts.iter().filter(|c| System::consumers(c) >= 1).count(),
				(Balances::total_issuance(), Balances::active_issuance()),
			);
			let post = run::<native_to_pgas::Migration<Runtime>>("native_to_pgas");

			let rows_after = by_holder(NativeDepositOf::iter());
			let swaps = holders
				.iter()
				.zip(&native_holds_before)
				.filter(|((reason, who), before)| native(*reason, who) < **before)
				.count();
			println!("== after native_to_pgas");
			println!("native deposits swapped to PGAS: {swaps} of {} holders", holders.len());
			println!(
				"native issuance {issuance_before} -> {} (burned {}); PGAS issuance {} -> {} \
				 (minted {})",
				Balances::total_issuance(),
				issuance_before - Balances::total_issuance(),
				pgas_issuance_before,
				pgas_issuance(),
				pgas_issuance() - pgas_issuance_before,
			);
			println!(
				"pallet account: code native {code_native_before} -> {}, code PGAS \
				 {code_pgas_before} -> {}, rows {:?} -> {:?}",
				native(code, &pallet_account),
				pgas(code, &pallet_account),
				rows.get(&pallet_account),
				rows_after.get(&pallet_account),
			);
			println!(
				"contracts: native {} PGAS {}; native hold != rows on {}",
				sum(storage, native, &contracts),
				sum(storage, pgas, &contracts),
				mismatches(storage, &contracts, &rows_after).len(),
			);
			let stranded = mismatches(storage, &delegated, &rows_after);
			println!(
				"delegated EOAs: native {} PGAS {}; native hold != rows on {} (unrecorded native {})",
				sum(storage, native, &delegated),
				sum(storage, pgas, &delegated),
				stranded.len(),
				stranded.iter().map(|m| m.1.saturating_sub(m.2)).sum::<Balance>(),
			);
			let try_state =
				<Revive as TryState<_>>::try_state(System::block_number(), TryStateSelect::All);
			println!("== try_state of Revive: {try_state:?}");
			let legacy_row = legacy
				.as_ref()
				.map_or(0, |(_, owner, _)| NativeDepositOf::get(&pallet_account, owner));

			let Some((hash, owner, deposit)) = legacy else {
				println!("no unused code without a native row to remove");
				post.expect("native_to_pgas post_upgrade");
				try_state.expect("try_state");
				return;
			};
			let pgas_free =
				|| <Assets as fungibles::Inspect<AccountId>>::balance(PGASAssetId::get(), &owner);
			let (native_before, pgas_before) = (Balances::balance(&owner), pgas_free());
			let removed = Revive::remove_code(RuntimeOrigin::signed(owner.clone()), hash);
			let refunded = (Balances::balance(&owner) - native_before, pgas_free() - pgas_before);
			println!(
				"remove_code {hash:?} (deposit {deposit}, owner's row after native_to_pgas \
				 {legacy_row}): {removed:?}; owner refunded native {} PGAS {}",
				refunded.0, refunded.1,
			);
			post.expect("native_to_pgas post_upgrade");
			try_state.expect("try_state");
			assert_ok!(removed);
			let native_refund = deposit.min(legacy_row);
			assert_eq!(
				refunded,
				(native_refund, PGasRefundPercent::get().mul_floor(deposit - native_refund)),
				"the owner's row is refunded in native, the rest at `PGasRefundPercent` in PGAS",
			);
		});
	}

	/// Test claim_trapped_balance for all pool members using a state snapshot.
	///
	/// The test iterates through all pool members, computes trapped amounts, and calls
	/// `do_claim_trapped_balance` for those with trapped funds. Only successful claims are printed.
	///
	/// Run with:
	/// ```bash
	/// SNAP=<PATH_TO_SNAP> cargo test -r -p asset-hub-westend-runtime np_claim_trapped_balance \
	/// -- --ignored --nocapture
	/// ```
	///
	/// Note: If you want to test this with PAH snapshot, ensure (locally, DO NOT COMMIT)
	/// 1) WAH staking pallet indices align with PAH
	/// 2) WAH ED is same as PAH (decrease it by 10x in `../../../constants/src/westend.rs`)
	/// 3) Staking Bonding Duration is 28 eras.
	#[tokio::test]
	#[ignore]
	async fn np_claim_trapped_balance() {
		use pallet_nomination_pools::{Pallet as NominationPools, PoolMembers};
		use remote_externalities::{Builder, Mode, OfflineConfig, SnapshotConfig};

		let snap_path =
			std::env::var("SNAP").expect("SNAP env var not set. Please provide snapshot path.");

		println!("Loading snapshot from: {}", snap_path);

		let mut ext = Builder::<Block>::new()
			.mode(Mode::Offline(OfflineConfig { state_snapshot: SnapshotConfig::new(snap_path) }))
			.build()
			.await
			.expect("Failed to load snapshot");

		ext.execute_with(|| {
			use pallet_nomination_pools::adapter::{Member, StakeStrategy};

			const DOT_DECIMALS: u128 = 10_000_000_000; // 10 decimals for DOT

			println!("\nChecking trapped balance for all pool members...\n");

			let mut total_members = 0u32;
			let mut success_count = 0u32;
			let mut total_claimed = 0u128;

			println!("member,pool_id,trapped_dot");

			for (member_account, member_data) in PoolMembers::<Runtime>::iter() {
				total_members += 1;

				// Compute trapped amount before calling the helper
				let expected = member_data.total_balance();
				let actual = <Runtime as pallet_nomination_pools::Config>::StakeAdapter
					::member_delegation_balance(Member::from(
						member_account.clone(),
					))
					.unwrap_or_default();
				let trapped = actual.saturating_sub(expected);

				// Ignore dust amounts (< 1 DOT) — only claim meaningful trapped balances.
				if trapped >= DOT_DECIMALS {
					assert_ok!(NominationPools::<Runtime>::do_claim_trapped_balance(
						&member_account
					));

					success_count += 1;
					total_claimed += trapped;
					let whole = trapped / DOT_DECIMALS;
					let fraction = (trapped % DOT_DECIMALS) / (DOT_DECIMALS / 100);
					println!(
						"{:?},{},{}.{:02}",
						member_account, member_data.pool_id, whole, fraction
					);
				}
			}

			let total_whole = total_claimed / DOT_DECIMALS;
			let total_fraction = (total_claimed % DOT_DECIMALS) / (DOT_DECIMALS / 100);

			println!("\n--- Summary ---");
			println!("Total members: {}", total_members);
			println!("Successful claims: {}", success_count);
			println!("Total claimed: {}.{:02} DOT", total_whole, total_fraction);
		});
	}
}

#[test]
fn ah_treasury_creates_asset_reward_pool() {
	use frame_support::traits::schedule::DispatchTime;

	ExtBuilder::<Runtime>::default().build().execute_with(|| {
		let treasury_account: AccountId =
			asset_hub_westend_runtime::governance::TreasuryAccount::get();

		// Fund the treasury account so it exists and can hold the pool-creation deposit.
		assert_ok!(Balances::mint_into(&treasury_account, 100 * UNITS));

		let native = WestendLocation::get();
		let reward_rate_per_block = 1_000_000_000;

		assert_ok!(AssetRewards::create_pool(
			RuntimeOrigin::signed(treasury_account.clone()),
			Box::new(native.clone()),
			Box::new(native),
			reward_rate_per_block,
			DispatchTime::After(1_000_000),
			None,
		));

		assert_eq!(pallet_asset_rewards::Pools::<Runtime>::iter().count(), 1);
	});
}

mod dap {
	use super::*;
	use xcm_executor::traits::{FeeManager, FeeReason};

	#[test]
	fn tx_fees_go_to_dap_buffer() {
		let alice = AccountId::from(Sr25519Keyring::Alice);
		let buffer = <pallet_dap::Pallet<Runtime> as sp_staking::budget::BudgetRecipient<
			AccountId,
		>>::pot_account();
		let staging = pallet_dap::Pallet::<Runtime>::staging_account();
		let ed = ExistentialDeposit::get();

		ExtBuilder::<Runtime>::default()
			.with_collators(vec![alice.clone()])
			.with_session_keys(collator_session_keys().session_keys())
			.with_balances(vec![
				(alice.clone(), 100 * ed),
				(buffer.clone(), ed),
				(staging.clone(), ed),
			])
			.with_para_id(ASSET_HUB_ID.into())
			.build()
			.execute_with(|| {
				let alice_before = <Balances as Inspect<AccountId>>::balance(&alice);
				let buffer_before = <Balances as Inspect<AccountId>>::balance(&buffer);
				let staging_before = <Balances as Inspect<AccountId>>::balance(&staging);
				let issuance_before = <Balances as Inspect<AccountId>>::total_issuance();

				let call = RuntimeCall::System(frame_system::Call::remark { remark: vec![] });
				let xt = construct_extrinsic(Sr25519Keyring::Alice, call);
				assert_ok!(Executive::apply_extrinsic(xt).unwrap());

				let alice_after = <Balances as Inspect<AccountId>>::balance(&alice);
				let fee_paid = alice_before - alice_after;
				assert!(fee_paid > 0, "a fee should have been paid");

				// Fees land in staging first, not directly in the buffer.
				assert_eq!(
					<Balances as Inspect<AccountId>>::balance(&staging),
					staging_before + fee_paid
				);
				assert_eq!(<Balances as Inspect<AccountId>>::balance(&buffer), buffer_before);

				// on_idle drains staging into buffer and deactivates.
				pallet_dap::Pallet::<Runtime>::on_idle(1, Weight::MAX);

				assert_eq!(<Balances as Inspect<AccountId>>::balance(&staging), staging_before);
				assert_eq!(
					<Balances as Inspect<AccountId>>::balance(&buffer),
					buffer_before + fee_paid
				);
				assert_eq!(<Balances as Inspect<AccountId>>::total_issuance(), issuance_before);
			});
	}

	#[test]
	fn xcm_fees_go_to_dap_buffer() {
		let alice = AccountId::from(ALICE);
		let buffer = pallet_dap::Pallet::<Runtime>::buffer_account();
		let staging = pallet_dap::Pallet::<Runtime>::staging_account();
		let ed = ExistentialDeposit::get();
		let fee = 10 * ed;

		ExtBuilder::<Runtime>::default()
			.with_collators(vec![alice.clone()])
			.with_session_keys(collator_session_keys().session_keys())
			.with_balances(vec![
				(alice.clone(), 100 * ed),
				(buffer.clone(), ed),
				(staging.clone(), ed),
			])
			.build()
			.execute_with(|| {
				let buffer_before = <Balances as Inspect<AccountId>>::balance(&buffer);
				let staging_before = <Balances as Inspect<AccountId>>::balance(&staging);
				let inactive_before = Balances::inactive_issuance();

				// GIVEN an XCM fee withdrawn from Alice.
				let alice_location: Location =
					Junction::AccountId32 { network: None, id: alice.into() }.into();
				let fee_holding =
					<XcmConfig as xcm_executor::Config>::AssetTransactor::withdraw_asset(
						&(WestendLocation::get(), fee).into(),
						&alice_location,
						None,
					)
					.expect("Alice holds enough to pay the fee");

				// WHEN the XCM fee manager handles the fee.
				<XcmConfig as xcm_executor::Config>::FeeManager::handle_fee(
					fee_holding,
					None,
					FeeReason::ChargeFees,
				);

				// THEN the fee lands in staging and stays active.
				assert_eq!(
					<Balances as Inspect<AccountId>>::balance(&staging),
					staging_before + fee
				);
				assert_eq!(<Balances as Inspect<AccountId>>::balance(&buffer), buffer_before);
				assert_eq!(Balances::inactive_issuance(), inactive_before);

				// WHEN `on_idle` drains staging.
				pallet_dap::Pallet::<Runtime>::on_idle(1, Weight::MAX);

				// THEN the fee moves to the buffer and becomes inactive issuance.
				assert_eq!(<Balances as Inspect<AccountId>>::balance(&staging), staging_before);
				assert_eq!(<Balances as Inspect<AccountId>>::balance(&buffer), buffer_before + fee);
				assert_eq!(Balances::inactive_issuance(), inactive_before + fee);
			});
	}

	#[test]
	fn dust_removal_goes_to_dap_buffer() {
		let alice = AccountId::from(ALICE);
		let bob = AccountId::from(BOB);
		let buffer = <pallet_dap::Pallet<Runtime> as sp_staking::budget::BudgetRecipient<
			AccountId,
		>>::pot_account();
		let staging = pallet_dap::Pallet::<Runtime>::staging_account();
		let ed = ExistentialDeposit::get();
		let dust = ed / 2;

		ExtBuilder::<Runtime>::default()
			.with_collators(vec![AccountId::from(ALICE)])
			.with_session_keys(collator_session_keys().session_keys())
			.build()
			.execute_with(|| {
				assert_ok!(<Balances as Mutate<AccountId>>::mint_into(&bob, ed + dust));
				assert_ok!(<Balances as Mutate<AccountId>>::mint_into(&alice, 100 * ed));
				assert_ok!(<Balances as Mutate<AccountId>>::mint_into(&buffer, ed));
				// Pre-fund staging so dust (< ED) can be deposited without creating a new account.
				assert_ok!(<Balances as Mutate<AccountId>>::mint_into(&staging, ed));

				let buffer_before = <Balances as Inspect<AccountId>>::balance(&buffer);
				let staging_before = <Balances as Inspect<AccountId>>::balance(&staging);
				let issuance_before = <Balances as Inspect<AccountId>>::total_issuance();

				// Transfer ED away from bob, leaving dust < ED → account reaped.
				assert_ok!(Balances::transfer_allow_death(
					RuntimeOrigin::signed(bob.clone()),
					alice.clone().into(),
					ed,
				));

				// Dust lands in staging first (two-phase deactivation).
				assert_eq!(
					<Balances as Inspect<AccountId>>::balance(&staging),
					staging_before + dust
				);
				assert_eq!(<Balances as Inspect<AccountId>>::balance(&buffer), buffer_before);
				assert_eq!(<Balances as Inspect<AccountId>>::balance(&bob), 0);

				// After on_idle: staging drains into buffer and deactivates.
				pallet_dap::Pallet::<Runtime>::on_idle(1, Weight::MAX);
				assert_eq!(<Balances as Inspect<AccountId>>::balance(&staging), staging_before);
				assert_eq!(
					<Balances as Inspect<AccountId>>::balance(&buffer),
					buffer_before + dust
				);
				assert_eq!(<Balances as Inspect<AccountId>>::total_issuance(), issuance_before);
			});
	}
}

// Exercises the real `ChargePGAS` extension pipeline via `Executive::apply_extrinsic`. The runtime
// overrides `CallFilter` to `Everything` under `runtime-benchmarks`, so these tests only make sense
// without that feature.
#[cfg(not(feature = "runtime-benchmarks"))]
mod pgas_allowance {
	use super::*;
	use asset_hub_westend_runtime::PGASAssetId;
	use sp_core::H160;
	use sp_runtime::BuildStorage;

	const SENDER: Sr25519Keyring = Sr25519Keyring::Bob;

	fn revive_call() -> RuntimeCall {
		RuntimeCall::Revive(pallet_revive::Call::call {
			dest: H160::default(),
			value: 0,
			weight_limit: Weight::zero(),
			storage_deposit_limit: 0,
			data: vec![],
		})
	}

	fn setup_ext(funded_accounts: Vec<(AccountId, Balance)>) -> sp_io::TestExternalities {
		let mut t = frame_system::GenesisConfig::<Runtime>::default().build_storage().unwrap();
		pallet_balances::GenesisConfig::<Runtime> {
			balances: funded_accounts,
			..Default::default()
		}
		.assimilate_storage(&mut t)
		.unwrap();
		pallet_assets::GenesisConfig::<Runtime, pallet_assets::Instance1> {
			assets: vec![(PGASAssetId::get(), AccountId::from(ALICE), true, 1)],
			..Default::default()
		}
		.assimilate_storage(&mut t)
		.unwrap();
		let mut ext: sp_io::TestExternalities = t.into();
		ext.execute_with(|| {
			System::set_block_number(1);
			put_revive_storage_version();
		});
		ext
	}

	fn mint_pgas(to: &AccountId, amount: Balance) {
		assert_ok!(<Assets as FungiblesMutate<_>>::mint_into(PGASAssetId::get(), to, amount));
	}

	fn pgas_balance(who: &AccountId) -> Balance {
		<Assets as FungiblesInspect<_>>::balance(PGASAssetId::get(), who)
	}

	fn pgas_fee_paid_event(who: &AccountId) -> Option<Balance> {
		System::events().into_iter().find_map(|e| match e.event {
			RuntimeEvent::PgasAllowance(pallet_pgas_allowance::Event::PGASFeePaid {
				who: w,
				actual_fee,
			}) if &w == who => Some(actual_fee),
			_ => None,
		})
	}

	/// Caller holds PGAS and dispatches a Revive call: fee is charged in PGAS and native is
	/// untouched.
	#[test]
	fn pgas_pays_for_revive_call() {
		let sender = SENDER.to_account_id();
		let initial_native = 10 * UNITS;
		let initial_pgas = 100 * UNITS;
		setup_ext(vec![(sender.clone(), initial_native)]).execute_with(|| {
			mint_pgas(&sender, initial_pgas);

			let native_before = <Balances as Inspect<_>>::balance(&sender);
			let pgas_before = pgas_balance(&sender);

			let xt = construct_extrinsic(SENDER, revive_call());
			assert_ok!(Executive::apply_extrinsic(xt).unwrap());

			let native_after = <Balances as Inspect<_>>::balance(&sender);
			let pgas_after = pgas_balance(&sender);

			assert_eq!(native_before, native_after, "native untouched on PGAS path");
			let fee = pgas_before.checked_sub(pgas_after).expect("PGAS charged");
			assert!(fee > 0);
			assert_eq!(pgas_fee_paid_event(&sender), Some(fee));
		});
	}

	/// Caller holds no PGAS: the extension falls through to the inner tx-payment and native is
	/// charged; no `PGASFeePaid` event is emitted.
	#[test]
	fn falls_back_to_native_when_caller_has_no_pgas() {
		let sender = SENDER.to_account_id();
		let initial_native = 10 * UNITS;
		setup_ext(vec![(sender.clone(), initial_native)]).execute_with(|| {
			let native_before = <Balances as Inspect<_>>::balance(&sender);

			let xt = construct_extrinsic(SENDER, revive_call());
			assert_ok!(Executive::apply_extrinsic(xt).unwrap());

			let native_after = <Balances as Inspect<_>>::balance(&sender);
			assert!(native_after < native_before, "native should have been charged");
			assert_eq!(pgas_balance(&sender), 0);
			assert_eq!(pgas_fee_paid_event(&sender), None);
		});
	}

	/// Caller holds PGAS but dispatches a non-Revive call: the filter misses, PGAS is not
	/// touched, and native pays the fee.
	#[test]
	fn filter_miss_uses_native_even_with_pgas() {
		let sender = SENDER.to_account_id();
		let initial_native = 10 * UNITS;
		let initial_pgas = 100 * UNITS;
		setup_ext(vec![(sender.clone(), initial_native)]).execute_with(|| {
			mint_pgas(&sender, initial_pgas);

			let pgas_before = pgas_balance(&sender);
			let native_before = <Balances as Inspect<_>>::balance(&sender);

			let call = RuntimeCall::System(frame_system::Call::remark { remark: vec![] });
			let xt = construct_extrinsic(SENDER, call);
			assert_ok!(Executive::apply_extrinsic(xt).unwrap());

			assert_eq!(pgas_balance(&sender), pgas_before, "PGAS untouched on filter miss");
			let native_after = <Balances as Inspect<_>>::balance(&sender);
			assert!(native_after < native_before, "native charged");
			assert_eq!(pgas_fee_paid_event(&sender), None);
		});
	}
}

/// `CreatePGASAsset` creates the PGAS asset as the genesis preset does, and leaves an existing
/// asset unchanged.
mod pgas_asset_migration {
	use super::*;
	use asset_hub_westend_runtime::{
		CreatePGASAsset, PGASAssetId, PGASAssetIsSufficient, PGASAssetMinBalance, PGASAssetOwner,
	};
	use frame_support::{traits::OnRuntimeUpgrade, StorageNoopGuard};
	use pallet_assets::{Asset, AssetDetails, AssetStatus, WeightInfo as _};
	use sp_runtime::BuildStorage;

	type PGASAsset = Asset<Runtime, TrustBackedAssetsInstance>;
	type AssetsWeights = <Runtime as pallet_assets::Config<TrustBackedAssetsInstance>>::WeightInfo;

	/// The genesis parameters of the PGAS asset: owner, sufficiency and minimum balance.
	type Genesis = (AccountId, bool, Balance);

	/// The genesis parameters the runtime's genesis preset uses.
	fn preset() -> Genesis {
		(PGASAssetOwner::get(), PGASAssetIsSufficient::get(), PGASAssetMinBalance::get())
	}

	/// Externalities with the PGAS asset created at genesis with `genesis`, or without it.
	fn ext_with_asset(genesis: Option<Genesis>) -> sp_io::TestExternalities {
		let mut storage =
			frame_system::GenesisConfig::<Runtime>::default().build_storage().unwrap();
		pallet_assets::GenesisConfig::<Runtime, TrustBackedAssetsInstance> {
			assets: genesis
				.into_iter()
				.map(|(owner, is_sufficient, min_balance)| {
					(PGASAssetId::get(), owner, is_sufficient, min_balance)
				})
				.collect(),
			..Default::default()
		}
		.assimilate_storage(&mut storage)
		.unwrap();
		storage.into()
	}

	fn read() -> Weight {
		<Runtime as frame_system::Config>::DbWeight::get().reads(1)
	}

	/// The details of the PGAS asset, which must exist.
	fn details() -> AssetDetails<Balance, AccountId, Balance> {
		PGASAsset::get(PGASAssetId::get()).expect("the PGAS asset exists")
	}

	/// Mints `amount` of the PGAS asset to `who`, signed by `issuer`.
	fn mint(issuer: &AccountId, who: &AccountId, amount: Balance) {
		assert_ok!(Assets::mint(
			RuntimeOrigin::signed(issuer.clone()),
			PGASAssetId::get().into(),
			who.clone().into(),
			amount,
		));
	}

	/// Without the asset, the migration creates it with the details the genesis preset gives it
	/// and returns the weight of the lookup and of `force_create`. A set `NextAssetId` below the
	/// PGAS id moves to the id after it.
	#[test]
	fn creates_the_missing_asset_as_genesis_does() {
		let at_genesis = ext_with_asset(Some(preset()))
			.execute_with(|| PGASAsset::get(PGASAssetId::get()))
			.expect("the genesis config creates the asset");
		assert_eq!(
			at_genesis,
			AssetDetails {
				owner: PGASAssetOwner::get(),
				issuer: PGASAssetOwner::get(),
				admin: PGASAssetOwner::get(),
				freezer: PGASAssetOwner::get(),
				supply: 0,
				deposit: 0,
				min_balance: 1,
				is_sufficient: true,
				accounts: 0,
				sufficients: 0,
				approvals: 0,
				status: AssetStatus::Live,
			},
		);

		ext_with_asset(None).execute_with(|| {
			assert_eq!(PGASAsset::get(PGASAssetId::get()), None);
			pallet_assets::NextAssetId::<Runtime, TrustBackedAssetsInstance>::put(1);

			let weight = CreatePGASAsset::on_runtime_upgrade();

			assert_eq!(PGASAsset::get(PGASAssetId::get()), Some(at_genesis));
			assert_eq!(weight, read() + AssetsWeights::force_create());
			assert_eq!(
				pallet_assets::NextAssetId::<Runtime, TrustBackedAssetsInstance>::get(),
				Some(80_716_584)
			);
			#[cfg(feature = "try-runtime")]
			assert_ok!(CreatePGASAsset::post_upgrade(Vec::new()));
		});
	}

	/// An asset an account created with the signed `create` call, with another minimum balance
	/// and a minted balance, is left unchanged: the migration writes nothing, emits no event,
	/// charges one read and logs the parameter that differs. Under `try-runtime`, `post_upgrade`
	/// rejects the asset.
	#[test]
	fn leaves_an_asset_created_by_an_account_unchanged() {
		ext_with_asset(None).execute_with(|| {
			System::set_block_number(1);
			let (creator, holder) = (AccountId::from(ALICE), AccountId::from(BOB));
			let minted: Balance = 1_000;
			assert_ok!(Balances::mint_into(&creator, 10 * UNITS));
			assert_ok!(Balances::mint_into(&holder, 10 * UNITS));
			assert_ok!(Assets::create(
				RuntimeOrigin::signed(creator.clone()),
				PGASAssetId::get().into(),
				creator.clone().into(),
				PGASAssetMinBalance::get() + 9,
			));
			mint(&creator, &holder, minted);
			let before = details();
			assert_eq!((before.owner.clone(), before.is_sufficient), (creator, false));
			assert_eq!((before.accounts, before.supply), (1, minted));
			let events = System::events().len();

			let logs = capture_test_logs!({
				let _guard = StorageNoopGuard::new();
				assert_eq!(CreatePGASAsset::on_runtime_upgrade(), read());
			});

			assert!(logs.contains("the PGAS asset exists with other parameters"));
			assert!(logs.contains("the PGAS asset has another owner"));
			assert_eq!(details(), before);
			assert_eq!(Assets::balance(PGASAssetId::get(), &holder), minted);
			assert_eq!(System::events().len(), events);
			#[cfg(feature = "try-runtime")]
			assert_eq!(
				CreatePGASAsset::post_upgrade(Vec::new()),
				Err("the PGAS asset has another owner".into()),
			);
		});
	}

	/// With the asset present as the genesis preset creates it, with an account and supply, the
	/// migration writes nothing, emits no event, logs nothing and charges one read. Under
	/// `try-runtime`, `post_upgrade` accepts the asset.
	#[test]
	fn leaves_the_asset_the_preset_creates_unchanged() {
		ext_with_asset(Some(preset())).execute_with(|| {
			System::set_block_number(1);
			let holder = AccountId::from(ALICE);
			let minted: Balance = 1_000;
			mint(&PGASAssetOwner::get(), &holder, minted);
			let before = details();
			assert_eq!((before.accounts, before.supply), (1, minted));
			let events = System::events().len();

			let logs = capture_test_logs!({
				let _guard = StorageNoopGuard::new();
				assert_eq!(CreatePGASAsset::on_runtime_upgrade(), read());
			});

			assert!(!logs.contains("PGAS asset"));
			assert_eq!(details(), before);
			assert_eq!(Assets::balance(PGASAssetId::get(), &holder), minted);
			assert_eq!(System::events().len(), events);
			#[cfg(feature = "try-runtime")]
			assert_ok!(CreatePGASAsset::post_upgrade(Vec::new()));
		});
	}

	/// `post_upgrade` rejects an existing asset whose owner, team, sufficiency or minimum
	/// balance differs from the genesis parameters, or that is frozen or being destroyed. The
	/// migration leaves each of them unchanged.
	#[cfg(feature = "try-runtime")]
	#[test]
	fn post_upgrade_rejects_other_parameters() {
		let check = |genesis: Genesis, setup: fn(), expected: &'static str| {
			ext_with_asset(Some(genesis)).execute_with(|| {
				setup();
				let before = details();
				assert_eq!(CreatePGASAsset::on_runtime_upgrade(), read());
				assert_eq!(details(), before);
				assert_eq!(CreatePGASAsset::post_upgrade(Vec::new()), Err(expected.into()));
			});
		};
		let (owner, is_sufficient, min_balance) = preset();
		check(
			(AccountId::from(ALICE), is_sufficient, min_balance),
			|| {},
			"the PGAS asset has another owner",
		);
		check(
			preset(),
			|| {
				let owner = PGASAssetOwner::get();
				assert_ok!(Assets::set_team(
					RuntimeOrigin::signed(owner.clone()),
					PGASAssetId::get().into(),
					owner.clone().into(),
					owner.into(),
					AccountId::from(ALICE).into(),
				));
			},
			"the PGAS asset has another issuer, admin or freezer",
		);
		check(
			(owner.clone(), !is_sufficient, min_balance),
			|| {},
			"the PGAS asset has another sufficiency",
		);
		check(
			(owner, is_sufficient, min_balance + 1),
			|| {},
			"the PGAS asset has another minimum balance",
		);
		check(
			preset(),
			|| {
				assert_ok!(Assets::freeze_asset(
					RuntimeOrigin::signed(PGASAssetOwner::get()),
					PGASAssetId::get().into(),
				));
			},
			"the PGAS asset is not live",
		);
		check(
			preset(),
			|| {
				assert_ok!(Assets::start_destroy(
					RuntimeOrigin::signed(PGASAssetOwner::get()),
					PGASAssetId::get().into(),
				));
			},
			"the PGAS asset is not live",
		);
	}
}

// Regression tests for the revive trace-replay proof-size reclaim fix: replaying a block via
// `trace_block`/`trace_tx` registers a proof recorder so the accumulated worst-case `proof_size` is
// reclaimed instead of tripping `ExhaustsResources` and dropping the tail's traces.
mod revive_trace_reclaim {
	use super::*;
	use frame_support::dispatch::DispatchClass;
	use frame_system::pallet_prelude::HeaderFor;
	use pallet_revive::{
		pallet_revive_types::runtime_api::{
			TraceBlockInputPayloadV1, TraceBlockVersionedInputPayload,
			TraceBlockVersionedOutputPayload, TraceTxInputPayloadV1, TraceTxVersionedInputPayload,
			TraceTxVersionedOutputPayload, TraceV1, TracerTypeV1,
		},
		runtime_decl_for_revive_api::ReviveApiV2,
	};
	use pallet_revive_fixtures::compile_module;
	use sp_core::H160;
	use sp_runtime::{traits::Header as _, BuildStorage};
	use sp_trie::{proof_size_extension::ProofSizeExt, ProofSizeProvider};

	const SENDER: Sr25519Keyring = Sr25519Keyring::Bob;
	// Enough reads that each call meters ~the per-call proof_size limit.
	const ROUNDS: u32 = 100_000;

	// Reports a constant size, so the per-extrinsic proof diff is zero: models a recorder being
	// present, letting reclaim refund the full over-charge.
	struct ConstantRecorder;
	impl ProofSizeProvider for ConstantRecorder {
		fn estimate_encoded_size(&self) -> usize {
			0
		}
	}

	fn setup_ext() -> sp_io::TestExternalities {
		let mut t = frame_system::GenesisConfig::<Runtime>::default().build_storage().unwrap();
		pallet_balances::GenesisConfig::<Runtime> {
			balances: vec![
				(SENDER.to_account_id(), 1_000_000_000 * UNITS),
				(pallet_revive::Pallet::<Runtime>::account_id(), 1_000_000 * UNITS),
			],
			..Default::default()
		}
		.assimilate_storage(&mut t)
		.unwrap();
		let mut ext: sp_io::TestExternalities = t.into();
		ext.execute_with(|| {
			System::set_block_number(1);
			put_revive_storage_version();
		});
		ext
	}

	fn signed_revive_call(addr: H160, nonce: u32, weight_limit: Weight) -> UncheckedExtrinsic {
		let call = RuntimeCall::Revive(pallet_revive::Call::call {
			dest: addr,
			value: 0,
			weight_limit,
			storage_deposit_limit: 0,
			data: ROUNDS.to_le_bytes().to_vec(),
		});
		construct_extrinsic_with_nonce(SENDER, call, nonce)
	}

	// Deploy the repeated-read contract, build a block of two calls, and replay it through `f`
	// (`trace_block` or `trace_tx`), registering the proof recorder when `with_recorder`.
	fn with_block<R>(with_recorder: bool, f: impl FnOnce(Block) -> R) -> R {
		let code = compile_module("repeated_storage_read").unwrap().0;
		let mut ext = setup_ext();
		if with_recorder {
			ext.register_extension(ProofSizeExt::new(ConstantRecorder));
		}
		ext.execute_with(|| {
			let budget = <Runtime as frame_system::Config>::BlockWeights::get()
				.get(DispatchClass::Normal)
				.max_total
				.expect("normal class has a max_total; qed")
				.proof_size();
			// ~60% of the budget each, so the two calls only both fit when reclaim is in effect.
			let weight_limit = Weight::from_parts(500_000_000_000, budget * 3 / 5);

			let contract = bare_instantiate(&SENDER.to_account_id(), code)
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit: Weight::from_parts(500_000_000_000, 10 * 1024 * 1024),
					deposit_limit: Balance::MAX,
				})
				.build_and_unwrap_contract();

			// deploying bumped the sender's nonce
			let base = frame_system::Pallet::<Runtime>::account(&SENDER.to_account_id()).nonce;
			let extrinsics = vec![
				signed_revive_call(contract.addr, base, weight_limit),
				signed_revive_call(contract.addr, base + 1, weight_limit),
			];
			let header = <HeaderFor<Runtime>>::new(
				frame_system::Pallet::<Runtime>::block_number() + 1,
				Default::default(),
				Default::default(),
				Default::default(),
				Default::default(),
			);

			f(Block { header, extrinsics })
		})
	}

	fn tracer() -> TracerTypeV1 {
		TracerTypeV1::CallTracer(None)
	}

	fn trace_block(block: Block) -> usize {
		let input = TraceBlockVersionedInputPayload::V1(TraceBlockInputPayloadV1 {
			block,
			config: tracer(),
		});
		let TraceBlockVersionedOutputPayload::V1(output) = Runtime::trace_block_versioned(input)
		else {
			panic!("v1 input must produce v1 output");
		};
		output.traces.len()
	}

	fn trace_tx(block: Block, tx_index: u32) -> Option<TraceV1> {
		let input = TraceTxVersionedInputPayload::V1(TraceTxInputPayloadV1 {
			block,
			tx_index,
			config: tracer(),
		});
		let TraceTxVersionedOutputPayload::V1(output) = Runtime::trace_tx_versioned(input) else {
			panic!("v1 input must produce v1 output");
		};
		output.trace
	}

	#[test]
	fn trace_block_drops_tail_trace_without_proof_recorder() {
		let with_recorder = with_block(true, trace_block);
		let without = with_block(false, trace_block);
		assert_eq!(with_recorder, 2, "both calls traced with a recorder");
		assert!(without < with_recorder, "tail trace dropped without a recorder");
	}

	#[test]
	fn trace_tx_drops_tail_trace_without_proof_recorder() {
		let with_recorder = with_block(true, |b| trace_tx(b, 1));
		let without = with_block(false, |b| trace_tx(b, 1));
		assert!(with_recorder.is_some(), "tail tx traced with a recorder");
		assert!(without.is_none(), "tail tx trace dropped without a recorder");
	}
}

/// `trace_call` with the prestate tracer is refused like any revive dry run while a multi-block
/// migration runs and while the on-chain storage version of revive is below the in-code one,
/// instead of returning the state of the accounts it watches.
#[test]
fn prestate_trace_call_is_refused_until_revive_storage_is_migrated() {
	use frame_support::traits::{GetStorageVersion, StorageVersion};
	use pallet_migrations::{ActiveCursor, MigrationCursor};
	use pallet_revive::{
		pallet_revive_types::runtime_api::{
			GenericTransactionV1, TraceCallInputPayloadV1, TraceCallVersionedInputPayload,
			TracerTypeV1,
		},
		runtime_decl_for_revive_api::ReviveApiV2,
		EthTransactError,
	};

	ExtBuilder::<Runtime>::default().build().execute_with(|| {
		let trace_call = || {
			Runtime::trace_call_versioned(TraceCallVersionedInputPayload::V1(
				TraceCallInputPayloadV1 {
					tx: GenericTransactionV1 {
						from: Some(H160::repeat_byte(0x11)),
						to: Some(H160::repeat_byte(0x22)),
						..Default::default()
					},
					config: TracerTypeV1::PrestateTracer(None),
					state_overrides: None,
				},
			))
		};
		let assert_refused = |case: &str| match trace_call() {
			Err(EthTransactError::Message(message)) => {
				assert!(message.contains("MigrationsOngoing"), "{case}: {message}")
			},
			other => panic!("{case}: expected the trace to be refused, got {other:?}"),
		};
		let in_code = Revive::in_code_storage_version();
		in_code.put::<Revive>();
		assert_ok!(trace_call());

		pallet_migrations::Cursor::<Runtime>::put(MigrationCursor::Active(ActiveCursor {
			index: 0,
			inner_cursor: None,
			started_at: 0,
		}));
		assert_refused("migration cursor set");
		pallet_migrations::Cursor::<Runtime>::kill();

		StorageVersion::new(4).put::<Revive>();
		assert_refused("storage version behind");
		in_code.put::<Revive>();
		assert_ok!(trace_call());
	});
}

#[test]
fn relay_proof_request_includes_the_validator_collators_randomness_key() {
	use cumulus_primitives_core::{
		relay_chain::well_known_keys::ONE_EPOCH_AGO_RANDOMNESS,
		runtime_decl_for_key_to_include_in_relay_proof::KeyToIncludeInRelayProofV1,
		RelayStorageKey,
	};
	// GIVEN the runtime wires pallet-validator-collators, which reads the relay chain epoch
	// randomness from every relay chain state proof
	// WHEN a collator asks the runtime which relay chain keys to prove
	let keys = Runtime::keys_to_prove().keys;
	// THEN the randomness key is requested
	assert!(keys.contains(&RelayStorageKey::Top(ONE_EPOCH_AGO_RANDOMNESS.to_vec())));
}

// `fast-runtime` shortens the era, not the expected era duration.
#[cfg(not(feature = "fast-runtime"))]
#[test]
fn expected_era_duration_matches_the_staking_era() {
	use testnet_parachains_constants::westend::staking::EXPECTED_ERA_DURATION_MILLIS;
	// GIVEN the era length of Asset Hub's staking
	let era = staking::SessionsPerEra::get() as u64 *
		staking::RelaySessionDuration::get() as u64 *
		RELAY_CHAIN_SLOT_DURATION_MILLIS as u64;
	// WHEN system chains expect the end of an era after the arrival of its set
	// THEN they expect it after one era, so they report shortly before the rotation
	assert_eq!(
		EXPECTED_ERA_DURATION_MILLIS, era,
		"update `testnet_parachains_constants::westend::staking::EXPECTED_ERA_DURATION_MILLIS` \
		to the era length of {era} ms",
	);
}

#[test]
fn own_blocks_are_credited_to_staking_under_this_chain_id() {
	use asset_hub_westend_runtime::{ParachainInfo, StakingPointsConverter, ValidatorCollators};
	ExtBuilder::<Runtime>::default().build().execute_with(|| {
		let alice = AccountId::from(ALICE);
		let bob = AccountId::from(BOB);
		let own = ParachainInfo::parachain_id();
		// GIVEN era 1 is active with Alice exposed, this chain's blocks earn 5 points, and the
		// stored set of Alice and Bob
		pallet_staking_async::ActiveEra::<Runtime>::put(pallet_staking_async::ActiveEraInfo {
			index: 1,
			start: Some(0),
		});
		pallet_staking_async::session_rotation::Eras::<Runtime>::upsert_exposure(
			1,
			&alice,
			pallet_staking_async::Exposure { total: 1, own: 1, others: vec![] },
		);
		assert_ok!(StakingPointsConverter::set_points_per_service(
			RuntimeOrigin::root(),
			own,
			sp_staking::ServiceKind::Collation,
			5
		));
		assert_ok!(ValidatorCollators::receive_validator_set(1, [alice.clone(), bob.clone()]));
		// AND Alice is drawn and authored 3 blocks here, and Bob, not drawn, authored 1
		pallet_validator_collators::DrawnCollators::<Runtime>::put(
			pallet_validator_collators::EraCollators {
				era: 1,
				collators: vec![alice.clone()].try_into().unwrap(),
			},
		);
		for _ in 0..3 {
			<ValidatorCollators as pallet_authorship::EventHandler<_, _>>::note_author(
				alice.clone(),
			);
		}
		<ValidatorCollators as pallet_authorship::EventHandler<_, _>>::note_author(bob.clone());
		// WHEN the report block comes
		let period = pallet_validator_collators::ReportPeriod::<Runtime>::get();
		frame_system::Pallet::<Runtime>::reset_events();
		ValidatorCollators::on_poll(period, &mut frame_support::weights::WeightMeter::new());
		// THEN Alice's blocks reach staking as collation points of this chain, with no message
		// sent
		assert_eq!(
			pallet_staking_async::ErasRewardPoints::<Runtime>::get(1)
				.individual
				.into_iter()
				.collect::<Vec<_>>(),
			vec![(alice.clone(), 15)]
		);
		assert_eq!(
			pallet_staking_async::ErasRewardPointsByService::<Runtime>::get(
				1,
				sp_staking::ServiceKind::Collation
			)
			.individual
			.into_iter()
			.collect::<Vec<_>>(),
			vec![(alice, 15)]
		);
		let events = frame_system::Pallet::<Runtime>::events()
			.into_iter()
			.map(|r| r.event)
			.collect::<Vec<_>>();
		assert!(events.contains(&RuntimeEvent::StakingPointsConverter(
			pallet_staking_async_points_converter::Event::BlocksCredited { source: own, blocks: 3 }
		)));
		assert!(events.contains(&RuntimeEvent::Staking(
			pallet_staking_async::Event::ServicePointsCredited {
				service: sp_staking::ServiceKind::Collation,
				era: 1,
				credited: 1,
				dropped: 0
			}
		)));
	});
}

#[test]
fn only_listed_chains_report_blocks_and_only_as_themselves() {
	use asset_hub_westend_runtime::{staking::EnsureReportingSiblings, ValidatorCollatorChains};
	use cumulus_primitives_core::IsSystem;
	use frame_support::traits::EnsureOrigin;
	type EnsureReportingSibling = EnsureReportingSiblings<ValidatorCollatorChains>;
	use testnet_parachains_constants::westend::locations::{BulletinLocation, PeopleLocation};
	let sibling =
		|id: u32| RuntimeOrigin::from(cumulus_pallet_xcm::Origin::SiblingParachain(id.into()));
	// GIVEN a listed chain as a sibling parachain origin
	// WHEN it reports THEN it is accepted under its own id
	// AND it is a system chain, since only system chains execute its unpaid report message
	for id in ValidatorCollatorChains::get() {
		assert_eq!(EnsureReportingSibling::try_origin(sibling(id.into())).ok(), Some(id));
		assert!(id.is_system(), "{id:?} is not a system chain");
	}
	// GIVEN another sibling, the relay chain, People's or Bulletin's location as an XCM origin,
	// or their sovereign accounts through a `Transact` with another origin kind
	let account_of = |location| LocationToAccountId::convert_location(&location).unwrap();
	for origin in [
		sibling(2000),
		RuntimeOrigin::from(cumulus_pallet_xcm::Origin::Relay),
		RuntimeOrigin::from(pallet_xcm::Origin::Xcm(PeopleLocation::get())),
		RuntimeOrigin::from(pallet_xcm::Origin::Xcm(BulletinLocation::get())),
		RuntimeOrigin::signed(account_of(PeopleLocation::get())),
		RuntimeOrigin::signed(account_of(BulletinLocation::get())),
		RuntimeOrigin::root(),
	] {
		// WHEN it reports THEN it is rejected
		assert!(EnsureReportingSibling::try_origin(origin).is_err());
	}
}

/// The trap account migration of `pallet_xcm` funds the trap account and keeps the existing traps
/// claimable as legacy traps.
#[test]
fn pallet_xcm_trap_account_migration_works() {
	parachains_runtimes_test_utils::test_cases::pallet_xcm_trap_account_migration_works::<Runtime>(
		collator_session_keys(),
		1000,
	)
}

/// Non-sufficient foreign and trust-backed assets left in holding are held by the `pallet_xcm`
/// trap account, each through its own asset transactor, and their claimer gets them back in
/// parts or as a whole. Nothing is minted or burned on the way.
#[test]
fn trapped_foreign_and_trust_backed_assets_are_held_and_claimable() {
	ExtBuilder::<Runtime>::default().build().execute_with(|| {
		let alice = AccountId::from(ALICE);
		let trap_account = PolkadotXcm::trap_account().expect("the trap location converts");
		assert_ok!(Balances::mint_into(&alice, 100 * UNITS));
		assert_ok!(Balances::mint_into(&trap_account, ExistentialDeposit::get()));
		assert_ok!(PolkadotXcm::try_state_trap_account());

		let foreign_id = Location::new(1, [Parachain(1234), GeneralIndex(12345)]);
		assert_ok!(ForeignAssets::force_create(
			RuntimeHelper::root_origin(),
			foreign_id.clone(),
			alice.clone().into(),
			false,
			1
		));
		assert_ok!(ForeignAssets::mint(
			RuntimeHelper::origin_of(alice.clone()),
			foreign_id.clone(),
			alice.clone().into(),
			1_000
		));
		let local_id: AssetIdForTrustBackedAssets = 7;
		assert_ok!(Assets::force_create(
			RuntimeHelper::root_origin(),
			local_id.into(),
			alice.clone().into(),
			false,
			1
		));
		assert_ok!(Assets::mint(
			RuntimeHelper::origin_of(alice.clone()),
			local_id.into(),
			alice.clone().into(),
			1_000
		));
		let local_location = TrustBackedAssetsPalletLocation::get()
			.pushed_with_interior(GeneralIndex(local_id.into()))
			.expect("the location has room for a junction");
		let balances = |who: &AccountId| {
			(ForeignAssets::balance(foreign_id.clone(), who), Assets::balance(local_id, who))
		};
		let issuances = || {
			(ForeignAssets::total_issuance(foreign_id.clone()), Assets::total_issuance(local_id))
		};
		let recorded = || {
			let mut traps: Vec<(Location, u128)> = pallet_xcm::HeldAssetTraps::<Runtime>::iter()
				.map(|(_, id, amount)| {
					let AssetId(id) = id.try_into().expect("recorded in the current XCM version");
					(id, amount)
				})
				.collect();
			traps.sort();
			traps
		};
		let assets = |amount: u128| -> XcmAssets {
			vec![(foreign_id.clone(), amount).into(), (local_location.clone(), amount).into()]
				.into()
		};
		let sorted = |mut traps: Vec<(Location, u128)>| {
			traps.sort();
			traps
		};

		// Alice leaves 400 of each asset in holding.
		assert_ok!(PolkadotXcm::execute(
			RuntimeHelper::origin_of(alice.clone()),
			Box::new(VersionedXcm::from(Xcm(vec![WithdrawAsset(assets(400))]))),
			Weight::from_parts(500_000_000_000, 10 * 1024 * 1024),
		));
		assert_eq!(balances(&alice), (600, 600));
		assert_eq!(balances(&trap_account), (400, 400));
		assert_eq!(issuances(), (1_000, 1_000));
		assert_eq!(
			recorded(),
			sorted(vec![(foreign_id.clone(), 400), (local_location.clone(), 400)])
		);
		// The trap account holds each non-sufficient asset through a consumer reference.
		assert_eq!(System::consumers(&trap_account), 2);

		// She claims a part of each, then the rest.
		let beneficiary: Location = AccountId32 { network: None, id: ALICE }.into();
		assert_ok!(PolkadotXcm::claim_assets(
			RuntimeHelper::origin_of(alice.clone()),
			Box::new(assets(150).into()),
			Box::new(beneficiary.clone().into()),
		));
		assert_eq!(balances(&alice), (750, 750));
		assert_eq!(balances(&trap_account), (250, 250));
		assert_eq!(
			recorded(),
			sorted(vec![(foreign_id.clone(), 250), (local_location.clone(), 250)])
		);
		// No more than what is recorded.
		assert!(PolkadotXcm::claim_assets(
			RuntimeHelper::origin_of(alice.clone()),
			Box::new(assets(251).into()),
			Box::new(beneficiary.clone().into()),
		)
		.is_err());
		assert_ok!(PolkadotXcm::claim_assets(
			RuntimeHelper::origin_of(alice.clone()),
			Box::new(assets(250).into()),
			Box::new(beneficiary.into()),
		));
		assert_eq!(balances(&alice), (1_000, 1_000));
		assert_eq!(balances(&trap_account), (0, 0));
		assert_eq!(issuances(), (1_000, 1_000));
		assert!(recorded().is_empty());
		// The emptied asset accounts are gone, and their consumer references with them.
		assert_eq!(System::consumers(&trap_account), 0);
		assert_ok!(PolkadotXcm::try_state_trap_account());
	});
}

#[test]
fn bulletin_report_message_executes_unpaid_and_credits_points() {
	use asset_hub_westend_runtime::StakingPointsConverter;
	use testnet_parachains_constants::westend::locations::{BulletinLocation, BulletinParaId};
	ExtBuilder::<Runtime>::default().build().execute_with(|| {
		let alice = AccountId::from(ALICE);
		let report = || {
			RuntimeCall::StakingPointsConverter(
				pallet_staking_async_points_converter::Call::report_authored_blocks {
					blocks: vec![(alice.clone(), 3)],
				},
			)
		};
		// GIVEN era 1 is active with Alice exposed, and Bulletin's blocks earn 5 points
		pallet_staking_async::ActiveEra::<Runtime>::put(pallet_staking_async::ActiveEraInfo {
			index: 1,
			start: Some(0),
		});
		pallet_staking_async::session_rotation::Eras::<Runtime>::upsert_exposure(
			1,
			&alice,
			pallet_staking_async::Exposure { total: 1, own: 1, others: vec![] },
		);
		assert_ok!(StakingPointsConverter::set_points_per_service(
			RuntimeOrigin::root(),
			BulletinParaId::get(),
			sp_staking::ServiceKind::Collation,
			5
		));

		// WHEN another non-system sibling, or an account on Bulletin, sends the message Bulletin
		// sends to report its blocks
		// THEN the barrier rejects it, since only system chains may execute without paying
		for origin in [
			Location::new(1, Parachain(2000)),
			Location::new(
				1,
				[Parachain(BulletinParaId::get().into()), AccountId32 { network: None, id: ALICE }],
			),
		] {
			assert_eq!(
				RuntimeHelper::execute_as_origin((origin, OriginKind::Native), report(), None)
					.ensure_complete()
					.map_err(|error| error.error),
				Err(XcmError::Barrier)
			);
		}

		// WHEN Bulletin sends it, an unpaid `Transact` with its native origin
		// THEN it executes and Alice's blocks are credited as Bulletin's collation points
		assert_ok!(RuntimeHelper::execute_as_origin(
			(BulletinLocation::get(), OriginKind::Native),
			report(),
			None,
		)
		.ensure_complete());
		assert_eq!(
			pallet_staking_async::ErasRewardPointsByService::<Runtime>::get(
				1,
				sp_staking::ServiceKind::Collation
			)
			.individual
			.into_iter()
			.collect::<Vec<_>>(),
			vec![(alice, 15)]
		);
	});
}

#[test]
fn wnd_teleports_with_bulletin_as_a_system_chain() {
	use cumulus_primitives_core::IsSystem;
	use testnet_parachains_constants::westend::locations::{BulletinLocation, BulletinParaId};
	use xcm_executor::traits::{TransferType, XcmAssetTransfers};
	type IsTeleporter = <XcmConfig as xcm_executor::Config>::IsTeleporter;
	type Executor = xcm_executor::XcmExecutor<XcmConfig>;
	ExtBuilder::<Runtime>::default().build().execute_with(|| {
		let wnd = Asset { id: AssetId(WestendLocation::get()), fun: Fungible(UNITS) };
		// GIVEN Bulletin is a system chain, so the generic system rules apply to it
		assert!(BulletinParaId::get().is_system());
		// GIVEN WND from Bulletin Chain
		// WHEN Asset Hub checks it as a teleport THEN it is trusted
		assert!(IsTeleporter::contains(&wnd, &BulletinLocation::get()));
		// GIVEN WND sent to Bulletin Chain
		// WHEN `pallet-xcm` picks the transfer type THEN it is a teleport
		assert_eq!(
			Executor::determine_for(&wnd, &BulletinLocation::get()),
			Ok(TransferType::Teleport)
		);

		// GIVEN WND from another non-system sibling, from Bulletin's former id 2487 or from an
		// account on Bulletin, or another asset from Bulletin
		let bulletin_account = BulletinLocation::get()
			.appended_with(AccountId32 { network: None, id: ALICE })
			.expect("a sibling location has room for one more junction");
		let other_asset = Asset { id: AssetId(BulletinLocation::get()), fun: Fungible(UNITS) };
		for (asset, origin) in [
			(&wnd, Location::new(1, Parachain(2000))),
			(&wnd, Location::new(1, Parachain(2487))),
			(&wnd, bulletin_account),
			(&other_asset, BulletinLocation::get()),
		] {
			// WHEN Asset Hub checks it as a teleport THEN it is not trusted
			assert!(!IsTeleporter::contains(asset, &origin));
		}
	});
}
