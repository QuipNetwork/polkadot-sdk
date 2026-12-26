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

//! This module provides a means for executing contracts
//! represented in vm bytecode.

pub mod evm;
pub mod pvm;
mod runtime_costs;

#[cfg(feature = "runtime-benchmarks")]
pub use runtime_costs::BENCH_MIN_EVM_INIT_CODE_LEN;
#[cfg(any(test, feature = "runtime-benchmarks"))]
pub use runtime_costs::NUM_BIGINT_DIGIT_BITS;
pub use runtime_costs::{RuntimeCosts, StorageAccessKind, TransferAccessKind};

use crate::{
	AccountIdOf, BalanceOf, CallProtections, CodeInfoOf, CodeRemoved, Config, Error, ExecConfig,
	ExecError, HoldReason, LOG_TARGET, Pallet, PristineCode, ReentrancyProtection, StorageDeposit,
	Weight,
	access_list::{
		Access, CodeLoadItems, CodeLoadWarmth, InstantiateItems, Summarized, TransferItems, Warmth,
		WarmthSummary,
	},
	deposit_payment,
	exec::{ExecResult, Executable, ExportedFunction, Ext},
	frame_support::ensure,
	limits,
	metering::{ChargedAmount, ResourceMeter, State, Token, slope},
	weights::WeightInfo,
};
use alloc::vec::Vec;
use codec::{Decode, Encode, MaxEncodedLen};
use frame_support::dispatch::DispatchResult;
use pallet_revive_uapi::ReturnErrorCode;
use sp_core::{Get, H160, H256, U256};
use sp_runtime::{DispatchError, Saturating, traits::BadOrigin};

/// Validated Vm module ready for execution.
/// This data structure is immutable once created and stored.
pub struct ContractBlob<T: Config> {
	code: CodeBytes,
	// This isn't needed for contract execution and is not stored alongside it.
	code_info: CodeInfo<T>,
	// This is for not calculating the hash every time we need it.
	code_hash: H256,
}

/// The bytes of a contract's code, held the way the code's engine takes them.
///
/// PolkaVM parses a program from a shared buffer that it takes over. PVM code is held in that
/// buffer, so that it can be parsed without a copy both when a frame is created, for the memory
/// the code declares (see [`PvmMemoryToken`]), and when the call is prepared.
enum CodeBytes {
	Pvm(polkavm::ArcBytes),
	Evm(Vec<u8>),
}

impl CodeBytes {
	fn new(code: Vec<u8>, code_type: BytecodeType) -> Self {
		match code_type {
			BytecodeType::Pvm => Self::Pvm(code.into()),
			BytecodeType::Evm => Self::Evm(code),
		}
	}

	fn as_slice(&self) -> &[u8] {
		match self {
			Self::Pvm(code) => code,
			Self::Evm(code) => code,
		}
	}
}

#[derive(
	PartialEq, Eq, Debug, Copy, Clone, Encode, Decode, MaxEncodedLen, scale_info::TypeInfo,
)]
pub enum BytecodeType {
	/// The code is a PVM bytecode.
	Pvm,
	/// The code is an EVM bytecode.
	Evm,
}

/// Contract code related data, such as:
///
/// - owner of the contract, i.e. account uploaded its code,
/// - storage deposit amount,
/// - reference count,
///
/// It is stored in a separate storage entry to avoid loading the code when not necessary.
#[derive(
	frame_support::DebugNoBound, Clone, Encode, Decode, scale_info::TypeInfo, MaxEncodedLen,
)]
#[codec(mel_bound())]
#[scale_info(skip_type_params(T))]
pub struct CodeInfo<T: Config> {
	/// The account that has uploaded the contract code and hence is allowed to remove it.
	owner: AccountIdOf<T>,
	/// The amount of balance that was deposited by the owner in order to store it on-chain.
	#[codec(compact)]
	deposit: BalanceOf<T>,
	/// The number of instantiated contracts that use this as their code.
	#[codec(compact)]
	refcount: u64,
	/// Length of the code in bytes.
	code_len: u32,
	/// Bytecode type
	code_type: BytecodeType,
	/// The behaviour version that this contract operates under.
	///
	/// Whenever any observeable change (with the exception of weights) are made we need
	/// to make sure that already deployed contracts will not be affected. We do this by
	/// exposing the old behaviour depending on the set behaviour version of the contract.
	///
	/// As of right now this is a reserved field that is always set to 0.
	behaviour_version: u32,
}

/// Calculate the deposit required for storing code and its metadata.
pub fn calculate_code_deposit<T: Config>(code_len: u32) -> BalanceOf<T> {
	let bytes_added = code_len.saturating_add(<CodeInfo<T>>::max_encoded_len() as u32);
	T::DepositPerByte::get()
		.saturating_mul(bytes_added.into())
		.saturating_add(T::DepositPerItem::get().saturating_mul(2u32.into()))
}

