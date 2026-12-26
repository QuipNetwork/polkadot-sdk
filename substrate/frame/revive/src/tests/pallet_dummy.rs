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

pub use pallet::*;

#[frame_support::pallet(dev_mode)]
pub mod pallet {
	use frame_support::{
		dispatch::{Pays, PostDispatchInfo},
		ensure,
		pallet_prelude::{DispatchResult, DispatchResultWithPostInfo},
		traits::fungible::MutateHold,
		weights::Weight,
	};
	use frame_system::pallet_prelude::*;
	use sp_core::{H160, H256};
	use sp_runtime::DispatchError;

	#[pallet::pallet]
	pub struct Pallet<T>(_);

	#[pallet::config]
	pub trait Config:
		frame_system::Config + crate::Config<RuntimeHoldReason: From<HoldReason>>
	{
	}

	/// Freezes placed by a pallet other than pallet-revive.
	#[pallet::composite_enum]
	pub enum FreezeReason {
		/// A freeze on a contract account that the contract did not place.
		Foreign,
	}

	/// Holds placed by a pallet other than pallet-revive.
	#[pallet::composite_enum]
	pub enum HoldReason {
		/// A hold on a contract account that the contract did not place.
		Foreign,
	}

	#[pallet::call]
	impl<T: Config> Pallet<T> {
		/// Dummy function that overcharges the predispatch weight, allowing us to test the correct
		/// values of [`ContractResult::gas_consumed`] and [`ContractResult::gas_required`] in
		/// tests.
		#[pallet::call_index(1)]
		#[pallet::weight(*pre_charge)]
		pub fn overestimate_pre_charge(
			origin: OriginFor<T>,
			pre_charge: Weight,
			actual_weight: Weight,
		) -> DispatchResultWithPostInfo {
			ensure_signed(origin)?;
			ensure!(pre_charge.any_gt(actual_weight), "pre_charge must be > actual_weight");
			Ok(PostDispatchInfo { actual_weight: Some(actual_weight), pays_fee: Pays::Yes })
		}

		/// Mirror a log from outside any contract frame, the way a balance-change callback does.
		#[pallet::call_index(2)]
		pub fn emit_log(origin: OriginFor<T>, contract: H160, topic: H256) -> DispatchResult {
			ensure_signed(origin)?;
			crate::Pallet::<T>::emit_contract_log_outside_frame(
				contract,
				vec![topic].try_into().expect("one topic is within the LOG limit; qed"),
				Vec::new().try_into().expect("no data is within the LOG limit; qed"),
			);
			Ok(())
		}

		/// Mirror one log without topics per entry of `data_lens`, with that many bytes of data,
		/// from outside any contract frame.
		#[pallet::call_index(4)]
		pub fn emit_logs(
			origin: OriginFor<T>,
			contract: H160,
			data_lens: Vec<u32>,
		) -> DispatchResult {
			ensure_signed(origin)?;
			for data_len in data_lens {
				crate::Pallet::<T>::emit_contract_log_outside_frame(
					contract,
					Default::default(),
					vec![0u8; data_len as usize]
						.try_into()
						.map_err(|_| DispatchError::Other("data exceeds the LOG limit"))?,
				);
			}
			Ok(())
		}

		/// Fail, so that a `batch_all` around this call rolls back what it dispatched before.
		#[pallet::call_index(3)]
		pub fn fail(origin: OriginFor<T>) -> DispatchResult {
			ensure_signed(origin)?;
			Err(DispatchError::Other("dummy failure"))
		}

		/// Put `amount` of the signer's balance on hold under [`HoldReason::Foreign`], like a
		/// pallet that takes a deposit from the account.
		#[pallet::call_index(5)]
		pub fn hold_foreign(origin: OriginFor<T>, amount: crate::BalanceOf<T>) -> DispatchResult {
			let who = ensure_signed(origin)?;
			<T as crate::Config>::Currency::hold(&HoldReason::Foreign.into(), &who, amount)
		}
	}
}
