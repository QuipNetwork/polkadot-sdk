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

//! Functionality to decode an eth transaction into an dispatchable call.

use crate::{
	BalanceOf, CallOf, Config, GenericTransaction, LOG_TARGET, Pallet, RUNTIME_PALLETS_ADDR,
	Weight, Zero,
	evm::{
		TYPE_EIP7702, TYPE_LEGACY,
		fees::{InfoT, compute_max_integer_quotient},
		runtime::SetWeightLimit,
	},
	extract_code_and_data, limits,
	metering::EthTxInfo,
};
use alloc::{boxed::Box, vec::Vec};
use codec::{DecodeLimit, MemTrackingInput};
use frame_support::{MAX_EXTRINSIC_DEPTH, dispatch::CachedCall};
use sp_core::{Get, U256};
use sp_runtime::{
	SaturatedConversion, Saturating, transaction_validity::InvalidTransaction,
};

/// Result of decoding an eth transaction into a dispatchable call.
pub struct CallInfo<T: Config> {
	/// The dispatchable call with the correct weights assigned.
	///
	/// This will be either `eth_call` or `eth_instantiate_with_code`.
	pub call: CallOf<T>,
	/// The weight that was set inside [`Self::call`].
	pub weight_limit: Weight,
	/// The encoded length of the bare transaction carrying the ethereum payload.
	pub encoded_len: u32,
	/// The adjusted transaction fee of [`Self::call`].
	pub tx_fee: BalanceOf<T>,
	/// The additional storage deposit to be deposited into the txhold.
	pub storage_deposit: BalanceOf<T>,
	/// The ethereum gas limit of the transaction.
	pub eth_gas_limit: U256,
	/// EIP-7702: List of authorization tuples to process
	pub authorization_list: Vec<crate::evm::AuthorizationListEntry>,
}

/// Reject an ethereum transaction whose RLP encoded payload is larger than
/// [`limits::MAX_TRANSACTION_PAYLOAD_SIZE`], with [`InvalidTransaction::ExhaustsResources`].
pub fn ensure_transaction_payload_size(payload: &[u8]) -> Result<(), InvalidTransaction> {
	if payload.len() > limits::MAX_TRANSACTION_PAYLOAD_SIZE as usize {
		log::debug!(target: LOG_TARGET, "Transaction payload too large: {} bytes", payload.len());
		return Err(InvalidTransaction::ExhaustsResources);
	}
	Ok(())
}

/// Mode for creating a call from an ethereum transaction.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum CreateCallMode {
	/// Mode for extrinsic execution. Carries the encoding length of the extrinsic and the
	/// RLP-encoded Ethereum transaction
	ExtrinsicExecution(u32, Vec<u8>),
	/// Mode for dry running
	DryRun,
}