impl ExportedFunction {
	/// The vm export name for the function.
	fn identifier(&self) -> &str {
		match self {
			Self::Constructor => "deploy",
			Self::Call => "call",
		}
	}
}

/// The charges a code load pays: a flat cost and the code's bytes.
///
/// It is charged to the caller: the calling frame, or the transaction for the first frame. For
/// PVM code the bytes are charged at the slope of `call_with_pvm_code_per_byte`, or of
/// `call_with_pvm_code_per_byte_hot` when the blob is hot. Both slopes include the callee's first
/// allocation of the interpreter's map of compiled blocks. The interpreter charges that allocation
/// as gas, and the callee's instance starts with a gas credit of the same size (see
/// `ContractBlob::prepare_call`).
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[derive(Clone, Copy)]
enum CodeLoadToken {
	Flat(Summarized<CodeLoadWarmth>),
	Blob { warmth: Warmth, code_len: u32, code_type: BytecodeType },
}

impl CodeLoadToken {
	/// Computes the flat cost of the code entries at their own warmth.
	fn flat_cost<T: Config>(warmth: Summarized<CodeLoadWarmth>) -> Weight {
		let summary = warmth.summary();
		let owes_write = summary.cold_writes().saturating_add(summary.upgrades()) > 0;
		runtime_costs::weight_from_warmth_summary::<T>(
			summary,
			|| T::WeightInfo::code_load(owes_write.into()),
			// Nothing on top of the base hot access.
			Weight::zero,
		)
		// A load searches each entry twice, but the access-list overhead prices only one search.
		.saturating_add(
			runtime_costs::access_list_hot_touch_overhead::<T>(summary.key_family())
				.saturating_mul(summary.total().into()),
		)
	}

	/// Computes the cost of the code's bytes at the blob's warmth.
	fn blob_cost<T: Config>(warmth: Warmth, code_len: u32, code_type: BytecodeType) -> Weight {
		let per_byte: fn(u32) -> Weight = match (code_type, warmth.is_hot()) {
			(BytecodeType::Pvm, false) => T::WeightInfo::call_with_pvm_code_per_byte,
			(BytecodeType::Pvm, true) => T::WeightInfo::call_with_pvm_code_per_byte_hot,
			(BytecodeType::Evm, false) => T::WeightInfo::call_with_evm_code_per_byte,
			(BytecodeType::Evm, true) => T::WeightInfo::call_with_evm_code_per_byte_hot,
		};
		slope(per_byte, code_len)
	}
}

impl<T: Config> Token<T> for CodeLoadToken {
	fn weight(&self) -> Weight {
		match *self {
			Self::Flat(warmth) => Self::flat_cost::<T>(warmth),
			Self::Blob { warmth, code_len, code_type } => {
				Self::blob_cost::<T>(warmth, code_len, code_type)
			},
		}
	}
}

/// The charge for the memory of a PVM frame.
///
/// When a PVM frame starts, the interpreter is made to allocate the read-write data and the
/// stack of the contract in full, see `PreparedCall::allocate_memory`. It allocates one
/// buffer per region, copies the initial contents of the read-write data from the code and
/// zeroes the rest of both regions. The contract cannot make it allocate, zero or copy more
/// afterwards.
///
/// The charge is for the pages the code declares, which are the pages that are copied or
/// zeroed. It is taken once, when the frame is created, from the caller: the calling frame, or
/// the transaction for the first frame. The frame's own weight limit is not touched, so a
/// callee that is given little gas starts as before.
///
/// The benchmarks behind the charge measure memory that has left the caches, which is what the
/// frames of a deep call stack of large contracts get.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[derive(Clone, Copy)]
struct PvmMemoryToken {
	/// The pages of read-write data without initial contents.
	rw_data_pages: u32,
	/// The pages of read-write data whose initial contents are in the code.
	rw_data_init_pages: u32,
	/// The pages of stack.
	stack_pages: u32,
}

impl PvmMemoryToken {
	/// The charge for a program that declares `rw_data_size` bytes of read-write data, of which
	/// it gives the first `rw_data_init_len` bytes initial contents, and `stack_size` bytes of
	/// stack.
	fn new(rw_data_size: u32, rw_data_init_len: u32, stack_size: u32) -> Self {
		let pages = |bytes: u32| bytes.div_ceil(limits::PAGE_SIZE);
		let rw_data_init_pages = pages(rw_data_init_len.min(rw_data_size));
		Self {
			rw_data_pages: pages(rw_data_size).saturating_sub(rw_data_init_pages),
			rw_data_init_pages,
			stack_pages: pages(stack_size),
		}
	}
}

impl<T: Config> Token<T> for PvmMemoryToken {
	fn weight(&self) -> Weight {
		slope(T::WeightInfo::pvm_memory_rw_data_per_page, self.rw_data_pages)
			.saturating_add(slope(T::WeightInfo::pvm_memory_stack_per_page, self.stack_pages))
			.saturating_add(slope(
				T::WeightInfo::pvm_memory_rw_data_init_per_page,
				self.rw_data_init_pages,
			))
	}
}

