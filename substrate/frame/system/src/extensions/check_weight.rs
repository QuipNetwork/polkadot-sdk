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

use crate::{limits::BlockWeights, Config, Pallet, LOG_TARGET};
use codec::{Decode, DecodeWithMemTracking, Encode};
use frame_support::{
	dispatch::{DispatchClass, DispatchInfo, PostDispatchInfo},
	pallet_prelude::TransactionSource,
	traits::{Get, IsSubType},
};
use scale_info::TypeInfo;
use sp_runtime::{
	traits::{
		DispatchInfoOf, Dispatchable, PostDispatchInfoOf, TransactionExtension, ValidateResult,
	},
	transaction_validity::{InvalidTransaction, TransactionValidityError, ValidTransaction},
	DispatchResult,
};
use sp_weights::Weight;

/// Block resource (weight) limit check.
///
/// # Transaction Validity
///
/// This extension does not influence any fields of `TransactionValidity` in case the
/// transaction is valid.
#[derive(Encode, Decode, DecodeWithMemTracking, Clone, Eq, PartialEq, TypeInfo)]
#[scale_info(skip_type_params(T))]
pub struct CheckWeight<T: Config + Send + Sync>(core::marker::PhantomData<T>);

impl<T: Config + Send + Sync> Default for CheckWeight<T> {
	fn default() -> Self {
		Self(Default::default())
	}
}

impl<T: Config + Send + Sync> CheckWeight<T>
where
	T::RuntimeCall: Dispatchable<Info = DispatchInfo, PostInfo = PostDispatchInfo>,
{
	/// Checks that the pre-dispatch weight of the extrinsic does not exceed the `max_extrinsic` of
	/// its class.
	fn check_pre_dispatch_weight(
		info: &DispatchInfoOf<T::RuntimeCall>,
		len: usize,
		decode_weight: Weight,
	) -> Result<(), TransactionValidityError> {
		let block_weights = T::BlockWeights::get();
		let max = block_weights.get(info.class).max_extrinsic;
		let total_weight_including_length =
			pre_dispatch_weight(&block_weights, info, len, decode_weight);
		match max {
			Some(max) if total_weight_including_length.any_gt(max) => {
				log::debug!(
					target: LOG_TARGET,
					"Extrinsic with length included {} is greater than the max extrinsic {}",
					total_weight_including_length,
					max,
				);

				Err(InvalidTransaction::ExhaustsResources.into())
			},
			_ => Ok(()),
		}
	}

	/// Checks if the current extrinsic can fit into the block with respect to block length limits.
	///
	/// Upon successes, it returns the new block length as a `Result`.
	fn check_block_length(
		info: &DispatchInfoOf<T::RuntimeCall>,
		len: usize,
	) -> Result<u32, TransactionValidityError> {
		let length_limit = T::BlockLength::get();
		let current_len = Pallet::<T>::block_size();
		let added_len = len as u32;
		let next_len = current_len.saturating_add(added_len);
		if next_len > *length_limit.max.get(info.class) {
			log::debug!(
				target: LOG_TARGET,
				"Exceeded block length limit: {} > {}",
				next_len,
				length_limit.max.get(info.class),
			);

			Err(InvalidTransaction::ExhaustsResources.into())
		} else {
			Ok(next_len)
		}
	}

	/// Creates new `TransactionExtension` to check weight of the extrinsic.
	pub fn new() -> Self {
		Self(Default::default())
	}

	/// Do the validate checks. This can be applied to both signed and unsigned.
	///
	/// It only checks that the block weight and length limit will not exceed.
	///
	/// Returns the transaction validity and the next block length, to be used in `prepare`.
	pub fn do_validate(
		info: &DispatchInfoOf<T::RuntimeCall>,
		len: usize,
	) -> Result<(ValidTransaction, u32), TransactionValidityError> {
		Self::validate_extrinsic(info, len, Pallet::<T>::decode_extrinsic_weight(len))
	}

	/// [`Self::do_validate`] for an extrinsic that takes `decode_weight` to decode.
	fn validate_extrinsic(
		info: &DispatchInfoOf<T::RuntimeCall>,
		len: usize,
		decode_weight: Weight,
	) -> Result<(ValidTransaction, u32), TransactionValidityError> {
		// If they return `Ok`, then it is below the limit.
		let next_len = Self::check_block_length(info, len)?;
		// during validation we skip block limit check. Since the `validate_transaction`
		// call runs on an empty block anyway, by this we prevent `on_initialize` weight
		// consumption from causing false negatives.
		Self::check_pre_dispatch_weight(info, len, decode_weight)?;

		Ok((Default::default(), next_len))
	}

	/// Do the pre-dispatch checks. This can be applied to both signed and unsigned.
	///
	/// It checks and notes the new weight and length.
	pub fn do_prepare(
		info: &DispatchInfoOf<T::RuntimeCall>,
		len: usize,
		next_len: u32,
	) -> Result<(), TransactionValidityError> {
		Self::prepare_extrinsic(info, len, next_len, Pallet::<T>::decode_extrinsic_weight(len))
	}

	/// [`Self::do_prepare`] for an extrinsic that takes `decode_weight` to decode.
	fn prepare_extrinsic(
		info: &DispatchInfoOf<T::RuntimeCall>,
		len: usize,
		next_len: u32,
		decode_weight: Weight,
	) -> Result<(), TransactionValidityError> {
		let all_weight = Pallet::<T>::block_weight();
		let maximum_weight = T::BlockWeights::get();
		let extrinsic_weight = pre_dispatch_weight(&maximum_weight, info, len, decode_weight);
		let next_weight =
			accrue_extrinsic_weight(&maximum_weight, all_weight, extrinsic_weight, info.class)?;
		// Extrinsic weight already checked in `validate`.

		crate::BlockSize::<T>::put(next_len);
		crate::BlockWeight::<T>::put(next_weight);
		Ok(())
	}

	#[deprecated(note = "Use `frame_system::Pallet::reclaim_weight` instead.")]
	pub fn do_post_dispatch(
		info: &DispatchInfoOf<T::RuntimeCall>,
		post_info: &PostDispatchInfoOf<T::RuntimeCall>,
	) -> Result<(), TransactionValidityError> {
		crate::Pallet::<T>::reclaim_weight(info, post_info)
	}
}

