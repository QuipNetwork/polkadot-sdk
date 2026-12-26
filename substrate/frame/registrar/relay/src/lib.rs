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

//! # Relay-chain registrar pallet
//!
//! Relay half of the parachain registrar. Runs on the relay chain, applying registrations
//! authorized on a parachain (`pallet-registrar-para`) and driving the relay's legacy `paras`
//! state.
//!
//! ## Two-phase registration
//!
//! Pushing a multi-megabyte validation code through XCM would be wasteful when the parachain can
//! commit to the exact bytes and let anybody upload them here directly, so registration arrives in
//! two pieces:
//!
//! 1. [`Pallet::receive`] takes the parachain's request, which carries the head data plus the hash
//!    and length of the code that is coming, and parks it in [`PendingRegistrations`]. Only
//!    callable by a trusted XCM origin (e.g. the Coretime chain).
//! 2. [`Pallet::apply_authorized_code`] takes the blob itself. It needs no signature: anybody may
//!    push the code, because a pending entry already pins down exactly which bytes are acceptable,
//!    and the parachain has already made the manager pay for them. If the blob matches, the para is
//!    onboarded and the outcome is reported back to the parachain.
//!
//! A registration authorization never times out here. The parachain sends
//! [`MessageToRelayV1::CancelRegistration`] when the manager gives up, this pallet drops the entry
//! and confirms, and the parachain releases the deposit. So the relay chain runs no per-block
//! sweep, and whoever wants the deposit back pays for the round trip. No deposit is taken here.
//!
//! Code upgrade authorizations do lapse instead: no deposit is at stake, and their validity
//! depends on relay-chain state the parachain does not track.
//!
//! ## Deregistration
//!
//! Applied as it arrives and answered once. A para already gone is confirmed, so the parachain's
//! retry after a lost answer settles instead of being refused.
//!
//! ## Locking
//!
//! The relay chain also tells the parachain when a para produces a head, so the chain holding the
//! manager relationship can lock the para. Add this pallet to `paras::Config::OnNewHead`.
//!
//! ## Relaying para requests
//!
//! A para with no channel to the parachain calls [`Pallet::relay`] instead. The request is sent on
//! at once as [`MessageToParaV1::Relayed`], under the para id of the caller's origin, and the
//! parachain decides whether it is allowed.
//!
//! [`Config::RelayCallOrigin`] picks the paras that may call it, so a runtime can keep it closed
//! until the registry has moved to the parachain. How often a para may call it is left to the XCM
//! barrier that lets its message in, such as `AllowUnpaidTransact`.
//!
//! ## Reports
//!
//! A refused report is retried from [`FailedReports`] in `on_poll`, and dropped once that is full.
//!
//! ## Code upgrades
//!
//! [`Pallet::apply_authorized_code_upgrade`] splits the same way, but the authorization does lapse
//! after [`Config::CodeUpgradeValidPeriod`]: whether an upgrade may be scheduled at all depends on
//! relay-chain state that moves on its own. No deposit is involved, so nothing has to be given
//! back and no cancellation round trip exists.
//!
//! ## Runtime requirement
//!
//! `apply_authorized_code` authorizes itself through [`frame_support::pallet_macros::authorize`],
//! so the runtime must carry `frame_system::AuthorizeCall` in its transaction extension pipeline.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use alloc::vec::Vec;
use codec::{Decode, DecodeWithMemTracking, Encode, MaxEncodedLen};
use frame_support::{
	traits::{EnsureOrigin, Get},
	weights::{Weight, WeightMeter},
	BoundedVec,
};
pub use pallet::*;
use polkadot_primitives::{HeadData, Id};
use polkadot_runtime_parachains::paras::OnNewHead;
use registrar_primitives::{
	FailureReason, MessageToPara, MessageToParaV1, MessageToRelay, MessageToRelayV1, Outcome,
	ParaId, ParaRequest, ParaRequestV1, ParachainRegistrar,
};
use scale_info::TypeInfo;
use sp_core::H256;
pub use weights::WeightInfo;

pub mod weights;

const LOG_TARGET: &str = "runtime::registrar-relay";

#[cfg(feature = "runtime-benchmarks")]
mod benchmarking;
#[cfg(test)]
mod mock;
#[cfg(test)]
mod tests;

pub trait SendToPara {
	/// Send `message` to the parachain. `Err(())` means the transport refused it.
	#[allow(clippy::result_unit_err)]
	fn send(message: MessageToPara) -> Result<(), ()>;
}

