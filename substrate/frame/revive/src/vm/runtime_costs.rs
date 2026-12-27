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

use crate::{
	Config, H256,
	access_list::{
		CallWarmth, KeyFamily, StorageItems, StorageOp, Summarized, TransferWarmth, Warmth,
		WarmthSummary,
	},
	limits,
	metering::Token,
	weightinfo_extension::OnFinalizeBlockParts,
	weights::WeightInfo,
};
use frame_support::{defensive_assert, traits::Get, weights::Weight};

/// Smallest init code length the `evm_instantiate*` benchmarks run at.
pub const BENCH_MIN_EVM_INIT_CODE_LEN: u32 = 1;

/// Width in bits of a `num_bigint` digit on the build target.
///
/// `num_bigint` stores numbers in `u64` digits on targets with 64-bit pointers and in `u32` digits
/// otherwise; this constant follows the same selection. The modexp arithmetic works on whole
/// digits, and its odd-modulus path does constant work per exponent digit, so
/// [`RuntimeCosts::Modexp`] counts the odd-modulus exponent and the modulus length in these
/// digits.
pub const NUM_BIGINT_DIGIT_BITS: u32 = if cfg!(target_pointer_width = "64") { 64 } else { 32 };

/// The proof size of one first read of `AccountInfoOf`, estimated as the benchmark CLI estimates
/// it (`MaxEncodedLen` mode, `writer.rs`): the storage's `max_size` (its hashed key and value)
/// plus the trie overhead of a map assumed to hold up to 1,000,000 entries, five layers of
/// 15 × 33 B. Test `beneficiary_account_info_read_proof_size_matches_the_storage` derives it from
/// `AccountInfoOf`'s storage info, so a change of hasher or value turns it red.
///
/// `RuntimeCosts::Terminate` charges this read on both arms: the payout's existential-deposit
/// predicate (step B, C1: `Stack::needs_ed_from_origin` → `ed_follows_frame_lifecycle` →
/// `AccountInfo::is_contract`) reads the beneficiary's `AccountInfoOf`, which neither the
/// `seal_terminate` nor the `seal_terminate_logic` benchmark measures. It is charged even where
/// the read is skipped (a beneficiary created in this transaction, or nothing to pay out).
///
/// The `MaxEncodedLen` estimate is used on purpose. The SDK's revive weights are generated with
/// `pov_mode = Measured`, where the CLI charges the measured bytes of a read plus the same trie
/// overhead, so 2,792 B is the upper bound of what such a read would be charged. The CLI's
/// per-prefix term is not added: the terminating contract's own `AccountInfoOf` is read when its
/// frame loads, so the prefix is already in the proof. If the revive weights are
/// regenerated on this fork, `seal_terminate`'s benchmark (which pays a beneficiary that is not
/// whitelisted) would itself record this read, and this extra charge should then be removed so it
/// is not counted twice.
pub const BENEFICIARY_ACCOUNT_INFO_READ_PROOF_SIZE: u64 = 317 + 5 * 15 * 33;

/// One read of the termination beneficiary's `AccountInfoOf`, see
/// [`BENEFICIARY_ACCOUNT_INFO_READ_PROOF_SIZE`].
fn beneficiary_account_info_read<T: Config>() -> Weight {
	T::DbWeight::get()
		.reads(1)
		.saturating_add(Weight::from_parts(0, BENEFICIARY_ACCOUNT_INFO_READ_PROOF_SIZE))
}

