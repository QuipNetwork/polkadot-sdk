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

//! Single-block migration that creates the PGAS asset.
//!
//! When `Assets::NextAssetId` is set and not above the PGAS id, `force_create` advances it to the
//! PGAS id plus one, so a signed `Assets::create` continues from 80_716_584. The ids it skips stay
//! available to `force_create`.

use crate::{
	AccountId, Assets, Balance, PGASAssetId, PGASAssetIsSufficient, PGASAssetMinBalance,
	PGASAssetOwner, Runtime, RuntimeOrigin, TrustBackedAssetsInstance,
};
use frame_support::{storage::with_storage_layer, traits::OnRuntimeUpgrade, weights::Weight};
use pallet_assets::{AssetDetails, AssetStatus, DepositBalanceOf, WeightInfo as _};

#[cfg(feature = "try-runtime")]
use alloc::vec::Vec;

/// The weights of the assets pallet instance that holds the PGAS asset.
type AssetsWeights = <Runtime as pallet_assets::Config<TrustBackedAssetsInstance>>::WeightInfo;

/// The assets of the pallet instance that holds the PGAS asset.
type PGASAsset = pallet_assets::Asset<Runtime, TrustBackedAssetsInstance>;

/// The details of an asset of the pallet instance that holds the PGAS asset.
type PGASAssetDetails =
	AssetDetails<Balance, AccountId, DepositBalanceOf<Runtime, TrustBackedAssetsInstance>>;

/// Checks that `details` has the parameters the genesis preset gives the PGAS asset.
///
/// The owner, issuer, admin and freezer must be [`PGASAssetOwner`], the sufficiency
/// [`PGASAssetIsSufficient`], the minimum balance [`PGASAssetMinBalance`] and the status `Live`.
/// The error names the first parameter that differs.
fn check_genesis_parameters(details: &PGASAssetDetails) -> Result<(), &'static str> {
	let owner = PGASAssetOwner::get();
	[
		(details.owner == owner, "the PGAS asset has another owner"),
		(
			[&details.issuer, &details.admin, &details.freezer]
				.iter()
				.all(|role| **role == owner),
			"the PGAS asset has another issuer, admin or freezer",
		),
		(
			details.is_sufficient == PGASAssetIsSufficient::get(),
			"the PGAS asset has another sufficiency",
		),
		(
			details.min_balance == PGASAssetMinBalance::get(),
			"the PGAS asset has another minimum balance",
		),
		(details.status == AssetStatus::Live, "the PGAS asset is not live"),
	]
	.into_iter()
	.find_map(|(matches, mismatch)| (!matches).then_some(mismatch))
	.map_or(Ok(()), Err)
}

/// Creates the PGAS asset with the parameters of the genesis preset when it does not exist.
///
/// The multi-block migration `native_to_pgas` of `pallet_revive` converts native storage deposits
/// into this asset and fails without it. The single-block migrations of an upgrade run before the
/// multi-block migrations start, so the asset exists when `native_to_pgas` runs.
///
/// The asset is created with `force_create` from the root origin, which takes no deposit, in its
/// own storage layer, so a failed creation leaves nothing behind. Its owner, issuer, admin and
/// freezer are [`PGASAssetOwner`], with [`PGASAssetIsSufficient`] and [`PGASAssetMinBalance`].
///
/// An existing asset is left unchanged. When it does not have these parameters or is not live,
/// the parameter that differs is logged as an error and `post_upgrade` fails.
pub struct CreatePGASAsset;

impl OnRuntimeUpgrade for CreatePGASAsset {
	fn on_runtime_upgrade() -> Weight {
		let lookup = <Runtime as frame_system::Config>::DbWeight::get().reads(1);
		if let Some(details) = PGASAsset::get(PGASAssetId::get()) {
			if let Err(mismatch) = check_genesis_parameters(&details) {
				tracing::error!(
					target: "runtime::CreatePGASAsset",
					reason = mismatch, "the PGAS asset exists with other parameters",
				);
			}
			return lookup;
		}
		let created = with_storage_layer(|| {
			Assets::force_create(
				RuntimeOrigin::root(),
				PGASAssetId::get().into(),
				PGASAssetOwner::get().into(),
				PGASAssetIsSufficient::get(),
				PGASAssetMinBalance::get(),
			)
		});
		if let Err(error) = created {
			tracing::error!(
				target: "runtime::CreatePGASAsset",
				?error, "failed to create the PGAS asset",
			);
		}
		lookup.saturating_add(AssetsWeights::force_create())
	}

	/// Fails unless the PGAS asset exists, is live and has the roles, sufficiency and minimum
	/// balance of the genesis preset.
	///
	/// Supply, deposit, accounts, sufficients and approvals are not compared: they change with
	/// use.
	#[cfg(feature = "try-runtime")]
	fn post_upgrade(_: Vec<u8>) -> Result<(), sp_runtime::TryRuntimeError> {
		let details = PGASAsset::get(PGASAssetId::get()).ok_or("the PGAS asset does not exist")?;
		check_genesis_parameters(&details)?;
		Ok(())
	}
}