/// Returns the weight that `CheckWeight` books for an extrinsic before dispatch: its call and
/// extensions, its base weight, the weight of decoding it, and its length as proof size.
///
/// `CheckWeight` books less for `apply_authorized_upgrade`: it leaves the code out of the length
/// that it charges the decoding weight for.
pub fn extrinsic_pre_dispatch_weight<T: Config>(
	maximum_weight: &BlockWeights,
	info: &DispatchInfo,
	len: usize,
) -> Weight {
	pre_dispatch_weight(maximum_weight, info, len, Pallet::<T>::decode_extrinsic_weight(len))
}

/// [`extrinsic_pre_dispatch_weight`] for an extrinsic that takes `decode_weight` to decode.
fn pre_dispatch_weight(
	maximum_weight: &BlockWeights,
	info: &DispatchInfo,
	len: usize,
	decode_weight: Weight,
) -> Weight {
	info.total_weight()
		.saturating_add(maximum_weight.get(info.class).base_extrinsic)
		.saturating_add(decode_weight)
		.saturating_add_proof_size(len as u64)
}

/// The weight of decoding the extrinsic of `call`.
///
/// The code of `apply_authorized_upgrade` is a byte blob that decodes as a copy, so its bytes
/// are left out of the length.
fn decode_weight<T: Config, Call: IsSubType<crate::Call<T>>>(call: &Call, len: usize) -> Weight {
	let code_len = match call.is_sub_type() {
		Some(crate::Call::apply_authorized_upgrade { code }) => code.len(),
		_ => 0,
	};
	Pallet::<T>::decode_extrinsic_weight(len.saturating_sub(code_len))
}

/// Like [`extrinsic_pre_dispatch_weight`], without the weight of decoding the extrinsic.
#[deprecated(note = "Use `extrinsic_pre_dispatch_weight`, which includes the decoding weight")]
pub fn calculate_consumed_extrinsic_weight<Call>(
	maximum_weight: &BlockWeights,
	info: &DispatchInfoOf<Call>,
	len: usize,
) -> Weight
where
	Call: Dispatchable<Info = DispatchInfo, PostInfo = PostDispatchInfo>,
{
	info.total_weight()
		.saturating_add(maximum_weight.get(info.class).base_extrinsic)
		.saturating_add_proof_size(len as u64)
}

/// Checks if an extrinsic of `class` with `extrinsic_weight` can fit into the block with respect to
/// block weight limits.
///
/// Upon successes, it returns the new block weight as a `Result`.
fn accrue_extrinsic_weight(
	maximum_weight: &BlockWeights,
	mut all_weight: crate::ConsumedWeight,
	extrinsic_weight: Weight,
	class: DispatchClass,
) -> Result<crate::ConsumedWeight, TransactionValidityError> {
	let limit_per_class = maximum_weight.get(class);

	// add the weight. If class is unlimited, use saturating add instead of checked one.
	if limit_per_class.max_total.is_none() && limit_per_class.reserved.is_none() {
		all_weight.accrue(extrinsic_weight, class)
	} else {
		all_weight.checked_accrue(extrinsic_weight, class).map_err(|_| {
			log::debug!(
				target: LOG_TARGET,
				"All weight checked add overflow.",
			);

			InvalidTransaction::ExhaustsResources
		})?;
	}

	let per_class = *all_weight.get(class);

	// Check if we don't exceed per-class allowance
	match limit_per_class.max_total {
		Some(max) if per_class.any_gt(max) => {
			log::debug!(
				target: LOG_TARGET,
				"Exceeded the per-class allowance.",
			);

			return Err(InvalidTransaction::ExhaustsResources.into());
		},
		// There is no `max_total` limit (`None`),
		// or we are below the limit.
		_ => {},
	}

	// In cases total block weight is exceeded, we need to fall back
	// to `reserved` pool if there is any.
	if all_weight.total().any_gt(maximum_weight.max_block) {
		match limit_per_class.reserved {
			// We are over the limit in reserved pool.
			Some(reserved) if per_class.any_gt(reserved) => {
				log::debug!(
					target: LOG_TARGET,
					"Total block weight is exceeded.",
				);

				return Err(InvalidTransaction::ExhaustsResources.into());
			},
			// There is either no limit in reserved pool (`None`),
			// or we are below the limit.
			_ => {},
		}
	}

	Ok(all_weight)
}

impl<Call, T: Config + Send + Sync> TransactionExtension<Call> for CheckWeight<T>
where
	Call: Dispatchable<
			RuntimeOrigin = T::RuntimeOrigin,
			Info = DispatchInfo,
			PostInfo = PostDispatchInfo,
		> + IsSubType<crate::Call<T>>,
	T::RuntimeCall: Dispatchable<Info = DispatchInfo, PostInfo = PostDispatchInfo>,
{
	const IDENTIFIER: &'static str = "CheckWeight";
	type Implicit = ();
	type Pre = ();
	type Val = u32; // next block length

	fn weight(&self, _: &Call) -> Weight {
		<T::ExtensionsWeightInfo as super::WeightInfo>::check_weight()
	}

	fn validate(
		&self,
		origin: T::RuntimeOrigin,
		call: &Call,
		info: &DispatchInfoOf<Call>,
		len: usize,
		_self_implicit: Self::Implicit,
		_inherited_implication: &impl Encode,
		_source: TransactionSource,
	) -> ValidateResult<Self::Val, Call> {
		let (validity, next_len) =
			Self::validate_extrinsic(info, len, decode_weight::<T, _>(call, len))?;
		Ok((validity, next_len, origin))
	}

	fn prepare(
		self,
		val: Self::Val,
		_origin: &T::RuntimeOrigin,
		call: &Call,
		info: &DispatchInfoOf<Call>,
		len: usize,
	) -> Result<Self::Pre, TransactionValidityError> {
		Self::prepare_extrinsic(info, len, val, decode_weight::<T, _>(call, len))
	}

	fn post_dispatch_details(
		_pre: Self::Pre,
		info: &DispatchInfoOf<Call>,
		post_info: &PostDispatchInfoOf<Call>,
		_len: usize,
		_result: &DispatchResult,
	) -> Result<Weight, TransactionValidityError> {
		crate::Pallet::<T>::reclaim_weight(info, post_info).map(|()| Weight::zero())
	}

	fn bare_validate(
		call: &Call,
		info: &DispatchInfoOf<Call>,
		len: usize,
	) -> frame_support::pallet_prelude::TransactionValidity {
		Ok(Self::validate_extrinsic(info, len, decode_weight::<T, _>(call, len))?.0)
	}

	fn bare_validate_and_prepare(
		call: &Call,
		info: &DispatchInfoOf<Call>,
		len: usize,
	) -> Result<(), TransactionValidityError> {
		let decode_weight = decode_weight::<T, _>(call, len);
		let (_, next_len) = Self::validate_extrinsic(info, len, decode_weight)?;
		Self::prepare_extrinsic(info, len, next_len, decode_weight)
	}

	fn bare_post_dispatch(
		info: &DispatchInfoOf<Call>,
		post_info: &mut PostDispatchInfoOf<Call>,
		_len: usize,
		_result: &DispatchResult,
	) -> Result<(), TransactionValidityError> {
		crate::Pallet::<T>::reclaim_weight(info, post_info)
	}
}