#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[derive(Copy, Clone)]
pub enum RuntimeCosts {
	/// Base Weight of calling a host function.
	HostFn,
	/// Weight of exposing zeroed EVM memory and, when needed, allocating a replacement buffer.
	/// Both sizes are in 32-byte words. Zero allocation words means the existing buffer is kept.
	EvmMemoryGrow { words: u32, allocation_words: u32 },
	/// Weight of allocating and copying EVM output data, in bytes.
	EvmMemoryCopyOut(u32),
	/// Per-byte weight of copying data into EVM memory; the op-code pays its fixed cost.
	EvmCopyToContract(u32),
	/// Weight charged for executing the extcodecopy instruction.
	ExtCodeCopy(u32),
	/// Weight charged for copying data from the sandbox.
	CopyFromContract(u32),
	/// Weight charged for copying data to the sandbox.
	CopyToContract(u32),
	/// Weight of calling `seal_call_data_load``.
	CallDataLoad,
	/// Weight of calling `seal_call_data_copy`.
	CallDataCopy(u32),
	/// Weight of calling `seal_caller`.
	Caller,
	/// Weight of calling `seal_call_data_size`.
	CallDataSize,
	/// Weight of calling `seal_return_data_size`.
	ReturnDataSize,
	/// Weight of calling `toAccountId` on the `System` pre-compile.
	ToAccountId,
	/// Weight of calling `seal_origin`.
	Origin,
	/// Weight of calling `seal_code_hash`.
	CodeHash,
	/// Weight of calling `ownCodeHash` on the `System` pre-compile.
	OwnCodeHash,
	/// Weight of calling `seal_code_size`.
	CodeSize,
	/// Weight of calling `callerIsOrigin` on the `System` pre-compile.
	CallerIsOrigin,
	/// Weight of calling `callerIsRoot` on the `System` pre-compile.
	CallerIsRoot,
	/// Weight of calling `originIsRoot` on the `System` pre-compile.
	OriginIsRoot,
	/// Weight of calling `seal_address`.
	Address,
	/// Weight of calling `seal_ref_time_left`.
	RefTimeLeft,
	/// Weight of calling `weightLeft` on the `System` pre-compile.
	WeightLeft,
	/// Weight of calling `seal_balance`.
	Balance,
	/// Weight of calling `seal_balance_of`.
	BalanceOf,
	/// Weight of calling `seal_value_transferred`.
	ValueTransferred,
	/// Weight of calling `minimumBalance` on the `System` pre-compile.
	MinimumBalance,
	/// Weight of calling `burn` on the `System` pre-compile.
	/// parameter `dust` indicates whether the amount has a `dust` value.
	Burn { dust: bool },
	/// Weight of calling `seal_block_number`.
	BlockNumber,
	/// Weight of calling `seal_block_hash`.
	BlockHash,
	/// Weight of calling `seal_block_author`.
	BlockAuthor,
	/// Weight of calling `seal_gas_price`.
	GasPrice,
	/// Weight of calling `seal_base_fee`.
	BaseFee,
	/// Weight of calling `seal_now`.
	Now,
	/// Weight of calling `seal_gas_limit`.
	GasLimit,
	/// Weight of calling `seal_terminate`, from the PVM host function, the EVM `SELFDESTRUCT`
	/// and the system precompile's `terminate`, plus one `AccountInfoOf` read for the payout's
	/// existential-deposit predicate (see [`BENEFICIARY_ACCOUNT_INFO_READ_PROOF_SIZE`]).
	Terminate { code_removed: bool },
	/// Weight of calling `seal_deposit_event` with the given number of topics and event size.
	///
	/// `len` is the size of the data field. The per-byte charges for storing the event and adding
	/// it to the receipt apply to the topic bytes (32 per topic) plus `len`, the byte count the
	/// `on_finalize_per_event_data` benchmark measures. The topic count is clamped to
	/// [`limits::NUM_EVENT_TOPICS`] for these charges. The event sink only accepts
	/// [`ContractLogTopics`](crate::ContractLogTopics), which holds at most that many topics, so
	/// no stored event has more topics than that. A caller that passes the number of topics it
	/// stores as `num_topic` is charged for every stored topic byte.
	DepositEvent { num_topic: u32, len: u32 },
	/// Weight of `seal_set_storage` / `seal_set_transient_storage`. `kind` picks
	/// the persistent (cold/hot) or transient bench.
	SetStorage { new_bytes: u32, old_bytes: u32, kind: StorageAccessKind },
	/// Weight of the `clearStorage` precompile / `seal_clear_transient_storage`.
	ClearStorage { len: u32, kind: StorageAccessKind },
	/// Weight of the `containsStorage` precompile / `seal_contains_transient_storage`.
	ContainsStorage { len: u32, kind: StorageAccessKind },
	/// Weight of `seal_get_storage` / `seal_get_transient_storage`.
	GetStorage { len: u32, kind: StorageAccessKind },
	/// Weight of the `takeStorage` precompile / `seal_take_transient_storage`.
	TakeStorage { len: u32, kind: StorageAccessKind },
	/// Base weight of a call-family operation.
	CallBase(Summarized<CallWarmth>),
	/// Weight of the chained-delegation check.
	ChainedDelegationCheck(Summarized<Warmth>),
	/// Weight of calling a precompile.
	PrecompileBase,
	/// Weight of calling a precompile that has a contract info.
	PrecompileWithInfoBase,
	/// Weight of reading and decoding the input to a precompile.
	PrecompileDecode(u32),
	/// Weight of the transfer performed during a call.
	CallTransferSurcharge(TransferAccessKind),
	/// Weight of paying the existential deposit of the receiver of a value transfer in the first
	/// frame. It is the difference between `seal_call_transfer` and
	/// `seal_call_transfer_to_existing`. A nested call pays it as part of
	/// [`Self::CallTransferSurcharge`].
	ExistentialDepositTopUp { dust: bool },
	/// Weight per byte that is cloned by supplying the `CLONE_INPUT` flag.
	CallInputCloned(u32),
	/// Weight of calling `seal_instantiate`.
	Instantiate { input_data_len: u32, balance_transfer: bool, dust_transfer: bool },
	/// Weight of calling `Create` opcode.
	Create { init_code_len: u32, balance_transfer: bool, dust_transfer: bool },
	/// Weight of registering the accesses counted in the summary in the access list.
	AccessListRegistration(WarmthSummary),
	/// Weight of calling `Ripemd160` precompile for the given input size.
	Ripemd160(u32),
	/// Weight of calling `Sha256` precompile for the given input size.
	HashSha256(u32),
	/// Weight of calling the `System::hashBlake256` precompile function for the given input
	HashKeccak256(u32),
	/// Weight of calling the `System::hash_blake2_256` precompile function for the given input
	/// size.
	HashBlake256(u32),
	/// Weight of calling `System::hashBlake128` precompile function for the given input size.
	HashBlake128(u32),
	/// Weight of calling `ECERecover` precompile.
	EcdsaRecovery,
	/// Weight of calling `P256Verify` precompile.
	P256Verify,
	/// Weight of calling `seal_sr25519_verify` for the given input size.
	Sr25519Verify(u32),
	/// Weight charged by a precompile.
	Precompile(Weight),
	/// Weight of calling `ecdsa_to_eth_address`
	EcdsaToEthAddress,
	/// Weight of calling `get_immutable_dependency`
	GetImmutableData(u32),
	/// Weight of calling `set_immutable_dependency`
	SetImmutableData(u32),
	/// Weight of calling `Bn128Add` precompile
	Bn128Add,
	/// Weight of calling `Bn128Add` precompile
	Bn128Mul,
	/// Weight of calling `Bn128Pairing` precompile for the given number of input pairs.
	Bn128Pairing(u32),
	/// Weight of calling `Identity` precompile for the given number of input length.
	Identity(u32),
	/// Weight of calling `Blake2F` precompile for the given number of rounds.
	Blake2F(u32),
	/// Weight of calling the `Modexp` precompile.
	///
	/// `exp_bits` is the bit length of the exponent value, `mod_len` the declared modulus length
	/// in bytes, and `mod_is_even` selects the `modexp_even_*` benchmarks over the `modexp_odd_*`
	/// ones. The benchmarks run with a 1024-byte base, the longest the precompile accepts, so the
	/// weight covers every base length.
	///
	/// An odd modulus is charged per exponent digit of `num_bigint` on the build target, 32 bits
	/// on 32-bit targets such as wasm32 and 64 bits on targets with 64-bit pointers, an even one
	/// per exponent bit. The benchmark component counts the digits or bits beyond the first, and
	/// a zero exponent is charged as one digit or one bit. The benchmarks cover exponents up to 32
	/// digits (odd) or 1024 bits (even); a longer exponent extends the same line, because both
	/// modpow paths do constant work per digit or bit.
	///
	/// The benchmarks run at moduli of 32, 128, 256, 512 and 1024 bytes. A modulus of at most 32
	/// bytes pays the 32-byte benchmark. A longer one is rounded up to whole digits and
	/// interpolated linearly in digits between the two neighbouring benchmarks. Above 1024 bytes,
	/// which the precompile rejects before charging, the 1024-byte benchmark is multiplied by
	/// `f * f`, where `f` is the modulus length in digits divided by the 1024-byte length in
	/// digits, rounded up.
	Modexp { exp_bits: u32, mod_len: u32, mod_is_even: bool },
	/// Weight of processing EIP-7702 authorization tuples.
	///
	/// `invalid_accounts` covers every tuple that produced no state change: those that
	/// fail the chain-id check, fail signature recovery, or pass recovery but then fail
	/// validation (bad nonce, non-EOA authority, etc.) or post-validation (set_delegation
	/// error). All are billed at the signature-recovery cost — a conservative over-estimate
	/// for the chain-id failures, which bail before recovery — and incur no
	/// account creation/update work.
	Delegations { new_accounts: u32, existing_accounts: u32, invalid_accounts: u32 },
}

/// For functions that modify storage, benchmarks are performed with one item in the
/// storage. To account for the worst-case scenario, the weight of the overhead of
/// writing to or reading from full storage is included. For transient storage writes,
/// the rollback weight is added to reflect the worst-case scenario for this operation.
macro_rules! cost_storage {
    (write_transient, $name:ident $(, $arg:expr )*) => {
        T::WeightInfo::$name($( $arg ),*)
            .saturating_add(T::WeightInfo::rollback_transient_storage())
            .saturating_add(T::WeightInfo::set_transient_storage_full()
            .saturating_sub(T::WeightInfo::set_transient_storage_empty()))
    };

    (read_transient, $name:ident $(, $arg:expr )*) => {
        T::WeightInfo::$name($( $arg ),*)
            .saturating_add(T::WeightInfo::get_transient_storage_full()
            .saturating_sub(T::WeightInfo::get_transient_storage_empty()))
    };

    (write_cold, $name:ident $(, $arg:expr )*) => {
        T::WeightInfo::$name($( $arg ),*)
            .saturating_add(T::WeightInfo::set_storage_full()
            .saturating_sub(T::WeightInfo::set_storage_empty()))
    };

    (read_cold, $name:ident $(, $arg:expr )*) => {
        T::WeightInfo::$name($( $arg ),*)
            .saturating_add(T::WeightInfo::get_storage_full()
            .saturating_sub(T::WeightInfo::get_storage_empty()))
    };
}

macro_rules! cost_args {
	// cost_args!(name, a, b, c) -> T::WeightInfo::name(a, b, c).saturating_sub(T::WeightInfo::name(0, 0, 0))
	($name:ident, $( $arg: expr ),+) => {
		(T::WeightInfo::$name($( $arg ),+).saturating_sub(cost_args!(@call_zero $name, $( $arg ),+)))
	};
	// Transform T::WeightInfo::name(a, b, c) into T::WeightInfo::name(0, 0, 0)
	(@call_zero $name:ident, $( $arg:expr ),*) => {
		T::WeightInfo::$name($( cost_args!(@replace_token $arg) ),*)
	};
	// Replace the token with 0.
	(@replace_token $_in:tt) => { 0 };
}