#[cfg(feature = "std")]
impl SendToPara for () {
	fn send(_message: MessageToPara) -> Result<(), ()> {
		Ok(())
	}
}

/// A registration the parachain has asked for, waiting on its validation code.
#[derive(
	Encode, Decode, DecodeWithMemTracking, Clone, Eq, PartialEq, TypeInfo, MaxEncodedLen, Debug,
)]
#[scale_info(skip_type_params(MaxHeadDataSize))]
pub struct PendingRegistration<AccountId, MaxHeadDataSize: Get<u32>> {
	/// The id of the [`MessageToRelayV1::Register`] that created this entry, echoed back in the
	/// response once the code arrives.
	pub message_id: u64,
	/// The account managing this registration on the parachain.
	pub manager: AccountId,
	/// The genesis head data, held here until the code arrives.
	pub genesis_head: frame_support::BoundedVec<u8, MaxHeadDataSize>,
	/// Blake2-256 hash the validation code must have.
	pub code_hash: H256,
	/// Exact length the validation code must have, as declared by the parachain.
	pub code_len: u32,
}

/// [`PendingRegistration`] as this pallet stores it.
pub type PendingRegistrationOf<T> =
	PendingRegistration<<T as frame_system::Config>::AccountId, <T as Config>::MaxHeadDataSize>;

/// A code upgrade the parachain has authorized, waiting on its validation code.
#[derive(
	Encode, Decode, DecodeWithMemTracking, Clone, Eq, PartialEq, TypeInfo, MaxEncodedLen, Debug,
)]
pub struct PendingCodeUpgrade<BlockNumber> {
	/// The id of the [`MessageToRelayV1::AuthorizeCodeUpgrade`] that created this entry.
	pub message_id: u64,
	/// Blake2-256 hash the validation code must have.
	pub code_hash: H256,
	/// Exact length the validation code must have.
	pub code_len: u32,
	/// The block from which the blob is no longer accepted.
	pub expire_at: BlockNumber,
}

/// A report to the parachain, as [`FailedReports`] stores it.
#[derive(Encode, Decode, Clone, Eq, PartialEq, TypeInfo, MaxEncodedLen, Debug)]
pub struct Report {
	pub para_id: ParaId,
	pub message_id: u64,
	pub kind: ReportKind,
}

/// Which [`MessageToParaV1`] response a [`Report`] becomes, with its outcome.
#[derive(Encode, Decode, Clone, Eq, PartialEq, TypeInfo, MaxEncodedLen, Debug)]
pub enum ReportKind {
	Register(Outcome),
	Cancel(Outcome),
	Deregister(Outcome),
	CodeUpgrade(Result<u32, FailureReason>),
	CodeUpgradeScheduled,
	SetHead(Outcome),
}

impl From<Report> for MessageToPara {
	fn from(Report { para_id, message_id, kind }: Report) -> Self {
		MessageToPara::V1(match kind {
			ReportKind::Register(outcome) => {
				MessageToParaV1::RegisterResponse { para_id, message_id, outcome }
			},
			ReportKind::Cancel(outcome) => {
				MessageToParaV1::CancelResponse { para_id, message_id, outcome }
			},
			ReportKind::Deregister(outcome) => {
				MessageToParaV1::DeregisterResponse { para_id, message_id, outcome }
			},
			ReportKind::CodeUpgrade(outcome) => {
				MessageToParaV1::CodeUpgradeResponse { para_id, message_id, outcome }
			},
			ReportKind::CodeUpgradeScheduled => {
				MessageToParaV1::CodeUpgradeScheduled { para_id, message_id }
			},
			ReportKind::SetHead(outcome) => {
				MessageToParaV1::SetHeadResponse { para_id, message_id, outcome }
			},
		})
	}
}

#[frame_support::pallet]
pub mod pallet {
	use super::*;
	use frame_support::pallet_prelude::*;
	use frame_system::pallet_prelude::*;
	use sp_runtime::traits::{BlakeTwo256, Hash, SaturatedConversion, Saturating};

	#[pallet::config]
	pub trait Config: frame_system::Config {
		/// The overarching event type.
		#[allow(deprecated)]
		type RuntimeEvent: From<Event<Self>> + IsType<<Self as frame_system::Config>::RuntimeEvent>;

		/// A trusted parachain parachain authorized to drive registrations.
		type ParaOrigin: EnsureOrigin<Self::RuntimeOrigin>;

		/// Sends messages to the parachain.
		type SendToPara: SendToPara;

		/// The relay chain's parachain registry.
		type Registrar: ParachainRegistrar<AccountId = Self::AccountId>;

