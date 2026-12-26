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

//! # Asset Hub Westend Runtime genesis config presets

use crate::{
	xcm_config::{bridging::to_rococo::RococoNetwork, UniversalLocation},
	*,
};
use alloc::{vec, vec::Vec};
use cumulus_primitives_core::ParaId;
use frame_support::build_struct_json_patch;
use hex_literal::hex;
use parachains_common::{AccountId, AuraId};
use sp_core::crypto::UncheckedInto;
use sp_genesis_builder::PresetId;
use sp_keyring::Sr25519Keyring;
use sp_staking::ServiceKind;
use testnet_parachains_constants::westend::{
	currency::UNITS as WND, xcm_version::SAFE_XCM_VERSION,
};
use xcm::latest::prelude::*;
use xcm_builder::GlobalConsensusConvertsFor;
use xcm_executor::traits::ConvertLocation;

const ASSET_HUB_WESTEND_ED: Balance = ExistentialDeposit::get();

fn asset_hub_westend_genesis(
	invulnerables: Vec<(AccountId, AuraId, AuthorityDiscoveryId)>,
	endowed_accounts: Vec<AccountId>,
	endowment: Balance,
	dev_stakers: Option<(u32, u32)>,
	id: ParaId,
	foreign_assets: Vec<(Location, AccountId, Balance)>,
	foreign_assets_endowed_accounts: Vec<(Location, AccountId, Balance)>,
	points_per_service: Vec<(ParaId, ServiceKind, u32)>,
) -> serde_json::Value {
	let mut balances: Vec<_> = endowed_accounts.iter().cloned().map(|k| (k, endowment)).collect();
	// The DAP buffer receives slashes and is the signed-phase reward pot. Payouts transfer with
	// `Preservation::Preserve`, so it needs spendable balance above ED, sized in rounds of
	// `RewardBase` rather than tracking whatever endowment a preset picked.
	balances
		.push((Dap::buffer_account(), ASSET_HUB_WESTEND_ED + staking::RewardBase::get() * 1_000));
	// Deposits below ED into a missing account fail, so staging starts with ED.
	balances.push((Dap::staging_account(), ASSET_HUB_WESTEND_ED));
	// The XCM trap account holds the existential deposit so that trapped amounts of any size
	// can be received and claimed, see `pallet_xcm::Config::TrapAccountLocation`.
	balances.push((
		PolkadotXcm::trap_account().expect("the trap location converts to an account; qed"),
		ASSET_HUB_WESTEND_ED,
	));

	build_struct_json_patch!(RuntimeGenesisConfig {
		balances: BalancesConfig { balances },
		parachain_info: ParachainInfoConfig { parachain_id: id },
		collator_selection: CollatorSelectionConfig {
			invulnerables: invulnerables.iter().cloned().map(|(acc, _, _)| acc).collect(),
			candidacy_bond: ASSET_HUB_WESTEND_ED * 16,
		},
		session: SessionConfig {
			keys: invulnerables
				.into_iter()
				.map(|(acc, aura, authority_discovery)| {
					(acc.clone(), acc, SessionKeys { aura, authority_discovery })
				})
				.collect(),
		},
		polkadot_xcm: PolkadotXcmConfig { safe_xcm_version: Some(SAFE_XCM_VERSION) },
		staking_points_converter: StakingPointsConverterConfig { points_per_service },
		staking: StakingConfig {
			stakers: vec![
				(
					Sr25519Keyring::AliceStash.to_account_id(),
					1000 * ASSET_HUB_WESTEND_ED,
					pallet_staking_async::StakerStatus::Validator,
				),
				(
					Sr25519Keyring::BobStash.to_account_id(),
					1000 * ASSET_HUB_WESTEND_ED,
					pallet_staking_async::StakerStatus::Validator,
				),
			],
			dev_stakers,
			..Default::default()
		},
		foreign_assets: ForeignAssetsConfig {
			assets: foreign_assets
				.into_iter()
				.map(|asset| (asset.0.try_into().unwrap(), asset.1, false, asset.2))
				.collect(),
			accounts: foreign_assets_endowed_accounts
				.into_iter()
				.map(|asset| (asset.0.try_into().unwrap(), asset.1, asset.2))
				.collect(),
			..Default::default()
		},
		assets: AssetsConfig {
			assets: vec![(
				PGASAssetId::get(),
				PGASAssetOwner::get(),
				PGASAssetIsSufficient::get(),
				PGASAssetMinBalance::get(),
			)],
			..Default::default()
		},
	})
}

/// Encapsulates names of predefined presets.
mod preset_names {
	pub const PRESET_GENESIS: &str = "genesis";
}