impl RuntimeCosts {
	/// Computes the extra ref_time a hot state read pays to look up the block's overlay.
	fn hot_storage_overlay_overhead<T: Config>() -> Weight {
		let per_read = |weight_fn: fn(u32) -> Weight| weight_fn(1).saturating_sub(weight_fn(0));
		per_read(T::WeightInfo::overlay_probe_full)
			.saturating_sub(per_read(T::WeightInfo::overlay_probe_empty))
	}

	/// Computes the surcharge a write owes on a key that only paid for a read.
	fn write_surcharge<T: Config>(summary: WarmthSummary) -> Weight {
		deferred_write_cost::<T>().saturating_mul(summary.upgrades().into())
	}
}

/// Computes the overhead the access list adds to an access.
fn access_list_overhead<T: Config>(summary: WarmthSummary) -> Weight {
	let key_family = summary.key_family();
	let hot_weight = access_list_hot_touch_overhead::<T>(key_family);
	let upgrade_weight = access_list_upgrade_overhead::<T>(key_family);
	if summary.all_hot() {
		return hot_weight
			.saturating_mul(summary.total().into())
			.saturating_add(upgrade_weight.saturating_mul(summary.upgrades().into()));
	}

	let (cold_weight, rollback_weight) = match key_family {
		KeyFamily::ContractStorageSlot => (
			T::WeightInfo::access_list_touch_cold_full()
				.saturating_sub(T::WeightInfo::access_list_touch_cold_empty()),
			T::WeightInfo::access_list_rollback_amortization(),
		),
		KeyFamily::PalletStorageSlot => (
			T::WeightInfo::access_list_touch_cold_address_full()
				.saturating_sub(T::WeightInfo::access_list_touch_cold_address_empty()),
			T::WeightInfo::access_list_rollback_address_amortization(),
		),
	};
	// Mixed warmth is priced as all-cold, which must be enough for a hot entry being upgraded.
	cold_weight
		.max(hot_weight.saturating_add(upgrade_weight))
		.saturating_mul(summary.total().into())
		.saturating_add(rollback_weight.saturating_mul(summary.cold_revertible().into()))
}

/// Computes how much more a hot touch costs on a full list than on a nearly empty one.
pub fn access_list_hot_touch_overhead<T: Config>(key_family: KeyFamily) -> Weight {
	match key_family {
		KeyFamily::ContractStorageSlot => T::WeightInfo::access_list_touch_hot_full()
			.saturating_sub(T::WeightInfo::access_list_touch_hot_single_element()),
		KeyFamily::PalletStorageSlot => T::WeightInfo::access_list_touch_hot_address_full()
			.saturating_sub(T::WeightInfo::access_list_touch_hot_address_single_element()),
	}
}

/// Computes the cost of journaling a `Read` to `Write` upgrade, on top of the touch itself.
pub fn access_list_upgrade_overhead<T: Config>(key_family: KeyFamily) -> Weight {
	match key_family {
		KeyFamily::ContractStorageSlot => T::WeightInfo::access_list_touch_hot_upgrade()
			.saturating_sub(T::WeightInfo::access_list_touch_hot_full()),
		KeyFamily::PalletStorageSlot => T::WeightInfo::access_list_touch_hot_address_upgrade()
			.saturating_sub(T::WeightInfo::access_list_touch_hot_address_full()),
	}
}

/// Computes the cost a hot write adds on top of the cold read that warmed the key: re-hashing
/// its trie path when the block's storage root is computed.
pub fn deferred_write_cost<T: Config>() -> Weight {
	let db = T::DbWeight::get();
	db.writes(1).saturating_sub(db.reads(1))
}

/// Computes the cost of an access from the warmth of its entries.
///
/// Each bench measures the whole access, so the hot one applies only when every entry is hot. The
/// access list's own costs come on top for every entry accessed. The hot price pays the write
/// surcharge for every entry that paid for a read only and is now written.
pub fn weight_from_warmth_summary<T: Config>(
	summary: WarmthSummary,
	cold: impl FnOnce() -> Weight,
	hot: impl FnOnce() -> Weight,
) -> Weight {
	defensive_assert!(summary.total() > 0, "an access touches at least one state item");
	// With no entries `all_hot` is vacuously true, so charge cold instead.
	let operation_weight = if summary.all_hot() && summary.total() > 0 {
		// One overlay lookup per entry, since each stands for one state read.
		hot()
			.saturating_add(
				RuntimeCosts::hot_storage_overlay_overhead::<T>()
					.saturating_mul(summary.total().into()),
			)
			.saturating_add(RuntimeCosts::write_surcharge::<T>(summary))
	} else {
		cold()
	};
	operation_weight.saturating_add(access_list_overhead::<T>(summary))
}

/// How a storage access is priced.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageAccessKind {
	/// Persistent storage, priced by its access-list warmth.
	Persistent(Summarized<Warmth>),
	/// Transient storage, every access costs the same.
	Transient,
}

impl StorageAccessKind {
	/// Builds a persistent access priced cold, for a slot the access list does not track.
	pub fn new_persistent_cold() -> Self {
		Self::Persistent(StorageItems::summarize_single(
			Warmth::new_cold_non_revertible(),
			StorageOp::Read,
		))
	}

	/// Builds the storage access kind. `warmth` is called only for persistent storage.
	pub fn new(transient: bool, warmth: impl FnOnce() -> Summarized<Warmth>) -> Self {
		if transient { Self::Transient } else { Self::Persistent(warmth()) }
	}

	/// Computes the cost of an access of this kind.
	fn weight<T: Config>(
		self,
		cold: impl FnOnce() -> Weight,
		hot: impl FnOnce() -> Weight,
		transient: impl FnOnce() -> Weight,
	) -> Weight {
		match self {
			Self::Persistent(warmth) => {
				weight_from_warmth_summary::<T>(warmth.summary(), cold, hot)
			},
			Self::Transient => transient(),
		}
	}
}

/// How a call's value transfer is priced.
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
#[derive(Clone, Copy)]
pub enum TransferAccessKind {
	/// A transfer the access list tracks, priced by the warmth of its entries.
	Tracked {
		warmth: Summarized<TransferWarmth>,
		/// Whether the callee receives the value without an existential deposit from the origin,
		/// or `None` if unknown. See [`crate::exec::Ext::transfer_needs_ed`].
		callee_has_ed: Option<bool>,
	},
	/// A transfer the access list does not track, priced by its benchmark alone.
	Untracked { dust: bool },
}

/// Computes what a cold value transfer adds to a call.
fn cold_transfer_surcharge<T: Config>(dust: u32, callee_has_ed: Option<bool>) -> Weight {
	let to_missing_account = T::WeightInfo::seal_call_transfer(dust);
	let to_existing_account = T::WeightInfo::seal_call_transfer_to_existing(dust);
	let call_with_transfer = match callee_has_ed {
		Some(true) => to_existing_account,
		Some(false) => to_missing_account,
		// `Weight::max` is per dimension, so ref time and proof size can each be taken from either
		// of the two benches.
		None => to_missing_account.max(to_existing_account),
	};
	call_with_transfer.saturating_sub(T::WeightInfo::seal_call(0))
}

/// Computes what paying the existential deposit of the receiver adds to a value transfer.
///
/// It is the difference between a transfer to an account that needs the existential deposit
/// from the origin and one to an account that holds it.
fn ed_top_up<T: Config>(dust: u32) -> Weight {
	T::WeightInfo::seal_call_transfer(dust)
		.saturating_sub(T::WeightInfo::seal_call_transfer_to_existing(dust))
}

impl<T: Config> Token<T> for RuntimeCosts {
	fn influence_lowest_weight_limit(&self) -> bool {
		true
	}