		/// The largest head data this pallet will hold onto while waiting for code.
		///
		/// Should be at least the relay chain's `max_head_data_size`.
		#[pallet::constant]
		type MaxHeadDataSize: Get<u32>;

		/// The largest validation code [`Pallet::apply_authorized_code`] will accept.
		///
		/// Should be at least the relay chain's `max_code_size`.
		#[pallet::constant]
		type MaxCodeSize: Get<u32>;

		/// How many registrations may be waiting on their code at once.
		///
		/// Bounds the head data stored here, where no deposit is held.
		#[pallet::constant]
		type MaxPendingRegistrations: Get<u32>;

		/// How long an authorized code upgrade stays valid for.
		#[pallet::constant]
		type CodeUpgradeValidPeriod: Get<BlockNumberFor<Self>>;

		/// Priority given to a valid code upload in the transaction pool.
		#[pallet::constant]
		type UnsignedPriority: Get<TransactionPriority>;

		/// The paras that may [`Pallet::relay`]. `NeverEnsureOrigin` keeps the call closed.
		type RelayCallOrigin: EnsureOrigin<Self::RuntimeOrigin, Success = Id>;

		/// How many reports the transport refused may wait to be retried.
		#[pallet::constant]
		type MaxFailedReports: Get<u32>;

		/// Weight information for the extrinsics in this pallet.
		type WeightInfo: WeightInfo;
	}

	#[pallet::pallet]
	pub struct Pallet<T>(_);

	/// Registrations waiting on their validation code, by para id.
	///
	/// Counted so [`Config::MaxPendingRegistrations`] can be enforced with a single read.
	#[pallet::storage]
	pub type PendingRegistrations<T: Config> =
		CountedStorageMap<_, Blake2_128Concat, ParaId, PendingRegistrationOf<T>>;

	/// Paras registered here that have not produced their first head yet, by para id.
	#[pallet::storage]
	pub type AwaitingFirstHead<T: Config> = StorageMap<_, Blake2_128Concat, ParaId, ()>;

	/// Code upgrades waiting on their validation code, by para id.
	#[pallet::storage]
	pub type PendingCodeUpgrades<T: Config> =
		StorageMap<_, Blake2_128Concat, ParaId, PendingCodeUpgrade<BlockNumberFor<T>>>;

	/// Reports the transport refused, oldest first, retried in `on_poll`.
	///
	/// Later reports, first-head notes and relayed requests wait behind them, so none overtakes
	/// another.
	#[pallet::storage]
	pub type FailedReports<T: Config> =
		StorageValue<_, BoundedVec<Report, T::MaxFailedReports>, ValueQuery>;

	#[pallet::event]
	#[pallet::generate_deposit(pub(super) fn deposit_event)]
	pub enum Event<T: Config> {
		/// A registration request was accepted and is waiting on its validation code.
		RegistrationPending { para_id: ParaId, message_id: u64, code_hash: H256 },
		/// A registration request was rejected out of hand.
		RegistrationRejected { para_id: ParaId, message_id: u64, reason: FailureReason },
		/// A para was onboarded.
		Registered { para_id: ParaId, message_id: u64, manager: T::AccountId },
		/// An authorization was dropped at the parachain's request.
		AuthorizationCancelled { para_id: ParaId, message_id: u64 },
		/// A cancellation arrived after the para had already been onboarded, and was refused.
		CancellationRefused { para_id: ParaId, message_id: u64 },
		/// A code upgrade was authorized and is waiting on its validation code.
		CodeUpgradePending {
			para_id: ParaId,
			message_id: u64,
			code_hash: H256,
			expire_at: BlockNumberFor<T>,
		},
		/// A code upgrade request was refused.
		CodeUpgradeRejected { para_id: ParaId, message_id: u64, reason: FailureReason },
		/// An authorized code upgrade was scheduled.
		CodeUpgradeApplied { para_id: ParaId, message_id: u64 },
		/// A report could not be sent nor kept for a retry, and was dropped.
		ReportFailed { para_id: ParaId, message_id: u64 },
		/// The transport refused a report, kept in [`FailedReports`] to be retried.
		ReportDeferred { para_id: ParaId, message_id: u64 },
		/// A report from [`FailedReports`] was sent.
		DeferredReportSent { para_id: ParaId, message_id: u64 },
		/// The parachain was told that a para produced its first head.
		HeadNoted { para_id: ParaId },
		/// A para's first head could not be reported to the parachain.
		HeadNoteFailed { para_id: ParaId },
		/// A para was dropped from the registry, or had already left it.
		Deregistered { para_id: ParaId, message_id: u64 },
		/// The registry refused to drop a para.
		DeregistrationRejected { para_id: ParaId, message_id: u64 },
		/// A para's current head was set at the parachain's request.
		HeadUpdated { para_id: ParaId, message_id: u64 },
		/// A head update was refused.
		HeadUpdateRejected { para_id: ParaId, message_id: u64, reason: FailureReason },
		/// A para's request about itself was sent to the parachain.
		Relayed { para_id: ParaId },
	}