/// The weight the caller of a frame is charged for the memory of PVM code that declares
/// `rw_data_size` bytes of read-write data, with initial contents for the first
/// `rw_data_init_len` of them, and `stack_size` bytes of stack.
#[cfg(test)]
pub fn pvm_memory_weight(rw_data_size: u32, rw_data_init_len: u32, stack_size: u32) -> Weight {
	Token::<crate::tests::Test>::weight(&PvmMemoryToken::new(
		rw_data_size,
		rw_data_init_len,
		stack_size,
	))
}

/// The weight a load of `code_len` bytes is charged.
#[cfg(test)]
pub fn code_load_weight(
	code_len: u32,
	code_type: BytecodeType,
	warmth: Summarized<CodeLoadWarmth>,
) -> Weight {
	let flat_cost = Token::<crate::tests::Test>::weight(&CodeLoadToken::Flat(warmth));
	let blob_cost = Token::<crate::tests::Test>::weight(&CodeLoadToken::Blob {
		warmth: warmth.entries().blob,
		code_len,
		code_type,
	});
	flat_cost.saturating_add(blob_cost)
}

impl<T: Config> ContractBlob<T> {
	/// Remove the code from storage and refund the deposit to its owner.
	///
	/// Applies all necessary checks before removing the code.
	pub fn remove(origin: &T::AccountId, code_hash: H256) -> DispatchResult {
		<CodeInfoOf<T>>::try_mutate_exists(&code_hash, |existing| {
			if let Some(code_info) = existing {
				ensure!(code_info.refcount == 0, <Error<T>>::CodeInUse);
				ensure!(&code_info.owner == origin, BadOrigin);
				<Pallet<T>>::refund_deposit(
					HoldReason::CodeUploadDepositReserve,
					&Pallet::<T>::account_id(),
					deposit_payment::Funds::Balance(&code_info.owner),
					code_info.deposit,
				)?;
				*existing = None;
				<PristineCode<T>>::remove(&code_hash);
				Ok(())
			} else {
				Err(<Error<T>>::CodeNotFound.into())
			}
		})
	}

	/// Puts the module blob into storage unless it is already stored, and returns the deposit
	/// collected, or `None` when it was already stored.
	pub fn store_code<S: State>(
		&mut self,
		exec_config: &ExecConfig<T>,
		meter: &mut ResourceMeter<T, S>,
	) -> Result<Option<BalanceOf<T>>, DispatchError> {
		let code_hash = *self.code_hash();
		ensure!(code_hash != H256::zero(), <Error<T>>::CodeNotFound);

		<CodeInfoOf<T>>::mutate(code_hash, |stored_code_info| {
			match stored_code_info {
				// Contract code is already stored in storage. Nothing to be done here.
				Some(_) => Ok(None),
				// Upload a new contract code.
				// We need to store the code and its code_info, and collect the deposit.
				// This `None` case happens only with freshly uploaded modules. This means that
				// the `owner` is always the origin of the current transaction.
				None => {
					let deposit = self.code_info.deposit;

					<Pallet<T>>::charge_deposit(
							HoldReason::CodeUploadDepositReserve,
							&self.code_info.owner,
							&Pallet::<T>::account_id(),
							deposit,
							exec_config,
						)
					 .inspect_err(|err| {
							log::debug!(target: LOG_TARGET, "failed to hold store code deposit {deposit:?} for owner: {:?}: {err:?}", self.code_info.owner);
					})?;

					meter.charge_deposit(&StorageDeposit::Charge(deposit))?;

					<PristineCode<T>>::insert(code_hash, self.code.as_slice());
					*stored_code_info = Some(self.code_info.clone());
					Ok(Some(deposit))
				},
			}
		})
	}
}

impl<T: Config> CodeInfo<T> {
	#[cfg(test)]
	pub fn new(owner: T::AccountId) -> Self {
		CodeInfo {
			owner,
			deposit: Default::default(),
			refcount: 0,
			code_len: 0,
			code_type: BytecodeType::Pvm,
			behaviour_version: Default::default(),
		}
	}

	#[cfg(any(feature = "runtime-benchmarks", test))]
	pub fn new_with_deposit(owner: T::AccountId, deposit: BalanceOf<T>) -> Self {
		CodeInfo {
			owner,
			deposit,
			refcount: 0,
			code_len: 0,
			code_type: BytecodeType::Pvm,
			behaviour_version: Default::default(),
		}
	}

	/// Override the refcount. Test-only — used to engineer overflow scenarios on
	/// `increment_refcount`.
	#[cfg(test)]
	pub fn set_refcount(&mut self, refcount: u64) {
		self.refcount = refcount;
	}

