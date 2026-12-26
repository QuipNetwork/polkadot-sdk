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

//! Benchmarks for `pallet-registrar-relay`.

use super::*;
use frame_benchmarking::v2::*;
use frame_support::traits::Get;
use frame_system::RawOrigin;
// The registry refuses smaller code, and both upgrade benchmarks go through it.
use polkadot_primitives::MIN_CODE_SIZE;
use registrar_primitives::{MessageToRelay, MessageToRelayV1, ParaRequest, ParaRequestV1};
use sp_runtime::traits::{BlakeTwo256, Hash, Saturating};

/// A para id no benchmark setup will collide on.
const PARA_ID: ParaId = 4_242;

fn code_of(len: u32) -> Vec<u8> {
	alloc::vec![1u8; len as usize]
}

/// Park a pending registration for `PARA_ID` expecting exactly `code`.
///
/// Written straight to storage rather than pushed through [`Pallet::receive`]: going through the
/// call would put the whole range at the mercy of whatever minimum code size the configured
/// [`ParachainRegistrar`] enforces, and `c = 0` would fail setup instead of measuring anything.
fn park<T: Config>(code: &[u8]) -> Result<(), BenchmarkError> {
	let genesis_head = alloc::vec![2u8; T::MaxHeadDataSize::get() as usize];
	let pending = PendingRegistration {
		message_id: 0,
		manager: account("manager", 0, 0),
		genesis_head: genesis_head.try_into().map_err(|_| "head data exceeds its own bound")?,
		code_hash: BlakeTwo256::hash(code),
		code_len: code.len() as u32,
	};

	PendingRegistrations::<T>::insert(PARA_ID, pending);
	Ok(())
}

/// Register `PARA_ID` and authorize a code upgrade for it expecting exactly `code`.
fn authorize<T: Config>(code: &[u8]) -> Result<(), BenchmarkError> {
	T::Registrar::setup_worst_case_code_upgrade(PARA_ID)?;
	let expire_at =
		frame_system::Pallet::<T>::block_number().saturating_add(T::CodeUpgradeValidPeriod::get());
	PendingCodeUpgrades::<T>::insert(
		PARA_ID,
		PendingCodeUpgrade {
			message_id: 0,
			code_hash: BlakeTwo256::hash(code),
			code_len: code.len() as u32,
			expire_at,
		},
	);
	Ok(())
}

#[benchmarks]
mod benchmarks {
	use super::*;

	/// Accepting a registration request. Dominated by writing the head data.
	#[benchmark]
	fn receive_register(h: Linear<0, { T::MaxHeadDataSize::get() }>) -> Result<(), BenchmarkError> {
		let manager: T::AccountId = account("manager", 0, 0);
		let code = code_of(T::MaxCodeSize::get());
		let message = MessageToRelay::V1(MessageToRelayV1::Register {
			para_id: PARA_ID,
			message_id: 0,
			manager,
			genesis_head: alloc::vec![2u8; h as usize],
			code_hash: BlakeTwo256::hash(&code),
			code_len: code.len() as u32,
		});

		#[extrinsic_call]
		receive(RawOrigin::Root, message);

		assert!(PendingRegistrations::<T>::contains_key(PARA_ID));
		Ok(())
	}

	/// Uploading the validation code. Dominated by hashing and onboarding the blob.
	#[benchmark]
	fn apply_authorized_code(
		c: Linear<0, { T::MaxCodeSize::get() }>,
	) -> Result<(), BenchmarkError> {
		let code = code_of(c);
		park::<T>(&code)?;

		#[extrinsic_call]
		_(RawOrigin::Authorized, PARA_ID, code);

		assert!(!PendingRegistrations::<T>::contains_key(PARA_ID));
		Ok(())
	}

	/// Deciding whether an unsigned `apply_authorized_code` may enter the pool.
	///
	/// This runs on every node for every candidate transaction, so it is the number that keeps
	/// the free call from being a cheap way to make everyone hash megabytes.
	#[benchmark]
	fn authorize_apply_authorized_code(
		c: Linear<0, { T::MaxCodeSize::get() }>,
	) -> Result<(), BenchmarkError> {
		let code = code_of(c);
		park::<T>(&code)?;
		let call = Call::<T>::apply_authorized_code { para_id: PARA_ID, validation_code: code };

		#[block]
		{
			use frame_support::pallet_prelude::Authorize;
			call.authorize(sp_runtime::transaction_validity::TransactionSource::External)
				.ok_or("call must give some authorization")??;
		}

		Ok(())
	}

	/// Dropping an authorization. The worst case carries the largest head data, since that is what
	/// the entry being removed holds.
	#[benchmark]
	fn receive_cancel_registration() -> Result<(), BenchmarkError> {
		park::<T>(&code_of(T::MaxCodeSize::get()))?;
		let message = MessageToRelay::V1(MessageToRelayV1::CancelRegistration {
			para_id: PARA_ID,
			message_id: 0,
		});

		#[extrinsic_call]
		receive(RawOrigin::Root, message);

		assert!(!PendingRegistrations::<T>::contains_key(PARA_ID));
		Ok(())
	}

	/// Authorizing a code upgrade. One look at the registry, one write, one report.
	#[benchmark]
	fn receive_authorize_code_upgrade() -> Result<(), BenchmarkError> {
		T::Registrar::setup_worst_case_code_upgrade(PARA_ID)?;
		let code = code_of(T::MaxCodeSize::get());
		let message = MessageToRelay::V1(MessageToRelayV1::AuthorizeCodeUpgrade {
			para_id: PARA_ID,
			message_id: 0,
			code_hash: BlakeTwo256::hash(&code),
			code_len: code.len() as u32,
		});

		#[extrinsic_call]
		receive(RawOrigin::Root, message);

		assert!(PendingCodeUpgrades::<T>::contains_key(PARA_ID));
		Ok(())
	}