	#[pallet::error]
	pub enum Error<T> {
		/// No registration is waiting on code for this para id.
		NothingPending,
		/// The validation code does not match the hash the parachain committed to.
		CodeHashMismatch,
		/// The validation code is not the length the parachain committed to.
		CodeLenMismatch,
		/// The validation code is larger than this pallet will accept.
		CodeTooLarge,
		/// The code upgrade authorization has lapsed.
		AuthorizationExpired,
		/// The registry would refuse this code upgrade right now.
		CannotUpgradeCode,
		/// The transport refused the message, or reports are waiting to be retried.
		SendFailed,
		/// The head data is larger than this pallet will relay.
		HeadDataTooLarge,
	}

	#[pallet::hooks]
	impl<T: Config> Hooks<BlockNumberFor<T>> for Pallet<T> {
		fn on_poll(_: BlockNumberFor<T>, meter: &mut WeightMeter) {
			Self::retry_failed_reports(meter);
		}
	}

	#[pallet::call]
	impl<T: Config> Pallet<T> {
		/// Accept a control-plane message from the parachain's registrar pallet.
		///
		/// The origin is a trusted XCM origin, not a user. A rejected request still returns `Ok`:
		/// failing would roll back the rejection report and leave the parachain holding a deposit
		/// for news that never comes.
		#[pallet::call_index(0)]
		#[pallet::weight(match message {
			MessageToRelay::V1(MessageToRelayV1::Register { genesis_head, .. }) =>
				T::WeightInfo::receive_register(genesis_head.len() as u32),
			MessageToRelay::V1(MessageToRelayV1::CancelRegistration { .. }) =>
				T::WeightInfo::receive_cancel_registration(),
			MessageToRelay::V1(MessageToRelayV1::Deregister { .. }) =>
				T::WeightInfo::receive_deregister(),
			MessageToRelay::V1(MessageToRelayV1::SetCurrentHead { head, .. }) =>
				T::WeightInfo::receive_set_current_head(head.len() as u32),
			MessageToRelay::V1(MessageToRelayV1::AuthorizeCodeUpgrade { .. }) =>
				T::WeightInfo::receive_authorize_code_upgrade(),
		})]
		pub fn receive(
			origin: OriginFor<T>,
			message: MessageToRelay<T::AccountId>,
		) -> DispatchResult {
			T::ParaOrigin::ensure_origin_or_root(origin)?;

			match message {
				MessageToRelay::V1(MessageToRelayV1::Register {
					para_id,
					message_id,
					manager,
					genesis_head,
					code_hash,
					code_len,
				}) => Self::on_register_request(
					para_id,
					message_id,
					manager,
					genesis_head,
					code_hash,
					code_len,
				),
				MessageToRelay::V1(MessageToRelayV1::CancelRegistration {
					para_id,
					message_id,
				}) => Self::on_cancel_request(para_id, message_id),
				MessageToRelay::V1(MessageToRelayV1::Deregister { para_id, message_id }) => {
					Self::on_deregister_request(para_id, message_id)
				},
				MessageToRelay::V1(MessageToRelayV1::AuthorizeCodeUpgrade {
					para_id,
					message_id,
					code_hash,
					code_len,
				}) => Self::on_authorize_code_upgrade_request(
					para_id, message_id, code_hash, code_len,
				),
				MessageToRelay::V1(MessageToRelayV1::SetCurrentHead {
					para_id,
					message_id,
					head,
				}) => Self::on_set_current_head_request(para_id, message_id, head),
			}

			Ok(())
		}

		/// Upload the validation code for a pending authorization, onboarding the para.
		///
		/// Unsigned and free: the pending entry already pins the exact bytes accepted, and the
		/// manager has paid for them on the parachain.
		#[pallet::call_index(1)]
		#[pallet::authorize(Self::authorize_apply_authorized_code)]
		#[pallet::weight_of_authorize(T::WeightInfo::authorize_apply_authorized_code(validation_code.len() as u32))]
		#[pallet::weight(T::WeightInfo::apply_authorized_code(validation_code.len() as u32))]
		pub fn apply_authorized_code(
			origin: OriginFor<T>,
			para_id: ParaId,
			validation_code: Vec<u8>,
		) -> DispatchResultWithPostInfo {
			ensure_authorized(origin)?;

			let pending = Self::validate_pending_code(para_id, &validation_code)?;

			T::Registrar::register(
				pending.manager.clone(),
				para_id,
				pending.genesis_head.into_inner(),
				validation_code,
			)?;
			PendingRegistrations::<T>::remove(para_id);

			let message_id = pending.message_id;
			Self::report(para_id, message_id, ReportKind::Register(Ok(())));
			Self::deposit_event(Event::Registered {
				para_id,
				message_id,
				manager: pending.manager,
			});
			Ok(Pays::No.into())
		}

		/// Upload the validation code for an authorized upgrade, scheduling it.
		///
		/// Needs no signature and pays no fee, for the same reason as
		/// [`Pallet::apply_authorized_code`]: the authorization already fixes the exact bytes.
		#[pallet::call_index(2)]
		#[pallet::authorize(Self::authorize_apply_authorized_code_upgrade)]
		#[pallet::weight_of_authorize(T::WeightInfo::authorize_apply_authorized_code_upgrade(validation_code.len() as u32))]
		#[pallet::weight(T::WeightInfo::apply_authorized_code_upgrade(validation_code.len() as u32))]
		pub fn apply_authorized_code_upgrade(
			origin: OriginFor<T>,
			para_id: ParaId,
			validation_code: Vec<u8>,
		) -> DispatchResultWithPostInfo {
			ensure_authorized(origin)?;

			let pending = Self::validate_pending_upgrade(para_id, &validation_code)?;

			// A refusal here fails the extrinsic and leaves the authorization in place, so the
			// upload can be retried once whatever blocked it clears.
			T::Registrar::schedule_code_upgrade(para_id, validation_code)?;
			PendingCodeUpgrades::<T>::remove(para_id);

			let message_id = pending.message_id;
			Self::report(para_id, message_id, ReportKind::CodeUpgradeScheduled);
			Self::deposit_event(Event::CodeUpgradeApplied { para_id, message_id });
			Ok(Pays::No.into())
		}

		/// Send a para's request about itself to the parachain it has no channel to.
		///
		/// The para id comes from the origin and the parachain checks the request.
		#[pallet::call_index(3)]
		#[pallet::weight(T::WeightInfo::relay(match request {
			ParaRequest::V1(ParaRequestV1::SetCurrentHead { head }) => head.len() as u32,
			_ => 0,
		}))]
		pub fn relay(origin: OriginFor<T>, request: ParaRequest) -> DispatchResult {
			let para_id: ParaId = T::RelayCallOrigin::ensure_origin(origin)?.into();
			let ParaRequest::V1(request) = request;
			if let ParaRequestV1::SetCurrentHead { head } = &request {
				ensure!(
					head.len() <= T::MaxHeadDataSize::get() as usize,
					Error::<T>::HeadDataTooLarge
				);
			}

			// The parachain rejects a request from a para whose registration report is still held.
			ensure!(Self::failed_reports_is_empty(), Error::<T>::SendFailed);
			T::SendToPara::send(MessageToPara::V1(MessageToParaV1::Relayed { para_id, request }))
				.map_err(|()| Error::<T>::SendFailed)?;

			Self::deposit_event(Event::Relayed { para_id });
			Ok(())
		}
	}

	impl<T: Config> Pallet<T> {
		/// Validate an unsigned [`Pallet::apply_authorized_code`], with the same checks as the
		/// dispatch so the pool and the block cannot disagree.
		// `#[pallet::authorize]` passes the call arguments by reference, so the types must mirror
		// the call's exactly; `&[u8]` would not compile.
		#[allow(clippy::ptr_arg)]
		pub fn authorize_apply_authorized_code(
			_source: TransactionSource,
			para_id: &ParaId,
			validation_code: &Vec<u8>,
		) -> TransactionValidityWithRefund {
			let pending = Self::validate_pending_code(*para_id, validation_code)
				.map_err(|e| InvalidTransaction::Custom(Self::err_to_code(e)))?;

			// No longevity bound: an authorization does not expire, so the transaction stays valid
			// until the code is applied or the parachain cancels, and revalidation drops it then.
			let validity = ValidTransaction::with_tag_prefix("RegistrarApplyAuthorizedCode")
				.priority(T::UnsignedPriority::get())
				.and_provides((*para_id, pending.code_hash))
				.propagate(true)
				.build()?;

			Ok((validity, Weight::zero()))
		}

		/// Decide whether an unsigned [`Pallet::apply_authorized_code_upgrade`] may enter the pool
		/// and a block.
		#[allow(clippy::ptr_arg)]
		pub fn authorize_apply_authorized_code_upgrade(
			_source: TransactionSource,
			para_id: &ParaId,
			validation_code: &Vec<u8>,
		) -> TransactionValidityWithRefund {
			let pending = Self::validate_pending_upgrade(*para_id, validation_code)
				.map_err(|e| InvalidTransaction::Custom(Self::err_to_code(e)))?;

			// This one does expire, so it must not outlive the authorization in the pool.
			let now = frame_system::Pallet::<T>::block_number();
			let longevity = pending.expire_at.saturating_sub(now);

			let validity = ValidTransaction::with_tag_prefix("RegistrarApplyCodeUpgrade")
				.priority(T::UnsignedPriority::get())
				.longevity(longevity.try_into().unwrap_or(64))
				.and_provides((*para_id, pending.code_hash))
				.propagate(true)
				.build()?;

			Ok((validity, Weight::zero()))
		}

		/// Apply a registration request from the parachain, accepting or rejecting it.
		fn on_register_request(
			para_id: ParaId,
			message_id: u64,
			manager: T::AccountId,
			genesis_head: Vec<u8>,
			code_hash: H256,
			code_len: u32,
		) {
			let Ok(head_len) = u32::try_from(genesis_head.len()) else {
				return Self::reject(para_id, message_id, FailureReason::InvalidOnboardingData);
			};

			if T::Registrar::is_registered(para_id) ||
				PendingRegistrations::<T>::contains_key(para_id)
			{
				return Self::reject(para_id, message_id, FailureReason::AlreadyRegistered);
			}
			if PendingRegistrations::<T>::count() >= T::MaxPendingRegistrations::get() {
				return Self::reject(para_id, message_id, FailureReason::TooManyPending);
			}
			if code_len > T::MaxCodeSize::get() ||
				T::Registrar::check_onboarding(head_len, code_len).is_err()
			{
				return Self::reject(para_id, message_id, FailureReason::InvalidOnboardingData);
			}
			let Ok(genesis_head) = BoundedVec::try_from(genesis_head) else {
				return Self::reject(para_id, message_id, FailureReason::InvalidOnboardingData);
			};

			PendingRegistrations::<T>::insert(
				para_id,
				PendingRegistration { message_id, manager, genesis_head, code_hash, code_len },
			);

			AwaitingFirstHead::<T>::insert(para_id, ());

			Self::deposit_event(Event::RegistrationPending { para_id, message_id, code_hash });
		}

		/// Turn a request away and tell the parachain to release the deposit.
		fn reject(para_id: ParaId, message_id: u64, reason: FailureReason) {
			Self::report(para_id, message_id, ReportKind::Register(Err(reason.clone())));
			Self::deposit_event(Event::RegistrationRejected { para_id, message_id, reason });
		}

		/// Drop the authorization for `para_id` and tell the parachain to release the deposit.
		///
		/// If the code already landed the cancellation is refused and the deposit is kept. Nothing
		/// pending still gets an `Ok`: the request may have been rejected here and the report lost.
		fn on_cancel_request(para_id: ParaId, message_id: u64) {
			PendingRegistrations::<T>::remove(para_id);

			if T::Registrar::is_registered(para_id) {
				Self::report(
					para_id,
					message_id,
					ReportKind::Cancel(Err(FailureReason::AlreadyRegistered)),
				);
				return Self::deposit_event(Event::CancellationRefused { para_id, message_id });
			}

			AwaitingFirstHead::<T>::remove(para_id);

			Self::report(para_id, message_id, ReportKind::Cancel(Ok(())));
			Self::deposit_event(Event::AuthorizationCancelled { para_id, message_id });
		}

		/// Check `validation_code` against the pending entry for `para_id`.
		fn validate_pending_code(
			para_id: ParaId,
			validation_code: &[u8],
		) -> Result<PendingRegistrationOf<T>, Error<T>> {
			// Bound the work before hashing, so an oversized blob is rejected cheaply.
			let code_len =
				u32::try_from(validation_code.len()).map_err(|_| Error::<T>::CodeTooLarge)?;
			ensure!(code_len <= T::MaxCodeSize::get(), Error::<T>::CodeTooLarge);

			let pending =
				PendingRegistrations::<T>::get(para_id).ok_or(Error::<T>::NothingPending)?;
			ensure!(code_len == pending.code_len, Error::<T>::CodeLenMismatch);
			ensure!(
				BlakeTwo256::hash(validation_code) == pending.code_hash,
				Error::<T>::CodeHashMismatch
			);

			Ok(pending)
		}

		/// Check `validation_code` against the authorized upgrade for `para_id`, and that the
		/// registry would still take it.
		fn validate_pending_upgrade(
			para_id: ParaId,
			validation_code: &[u8],
		) -> Result<PendingCodeUpgrade<BlockNumberFor<T>>, Error<T>> {
			let code_len =
				u32::try_from(validation_code.len()).map_err(|_| Error::<T>::CodeTooLarge)?;
			ensure!(code_len <= T::MaxCodeSize::get(), Error::<T>::CodeTooLarge);

			let pending =
				PendingCodeUpgrades::<T>::get(para_id).ok_or(Error::<T>::NothingPending)?;
			ensure!(
				frame_system::Pallet::<T>::block_number() <= pending.expire_at,
				Error::<T>::AuthorizationExpired
			);
			ensure!(code_len == pending.code_len, Error::<T>::CodeLenMismatch);
			// Otherwise a blocked upload passes the pool and fails, for free, in every block.
			ensure!(
				T::Registrar::check_code_upgrade(para_id, code_len).is_ok(),
				Error::<T>::CannotUpgradeCode
			);
			ensure!(
				BlakeTwo256::hash(validation_code) == pending.code_hash,
				Error::<T>::CodeHashMismatch
			);

			Ok(pending)
		}

		/// Map a validation failure onto the `InvalidTransaction::Custom` code it reports.
		pub fn err_to_code(error: Error<T>) -> u8 {
			match error {
				Error::<T>::NothingPending => 0,
				Error::<T>::CodeHashMismatch => 1,
				Error::<T>::CodeLenMismatch => 2,
				Error::<T>::CodeTooLarge => 3,
				Error::<T>::AuthorizationExpired => 4,
				Error::<T>::CannotUpgradeCode => 5,
				Error::<T>::SendFailed => 6,
				Error::<T>::HeadDataTooLarge => 7,
			}
		}

		/// Drop `para_id` at the parachain's request.
		///
		/// A para already gone is confirmed rather than refused, so a retried request settles.
		fn on_deregister_request(para_id: ParaId, message_id: u64) {
			if let Err(e) = T::Registrar::deregister(para_id) {
				log::debug!(
					target: LOG_TARGET,
					"registry refused to drop para {para_id}: {e:?}",
				);
				Self::report(
					para_id,
					message_id,
					ReportKind::Deregister(Err(FailureReason::NotDeregisterable)),
				);
				return Self::deposit_event(Event::DeregistrationRejected { para_id, message_id });
			}

			AwaitingFirstHead::<T>::remove(para_id);
			// Nothing prunes it, and not every registry refuses an offboarding para.
			PendingCodeUpgrades::<T>::remove(para_id);
			Self::report(para_id, message_id, ReportKind::Deregister(Ok(())));
			Self::deposit_event(Event::Deregistered { para_id, message_id });
		}

		/// Park an upgrade authorization for `para_id`, or refuse it, and report either way.
		///
		/// Any authorization the para already had is replaced: only the newest one was paid for,
		/// and this is what keeps the map from growing past one entry per registered para.
		fn on_authorize_code_upgrade_request(
			para_id: ParaId,
			message_id: u64,
			code_hash: H256,
			code_len: u32,
		) {
			let reason = if code_len > T::MaxCodeSize::get() {
				Some(FailureReason::InvalidCodeSize)
			} else if !T::Registrar::is_registered(para_id) {
				Some(FailureReason::NotRegistered)
			} else if T::Registrar::check_code_upgrade(para_id, code_len).is_err() {
				Some(FailureReason::CannotUpgradeCode)
			} else {
				None
			};

			if let Some(reason) = reason {
				Self::report(para_id, message_id, ReportKind::CodeUpgrade(Err(reason.clone())));
				return Self::deposit_event(Event::CodeUpgradeRejected {
					para_id,
					message_id,
					reason,
				});
			}

			let expire_at = frame_system::Pallet::<T>::block_number()
				.saturating_add(T::CodeUpgradeValidPeriod::get());
			PendingCodeUpgrades::<T>::insert(
				para_id,
				PendingCodeUpgrade { message_id, code_hash, code_len, expire_at },
			);

			Self::report(
				para_id,
				message_id,
				ReportKind::CodeUpgrade(Ok(expire_at.saturated_into())),
			);
			Self::deposit_event(Event::CodeUpgradePending {
				para_id,
				message_id,
				code_hash,
				expire_at,
			});
		}

		/// Set `para_id`'s head if the para is known and the head fits, and report either way.
		///
		/// Registration is re-checked here since a deregistration can land before an earlier head.
		fn on_set_current_head_request(para_id: ParaId, message_id: u64, head: Vec<u8>) {
			let fits = u32::try_from(head.len())
				.is_ok_and(|len| T::Registrar::check_head_data(len).is_ok());
			let reason = if !T::Registrar::is_registered(para_id) {
				Some(FailureReason::NotRegistered)
			} else if !fits {
				Some(FailureReason::HeadDataTooLarge)
			} else {
				None
			};
			if let Some(reason) = reason {
				Self::report(para_id, message_id, ReportKind::SetHead(Err(reason.clone())));
				Self::deposit_event(Event::HeadUpdateRejected { para_id, message_id, reason });
				return;
			}

			T::Registrar::set_current_head(para_id, head);
			Self::report(para_id, message_id, ReportKind::SetHead(Ok(())));
			Self::deposit_event(Event::HeadUpdated { para_id, message_id });
		}

		/// Send a report, or keep it in [`FailedReports`] behind those already waiting there.
		///
		/// Never fails: callers have committed relay-chain state that must not unwind because a
		/// report bounced.
		fn report(para_id: ParaId, message_id: u64, kind: ReportKind) {
			let report = Report { para_id, message_id, kind };
			if Self::failed_reports_is_empty() && T::SendToPara::send(report.clone().into()).is_ok()
			{
				return;
			}
			if FailedReports::<T>::try_append(report).is_ok() {
				Self::deposit_event(Event::ReportDeferred { para_id, message_id });
				return;
			}
			log::error!(
				target: LOG_TARGET,
				"no room for failed reports, dropped the report for para {para_id}",
			);
			Self::deposit_event(Event::ReportFailed { para_id, message_id });
		}

		/// Whether no report waits in [`FailedReports`].
		pub(crate) fn failed_reports_is_empty() -> bool {
			FailedReports::<T>::decode_len().unwrap_or_default() == 0
		}

		/// Retry the reports in [`FailedReports`], oldest first, until `meter` has no room for the
		/// next one or the transport refuses it.
		pub(crate) fn retry_failed_reports(meter: &mut WeightMeter) {
			if meter.try_consume(T::WeightInfo::retry_failed_reports(0)).is_err() {
				return;
			}

			let per_report = T::WeightInfo::retry_failed_reports(1)
				.saturating_sub(T::WeightInfo::retry_failed_reports(0));
			let mut reports = FailedReports::<T>::get();
			let mut sent = 0u32;
			for report in reports.iter() {
				if meter.try_consume(per_report).is_err() ||
					T::SendToPara::send(report.clone().into()).is_err()
				{
					break;
				}
				Self::deposit_event(Event::DeferredReportSent {
					para_id: report.para_id,
					message_id: report.message_id,
				});
				sent += 1;
			}

			if sent > 0 {
				reports.drain(..sent as usize);
				FailedReports::<T>::put(reports);
			}
		}
	}
}

/// Tells the parachain the first time a para produces a head, so it can lock the para.
///
/// The caller is a hook that cannot fail, so a send failure is only logged and evented. Nothing is
/// recorded in that case, so the next head retries. It also waits while [`FailedReports`] is not
/// empty: the parachain ignores a note for a para whose registration report has not arrived.
impl<T: Config> OnNewHead for Pallet<T> {
	fn on_new_head(id: Id, _head: &HeadData) -> Weight {
		let para_id: ParaId = id.into();
		if !AwaitingFirstHead::<T>::contains_key(para_id) {
			return T::WeightInfo::on_new_head_already_noted();
		}

		let note = MessageToPara::V1(MessageToParaV1::HeadNoted { para_id });
		if !Self::failed_reports_is_empty() || T::SendToPara::send(note).is_err() {
			log::error!(
				target: LOG_TARGET,
				"failed to tell the parachain about a new head for para {para_id}",
			);
			Self::deposit_event(Event::HeadNoteFailed { para_id });
		} else {
			AwaitingFirstHead::<T>::remove(para_id);
			Self::deposit_event(Event::HeadNoted { para_id });
		}

		T::WeightInfo::on_new_head()
	}
}