	/// Returns reference count of the module.
	#[cfg(test)]
	pub fn refcount(&self) -> u64 {
		self.refcount
	}

	/// Returns the deposit of the module.
	pub fn deposit(&self) -> BalanceOf<T> {
		self.deposit
	}

	/// Returns the account that uploaded the module.
	pub fn owner(&self) -> &AccountIdOf<T> {
		&self.owner
	}

	/// Returns the code length.
	pub fn code_len(&self) -> u64 {
		self.code_len.into()
	}

	/// Returns true if the executable is a PVM blob.
	pub fn is_pvm(&self) -> bool {
		matches!(self.code_type, BytecodeType::Pvm)
	}

	/// Returns the number of times the specified contract exists on the call stack. Delegated calls
	/// Increment the reference count of a stored code by one.
	///
	/// # Errors
	///
	/// [`Error::CodeNotFound`] is returned if no stored code found having the specified
	/// `code_hash`.
	pub fn increment_refcount(code_hash: H256) -> DispatchResult {
		<CodeInfoOf<T>>::mutate(code_hash, |existing| -> Result<(), DispatchError> {
			if let Some(info) = existing {
				info.refcount = info
					.refcount
					.checked_add(1)
					.ok_or_else(|| <Error<T>>::RefcountOverOrUnderflow)?;
				Ok(())
			} else {
				Err(Error::<T>::CodeNotFound.into())
			}
		})
	}

	/// Decrement the reference count of a stored code by one.
	/// Remove the code from storage when the reference count is zero.
	pub fn decrement_refcount(code_hash: H256) -> Result<CodeRemoved, DispatchError> {
		<CodeInfoOf<T>>::try_mutate_exists(code_hash, |existing| {
			let Some(code_info) = existing else { return Err(Error::<T>::CodeNotFound.into()) };

			if code_info.refcount == 1 {
				<Pallet<T>>::refund_deposit(
					HoldReason::CodeUploadDepositReserve,
					&Pallet::<T>::account_id(),
					deposit_payment::Funds::Balance(&code_info.owner),
					code_info.deposit,
				)?;

				*existing = None;
				<PristineCode<T>>::remove(&code_hash);

				Ok(CodeRemoved::Yes)
			} else {
				code_info.refcount = code_info
					.refcount
					.checked_sub(1)
					.ok_or_else(|| <Error<T>>::RefcountOverOrUnderflow)?;
				Ok(CodeRemoved::No)
			}
		})
	}
}

impl<T: Config> Executable<T> for ContractBlob<T> {
	fn from_storage<S: State>(
		code_hash: H256,
		meter: &mut ResourceMeter<T, S>,
	) -> Result<Self, DispatchError> {
		Self::from_storage_with_warmth(
			code_hash,
			meter,
			Summarized::new_all_cold(CodeLoadItems::new(code_hash)),
		)
	}

	fn from_storage_with_warmth<S: State>(
		code_hash: H256,
		meter: &mut ResourceMeter<T, S>,
		warmth: Summarized<CodeLoadWarmth>,
	) -> Result<Self, DispatchError> {
		meter.charge_weight_token(CodeLoadToken::Flat(warmth))?;
		let code_info = <CodeInfoOf<T>>::get(code_hash).ok_or(Error::<T>::CodeNotFound)?;
		meter.charge_weight_token(CodeLoadToken::Blob {
			warmth: warmth.entries().blob,
			code_len: code_info.code_len,
			code_type: code_info.code_type,
		})?;
		let code = <PristineCode<T>>::get(&code_hash).ok_or(Error::<T>::CodeNotFound)?;
		let code = CodeBytes::new(code, code_info.code_type);
		Ok(Self { code, code_info, code_hash })
	}

	/// Charges for the memory of PVM code only: the EVM interpreter charges for its memory as
	/// it grows. PVM code that does not parse is not charged. It is rejected when its call is
	/// prepared.
	fn charge_frame_memory<S: State>(
		&self,
		meter: &mut ResourceMeter<T, S>,
	) -> Result<(), DispatchError> {
		let CodeBytes::Pvm(code) = &self.code else { return Ok(()) };
		let Ok(program) = polkavm::ProgramBlob::parse(code.clone()) else { return Ok(()) };
		meter.charge_weight_token(PvmMemoryToken::new(
			program.rw_data_size(),
			u32::try_from(program.rw_data().len()).unwrap_or(u32::MAX),
			program.stack_size(),
		))?;
		Ok(())
	}

	fn from_evm_init_code(code: Vec<u8>, owner: AccountIdOf<T>) -> Result<Self, DispatchError> {
		ContractBlob::from_evm_init_code(code, owner)
	}