impl GenericTransaction {
	/// Decode `tx` into a dispatchable call.
	pub fn into_call<T>(self, mode: CreateCallMode) -> Result<CallInfo<T>, InvalidTransaction>
	where
		T: Config,
		CallOf<T>: SetWeightLimit,
	{
		let is_dry_run = matches!(mode, CreateCallMode::DryRun);
		let base_fee = <Pallet<T>>::evm_base_fee();

		// We would like to allow for transactions without a chain id to be executed through pallet
		// revive. These are called unprotected transactions and they are transactions that predate
		// EIP-155 which do not include a Chain ID. These transactions are still useful today in
		// certain patterns in Ethereum such as "Nick's Method" for contract deployment which
		// allows a contract to be deployed on all chains with the same address. This is only
		// allowed for legacy transactions and isn't allowed for any other transaction type.
		// * Here's a relevant EIP: https://eips.ethereum.org/EIPS/eip-2470
		// * Here's Nick's article: https://weka.medium.com/how-to-send-ether-to-11-440-people-187e332566b7
		match (self.chain_id, self.r#type.as_ref()) {
			(None, Some(super::Byte(TYPE_LEGACY))) => {},
			(Some(chain_id), ..) => {
				if chain_id != <T as Config>::ChainId::get().into() {
					log::debug!(target: LOG_TARGET, "Invalid chain_id {chain_id:?}");
					return Err(InvalidTransaction::Call);
				}
			},
			(None, ..) => {
				log::debug!(target: LOG_TARGET, "Invalid chain_id None");
				return Err(InvalidTransaction::Call);
			},
		}

		let Some(gas) = self.gas else {
			log::debug!(target: LOG_TARGET, "No gas provided");
			return Err(InvalidTransaction::Call);
		};

		// EIP-7702: Validate that type 0x04 transactions have a non-null destination
		if let Some(super::Byte(TYPE_EIP7702)) = self.r#type.as_ref() {
			if self.to.is_none() {
				log::debug!(target: LOG_TARGET, "EIP-7702 transactions require non-null destination");
				return Err(InvalidTransaction::Call);
			}

			// EIP-7702: Validate that type 0x04 transactions have non-empty authorization list
			if self.authorization_list.is_empty() {
				log::debug!(target: LOG_TARGET, "EIP-7702 transactions require non-empty authorization list");
				return Err(InvalidTransaction::Call);
			}

			// EIP-7702 + `RUNTIME_PALLETS_ADDR` is incoherent: that destination
			// dispatches as `eth_substrate_call`, which has no authorization_list
			// field, so the auths would be silently dropped.
			if self.to == Some(RUNTIME_PALLETS_ADDR) {
				log::debug!(target: LOG_TARGET, "EIP-7702 transactions cannot target RUNTIME_PALLETS_ADDR");
				return Err(InvalidTransaction::Call);
			}
		}

		// EIP-7702: per-tuple field bounds. `chain_id`, `r`, `s` are `U256` (< 2^256 by
		// construction) and `address` is `H160` (always 20 bytes), so we only need to check
		// `nonce` and `y_parity` here. Out-of-bounds invalidates the *entire* transaction —
		// distinct from the per-tuple "nonce fits in u64" (<= 2^64 - 1) check in
		// `process_authorizations`, which is a processing-step skip.
		for auth in self.authorization_list.iter() {
			if auth.nonce.bits() > 64 {
				log::debug!(
					target: LOG_TARGET,
					"EIP-7702 authorization nonce exceeds 2^64: {:?}",
					auth.nonce,
				);
				return Err(InvalidTransaction::Call);
			}
			if auth.y_parity.bits() > 8 {
				log::debug!(
					target: LOG_TARGET,
					"EIP-7702 authorization y_parity exceeds 2^8: {:?}",
					auth.y_parity,
				);
				return Err(InvalidTransaction::Call);
			}
		}

		// Currently, effective_gas_price will always be the same as base_fee
		// Because all callers of `into_call` will prepare `tx` that way. Some of the subsequent
		// logic will not work correctly anymore if we change that assumption.
		let Some(effective_gas_price) = self.gas_price else {
			log::debug!(target: LOG_TARGET, "No gas_price provided.");
			return Err(InvalidTransaction::Payment);
		};

		if effective_gas_price < base_fee {
			log::debug!(
				target: LOG_TARGET,
				"Specified gas_price is too low. effective_gas_price={effective_gas_price} base_fee={base_fee}"
			);
			return Err(InvalidTransaction::Payment);
		}