/// Provides the JSON representation of predefined genesis config for given `id`.
pub fn get_preset(id: &PresetId) -> Option<Vec<u8>> {
	use preset_names::*;
	let dev_stakers = Some((1000, 25_000));
	let patch = match id.as_ref() {
		PRESET_GENESIS => asset_hub_westend_genesis(
			// initial collators.
			vec![
				(
					hex!("9cfd429fa002114f33c1d3e211501d62830c9868228eb3b4b8ae15a83de04325").into(),
					hex!("9cfd429fa002114f33c1d3e211501d62830c9868228eb3b4b8ae15a83de04325")
						.unchecked_into(),
					hex!("9cfd429fa002114f33c1d3e211501d62830c9868228eb3b4b8ae15a83de04325")
						.unchecked_into(),
				),
				(
					hex!("12a03fb4e7bda6c9a07ec0a11d03c24746943e054ff0bb04938970104c783876").into(),
					hex!("12a03fb4e7bda6c9a07ec0a11d03c24746943e054ff0bb04938970104c783876")
						.unchecked_into(),
					hex!("12a03fb4e7bda6c9a07ec0a11d03c24746943e054ff0bb04938970104c783876")
						.unchecked_into(),
				),
				(
					hex!("1256436307dfde969324e95b8c62cb9101f520a39435e6af0f7ac07b34e1931f").into(),
					hex!("1256436307dfde969324e95b8c62cb9101f520a39435e6af0f7ac07b34e1931f")
						.unchecked_into(),
					hex!("1256436307dfde969324e95b8c62cb9101f520a39435e6af0f7ac07b34e1931f")
						.unchecked_into(),
				),
				(
					hex!("98102b7bca3f070f9aa19f58feed2c0a4e107d203396028ec17a47e1ed80e322").into(),
					hex!("98102b7bca3f070f9aa19f58feed2c0a4e107d203396028ec17a47e1ed80e322")
						.unchecked_into(),
					hex!("98102b7bca3f070f9aa19f58feed2c0a4e107d203396028ec17a47e1ed80e322")
						.unchecked_into(),
				),
			],
			Vec::new(),
			ASSET_HUB_WESTEND_ED * 4096,
			None,
			1000.into(),
			vec![],
			vec![],
			vec![],
		),
		sp_genesis_builder::LOCAL_TESTNET_RUNTIME_PRESET => {
			let id: ParaId = 1000.into();
			asset_hub_westend_genesis(
				// initial collators.
				vec![
					(
						Sr25519Keyring::Alice.to_account_id(),
						Sr25519Keyring::Alice.public().into(),
						Sr25519Keyring::Alice.public().into(),
					),
					(
						Sr25519Keyring::Bob.to_account_id(),
						Sr25519Keyring::Bob.public().into(),
						Sr25519Keyring::Bob.public().into(),
					),
				],
				Sr25519Keyring::well_known().map(|k| k.to_account_id()).collect(),
				WND * 1_000_000,
				dev_stakers,
				id,
				vec![
			// bridged ROC
			(
				Location::new(2, [GlobalConsensus(RococoNetwork::get())]),
				GlobalConsensusConvertsFor::<UniversalLocation, AccountId>::convert_location(
					&Location { parents: 2, interior: [GlobalConsensus(RococoNetwork::get())].into() },
				)
				.unwrap(),
				10_000_000,
			),
			],
				vec![
					// bridged ROC to Bob
					(
						Location::new(2, [GlobalConsensus(RococoNetwork::get())]),
						Sr25519Keyring::Bob.to_account_id(),
						10_000_000 * 4096 * 4096,
					),
				],
				// Era points per block authored on each chain that reports its blocks.
				core::iter::once(id)
					.chain(ValidatorCollatorChains::get())
					.map(|id| (id, ServiceKind::Collation, 20))
					.collect(),
			)
		},
		sp_genesis_builder::DEV_RUNTIME_PRESET => asset_hub_westend_genesis(
			// initial collators.
			vec![(
				Sr25519Keyring::Alice.to_account_id(),
				Sr25519Keyring::Alice.public().into(),
				Sr25519Keyring::Alice.public().into(),
			)],
			vec![
				Sr25519Keyring::Alice.to_account_id(),
				Sr25519Keyring::Bob.to_account_id(),
				Sr25519Keyring::AliceStash.to_account_id(),
				Sr25519Keyring::BobStash.to_account_id(),
			],
			WND * 1_000_000,
			dev_stakers,
			1000.into(),
			vec![],
			vec![],
			vec![],
		),
		_ => return None,
	};

	Some(
		serde_json::to_string(&patch)
			.expect("serialization to json is expected to work. qed.")
			.into_bytes(),
	)
}

/// List of supported presets.
pub fn preset_names() -> Vec<PresetId> {
	use preset_names::*;
	vec![
		PresetId::from(PRESET_GENESIS),
		PresetId::from(sp_genesis_builder::DEV_RUNTIME_PRESET),
		PresetId::from(sp_genesis_builder::LOCAL_TESTNET_RUNTIME_PRESET),
	]
}