	fn execute<E: Ext<T = T>>(
		self,
		ext: &mut E,
		function: ExportedFunction,
		input_data: Vec<u8>,
	) -> ExecResult {
		match self.code {
			CodeBytes::Pvm(_) => {
				let prepared_call =
					self.prepare_call(pvm::Runtime::new(ext, input_data), function)?;
				prepared_call.call()
			},
			CodeBytes::Evm(code) if T::AllowEVMBytecode::get() => {
				use revm::bytecode::Bytecode;
				let bytecode = Bytecode::new_raw(code.into());
				evm::call(bytecode, ext, input_data)
			},
			CodeBytes::Evm(_) => Err(Error::<T>::CodeRejected.into()),
		}
	}

	fn code(&self) -> &[u8] {
		self.code.as_slice()
	}

	fn code_hash(&self) -> &H256 {
		&self.code_hash
	}

	fn code_info(&self) -> &CodeInfo<T> {
		&self.code_info
	}
}

/// Fallible conversion of a `ExecError` to `ReturnErrorCode`.
///
/// This is used when converting the error returned from a subcall in order to decide
/// whether to trap the caller or allow handling of the error.
pub(crate) fn exec_error_into_return_code<E: Ext>(
	from: ExecError,
) -> Result<ReturnErrorCode, DispatchError> {
	use crate::exec::ErrorOrigin::Callee;
	use ReturnErrorCode::*;

	let transfer_failed = Error::<E::T>::TransferFailed.into();
	let out_of_gas = Error::<E::T>::OutOfGas.into();
	let out_of_deposit = Error::<E::T>::StorageDepositLimitExhausted.into();
	let duplicate_contract = Error::<E::T>::DuplicateContract.into();
	let unsupported_precompile = Error::<E::T>::UnsupportedPrecompileAddress.into();

	// errors in the callee do not trap the caller
	match (from.error, from.origin) {
		(err, _) if err == transfer_failed => Ok(TransferFailed),
		(err, _) if err == duplicate_contract => Ok(DuplicateContractAddress),
		(err, _) if err == unsupported_precompile => Err(err),
		(err, Callee) if err == out_of_gas || err == out_of_deposit => Ok(OutOfResources),
		(_, Callee) => Ok(CalleeTrapped),
		(err, _) => Err(err),
	}
}

/// Charges the transfer of `value` to `callee`.
pub fn charge_call_transfer<E: Ext>(
	ext: &mut E,
	callee: H160,
	value: U256,
	callee_is_precompile: bool,
) -> Result<(), DispatchError> {
	let dust = Pallet::<E::T>::has_dust(value);
	// A precompile's account state is untracked, so its transfer has no warmth and pays cold.
	if callee_is_precompile {
		ext.frame_meter_mut().charge_weight_token(RuntimeCosts::CallTransferSurcharge(
			TransferAccessKind::Untracked { dust },
		))?;
	} else {
		let warmth = ext.warm(TransferItems { from: ext.address(), to: callee, dust });
		let charged =
			ext.frame_meter_mut().charge_weight_token(RuntimeCosts::CallTransferSurcharge(
				TransferAccessKind::Tracked { warmth, callee_has_ed: None },
			))?;
		// Look the account up only after the charge has paid for reading it.
		let callee_has_ed = Some(!ext.transfer_needs_ed(&callee, value));
		ext.frame_meter_mut().adjust_weight(
			charged,
			RuntimeCosts::CallTransferSurcharge(TransferAccessKind::Tracked {
				warmth,
				callee_has_ed,
			}),
		);
	}
	Ok(())
}

/// Warms the entries of the contract `instantiate_result` created, if any, and lowers the
/// worst-case registration charge to what they cost.
pub fn adjust_instantiate_registration_charge<E: Ext>(
	ext: &mut E,
	worst_case_charge: ChargedAmount,
	instantiate_result: &Result<H160, ExecError>,
) {
	let summary = match instantiate_result {
		// EIP-2929 warms the new contract, whose entries are in the overlay or prepaid.
		Ok(address) if !ext.last_frame_output().did_revert() => ext
			.warm(InstantiateItems { address: *address, deployer: ext.address() })
			.summary(),
		Ok(_) | Err(_) => WarmthSummary::new(InstantiateItems::KEY_FAMILY),
	};
	ext.frame_meter_mut()
		.adjust_weight(worst_case_charge, RuntimeCosts::AccessListRegistration(summary));
}

/// The stipend and protections a call gets from its value, gas limit and read-only flag.
pub struct StipendAndProtections {
	moves_value: bool,
	has_transfer_or_send_shape: bool,
	read_only: bool,
}

