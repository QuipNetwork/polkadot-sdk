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

//! Whitelist pallet benchmarking.

#![cfg(feature = "runtime-benchmarks")]

use super::*;
#[cfg(test)]
use crate::Pallet as Whitelist;
use frame::{benchmarking::prelude::*, traits::Authorize};

#[benchmarks(where <T as frame_system::Config>::RuntimeCall: From<Call<T>>)]
mod benchmarks {
	use super::*;

	#[benchmark]
	fn whitelist_call() -> Result<(), BenchmarkError> {
		let origin =
			T::WhitelistOrigin::try_successful_origin().map_err(|_| BenchmarkError::Weightless)?;
		let call_hash = Default::default();

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, call_hash);

		ensure!(WhitelistedCall::<T>::contains_key(call_hash), "call not whitelisted");
		ensure!(T::Preimages::is_requested(&call_hash), "preimage not requested");
		Ok(())
	}

	#[benchmark]
	fn remove_whitelisted_call() -> Result<(), BenchmarkError> {
		let origin =
			T::WhitelistOrigin::try_successful_origin().map_err(|_| BenchmarkError::Weightless)?;
		let call_hash = Default::default();
		Pallet::<T>::whitelist_call(origin.clone(), call_hash)
			.expect("whitelisting call must be successful");

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, call_hash);

		ensure!(!WhitelistedCall::<T>::contains_key(call_hash), "whitelist not removed");
		ensure!(!T::Preimages::is_requested(&call_hash), "preimage still requested");
		Ok(())
	}

	// Measured through `dispatch_whitelisted_call_with_preimage`, the worst case of the two
	// defer sites: includes the origin check, the `WhitelistedCall` read and hashing the
	// `n`-byte call.
	//
	// Every byte of the call is a separate empty key: the worst case per byte for encoding a
	// call. The call is not dispatched.
	#[benchmark]
	fn defer_dispatch(n: Linear<1, 100_000>) -> Result<(), BenchmarkError> {
		let origin = T::DispatchWhitelistedOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let keys = alloc::vec![alloc::vec![]; n as usize];
		let call: <T as Config>::RuntimeCall = frame_system::Call::kill_storage { keys }.into();
		let call_hash = T::Hashing::hash_of(&call);

		#[extrinsic_call]
		dispatch_whitelisted_call_with_preimage(
			origin as T::RuntimeOrigin,
			Box::new(CachedCall::new(call)),
		);

		ensure!(DeferredDispatch::<T>::contains_key(call_hash), "dispatch not deferred");
		Ok(())
	}

	#[benchmark]
	fn remove_deferred_dispatch() -> Result<(), BenchmarkError> {
		let caller: T::AccountId = whitelisted_caller();
		let call: <T as Config>::RuntimeCall =
			frame_system::Call::remark { remark: alloc::vec![] }.into();
		let call_hash = T::Hashing::hash_of(&call);

		// Insert an already-expired deferred entry (`expire_at == now`), so it can be removed.
		let now = T::BlockNumberProvider::current_block_number();
		DeferredDispatch::<T>::insert(call_hash, now);

		#[extrinsic_call]
		_(frame_system::RawOrigin::Signed(caller), call_hash);

		ensure!(!DeferredDispatch::<T>::contains_key(call_hash), "deferred entry not removed");
		Ok(())
	}

	// Worst case: the call was deferred and is relayed by a signed origin, so on top of the
	// direct-dispatch path this also reads and removes the deferred entry and emits
	// `DeferredDispatchExecuted`.
	//
	// We benchmark with the maximum possible size for a call.
	// If the resulting weight is too big, maybe it worth having a weight which depends
	// on the size of the call, with a new witness in parameter.
	// Root mode is `Measured` since `T::BlockNumberProvider` may read storage without a MEL
	// bound (e.g. `ParachainSystem::ValidationData`).
	#[benchmark(pov_mode = Measured {
		Whitelist: MaxEncodedLen,
		Preimage: MaxEncodedLen,
		// Use measured PoV size for the Preimages since we pass in a length witness.
		Preimage::PreimageFor: Measured
	})]
	// NOTE: we remove `10` because we need some bytes to encode the variants and vec length
	fn dispatch_whitelisted_call(
		n: Linear<1, { T::Preimages::MAX_LENGTH as u32 - 10 }>,
	) -> Result<(), BenchmarkError> {
		let whitelist_origin = T::DispatchWhitelistedOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let caller: T::AccountId = whitelisted_caller();
		let remark = alloc::vec![1u8; n as usize];
		let call: <T as Config>::RuntimeCall = frame_system::Call::remark { remark }.into();
		let call_weight = call.get_dispatch_info().call_weight;
		let encoded_call = call.encode();
		let call_encoded_len = encoded_call.len() as u32;
		let call_hash = T::Hashing::hash_of(&call);

		Pallet::<T>::defer_dispatch(call_hash).expect("deferring dispatch must be successful");
		Pallet::<T>::whitelist_call(whitelist_origin, call_hash)
			.expect("whitelisting call must be successful");
		T::Preimages::note(encoded_call.into()).unwrap();

		#[extrinsic_call]
		_(frame_system::RawOrigin::Signed(caller), call_hash, call_encoded_len, call_weight);

		ensure!(!WhitelistedCall::<T>::contains_key(call_hash), "whitelist not removed");
		ensure!(!DeferredDispatch::<T>::contains_key(call_hash), "deferred entry not removed");
		ensure!(!T::Preimages::is_requested(&call_hash), "preimage still requested");
		Ok(())
	}

	#[benchmark]
	fn dispatch_whitelisted_call_with_preimage(n: Linear<1, 10_000>) -> Result<(), BenchmarkError> {
		let whitelist_origin = T::DispatchWhitelistedOrigin::try_successful_origin()
			.map_err(|_| BenchmarkError::Weightless)?;
		let caller: T::AccountId = whitelisted_caller();
		let remark = alloc::vec![1u8; n as usize];

		let call: <T as Config>::RuntimeCall = frame_system::Call::remark { remark }.into();
		let call_hash = T::Hashing::hash_of(&call);

		Pallet::<T>::defer_dispatch(call_hash).expect("deferring dispatch must be successful");
		Pallet::<T>::whitelist_call(whitelist_origin, call_hash)
			.expect("whitelisting call must be successful");

		#[extrinsic_call]
		_(frame_system::RawOrigin::Signed(caller), Box::new(CachedCall::new(call)));

		ensure!(!WhitelistedCall::<T>::contains_key(call_hash), "whitelist not removed");
		ensure!(!DeferredDispatch::<T>::contains_key(call_hash), "deferred entry not removed");
		ensure!(!T::Preimages::is_requested(&call_hash), "preimage still requested");
		Ok(())
	}

	// Worst case: hash whitelisted and preimage present at the witnessed length, so the callback
	// fetches and decodes the `n`-byte call to check the weight witness.
	#[benchmark(pov_mode = Measured {
		Whitelist: MaxEncodedLen,
		Preimage: MaxEncodedLen,
		// Use measured PoV size for the Preimages since we pass in a length witness.
		Preimage::PreimageFor: Measured
	})]
	// NOTE: we remove `10` because we need some bytes to encode the variants and vec length
	fn authorize_dispatch_whitelisted_call(
		n: Linear<1, { T::Preimages::MAX_LENGTH as u32 - 10 }>,
	) -> Result<(), BenchmarkError> {
		// Skip on runtimes that have not opted into permissionless dispatch.
		let authorized: T::RuntimeOrigin =
			frame_system::RawOrigin::<T::AccountId>::Authorized.into();
		if T::DispatchWhitelistedOrigin::try_origin(authorized).is_err() {
			return Err(BenchmarkError::Weightless);
		}

		let whitelist_origin =
			T::WhitelistOrigin::try_successful_origin().map_err(|_| BenchmarkError::Weightless)?;
		let remark = alloc::vec![1u8; n as usize];
		let call: <T as Config>::RuntimeCall = frame_system::Call::remark { remark }.into();
		let call_weight_witness = call.get_dispatch_info().call_weight;
		let encoded_call = call.encode();
		let call_encoded_len = encoded_call.len() as u32;
		let call_hash = T::Hashing::hash_of(&call);

		Pallet::<T>::whitelist_call(whitelist_origin, call_hash)
			.expect("whitelisting call must be successful");
		T::Preimages::note(encoded_call.into()).unwrap();

		let call: <T as frame_system::Config>::RuntimeCall = Call::<T>::dispatch_whitelisted_call {
			call_hash,
			call_encoded_len,
			call_weight_witness,
		}
		.into();

		#[block]
		{
			let result = call
				.authorize(TransactionSource::InBlock)
				.expect("dispatch_whitelisted_call declares an authorize callback; qed");
			assert!(result.is_ok());
		}

		Ok(())
	}

	// Includes hashing the `n`-byte call and reading its dispatch info. A single remark is one
	// call node at any `n`; the fit assumes a flat payload.
	#[benchmark]
	fn authorize_dispatch_whitelisted_call_with_preimage(
		n: Linear<1, { *T::BlockLength::get().max.get(DispatchClass::Normal) - 10 }>,
	) -> Result<(), BenchmarkError> {
		// Skip on runtimes that have not opted into permissionless dispatch.
		let authorized: T::RuntimeOrigin =
			frame_system::RawOrigin::<T::AccountId>::Authorized.into();
		if T::DispatchWhitelistedOrigin::try_origin(authorized).is_err() {
			return Err(BenchmarkError::Weightless);
		}

		let whitelist_origin =
			T::WhitelistOrigin::try_successful_origin().map_err(|_| BenchmarkError::Weightless)?;
		let remark = alloc::vec![1u8; n as usize];
		let call: <T as Config>::RuntimeCall = frame_system::Call::remark { remark }.into();
		let call_hash = T::Hashing::hash_of(&call);

		Pallet::<T>::whitelist_call(whitelist_origin, call_hash)
			.expect("whitelisting call must be successful");

		let call: <T as frame_system::Config>::RuntimeCall =
			Call::<T>::dispatch_whitelisted_call_with_preimage {
				call: Box::new(CachedCall::new(call)),
			}
			.into();

		#[block]
		{
			let result = call.authorize(TransactionSource::InBlock).expect(
				"dispatch_whitelisted_call_with_preimage declares an authorize callback; qed",
			);
			assert!(result.is_ok());
		}

		Ok(())
	}

	impl_benchmark_test_suite!(Whitelist, crate::mock::new_test_ext(), crate::mock::Test);
}