	/// Uploading the new validation code. Dominated by hashing and scheduling the blob.
	#[benchmark]
	fn apply_authorized_code_upgrade(
		c: Linear<{ MIN_CODE_SIZE }, { T::MaxCodeSize::get() }>,
	) -> Result<(), BenchmarkError> {
		let code = code_of(c);
		authorize::<T>(&code)?;

		#[extrinsic_call]
		_(RawOrigin::Authorized, PARA_ID, code);

		assert!(!PendingCodeUpgrades::<T>::contains_key(PARA_ID));
		Ok(())
	}

	/// Deciding whether an unsigned `apply_authorized_code_upgrade` may enter the pool.
	#[benchmark]
	fn authorize_apply_authorized_code_upgrade(
		c: Linear<{ MIN_CODE_SIZE }, { T::MaxCodeSize::get() }>,
	) -> Result<(), BenchmarkError> {
		let code = code_of(c);
		authorize::<T>(&code)?;
		let call =
			Call::<T>::apply_authorized_code_upgrade { para_id: PARA_ID, validation_code: code };

		#[block]
		{
			use frame_support::pallet_prelude::Authorize;
			call.authorize(sp_runtime::transaction_validity::TransactionSource::External)
				.ok_or("call must give some authorization")??;
		}

		Ok(())
	}

	/// Telling the parachain a para produced its first head.
	#[benchmark]
	fn on_new_head() {
		AwaitingFirstHead::<T>::insert(PARA_ID, ());

		#[block]
		{
			<Pallet<T> as OnNewHead>::on_new_head(PARA_ID.into(), &HeadData(alloc::vec![]));
		}

		assert!(!AwaitingFirstHead::<T>::contains_key(PARA_ID));
	}

	/// A later head, where the first one has already been reported.
	#[benchmark]
	fn on_new_head_already_noted() {
		#[block]
		{
			<Pallet<T> as OnNewHead>::on_new_head(PARA_ID.into(), &HeadData(alloc::vec![]));
		}
	}

	/// Dropping a para from the registry, which is where the whole cost of this sits.
	#[benchmark]
	fn receive_deregister() -> Result<(), BenchmarkError> {
		T::Registrar::setup_worst_case_deregister(PARA_ID)?;
		AwaitingFirstHead::<T>::insert(PARA_ID, ());
		let message =
			MessageToRelay::V1(MessageToRelayV1::Deregister { para_id: PARA_ID, message_id: 0 });

		#[extrinsic_call]
		receive(RawOrigin::Root, message);

		assert!(!AwaitingFirstHead::<T>::contains_key(PARA_ID));
		Ok(())
	}

	/// Setting a head. Dominated by the head data.
	#[benchmark]
	fn receive_set_current_head(
		h: Linear<0, { T::MaxHeadDataSize::get() }>,
	) -> Result<(), BenchmarkError> {
		// Any registered para will do; this is the only registry setup the trait offers.
		T::Registrar::setup_worst_case_deregister(PARA_ID)?;
		let message = MessageToRelay::V1(MessageToRelayV1::SetCurrentHead {
			para_id: PARA_ID,
			message_id: 0,
			head: alloc::vec![2u8; h as usize],
		});

		#[extrinsic_call]
		receive(RawOrigin::Root, message);

		frame_system::Pallet::<T>::assert_last_event(
			<T as Config>::RuntimeEvent::from(Event::<T>::HeadUpdated {
				para_id: PARA_ID,
				message_id: 0,
			})
			.into(),
		);
		Ok(())
	}

	/// Relaying a para's request. Setting the head is the worst case: it carries the head data and
	/// is the only request with a check of its own.
	#[benchmark]
	fn relay(h: Linear<0, { T::MaxHeadDataSize::get() }>) -> Result<(), BenchmarkError> {
		let origin =
			T::RelayCallOrigin::try_successful_origin().map_err(|_| BenchmarkError::Weightless)?;
		let para_id: ParaId = T::RelayCallOrigin::ensure_origin(origin.clone())
			.map_err(|_| BenchmarkError::Weightless)?
			.into();
		let request =
			ParaRequest::V1(ParaRequestV1::SetCurrentHead { head: alloc::vec![2u8; h as usize] });

		#[extrinsic_call]
		_(origin as T::RuntimeOrigin, request);

		frame_system::Pallet::<T>::assert_last_event(
			<T as Config>::RuntimeEvent::from(Event::<T>::Relayed { para_id }).into(),
		);
		Ok(())
	}

	/// `on_poll` sending `n` reports the transport refused earlier.
	#[benchmark]
	fn retry_failed_reports(n: Linear<0, { T::MaxFailedReports::get() }>) {
		let report = Report {
			para_id: PARA_ID,
			message_id: u64::MAX,
			kind: ReportKind::CodeUpgrade(Ok(u32::MAX)),
		};
		let reports = alloc::vec![report; n as usize];
		FailedReports::<T>::put(BoundedVec::truncate_from(reports));

		#[block]
		{
			Pallet::<T>::retry_failed_reports(&mut WeightMeter::new());
		}

		assert!(Pallet::<T>::failed_reports_is_empty());
	}

	impl_benchmark_test_suite!(Pallet, crate::mock::new_test_ext(), crate::mock::Test);
}