impl StipendAndProtections {
	/// Builds a call's stipend and protections from its `value`, `gas_limit` and `read_only` flag.
	///
	/// Solidity's `transfer` and `send` cap the callee at the stipend. For a zero value solc passes
	/// `gas_limit = 2300` explicitly; when value moves it passes 0 and relies on the stipend the
	/// EVM grants any call that moves value. We use a heuristic to detect both patterns. Such a
	/// call gets the stipend, because the fixed 2300 is tailored to Ethereum's gas scale. Its
	/// callee, and every frame the callee creates, cannot write persistent storage, move value,
	/// or create or terminate contracts, none of which the stipend pays for on Ethereum. A
	/// read-only call is never a `transfer` or `send`, but still gets the stipend at 2300 gas.
	pub fn new(value: U256, gas_limit: Option<u64>, read_only: bool) -> Self {
		use revm::interpreter::gas::CALL_STIPEND;
		let moves_value = !value.is_zero();
		let has_transfer_or_send_shape =
			matches!((moves_value, gas_limit), (false, Some(CALL_STIPEND)) | (true, Some(0)));
		Self { moves_value, has_transfer_or_send_shape, read_only }
	}

	/// Returns whether the call gets the stipend.
	pub fn gets_stipend(&self) -> bool {
		self.moves_value || self.has_transfer_or_send_shape
	}

	/// Returns whether the callee is stipend-limited.
	pub fn is_stipend_limited(&self) -> bool {
		self.has_transfer_or_send_shape && !self.read_only
	}