	fn weight(&self) -> Weight {
		use self::RuntimeCosts::*;
		match *self {
			HostFn => cost_args!(noop_host_fn, 1),
			EvmMemoryGrow { words, allocation_words } => {
				let grow = cost_args!(evm_memory_grow, words);
				let allocate = if allocation_words == 0 {
					Weight::zero()
				} else {
					T::WeightInfo::evm_memory_reallocate(allocation_words)
				};
				grow.saturating_add(allocate)
			},
			EvmMemoryCopyOut(len) => {
				if len == 0 {
					Weight::zero()
				} else {
					T::WeightInfo::evm_memory_copy_out(len)
				}
			},
			// `extcodecopy` charges `CodeSize` separately; subtract it so its read isn't counted
			// twice.
			ExtCodeCopy(len) => {
				T::WeightInfo::extcodecopy(len).saturating_sub(T::WeightInfo::seal_code_size())
			},
			CopyToContract(len) => T::WeightInfo::seal_copy_to_contract(len),
			EvmCopyToContract(len) => cost_args!(seal_copy_to_contract, len),
			CopyFromContract(len) => T::WeightInfo::seal_return(len),
			CallDataSize => T::WeightInfo::seal_call_data_size(),
			ReturnDataSize => T::WeightInfo::seal_return_data_size(),
			CallDataLoad => T::WeightInfo::seal_call_data_load(),
			CallDataCopy(len) => T::WeightInfo::seal_call_data_copy(len),
			Caller => T::WeightInfo::seal_caller(),
			Origin => T::WeightInfo::seal_origin(),
			ToAccountId => T::WeightInfo::to_account_id(),
			CodeHash => T::WeightInfo::seal_code_hash(),
			CodeSize => T::WeightInfo::seal_code_size(),
			OwnCodeHash => T::WeightInfo::own_code_hash(),
			CallerIsOrigin => T::WeightInfo::caller_is_origin(),
			CallerIsRoot => T::WeightInfo::caller_is_root(),
			OriginIsRoot => T::WeightInfo::origin_is_root(),
			Address => T::WeightInfo::seal_address(),
			RefTimeLeft => T::WeightInfo::seal_ref_time_left(),
			WeightLeft => T::WeightInfo::weight_left(),
			Balance => T::WeightInfo::seal_balance(),
			BalanceOf => T::WeightInfo::seal_balance_of(),
			ValueTransferred => T::WeightInfo::seal_value_transferred(),
			MinimumBalance => T::WeightInfo::minimum_balance(),
			Burn { dust } => T::WeightInfo::burn(dust.into()),
			BlockNumber => T::WeightInfo::seal_block_number(),
			BlockHash => T::WeightInfo::seal_block_hash(),
			BlockAuthor => T::WeightInfo::seal_block_author(),
			GasPrice => T::WeightInfo::seal_gas_price(),
			BaseFee => T::WeightInfo::seal_base_fee(),
			Now => T::WeightInfo::seal_now(),
			GasLimit => T::WeightInfo::seal_gas_limit(),
			Terminate { code_removed } => {
				// logic only runs if code is removed
				if code_removed {
					T::WeightInfo::seal_terminate(code_removed.into())
						.saturating_add(T::WeightInfo::seal_terminate_logic())
				} else {
					T::WeightInfo::seal_terminate(code_removed.into())
				}
				.saturating_add(beneficiary_account_info_read::<T>())
			},
			DepositEvent { num_topic, len } => {
				let topic_bytes =
					num_topic.min(limits::NUM_EVENT_TOPICS) * H256::len_bytes() as u32;
				let event_bytes = len.saturating_add(topic_bytes);
				T::WeightInfo::seal_deposit_event(num_topic, len)
					.saturating_add(T::WeightInfo::on_finalize_block_per_event(event_bytes))
					.saturating_add(Weight::from_parts(
						limits::EXTRA_EVENT_CHARGE_PER_BYTE.saturating_mul(event_bytes.into()),
						0,
					))
			},
			SetStorage { new_bytes, old_bytes, kind } => kind.weight::<T>(
				|| cost_storage!(write_cold, seal_set_storage, new_bytes, old_bytes),
				|| T::WeightInfo::seal_set_storage_hot(new_bytes, old_bytes),
				|| cost_storage!(write_transient, seal_set_transient_storage, new_bytes, old_bytes),
			),
			ClearStorage { len, kind } => kind.weight::<T>(
				|| cost_storage!(write_cold, clear_storage, len),
				|| T::WeightInfo::clear_storage_hot(len),
				|| cost_storage!(write_transient, seal_clear_transient_storage, len),
			),
			ContainsStorage { len, kind } => kind.weight::<T>(
				|| cost_storage!(read_cold, contains_storage, len),
				|| T::WeightInfo::contains_storage_hot(len),
				|| cost_storage!(read_transient, seal_contains_transient_storage, len),
			),
			GetStorage { len, kind } => kind.weight::<T>(
				|| cost_storage!(read_cold, seal_get_storage, len),
				|| T::WeightInfo::seal_get_storage_hot(len),
				|| cost_storage!(read_transient, seal_get_transient_storage, len),
			),
			TakeStorage { len, kind } => kind.weight::<T>(
				|| cost_storage!(write_cold, take_storage, len),
				|| T::WeightInfo::take_storage_hot(len),
				|| cost_storage!(write_transient, seal_take_transient_storage, len),
			),
			CallBase(warmth) => match warmth.entries() {
				CallWarmth::Plain { .. } => weight_from_warmth_summary::<T>(
					warmth.summary(),
					|| T::WeightInfo::seal_call(0),
					T::WeightInfo::seal_call_hot,
				),
				CallWarmth::Delegate { .. } => weight_from_warmth_summary::<T>(
					warmth.summary(),
					T::WeightInfo::seal_delegate_call,
					T::WeightInfo::seal_delegate_call_hot,
				),
			},
			ChainedDelegationCheck(warmth) => weight_from_warmth_summary::<T>(
				warmth.summary(),
				T::WeightInfo::chained_delegation_check,
				T::WeightInfo::chained_delegation_check_hot,
			)
			// The check searches its entry twice, but the access-list overhead prices only one.
			.saturating_add(access_list_hot_touch_overhead::<T>(warmth.summary().key_family())),
			PrecompileBase => T::WeightInfo::seal_call_precompile(0, 0),
			PrecompileWithInfoBase => T::WeightInfo::seal_call_precompile(1, 0),
			PrecompileDecode(len) => cost_args!(seal_call_precompile, 0, len),
			CallTransferSurcharge(TransferAccessKind::Untracked { dust }) => {
				cold_transfer_surcharge::<T>(dust.into(), None)
			},
			CallTransferSurcharge(TransferAccessKind::Tracked { warmth, callee_has_ed }) => {
				let dust = u32::from(warmth.entries().dust);
				weight_from_warmth_summary::<T>(
					warmth.summary(),
					|| cold_transfer_surcharge::<T>(dust, callee_has_ed),
					|| {
						let top_up = match callee_has_ed {
							Some(true) => Weight::zero(),
							Some(false) | None => ed_top_up::<T>(dust),
						};
						T::WeightInfo::seal_call_transfer_hot(dust)
							.saturating_sub(T::WeightInfo::seal_call_hot())
							.saturating_add(top_up)
					},
				)
			},
			ExistentialDepositTopUp { dust } => ed_top_up::<T>(dust.into()),
			CallInputCloned(len) => cost_args!(seal_call, len),
			Instantiate { input_data_len, balance_transfer, dust_transfer } => {
				let transfer = if balance_transfer || dust_transfer {
					T::WeightInfo::seal_instantiate_transfer(dust_transfer.into())
						.saturating_sub(T::WeightInfo::seal_instantiate(0))
				} else {
					Weight::zero()
				};
				T::WeightInfo::seal_instantiate(input_data_len).saturating_add(transfer)
			},
			Create { init_code_len, balance_transfer, dust_transfer } => {
				let transfer = if balance_transfer || dust_transfer {
					T::WeightInfo::evm_instantiate_transfer(dust_transfer.into())
						.saturating_sub(T::WeightInfo::evm_instantiate(BENCH_MIN_EVM_INIT_CODE_LEN))
				} else {
					Weight::zero()
				};
				T::WeightInfo::evm_instantiate(init_code_len).saturating_add(transfer)
			},
			AccessListRegistration(summary) => access_list_overhead::<T>(summary),
			HashSha256(len) => T::WeightInfo::sha2_256(len),
			Ripemd160(len) => T::WeightInfo::ripemd_160(len),
			HashKeccak256(len) => T::WeightInfo::seal_hash_keccak_256(len),
			HashBlake256(len) => T::WeightInfo::hash_blake2_256(len),
			HashBlake128(len) => T::WeightInfo::hash_blake2_128(len),
			EcdsaRecovery => T::WeightInfo::ecdsa_recover(),
			P256Verify => T::WeightInfo::p256_verify(),
			Sr25519Verify(len) => T::WeightInfo::seal_sr25519_verify(len),
			Precompile(weight) => weight,
			EcdsaToEthAddress => T::WeightInfo::seal_ecdsa_to_eth_address(),
			GetImmutableData(len) => T::WeightInfo::seal_get_immutable_data(len),
			SetImmutableData(len) => T::WeightInfo::seal_set_immutable_data(len),
			Bn128Add => T::WeightInfo::bn128_add(),
			Bn128Mul => T::WeightInfo::bn128_mul(),
			Bn128Pairing(len) => T::WeightInfo::bn128_pairing(len),
			Identity(len) => T::WeightInfo::identity(len),
			Blake2F(rounds) => T::WeightInfo::blake2f(rounds),
			Modexp { exp_bits, mod_len, mod_is_even } => {
				let (anchors, e): ([(u32, fn(u32) -> Weight); 5], u32) = if mod_is_even {
					(
						[
							(32, T::WeightInfo::modexp_even_32),
							(128, T::WeightInfo::modexp_even_128),
							(256, T::WeightInfo::modexp_even_256),
							(512, T::WeightInfo::modexp_even_512),
							(1024, T::WeightInfo::modexp_even_1024),
						],
						exp_bits.saturating_sub(1),
					)
				} else {
					(
						[
							(32, T::WeightInfo::modexp_odd_32),
							(128, T::WeightInfo::modexp_odd_128),
							(256, T::WeightInfo::modexp_odd_256),
							(512, T::WeightInfo::modexp_odd_512),
							(1024, T::WeightInfo::modexp_odd_1024),
						],
						exp_bits.div_ceil(NUM_BIGINT_DIGIT_BITS).saturating_sub(1),
					)
				};
				let digit_bytes = NUM_BIGINT_DIGIT_BITS / 8;
				let anchors = anchors.map(|(bytes, weight)| (bytes / digit_bytes, weight));
				let digits = mod_len.div_ceil(digit_bytes);
				let (top, top_weight) = anchors[4];
				match anchors.iter().zip(&anchors[1..]).find(|(_, (hi, _))| digits <= *hi) {
					None => {
						let factor = u64::from(digits.div_ceil(top));
						top_weight(e).saturating_mul(factor.saturating_mul(factor))
					},
					Some((&(lo, lo_weight), &(hi, hi_weight))) => {
						let lo_weight = lo_weight(e);
						if digits <= lo {
							lo_weight
						} else {
							let span = hi_weight(e).saturating_sub(lo_weight);
							lo_weight.saturating_add(
								span.saturating_mul(digits.saturating_sub(lo).into())
									.checked_div(hi.saturating_sub(lo).into())
									.unwrap_or(span),
							)
						}
					},
				}
			},
			Delegations { new_accounts, existing_accounts, invalid_accounts } => {
				T::WeightInfo::process_new_account_authorization(new_accounts)
					.saturating_add(T::WeightInfo::process_existing_account_authorization(
						existing_accounts,
					))
					.saturating_add(T::WeightInfo::process_invalid_authorization(invalid_accounts))
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		access_list::{
			AccessList, CallItems, MAX_ACCESS_LIST_ENTRIES, StorageItems, StorageOp, TransferItems,
		},
		exec::Key,
		tests::Test,
	};
	use alloc::{vec, vec::Vec};
	use sp_core::H160;

	/// Returns the weight the runtime charges for `cost`.
	fn weight(cost: &RuntimeCosts) -> Weight {
		<RuntimeCosts as Token<Test>>::weight(cost)
	}

	/// Both arms of `Terminate` charge the SDK's terminate weights plus one read of the
	/// beneficiary's `AccountInfoOf` (step B, C1's existential-deposit predicate).
	#[test]
	fn terminate_charges_the_beneficiary_account_info_read_on_both_arms() {
		let read = <Test as frame_system::Config>::DbWeight::get()
			.reads(1)
			.saturating_add(Weight::from_parts(0, BENEFICIARY_ACCOUNT_INFO_READ_PROOF_SIZE));
		assert_eq!(
			weight(&RuntimeCosts::Terminate { code_removed: true }),
			<Test as Config>::WeightInfo::seal_terminate(1)
				.saturating_add(<Test as Config>::WeightInfo::seal_terminate_logic())
				.saturating_add(read),
		);
		assert_eq!(
			weight(&RuntimeCosts::Terminate { code_removed: false }),
			<Test as Config>::WeightInfo::seal_terminate(0).saturating_add(read),
		);
	}

	/// The constant is the benchmark CLI's estimate for a first read of `AccountInfoOf`, derived
	/// from the storage: `max_size` (hashed key and value) plus the trie overhead of a map of up
	/// to 1,000,000 entries (`log16` rounded up: five layers of 15 × 33 B).
	#[test]
	fn beneficiary_account_info_read_proof_size_matches_the_storage() {
		use frame_support::traits::StorageInfoTrait;
		let info = crate::AccountInfoOf::<Test>::storage_info();
		assert_eq!(info.len(), 1);
		let max_size = info[0].max_size.expect("AccountInfoOf has a MaxEncodedLen bound");
		let layers = {
			let (mut layers, mut capacity) = (0u64, 1u64);
			while capacity < 1_000_000 {
				capacity *= 16;
				layers += 1;
			}
			layers
		};
		assert_eq!(layers, 5);
		assert_eq!(
			BENEFICIARY_ACCOUNT_INFO_READ_PROOF_SIZE,
			u64::from(max_size) + layers * 15 * 33
		);
	}

	#[test]
	fn the_hot_price_is_charged_only_when_every_item_is_hot() {
		// Distinct proof sizes, so the result shows which bench was charged.
		let cold_bench = || Weight::from_parts(1_000_000, 500);
		let hot_bench = || Weight::from_parts(10_000, 7);
		let price = |warmths: &[Warmth]| {
			let summary = warmths
				.iter()
				.fold(WarmthSummary::new(KeyFamily::ContractStorageSlot), |summary, warmth| {
					summary.add(*warmth, StorageOp::Read)
				});
			weight_from_warmth_summary::<Test>(summary, cold_bench, hot_bench)
		};
		let hot = Warmth::new_read_paid();
		let cold = Warmth::new_cold_non_revertible();

		assert_eq!(price(&[hot, hot]).proof_size(), hot_bench().proof_size());
		assert_eq!(price(&[hot, cold]).proof_size(), cold_bench().proof_size());
	}

	#[test]
	fn a_hot_access_pays_one_overlay_lookup_per_item() {
		let hot = Warmth::new_read_paid();
		let hot_reads = |count| {
			let summary = (0..count)
				.fold(WarmthSummary::new(KeyFamily::ContractStorageSlot), |summary, _| {
					summary.add(hot, StorageOp::Read)
				});
			weight_from_warmth_summary::<Test>(summary, Weight::zero, Weight::zero)
		};
		let hot_touch = weight(&RuntimeCosts::AccessListRegistration(
			WarmthSummary::new(KeyFamily::ContractStorageSlot).add(hot, StorageOp::Read),
		));

		assert_eq!(
			hot_reads(3).saturating_sub(hot_reads(2)),
			hot_touch.saturating_add(RuntimeCosts::hot_storage_overlay_overhead::<Test>()),
		);
	}

	#[test]
	fn an_access_list_registration_pays_for_journaling_an_upgrade() {
		let registration_weight = |key_family, warmth, op| {
			weight(&RuntimeCosts::AccessListRegistration(
				WarmthSummary::new(key_family).add(warmth, op),
			))
		};
		for key_family in [KeyFamily::ContractStorageSlot, KeyFamily::PalletStorageSlot] {
			assert_eq!(
				registration_weight(key_family, Warmth::new_read_paid(), StorageOp::Write)
					.saturating_sub(registration_weight(
						key_family,
						Warmth::new_write_paid(),
						StorageOp::Write,
					)),
				access_list_upgrade_overhead::<Test>(key_family),
				"{key_family:?}",
			);
			assert_eq!(
				registration_weight(
					key_family,
					Warmth::new_cold_non_revertible(),
					StorageOp::Write
				),
				registration_weight(key_family, Warmth::new_cold_non_revertible(), StorageOp::Read),
				"{key_family:?}: a cold entry has nothing to upgrade",
			);
		}
	}

	#[test]
	fn a_mixed_warmth_access_costs_the_same_as_an_all_cold_one() {
		let cold = Warmth::new_cold_non_revertible();
		let read_paid = Warmth::new_read_paid();
		// The entries are written, so the test also covers an upgrade.
		let overhead = |key_family, warmths: [Warmth; 2]| {
			let summary = warmths.iter().fold(WarmthSummary::new(key_family), |summary, warmth| {
				summary.add(*warmth, StorageOp::Write)
			});
			access_list_overhead::<Test>(summary)
		};
		for key_family in [KeyFamily::ContractStorageSlot, KeyFamily::PalletStorageSlot] {
			assert_eq!(
				overhead(key_family, [cold, read_paid]),
				overhead(key_family, [cold, cold]),
				"{key_family:?}: the cold bench's price covers the hot entry and its upgrade",
			);
		}
	}

	#[test]
	fn a_mixed_warmth_access_never_underpays_an_upgraded_entry() {
		let cold = Warmth::new_cold_non_revertible();
		let read_paid = Warmth::new_read_paid();
		let overhead = |key_family, warmths: &[Warmth]| {
			let summary = warmths.iter().fold(WarmthSummary::new(key_family), |summary, warmth| {
				summary.add(*warmth, StorageOp::Write)
			});
			access_list_overhead::<Test>(summary)
		};
		for key_family in [KeyFamily::ContractStorageSlot, KeyFamily::PalletStorageSlot] {
			let upgraded_entry_in_mixed_access = overhead(key_family, &[cold, read_paid])
				.saturating_sub(overhead(key_family, &[cold]));
			let upgraded_entry_alone = overhead(key_family, &[read_paid]);
			assert!(
				upgraded_entry_in_mixed_access.all_gte(upgraded_entry_alone),
				"{key_family:?}: mixed={upgraded_entry_in_mixed_access:?} alone={upgraded_entry_alone:?}",
			);
		}
	}

	#[test]
	fn derived_overheads_stay_positive() {
		let cold = Warmth::new_cold_non_revertible();
		let hot = Warmth::new_read_paid();
		let overlay_overhead = RuntimeCosts::hot_storage_overlay_overhead::<Test>();
		let touch_overhead = |warmth, key_family| {
			let summary = WarmthSummary::new(key_family).add(warmth, StorageOp::Read);
			access_list_overhead::<Test>(summary)
		};
		let rollback_overhead = |key_family| {
			touch_overhead(Warmth::new_cold_revertible(), key_family)
				.saturating_sub(touch_overhead(cold, key_family))
		};
		let derived_overheads = [
			("cold slot touch", touch_overhead(cold, KeyFamily::ContractStorageSlot)),
			("cold address touch", touch_overhead(cold, KeyFamily::PalletStorageSlot)),
			("hot slot touch", touch_overhead(hot, KeyFamily::ContractStorageSlot)),
			("hot address touch", touch_overhead(hot, KeyFamily::PalletStorageSlot)),
			("slot rollback", rollback_overhead(KeyFamily::ContractStorageSlot)),
			("address rollback", rollback_overhead(KeyFamily::PalletStorageSlot)),
			(
				"journaled slot upgrade",
				access_list_upgrade_overhead::<Test>(KeyFamily::ContractStorageSlot),
			),
			(
				"journaled address upgrade",
				access_list_upgrade_overhead::<Test>(KeyFamily::PalletStorageSlot),
			),
			("hot storage overlay", overlay_overhead),
		];
		for (overhead_name, overhead) in derived_overheads {
			assert!(overhead.ref_time() > 0, "{overhead_name}: {overhead:?}");
		}

		assert_eq!(overlay_overhead.proof_size(), 0);

		let transfer_hot = <Test as Config>::WeightInfo::seal_call_transfer_hot(0);
		let call_hot = <Test as Config>::WeightInfo::seal_call_hot();
		assert!(
			transfer_hot.ref_time() > call_hot.ref_time(),
			"a hot transfer pays the gap between these benches: \
			 transfer={transfer_hot:?} call={call_hot:?}",
		);
	}

	#[test]
	fn persistent_cold_matches_an_untracked_slot() {
		let mut al = AccessList::new();
		al.fill_to(MAX_ACCESS_LIST_ENTRIES, KeyFamily::ContractStorageSlot);
		let untracked = |op| {
			let slot = StorageItems::new(H160::repeat_byte(0xab), &Key::Fix([0xab; 32]), op);
			StorageAccessKind::Persistent(al.warmth_of(slot))
		};
		let read = |kind| weight(&RuntimeCosts::GetStorage { len: 0, kind });
		let write = |kind| weight(&RuntimeCosts::SetStorage { new_bytes: 0, old_bytes: 0, kind });

		assert_eq!(
			read(StorageAccessKind::new_persistent_cold()),
			read(untracked(StorageOp::Read))
		);
		assert_eq!(
			write(StorageAccessKind::new_persistent_cold()),
			write(untracked(StorageOp::Write))
		);
	}

	#[test]
	fn contract_storage_pricing_by_access_kind() {
		let len = 64u32;
		let cold_non_revertible = Warmth::new_cold_non_revertible();
		let cold_revertible = Warmth::new_cold_revertible();
		let hot_warmths = [Warmth::new_read_paid(), Warmth::new_write_paid()];

		let persistent = |warmth| {
			move |op| StorageAccessKind::Persistent(StorageItems::summarize_single(warmth, op))
		};
		let transient = |_op| StorageAccessKind::Transient;
		let with_kind = |kind_for: &dyn Fn(StorageOp) -> StorageAccessKind| -> Vec<RuntimeCosts> {
			vec![
				RuntimeCosts::GetStorage { len, kind: kind_for(StorageOp::Read) },
				RuntimeCosts::SetStorage {
					new_bytes: len,
					old_bytes: len,
					kind: kind_for(StorageOp::Write),
				},
				RuntimeCosts::ClearStorage { len, kind: kind_for(StorageOp::Write) },
				RuntimeCosts::ContainsStorage { len, kind: kind_for(StorageOp::Read) },
				RuntimeCosts::TakeStorage { len, kind: kind_for(StorageOp::Write) },
			]
		};

		for hot in hot_warmths {
			for (cold_cost, hot_cost) in with_kind(&persistent(cold_non_revertible))
				.into_iter()
				.zip(with_kind(&persistent(hot)))
			{
				let cold_weight = weight(&cold_cost);
				let hot_weight = weight(&hot_cost);
				assert!(
					cold_weight.ref_time() > hot_weight.ref_time(),
					"expected cold > hot ref_time for {cold_cost:?}: \
					 cold={cold_weight:?} hot={hot_weight:?}",
				);
				assert_eq!(
					hot_weight.proof_size(),
					0,
					"hot proof_size {hot_cost:?}: {hot_weight:?}"
				);
				assert!(
					cold_weight.proof_size() > 0,
					"cold proof_size {cold_cost:?}: {cold_weight:?}",
				);
			}
		}

		let rollback = <Test as Config>::WeightInfo::access_list_rollback_amortization();
		for (rev_cost, non_rev_cost) in with_kind(&persistent(cold_revertible))
			.into_iter()
			.zip(with_kind(&persistent(cold_non_revertible)))
		{
			assert_eq!(
				weight(&rev_cost),
				weight(&non_rev_cost).saturating_add(rollback),
				"{rev_cost:?}"
			);
		}

		for transient_cost in with_kind(&transient) {
			let transient_weight = weight(&transient_cost);
			assert_eq!(
				transient_weight.proof_size(),
				0,
				"transient storage is priced without proof: {transient_cost:?}: {transient_weight:?}"
			);
			assert!(
				transient_weight.ref_time() > 0,
				"transient storage ref_time must be above zero: {transient_cost:?}: \
				 {transient_weight:?}"
			);
		}
	}

	#[test]
	fn the_first_hot_write_pays_the_surcharge_and_journals_the_upgrade() {
		const LEN: u32 = 64;

		let deferred_write = deferred_write_cost::<Test>();
		let upgrade_overhead = access_list_upgrade_overhead::<Test>(KeyFamily::ContractStorageSlot);
		let db = <Test as frame_system::Config>::DbWeight::get();
		let read_paid = Warmth::new_read_paid();
		let write_paid = Warmth::new_write_paid();

		assert!(
			deferred_write.ref_time() > 0 && deferred_write.ref_time() < db.writes(1).ref_time(),
			"the deferred write is only part of a write: {deferred_write:?}",
		);
		assert_eq!(deferred_write.proof_size(), 0);

		let surcharge_of = |warmth| {
			RuntimeCosts::write_surcharge::<Test>(
				StorageItems::summarize_single(warmth, StorageOp::Write).summary(),
			)
		};

		assert_eq!(surcharge_of(Warmth::new_cold_non_revertible()), Weight::zero());

		assert_eq!(surcharge_of(read_paid), deferred_write);

		let write_costs = |warmth| {
			let kind = StorageAccessKind::Persistent(StorageItems::summarize_single(
				warmth,
				StorageOp::Write,
			));
			[
				RuntimeCosts::SetStorage { new_bytes: LEN, old_bytes: LEN, kind },
				RuntimeCosts::ClearStorage { len: LEN, kind },
				RuntimeCosts::TakeStorage { len: LEN, kind },
			]
		};
		for (write_to_read_paid_slot, write_to_write_paid_slot) in
			write_costs(read_paid).into_iter().zip(write_costs(write_paid))
		{
			assert_eq!(
				weight(&write_to_read_paid_slot).saturating_sub(weight(&write_to_write_paid_slot)),
				deferred_write.saturating_add(upgrade_overhead),
				"a write to a read-paid slot pays the deferred write and journals the upgrade: \
				 {write_to_read_paid_slot:?}",
			);
		}

		let read_costs = |warmth| {
			let kind = StorageAccessKind::Persistent(StorageItems::summarize_single(
				warmth,
				StorageOp::Read,
			));
			[
				RuntimeCosts::GetStorage { len: LEN, kind },
				RuntimeCosts::ContainsStorage { len: LEN, kind },
			]
		};
		for (read_of_read_paid_slot, read_of_write_paid_slot) in
			read_costs(read_paid).into_iter().zip(read_costs(write_paid))
		{
			assert_eq!(
				weight(&read_of_read_paid_slot),
				weight(&read_of_write_paid_slot),
				"a read is covered at either paid level: {read_of_read_paid_slot:?}",
			);
		}
	}

	#[test]
	fn a_transient_access_never_consults_the_access_list() {
		assert_eq!(
			StorageAccessKind::new(true, || unreachable!("transient storage has no warmth")),
			StorageAccessKind::Transient,
		);
	}

	#[test]
	fn call_base_cold_hot_pricing() {
		let hot = Warmth::new_read_paid();
		let cold = Warmth::new_cold_non_revertible();
		let target = H160::repeat_byte(2);
		let plain_call_weight = |warmth| {
			weight(&RuntimeCosts::CallBase(Summarized::from_warmths(
				CallItems::new(target, false),
				[warmth, warmth],
			)))
		};
		let delegate_call_weight = |warmth| {
			weight(&RuntimeCosts::CallBase(Summarized::from_warmths(
				CallItems::new(target, true),
				[warmth],
			)))
		};

		let (plain_hot, delegate_hot) = (plain_call_weight(hot), delegate_call_weight(hot));
		assert!(
			plain_hot.ref_time() > delegate_hot.ref_time(),
			"plain={plain_hot:?} delegate={delegate_hot:?}",
		);
		let (plain_cold, delegate_cold) = (plain_call_weight(cold), delegate_call_weight(cold));
		assert!(
			plain_cold.proof_size() > delegate_cold.proof_size(),
			"plain={plain_cold:?} delegate={delegate_cold:?}",
		);

		for (call_kind, cold_weight, hot_weight) in [
			("plain", plain_call_weight(cold), plain_call_weight(hot)),
			("delegate", delegate_call_weight(cold), delegate_call_weight(hot)),
		] {
			assert!(
				cold_weight.ref_time() > hot_weight.ref_time(),
				"{call_kind}: cold={cold_weight:?} hot={hot_weight:?}",
			);
			assert_eq!(hot_weight.proof_size(), 0, "{call_kind}");
			assert!(cold_weight.proof_size() > 0, "{call_kind}: cold={cold_weight:?}");
		}
	}

	#[test]
	fn a_partly_cold_call_pays_only_the_cold_bench_and_the_access_list_overhead() {
		let cold = Warmth::new_cold_non_revertible();
		let read_paid = Warmth::new_read_paid();
		let write_paid = Warmth::new_write_paid();
		let cold_bench = <Test as Config>::WeightInfo::seal_call(0);
		// The entries in the order the call visits them: `OriginalAccount`, then `AccountInfo`,
		// which the call writes.
		for (case, original_account, account_info) in [
			("cold original account, cold info", cold, cold),
			("cold original account, read-paid info", cold, read_paid),
			("cold original account, write-paid info", cold, write_paid),
			("read-paid original account, cold info", read_paid, cold),
		] {
			let call_warmth = Summarized::from_warmths(
				CallItems::new(H160::repeat_byte(2), false),
				[original_account, account_info],
			);
			assert_eq!(
				weight(&RuntimeCosts::CallBase(call_warmth)),
				cold_bench.saturating_add(access_list_overhead::<Test>(call_warmth.summary())),
				"{case}",
			);
		}
	}

	#[test]
	fn a_chained_delegation_check_pays_the_bench_of_its_warmth() {
		let check_cost = |warmth| {
			weight(&RuntimeCosts::ChainedDelegationCheck(Summarized::from_warmth(
				KeyFamily::PalletStorageSlot,
				warmth,
				StorageOp::Read,
			)))
		};
		let cold_cost = check_cost(Warmth::new_cold_non_revertible());
		let hot_cost = check_cost(Warmth::new_read_paid());
		let cold_bench_weight = <Test as Config>::WeightInfo::chained_delegation_check();
		let hot_bench_weight = <Test as Config>::WeightInfo::chained_delegation_check_hot();

		assert!(
			cold_cost.all_gte(cold_bench_weight),
			"cold_cost={cold_cost:?} cold_bench_weight={cold_bench_weight:?}",
		);
		assert!(
			hot_cost.all_gte(hot_bench_weight),
			"hot_cost={hot_cost:?} hot_bench_weight={hot_bench_weight:?}",
		);
		assert!(
			cold_cost.ref_time() > hot_cost.ref_time(),
			"a cold check also reads from storage: cold_cost={cold_cost:?} hot_cost={hot_cost:?}",
		);
		assert_eq!(hot_cost.proof_size(), 0, "a hot entry is already in the proof");
	}

	#[test]
	fn a_value_call_prices_the_transfer_at_its_own_warmth() {
		let write_paid = Warmth::new_write_paid();
		let weight_of = |dust, warmth: Option<Warmth>, callee_has_ed| {
			weight(&RuntimeCosts::CallTransferSurcharge(match warmth {
				Some(warmth) => TransferAccessKind::Tracked {
					warmth: Summarized::from_warmths(
						TransferItems { from: H160::zero(), to: H160::repeat_byte(2), dust },
						[warmth, warmth, write_paid, warmth],
					),
					callee_has_ed,
				},
				None => TransferAccessKind::Untracked { dust },
			}))
		};

		for (case, warmth) in [
			("hot", Some(write_paid)),
			("cold", Some(Warmth::new_cold_non_revertible())),
			("untracked (precompile)", None),
		] {
			let (with_dust, without_dust) =
				(weight_of(true, warmth, Some(true)), weight_of(false, warmth, Some(true)));
			assert!(
				with_dust.ref_time() > without_dust.ref_time(),
				"{case}: with_dust={with_dust:?} without_dust={without_dust:?}",
			);
		}

		let untracked = weight_of(false, None, None);
		let tracked_cold = weight_of(false, Some(Warmth::new_cold_non_revertible()), None);
		assert!(
			untracked.ref_time() < tracked_cold.ref_time(),
			"untracked pays no access-list overhead: \
			 untracked={untracked:?} tracked_cold={tracked_cold:?}",
		);

		for dust in [false, true] {
			let hot_transfer_charge = weight_of(dust, Some(write_paid), Some(true));
			let cold_transfer_charge =
				weight_of(dust, Some(Warmth::new_cold_non_revertible()), Some(true));
			assert!(
				cold_transfer_charge.ref_time() > hot_transfer_charge.ref_time(),
				"dust={dust}: cold={cold_transfer_charge:?} hot={hot_transfer_charge:?}",
			);

			let to_missing_account = weight_of(dust, Some(write_paid), Some(false));
			let account_creation = <Test as Config>::WeightInfo::seal_call_transfer(dust.into())
				.saturating_sub(<Test as Config>::WeightInfo::seal_call_transfer_to_existing(
					dust.into(),
				));
			assert_eq!(
				to_missing_account.saturating_sub(hot_transfer_charge),
				account_creation,
				"dust={dust}",
			);
			assert_eq!(
				weight_of(dust, Some(write_paid), None),
				to_missing_account,
				"dust={dust}: an unknown callee pays as a missing one",
			);
		}
	}

	#[test]
	fn a_value_call_pays_its_bench_once() {
		let target = H160::repeat_byte(2);
		let overhead_only_cost = |summary: WarmthSummary| {
			weight_from_warmth_summary::<Test>(summary, Weight::zero, Weight::zero)
		};

		for dust in [false, true] {
			let hot_bench = <Test as Config>::WeightInfo::seal_call_transfer_hot(dust.into());
			let to_missing_account_bench =
				<Test as Config>::WeightInfo::seal_call_transfer(dust.into());
			let to_existing_account_bench =
				<Test as Config>::WeightInfo::seal_call_transfer_to_existing(dust.into());
			let cold = Warmth::new_cold_non_revertible();
			for (case, warmth, callee_has_ed, bench) in [
				("hot", Warmth::new_write_paid(), Some(true), hot_bench),
				("cold, existing account", cold, Some(true), to_existing_account_bench),
				("cold, missing account", cold, Some(false), to_missing_account_bench),
				(
					"cold, unknown account",
					cold,
					None,
					to_missing_account_bench.max(to_existing_account_bench),
				),
			] {
				let call = Summarized::from_warmths(CallItems::new(target, false), [warmth; 2]);
				let transfer = Summarized::from_warmths(
					TransferItems { from: H160::zero(), to: target, dust },
					[warmth; 4],
				);
				let charged = weight(&RuntimeCosts::CallBase(call)).saturating_add(weight(
					&RuntimeCosts::CallTransferSurcharge(TransferAccessKind::Tracked {
						warmth: transfer,
						callee_has_ed,
					}),
				));

				assert_eq!(
					charged
						.saturating_sub(overhead_only_cost(call.summary()))
						.saturating_sub(overhead_only_cost(transfer.summary())),
					bench,
					"{case}, dust={dust}: the call and its transfer pay their bench once",
				);
			}
		}
	}

	#[test]
	fn a_transfer_owes_the_surcharge_and_an_upgrade_for_each_read_paid_key() {
		let read_paid = Warmth::new_read_paid();
		let write_paid = Warmth::new_write_paid();
		let transfer = |dust| TransferItems { from: H160::zero(), to: H160::repeat_byte(2), dust };
		// Each pair at the same paid level, so a difference is only what the writes owe.
		let weight_of = |dust, account_warmth, account_info_warmth| {
			weight(&RuntimeCosts::CallTransferSurcharge(TransferAccessKind::Tracked {
				warmth: Summarized::from_warmths(
					transfer(dust),
					[account_warmth, account_warmth, account_info_warmth, account_info_warmth],
				),
				callee_has_ed: Some(true),
			}))
		};

		let surcharge_and_upgrade = deferred_write_cost::<Test>()
			.saturating_add(access_list_upgrade_overhead::<Test>(KeyFamily::PalletStorageSlot));
		let write_paid_dust_transfer = weight_of(true, write_paid, write_paid);

		assert_eq!(
			weight_of(true, read_paid, write_paid).saturating_sub(write_paid_dust_transfer),
			surcharge_and_upgrade.saturating_mul(2),
			"the read-paid `System::Account` entries each owe the surcharge and an upgrade",
		);

		assert_eq!(
			weight_of(true, write_paid, read_paid).saturating_sub(write_paid_dust_transfer),
			surcharge_and_upgrade.saturating_mul(2),
			"with dust, the read-paid `AccountInfoOf` entries each owe the surcharge and an upgrade",
		);

		assert_eq!(
			weight_of(false, write_paid, read_paid),
			weight_of(false, write_paid, write_paid),
			"without dust the `AccountInfoOf` entries are only read, so nothing is owed"
		);
	}

	#[test]
	fn value_transfers_pay_a_surcharge() {
		let weight = |cost: RuntimeCosts| <RuntimeCosts as Token<Test>>::weight(&cost);

		let call = |dust| {
			weight(RuntimeCosts::CallTransferSurcharge(TransferAccessKind::Untracked { dust }))
		};
		assert!(call(false).ref_time() > 0, "a call with value must pay for its transfer");
		assert!(call(true).ref_time() > call(false).ref_time(), "a call with dust must cost more");

		let instantiate: fn(bool, bool) -> RuntimeCosts = |balance_transfer, dust_transfer| {
			RuntimeCosts::Instantiate { input_data_len: 0, balance_transfer, dust_transfer }
		};
		let create: fn(bool, bool) -> RuntimeCosts = |balance_transfer, dust_transfer| {
			RuntimeCosts::Create { init_code_len: 0, balance_transfer, dust_transfer }
		};

		for (name, cost_of) in [("instantiate", instantiate), ("create", create)] {
			let surcharge = |balance_transfer, dust_transfer| {
				weight(cost_of(balance_transfer, dust_transfer))
					.saturating_sub(weight(cost_of(false, false)))
			};
			assert!(
				surcharge(true, false).ref_time() > 0,
				"{name} with value must pay for its transfer",
			);
			assert!(
				surcharge(true, true).ref_time() > surcharge(true, false).ref_time(),
				"{name} with dust must cost more",
			);
			assert_eq!(
				surcharge(false, true),
				surcharge(true, true),
				"{name} with only dust does the same work as with value and dust",
			);
		}
	}
}
