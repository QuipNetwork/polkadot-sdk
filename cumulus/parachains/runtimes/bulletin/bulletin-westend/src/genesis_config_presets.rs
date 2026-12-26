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

//! # Bulletin Westend Runtime genesis config presets

use crate::*;
use alloc::{vec, vec::Vec};
use cumulus_primitives_core::ParaId;
use frame_support::build_struct_json_patch;
use parachains_common::{AccountId, AuraId};
use sp_genesis_builder::PresetId;
use sp_keyring::Sr25519Keyring;
use testnet_parachains_constants::westend::{
	currency::UNITS as WND, xcm_version::SAFE_XCM_VERSION,
};

const BULLETIN_WESTEND_ED: Balance = ExistentialDeposit::get();
pub const BULLETIN_PARA_ID: ParaId = ParaId::new(1010);

fn bulletin_westend_genesis(
	invulnerables: Vec<(AccountId, AuraId, AuthorityDiscoveryId)>,
	endowed_accounts: Vec<AccountId>,
	endowment: Balance,
	id: ParaId,
	sudo_account: Option<AccountId>,
	account_authorizations: Vec<(AccountId, u32, u64)>,
	allowed_authorizers: Vec<(AccountId, u32, u64)>,
) -> serde_json::Value {
	build_struct_json_patch!(RuntimeGenesisConfig {
		balances: BalancesConfig {
			balances: endowed_accounts
				.iter()
				.cloned()
				.map(|k| (k, endowment))
				.chain(core::iter::once((
					PolkadotXcm::trap_account()
						.expect("the trap location converts to an account; qed"),
					BULLETIN_WESTEND_ED
				)))
				.collect(),
		},
		parachain_info: ParachainInfoConfig { parachain_id: id },
		collator_selection: CollatorSelectionConfig {
			invulnerables: invulnerables.iter().cloned().map(|(acc, _, _)| acc).collect(),
			candidacy_bond: BULLETIN_WESTEND_ED * 16,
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
		sudo: SudoConfig { key: sudo_account },
		transaction_storage: TransactionStorageConfig {
			account_authorizations,
			allowed_authorizers,
			..Default::default()
		},
	})
}

/// Provides the JSON representation of predefined genesis config for given `id`.
pub fn get_preset(id: &PresetId) -> Option<Vec<u8>> {
	let patch = match id.as_ref() {
		sp_genesis_builder::LOCAL_TESTNET_RUNTIME_PRESET => bulletin_westend_genesis(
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
			BULLETIN_PARA_ID,
			// Sudo
			Some(Sr25519Keyring::Alice.to_account_id()),
			// Account authorizations (account, transactions_allowance, bytes_allowance).
			vec![(Sr25519Keyring::Alice.to_account_id(), 100, 10 * 1024 * 1024)],
			// Additional account authorizers (account, transactions budget, bytes budget).
			vec![(Sr25519Keyring::Eve.to_account_id(), 100_000, 100 * 1024 * 1024 * 1024)],
		),
		sp_genesis_builder::DEV_RUNTIME_PRESET => bulletin_westend_genesis(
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
			BULLETIN_PARA_ID,
			// Sudo
			Some(Sr25519Keyring::Alice.to_account_id()),
			// Account authorizations (account, transactions_allowance, bytes_allowance).
			vec![(Sr25519Keyring::Alice.to_account_id(), 100, 10 * 1024 * 1024)],
			// Additional account authorizers (account, transactions budget, bytes budget).
			vec![(Sr25519Keyring::Eve.to_account_id(), 100_000, 100 * 1024 * 1024 * 1024)],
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
	vec![
		PresetId::from(sp_genesis_builder::DEV_RUNTIME_PRESET),
		PresetId::from(sp_genesis_builder::LOCAL_TESTNET_RUNTIME_PRESET),
	]
}