impl<T: Config + Send + Sync> core::fmt::Debug for CheckWeight<T> {
	#[cfg(feature = "std")]
	fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
		write!(f, "CheckWeight")
	}

	#[cfg(not(feature = "std"))]
	fn fmt(&self, _: &mut core::fmt::Formatter) -> core::fmt::Result {
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		mock::{new_test_ext, DecodeRefTimePerByte, RuntimeBlockWeights, System, Test, CALL},
		BlockSize, BlockWeight, DispatchClass,
	};
	use core::marker::PhantomData;
	use frame_support::{assert_err, assert_ok, dispatch::Pays, weights::Weight};
	use sp_runtime::traits::DispatchTransaction;

	fn block_weights() -> crate::limits::BlockWeights {
		<Test as crate::Config>::BlockWeights::get()
	}

	impl CheckWeight<Test> {
		/// Checks the pre-dispatch weight of the extrinsic of `info` and `len`.
		fn check_extrinsic_weight(
			info: &DispatchInfo,
			len: usize,
		) -> Result<(), TransactionValidityError> {
			Self::check_pre_dispatch_weight(info, len, System::decode_extrinsic_weight(len))
		}
	}

	/// Checks if the extrinsic of `info` and `len` can fit into the block.
	fn calculate_consumed_weight<T: Config>(
		maximum_weight: &BlockWeights,
		all_weight: crate::ConsumedWeight,
		info: &DispatchInfo,
		len: usize,
	) -> Result<crate::ConsumedWeight, TransactionValidityError> {
		let extrinsic_weight = extrinsic_pre_dispatch_weight::<T>(maximum_weight, info, len);
		accrue_extrinsic_weight(maximum_weight, all_weight, extrinsic_weight, info.class)
	}

	fn normal_weight_limit() -> Weight {
		block_weights()
			.get(DispatchClass::Normal)
			.max_total
			.unwrap_or_else(|| block_weights().max_block)
	}

	fn block_weight_limit() -> Weight {
		block_weights().max_block
	}

	fn normal_length_limit() -> u32 {
		*<Test as Config>::BlockLength::get().max.get(DispatchClass::Normal)
	}

	#[test]
	fn mandatory_extrinsic_doesnt_care_about_limits() {
		fn check(call: impl FnOnce(&DispatchInfo, usize)) {
			new_test_ext().execute_with(|| {
				let max = DispatchInfo {
					call_weight: Weight::MAX,
					class: DispatchClass::Mandatory,
					..Default::default()
				};
				let len = 0_usize;

				call(&max, len);
			});
		}

		check(|max, len| {
			let next_len = CheckWeight::<Test>::check_block_length(max, len).unwrap();
			assert_ok!(CheckWeight::<Test>::do_prepare(max, len, next_len));
			assert_eq!(System::block_weight().total(), Weight::MAX);
			assert!(System::block_weight().total().ref_time() > block_weight_limit().ref_time());
		});
		check(|max, len| {
			assert_ok!(CheckWeight::<Test>::do_validate(max, len));
		});
	}

	#[test]
	fn normal_extrinsic_limited_by_maximum_extrinsic_weight() {
		new_test_ext().execute_with(|| {
			let max = DispatchInfo {
				call_weight: block_weights().get(DispatchClass::Normal).max_extrinsic.unwrap() +
					Weight::from_parts(1, 0),
				class: DispatchClass::Normal,
				..Default::default()
			};
			let len = 0_usize;
			assert_err!(
				CheckWeight::<Test>::do_validate(&max, len),
				InvalidTransaction::ExhaustsResources
			);
		});
	}

	#[test]
	fn operational_extrinsic_limited_by_operational_space_limit() {
		new_test_ext().execute_with(|| {
			let weights = block_weights();
			let operational_limit = weights
				.get(DispatchClass::Operational)
				.max_total
				.unwrap_or_else(|| weights.max_block);
			let base_weight = weights.get(DispatchClass::Operational).base_extrinsic;

			let call_weight = operational_limit - base_weight;
			let okay = DispatchInfo {
				call_weight,
				class: DispatchClass::Operational,
				..Default::default()
			};
			let max = DispatchInfo {
				call_weight: call_weight + Weight::from_parts(1, 0),
				class: DispatchClass::Operational,
				..Default::default()
			};
			let len = 0_usize;

			assert_eq!(CheckWeight::<Test>::do_validate(&okay, len), Ok(Default::default()));
			assert_err!(
				CheckWeight::<Test>::do_validate(&max, len),
				InvalidTransaction::ExhaustsResources
			);
		});
	}

	#[test]
	fn register_extra_weight_unchecked_doesnt_care_about_limits() {
		new_test_ext().execute_with(|| {
			System::register_extra_weight_unchecked(Weight::MAX, DispatchClass::Normal);
			assert_eq!(System::block_weight().total(), Weight::MAX);
			assert!(System::block_weight().total().ref_time() > block_weight_limit().ref_time());
		});
	}

	#[test]
	fn full_block_with_normal_and_operational() {
		new_test_ext().execute_with(|| {
			// Max block is 1024
			// Max normal is 768 (75%)
			// 10 is taken for block execution weight
			// So normal extrinsic can be 758 weight (-5 for base extrinsic weight)
			// And Operational can be 246 to produce a full block (-10 for base)
			let max_normal =
				DispatchInfo { call_weight: Weight::from_parts(753, 0), ..Default::default() };
			let rest_operational = DispatchInfo {
				call_weight: Weight::from_parts(246, 0),
				class: DispatchClass::Operational,
				..Default::default()
			};

			let len = 0_usize;

			let next_len = CheckWeight::<Test>::check_block_length(&max_normal, len).unwrap();
			assert_ok!(CheckWeight::<Test>::do_prepare(&max_normal, len, next_len));
			assert_eq!(System::block_weight().total(), Weight::from_parts(768, 0));
			let next_len = CheckWeight::<Test>::check_block_length(&rest_operational, len).unwrap();
			assert_ok!(CheckWeight::<Test>::do_prepare(&rest_operational, len, next_len));
			assert_eq!(block_weight_limit(), Weight::from_parts(1024, u64::MAX));
			assert_eq!(System::block_weight().total(), block_weight_limit().set_proof_size(0));
			// Checking single extrinsic should not take current block weight into account.
			assert_eq!(CheckWeight::<Test>::check_extrinsic_weight(&rest_operational, len), Ok(()));
		});
	}

	#[test]
	fn dispatch_order_does_not_effect_weight_logic() {
		new_test_ext().execute_with(|| {
			// We switch the order of `full_block_with_normal_and_operational`
			let max_normal =
				DispatchInfo { call_weight: Weight::from_parts(753, 0), ..Default::default() };
			let rest_operational = DispatchInfo {
				call_weight: Weight::from_parts(246, 0),
				class: DispatchClass::Operational,
				..Default::default()
			};

			let len = 0_usize;

			let next_len = CheckWeight::<Test>::check_block_length(&rest_operational, len).unwrap();
			assert_ok!(CheckWeight::<Test>::do_prepare(&rest_operational, len, next_len));
			// Extra 20 here from block execution + base extrinsic weight
			assert_eq!(System::block_weight().total(), Weight::from_parts(266, 0));
			let next_len = CheckWeight::<Test>::check_block_length(&max_normal, len).unwrap();
			assert_ok!(CheckWeight::<Test>::do_prepare(&max_normal, len, next_len));
			assert_eq!(block_weight_limit(), Weight::from_parts(1024, u64::MAX));
			assert_eq!(System::block_weight().total(), block_weight_limit().set_proof_size(0));
		});
	}

	#[test]
	fn operational_works_on_full_block() {
		new_test_ext().execute_with(|| {
			// An on_initialize takes up the whole block! (Every time!)
			System::register_extra_weight_unchecked(Weight::MAX, DispatchClass::Mandatory);
			let dispatch_normal = DispatchInfo {
				call_weight: Weight::from_parts(251, 0),
				class: DispatchClass::Normal,
				..Default::default()
			};
			let dispatch_operational = DispatchInfo {
				call_weight: Weight::from_parts(246, 0),
				class: DispatchClass::Operational,
				..Default::default()
			};
			let len = 0_usize;

			let next_len = CheckWeight::<Test>::check_block_length(&dispatch_normal, len).unwrap();
			assert_err!(
				CheckWeight::<Test>::do_prepare(&dispatch_normal, len, next_len),
				InvalidTransaction::ExhaustsResources
			);
			let next_len =
				CheckWeight::<Test>::check_block_length(&dispatch_operational, len).unwrap();
			// Thank goodness we can still do an operational transaction to possibly save the
			// blockchain.
			assert_ok!(CheckWeight::<Test>::do_prepare(&dispatch_operational, len, next_len));
			// Not too much though
			assert_err!(
				CheckWeight::<Test>::do_prepare(&dispatch_operational, len, next_len),
				InvalidTransaction::ExhaustsResources
			);
			// Even with full block, validity of single transaction should be correct.
			assert_eq!(
				CheckWeight::<Test>::check_extrinsic_weight(&dispatch_operational, len),
				Ok(())
			);
		});
	}

	#[test]
	fn signed_ext_check_weight_works_operational_tx() {
		new_test_ext().execute_with(|| {
			let normal =
				DispatchInfo { call_weight: Weight::from_parts(100, 0), ..Default::default() };
			let op = DispatchInfo {
				call_weight: Weight::from_parts(100, 0),
				extension_weight: Weight::zero(),
				class: DispatchClass::Operational,
				pays_fee: Pays::Yes,
			};
			let len = 0_usize;
			let normal_limit = normal_weight_limit();

			// given almost full block
			BlockWeight::<Test>::mutate(|current_weight| {
				current_weight.set(normal_limit, DispatchClass::Normal)
			});
			// will not fit.
			assert_eq!(
				CheckWeight::<Test>(PhantomData)
					.validate_and_prepare(Some(1).into(), CALL, &normal, len, 0)
					.unwrap_err(),
				InvalidTransaction::ExhaustsResources.into()
			);
			// will fit.
			assert_ok!(CheckWeight::<Test>(PhantomData).validate_and_prepare(
				Some(1).into(),
				CALL,
				&op,
				len,
				0,
			));

			// likewise for length limit.
			let len = 100_usize;
			BlockSize::<Test>::put(normal_length_limit());
			assert_eq!(
				CheckWeight::<Test>(PhantomData)
					.validate_and_prepare(Some(1).into(), CALL, &normal, len, 0)
					.unwrap_err(),
				InvalidTransaction::ExhaustsResources.into()
			);
			assert_ok!(CheckWeight::<Test>(PhantomData).validate_and_prepare(
				Some(1).into(),
				CALL,
				&op,
				len,
				0,
			));
		})
	}

	#[test]
	fn signed_ext_check_weight_block_size_works() {
		new_test_ext().execute_with(|| {
			let normal = DispatchInfo::default();
			let normal_len_limit = normal_length_limit() as usize;
			let reset_check_weight = |tx, s, f| {
				BlockSize::<Test>::put(0);
				let r = CheckWeight::<Test>(PhantomData).validate_and_prepare(
					Some(1).into(),
					CALL,
					tx,
					s,
					0,
				);
				if f {
					assert!(r.is_err())
				} else {
					assert!(r.is_ok())
				}
			};

			reset_check_weight(&normal, normal_len_limit - 1, false);
			reset_check_weight(&normal, normal_len_limit, false);
			reset_check_weight(&normal, normal_len_limit + 1, true);

			// Operational ones don't have this limit.
			let op = DispatchInfo {
				call_weight: Weight::zero(),
				extension_weight: Weight::zero(),
				class: DispatchClass::Operational,
				pays_fee: Pays::Yes,
			};
			let operational_limit =
				*<Test as Config>::BlockLength::get().max.get(DispatchClass::Operational) as usize;
			reset_check_weight(&op, normal_len_limit, false);
			reset_check_weight(&op, normal_len_limit + 100, false);
			reset_check_weight(&op, operational_limit, false);
			reset_check_weight(&op, operational_limit + 1, true);
		})
	}

	#[test]
	fn signed_ext_check_weight_works_normal_tx() {
		new_test_ext().execute_with(|| {
			let normal_limit = normal_weight_limit();
			let small =
				DispatchInfo { call_weight: Weight::from_parts(100, 0), ..Default::default() };
			let base_extrinsic = block_weights().get(DispatchClass::Normal).base_extrinsic;
			let medium =
				DispatchInfo { call_weight: normal_limit - base_extrinsic, ..Default::default() };
			let big = DispatchInfo {
				call_weight: normal_limit - base_extrinsic + Weight::from_parts(1, 0),
				..Default::default()
			};
			let len = 0_usize;

			let reset_check_weight = |i, f, s| {
				BlockWeight::<Test>::mutate(|current_weight| {
					current_weight.set(s, DispatchClass::Normal)
				});
				let r = CheckWeight::<Test>(PhantomData).validate_and_prepare(
					Some(1).into(),
					CALL,
					i,
					len,
					0,
				);
				if f {
					assert!(r.is_err())
				} else {
					assert!(r.is_ok())
				}
			};

			reset_check_weight(&small, false, Weight::zero());
			reset_check_weight(&medium, false, Weight::zero());
			reset_check_weight(&big, true, Weight::from_parts(1, 0));
		})
	}

	#[test]
	fn signed_ext_check_weight_refund_works() {
		new_test_ext().execute_with(|| {
			// This is half of the max block weight
			let info =
				DispatchInfo { call_weight: Weight::from_parts(512, 0), ..Default::default() };
			let post_info = PostDispatchInfo {
				actual_weight: Some(Weight::from_parts(128, 0)),
				pays_fee: Default::default(),
			};
			let len = 0_usize;
			let base_extrinsic = block_weights().get(DispatchClass::Normal).base_extrinsic;

			// We allow 75% for normal transaction, so we put 25% - extrinsic base weight
			BlockWeight::<Test>::mutate(|current_weight| {
				current_weight.set(Weight::zero(), DispatchClass::Mandatory);
				current_weight
					.set(Weight::from_parts(256, 0) - base_extrinsic, DispatchClass::Normal);
			});

			let pre = CheckWeight::<Test>(PhantomData)
				.validate_and_prepare(Some(1).into(), CALL, &info, len, 0)
				.unwrap()
				.0;
			assert_eq!(
				BlockWeight::<Test>::get().total(),
				info.total_weight() + Weight::from_parts(256, 0)
			);

			assert_ok!(<CheckWeight<Test> as TransactionExtension<
				<Test as Config>::RuntimeCall,
			>>::post_dispatch_details(pre, &info, &post_info, len, &Ok(())));
			assert_eq!(
				BlockWeight::<Test>::get().total(),
				post_info.actual_weight.unwrap() + Weight::from_parts(256, 0)
			);
		})
	}

	#[test]
	fn base_extrinsic_weight_grows_with_the_length() {
		new_test_ext().execute_with(|| {
			for class in DispatchClass::all() {
				let base_extrinsic = block_weights().get(*class).base_extrinsic;

				DecodeRefTimePerByte::set(0);
				assert_eq!(System::base_extrinsic_weight(*class, 10), base_extrinsic);

				DecodeRefTimePerByte::set(3);
				assert_eq!(System::base_extrinsic_weight(*class, 0), base_extrinsic);
				assert_eq!(
					System::base_extrinsic_weight(*class, 10),
					base_extrinsic + Weight::from_parts(30, 0)
				);
			}
			assert_eq!(System::decode_extrinsic_weight(10), Weight::from_parts(30, 0));
			// The length is capped at `u32::MAX`.
			assert_eq!(
				System::decode_extrinsic_weight(usize::MAX),
				Weight::from_parts(3 * u32::MAX as u64, 0)
			);
		})
	}

	#[test]
	fn decode_weight_is_booked_for_every_class_and_not_refunded() {
		for class in DispatchClass::all() {
			new_test_ext().execute_with(|| {
				DecodeRefTimePerByte::set(2);
				// Without the weight of the block itself.
				BlockWeight::<Test>::kill();
				let info = DispatchInfo {
					call_weight: Weight::from_parts(512, 0),
					class: *class,
					..Default::default()
				};
				// The call reports no weight used.
				let post_info = PostDispatchInfo {
					actual_weight: Some(Weight::zero()),
					pays_fee: Default::default(),
				};
				let len = 20_usize;
				// The base weight, 2 per byte, and the length as proof size.
				let without_call =
					block_weights().get(*class).base_extrinsic + Weight::from_parts(40, 20);

				let pre = CheckWeight::<Test>(PhantomData)
					.validate_and_prepare(Some(1).into(), CALL, &info, len, 0)
					.unwrap()
					.0;
				assert_eq!(
					*BlockWeight::<Test>::get().get(*class),
					info.total_weight() + without_call
				);

				assert_ok!(<CheckWeight<Test> as TransactionExtension<
					<Test as Config>::RuntimeCall,
				>>::post_dispatch_details(pre, &info, &post_info, len, &Ok(())));
				assert_eq!(*BlockWeight::<Test>::get().get(*class), without_call);
			});
		}
	}

	#[test]
	fn base_and_decode_weight_count_towards_the_maximum_extrinsic_weight() {
		new_test_ext().execute_with(|| {
			DecodeRefTimePerByte::set(2);
			let len = 20_usize;

			for class in DispatchClass::non_mandatory() {
				let weights = block_weights();
				let weights = weights.get(*class);
				// The limit minus the base weight, 2 per byte and the length as proof size.
				let call_weight = weights.max_extrinsic.unwrap() -
					weights.base_extrinsic -
					Weight::from_parts(40, 20);
				let info =
					|call_weight| DispatchInfo { call_weight, class: *class, ..Default::default() };

				assert_ok!(CheckWeight::<Test>::do_validate(&info(call_weight), len));
				assert_err!(
					CheckWeight::<Test>::do_validate(
						&info(call_weight + Weight::from_parts(1, 0)),
						len
					),
					InvalidTransaction::ExhaustsResources
				);
				// One more byte adds its decode weight.
				assert_err!(
					CheckWeight::<Test>::do_validate(&info(call_weight), len + 1),
					InvalidTransaction::ExhaustsResources
				);
			}
		})
	}

	#[test]
	fn extrinsic_too_long_for_the_maximum_extrinsic_weight_is_rejected() {
		new_test_ext().execute_with(|| {
			let weights = block_weights();
			let weights = weights.get(DispatchClass::Normal);
			let max_call_weight = weights.max_extrinsic.unwrap() - weights.base_extrinsic;
			let len = 20_usize;
			// Fits on its own, but not with 2 more for each of the 20 bytes.
			let info = DispatchInfo {
				call_weight: max_call_weight.set_proof_size(0) - Weight::from_parts(39, 0),
				..Default::default()
			};

			assert_ok!(CheckWeight::<Test>::do_validate(&info, len));

			DecodeRefTimePerByte::set(2);
			assert_err!(
				CheckWeight::<Test>::do_validate(&info, len),
				InvalidTransaction::ExhaustsResources
			);

			DecodeRefTimePerByte::set(1);
			assert_ok!(CheckWeight::<Test>::do_validate(&info, len));
		})
	}

	/// An operational call with `code`, and the length of an extrinsic 20 bytes longer than the
	/// code.
	fn call_with_code(
		call: impl FnOnce(Vec<u8>) -> crate::Call<Test>,
		code_len: usize,
	) -> (<Test as Config>::RuntimeCall, DispatchInfo, usize) {
		let info = DispatchInfo {
			call_weight: Weight::from_parts(100, 0),
			class: DispatchClass::Operational,
			..Default::default()
		};
		(call(vec![0; code_len]).into(), info, code_len + 20)
	}

	#[test]
	fn authorized_upgrade_is_not_charged_for_decoding_its_code() {
		let (upgrade, info, len) =
			call_with_code(|code| crate::Call::apply_authorized_upgrade { code }, 100);
		// The base weight, 2 for each of the 20 bytes that are not code, and the whole length as
		// proof size.
		let booked = info.total_weight() +
			block_weights().get(DispatchClass::Operational).base_extrinsic +
			Weight::from_parts(40, 120);

		new_test_ext().execute_with(|| {
			DecodeRefTimePerByte::set(2);
			BlockWeight::<Test>::kill();
			let block_size = System::block_size();

			assert_ok!(CheckWeight::<Test>(PhantomData).validate_and_prepare(
				Some(1).into(),
				&upgrade,
				&info,
				len,
				0
			));
			assert_eq!(*BlockWeight::<Test>::get().get(DispatchClass::Operational), booked);
			assert_eq!(System::block_size(), block_size + len as u32);
		});

		new_test_ext().execute_with(|| {
			DecodeRefTimePerByte::set(2);
			BlockWeight::<Test>::kill();

			assert_ok!(<CheckWeight<Test> as TransactionExtension<
				<Test as Config>::RuntimeCall,
			>>::bare_validate_and_prepare(&upgrade, &info, len));
			assert_eq!(*BlockWeight::<Test>::get().get(DispatchClass::Operational), booked);
		});
	}

	#[test]
	fn authorized_upgrade_fits_where_its_length_would_not() {
		new_test_ext().execute_with(|| {
			// 2 for each of the 1044 bytes is more than the maximum extrinsic weight.
			DecodeRefTimePerByte::set(2);
			let (upgrade, info, len) =
				call_with_code(|code| crate::Call::apply_authorized_upgrade { code }, 1024);
			let (remark, ..) = call_with_code(|remark| crate::Call::remark { remark }, 1024);

			assert_err!(
				CheckWeight::<Test>(PhantomData)
					.validate_and_prepare(Some(1).into(), &remark, &info, len, 0)
					.map(|_| ()),
				InvalidTransaction::ExhaustsResources
			);
			assert_err!(
				<CheckWeight<Test> as TransactionExtension<<Test as Config>::RuntimeCall>>::bare_validate(
					&remark, &info, len
				),
				InvalidTransaction::ExhaustsResources
			);

			assert_ok!(<CheckWeight<Test> as TransactionExtension<
				<Test as Config>::RuntimeCall,
			>>::bare_validate(&upgrade, &info, len));
			assert_ok!(CheckWeight::<Test>(PhantomData).validate_and_prepare(
				Some(1).into(),
				&upgrade,
				&info,
				len,
				0
			));
		})
	}

	#[test]
	fn set_code_is_charged_for_its_whole_length() {
		new_test_ext().execute_with(|| {
			DecodeRefTimePerByte::set(2);
			BlockWeight::<Test>::kill();
			let (set_code, info, len) = call_with_code(|code| crate::Call::set_code { code }, 100);

			assert_ok!(CheckWeight::<Test>(PhantomData).validate_and_prepare(
				Some(1).into(),
				&set_code,
				&info,
				len,
				0
			));
			// The base weight, 2 for each of the 120 bytes, and the length as proof size.
			assert_eq!(
				*BlockWeight::<Test>::get().get(DispatchClass::Operational),
				info.total_weight() +
					block_weights().get(DispatchClass::Operational).base_extrinsic +
					Weight::from_parts(240, 120)
			);
		})
	}

	#[test]
	fn signed_ext_check_weight_actual_weight_higher_than_max_is_capped() {
		new_test_ext().execute_with(|| {
			let info =
				DispatchInfo { call_weight: Weight::from_parts(512, 0), ..Default::default() };
			let post_info = PostDispatchInfo {
				actual_weight: Some(Weight::from_parts(700, 0)),
				pays_fee: Default::default(),
			};
			let len = 0_usize;

			BlockWeight::<Test>::mutate(|current_weight| {
				current_weight.set(Weight::zero(), DispatchClass::Mandatory);
				current_weight.set(Weight::from_parts(128, 0), DispatchClass::Normal);
			});

			let pre = CheckWeight::<Test>(PhantomData)
				.validate_and_prepare(Some(1).into(), CALL, &info, len, 0)
				.unwrap()
				.0;
			assert_eq!(
				BlockWeight::<Test>::get().total(),
				info.total_weight() +
					Weight::from_parts(128, 0) +
					block_weights().get(DispatchClass::Normal).base_extrinsic,
			);

			assert_ok!(<CheckWeight<Test> as TransactionExtension<
				<Test as Config>::RuntimeCall,
			>>::post_dispatch_details(pre, &info, &post_info, len, &Ok(())));
			assert_eq!(
				BlockWeight::<Test>::get().total(),
				info.total_weight() +
					Weight::from_parts(128, 0) +
					block_weights().get(DispatchClass::Normal).base_extrinsic,
			);
		})
	}

	#[test]
	fn extrinsic_already_refunded_more_precisely() {
		new_test_ext().execute_with(|| {
			// This is half of the max block weight
			let info =
				DispatchInfo { call_weight: Weight::from_parts(512, 0), ..Default::default() };
			let post_info = PostDispatchInfo {
				actual_weight: Some(Weight::from_parts(128, 0)),
				pays_fee: Default::default(),
			};
			let prior_block_weight = Weight::from_parts(64, 0);
			let accurate_refund = Weight::from_parts(510, 0);
			let len = 0_usize;
			let base_extrinsic = block_weights().get(DispatchClass::Normal).base_extrinsic;

			// Set initial info
			BlockWeight::<Test>::mutate(|current_weight| {
				current_weight.set(Weight::zero(), DispatchClass::Mandatory);
				current_weight.set(prior_block_weight, DispatchClass::Normal);
			});

			// Validate and prepare extrinsic
			let pre = CheckWeight::<Test>(PhantomData)
				.validate_and_prepare(Some(1).into(), CALL, &info, len, 0)
				.unwrap()
				.0;

			assert_eq!(
				BlockWeight::<Test>::get().total(),
				info.total_weight() + prior_block_weight + base_extrinsic
			);

			// Refund more accurately than the benchmark
			BlockWeight::<Test>::mutate(|current_weight| {
				current_weight.reduce(accurate_refund, DispatchClass::Normal);
			});
			crate::ExtrinsicWeightReclaimed::<Test>::put(accurate_refund);

			// Do the post dispatch
			assert_ok!(<CheckWeight<Test> as TransactionExtension<
				<Test as Config>::RuntimeCall,
			>>::post_dispatch_details(pre, &info, &post_info, len, &Ok(())));

			// Ensure the accurate refund is used
			assert_eq!(crate::ExtrinsicWeightReclaimed::<Test>::get(), accurate_refund);
			assert_eq!(
				BlockWeight::<Test>::get().total(),
				info.total_weight() - accurate_refund + prior_block_weight + base_extrinsic
			);
		})
	}

	#[test]
	fn extrinsic_already_refunded_less_precisely() {
		new_test_ext().execute_with(|| {
			// This is half of the max block weight
			let info =
				DispatchInfo { call_weight: Weight::from_parts(512, 0), ..Default::default() };
			let post_info = PostDispatchInfo {
				actual_weight: Some(Weight::from_parts(128, 0)),
				pays_fee: Default::default(),
			};
			let prior_block_weight = Weight::from_parts(64, 0);
			let inaccurate_refund = Weight::from_parts(110, 0);
			let len = 0_usize;
			let base_extrinsic = block_weights().get(DispatchClass::Normal).base_extrinsic;

			// Set initial info
			BlockWeight::<Test>::mutate(|current_weight| {
				current_weight.set(Weight::zero(), DispatchClass::Mandatory);
				current_weight.set(prior_block_weight, DispatchClass::Normal);
			});

			// Validate and prepare extrinsic
			let pre = CheckWeight::<Test>(PhantomData)
				.validate_and_prepare(Some(1).into(), CALL, &info, len, 0)
				.unwrap()
				.0;

			let expected = info.total_weight() + prior_block_weight + base_extrinsic;
			assert_eq!(expected, BlockWeight::<Test>::get().total());
			assert_eq!(
				RuntimeBlockWeights::get().max_block - expected,
				System::remaining_block_weight().remaining()
			);

			// Refund less accurately than the benchmark
			BlockWeight::<Test>::mutate(|current_weight| {
				current_weight.reduce(inaccurate_refund, DispatchClass::Normal);
			});
			crate::ExtrinsicWeightReclaimed::<Test>::put(inaccurate_refund);

			// Do the post dispatch
			assert_ok!(<CheckWeight<Test> as TransactionExtension<
				<Test as Config>::RuntimeCall,
			>>::post_dispatch_details(pre, &info, &post_info, len, &Ok(())));

			// Ensure the accurate refund from benchmark is used
			assert_eq!(
				crate::ExtrinsicWeightReclaimed::<Test>::get(),
				post_info.calc_unspent(&info)
			);
			let expected = post_info.actual_weight.unwrap() + prior_block_weight + base_extrinsic;
			assert_eq!(expected, BlockWeight::<Test>::get().total());
			assert_eq!(
				RuntimeBlockWeights::get().max_block - expected,
				System::remaining_block_weight().remaining()
			);
		})
	}

	#[test]
	fn zero_weight_extrinsic_still_has_base_weight() {
		new_test_ext().execute_with(|| {
			let weights = block_weights();
			let free = DispatchInfo { call_weight: Weight::zero(), ..Default::default() };
			let len = 0_usize;

			// Initial weight from `weights.base_block`
			assert_eq!(System::block_weight().total(), weights.base_block);
			assert_ok!(CheckWeight::<Test>(PhantomData).validate_and_prepare(
				Some(1).into(),
				CALL,
				&free,
				len,
				0,
			));
			assert_eq!(
				System::block_weight().total(),
				weights.get(DispatchClass::Normal).base_extrinsic + weights.base_block
			);
		})
	}

	#[test]
	fn normal_and_mandatory_tracked_separately() {
		new_test_ext().execute_with(|| {
			// Max block is 1024
			// Max normal is 768 (75%)
			// Max mandatory is unlimited
			let max_normal =
				DispatchInfo { call_weight: Weight::from_parts(753, 0), ..Default::default() };
			let mandatory = DispatchInfo {
				call_weight: Weight::from_parts(1019, 0),
				class: DispatchClass::Mandatory,
				..Default::default()
			};

			let len = 0_usize;

			let next_len = CheckWeight::<Test>::check_block_length(&max_normal, len).unwrap();
			assert_ok!(CheckWeight::<Test>::do_prepare(&max_normal, len, next_len));
			assert_eq!(System::block_weight().total(), Weight::from_parts(768, 0));
			let next_len = CheckWeight::<Test>::check_block_length(&mandatory, len).unwrap();
			assert_ok!(CheckWeight::<Test>::do_prepare(&mandatory, len, next_len));
			assert_eq!(block_weight_limit(), Weight::from_parts(1024, u64::MAX));
			assert_eq!(System::block_weight().total(), Weight::from_parts(1024 + 768, 0));
			assert_eq!(CheckWeight::<Test>::check_extrinsic_weight(&mandatory, len), Ok(()));
		});
	}

	#[test]
	fn no_max_total_should_still_be_limited_by_max_block() {
		// given
		let maximum_weight = BlockWeights::builder()
			.base_block(Weight::zero())
			.for_class(DispatchClass::non_mandatory(), |w| {
				w.base_extrinsic = Weight::zero();
				w.max_total = Some(Weight::from_parts(20, u64::MAX));
			})
			.for_class(DispatchClass::Mandatory, |w| {
				w.base_extrinsic = Weight::zero();
				w.reserved = Some(Weight::from_parts(5, u64::MAX));
				w.max_total = None;
			})
			.build_or_panic();
		let all_weight = crate::ConsumedWeight::new(|class| match class {
			DispatchClass::Normal => Weight::from_parts(10, 0),
			DispatchClass::Operational => Weight::from_parts(10, 0),
			DispatchClass::Mandatory => Weight::zero(),
		});
		assert_eq!(maximum_weight.max_block, all_weight.total().set_proof_size(u64::MAX));

		// fits into reserved
		let mandatory1 = DispatchInfo {
			call_weight: Weight::from_parts(5, 0),
			class: DispatchClass::Mandatory,
			..Default::default()
		};
		// does not fit into reserved and the block is full.
		let mandatory2 = DispatchInfo {
			call_weight: Weight::from_parts(6, 0),
			class: DispatchClass::Mandatory,
			..Default::default()
		};

		// when
		assert_ok!(calculate_consumed_weight::<Test>(
			&maximum_weight,
			all_weight.clone(),
			&mandatory1,
			0
		));
		assert_err!(
			calculate_consumed_weight::<Test>(&maximum_weight, all_weight, &mandatory2, 0),
			InvalidTransaction::ExhaustsResources
		);
	}

	#[test]
	fn check_extrinsic_proof_weight_includes_length() {
		new_test_ext().execute_with(|| {
			// Test that check_extrinsic_weight properly includes length in proof size check
			let weights = block_weights();
			let weights = weights.get(DispatchClass::Normal);
			// The most the call may weigh: the limit without the base weight.
			let max_extrinsic = weights.max_extrinsic.unwrap() - weights.base_extrinsic;

			let max_proof_size = max_extrinsic.proof_size() as usize;
			// Extrinsic weight that fits without length
			let info = DispatchInfo {
				call_weight: max_extrinsic.set_proof_size(0),
				class: DispatchClass::Normal,
				..Default::default()
			};

			// With zero length, should succeed
			assert_ok!(CheckWeight::<Test>::check_extrinsic_weight(&info, 0));

			// With small length, should succeed
			assert_ok!(CheckWeight::<Test>::check_extrinsic_weight(&info, 100));

			// With small length, should succeed
			assert_ok!(CheckWeight::<Test>::check_extrinsic_weight(&info, max_proof_size));

			// One byte above limit, should fail
			assert_err!(
				CheckWeight::<Test>::check_extrinsic_weight(&info, max_proof_size + 1),
				InvalidTransaction::ExhaustsResources
			);

			// Now test an extrinsic that's at the limit for proof size
			let info_at_limit = DispatchInfo {
				call_weight: max_extrinsic,
				class: DispatchClass::Normal,
				..Default::default()
			};

			// At limit with zero length should succeed
			assert_ok!(CheckWeight::<Test>::check_extrinsic_weight(&info_at_limit, 0));

			// Over limit when length is added should fail
			assert_err!(
				CheckWeight::<Test>::check_extrinsic_weight(&info_at_limit, 1),
				InvalidTransaction::ExhaustsResources
			);

			// Test with very large length (near usize::MAX on 32-bit systems)
			let info_zero = DispatchInfo {
				call_weight: Weight::zero(),
				class: DispatchClass::Normal,
				..Default::default()
			};
			// Should handle large lengths gracefully via saturating conversion
			let large_len = usize::MAX;

			// Weight proof size should equal u64::MAX (initial zero + u64::MAX)
			let result = CheckWeight::<Test>::check_extrinsic_weight(&info_zero, large_len);
			// This should fail because u64::MAX proof size exceeds limits
			assert_err!(result, InvalidTransaction::ExhaustsResources);

			// Test with very large length
			let info_with_minimal_proof_size = DispatchInfo {
				call_weight: Weight::from_parts(0, 10),
				class: DispatchClass::Normal,
				..Default::default()
			};

			// Weight proof size saturates at u64::MAX (initial 10 + u64::MAX)
			let result = CheckWeight::<Test>::check_extrinsic_weight(
				&info_with_minimal_proof_size,
				large_len,
			);
			// This should fail because u64::MAX proof size exceeds limits
			assert_err!(result, InvalidTransaction::ExhaustsResources);
		});
	}

	#[test]
	fn proof_size_includes_length() {
		let maximum_weight = BlockWeights::builder()
			.base_block(Weight::zero())
			.for_class(DispatchClass::non_mandatory(), |w| {
				w.base_extrinsic = Weight::zero();
				w.max_total = Some(Weight::from_parts(20, 1000));
			})
			.for_class(DispatchClass::Mandatory, |w| {
				w.base_extrinsic = Weight::zero();
				w.max_total = Some(Weight::from_parts(20, 1000));
			})
			.build_or_panic();
		let all_weight = crate::ConsumedWeight::new(|class| match class {
			DispatchClass::Normal => Weight::from_parts(5, 0),
			DispatchClass::Operational => Weight::from_parts(5, 0),
			DispatchClass::Mandatory => Weight::from_parts(0, 0),
		});

		let normal = DispatchInfo {
			call_weight: Weight::from_parts(5, 0),
			class: DispatchClass::Normal,
			..Default::default()
		};

		let mandatory = DispatchInfo {
			call_weight: Weight::from_parts(5, 0),
			class: DispatchClass::Mandatory,
			..Default::default()
		};

		// Using 0 length extrinsics.
		let consumed =
			calculate_consumed_weight::<Test>(&maximum_weight, all_weight.clone(), &normal, 0)
				.unwrap();

		assert_eq!(consumed.total().saturating_sub(all_weight.total()), normal.total_weight());

		let consumed =
			calculate_consumed_weight::<Test>(&maximum_weight, all_weight.clone(), &mandatory, 0)
				.unwrap();
		assert_eq!(consumed.total().saturating_sub(all_weight.total()), mandatory.total_weight());

		// Using non zero length extrinsics.
		let consumed =
			calculate_consumed_weight::<Test>(&maximum_weight, all_weight.clone(), &normal, 100)
				.unwrap();
		// Must account for the len in the proof size
		assert_eq!(
			consumed.total().saturating_sub(all_weight.total()),
			normal.total_weight().add_proof_size(100)
		);

		let consumed =
			calculate_consumed_weight::<Test>(&maximum_weight, all_weight.clone(), &mandatory, 100)
				.unwrap();
		// Must account for the len in the proof size
		assert_eq!(
			consumed.total().saturating_sub(all_weight.total()),
			mandatory.total_weight().add_proof_size(100)
		);

		// Using oversized zero length extrinsics.
		let consumed =
			calculate_consumed_weight::<Test>(&maximum_weight, all_weight.clone(), &normal, 2000);
		// errors out
		assert_eq!(consumed, Err(InvalidTransaction::ExhaustsResources.into()));

		// Using oversized zero length extrinsics.
		let consumed = calculate_consumed_weight::<Test>(
			&maximum_weight,
			all_weight.clone(),
			&mandatory,
			2000,
		);
		// errors out
		assert_eq!(consumed, Err(InvalidTransaction::ExhaustsResources.into()));
	}
}
