// This file is part of Substrate.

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

//! `native_to_pgas` on a runtime whose `Deposit` does not support PGAS.

use polkadot_sdk::{
	frame_support::{
		migrations::{SteppedMigration, SteppedMigrationError},
		traits::GetStorageVersion,
		weights::WeightMeter,
		StorageNoopGuard,
	},
	pallet_revive::migrations::native_to_pgas::Migration,
	sp_io::TestExternalities,
};
use revive_dev_runtime::{Revive, Runtime};

/// At the in-code storage version, the first step fails and writes nothing, so
/// `pallet_migrations` does not record a conversion that did not happen.
#[test]
fn fails_with_a_deposit_without_pgas() {
	TestExternalities::default().execute_with(|| {
		Revive::in_code_storage_version().put::<Revive>();
		assert_eq!(Revive::on_chain_storage_version(), Revive::in_code_storage_version());
		let _guard = StorageNoopGuard::new();

		assert_eq!(
			Migration::<Runtime>::step(None, &mut WeightMeter::new()),
			Err(SteppedMigrationError::Failed),
		);
	});
}
