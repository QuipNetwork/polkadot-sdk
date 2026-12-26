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

pub use bulletin_westend_runtime;

pub mod genesis;

use emulated_integration_tests_common::{
	impl_accounts_helpers_for_parachain, impl_assert_events_helpers_for_parachain,
	impl_xcm_helpers_for_parachain, impls::Parachain, xcm_emulator::decl_test_parachains,
};
use frame_support::traits::OnInitialize;

decl_test_parachains! {
	pub struct BulletinWestend {
		genesis = genesis::genesis(),
		on_init = {
			bulletin_westend_runtime::AuraExt::on_initialize(1);
		},
		runtime = bulletin_westend_runtime,
		core = {
			XcmpMessageHandler: bulletin_westend_runtime::XcmpQueue,
			LocationToAccountId: bulletin_westend_runtime::xcm_config::LocationToAccountId,
			ParachainInfo: bulletin_westend_runtime::ParachainInfo,
			MessageOrigin: cumulus_primitives_core::AggregateMessageOrigin,
			AdditionalInherentCode: (),
		},
		pallets = {
			PolkadotXcm: bulletin_westend_runtime::PolkadotXcm,
			Balances: bulletin_westend_runtime::Balances,
		}
	},
}

impl_accounts_helpers_for_parachain!(BulletinWestend);
impl_assert_events_helpers_for_parachain!(BulletinWestend);
impl_xcm_helpers_for_parachain!(BulletinWestend);