	/// Returns the protections the call sets for the callee.
	pub fn protections(&self) -> CallProtections {
		CallProtections {
			reentrancy: ReentrancyProtection::AllowReentry,
			read_only: self.read_only,
			stipend_limited: self.is_stipend_limited(),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		access_list::{Access, CodeLoadItems, StorageOp, Warmth},
		metering::TransactionMeter,
		test_utils::ALICE,
		tests::{ExtBuilder, Test},
	};

	fn load_warmth(info: Warmth, blob: Warmth) -> Summarized<CodeLoadWarmth> {
		Summarized::from_warmths(CodeLoadItems::new(H256::zero()), [info, blob])
	}

	fn load_warmth_at(both: Warmth) -> Summarized<CodeLoadWarmth> {
		load_warmth(both, both)
	}

	#[test]
	fn code_load_cold_hot_pricing() {
		let code_len = 1024_u32;
		for code_type in [BytecodeType::Pvm, BytecodeType::Evm] {
			let cold = code_load_weight(
				code_len,
				code_type,
				load_warmth_at(Warmth::new_cold_non_revertible()),
			);
			let hot =
				code_load_weight(code_len, code_type, load_warmth_at(Warmth::new_read_paid()));
			assert!(cold.ref_time() > hot.ref_time(), "{code_type:?}: cold={cold:?} hot={hot:?}");
			assert_eq!(hot.proof_size(), 0, "{code_type:?}: {hot:?}");
			let both_reads_proof = <Test as Config>::WeightInfo::code_load(0).proof_size();
			assert!(
				cold.proof_size() >= both_reads_proof + u64::from(code_len),
				"{code_type:?}: cold={cold:?} both_reads_proof={both_reads_proof} \
				 code_len={code_len}",
			);
			let hot_info_cold_blob = code_load_weight(
				code_len,
				code_type,
				load_warmth(Warmth::new_read_paid(), Warmth::new_cold_non_revertible()),
			);
			assert!(
				hot_info_cold_blob.proof_size() >= both_reads_proof + u64::from(code_len),
				"{code_type:?}: hot_info_cold_blob={hot_info_cold_blob:?} \
				 both_reads_proof={both_reads_proof} code_len={code_len}",
			);

			let twice_as_long = code_load_weight(
				code_len * 2,
				code_type,
				load_warmth_at(Warmth::new_cold_non_revertible()),
			);
			assert!(
				twice_as_long.proof_size().saturating_sub(cold.proof_size()) >= u64::from(code_len),
				"{code_type:?}: twice={twice_as_long:?} cold={cold:?} code_len={code_len}",
			);

			// The bytes alone, with the entries' touches subtracted out.
			let bytes_of = |load: Summarized<CodeLoadWarmth>| {
				code_load_weight(code_len, code_type, load)
					.saturating_sub(code_load_weight(0, code_type, load))
			};
			let hot_blob = Warmth::new_read_paid();
			let hot_blob_bytes = bytes_of(load_warmth_at(hot_blob));
			assert!(hot_blob_bytes.ref_time() > 0, "{code_type:?}: {hot_blob_bytes:?}");
			let empty_blob = Token::<Test>::weight(&CodeLoadToken::Blob {
				warmth: hot_blob,
				code_len: 0,
				code_type,
			});
			assert_eq!(empty_blob.proof_size(), 0, "{code_type:?}");
			if matches!(code_type, BytecodeType::Evm) {
				assert_eq!(empty_blob, Weight::zero());
			}
		}

		let rollback = <Test as Config>::WeightInfo::access_list_rollback_address_amortization();
		let empty_blob = |load| code_load_weight(0, BytecodeType::Evm, load);
		assert_eq!(
			empty_blob(load_warmth_at(Warmth::new_cold_revertible()))
				.saturating_sub(empty_blob(load_warmth_at(Warmth::new_cold_non_revertible()))),
			rollback.saturating_mul(CodeLoadItems::new(H256::zero()).entry_count().into()),
		);
	}

	#[test]
	fn an_instantiate_load_pays_for_the_code_info_write_exactly_when_owed() {
		let flat_cost = |info_op, info, blob| {
			let load = CodeLoadItems::with_info_op(H256::zero(), info_op);
			<CodeLoadToken as Token<Test>>::weight(&CodeLoadToken::Flat(Summarized::from_warmths(
				load,
				[info, blob],
			)))
		};
		// What a writing load costs on top of one that only reads.
		let owed_for_the_info_write = |info, blob| {
			flat_cost(StorageOp::Write, info, blob).saturating_sub(flat_cost(
				StorageOp::Read,
				info,
				blob,
			))
		};
		let cold = Warmth::new_cold_non_revertible();
		let read_paid = Warmth::new_read_paid();
		let write_paid = Warmth::new_write_paid();
		// The cold bench measures the write; the hot bench writes nothing.
		let info_write_at_cold = <Test as Config>::WeightInfo::code_load(1)
			.saturating_sub(<Test as Config>::WeightInfo::code_load(0));
		let info_write_at_hot = runtime_costs::deferred_write_cost::<Test>();
		let journal = runtime_costs::access_list_upgrade_overhead::<Test>(
			crate::access_list::KeyFamily::PalletStorageSlot,
		);

		for (case, info, blob, owed) in [
			("cold info, cold blob", cold, cold, info_write_at_cold),
			("cold info, hot blob", cold, read_paid, info_write_at_cold),
			("read-paid info, hot blob", read_paid, read_paid, info_write_at_hot + journal),
			("read-paid info, cold blob", read_paid, cold, info_write_at_cold),
			("write-paid info, hot blob", write_paid, read_paid, Weight::zero()),
			("write-paid info, cold blob", write_paid, cold, Weight::zero()),
		] {
			assert_eq!(owed_for_the_info_write(info, blob), owed, "{case}");
		}
	}

	#[test]
	fn pvm_memory_is_charged_for_the_declared_pages() {
		let page = limits::PAGE_SIZE;
		let token = |rw_data_pages, rw_data_init_pages, stack_pages| PvmMemoryToken {
			rw_data_pages,
			rw_data_init_pages,
			stack_pages,
		};
		for ((rw_data_size, rw_data_init_len, stack_size), expected) in [
			((0, 0, 0), token(0, 0, 0)),
			((1, 0, 1), token(1, 0, 1)),
			((page, 0, page), token(1, 0, 1)),
			((page + 1, 0, 2 * page + 1), token(2, 0, 3)),
			// The interpreter rounds the buffers to powers of two. It zeroes the declared pages.
			((33 * page, 0, 3 * page), token(33, 0, 3)),
			((32 * page + 12, 0, 32 * page), token(33, 0, 32)),
			// Pages with initial contents are copied from the code instead.
			((33 * page, 1, 0), token(32, 1, 0)),
			((33 * page, page, 0), token(32, 1, 0)),
			((33 * page, page + 1, 0), token(31, 2, 0)),
			((33 * page, 33 * page, 0), token(0, 33, 0)),
			((2 * page + 100, 2 * page + 100, 0), token(0, 3, 0)),
			((u32::MAX, 0, u32::MAX), token(1 << 20, 0, 1 << 20)),
			((u32::MAX, u32::MAX, 0), token(0, 1 << 20, 0)),
		] {
			let charged = PvmMemoryToken::new(rw_data_size, rw_data_init_len, stack_size);
			assert_eq!(
				charged, expected,
				"sizes = {rw_data_size}, {rw_data_init_len}, {stack_size}"
			);

			// They are the pages the interpreter allocates for the regions.
			let Ok(memory_map) = polkavm_common::abi::MemoryMapBuilder::new(page)
				.rw_data_size(rw_data_size)
				.stack_size(stack_size)
				.build()
			else {
				continue;
			};
			assert_eq!(
				(charged.rw_data_pages + charged.rw_data_init_pages) * page,
				memory_map.rw_data_size()
			);
			assert_eq!(charged.stack_pages * page, memory_map.stack_size());
		}

		// Only the slopes of the benchmarks are charged: no memory costs nothing.
		assert_eq!(pvm_memory_weight(0, 0, 0), Weight::zero());
		let per_page = |weight_of: fn(u32) -> Weight| slope(weight_of, 1);
		let rw_data_page = per_page(<Test as Config>::WeightInfo::pvm_memory_rw_data_per_page);
		let rw_data_init_page =
			per_page(<Test as Config>::WeightInfo::pvm_memory_rw_data_init_per_page);
		let stack_page = per_page(<Test as Config>::WeightInfo::pvm_memory_stack_per_page);
		assert!(
			[rw_data_page, stack_page, rw_data_init_page]
				.iter()
				.all(|weight| weight.ref_time() > 0 && weight.proof_size() == 0)
		);
		assert_eq!(pvm_memory_weight(page, 0, 0), rw_data_page);
		assert_eq!(pvm_memory_weight(0, 0, page), stack_page);
		assert_eq!(pvm_memory_weight(page, page, 0), rw_data_init_page);
		assert_eq!(
			pvm_memory_weight(33 * page, page + 1, 3 * page),
			rw_data_page
				.saturating_mul(31)
				.saturating_add(rw_data_init_page.saturating_mul(2))
				.saturating_add(stack_page.saturating_mul(3)),
		);
	}

	#[test]
	fn frame_memory_is_charged_for_pvm_code_only() {
		ExtBuilder::default().build().execute_with(|| {
			let new_meter = |weight_limit| {
				TransactionMeter::<Test>::new_from_limits(weight_limit, u128::MAX)
					.expect("a weight-and-deposit meter always builds")
			};
			let (rw_data_pages, stack_pages, rw_data_init_pages) = (31, 3, 2);
			let pvm_code = crate::call_builder::VmBinaryModule::with_memory(
				rw_data_pages,
				stack_pages,
				rw_data_init_pages,
			)
			.code;
			let memory_weight = pvm_memory_weight(
				(rw_data_pages + rw_data_init_pages) * limits::PAGE_SIZE,
				rw_data_init_pages * limits::PAGE_SIZE,
				stack_pages * limits::PAGE_SIZE,
			);

			let pvm = ContractBlob::<Test>::from_pvm_code(pvm_code, ALICE).unwrap();
			let mut meter = new_meter(Weight::MAX);
			pvm.charge_frame_memory(&mut meter).unwrap();
			assert_eq!(meter.weight_consumed(), memory_weight);

			// A meter that cannot pay is left as it was.
			let mut meter = new_meter(memory_weight.saturating_sub(Weight::from_parts(1, 0)));
			assert_eq!(pvm.charge_frame_memory(&mut meter), Err(Error::<Test>::OutOfGas.into()));
			assert_eq!(meter.weight_consumed(), Weight::zero());

			// The EVM interpreter charges for its memory as it grows.
			let evm = ContractBlob::<Test>::from_evm_runtime_code(vec![0], ALICE).unwrap();
			let mut meter = new_meter(Weight::MAX);
			evm.charge_frame_memory(&mut meter).unwrap();
			assert_eq!(meter.weight_consumed(), Weight::zero());

			// PVM code that does not parse is rejected when its call is prepared.
			let malformed = ContractBlob::<Test> {
				code: CodeBytes::Pvm(vec![0; 64].into()),
				code_info: CodeInfo::new(ALICE),
				code_hash: H256::zero(),
			};
			let mut meter = new_meter(Weight::MAX);
			malformed.charge_frame_memory(&mut meter).unwrap();
			assert_eq!(meter.weight_consumed(), Weight::zero());
		});
	}

	#[test]
	fn a_load_charges_each_read_before_making_it() {
		ExtBuilder::default().build().execute_with(|| {
			let code = vec![0u8; 1024];
			let code_len = code.len() as u32;
			let mut code_info = CodeInfo::<Test>::new(ALICE);
			code_info.code_len = code_len;
			let stored = H256::repeat_byte(1);
			<CodeInfoOf<Test>>::insert(stored, code_info.clone());
			<PristineCode<Test>>::insert(stored, code.clone());
			let blob_missing = H256::repeat_byte(2);
			<CodeInfoOf<Test>>::insert(blob_missing, code_info);

			let cold = load_warmth_at(Warmth::new_cold_non_revertible());
			let new_meter = |weight_limit| {
				TransactionMeter::<Test>::new_from_limits(weight_limit, u128::MAX)
					.expect("a weight-and-deposit meter always builds")
			};

			let mut meter = new_meter(Weight::MAX);
			let loaded = ContractBlob::<Test>::from_storage_with_warmth(stored, &mut meter, cold)
				.expect("the load fits");
			assert_eq!(loaded.code(), &code[..]);
			assert_eq!(
				meter.weight_consumed(),
				code_load_weight(code_len, BytecodeType::Pvm, cold)
			);

			let flat_cost = Token::<Test>::weight(&CodeLoadToken::Flat(cold));
			let mut meter = new_meter(flat_cost);
			assert_eq!(
				ContractBlob::<Test>::from_storage_with_warmth(blob_missing, &mut meter, cold)
					.map(|_| ()),
				Err(Error::<Test>::OutOfGas.into()),
			);
			assert_eq!(meter.weight_consumed(), flat_cost);

			let mut meter = new_meter(Weight::zero());
			let info_missing = H256::repeat_byte(3);
			assert_eq!(
				ContractBlob::<Test>::from_storage_with_warmth(info_missing, &mut meter, cold)
					.map(|_| ()),
				Err(Error::<Test>::OutOfGas.into()),
			);
		});
	}
}