		let (encoded_len, transaction_encoded) =
			if let CreateCallMode::ExtrinsicExecution(encoded_len, transaction_encoded) = mode {
				(encoded_len, transaction_encoded)
			} else {
				// For dry runs, we need to ensure that the RLP encoding length is at least the
				// length of the encoding of the actual transaction submitted later
				let mut maximized_tx = self.clone();
				let maximized_base_fee = base_fee.saturating_mul(256.into());
				maximized_tx.gas = Some(u64::MAX.into());
				maximized_tx.gas_price = Some(maximized_base_fee);
				maximized_tx.max_fee_per_gas = Some(maximized_base_fee);
				maximized_tx.max_priority_fee_per_gas = Some(maximized_base_fee);

				let unsigned_tx = maximized_tx.try_into_unsigned().map_err(|_| {
					log::debug!(target: LOG_TARGET, "Invalid transaction type.");
					InvalidTransaction::Call
				})?;
				let transaction_encoded = unsigned_tx.dummy_signed_payload();
				// Submission checks the signed payload, see `EthExtra::try_into_checked_extrinsic`.
				// The maximized one checked here is at most a few bytes longer.
				ensure_transaction_payload_size(&transaction_encoded)?;

				let eth_transact_call =
					crate::Call::<T>::eth_transact { payload: transaction_encoded.clone() };
				(<T as Config>::FeeInfo::encoded_len(eth_transact_call.into()), transaction_encoded)
			};

		let value = self.value.unwrap_or_default();
		let data = self.input.to_vec();

		let mut call = if let Some(dest) = self.to {
			if dest == RUNTIME_PALLETS_ADDR {
				let call = decode_runtime_pallets_call::<T>(&data).map_err(|_| {
					log::debug!(target: LOG_TARGET, "Failed to decode data as Call");
					InvalidTransaction::Call
				})?;

				if !value.is_zero() {
					log::debug!(target: LOG_TARGET, "Runtime pallets address cannot be called with value");
					return Err(InvalidTransaction::Call);
				}

				crate::Call::eth_substrate_call::<T> { call: Box::new(call), transaction_encoded }
					.into()
			} else {
				crate::Call::eth_call::<T> {
					dest,
					value,
					weight_limit: Zero::zero(),
					eth_gas_limit: gas,
					data,
					transaction_encoded,
					effective_gas_price,
					encoded_len,
					authorization_list: self.authorization_list.clone(),
				}
				.into()
			}
		} else {
			let (code, data) = if data.starts_with(&polkavm_common::program::BLOB_MAGIC) {
				let Some((code, data)) = extract_code_and_data(&data) else {
					log::debug!(target: LOG_TARGET, "Failed to extract polkavm code & data");
					return Err(InvalidTransaction::Call);
				};
				(code, data)
			} else {
				(data, Default::default())
			};

			let call = crate::Call::eth_instantiate_with_code::<T> {
				value,
				weight_limit: Zero::zero(),
				eth_gas_limit: gas,
				code,
				data,
				transaction_encoded,
				effective_gas_price,
				encoded_len,
			}
			.into();

			call
		};

		// the fee as signed off by the eth wallet. we cannot consume more.
		let eth_fee =
			effective_gas_price.saturating_mul(gas) / <T as Config>::NativeToEthRatio::get();

		let weight_limit = {
			let fixed_fee = <T as Config>::FeeInfo::fixed_fee(encoded_len as u32);
			let info = <T as Config>::FeeInfo::dispatch_info(&call);

			let remaining_fee = {
				let adjusted = eth_fee.checked_sub(fixed_fee.into()).ok_or_else(|| {
				log::debug!(target: LOG_TARGET, "Not enough gas supplied to cover base and len fee. eth_fee={eth_fee:?} fixed_fee={fixed_fee:?}");
				InvalidTransaction::Payment
			})?;

				let unadjusted = compute_max_integer_quotient(
					<T as Config>::FeeInfo::next_fee_multiplier(),
					<BalanceOf<T>>::saturated_from(adjusted),
				);

				unadjusted
			};
			let remaining_fee_weight = <T as Config>::FeeInfo::fee_to_weight(remaining_fee);
			let weight_limit = remaining_fee_weight
			.checked_sub(&info.total_weight()).ok_or_else(|| {
			log::debug!(target: LOG_TARGET, "Not enough gas supplied to cover the weight ({:?}) of the extrinsic. remaining_fee_weight: {remaining_fee_weight:?}", info.total_weight(),);
			InvalidTransaction::Payment
		})?;

			call.set_weight_limit(weight_limit);

			if !is_dry_run {
				let max_weight = <Pallet<T>>::evm_max_extrinsic_weight();
				let info = <T as Config>::FeeInfo::dispatch_info(&call);
				// What `CheckWeight` compares with the maximum extrinsic weight.
				let pre_dispatch_weight = frame_system::extrinsic_pre_dispatch_weight::<T>(
					&T::BlockWeights::get(),
					&info,
					encoded_len as usize,
				);
				let overweight_by = pre_dispatch_weight.saturating_sub(max_weight);
				let capped_weight = weight_limit.saturating_sub(overweight_by);
				call.set_weight_limit(capped_weight);
				capped_weight
			} else {
				weight_limit
			}
		};

