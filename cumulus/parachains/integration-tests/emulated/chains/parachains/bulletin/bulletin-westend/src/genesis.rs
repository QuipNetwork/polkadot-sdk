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

use bulletin_westend_runtime::SessionKeys;
use cumulus_primitives_core::ParaId;
use emulated_integration_tests_common::{
	accounts, build_genesis_storage, collators, SAFE_XCM_VERSION,
};
use parachains_common::Balance;
use sp_core::storage::Storage;
use testnet_parachains_constants::westend::{
	currency::{EXISTENTIAL_DEPOSIT, UNITS},
	locations::BULLETIN_ID,
};

pub const PARA_ID: u32 = BULLETIN_ID;
pub const ED: Balance = EXISTENTIAL_DEPOSIT;
pub const INITIAL_BALANCE: Balance = 100 * UNITS;

pub fn genesis() -> Storage {
	let genesis_config = bulletin_westend_runtime::RuntimeGenesisConfig {
		system: Default::default(),
		parachain_system: Default::default(),
		balances: bulletin_westend_runtime::BalancesConfig {
			balances: accounts::init_balances()
				.iter()
				.map(|account| (account.clone(), INITIAL_BALANCE))
				.chain(std::iter::once((
					bulletin_westend_runtime::PolkadotXcm::trap_account()
						.expect("the trap location converts to an account; qed"),
					ED,
				)))
				.collect(),
			dev_accounts: None,
		},
		parachain_info: bulletin_westend_runtime::ParachainInfoConfig {
			parachain_id: ParaId::from(PARA_ID),
			..Default::default()
		},
		collator_selection: bulletin_westend_runtime::CollatorSelectionConfig {
			invulnerables: collators::invulnerables().into_iter().map(|(acc, _, _)| acc).collect(),
			candidacy_bond: 0,
			desired_candidates: 0,
		},
		session: bulletin_westend_runtime::SessionConfig {
			keys: collators::invulnerables()
				.into_iter()
				.map(|(acc, aura, authority_discovery)| {
					(acc.clone(), acc, SessionKeys { aura, authority_discovery })
				})
				.collect(),
			..Default::default()
		},
		aura: Default::default(),
		aura_ext: Default::default(),
		authority_discovery: Default::default(),
		polkadot_xcm: bulletin_westend_runtime::PolkadotXcmConfig {
			safe_xcm_version: Some(SAFE_XCM_VERSION),
			..Default::default()
		},
		sudo: Default::default(),
		transaction_payment: Default::default(),
		transaction_storage: Default::default(),
	};

	build_genesis_storage(
		&genesis_config,
		bulletin_westend_runtime::WASM_BINARY.expect("WASM binary was not built, please build it!"),
	)
}