		// the overall fee of the extrinsic including the gas limit
		let tx_fee = <T as Config>::FeeInfo::tx_fee(encoded_len, &call);

		// the leftover we make available to the deposit collection system
		let storage_deposit = eth_fee.checked_sub(tx_fee.into()).ok_or_else(|| {
			log::error!(target: LOG_TARGET, "The eth_fee={eth_fee:?} is smaller than the tx_fee={tx_fee:?}. This is a bug.");
			InvalidTransaction::Payment
		})?.saturated_into();

		// EIP-7702: Ensure enough gas to cover worst-case deposits for authorizations
		// (ED + contract storage deposit + code lockup per authorization).
		if !self.authorization_list.is_empty() {
			let info = <T as Config>::FeeInfo::base_dispatch_info(&mut call);
			let max_deposit = EthTxInfo::<T>::new(encoded_len, info.total_weight())
				.max_deposit(gas.saturated_into());

			let auth_cost = <Pallet<T>>::worst_case_delegation_deposit()
				.saturating_mul(self.authorization_list.len().saturated_into());

			if max_deposit < auth_cost {
				log::debug!(
					target: LOG_TARGET,
					"Not enough gas to cover deposits for authorization accounts. \
					max_deposit={max_deposit:?} required={auth_cost:?}"
				);
				return Err(InvalidTransaction::Payment);
			}
		}

		Ok(CallInfo {
			call,
			weight_limit,
			encoded_len,
			tx_fee,
			storage_deposit,
			eth_gas_limit: gas,
			authorization_list: self.authorization_list,
		})
	}
}

/// Decode the input of an Ethereum transaction to [`RUNTIME_PALLETS_ADDR`] as a call: nesting
/// limited to `MAX_EXTRINSIC_DEPTH`, the whole input consumed, and at most
/// [`Config::MaxRuntimePalletsCallSize`] bytes allocated, as codec counts them.
///
/// The call is decoded as a plain call and then wrapped with [`CachedCall::new`], so the dispatch
/// and the dry run use this one decoded call. It is not decoded as a `CachedCall`: that records
/// a copy of the input bytes, which the limit would count on top of the call, halving it (step B,
/// C5). The wrapped call has no cached bytes and is encoded from the call if asked.
pub fn decode_runtime_pallets_call<T: Config>(
	data: &[u8],
) -> Result<CachedCall<CallOf<T>>, codec::Error> {
	let mut input = data;
	let call = {
		// The limit is exclusive in codec; add one so a call counting exactly the limit decodes,
		// as `UncheckedExtrinsic` does for its own call.
		let limit = (T::MaxRuntimePalletsCallSize::get() as usize).saturating_add(1);
		let mut counted = MemTrackingInput::new(&mut input, limit);
		CallOf::<T>::decode_with_depth_limit(MAX_EXTRINSIC_DEPTH, &mut counted)?
	};
	if !input.is_empty() {
		return Err("Input buffer has still data left after decoding!".into());
	}
	Ok(CachedCall::new(call))
}
