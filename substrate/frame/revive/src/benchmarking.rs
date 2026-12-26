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

//! Benchmarks for the revive pallet.

#![cfg(feature = "runtime-benchmarks")]
use crate::{
	Pallet as Contracts,
	access_list::{
		Access, AccessEntry, AccessList, CallItems, CodeLoadItems, InstantiateItems, KeyFamily,
		MAX_ACCESS_LIST_ENTRIES, StorageOp, TransferItems, Warmth,
	},
	call_builder::{CallSetup, Contract, VmBinaryModule, caller_funding, default_deposit_limit},
	evm::{
		TransactionLegacyUnsigned, TransactionSigned, TransactionUnsigned,
		block_hash::EthereumBlockBuilder, block_storage,
	},
	exec::{BuiltinPrecompileExt, Ext, Key, Origin as ExecOrigin, PrecompileExt, Stack},
	limits::{self, CALLDATA_BYTES, EVM_MEMORY_BYTES, EVM_STACK_LIMIT},
	precompiles::{
		self, BenchmarkStorage, BenchmarkSystem, BuiltinPrecompile,
		alloy::sol_types::{
			SolType,
			sol_data::{Bool, Bytes, FixedBytes, Uint},
		},
		run::builtin as run_builtin_precompile,
	},
	storage::WriteOutcome,
	vm::{
		BENCH_MIN_EVM_INIT_CODE_LEN, NUM_BIGINT_DIGIT_BITS, evm,
		evm::{EvmOpcodeCosts, ExtBytecode, Halt, Interpreter, instructions},
		pvm,
	},
	*,
};
use alloc::{vec, vec::Vec};
use alloy_core::sol_types::{SolInterface, SolValue};
use codec::{Encode, MaxEncodedLen};
use core::ops::ControlFlow;
use frame_benchmarking::v2::*;
use frame_support::{
	self, assert_ok,
	migrations::SteppedMigration,
	storage::child,
	traits::{Hooks, fungible::InspectHold},
	weights::{Weight, WeightMeter},
};
use frame_system::RawOrigin;
use k256::ecdsa::SigningKey;
use pallet_revive_uapi::{
	CallFlags, ReturnErrorCode, StorageFlags, pack_hi_lo,
	precompiles::{storage::IStorage, system::ISystem},
};
use rand::{Rng, SeedableRng, seq::SliceRandom};
use rand_pcg::Pcg64;
use revm::{
	bytecode::{Bytecode, opcode::*},
	primitives::{eip170::MAX_CODE_SIZE, eip3860::MAX_INITCODE_SIZE},
};
use sp_consensus_aura::AURA_ENGINE_ID;
use sp_consensus_babe::{
	BABE_ENGINE_ID,
	digests::{PreDigest, PrimaryPreDigest},
};
use sp_consensus_slots::Slot;
use sp_runtime::{SaturatedConversion, generic::DigestItem, traits::Zero};

/// How many runs we do per API benchmark.
///
/// This is picked more or less arbitrary. We experimented with different numbers until
/// the results appeared to be stable. Reducing the number would speed up the benchmarks
/// but might make the results less precise.
const API_BENCHMARK_RUNS: u32 = 1600;

/// How far after its source the `evm_mcopy_per_byte` benchmark puts its destination.
///
/// It's just under a page, so every word the copy loads has the same lowest 12 address bits as the
/// word it stored just before. It's also misaligned with the source, so `memmove` has to shift
/// everything it copies.
const MCOPY_DESTINATION_DISTANCE: u32 = 4091;

macro_rules! memory(
	($($bytes:expr,)*) => {{
		vec![].iter()$(.chain($bytes.iter()))*.cloned().collect::<Vec<_>>()
	}};
);

macro_rules! build_runtime(
	($runtime:ident, $memory:ident: [$($segment:expr,)*]) => {
		build_runtime!($runtime, _contract, $memory: [$($segment,)*]);
	};
	($runtime:ident, $contract:ident, $memory:ident: [$($bytes:expr,)*]) => {
		build_runtime!($runtime, $contract);
		let mut $memory = memory!($($bytes,)*);
	};
	($runtime:ident, $contract:ident) => {
		let mut setup = CallSetup::<T>::default();
		let $contract = setup.contract();
		let input = setup.data();
		let (mut ext, _) = setup.ext();
		let mut $runtime = $crate::vm::pvm::Runtime::<_, [u8]>::new(&mut ext, input);
	};
);

/// Get the pallet account and whitelist it for benchmarking.
/// The account is warmed up `on_initialize` so read should not impact the PoV.
fn whitelisted_pallet_account<T: Config>() -> T::AccountId {
	let pallet_account = Pallet::<T>::account_id();
	whitelist_account!(pallet_account);
	pallet_account
}

/// Whitelists every entry of the access.
fn whitelist_access<T: Config>(access: impl Access) {
	access.expand(|entry, _op| {
		if let Some(key) = entry.storage_key::<T>() {
			frame_benchmarking::benchmarking::add_to_whitelist(key.into());
		}
		Warmth::new_cold_non_revertible()
	});
}

/// Returns whether the benchmark whitelist holds `key`.
///
/// Effective only in benchmark runs (e.g. `frame-omni-bencher`): the externalities backend used
/// by `cargo test` does not track the whitelist.
fn is_whitelisted(key: &[u8]) -> bool {
	frame_benchmarking::benchmarking::get_whitelist()
		.iter()
		.any(|tracked| tracked.child_trie_key.is_none() && tracked.key == key)
}

/// Asserts that `account` is not whitelisted, so the benchmark measures its storage accesses.
fn assert_account_not_whitelisted<T: Config>(account: &T::AccountId) {
	let key = frame_system::Account::<T>::hashed_key_for(account);
	let whitelisted = is_whitelisted(&key);
	assert!(!whitelisted, "the account is whitelisted, so the benchmark does not measure it");
}

/// Asserts that no entry of the access is whitelisted, except those listed in `except`.
fn assert_access_items_not_whitelisted<T: Config>(access: impl Access, except: &[AccessEntry]) {
	access.expand(|entry, _op| {
		let whitelisted = entry.storage_key::<T>().is_some_and(|key| is_whitelisted(&key));
		assert!(
			!whitelisted || except.contains(&entry),
			"{entry:?} is whitelisted, so the benchmark does not measure its read",
		);
		Warmth::new_cold_non_revertible()
	});
}

/// Asserts that the bench measures every entry marked hot before the transaction's first call
/// runs.
fn assert_first_call_items_not_whitelisted<T: Config>(contract: &Contract<T>, dust: bool) {
	let caller = T::AddressMapper::to_address(&contract.caller);
	assert_access_items_not_whitelisted::<T>(CallItems::new(contract.address, false), &[]);
	// Every signed transaction already reads and writes the signer's account, for nonce and fee.
	assert_access_items_not_whitelisted::<T>(
		TransferItems { from: caller, to: contract.address, dust },
		&[AccessEntry::Account { address: caller }],
	);
}

/// Delegate `address` to `target` (EIP-7702) without going through signature recovery.
///
/// Returns the account id the `seal_call` family expects in guest memory: `address` is never
/// mapped, so it resolves to its fallback account whose first 20 encoded bytes are `address`.
fn delegated_eoa<T: Config>(address: H160, target: H160) -> Result<T::AccountId, BenchmarkError> {
	let account_id = T::AddressMapper::to_fallback_account_id(&address);
	AccountInfo::<T>::set_delegation(&address, Some(target), &account_id)
		.map_err(|_| "set_delegation failed")?;
	Ok(account_id)
}

/// Delegates an account, so the chained-delegation check refuses it, and builds an unlimited meter.
fn chained_delegation_setup<T: Config>() -> Result<(H160, TransactionMeter<T>), BenchmarkError> {
	let contract = Contract::<T>::with_index(1, VmBinaryModule::dummy(), vec![])?;
	let address = H160([0x42; 20]);
	delegated_eoa::<T>(address, contract.address)?;
	let meter = TransactionMeter::<T>::new_from_limits(Weight::MAX, BalanceOf::<T>::max_value())
		.map_err(|_| BenchmarkError::Stop("could not build the meter"))?;
	Ok((address, meter))
}

/// Queues `contract` for deletion as a terminated contract that left dust on its account.
///
/// With no contract live at the address, the deletion queue reads the `AccountInfoOf` entry and
/// runs a `clear_prefix` on `NativeDepositOf`, even when there are no rows. In ref time this
/// branch is the worst case per entry. With a live contract the entry is 125 bytes larger (the
/// encoded `ContractInfo` with a 32-byte trie id and `u128` balances, against `EOA` and its
/// dust), but the `clear_prefix` is skipped. `deletion_queue_per_entry` charges the
/// `AccountInfoOf` read at its max encoded length, so its proof size covers either branch. The
/// branch is also taken when the address has no entry at all; `dust: 1` keeps a stored entry so
/// that the measured read decodes a value.
fn queue_terminated_for_deletion<T: Config>(contract: &Contract<T>) -> Result<(), BenchmarkError> {
	let info = contract.info()?;
	AccountInfoOf::<T>::insert(&contract.address, AccountInfo { dust: 1, ..Default::default() });
	ContractInfo::<T>::queue_for_deletion(info.trie_id, contract.account_id.clone());
	Ok(())
}

/// Sets the dust of `address` so that receiving `dust` makes the transfer mint a plank.
fn set_dust_so_transfer_mints<T: Config>(address: &H160, dust: u32) {
	AccountInfoOf::<T>::mutate(address, |info| {
		info.get_or_insert_default().dust = T::NativeToEthRatio::get() - dust;
	});
}

/// Pushes the data a benchmark set up out of the L1 and L2 caches by writing unrelated memory.
///
/// Writes 8 MiB, which is larger than the L2 cache of the reference hardware.
fn evict_caches() {
	const EVICTION_SIZE: usize = 8 * 1024 * 1024;
	core::hint::black_box(vec![1u8; EVICTION_SIZE]);
}

/// Pushes the data a benchmark set up out of every cache level by writing unrelated memory.
///
/// Writes 64 MiB. The memory is written in two pieces that are alive at the same time, because
/// the allocator of the runtime does not serve more than 32 MiB at once.
fn evict_all_caches() {
	const PIECE_SIZE: usize = 32 * 1024 * 1024;
	core::hint::black_box([vec![1u8; PIECE_SIZE], vec![1u8; PIECE_SIZE]]);
}

/// The most iterations of the `instr_load_chain_<m>` benchmarks.
///
/// An iteration makes `LOAD_CHAIN_GAS - 3` loads, so the largest `r` goes around the cycle of
/// [`VmBinaryModule::LOAD_CHAIN_SLOTS`] slots several times.
const LOAD_CHAIN_ITERATIONS: u32 = 20;

/// The most laps of the `instr_indirect_jump` benchmark.
///
/// A lap makes `INDIRECT_JUMP_GAS - 2` indirect jumps, so the largest `r` makes about 400000.
const INDIRECT_JUMP_LAPS: u32 = 400_000 / (crate::metering::INDIRECT_JUMP_GAS - 2);

/// Prepares the call of the `instr_load_chain_<m>` benchmark for variant `m` and `r` iterations.
///
/// Each iteration runs [`crate::metering::LOAD_CHAIN_GAS`] gas: the loop condition, a basic block
/// of dependent 8 byte loads, the counter increment and the jump back (see
/// [`VmBinaryModule::with_load_chain`]). The loads follow a random cycle through the
/// [`VmBinaryModule::LOAD_CHAIN_SLOTS`] slots of the contract's read-write data, and `r` may go
/// around the cycle several times. Every value is at `LOAD_CHAIN_SLOT_OFFSET - 8 * m` in its
/// slot, so in one of the variants every load spans two host cache lines. This assumes that the
/// eight variants, which run the same setup, get the same address modulo 64 for the read-write
/// data (see the comment on `LOAD_CHAIN_SLOT_OFFSET` below). Writing the chain brings it into the
/// CPU caches, where it stays in the L2 but not in the L1 data cache of the reference hardware (see
/// [`VmBinaryModule::LOAD_CHAIN_SLOTS`]). Every load therefore waits for the previous one to
/// come from the L2 cache, which is where the cost per gas assumes contract memory to be.
///
/// `r` starts at 1: the interpreter compiles the loop body when execution first enters it, which
/// `r = 0` never does. With every `r` running at least one iteration, compiling the loop is in
/// the intercept and the slope is one iteration over compiled code.
///
/// [`crate::metering::EngineMeter::ref_time_per_fuel`] divides the slope of every variant by
/// [`crate::metering::LOAD_CHAIN_GAS`] and takes the largest.
fn prepare_load_chain<E: Ext>(prepared: &mut pvm::PreparedCall<E>, m: u32, r: u32) {
	/// The largest offset of the 8 byte value in a slot.
	///
	/// Variant `m` puts the value of every slot at `LOAD_CHAIN_SLOT_OFFSET - 8 * m`.
	///
	/// An 8 byte load spans two 64 byte cache lines when it starts in the last 7 bytes of a line.
	/// The interpreter keeps the read-write data in a byte vector, whose host address is only
	/// known to be 8 byte aligned. No offset makes a load span two lines for every such address.
	/// The 8 offsets start 4 bytes past an 8 byte boundary and take all 8 such positions modulo
	/// 64. The slots are a multiple of 64 bytes apart, so for any 8 byte aligned host address
	/// exactly one variant has every load span two cache lines. This assumes that all 8 variants
	/// get the same host address modulo 64 for the read-write data, since they run the same setup
	/// with the same allocations. Every value ends within its slot, so values of different slots
	/// do not overlap.
	const LOAD_CHAIN_SLOT_OFFSET: u32 = 60;
	const {
		let slot_bytes = VmBinaryModule::LOAD_CHAIN_SLOT_BYTES;
		assert!(slot_bytes.is_multiple_of(64));
		assert!(LOAD_CHAIN_SLOT_OFFSET % 8 == 4 && LOAD_CHAIN_SLOT_OFFSET >= 8 * 7);
		assert!(LOAD_CHAIN_SLOT_OFFSET + 8 <= slot_bytes);
	}

	let slots = VmBinaryModule::LOAD_CHAIN_SLOTS;
	let slot_bytes = VmBinaryModule::LOAD_CHAIN_SLOT_BYTES;
	let base = prepared.memory_map().rw_data_address();
	let offset = LOAD_CHAIN_SLOT_OFFSET - 8 * m;
	let address = |slot: u32| base + slot * slot_bytes + offset;
	let mut order: Vec<u32> = (0..slots).collect();
	order.shuffle(&mut Pcg64::seed_from_u64(1337));
	// Only the chain's values are written, so the chain is all the memory the setup brings into
	// the caches right before the call.
	for (k, &slot) in order.iter().enumerate() {
		let next = order[(k + 1) % order.len()];
		prepared
			.write_memory(address(slot), &u64::from(address(next)).to_le_bytes())
			.expect("every value ends within its slot of the read-write data; qed");
	}
	prepared.set_reg(polkavm::Reg::A0, address(order[0]).into());
	prepared.set_reg(polkavm::Reg::A1, r.into());
}

/// Pushes `values` onto the interpreter's stack in order, so the last value ends up on top.
fn setup_stack<E: Ext>(interpreter: &mut Interpreter<E>, values: impl IntoIterator<Item = U256>) {
	for value in values {
		interpreter.stack.push(value).continue_value().unwrap();
	}
}

/// Returns the operands of `r` pairs of `SLT` or `SGT` and `POP` op-codes, in the order they are
/// pushed onto the stack.
fn signed_comparison_operands(r: u32) -> Vec<U256> {
	// Every limb is one, so adding one to a limb makes the operands first differ at that limb.
	const POSITIVE: U256 = U256([1, 1, 1, 1]);
	const NEGATIVE: U256 = U256([1, 1, 1, (1 << 63) + 1]);

	fn same_sign_operands(rng: &mut Pcg64, base: U256) -> [U256; 2] {
		match [3, 2, 1, 0].into_iter().find(|_| rng.gen_bool(0.5)) {
			Some(limb) => [base, base + (U256::one() << (64 * limb))],
			None => [base, base],
		}
	}

	let mut rng = Pcg64::seed_from_u64(1337);
	(0..r)
		.flat_map(|_| {
			let mut operands = if rng.gen_bool(0.5) {
				same_sign_operands(&mut rng, NEGATIVE)
			} else if rng.gen_bool(0.5) {
				[U256::zero(), POSITIVE]
			} else {
				same_sign_operands(&mut rng, POSITIVE)
			};
			operands.shuffle(&mut rng);
			operands
		})
		.collect()
}

enum Outcome {
	DifferInLimb3,
	DifferInLimb2,
	DifferInLimb1,
	DifferInLimb0,
	Equal,
}

impl Outcome {
	const ALL: [Self; 5] = [
		Self::DifferInLimb3,
		Self::DifferInLimb2,
		Self::DifferInLimb1,
		Self::DifferInLimb0,
		Self::Equal,
	];
}

/// The code of the `evm_dispatch_mix` benchmark: a pseudo-random, stack-neutral mix of cheap
/// op-codes, built in blocks that each contain the op-codes of [`EvmOpcodeCosts::DISPATCH_MIX`]
/// the number of times it lists.
struct EvmMixedOpcodes;

impl EvmMixedOpcodes {
	/// The number of op-codes in a block.
	const CODE_BLOCK_SIZE: usize = {
		let mut size = 0;
		let mut index = 0;
		while index < EvmOpcodeCosts::DISPATCH_MIX.len() {
			size += EvmOpcodeCosts::DISPATCH_MIX[index].repetitions as usize;
			index += 1;
		}
		size
	};

	/// The height of the stack at the start and the end of every block.
	const STACK_INITIAL_HEIGHT: usize = 16;

	/// The highest the stack gets, within its initial capacity so pushing never reallocates it.
	const STACK_MAX_HEIGHT: usize = 32;

	/// Returns `r` blocks of op-codes, each in its own pseudo-random order.
	fn generate_code(rng: &mut impl Rng, r: u32) -> Vec<u8> {
		let mut code = Vec::with_capacity(r as usize * Self::CODE_BLOCK_SIZE);
		for _ in 0..r {
			Self::generate_block(rng, &mut code);
		}
		code
	}

	/// Appends one block to `code` in a pseudo-random order that keeps the stack between empty and
	/// `STACK_MAX_HEIGHT`.
	fn generate_block(rng: &mut impl Rng, code: &mut Vec<u8>) {
		use alloc::collections::VecDeque;

		let mut remaining = EvmOpcodeCosts::DISPATCH_MIX
			.into_iter()
			.flat_map(|mix_opcode| {
				let info = OpCode::info_by_op(mix_opcode.opcode)
					.expect("every op-code of the dispatch mix is defined; qed");
				let (pops, pushes) = (usize::from(info.inputs()), usize::from(info.outputs()));
				vec![(mix_opcode.opcode, pops, pushes); mix_opcode.repetitions as usize]
			})
			.collect::<VecDeque<_>>();
		remaining.make_contiguous().shuffle(rng);
		let mut height = Self::STACK_INITIAL_HEIGHT;
		while let Some(instruction @ (op_code, pops, pushes)) = remaining.pop_front() {
			if pops <= height && height - pops + pushes <= Self::STACK_MAX_HEIGHT {
				code.push(op_code);
				height = height - pops + pushes;
			} else {
				remaining.push_back(instruction);
			}
		}
	}
}

/// Pairs a pseudo-randomly chosen denominator with the shared `2^255` numerator.
fn unsigned_division_operands(rng: &mut impl Rng, denominators: &[U256]) -> [U256; 2] {
	let denominator = denominators.choose(rng).copied().unwrap();
	[denominator, knuth_division_operands::NUMERATOR]
}

/// Like [`unsigned_division_operands`], but negates the divisor pseudo-randomly.
fn signed_division_operands(rng: &mut impl Rng, denominators: &[U256]) -> [U256; 2] {
	let [magnitude, numerator] = unsigned_division_operands(rng, denominators);
	let divisor =
		if rng.gen_bool(0.5) { magnitude } else { U256::zero().overflowing_sub(magnitude).0 };
	[divisor, numerator]
}

/// Operands covering all 17 correction patterns possible when dividing `2^255` by two-limb
/// divisors.
///
/// Knuth's Algorithm D can correct the highest quotient limb zero or one time and each lower limb
/// up to twice. The pattern `1, 0, 2` is impossible for this numerator. The counts were checked
/// against `uint` 0.10's division. None of these operands needs the rarer correction that adds
/// the divisor back after subtracting.
///
/// Picking a denominator pseudo-randomly varies the correction branches across divisions. Each
/// denominator also makes the `u128` divisions behind the estimates take as many steps as any we
/// found with its pattern. Correcting a limb twice needs a second denominator limb above one, which
/// shortens the division behind the first estimate.
///
/// The fixed divisors are the denominators that measured slowest for each op-code. The slowest one
/// depends on the op-code: `SDIV` and `SMOD` measured slowest with different patterns than `DIV`
/// and `MOD`. After updating `uint` or the Rust toolchain, search for the denominators again and
/// measure which one is slowest for each op-code.
mod knuth_division_operands {
	use super::{Rng, U256};

	pub fn fixed_signed_operands(rng: &mut impl Rng, magnitude: U256) -> [U256; 2] {
		// Consume the divisor draw to match the baseline's pseudo-random sign sequence.
		let _ = rng.gen_range(0..DENOMINATORS.len() as u32);
		let divisor =
			if rng.gen_bool(0.5) { magnitude } else { U256::zero().overflowing_sub(magnitude).0 };
		[divisor, NUMERATOR]
	}

	/// 2^255 as an unsigned value, or -2^255 as a signed one, so signed and unsigned divisions
	/// divide the same magnitudes.
	pub const NUMERATOR: U256 = U256([0, 0, 0, 1 << 63]);
	/// The denominator that measured slowest for `DIV`.
	pub const DIV_FIXED_DIVISOR: U256 = U256([0x05f0_ac84_84d2_a8f7, 0x1, 0, 0]);
	/// The denominator that measured slowest for `SDIV`.
	pub const SDIV_FIXED_DIVISOR: U256 = U256([0x16d5_ec4a_0e7b_8cdb, 0x1, 0, 0]);
	/// The denominator that measured slowest for `MOD`.
	pub const MOD_FIXED_DIVISOR: U256 = U256([0x0007_f84c_6624_4131, 0x1, 0, 0]);
	/// The denominator that measured slowest for `SMOD`.
	pub const SMOD_FIXED_DIVISOR: U256 = U256([0x5141_1d54_0d50_9ec1, 0x1, 0, 0]);
	/// `ADDMOD` reuses the divisor of `MOD`.
	pub const ADDMOD_FIXED_DIVISOR: U256 = MOD_FIXED_DIVISOR;

	/// Two distinct divisors per pattern, with correction counts listed in limb order 2, 1, 0.
	pub const DENOMINATORS: [U256; 34] = [
		// Corrections: 0, 0, 0.
		U256([0x1ac6_6dea_3270_0980, 0x1, 0, 0]),
		U256([0x1150_77a4_12e2_ccc0, 0x1, 0, 0]),
		// Corrections: 0, 0, 1.
		U256([0x3c9b_ee44_0b3f_dba7, 0x1, 0, 0]),
		U256([0x62aa_fc46_0845_aad9, 0x1, 0, 0]),
		// Corrections: 0, 1, 0.
		U256([0x2806_4b94_70ef_f3d9, 0x1, 0, 0]),
		U256([0x61d1_c4c6_195a_2d43, 0x1, 0, 0]),
		// Corrections: 0, 1, 1.
		SDIV_FIXED_DIVISOR,
		U256([0x3ef8_7550_1dce_eb99, 0x1, 0, 0]),
		// Corrections: 1, 0, 0.
		U256([0xce1e_8ac2_290c_265f, 0x1, 0, 0]),
		U256([0xd736_05ee_66e1_a76b, 0x1, 0, 0]),
		// Corrections: 1, 0, 1.
		U256([0xeb2b_fb00_8fa9_e0f7, 0x1, 0, 0]),
		SMOD_FIXED_DIVISOR,
		// Corrections: 1, 1, 0.
		U256([0x500c_237e_4578_d88b, 0x1, 0, 0]),
		U256([0x0164_a34e_0b1c_a4fd, 0x1, 0, 0]),
		// Corrections: 1, 1, 1.
		MOD_FIXED_DIVISOR,
		DIV_FIXED_DIVISOR,
		// Corrections: 0, 0, 2.
		U256([0x3db2_354e_f8e8_6ca5, 0x96aa_3b25, 0, 0]),
		U256([0x2848_08be_ea22_56a3, 0x9339_ddd9, 0, 0]),
		// Corrections: 0, 1, 2.
		U256([0x2534_a796_ffdf_b85e, 0xc250_8262, 0, 0]),
		U256([0x4726_e939_da3c_08fe, 0xc198_a4ce, 0, 0]),
		// Corrections: 0, 2, 0.
		U256([0x5d5b_2f53_f03d_bec8, 0x909d_ad3b, 0, 0]),
		U256([0x8e31_4add_736d_ee08, 0x40ce_7f0c, 0, 0]),
		// Corrections: 0, 2, 1.
		U256([0x0c62_030f_fabf_0fc7, 0xb51d_e6cb, 0, 0]),
		U256([0x0332_58df_e522_494c, 0xb4db_915d, 0, 0]),
		// Corrections: 0, 2, 2.
		U256([0x0b07_4c7e_fb00_0c1f, 0xa5b9_8f9a, 0, 0]),
		U256([0x26a5_a3c7_fce7_abd6, 0xa4a5_d36a, 0, 0]),
		// Corrections: 1, 1, 2.
		U256([0x6654_d104_1c8e_6943, 0x2, 0, 0]),
		U256([0x64b6_7f9c_0cf1_dbff, 0x2, 0, 0]),
		// Corrections: 1, 2, 0.
		U256([0xeff9_3d22_eeac_89cf, 0x87, 0, 0]),
		U256([0xadb2_0f65_e0ba_c8df, 0x12, 0, 0]),
		// Corrections: 1, 2, 1.
		U256([0xf486_a407_463b_dfde, 0x253, 0, 0]),
		U256([0xaea8_360c_3043_f5f9, 0x1b4, 0, 0]),
		// Corrections: 1, 2, 2.
		U256([0xecbe_4a28_bb14_dbf0, 0x43, 0, 0]),
		U256([0x64e2_acbc_9934_b1f2, 0x43, 0, 0]),
	];
}

/// Operands covering all eight correction patterns in the one-limb division path.
///
/// `div_mod_small` divides one numerator limb at a time. The highest limb cannot require a
/// correction. Each remaining limb can cause one correction in the 128-bit division helper. The
/// patterns below are ordered by numerator limbs 2, 1, 0. The counts were checked with a
/// source-level trace of Rust 1.93 `compiler_builtins` using the shared `2^255` numerator.
///
/// Each pattern has two distinct full-width divisors. Selecting a divisor pseudo-randomly varies
/// the correction branches while preserving the signed minimum-numerator case.
mod one_limb_division_operands {
	use super::U256;

	/// Two distinct divisors per pattern, with correction counts listed in limb order 2, 1, 0.
	pub const DENOMINATORS: [U256; 16] = [
		// Corrections: 0, 0, 0.
		U256([0xfff9_9928_4b39_14e9, 0, 0, 0]),
		U256([0xfff7_2ef6_07d7_0402, 0, 0, 0]),
		// Corrections: 0, 0, 1.
		U256([0xfffc_adff_2ef2_7bf4, 0, 0, 0]),
		U256([0xffc7_1287_6d60_c1f0, 0, 0, 0]),
		// Corrections: 0, 1, 0.
		U256([0xfff8_74b0_648f_da8a, 0, 0, 0]),
		U256([0xfff7_1d06_39ab_3877, 0, 0, 0]),
		// Corrections: 0, 1, 1.
		U256([0xf974_5f46_74c9_5adf, 0, 0, 0]),
		U256([0xf7e1_3204_7bd0_15af, 0, 0, 0]),
		// Corrections: 1, 0, 0.
		U256([0xfff7_ac60_75f1_501f, 0, 0, 0]),
		U256([0xffe8_555d_5f54_a346, 0, 0, 0]),
		// Corrections: 1, 0, 1.
		U256([0xfe7a_ca58_4afc_ed70, 0, 0, 0]),
		U256([0xfd2b_4905_64bd_9797, 0, 0, 0]),
		// Corrections: 1, 1, 0.
		U256([0xfcd0_0e3d_ccbd_7da4, 0, 0, 0]),
		U256([0xee06_4d5d_bfab_b524, 0, 0, 0]),
		// Corrections: 1, 1, 1.
		U256([0xf42a_21ef_e080_fc89, 0, 0, 0]),
		U256([0xf095_aea7_fc96_fbde, 0, 0, 0]),
	];
}

/// Operands covering the seven patterns we found when dividing `2^255` by three-limb divisors.
///
/// Knuth's Algorithm D estimates two quotient limbs for these divisors. We found the higher limb
/// corrected zero or one time and the lower limb up to twice. Unlike with two-limb divisors, an
/// estimate can still be one too large after its corrections, and the division then adds the
/// divisor back after subtracting. We only found that on the higher limb without corrections. The
/// counts were checked with a source-level trace of `uint` 0.10 and Rust 1.93
/// `compiler_builtins`.
///
/// Each pattern has two distinct divisors. Each denominator also makes the `u128` divisions behind
/// the estimates take as many steps as any we found with its pattern. We only found the lower limb
/// corrected twice without the higher one with a highest denominator limb above one, which shortens
/// the division behind the first estimate.
mod three_limb_division_operands {
	use super::U256;

	/// Two distinct divisors per pattern, with correction counts listed in limb order 1, 0.
	pub const DENOMINATORS: [U256; 14] = [
		// Corrections: 0, 0.
		U256([0x5953_c831_477d_af4d, 0xb3aa_ba8e_016a_4a5b, 0x1, 0]),
		U256([0xc435_0788_b8fa_4738, 0xfce4_f4ce_07f9_5693, 0x1, 0]),
		// Corrections: 0, 1.
		U256([0x5bea_4bdb_1b8f_828a, 0x5bee_2b88_29a3_5779, 0x1, 0]),
		U256([0x113a_2875_4d21_7cac, 0x5915_1f88_0b93_b2e5, 0x1, 0]),
		// Corrections: 0, 2.
		U256([0x58d3_080e_a261_0b2c, 0x06c1_6099_c37a_fb70, 0x25d, 0]),
		U256([0x5648_021c_ce54_ef66, 0xf709_e780_1fa7_e46e, 0x0103_59f5, 0]),
		// Corrections: 1, 0.
		U256([0x64c3_be1d_246d_7821, 0x00f5_75ee_0862_2f50, 0x1, 0]),
		U256([0x5239_dfd9_4c93_12cc, 0x4de1_94ac_3a49_1826, 0x1, 0]),
		// Corrections: 1, 1.
		U256([0xc9e1_b256_93a4_a2cc, 0xedb3_e9e8_d16e_a87f, 0x1, 0]),
		U256([0x5ebe_d4f9_e6f8_b9e8, 0xe261_7082_463f_8395, 0x1, 0]),
		// Corrections: 1, 2.
		U256([0xd0ad_3019_7337_1a13, 0x0a1b_d7f0_0fa5_0c21, 0x1, 0]),
		U256([0xd4c3_a565_664e_aa66, 0x0ca2_823c_292b_9317, 0x1, 0]),
		// Corrections: 0, 0, with the divisor added back to the higher limb.
		U256([0x0e78_2bf3_fa0e_13ab, 0x386d_d8b2_091a_6756, 0x1, 0]),
		U256([0x0c44_ac2c_7ddc_8ca9, 0x0280_e278_312b_2362, 0x1, 0]),
	];
}

/// Randomly chooses between the Knuth and one-limb correction-pattern operand sets.
mod mixed_division_operands {
	use super::{
		Rng, U256, knuth_division_operands, one_limb_division_operands, signed_division_operands,
		unsigned_division_operands,
	};

	pub fn unsigned_operands(rng: &mut impl Rng) -> [U256; 2] {
		let denominators = denominators(rng);
		unsigned_division_operands(rng, denominators)
	}

	pub fn signed_operands(rng: &mut impl Rng) -> [U256; 2] {
		let denominators = denominators(rng);
		signed_division_operands(rng, denominators)
	}

	fn denominators(rng: &mut impl Rng) -> &'static [U256] {
		if rng.gen_bool(0.5) {
			&knuth_division_operands::DENOMINATORS
		} else {
			&one_limb_division_operands::DENOMINATORS
		}
	}
}

/// Returns the input of the modexp precompile for the `modexp_*` benchmarks.
///
/// The exponent is `2^exp_bits - 1`, every bit set, in `exp_bits.div_ceil(8)` bytes.
///
/// The base is 1024 pseudo-random bytes with a leading `0xff`. It is the longest base the
/// precompile accepts, so the benchmarks cover every base length. Pseudo-random bytes keep
/// `base % modulus` a full-size value: an all `0xff` base can reduce to a tiny one, such as `1`
/// modulo `0xff..fe` of the same length, and every square of a tiny value is cheap.
///
/// An odd modulus is `mod_len` bytes of `0xff`. An even modulus is `0x00`, `0x01`, then `0xff`
/// bytes, then `0xfe`. Its value is one byte shorter than declared, with the same number of
/// `num_bigint` digits, so its top digit has leading zeros. Every reduction then normalizes the
/// divisor first, an allocation and a shift that a top digit without leading zeros skips.
fn modexp_input(exp_bits: u32, mod_len: u32, even: bool) -> Vec<u8> {
	let mut base = [0u8; 1024];
	Pcg64::seed_from_u64(0).fill(&mut base[..]);
	base[0] = 0xff;

	let mut exponent = vec![0xffu8; exp_bits.div_ceil(8).saturated_into()];
	if let Some(first) = exponent.first_mut() {
		*first >>= (8 - exp_bits % 8) % 8;
	}

	let mut modulus = vec![0xffu8; mod_len.saturated_into()];
	if let ([first, second, .., last], true) = (&mut modulus[..], even) {
		*first = 0x00;
		*second = 0x01;
		*last = 0xfe;
	}

	[base.len(), exponent.len(), modulus.len()]
		.into_iter()
		.flat_map(|len| U256::from(len).to_big_endian())
		.chain(base)
		.chain(exponent)
		.chain(modulus)
		.collect()
}

/// # Subtraction Safety
///
/// Some EVM op-codes are charged as the weight of their benchmark minus the weight of another one:
/// `JUMP` and `JUMPI` subtract `evm_jumpdest_opcode`, and the op-codes benchmarked in pairs with a
/// `POP` subtract `evm_pop_opcode`. A benchmark is subtraction safe when subtracting it can never
/// undercharge the op-code that remains.
///
/// A benchmark is subtraction safe when it underestimates its op-code: the op-code has no operands
/// or branches that could make it more expensive, and the benchmark runs it in the cheapest
/// setting, straight line code whose dispatch is always predicted. Subtracting an underestimate can
/// only overcharge the op-code that remains.
///
/// A benchmark is not subtraction safe when it measures the worst case we have found for its
/// op-code. The op-code can cost less inside another benchmark than in its own worst case, so
/// subtracting that worst case can undercharge the op-code that remains.
#[benchmarks(
	where
		T: Config,
		<T as Config>::RuntimeCall: From<frame_system::Call<T>>,
		<T as frame_system::Config>::Hash: frame_support::traits::IsType<H256>,
		OriginFor<T>: From<Origin<T>>,
)]
mod benchmarks {
	use super::*;

	/// The base weight consumed on processing contracts deletion queue.
	///
	/// Includes the check that the pallet's storage is migrated, which reads the migration cursor
	/// and the on-chain storage version.
	#[benchmark(pov_mode = Measured)]
	fn deletion_queue_batch() {
		#[block]
		{
			ContractInfo::<T>::process_deletion_queue_batch(&mut WeightMeter::new())
		}

		assert!(Pallet::<T>::ensure_storage_migrated().is_ok(), "the check passed");
	}

	// Benchmark for processing N EIP-7702 authorizations with empty accounts
	// This measures the overhead of processing the authorization list
	// Parameter `n`: number of authorizations to process
	#[benchmark(pov_mode = Measured)]
	fn process_new_account_authorization(n: Linear<0, 255>) -> Result<(), BenchmarkError> {
		use crate::evm::eip7702;
		use sp_io::hashing::keccak_256;

		let caller: T::AccountId = whitelisted_caller();
		T::Currency::set_balance(&caller, caller_funding::<T>());
		<T as Config>::FeeInfo::deposit_txfee(
			<T as Config>::Currency::issue(caller_funding::<T>()),
		);
		let chain_id = U256::from(T::ChainId::get());
		let exec_config = ExecConfig::new_eth_tx(U256::from(1), 0, Weight::MAX);

		// Worst case: every authorization targets a *distinct* contract with *distinct* code
		// so neither `AccountInfoOf<target>` nor `CodeInfoOf<code_hash>` reads can be cached
		// across the loop. `dummy_unique(i)` produces a unique blob per index; the contract is
		// deployed at a unique salt-index so addresses also differ.
		let mut authorization_list = vec![];
		for i in 0..n {
			let target_contract =
				Contract::<T>::with_index(i + 1, VmBinaryModule::dummy_unique(i), vec![])?;
			let target = target_contract.address;

			let key_material = keccak_256(&i.to_le_bytes());
			let key = SigningKey::from_bytes(&key_material.into()).expect("valid key; qed");
			let signed_auth = eip7702::sign_authorization(&key, chain_id, target, U256::zero());
			authorization_list.push(signed_auth);
		}

		let auth_result;
		#[block]
		{
			auth_result =
				eip7702::process_authorizations::<T>(&authorization_list, &caller, &exec_config);
		}

		assert_eq!(auth_result.new_accounts, n as u32, "All authorizations should be new");
		Ok(())
	}

	// Benchmark for processing N EIP-7702 authorizations with existing accounts.
	//
	// Worst case: each authority is *already* delegated to a unique target whose code is
	// referenced only by that delegation, with the deposit paid by an account other than the
	// bench's `caller`. Re-delegating to a fresh target then exercises the most expensive paths
	// per auth:
	//   - payer-change: full refund to `setup_payer` + full charge from `caller`
	//   - old-code refcount → 0: `decrement_refcount` removes `CodeInfoOf` + `PristineCode`
	//   - new-code refcount 0 → 1: `increment_refcount`
	//
	// To produce `refcount(old_code) == 1` going into the bench, we directly decrement the
	// deployment's contribution after setup. This is equivalent to having terminated the old
	// target (which would also drop the deployment's ref) — `#[block]` only reads the
	// delegation snapshot's `code_hash`, never `AccountInfoOf[old_target]`, so it doesn't
	// matter that the latter is still present.
	//
	// Parameter `n`: number of authorizations to process
	#[benchmark(pov_mode = Measured)]
	fn process_existing_account_authorization(n: Linear<0, 255>) -> Result<(), BenchmarkError> {
		use crate::evm::eip7702;
		use sp_io::hashing::keccak_256;

		let caller: T::AccountId = whitelisted_caller();
		T::Currency::set_balance(&caller, caller_funding::<T>());
		<T as Config>::FeeInfo::deposit_txfee(
			<T as Config>::Currency::issue(caller_funding::<T>()),
		);

		// Distinct payer (≠ `caller`) so the bench takes the payer-change branch in
		// `process_authorizations` (full refund + full charge per auth) rather than the
		// same-payer net-diff fast path.
		let setup_payer: T::AccountId = account("setup_payer", 0, 0);
		T::Currency::set_balance(&setup_payer, caller_funding::<T>());
		<T as Config>::FeeInfo::deposit_txfee(
			<T as Config>::Currency::issue(caller_funding::<T>()),
		);

		let chain_id = U256::from(T::ChainId::get());
		let exec_config = ExecConfig::new_eth_tx(U256::from(1), 0, Weight::MAX);

		let mut authorization_list = vec![];
		for i in 0..n {
			// Old delegation target with unique code (so each gets its own `CodeInfoOf` entry).
			let old_target =
				Contract::<T>::with_index(2 * i + 1, VmBinaryModule::dummy_unique(2 * i), vec![])?;
			let old_code_hash = <AccountInfoOf<T>>::get(&old_target.address)
				.and_then(|info| match info.account_type {
					AccountType::Contract(c) => Some(c.code_hash),
					_ => None,
				})
				.ok_or("old_target should be a Contract")?;

			// Pre-existing delegation paid by `setup_payer`. Bumps the authority's nonce to 1
			// and brings `refcount(old_code)` to 2 (deployment + delegation snapshot).
			let key_material = keccak_256(&i.to_le_bytes());
			let key = SigningKey::from_bytes(&key_material.into()).expect("valid key; qed");
			let setup_auth =
				eip7702::sign_authorization(&key, chain_id, old_target.address, U256::zero());
			let _ = eip7702::process_authorizations::<T>(&[setup_auth], &setup_payer, &exec_config);

			// Drop the deployment's ref so the delegation snapshot is the sole holder. This
			// mirrors the post-termination storage state without spending setup time on real
			// contract calls (the bench measures `#[block]`, not setup).
			let _ =
				CodeInfo::<T>::decrement_refcount(old_code_hash).map_err(|_| "decrement failed")?;

			// New target (also unique code) that the authority re-delegates to.
			let new_target = Contract::<T>::with_index(
				2 * i + 2,
				VmBinaryModule::dummy_unique(2 * i + 1),
				vec![],
			)?;

			// Authority's nonce is 1 after setup, so the re-delegation auth signs with nonce=1.
			let signed_auth =
				eip7702::sign_authorization(&key, chain_id, new_target.address, U256::one());
			authorization_list.push(signed_auth);
		}

		let auth_result;
		#[block]
		{
			auth_result =
				eip7702::process_authorizations::<T>(&authorization_list, &caller, &exec_config);
		}

		assert_eq!(auth_result.new_accounts, 0u32);
		assert_eq!(auth_result.existing_accounts, n as u32);
		Ok(())
	}

	// Measures the per-tuple cost of an authorization that runs through chain_id check
	// and ecdsa_recover but then fails validation (here: nonce mismatch) — captures the
	// sig-recovery cost without any account creation/update work.
	#[benchmark(pov_mode = Measured)]
	fn process_invalid_authorization(n: Linear<0, 255>) -> Result<(), BenchmarkError> {
		use crate::evm::eip7702;
		use sp_io::hashing::keccak_256;

		let chain_id = U256::from(T::ChainId::get());
		let target_contract = Contract::<T>::with_index(0, VmBinaryModule::dummy(), vec![])?;
		let target = target_contract.address;
		let caller: T::AccountId = whitelisted_caller();
		T::Currency::set_balance(&caller, caller_funding::<T>());
		<T as Config>::FeeInfo::deposit_txfee(
			<T as Config>::Currency::issue(caller_funding::<T>()),
		);
		let exec_config = ExecConfig::new_eth_tx(U256::from(1), 0, Weight::MAX);

		let mut authorization_list = vec![];
		for i in 0..n {
			let key_material = keccak_256(&(i as u32).to_le_bytes());
			let key = SigningKey::from_bytes(&key_material.into()).expect("valid key; qed");
			// Force nonce mismatch: signer's nonce is 0, but we sign nonce=1.
			let signed_auth = eip7702::sign_authorization(&key, chain_id, target, U256::one());
			authorization_list.push(signed_auth);
		}

		let auth_result;
		#[block]
		{
			auth_result =
				eip7702::process_authorizations::<T>(&authorization_list, &caller, &exec_config);
		}

		assert_eq!(auth_result.new_accounts, 0u32);
		assert_eq!(auth_result.existing_accounts, 0u32);
		Ok(())
	}

	/// Measures the per-entry cost of `process_deletion_queue_batch`.
	///
	/// This is one `DeletionQueue` read, the `AccountInfoOf` read that checks for a live contract
	/// at the address, plus the `DeletionQueue` + `DeletionQueueCounter` writes done by
	/// `entry.remove()`.
	///
	/// The `AccountInfoOf` read is charged at its max encoded length, so the proof covers a
	/// live contract's entry as well as the plain account entry this benchmark reads.
	#[benchmark(pov_mode = Measured {
		Revive::AccountInfoOf: MaxEncodedLen,
	})]
	fn deletion_queue_per_entry() -> Result<(), BenchmarkError> {
		let instance = Contract::<T>::with_storage(VmBinaryModule::dummy(), 0, 0)?;
		queue_terminated_for_deletion(&instance)?;

		#[block]
		{
			ContractInfo::<T>::process_deletion_queue_batch(&mut WeightMeter::new())
		}

		assert!(<DeletionQueue<T>>::iter().next().is_none(), "deletion queue should be drained",);
		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn deletion_queue_per_trie_key(k: Linear<0, 1024>) -> Result<(), BenchmarkError> {
		let instance =
			Contract::<T>::with_storage(VmBinaryModule::dummy(), k, limits::STORAGE_BYTES)?;
		queue_terminated_for_deletion(&instance)?;

		#[block]
		{
			ContractInfo::<T>::process_deletion_queue_batch(&mut WeightMeter::new())
		}

		assert!(<DeletionQueue<T>>::iter().next().is_none(), "deletion queue should be drained",);
		Ok(())
	}

	/// Measures the cost of clearing one [`NativeDepositOf`] row during
	/// [`ContractInfo::process_deletion_queue_batch`].
	///
	/// Pre-populates the contract with `k` per-payer rows and queues it for deletion as a
	/// terminated contract with an empty trie. The deletion queue then drains all rows in one go.
	#[benchmark(skip_meta, pov_mode = Measured)]
	fn deletion_queue_per_native_deposit_key(k: Linear<0, 1024>) -> Result<(), BenchmarkError> {
		use frame_benchmarking::v2::account;

		// Empty trie: zero items, zero bytes; we only want to measure native-deposit cleanup.
		let instance = Contract::<T>::with_storage(VmBinaryModule::dummy(), 0, 0)?;
		for i in 0..k {
			let payer: T::AccountId = account("payer", i, 0);
			NativeDepositOf::<T>::insert(&instance.account_id, &payer, BalanceOf::<T>::default());
		}
		queue_terminated_for_deletion(&instance)?;

		#[block]
		{
			ContractInfo::<T>::process_deletion_queue_batch(&mut WeightMeter::new())
		}

		assert!(<DeletionQueue<T>>::iter().next().is_none(), "deletion queue should be drained",);
		assert!(
			NativeDepositOf::<T>::iter_prefix(&instance.account_id).next().is_none(),
			"native deposit rows should be cleared",
		);
		Ok(())
	}

	/// Shared setup of the hot call benches: deploys `$module` as the callee,
	/// makes it hot (access list warmed, keys whitelisted), and binds
	/// `$do_call` to a call that forwards value when `$t` is 1 and dust when `$d` is 1 (or, with
	/// the `delegate` prefix, to a delegate call, which cannot transfer).
	macro_rules! hot_call_setup {
		($do_call:ident, $module:expr) => {
			hot_call_setup!($do_call, _transferred, $module, 0, 0);
		};
		($do_call:ident, $assert_transferred:ident, $module:expr, $t:expr, $d:expr) => {
			hot_call_setup!(@setup runtime, memory, callee_len, deposit_len,
				$assert_transferred, $module, false, $t, $d);
			let mut $do_call = || {
				runtime.bench_call(
					memory.as_mut_slice(),
					pack_hi_lo(CallFlags::CLONE_INPUT.bits(), 0),     // flags + callee_ptr
					u64::MAX,                                         // ref_time_limit
					u64::MAX,                                         // proof_size_limit
					pack_hi_lo(callee_len, callee_len + deposit_len), // deposit_ptr + value_ptr
					pack_hi_lo(0, 0),                                 // input len + input ptr
					pack_hi_lo(0, SENTINEL),                          // output ptrs (skipped)
				)
			};
		};
		(delegate $do_call:ident, $module:expr) => {
			hot_call_setup!(@setup runtime, memory, callee_len, _deposit_len,
				_transferred, $module, true, 0, 0);
			let mut $do_call = || {
				runtime.bench_delegate_call(
					memory.as_mut_slice(),
					pack_hi_lo(0, 0),        // flags + address_ptr
					u64::MAX,                // ref_time_limit
					u64::MAX,                // proof_size_limit
					callee_len,              // deposit_ptr
					pack_hi_lo(0, 0),        // input len + input ptr
					pack_hi_lo(0, SENTINEL), // output ptrs (skipped)
				)
			};
		};
		(@setup $runtime:ident, $memory:ident, $callee_len:ident, $deposit_len:ident,
			$assert_transferred:ident, $module:expr, $delegate:expr, $t:expr, $d:expr) => {
			let callee_contract = Contract::<T>::with_index(1, $module, vec![])?;
			let code_hash = callee_contract.info()?.code_hash;
			// Delegated callee, the same worst case the cold benches measure. See `call_setup!`.
			let callee_addr = H160([0x42; 20]);
			let callee = delegated_eoa::<T>(callee_addr, callee_contract.address)?;
			// A fresh EOA would make the origin pay its ED, leaving nothing to burn into dust.
			T::Currency::set_balance(&callee, Pallet::<T>::min_balance());

			let callee_bytes = callee.encode();
			let $callee_len = callee_bytes.len() as u32;

			// Same transfer as `seal_call_transfer_to_existing`, so both take the same branches.
			let native: BalanceOf<T> = (1_000_000u32 * $t).into();
			let dust = 100u32 * $d;
			if dust != 0 {
				set_dust_so_transfer_mints::<T>(&callee_addr, dust);
			}
			let value = BalanceWithDust::new_unchecked::<T>(native, dust);
			let evm_value = Pallet::<T>::convert_native_to_evm(value);
			let value_bytes = evm_value.encode();

			let deposit: BalanceOf<T> = (u32::MAX - 100).into();
			let deposit_bytes = Into::<U256>::into(deposit).encode();
			let $deposit_len = deposit_bytes.len() as u32;

			let mut setup = CallSetup::<T>::default();
			setup.set_storage_deposit_limit(deposit);
			setup.set_origin(ExecOrigin::from_account_id(setup.contract().account_id.clone()));
			setup.set_balance(native + 1u32.into() + Pallet::<T>::min_balance());

			let transfer = (!value.is_zero()).then(|| TransferItems {
				from: setup.contract().address,
				to: callee_addr,
				dust: dust != 0,
			});

			let call_items = CallItems::new(callee_addr, $delegate);
			whitelist_access::<T>(call_items);
			let code_items = CodeLoadItems::new(code_hash);
			whitelist_access::<T>(code_items);
			if let Some(transfer) = transfer {
				whitelist_access::<T>(transfer);
			}

			let (mut ext, _) = setup.ext();
			ext.warm(call_items);
			ext.warm(code_items);
			if let Some(transfer) = transfer {
				ext.warm(transfer);
			}
			let mut $runtime = pvm::Runtime::<_, [u8]>::new(&mut ext, vec![]);
			let mut $memory = memory!(callee_bytes, deposit_bytes, value_bytes,);

			let before = Pallet::<T>::evm_balance(&callee_addr);
			let $assert_transferred = || {
				assert!(!evm_value.is_zero(), "the bench has no transfer to measure");
				assert_eq!(
					Pallet::<T>::evm_balance(&callee_addr),
					before + evm_value,
				);
				assert_eq!(AccountInfoOf::<T>::get(&callee_addr).map(|info| info.dust), Some(0));
			};
		};
	}

	/// Measures loading PVM code of `c` bytes from storage into the execution engine.
	///
	/// The slope per byte of the code blob is charged to the caller for loading PVM code. It
	/// includes the callee's first allocation of its map of compiled blocks, which the
	/// interpreter charges as gas against a credit of the same size (see
	/// `ContractBlob::prepare_call`). The entry block of `VmBinaryModule::sized(c)` grows with `c`
	/// for small `c`, so part of its compilation is in the slope, and the interpreter charges it
	/// as well. The called code returns right away; its execution is charged by the gas meter.
	///
	/// The proof size is the main result of this benchmark.
	#[benchmark(pov_mode = Measured)]
	fn call_with_pvm_code_per_byte(c: Linear<0, { 100 * 1024 }>) -> Result<(), BenchmarkError> {
		let instance =
			Contract::<T>::with_caller(whitelisted_caller(), VmBinaryModule::sized(c), vec![])?;
		instance.set_balance(Pallet::<T>::min_balance());
		let value = Pallet::<T>::min_balance();
		let storage_deposit = default_deposit_limit::<T>();

		#[extrinsic_call]
		call(
			RawOrigin::Signed(instance.caller.clone()),
			instance.address,
			value,
			Weight::MAX,
			storage_deposit,
			vec![],
		);

		Ok(())
	}

	// c: code size in bytes.
	#[benchmark(pov_mode = Measured)]
	fn call_with_pvm_code_per_byte_hot(c: Linear<0, { 100 * 1024 }>) -> Result<(), BenchmarkError> {
		hot_call_setup!(do_call, VmBinaryModule::sized(c));

		let result;
		#[block]
		{
			result = do_call();
		}

		assert_eq!(result.unwrap(), ReturnErrorCode::Success);
		Ok(())
	}

	// This benchmarks the overhead of loading a code of size `c` byte from storage and into
	// the execution engine.
	/// This is similar to `call_with_pvm_code_per_byte` but for EVM bytecode.
	#[benchmark(pov_mode = Measured)]
	fn call_with_evm_code_per_byte(
		c: Linear<1, { MAX_CODE_SIZE as u32 }>,
	) -> Result<(), BenchmarkError> {
		let instance = Contract::<T>::with_caller(
			whitelisted_caller(),
			VmBinaryModule::evm_init_code_for_runtime_size(c),
			vec![],
		)?;
		instance.set_balance(Pallet::<T>::min_balance());
		let value = Pallet::<T>::min_balance();
		let storage_deposit = default_deposit_limit::<T>();

		let code_len = PristineCode::<T>::get(instance.info()?.code_hash)
			.expect("code should be stored")
			.len();
		assert_eq!(
			code_len, c as usize,
			"runtime bytecode should be exactly {c} bytes, got {code_len}"
		);

		#[extrinsic_call]
		call(
			RawOrigin::Signed(instance.caller.clone()),
			instance.address,
			value,
			Weight::MAX,
			storage_deposit,
			vec![],
		);

		Ok(())
	}

	// c: code size in bytes.
	#[benchmark(pov_mode = Measured)]
	fn call_with_evm_code_per_byte_hot(
		c: Linear<1, { MAX_CODE_SIZE as u32 }>,
	) -> Result<(), BenchmarkError> {
		hot_call_setup!(do_call, VmBinaryModule::evm_init_code_for_runtime_size(c));

		let result;
		#[block]
		{
			result = do_call();
		}

		assert_eq!(result.unwrap(), ReturnErrorCode::Success);
		Ok(())
	}

	/// Measures the time the interpreter needs to compile one instruction of a basic block.
	///
	/// The interpreter compiles a basic block when execution first enters it. The called
	/// contract stops at the first instruction of its entry block, which has `n` instructions
	/// (see [`VmBinaryModule::with_entry_block`]). The code has the same size for every `n`, so
	/// the call reads the same storage items of the same size and the slope is the time to
	/// compile one more instruction of the entry block, including its gas cost calculation.
	///
	/// Only the ref time slope is used, for the gas the interpreter charges per compiled
	/// instruction (see [`crate::metering::EngineMeter::interpreter_compilation_cost`]). Loading
	/// the code is charged by `call_with_pvm_code_per_byte`.
	#[benchmark(pov_mode = Measured)]
	fn interpreter_compile_per_instruction(
		n: Linear<2, { limits::code::BASIC_BLOCK_SIZE }>,
	) -> Result<(), BenchmarkError> {
		let instance = Contract::<T>::with_caller(
			whitelisted_caller(),
			VmBinaryModule::with_entry_block(n),
			vec![],
		)?;
		instance.set_balance(Pallet::<T>::min_balance());
		let value = Pallet::<T>::min_balance();
		let storage_deposit = default_deposit_limit::<T>();

		#[block]
		{
			Pallet::<T>::call(
				RawOrigin::Signed(instance.caller.clone()).into(),
				instance.address,
				value,
				Weight::MAX,
				storage_deposit,
				vec![],
			)?;
		}

		Ok(())
	}

	/// Measures the time the interpreter needs to compile and enter a basic block of one
	/// instruction.
	///
	/// The called contract runs through `b` blocks that each hold one taken branch before it
	/// stops (see [`VmBinaryModule::with_branch_blocks`]). The code has the same size for every
	/// `b`. The slope is the time to compile one block of one instruction and to execute that
	/// instruction. The per block cost of compilation is this slope minus the slope of
	/// `interpreter_compile_per_instruction` minus one gas of execution.
	///
	/// Only the ref time slope is used, for the gas the interpreter charges per compiled block
	/// (see [`crate::metering::EngineMeter::interpreter_compilation_cost`]). Loading the code is
	/// charged by `call_with_pvm_code_per_byte`.
	#[benchmark(pov_mode = Measured)]
	fn interpreter_compile_per_block(
		b: Linear<0, { VmBinaryModule::BRANCH_BLOCKS }>,
	) -> Result<(), BenchmarkError> {
		let instance = Contract::<T>::with_caller(
			whitelisted_caller(),
			VmBinaryModule::with_branch_blocks(b),
			vec![],
		)?;
		instance.set_balance(Pallet::<T>::min_balance());
		let value = Pallet::<T>::min_balance();
		let storage_deposit = default_deposit_limit::<T>();

		#[block]
		{
			Pallet::<T>::call(
				RawOrigin::Signed(instance.caller.clone()).into(),
				instance.address,
				value,
				Weight::MAX,
				storage_deposit,
				vec![],
			)?;
		}

		Ok(())
	}

	/// Measures allocating the interpreter's map of compiled blocks per byte of code section.
	///
	/// The map has one entry for every byte of the code section. The measured block resets the
	/// interpreter cache of a freshly prepared instance, which has no map yet, and runs it. The
	/// first compilation allocates the map for the `c` bytes of the code section and charges it.
	/// Every later reset, such as the one when a PVM frame starts during a call or instantiation
	/// the contract makes, forces the same allocation again. The entry block of two instructions is
	/// the same for every `c` (see [`VmBinaryModule::with_code_bytes`]) and is in the intercept,
	/// so the slope is the code map per byte of code.
	///
	/// The interpreter charges the slope per byte of code section whenever it allocates or
	/// rewrites the map, see [`crate::metering::EngineMeter::interpreter_compilation_cost`].
	#[benchmark(pov_mode = Ignored)]
	fn interpreter_code_map_per_byte(c: Linear<0, { VmBinaryModule::MAX_CODE_BYTES }>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::with_code_bytes(c));
		let (mut ext, module) = setup.ext();
		let mut prepared = CallSetup::<T>::prepare_call(&mut ext, module, Vec::new());

		#[block]
		{
			prepared.reset_interpreter_cache().unwrap();
			prepared.call().unwrap();
		}
	}

	/// Measures the allocation of read-write data without initial contents for a PVM frame, per
	/// page.
	///
	/// When a PVM frame starts, the interpreter is made to allocate the read-write data and the
	/// stack of the contract in full (`PreparedCall::allocate_memory`). It allocates one buffer
	/// per region, copies the initial contents of the read-write data from the code and zeroes
	/// the rest of both regions. This benchmark and the two that follow
	/// measure one of the three kinds of pages each: the contract declares `n` pages of that
	/// kind and no other memory. The ranges end at the most pages the upload check admits.
	///
	/// The measured block prepares the call, so the intercept is what that takes for a contract
	/// without memory. The caller of a PVM frame is charged for the pages the code declares
	/// when the frame is created, see `PvmMemoryToken` for how the slopes are used.
	///
	/// The buffer comes from memory that the runtime call has written before and that has left
	/// every cache level since. A loop of calls to one contract gets its buffer from the caches
	/// and is faster. The first use of memory within a runtime call, which the operating system
	/// has to provide first, is not measured: it happens once per runtime call for a piece of
	/// memory, however many frames use that piece afterwards. A buffer of the size is written
	/// and freed first, because the allocator hands out the memory that was freed last for a
	/// size.
	#[benchmark(pov_mode = Ignored)]
	fn pvm_memory_rw_data_per_page(n: Linear<0, { VmBinaryModule::MAX_RW_DATA_PAGES }>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::with_memory(n, 0, 0));
		let (mut ext, module) = setup.ext();

		drop(vec![1u8; (n * limits::PAGE_SIZE) as usize]);
		evict_all_caches();
		let prepared;
		#[block]
		{
			prepared = CallSetup::<T>::prepare_call(&mut ext, module, Vec::new());
		}

		assert_eq!(prepared.memory_map().rw_data_size(), n * limits::PAGE_SIZE);
		assert!(prepared.call().is_ok_and(|output| !output.did_revert()));
	}

	/// Measures the allocation of read-write data with initial contents for a PVM frame, per
	/// page. See [`pvm_memory_rw_data_per_page`].
	///
	/// The interpreter copies the initial contents from the code. They are at an odd offset in
	/// the code of the contract, which is the slower case for the copy. The code has left the
	/// caches as well.
	#[benchmark(pov_mode = Ignored)]
	fn pvm_memory_rw_data_init_per_page(n: Linear<0, { VmBinaryModule::MAX_RW_DATA_INIT_PAGES }>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::with_memory(0, 0, n));
		let (mut ext, module) = setup.ext();

		drop(vec![1u8; (n * limits::PAGE_SIZE) as usize]);
		evict_all_caches();
		let prepared;
		#[block]
		{
			prepared = CallSetup::<T>::prepare_call(&mut ext, module, Vec::new());
		}

		assert_eq!(prepared.memory_map().rw_data_size(), n * limits::PAGE_SIZE);
		assert!(prepared.call().is_ok_and(|output| !output.did_revert()));
	}

	/// Measures the allocation of the stack for a PVM frame, per page. See
	/// [`pvm_memory_rw_data_per_page`].
	#[benchmark(pov_mode = Ignored)]
	fn pvm_memory_stack_per_page(n: Linear<0, { VmBinaryModule::MAX_STACK_PAGES }>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::with_memory(0, n, 0));
		let (mut ext, module) = setup.ext();

		drop(vec![1u8; (n * limits::PAGE_SIZE) as usize]);
		evict_all_caches();
		let prepared;
		#[block]
		{
			prepared = CallSetup::<T>::prepare_call(&mut ext, module, Vec::new());
		}

		assert_eq!(prepared.memory_map().stack_size(), n * limits::PAGE_SIZE);
		assert!(prepared.call().is_ok_and(|output| !output.did_revert()));
	}

	// `c`: Size of the code in bytes.
	// `i`: Size of the input in bytes.
	#[benchmark(pov_mode = Measured)]
	fn instantiate_with_code(
		c: Linear<0, { 100 * 1024 }>,
		i: Linear<0, { limits::CALLDATA_BYTES }>,
	) {
		let pallet_account = whitelisted_pallet_account::<T>();
		let input = vec![42u8; i as usize];
		let salt = [42u8; 32];
		let value = Pallet::<T>::min_balance();
		let caller = whitelisted_caller();
		T::Currency::set_balance(&caller, caller_funding::<T>());
		let VmBinaryModule { code, .. } = VmBinaryModule::sized(c);
		let origin = RawOrigin::Signed(caller.clone());
		if !T::AddressMapper::is_mapped(&caller) {
			T::AddressMapper::map(&caller).unwrap();
		}
		let deployer = T::AddressMapper::to_address(&caller);
		let addr = crate::address::create2(&deployer, &code, &input, &salt);
		let account_id = T::AddressMapper::to_fallback_account_id(&addr);
		let storage_deposit = default_deposit_limit::<T>();
		#[extrinsic_call]
		_(origin, value, Weight::MAX, storage_deposit, code, input, Some(salt));

		let deposit =
			T::Currency::balance_on_hold(&HoldReason::StorageDepositReserve.into(), &account_id);
		// uploading the code reserves some balance in the pallet's account
		let code_deposit = T::Currency::balance_on_hold(
			&HoldReason::CodeUploadDepositReserve.into(),
			&pallet_account,
		);
		let mapping_deposit =
			T::Currency::balance_on_hold(&HoldReason::AddressMapping.into(), &caller);
		let ed = Pallet::<T>::min_balance();
		// the caller also paid the existential deposit of the contract account
		assert_eq!(
			T::Currency::balance(&caller),
			caller_funding::<T>() - value - deposit - code_deposit - mapping_deposit - ed,
		);
		// contract has the full value
		assert_eq!(T::Currency::balance(&account_id), value + Pallet::<T>::min_balance());
	}

	// `c`: Size of the code in bytes.
	// `i`: Size of the input in bytes.
	// `d`: with or without dust value to transfer
	#[benchmark(pov_mode = Measured)]
	fn eth_instantiate_with_code(
		c: Linear<0, { 100 * 1024 }>,
		i: Linear<0, { limits::CALLDATA_BYTES }>,
		d: Linear<0, 1>,
	) -> Result<(), BenchmarkError> {
		let input = vec![42u8; i as usize];

		// Use an `effective_gas_price` that is not a multiple of `T::NativeToEthRatio`
		// to hit the code that charge the rounding error so that tx_cost == effective_gas_price *
		// gas_used
		let effective_gas_price = Pallet::<T>::evm_base_fee() + 1;
		let value = Pallet::<T>::min_balance();
		let dust = 42u32 * d;
		let evm_value =
			Pallet::<T>::convert_native_to_evm(BalanceWithDust::new_unchecked::<T>(value, dust));
		let caller = whitelisted_caller();
		T::Currency::set_balance(&caller, caller_funding::<T>());
		let VmBinaryModule { code, .. } = VmBinaryModule::sized(c);
		let origin = Origin::EthTransaction(caller.clone());
		if !T::AddressMapper::is_mapped(&caller) {
			T::AddressMapper::map(&caller).unwrap();
		}
		let deployer = T::AddressMapper::to_address(&caller);
		let nonce = System::<T>::account_nonce(&caller).try_into().unwrap_or_default();
		let addr = crate::address::create1(&deployer, nonce);

		assert!(AccountInfoOf::<T>::get(&deployer).is_none());

		<T as Config>::FeeInfo::deposit_txfee(
			<T as Config>::Currency::issue(caller_funding::<T>()),
		);

		#[extrinsic_call]
		_(
			origin,
			evm_value,
			Weight::MAX,
			U256::MAX,
			code,
			input,
			TransactionSigned::default().signed_payload(),
			effective_gas_price,
			0,
		);

		// contract has the full value
		assert_eq!(Pallet::<T>::evm_balance(&addr), evm_value);
		Ok(())
	}

	#[benchmark(pov_mode = Measured)]
	fn deposit_eth_extrinsic_revert_event() {
		#[block]
		{
			Pallet::<T>::deposit_event(Event::<T>::EthExtrinsicRevert {
				dispatch_error: crate::Error::<T>::BenchmarkingError.into(),
			});
		}
	}

	// `i`: Size of the input in bytes.
	// `s`: Size of e salt in bytes.
	#[benchmark(pov_mode = Measured)]
	fn instantiate(i: Linear<0, { limits::CALLDATA_BYTES }>) -> Result<(), BenchmarkError> {
		let pallet_account = whitelisted_pallet_account::<T>();
		let input = vec![42u8; i as usize];
		let salt = [42u8; 32];
		let value = Pallet::<T>::min_balance();
		let caller = whitelisted_caller();
		T::Currency::set_balance(&caller, caller_funding::<T>());
		let origin = RawOrigin::Signed(caller.clone());
		if !T::AddressMapper::is_mapped(&caller) {
			T::AddressMapper::map(&caller).unwrap();
		}
		let VmBinaryModule { code, .. } = VmBinaryModule::dummy();
		let storage_deposit = default_deposit_limit::<T>();
		let deployer = T::AddressMapper::to_address(&caller);
		let addr = crate::address::create2(&deployer, &code, &input, &salt);
		let hash = Contracts::<T>::bare_upload_code(origin.clone().into(), code, storage_deposit)?
			.code_hash;
		// The code load prices these reads.
		whitelist_access::<T>(CodeLoadItems::new(hash));
		let account_id = T::AddressMapper::to_fallback_account_id(&addr);

		#[extrinsic_call]
		_(origin, value, Weight::MAX, storage_deposit, hash, input, Some(salt));

		let deposit =
			T::Currency::balance_on_hold(&HoldReason::StorageDepositReserve.into(), &account_id);
		let code_deposit = T::Currency::balance_on_hold(
			&HoldReason::CodeUploadDepositReserve.into(),
			&pallet_account,
		);
		let mapping_deposit =
			T::Currency::balance_on_hold(&HoldReason::AddressMapping.into(), &account_id);
		let ed = Pallet::<T>::min_balance();
		// value and the existential deposit of the contract account were removed from the caller
		assert_eq!(
			T::Currency::total_balance(&caller),
			caller_funding::<T>() - value - deposit - code_deposit - mapping_deposit - ed,
		);
		// contract has the full value
		assert_eq!(T::Currency::balance(&account_id), value + Pallet::<T>::min_balance());

		Ok(())
	}

	// w: with or without the refcount bump of an instantiate from an existing hash
	#[benchmark(pov_mode = Measured)]
	fn code_load(w: Linear<0, 1>) -> Result<(), BenchmarkError> {
		let contract = Contract::<T>::with_index(1, VmBinaryModule::dummy(), vec![])?;
		let code_hash = contract.info()?.code_hash;
		let mut meter =
			TransactionMeter::<T>::new_from_limits(Weight::MAX, BalanceOf::<T>::max_value())
				.map_err(|_| BenchmarkError::Stop("could not build the meter"))?;
		let blob;
		#[block]
		{
			blob = ContractBlob::<T>::from_storage(code_hash, &mut meter);
			if w == 1 {
				CodeInfo::<T>::increment_refcount(code_hash)?;
			}
		}
		assert!(blob.is_ok(), "{:?}", blob.err());
		Ok(())
	}

	#[benchmark(pov_mode = Measured)]
	fn chained_delegation_check() -> Result<(), BenchmarkError> {
		let (address, mut meter) = chained_delegation_setup::<T>()?;
		let mut access_list = AccessList::new();

		let result;
		#[block]
		{
			result = Stack::<T, ContractBlob<T>>::ensure_not_chained_delegation(
				&mut access_list,
				&mut meter,
				Some(address),
			);
		}
		assert!(result.is_err(), "the target is itself delegated, so the check must refuse it");
		assert_eq!(access_list.metrics().cold, 1, "the check touched the target's entry");
		Ok(())
	}

	#[benchmark(pov_mode = Measured)]
	fn chained_delegation_check_hot() -> Result<(), BenchmarkError> {
		let (address, mut meter) = chained_delegation_setup::<T>()?;
		let entry = AccessEntry::AccountInfo { address };
		let key = entry.storage_key::<T>().ok_or(BenchmarkError::Stop("no storage key"))?;
		frame_benchmarking::benchmarking::add_to_whitelist(key.into());
		let mut access_list = AccessList::new();
		access_list.touch(entry, StorageOp::Read);

		let result;
		#[block]
		{
			result = Stack::<T, ContractBlob<T>>::ensure_not_chained_delegation(
				&mut access_list,
				&mut meter,
				Some(address),
			);
		}
		assert!(result.is_err(), "the target is itself delegated, so the check must refuse it");
		assert_eq!(access_list.metrics().hot, 1, "the check found the target's entry warm");
		Ok(())
	}

	// We just call a dummy contract to measure the overhead of the call extrinsic.
	// The size of the data has no influence on the costs of this extrinsic as long as the contract
	// won't call `seal_call_data_copy` in its constructor to copy the data to contract memory.
	// The dummy contract used here does not do this. The costs for the data copy is billed as
	// part of `seal_call_data_copy`. The costs for invoking a contract of a specific size are not
	// part of this benchmark because we cannot know the size of the contract when issuing a call
	// transaction. See `call_with_pvm_code_per_byte` for this.
	//
	// The contract holds its existential deposit, so the call does not pay it. A first value
	// transfer to an account without it is charged separately, see
	// `RuntimeCosts::ExistentialDepositTopUp`.
	#[benchmark(pov_mode = Measured)]
	fn call() -> Result<(), BenchmarkError> {
		let pallet_account = whitelisted_pallet_account::<T>();
		let data = vec![42u8; 1024];
		let instance =
			Contract::<T>::with_caller(whitelisted_caller(), VmBinaryModule::dummy(), vec![])?;
		instance.set_balance(Pallet::<T>::min_balance());
		// The callee's code read is priced by `code_load`.
		whitelist_access::<T>(CodeLoadItems::new(instance.info()?.code_hash));
		let value = Pallet::<T>::min_balance();
		let origin = RawOrigin::Signed(instance.caller.clone());
		let before = T::Currency::balance(&instance.account_id);
		let storage_deposit = default_deposit_limit::<T>();
		assert_first_call_items_not_whitelisted(&instance, false);

		#[extrinsic_call]
		_(origin, instance.address, value, Weight::MAX, storage_deposit, data);
		let deposit = T::Currency::balance_on_hold(
			&HoldReason::StorageDepositReserve.into(),
			&instance.account_id,
		);
		let code_deposit = T::Currency::balance_on_hold(
			&HoldReason::CodeUploadDepositReserve.into(),
			&pallet_account,
		);
		let mapping_deposit =
			T::Currency::balance_on_hold(&HoldReason::AddressMapping.into(), &instance.caller);
		assert_eq!(
			T::Currency::balance(&instance.caller),
			caller_funding::<T>() - value - deposit - code_deposit - mapping_deposit,
			"the caller pays the value and the deposits, and no existential deposit",
		);
		assert_eq!(
			T::Currency::balance(&instance.account_id),
			before + value,
			"the contract receives the value",
		);
		// contract should still exist
		instance.info()?;

		Ok(())
	}

	// `d`: with or without dust value to transfer
	//
	// The contract holds its existential deposit, as for `call`.
	#[benchmark(pov_mode = Measured)]
	fn eth_call(d: Linear<0, 1>) -> Result<(), BenchmarkError> {
		let data = vec![42u8; 1024];
		let instance =
			Contract::<T>::with_caller(whitelisted_caller(), VmBinaryModule::dummy(), vec![])?;
		instance.set_balance(Pallet::<T>::min_balance());
		// The callee's code read is priced by `code_load`.
		whitelist_access::<T>(CodeLoadItems::new(instance.info()?.code_hash));

		// Use an `effective_gas_price` that is not a multiple of `T::NativeToEthRatio`
		// to hit the code that charge the rounding error so that tx_cost == effective_gas_price *
		// gas_used
		let effective_gas_price = Pallet::<T>::evm_base_fee() + 1;
		let value = Pallet::<T>::min_balance();
		let dust = 42u32 * d;
		let evm_value =
			Pallet::<T>::convert_native_to_evm(BalanceWithDust::new_unchecked::<T>(value, dust));

		// need to pass the overdraw check
		<T as Config>::FeeInfo::deposit_txfee(
			<T as Config>::Currency::issue(caller_funding::<T>()),
		);

		let origin = Origin::EthTransaction(instance.caller.clone());
		let before = Pallet::<T>::evm_balance(&instance.address);
		assert_first_call_items_not_whitelisted(&instance, dust != 0);

		#[extrinsic_call]
		_(
			origin,
			instance.address,
			evm_value,
			Weight::MAX,
			U256::MAX,
			data,
			TransactionSigned::default().signed_payload(),
			effective_gas_price,
			0,
			vec![],
		);

		// contract should have received the value
		assert_eq!(Pallet::<T>::evm_balance(&instance.address), before + evm_value);
		// contract should still exist
		instance.info()?;

		Ok(())
	}

	// `c`: Size of the RLP encoded Ethereum transaction in bytes.
	#[benchmark(pov_mode = Measured)]
	fn eth_substrate_call(c: Linear<0, { 100 * 1024 }>) -> Result<(), BenchmarkError> {
		let caller = whitelisted_caller();
		T::Currency::set_balance(&caller, caller_funding::<T>());
		let origin = Origin::EthTransaction(caller);
		let dispatchable = CachedCall::new(frame_system::Call::remark { remark: vec![] }.into());
		#[extrinsic_call]
		_(origin, Box::new(dispatchable), vec![42u8; c as usize]);
		Ok(())
	}

	// This constructs a contract that is maximal expensive to instrument.
	// It creates a maximum number of metering blocks per byte.
	// `c`: Size of the code in bytes.
	#[benchmark(pov_mode = Measured)]
	fn upload_code(c: Linear<0, { 100 * 1024 }>) {
		let caller = whitelisted_caller();
		let pallet_account = whitelisted_pallet_account::<T>();
		T::Currency::set_balance(&caller, caller_funding::<T>());
		let VmBinaryModule { code, hash, .. } = VmBinaryModule::sized(c);
		let origin = RawOrigin::Signed(caller.clone());
		let storage_deposit = default_deposit_limit::<T>();
		#[extrinsic_call]
		_(origin, code, storage_deposit);
		// uploading the code reserves some balance in the pallet's account
		assert!(T::Currency::total_balance_on_hold(&pallet_account) > 0u32.into());
		assert!(<Contract<T>>::code_exists(&hash));
	}

	// Removing code does not depend on the size of the contract because all the information
	// needed to verify the removal claim (refcount, owner) is stored in a separate storage
	// item (`CodeInfoOf`).
	#[benchmark(pov_mode = Measured)]
	fn remove_code() -> Result<(), BenchmarkError> {
		let caller = whitelisted_caller();
		let pallet_account = whitelisted_pallet_account::<T>();
		T::Currency::set_balance(&caller, caller_funding::<T>());
		let VmBinaryModule { code, hash, .. } = VmBinaryModule::dummy();
		let origin = RawOrigin::Signed(caller.clone());
		let storage_deposit = default_deposit_limit::<T>();
		let uploaded =
			<Contracts<T>>::bare_upload_code(origin.clone().into(), code, storage_deposit)?;
		assert_eq!(uploaded.code_hash, hash);
		assert_eq!(uploaded.deposit, T::Currency::total_balance_on_hold(&pallet_account));
		assert!(<Contract<T>>::code_exists(&hash));
		#[extrinsic_call]
		_(origin, hash);
		// removing the code should have unreserved the deposit
		assert_eq!(T::Currency::total_balance_on_hold(&pallet_account), 0u32.into());
		assert!(<Contract<T>>::code_removed(&hash));
		Ok(())
	}

	#[benchmark(pov_mode = Measured)]
	fn set_code() -> Result<(), BenchmarkError> {
		let instance =
			<Contract<T>>::with_caller(whitelisted_caller(), VmBinaryModule::dummy(), vec![])?;
		// we just add some bytes so that the code hash is different
		let VmBinaryModule { code, .. } = VmBinaryModule::dummy_unique(128);
		let origin = RawOrigin::Signed(instance.caller.clone());
		let storage_deposit = default_deposit_limit::<T>();
		let hash =
			<Contracts<T>>::bare_upload_code(origin.into(), code, storage_deposit)?.code_hash;
		assert_ne!(instance.info()?.code_hash, hash);
		#[extrinsic_call]
		_(RawOrigin::Root, instance.address, hash);
		assert_eq!(instance.info()?.code_hash, hash);
		Ok(())
	}

	#[benchmark(pov_mode = Measured)]
	fn map_account() {
		let caller = whitelisted_caller();
		T::Currency::set_balance(&caller, caller_funding::<T>());
		let origin = RawOrigin::Signed(caller.clone());
		if T::AddressMapper::is_mapped(&caller) {
			T::AddressMapper::unmap(&caller).unwrap();
		}
		assert!(!T::AddressMapper::is_mapped(&caller));
		#[extrinsic_call]
		_(origin);
		assert!(T::AddressMapper::is_mapped(&caller));
	}

	#[benchmark(pov_mode = Measured)]
	fn unmap_account() {
		let caller = whitelisted_caller();
		T::Currency::set_balance(&caller, caller_funding::<T>());
		let origin = RawOrigin::Signed(caller.clone());
		if !T::AddressMapper::is_mapped(&caller) {
			T::AddressMapper::map(&caller).unwrap();
		}
		assert!(T::AddressMapper::is_mapped(&caller));
		#[extrinsic_call]
		_(origin);
		assert!(!T::AddressMapper::is_mapped(&caller));
	}

	/// Worst case: every input account is not eth-derived, not yet mapped, and
	/// already carries an [`HoldReason::AddressMapping`] hold. The per-account
	/// loop body in `batch_map_accounts` then both inserts the [`OriginalAccount`]
	/// entry via `map_no_deposit_unchecked` *and* releases the existing hold.
	#[benchmark(pov_mode = Measured)]
	fn batch_map_accounts(a: Linear<0, 1024>) -> Result<(), BenchmarkError> {
		use frame_benchmarking::v2::account;

		let caller: T::AccountId = whitelisted_caller();
		T::Currency::set_balance(&caller, caller_funding::<T>());

		// Matches the deposit that `AccountId32Mapper::map` would normally take.
		let deposit = T::DepositPerByte::get()
			.saturating_mul(52u32.into())
			.saturating_add(T::DepositPerItem::get());

		let mut accounts = Vec::with_capacity(a as usize);
		for i in 0..a {
			let account_id: T::AccountId = account("to_map", i, 0);
			T::Currency::set_balance(&account_id, caller_funding::<T>());
			T::Currency::hold(&HoldReason::AddressMapping.into(), &account_id, deposit)?;
			accounts.push(account_id);
		}

		#[extrinsic_call]
		_(RawOrigin::Signed(caller), accounts.clone());

		for account_id in &accounts {
			assert!(T::AddressMapper::is_mapped(account_id));
			assert_eq!(
				T::Currency::balance_on_hold(&HoldReason::AddressMapping.into(), account_id),
				0u32.into(),
			);
		}

		Ok(())
	}

	#[benchmark(pov_mode = Measured)]
	fn dispatch_as_fallback_account() {
		let caller = whitelisted_caller();
		T::Currency::set_balance(&caller, caller_funding::<T>());
		let origin = RawOrigin::Signed(caller.clone());
		let dispatchable = CachedCall::new(frame_system::Call::remark { remark: vec![] }.into());
		#[extrinsic_call]
		_(origin, Box::new(dispatchable));
	}

	#[benchmark(pov_mode = Measured)]
	fn noop_host_fn(r: Linear<0, API_BENCHMARK_RUNS>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::noop());
		let (mut ext, module) = setup.ext();
		let prepared = CallSetup::<T>::prepare_call(&mut ext, module, r.encode());
		#[block]
		{
			prepared.call().unwrap();
		}
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_caller() {
		let len = H160::len_bytes();
		build_runtime!(runtime, memory: [vec![0u8; len as _], ]);

		let result;
		#[block]
		{
			result = runtime.bench_caller(memory.as_mut_slice(), 0);
		}

		assert_ok!(result);
		assert_eq!(
			<H160 as Decode>::decode(&mut &memory[..]).unwrap(),
			T::AddressMapper::to_address(&runtime.ext().caller().account_id().unwrap())
		);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_origin() {
		let len = H160::len_bytes();
		build_runtime!(runtime, memory: [vec![0u8; len as _], ]);

		let result;
		#[block]
		{
			result = runtime.bench_origin(memory.as_mut_slice(), 0);
		}

		assert_ok!(result);
		assert_eq!(
			<H160 as Decode>::decode(&mut &memory[..]).unwrap(),
			T::AddressMapper::to_address(&runtime.ext().origin().account_id().unwrap())
		);
	}

	#[benchmark(pov_mode = Measured)]
	fn to_account_id() {
		// use a mapped address for the benchmark, to ensure that we bench the worst
		// case (and not the fallback case).
		let account_id = account("precompile_to_account_id", 0, 0);
		let address = {
			T::Currency::set_balance(&account_id, caller_funding::<T>());
			if !T::AddressMapper::is_mapped(&account_id) {
				T::AddressMapper::map(&account_id).unwrap();
			}
			T::AddressMapper::to_address(&account_id)
		};

		let input_bytes = ISystem::ISystemCalls::toAccountId(ISystem::toAccountIdCall {
			input: address.0.into(),
		})
		.abi_encode();

		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkSystem::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		let raw_data = result.unwrap().data;
		let data = Bytes::abi_decode(&raw_data).expect("decoding failed");
		assert_ne!(
			data.0.as_ref()[20..32],
			[0xEE; 12],
			"fallback suffix found where none should be"
		);
		assert_eq!(T::AccountId::decode(&mut data.as_ref()), Ok(account_id),);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_code_hash() {
		let contract = Contract::<T>::with_index(1, VmBinaryModule::dummy(), vec![]).unwrap();
		let len = <sp_core::H256 as MaxEncodedLen>::max_encoded_len() as u32;
		build_runtime!(runtime, memory: [vec![0u8; len as _], contract.account_id.encode(), ]);

		let result;
		#[block]
		{
			result = runtime.bench_code_hash(memory.as_mut_slice(), len, 0);
		}

		assert_ok!(result);
		assert_eq!(
			<sp_core::H256 as Decode>::decode(&mut &memory[..]).unwrap(),
			contract.info().unwrap().code_hash
		);
	}

	#[benchmark(pov_mode = Measured)]
	fn own_code_hash() {
		let input_bytes =
			ISystem::ISystemCalls::ownCodeHash(ISystem::ownCodeHashCall {}).abi_encode();
		let mut call_setup = CallSetup::<T>::default();
		let contract_acc = call_setup.contract().account_id.clone();
		let caller = call_setup.contract().address;
		call_setup.set_origin(ExecOrigin::from_account_id(contract_acc));
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkSystem::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		assert!(result.is_ok());
		let caller_code_hash = ext.code_hash(&caller);
		assert_eq!(caller_code_hash.0.to_vec(), result.unwrap().data);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_code_size() {
		let contract = Contract::<T>::with_index(1, VmBinaryModule::dummy(), vec![]).unwrap();
		build_runtime!(runtime, memory: [contract.address.encode(),]);

		let result;
		#[block]
		{
			result = runtime.bench_code_size(memory.as_mut_slice(), 0);
		}

		assert_eq!(result.unwrap(), VmBinaryModule::dummy().code.len() as u64);
	}

	#[benchmark(pov_mode = Measured)]
	fn caller_is_origin() {
		let input_bytes =
			ISystem::ISystemCalls::callerIsOrigin(ISystem::callerIsOriginCall {}).abi_encode();

		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkSystem::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		let raw_data = result.unwrap().data;
		let is_origin = Bool::abi_decode(&raw_data[..]).expect("decoding failed");
		assert!(is_origin);
	}

	#[benchmark(pov_mode = Measured)]
	fn caller_is_root() {
		let input_bytes =
			ISystem::ISystemCalls::callerIsRoot(ISystem::callerIsRootCall {}).abi_encode();

		let mut setup = CallSetup::<T>::default();
		setup.set_origin(ExecOrigin::Root);
		let (mut ext, _) = setup.ext();

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkSystem::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		let raw_data = result.unwrap().data;
		let is_root = Bool::abi_decode(&raw_data).expect("decoding failed");
		assert!(is_root);
	}

	#[benchmark(pov_mode = Measured)]
	fn origin_is_root() {
		let input_bytes =
			ISystem::ISystemCalls::originIsRoot(ISystem::originIsRootCall {}).abi_encode();

		let mut setup = CallSetup::<T>::default();
		setup.set_origin(ExecOrigin::Root);
		let (mut ext, _) = setup.ext();

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkSystem::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		let raw_data = result.unwrap().data;
		let is_root = Bool::abi_decode(&raw_data).expect("decoding failed");
		assert!(is_root);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_address() {
		let len = H160::len_bytes();
		build_runtime!(runtime, memory: [vec![0u8; len as _], ]);

		let result;
		#[block]
		{
			result = runtime.bench_address(memory.as_mut_slice(), 0);
		}
		assert_ok!(result);
		assert_eq!(<H160 as Decode>::decode(&mut &memory[..]).unwrap(), runtime.ext().address());
	}

	#[benchmark(pov_mode = Measured)]
	fn weight_left() {
		let input_bytes =
			ISystem::ISystemCalls::weightLeft(ISystem::weightLeftCall {}).abi_encode();

		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let weight_left_before = ext.frame_meter().weight_left().unwrap();
		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkSystem::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		let weight_left_after = ext.frame_meter().weight_left().unwrap();
		assert_ne!(weight_left_after.ref_time(), 0);
		assert!(weight_left_before.ref_time() > weight_left_after.ref_time());

		let raw_data = result.unwrap().data;
		type MyTy = (Uint<64>, Uint<64>);
		let foo = MyTy::abi_decode(&raw_data[..]).unwrap();
		assert_eq!(weight_left_after.ref_time(), foo.0);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_ref_time_left() {
		build_runtime!(runtime, memory: [vec![], ]);

		let result;
		#[block]
		{
			result = runtime.bench_ref_time_left(memory.as_mut_slice());
		}
		assert_eq!(result.unwrap(), runtime.ext().gas_left());
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_balance() {
		build_runtime!(runtime, contract, memory: [[0u8;32], ]);
		contract.set_balance(BalanceWithDust::new_unchecked::<T>(
			Pallet::<T>::min_balance() * 2u32.into(),
			42u32,
		));
		// A `transfer` or `send` receiver runs on a stipend too small for a storage read, and must
		// still be able to read its own balance. In a contract called without value by another
		// contract, the read is unpaid until a follow-up extends cold/hot pricing to `BALANCE`.
		let account_id = &contract.account_id;
		whitelist_account!(account_id);

		let result;
		#[block]
		{
			result = runtime.bench_balance(memory.as_mut_slice(), 0);
		}
		assert_ok!(result);
		assert_eq!(
			U256::from_little_endian(&memory[..]),
			Pallet::<T>::convert_native_to_evm(BalanceWithDust::new_unchecked::<T>(
				Pallet::<T>::min_balance(),
				42
			))
		);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_balance_of() {
		let len = <sp_core::U256 as MaxEncodedLen>::max_encoded_len();
		let account = account::<T::AccountId>("target", 0, 0);
		<T as Config>::AddressMapper::map_no_deposit_unchecked(&account).unwrap();

		let address = T::AddressMapper::to_address(&account);
		let balance = Pallet::<T>::min_balance() * 2u32.into();
		T::Currency::set_balance(&account, balance);
		AccountInfoOf::<T>::insert(&address, AccountInfo { dust: 42, ..Default::default() });

		build_runtime!(runtime, memory: [vec![0u8; len], address.0, ]);

		let result;
		#[block]
		{
			result = runtime.bench_balance_of(memory.as_mut_slice(), len as u32, 0);
		}

		assert_ok!(result);
		assert_eq!(
			U256::from_little_endian(&memory[..len]),
			Pallet::<T>::convert_native_to_evm(BalanceWithDust::new_unchecked::<T>(
				Pallet::<T>::min_balance(),
				42
			))
		);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_get_immutable_data(n: Linear<1, { limits::IMMUTABLE_BYTES }>) {
		let len = n as usize;
		let immutable_data = vec![1u8; len];

		build_runtime!(runtime, contract, memory: [(len as u32).encode(), vec![0u8; len],]);

		<ImmutableDataOf<T>>::insert::<_, BoundedVec<_, _>>(
			contract.address,
			immutable_data.clone().try_into().unwrap(),
		);

		let result;
		#[block]
		{
			result = runtime.bench_get_immutable_data(memory.as_mut_slice(), 4, 0 as u32);
		}

		assert_ok!(result);
		assert_eq!(&memory[0..4], (len as u32).encode());
		assert_eq!(&memory[4..len + 4], &immutable_data);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_set_immutable_data(n: Linear<1, { limits::IMMUTABLE_BYTES }>) {
		let len = n as usize;
		let mut memory = vec![1u8; len];
		let mut setup = CallSetup::<T>::default();
		let input = setup.data();
		let (mut ext, _) = setup.ext();
		ext.override_export(crate::exec::ExportedFunction::Constructor);

		let mut runtime = pvm::Runtime::<_, [u8]>::new(&mut ext, input);

		let result;
		#[block]
		{
			result = runtime.bench_set_immutable_data(memory.as_mut_slice(), 0, n);
		}

		assert_ok!(result);
		assert_eq!(&memory[..], &<ImmutableDataOf<T>>::get(setup.contract().address).unwrap()[..]);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_value_transferred() {
		build_runtime!(runtime, memory: [[0u8;32], ]);
		let result;
		#[block]
		{
			result = runtime.bench_value_transferred(memory.as_mut_slice(), 0);
		}
		assert_ok!(result);
		assert_eq!(U256::from_little_endian(&memory[..]), runtime.ext().value_transferred());
	}

	#[benchmark(pov_mode = Measured)]
	fn minimum_balance() {
		let input_bytes =
			ISystem::ISystemCalls::minimumBalance(ISystem::minimumBalanceCall {}).abi_encode();

		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkSystem::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		let min: U256 = crate::Pallet::<T>::convert_native_to_evm(T::Currency::minimum_balance());
		let min =
			crate::precompiles::alloy::primitives::aliases::U256::abi_decode(&min.to_big_endian())
				.unwrap();

		let raw_data = result.unwrap().data;
		let returned_min =
			crate::precompiles::alloy::primitives::aliases::U256::abi_decode(&raw_data)
				.expect("decoding failed");
		assert_eq!(returned_min, min);
	}

	// d: with or without dust value to burn
	#[benchmark(pov_mode = Measured)]
	fn burn(d: Linear<0, 1>) -> Result<(), BenchmarkError> {
		// The contract holds no dust, so burning dust has to convert it from the balance first.
		let amount = BalanceWithDust::new_unchecked::<T>(1_000_000u32.into(), 100u32 * d);
		let evm_amount = Pallet::<T>::convert_native_to_evm(amount);
		let input_bytes = ISystem::ISystemCalls::burn(ISystem::burnCall {
			amount: crate::precompiles::alloy::primitives::U256::from_be_bytes(
				evm_amount.to_big_endian(),
			),
		})
		.abi_encode();

		// `CallSetup` whitelists the account info of its own contract, so the burner is another
		// one. The weight then covers loading the account info of the burner, which a caller
		// outside of a contract frame has not paid for. The assertion guards the system account
		// of the burner against a future whitelist.
		let burner = Contract::<T>::with_index(1, VmBinaryModule::dummy(), vec![])?;
		burner.set_balance(caller_funding::<T>());
		assert_account_not_whitelisted::<T>(&burner.account_id);
		let mut call_setup = CallSetup::<T>::default();
		call_setup.set_origin(ExecOrigin::from_account_id(burner.account_id.clone()));
		let (mut ext, _) = call_setup.ext();
		let balance_before = Pallet::<T>::evm_balance(&burner.address);

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkSystem::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}

		assert!(!result.unwrap().did_revert());
		assert_eq!(Pallet::<T>::evm_balance(&burner.address), balance_before - evm_amount);
		Ok(())
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_return_data_size() {
		let mut setup = CallSetup::<T>::default();
		let (mut ext, _) = setup.ext();
		let mut runtime = pvm::Runtime::new(&mut ext, vec![]);
		let mut memory = memory!(vec![],);
		*runtime.ext().last_frame_output_mut() =
			ExecReturnValue { data: vec![42; 256], ..Default::default() };
		let result;
		#[block]
		{
			result = runtime.bench_return_data_size(memory.as_mut_slice());
		}
		assert_eq!(result.unwrap(), 256);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_call_data_size() {
		let mut setup = CallSetup::<T>::default();
		let (mut ext, _) = setup.ext();
		let mut runtime = pvm::Runtime::new(&mut ext, vec![42u8; 128 as usize]);
		let mut memory = memory!(vec![0u8; 4],);
		let result;
		#[block]
		{
			result = runtime.bench_call_data_size(memory.as_mut_slice());
		}
		assert_eq!(result.unwrap(), 128);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_gas_limit() {
		build_runtime!(runtime, memory: []);
		let result;
		#[block]
		{
			result = runtime.bench_gas_limit(&mut memory);
		}
		assert_eq!(U256::from(result.unwrap()), <Pallet<T>>::evm_block_gas_limit());
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_gas_price() {
		build_runtime!(runtime, memory: []);
		let result;
		#[block]
		{
			result = runtime.bench_gas_price(memory.as_mut_slice());
		}
		assert_eq!(U256::from(result.unwrap()), <Pallet<T>>::evm_base_fee());
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_base_fee() {
		build_runtime!(runtime, memory: [[1u8;32], ]);
		let result;
		#[block]
		{
			result = runtime.bench_base_fee(memory.as_mut_slice(), 0);
		}
		assert_ok!(result);
		assert_eq!(U256::from_little_endian(&memory[..]), <crate::Pallet<T>>::evm_base_fee());
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_block_number() {
		build_runtime!(runtime, memory: [[0u8;32], ]);
		let result;
		#[block]
		{
			result = runtime.bench_block_number(memory.as_mut_slice(), 0);
		}
		assert_ok!(result);
		assert_eq!(U256::from_little_endian(&memory[..]), runtime.ext().block_number());
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_block_author() {
		build_runtime!(runtime, memory: [[123u8; 20], ]);

		// The pre-runtime digest log is unbounded; usually around 3 items but it can vary.
		// To get safe benchmark results despite that, populate it with a bunch of random logs to
		// ensure iteration over many items (we just overestimate the cost of the API).
		for i in 0..16 {
			frame_system::Pallet::<T>::deposit_log(DigestItem::PreRuntime(
				[i, i, i, i],
				vec![i; 128],
			));
			frame_system::Pallet::<T>::deposit_log(DigestItem::Consensus(
				[i, i, i, i],
				vec![i; 128],
			));
			frame_system::Pallet::<T>::deposit_log(DigestItem::Seal([i, i, i, i], vec![i; 128]));
			frame_system::Pallet::<T>::deposit_log(DigestItem::Other(vec![i; 128]));
		}

		// The content of the pre-runtime digest log depends on the configured consensus.
		// However, mismatching logs are simply ignored. Thus we construct fixtures which will
		// let the API to return a value in both BABE and AURA consensus.

		// Construct a `Digest` log fixture returning some value in BABE
		let primary_pre_digest = vec![0; <PrimaryPreDigest as MaxEncodedLen>::max_encoded_len()];
		let pre_digest =
			PreDigest::Primary(PrimaryPreDigest::decode(&mut &primary_pre_digest[..]).unwrap());
		frame_system::Pallet::<T>::deposit_log(DigestItem::PreRuntime(
			BABE_ENGINE_ID,
			pre_digest.encode(),
		));
		frame_system::Pallet::<T>::deposit_log(DigestItem::Seal(
			BABE_ENGINE_ID,
			pre_digest.encode(),
		));

		// Construct a `Digest` log fixture returning some value in AURA
		let slot = Slot::default();
		frame_system::Pallet::<T>::deposit_log(DigestItem::PreRuntime(
			AURA_ENGINE_ID,
			slot.encode(),
		));
		frame_system::Pallet::<T>::deposit_log(DigestItem::Seal(AURA_ENGINE_ID, slot.encode()));

		let result;
		#[block]
		{
			result = runtime.bench_block_author(memory.as_mut_slice(), 0);
		}
		assert_ok!(result);

		let block_author = runtime.ext().block_author();
		assert_eq!(&memory[..], block_author.as_bytes());
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_block_hash() {
		let mut memory = vec![0u8; 64];
		let mut setup = CallSetup::<T>::default();
		let input = setup.data();
		let (mut ext, _) = setup.ext();
		ext.set_block_number(BlockNumberFor::<T>::from(1u32));

		let mut runtime = pvm::Runtime::<_, [u8]>::new(&mut ext, input);

		let block_hash = H256::from([1; 32]);

		// Store block hash in pallet-revive BlockHash mapping
		crate::BlockHash::<T>::insert(crate::BlockNumberFor::<T>::from(0u32), block_hash);

		let result;
		#[block]
		{
			result = runtime.bench_block_hash(memory.as_mut_slice(), 32, 0);
		}
		assert_ok!(result);
		assert_eq!(&memory[..32], &block_hash.0);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_now() {
		build_runtime!(runtime, memory: [[0u8;32], ]);
		let result;
		#[block]
		{
			result = runtime.bench_now(memory.as_mut_slice(), 0);
		}
		assert_ok!(result);
		assert_eq!(U256::from_little_endian(&memory[..]), runtime.ext().now());
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_copy_to_contract(n: Linear<0, { limits::code::BLOB_BYTES - 4 }>) {
		let mut setup = CallSetup::<T>::default();
		let (mut ext, _) = setup.ext();
		let mut runtime = pvm::Runtime::new(&mut ext, vec![]);
		let mut memory = memory!(n.encode(), vec![0u8; n as usize],);
		let result;
		#[block]
		{
			result = runtime.write_sandbox_output(
				memory.as_mut_slice(),
				4,
				0,
				&vec![42u8; n as usize],
				false,
				|_| None,
			);
		}
		assert_ok!(result);
		assert_eq!(&memory[..4], &n.encode());
		assert_eq!(&memory[4..], &vec![42u8; n as usize]);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_call_data_load() {
		let mut setup = CallSetup::<T>::default();
		let (mut ext, _) = setup.ext();
		let mut runtime = pvm::Runtime::new(&mut ext, vec![42u8; 32]);
		let mut memory = memory!(vec![0u8; 32],);
		let result;
		#[block]
		{
			result = runtime.bench_call_data_load(memory.as_mut_slice(), 0, 0);
		}
		assert_ok!(result);
		assert_eq!(&memory[..], &vec![42u8; 32]);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_call_data_copy(n: Linear<0, { limits::code::BLOB_BYTES }>) {
		let mut setup = CallSetup::<T>::default();
		let (mut ext, _) = setup.ext();
		let mut runtime = pvm::Runtime::new(&mut ext, vec![42u8; n as usize]);
		let mut memory = memory!(vec![0u8; n as usize],);
		let result;
		#[block]
		{
			result = runtime.bench_call_data_copy(memory.as_mut_slice(), 0, n, 0);
		}
		assert_ok!(result);
		assert_eq!(&memory[..], &vec![42u8; n as usize]);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_return(n: Linear<0, { limits::CALLDATA_BYTES }>) {
		build_runtime!(runtime, memory: [n.to_le_bytes(), vec![42u8; n as usize], ]);

		let result;
		#[block]
		{
			result = runtime.bench_seal_return(memory.as_mut_slice(), 0, 0, n);
		}

		assert!(matches!(
			result,
			Err(crate::vm::pvm::TrapReason::Return(crate::vm::pvm::ReturnData { .. }))
		));
	}

	/// Benchmark the cost of terminating a contract.
	///
	/// The contract sends its balance to a beneficiary that holds its existential deposit. Paying
	/// the existential deposit of a beneficiary that does not hold it is charged separately, see
	/// `RuntimeCosts::ExistentialDepositTopUp`.
	///
	/// `r`: whether the old code will be removed as a result of this operation. (1: yes, 0: no)
	#[benchmark(pov_mode = Measured)]
	fn seal_terminate(r: Linear<0, 1>) -> Result<(), BenchmarkError> {
		let delete_code = r == 1;
		let beneficiary = H160([0xbe; 20]);
		let beneficiary_account = T::AddressMapper::to_account_id(&beneficiary);
		let ed = Pallet::<T>::min_balance();
		T::Currency::set_balance(&beneficiary_account, ed);

		build_runtime!(runtime, instance, memory: [beneficiary.as_bytes().to_vec(),]);
		instance.set_balance(ed + ed);
		let code_hash = instance.info()?.code_hash;

		// Increment the refcount of the code hash so that it does not get deleted
		if !delete_code {
			<CodeInfo<T>>::increment_refcount(code_hash).unwrap();
		}
		assert_account_not_whitelisted::<T>(&instance.account_id);
		let caller_before = T::Currency::balance(&instance.caller);

		let result;
		#[block]
		{
			result = runtime.bench_terminate(memory.as_mut_slice(), 0);
		}

		assert!(matches!(result, Err(crate::vm::pvm::TrapReason::Termination)));
		assert_eq!(
			T::Currency::balance(&instance.caller),
			caller_before,
			"the origin pays no existential deposit",
		);
		assert_eq!(
			T::Currency::balance(&beneficiary_account),
			ed + ed,
			"the beneficiary receives the balance of the contract",
		);

		Ok(())
	}

	/// The teardown of a terminated contract at the end of the call stack.
	#[benchmark(pov_mode = Measured)]
	fn seal_terminate_logic() -> Result<(), BenchmarkError> {
		let caller = whitelisted_caller();
		let beneficiary = account::<T::AccountId>("beneficiary", 0, 0);
		T::AddressMapper::map_no_deposit_unchecked(&beneficiary)?;

		build_runtime!(_runtime, instance, _memory: [vec![0u8; 0], ]);
		let code_hash = instance.info()?.code_hash;

		assert!(PristineCode::<T>::get(code_hash).is_some());

		T::Currency::set_balance(&instance.account_id, Pallet::<T>::min_balance() * 10u32.into());

		let storage_deposit = T::Currency::balance_on_hold(
			&HoldReason::StorageDepositReserve.into(),
			&instance.account_id,
		);
		NativeDepositOf::<T>::insert(&instance.account_id, &caller, storage_deposit);

		let mut transaction_meter = TransactionMeter::new(TransactionLimits::WeightAndDeposit {
			weight_limit: Default::default(),
			deposit_limit: BalanceOf::<T>::max_value(),
		})
		.unwrap();
		let exec_config = ExecConfig::new_substrate_tx();
		let contract_account = &instance.account_id;
		let origin = &ExecOrigin::from_account_id(caller);
		assert_account_not_whitelisted::<T>(contract_account);

		#[block]
		{
			crate::exec::bench_do_terminate::<T>(
				&mut transaction_meter,
				&exec_config,
				contract_account,
				&origin,
				&beneficiary,
			);
		}

		// Check that the contract is removed
		assert!(PristineCode::<T>::get(code_hash).is_none());

		// Check that the balance has been transferred away
		let balance = <T as Config>::Currency::total_balance(&instance.account_id);
		assert_eq!(balance, 0u32.into());

		// Check that the beneficiary received the balance
		let balance = <T as Config>::Currency::balance(&beneficiary);
		assert_eq!(balance, Pallet::<T>::min_balance() + Pallet::<T>::min_balance() * 9u32.into());

		Ok(())
	}

	// Benchmark the overhead that topics generate.
	// `t`: Number of topics
	// `n`: Size of event payload in bytes
	#[benchmark(pov_mode = Measured)]
	fn seal_deposit_event(
		t: Linear<0, { limits::NUM_EVENT_TOPICS as u32 }>,
		n: Linear<0, { limits::EVENT_BYTES }>,
	) {
		let num_topic = t as u32;
		let topics = (0..t).map(|i| H256::repeat_byte(i as u8)).collect::<Vec<_>>();
		let topics_data =
			topics.iter().flat_map(|hash| hash.as_bytes().to_vec()).collect::<Vec<u8>>();
		let data = vec![42u8; n as _];
		build_runtime!(runtime, instance, memory: [ topics_data, data, ]);

		// Inside an ethereum transaction, the worst case: the log is also captured into the open
		// receipt, which encodes it, accrues the bloom and writes what the transaction has
		// committed so far to storage.
		let result;
		#[block]
		{
			result = block_storage::bench_with_ethereum_context(|| {
				runtime.bench_deposit_event(
					memory.as_mut_slice(),
					0, // topics_ptr
					num_topic,
					topics_data.len() as u32, // data_ptr
					n,                        // data_len
				)
			});
		}
		assert_ok!(result);

		let events = System::<T>::events();
		let record = &events[events.len() - 1];

		assert_eq!(
			record.event,
			crate::Event::ContractEmitted { contract: instance.address, data, topics }.into(),
		);
	}

	enum TrieFill {
		Empty,
		Full,
	}

	enum SlotAccess {
		Cold,
		Hot,
	}

	fn build_storage_contract<T: Config>(
		op: StorageOp,
		fill: TrieFill,
	) -> Result<(ContractInfo<T>, Vec<u8>, Vec<u8>), BenchmarkError> {
		let key = vec![0u8; limits::STORAGE_KEY_BYTES as usize];
		let value = vec![1u8; limits::STORAGE_BYTES as usize];
		let initial_value = match op {
			StorageOp::Read => value.clone(),
			StorageOp::Write => vec![42u8; limits::STORAGE_BYTES as usize],
		};

		let instance = match fill {
			TrieFill::Full => {
				Contract::<T>::with_unbalanced_storage_trie(VmBinaryModule::dummy(), &key)?
			},
			TrieFill::Empty => Contract::<T>::new(VmBinaryModule::dummy(), vec![])?,
		};
		let info = instance.info()?;
		info.bench_write_raw(&key, Some(initial_value), false)
			.map_err(|_| "Failed to write to storage during setup.")?;
		Ok((info, key, value))
	}

	enum StorageCall {
		Clear,
		Contains,
		Take,
	}

	fn setup_precompile_bench<T: Config>(
		op: StorageCall,
		key_byte: u8,
		access: SlotAccess,
	) -> Result<(CallSetup<T>, Key, Vec<u8>), BenchmarkError> {
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![key_byte; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;
		let raw_key = vec![key_byte; max_key_len as usize].into();
		let input_bytes = match op {
			StorageCall::Clear => {
				IStorage::IStorageCalls::clearStorage(IStorage::clearStorageCall {
					flags: StorageFlags::empty().bits(),
					key: raw_key,
					isFixedKey: false,
				})
			},
			StorageCall::Contains => {
				IStorage::IStorageCalls::containsStorage(IStorage::containsStorageCall {
					flags: StorageFlags::empty().bits(),
					key: raw_key,
					isFixedKey: false,
				})
			},
			StorageCall::Take => IStorage::IStorageCalls::takeStorage(IStorage::takeStorageCall {
				flags: StorageFlags::empty().bits(),
				key: raw_key,
				isFixedKey: false,
			}),
		}
		.abi_encode();

		let call_setup = CallSetup::<T>::default();
		if matches!(access, SlotAccess::Hot) {
			let info = call_setup.contract().info()?;
			frame_benchmarking::add_to_whitelist_child(
				info.child_trie_info().storage_key().to_vec(),
				key.hash(),
			);
		}
		Ok((call_setup, key, input_bytes))
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn get_storage_empty() -> Result<(), BenchmarkError> {
		let (info, key, value) = build_storage_contract::<T>(StorageOp::Read, TrieFill::Empty)?;
		let child_trie_info = info.child_trie_info();

		let result;
		#[block]
		{
			result = child::get_raw(&child_trie_info, &key);
		}

		assert_eq!(result, Some(value));
		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn get_storage_full() -> Result<(), BenchmarkError> {
		let (info, key, value) = build_storage_contract::<T>(StorageOp::Read, TrieFill::Full)?;
		let child_trie_info = info.child_trie_info();

		let result;
		#[block]
		{
			result = child::get_raw(&child_trie_info, &key);
		}

		assert_eq!(result, Some(value));
		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn set_storage_empty() -> Result<(), BenchmarkError> {
		let (info, key, value) = build_storage_contract::<T>(StorageOp::Write, TrieFill::Empty)?;

		let val = Some(value.clone());
		let result;
		#[block]
		{
			result = info.bench_write_raw(&key, val, true);
		}

		assert_ok!(result);
		assert_eq!(child::get_raw(&info.child_trie_info(), &key).unwrap(), value);
		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn set_storage_full() -> Result<(), BenchmarkError> {
		let (info, key, value) = build_storage_contract::<T>(StorageOp::Write, TrieFill::Full)?;

		let val = Some(value.clone());
		let result;
		#[block]
		{
			result = info.bench_write_raw(&key, val, true);
		}

		assert_ok!(result);
		assert_eq!(child::get_raw(&info.child_trie_info(), &key).unwrap(), value);
		Ok(())
	}

	/// Worst-case lookup keys: differing only at the tail, comparisons walk the whole key.
	fn shared_prefix_keys(count: usize, suffix_of: impl Fn(u64) -> u64) -> Vec<Vec<u8>> {
		(0..count as u64)
			.map(|i| {
				let mut key = vec![0u8; limits::STORAGE_KEY_BYTES as usize];
				key[limits::STORAGE_KEY_BYTES as usize - 8..]
					.copy_from_slice(&suffix_of(i).to_be_bytes());
				key
			})
			.collect()
	}

	/// Probed keys must exist, or reads measure a proof-of-absence walk instead.
	/// Whitelisting keeps them out of the DB counters and pre-warms the cache.
	fn setup_stored_keys<T: Config>(
		count: usize,
		value_byte: u8,
		suffix_of: impl Fn(u64) -> u64,
	) -> Result<(ContractInfo<T>, Vec<Vec<u8>>), BenchmarkError> {
		let instance = Contract::<T>::new(VmBinaryModule::dummy(), vec![])?;
		let info = instance.info()?;
		let child_trie_info = info.child_trie_info();
		let value = vec![value_byte; limits::STORAGE_BYTES as usize];
		let stored_keys = shared_prefix_keys(count, suffix_of);
		for key in &stored_keys {
			info.bench_write_raw(key, Some(value.clone()), false)
				.map_err(|_| "Failed to write to storage during setup.")?;
			frame_benchmarking::add_to_whitelist_child(
				child_trie_info.storage_key().to_vec(),
				key.clone(),
			);
		}
		Ok((info, stored_keys))
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn overlay_probe_full(
		n: Linear<0, { MAX_ACCESS_LIST_ENTRIES as u32 }>,
	) -> Result<(), BenchmarkError> {
		let value_byte = 42;
		// One stored key per probe; odd suffixes, so the even fill never overwrites them.
		let (info, stored_keys) =
			setup_stored_keys::<T>(MAX_ACCESS_LIST_ENTRIES, value_byte, |i| i * 2 + 1)?;
		let child_trie_info = info.child_trie_info();
		// The block's PoV budget bounds the overlay entries like the access list cap.
		let fill_keys = shared_prefix_keys(MAX_ACCESS_LIST_ENTRIES, |i| (i + 1) * 2);

		let mut result = None;
		#[block]
		{
			// The benchmark framework drains the overlay right before the block, so fill here.
			for key in &fill_keys {
				child::put_raw(&child_trie_info, key, &[0u8]);
			}
			for i in 0..n {
				let index = i as usize % stored_keys.len();
				result = child::get_raw(&child_trie_info, &stored_keys[index]);
			}
		}

		if n > 0 {
			let expected = vec![value_byte; limits::STORAGE_BYTES as usize];
			assert_eq!(result, Some(expected), "the stored value must be read back");
		}
		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn overlay_probe_empty(
		n: Linear<0, { MAX_ACCESS_LIST_ENTRIES as u32 }>,
	) -> Result<(), BenchmarkError> {
		let value_byte = 42;
		// Reads must cost the same as in `overlay_probe_full`, so their shared cost cancels.
		let (info, stored_keys) =
			setup_stored_keys::<T>(MAX_ACCESS_LIST_ENTRIES, value_byte, |i| i * 2 + 1)?;
		let child_trie_info = info.child_trie_info();

		let mut result = None;
		#[block]
		{
			for i in 0..n {
				let index = i as usize % stored_keys.len();
				result = child::get_raw(&child_trie_info, &stored_keys[index]);
			}
		}

		if n > 0 {
			let expected = vec![value_byte; limits::STORAGE_BYTES as usize];
			assert_eq!(result, Some(expected), "the stored value must be read back");
		}
		Ok(())
	}

	// n: new byte size
	// o: old byte size
	#[benchmark(skip_meta, pov_mode = Measured)]
	fn seal_set_storage(
		n: Linear<0, { limits::STORAGE_BYTES }>,
		o: Linear<0, { limits::STORAGE_BYTES }>,
	) -> Result<(), BenchmarkError> {
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;
		let value = vec![1u8; n as usize];

		build_runtime!(runtime, instance, memory: [ key.unhashed(), value.clone(), ]);
		let info = instance.info()?;

		info.write(&key, Some(vec![42u8; o as usize]), None, false)
			.map_err(|_| "Failed to write to storage during setup.")?;

		let result;
		#[block]
		{
			result = runtime.bench_set_storage(
				memory.as_mut_slice(),
				StorageFlags::empty().bits(),
				0,           // key_ptr
				max_key_len, // key_len
				max_key_len, // value_ptr
				n,           // value_len
			);
		}

		assert_ok!(result);
		assert_eq!(info.read(&key).unwrap(), value);
		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn seal_set_storage_hot(
		n: Linear<0, { limits::STORAGE_BYTES }>,
		o: Linear<0, { limits::STORAGE_BYTES }>,
	) -> Result<(), BenchmarkError> {
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;
		let value = vec![1u8; n as usize];

		build_runtime!(runtime, instance, memory: [ key.unhashed(), value.clone(), ]);
		let info = instance.info()?;

		info.write(&key, Some(vec![42u8; o as usize]), None, false)
			.map_err(|_| "Failed to write to storage during setup.")?;

		frame_benchmarking::add_to_whitelist_child(
			info.child_trie_info().storage_key().to_vec(),
			key.hash(),
		);

		// Add the key to access list so the op's touch is hot.
		let access = runtime.ext().slot_access(&key, StorageOp::Write);
		runtime.ext().warm(access);

		let result;
		#[block]
		{
			result = runtime.bench_set_storage(
				memory.as_mut_slice(),
				StorageFlags::empty().bits(),
				0,           // key_ptr
				max_key_len, // key_len
				max_key_len, // value_ptr
				n,           // value_len
			);
		}

		assert_ok!(result);
		assert_eq!(info.read(&key).unwrap(), value);
		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn clear_storage(n: Linear<0, { limits::STORAGE_BYTES }>) -> Result<(), BenchmarkError> {
		let key_byte = 0;
		let (mut call_setup, key, input_bytes) =
			setup_precompile_bench::<T>(StorageCall::Clear, key_byte, SlotAccess::Cold)?;
		let (mut ext, _) = call_setup.ext();
		ext.set_storage(&key, Some(vec![42u8; n as usize]), false)
			.map_err(|_| "Failed to write to storage during setup.")?;

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkStorage::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		assert_ok!(result);
		assert!(ext.get_storage(&key).is_none());

		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn clear_storage_hot(n: Linear<0, { limits::STORAGE_BYTES }>) -> Result<(), BenchmarkError> {
		let key_byte = 0;
		let (mut call_setup, key, input_bytes) =
			setup_precompile_bench::<T>(StorageCall::Clear, key_byte, SlotAccess::Hot)?;
		let (mut ext, _) = call_setup.ext();
		ext.set_storage(&key, Some(vec![42u8; n as usize]), false)
			.map_err(|_| "Failed to write to storage during setup.")?;

		ext.warm(ext.slot_access(&key, StorageOp::Write));

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkStorage::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		assert_ok!(result);
		assert!(ext.get_storage(&key).is_none());

		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn seal_get_storage(n: Linear<0, { limits::STORAGE_BYTES }>) -> Result<(), BenchmarkError> {
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;
		build_runtime!(runtime, instance, memory: [ key.unhashed(), n.to_le_bytes(), vec![0u8; n as _], ]);
		let info = instance.info()?;

		info.write(&key, Some(vec![42u8; n as usize]), None, false)
			.map_err(|_| "Failed to write to storage during setup.")?;

		let out_ptr = max_key_len + 4;
		let result;
		#[block]
		{
			result = runtime.bench_get_storage(
				memory.as_mut_slice(),
				StorageFlags::empty().bits(),
				0,           // key_ptr
				max_key_len, // key_len
				out_ptr,     // out_ptr
				max_key_len, // out_len_ptr
			);
		}

		assert_ok!(result);
		assert_eq!(&info.read(&key).unwrap(), &memory[out_ptr as usize..]);
		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn seal_get_storage_hot(n: Linear<0, { limits::STORAGE_BYTES }>) -> Result<(), BenchmarkError> {
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;
		build_runtime!(runtime, instance, memory: [ key.unhashed(), n.to_le_bytes(), vec![0u8; n as _], ]);
		let info = instance.info()?;

		info.write(&key, Some(vec![42u8; n as usize]), None, false)
			.map_err(|_| "Failed to write to storage during setup.")?;

		frame_benchmarking::add_to_whitelist_child(
			info.child_trie_info().storage_key().to_vec(),
			key.hash(),
		);

		let access = runtime.ext().slot_access(&key, StorageOp::Read);
		runtime.ext().warm(access);

		let out_ptr = max_key_len + 4;
		let result;
		#[block]
		{
			result = runtime.bench_get_storage(
				memory.as_mut_slice(),
				StorageFlags::empty().bits(),
				0,           // key_ptr
				max_key_len, // key_len
				out_ptr,     // out_ptr
				max_key_len, // out_len_ptr
			);
		}

		assert_ok!(result);
		assert_eq!(&info.read(&key).unwrap(), &memory[out_ptr as usize..]);
		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn contains_storage(n: Linear<0, { limits::STORAGE_BYTES }>) -> Result<(), BenchmarkError> {
		let key_byte = 0;
		let (mut call_setup, key, input_bytes) =
			setup_precompile_bench::<T>(StorageCall::Contains, key_byte, SlotAccess::Cold)?;
		let (mut ext, _) = call_setup.ext();
		ext.set_storage(&key, Some(vec![42u8; n as usize]), false)
			.map_err(|_| "Failed to write to storage during setup.")?;

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkStorage::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		assert_ok!(result);
		assert!(ext.get_storage(&key).is_some());

		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn contains_storage_hot(n: Linear<0, { limits::STORAGE_BYTES }>) -> Result<(), BenchmarkError> {
		let key_byte = 0;
		let (mut call_setup, key, input_bytes) =
			setup_precompile_bench::<T>(StorageCall::Contains, key_byte, SlotAccess::Hot)?;
		let (mut ext, _) = call_setup.ext();
		ext.set_storage(&key, Some(vec![42u8; n as usize]), false)
			.map_err(|_| "Failed to write to storage during setup.")?;

		ext.warm(ext.slot_access(&key, StorageOp::Read));

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkStorage::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		assert_ok!(result);
		assert!(ext.get_storage(&key).is_some());

		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn take_storage(n: Linear<0, { limits::STORAGE_BYTES }>) -> Result<(), BenchmarkError> {
		let key_byte = 3;
		let (mut call_setup, key, input_bytes) =
			setup_precompile_bench::<T>(StorageCall::Take, key_byte, SlotAccess::Cold)?;
		let (mut ext, _) = call_setup.ext();
		ext.set_storage(&key, Some(vec![42u8; n as usize]), false)
			.map_err(|_| "Failed to write to storage during setup.")?;

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkStorage::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		assert_ok!(result);
		assert!(ext.get_storage(&key).is_none());

		Ok(())
	}

	#[benchmark(skip_meta, pov_mode = Measured)]
	fn take_storage_hot(n: Linear<0, { limits::STORAGE_BYTES }>) -> Result<(), BenchmarkError> {
		let key_byte = 3;
		let (mut call_setup, key, input_bytes) =
			setup_precompile_bench::<T>(StorageCall::Take, key_byte, SlotAccess::Hot)?;
		let (mut ext, _) = call_setup.ext();
		ext.set_storage(&key, Some(vec![42u8; n as usize]), false)
			.map_err(|_| "Failed to write to storage during setup.")?;

		ext.warm(ext.slot_access(&key, StorageOp::Write));

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkStorage::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		assert_ok!(result);
		assert!(ext.get_storage(&key).is_none());

		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn access_list_touch_cold_empty() -> Result<(), BenchmarkError> {
		let mut al = AccessList::new();
		let entry = AccessEntry::with_index(0, KeyFamily::ContractStorageSlot);
		let outcome;
		#[block]
		{
			outcome = al.touch(entry, StorageOp::Read);
		}
		assert!(!outcome.is_hot());
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn access_list_touch_cold_address_empty() -> Result<(), BenchmarkError> {
		let mut al = AccessList::new();
		let entry = AccessEntry::with_index(0, KeyFamily::PalletStorageSlot);
		let outcome;
		#[block]
		{
			outcome = al.touch(entry, StorageOp::Read);
		}
		assert!(!outcome.is_hot());
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn access_list_touch_hot_single_element() -> Result<(), BenchmarkError> {
		let mut al = AccessList::with_entries(1, KeyFamily::ContractStorageSlot);
		let entry = al.first();
		let outcome;
		#[block]
		{
			outcome = al.touch(entry, StorageOp::Read);
		}
		assert!(outcome.is_hot(), "the fill seeded this entry");
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn access_list_touch_hot_address_single_element() -> Result<(), BenchmarkError> {
		let mut al = AccessList::with_entries(1, KeyFamily::PalletStorageSlot);
		let entry = al.first();
		let outcome;
		#[block]
		{
			outcome = al.touch(entry, StorageOp::Read);
		}
		assert!(outcome.is_hot(), "the fill seeded this entry");
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn access_list_touch_cold_full() -> Result<(), BenchmarkError> {
		let mut al =
			AccessList::with_entries(MAX_ACCESS_LIST_ENTRIES - 1, KeyFamily::ContractStorageSlot);
		let entry =
			AccessEntry::with_index(MAX_ACCESS_LIST_ENTRIES - 1, KeyFamily::ContractStorageSlot);
		let outcome;
		#[block]
		{
			outcome = al.touch(entry, StorageOp::Read);
		}
		assert!(!outcome.is_hot());
		assert_eq!(al.metrics().size, MAX_ACCESS_LIST_ENTRIES);
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn access_list_touch_hot_full() -> Result<(), BenchmarkError> {
		let mut al =
			AccessList::with_entries(MAX_ACCESS_LIST_ENTRIES, KeyFamily::ContractStorageSlot);
		let entry = al.last();
		let outcome;
		#[block]
		{
			outcome = al.touch(entry, StorageOp::Read);
		}
		assert!(outcome.is_hot(), "the fill seeded this entry");
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn access_list_touch_cold_address_full() -> Result<(), BenchmarkError> {
		let mut al =
			AccessList::with_entries(MAX_ACCESS_LIST_ENTRIES - 1, KeyFamily::PalletStorageSlot);
		let entry =
			AccessEntry::with_index(MAX_ACCESS_LIST_ENTRIES - 1, KeyFamily::PalletStorageSlot);
		let outcome;
		#[block]
		{
			outcome = al.touch(entry, StorageOp::Read);
		}
		assert!(!outcome.is_hot());
		assert_eq!(al.metrics().size, MAX_ACCESS_LIST_ENTRIES);
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn access_list_touch_hot_address_full() -> Result<(), BenchmarkError> {
		let mut al =
			AccessList::with_entries(MAX_ACCESS_LIST_ENTRIES, KeyFamily::PalletStorageSlot);
		let entry = al.last();
		let outcome;
		#[block]
		{
			outcome = al.touch(entry, StorageOp::Read);
		}
		assert!(outcome.is_hot(), "the fill seeded this entry");
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn access_list_touch_hot_upgrade() -> Result<(), BenchmarkError> {
		let mut al =
			AccessList::with_entries(MAX_ACCESS_LIST_ENTRIES, KeyFamily::ContractStorageSlot);
		let entry = al.last();
		let outcome;
		#[block]
		{
			outcome = al.touch(entry, StorageOp::Write);
		}
		assert!(outcome.is_hot(), "the fill seeded this entry");
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn access_list_touch_hot_address_upgrade() -> Result<(), BenchmarkError> {
		let mut al =
			AccessList::with_entries(MAX_ACCESS_LIST_ENTRIES, KeyFamily::PalletStorageSlot);
		let entry = al.last();
		let outcome;
		#[block]
		{
			outcome = al.touch(entry, StorageOp::Write);
		}
		assert!(outcome.is_hot(), "the fill seeded this entry");
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn access_list_rollback_amortization() -> Result<(), BenchmarkError> {
		let mut al =
			AccessList::with_entries(MAX_ACCESS_LIST_ENTRIES - 1, KeyFamily::ContractStorageSlot);
		al.enter_frame();
		let outcome = al.touch(
			AccessEntry::with_index(MAX_ACCESS_LIST_ENTRIES - 1, KeyFamily::ContractStorageSlot),
			StorageOp::Read,
		);
		assert!(!outcome.is_hot());
		#[block]
		{
			al.rollback_frame();
		}
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn access_list_rollback_address_amortization() -> Result<(), BenchmarkError> {
		let mut al =
			AccessList::with_entries(MAX_ACCESS_LIST_ENTRIES - 1, KeyFamily::PalletStorageSlot);
		al.enter_frame();
		let outcome = al.touch(
			AccessEntry::with_index(MAX_ACCESS_LIST_ENTRIES - 1, KeyFamily::PalletStorageSlot),
			StorageOp::Read,
		);
		assert!(!outcome.is_hot());
		#[block]
		{
			al.rollback_frame();
		}
		Ok(())
	}

	// We use both full and empty benchmarks here instead of benchmarking transient_storage
	// (BTreeMap) directly. This approach is necessary because benchmarking this BTreeMap is very
	// slow. Additionally, we use linear regression for our benchmarks, and the BTreeMap's log(n)
	// complexity can introduce approximation errors.
	#[benchmark(pov_mode = Ignored)]
	fn set_transient_storage_empty() -> Result<(), BenchmarkError> {
		let max_value_len = limits::STORAGE_BYTES;
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;
		let value = Some(vec![42u8; max_value_len as _]);
		let mut setup = CallSetup::<T>::default();
		let (mut ext, _) = setup.ext();
		let mut runtime = pvm::Runtime::<_, [u8]>::new(&mut ext, vec![]);
		runtime.ext().transient_storage().meter().current_mut().limit = u32::MAX;
		let result;
		#[block]
		{
			result = runtime.ext().set_transient_storage(&key, value, false);
		}

		assert_eq!(result, Ok(WriteOutcome::New));
		assert_eq!(runtime.ext().get_transient_storage(&key), Some(vec![42u8; max_value_len as _]));
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn set_transient_storage_full() -> Result<(), BenchmarkError> {
		let max_value_len = limits::STORAGE_BYTES;
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;
		let value = Some(vec![42u8; max_value_len as _]);
		let mut setup = CallSetup::<T>::default();
		setup.set_transient_storage_size(limits::TRANSIENT_STORAGE_BYTES);
		let (mut ext, _) = setup.ext();
		let mut runtime = pvm::Runtime::<_, [u8]>::new(&mut ext, vec![]);
		runtime.ext().transient_storage().meter().current_mut().limit = u32::MAX;
		let result;
		#[block]
		{
			result = runtime.ext().set_transient_storage(&key, value, false);
		}

		assert_eq!(result, Ok(WriteOutcome::New));
		assert_eq!(runtime.ext().get_transient_storage(&key), Some(vec![42u8; max_value_len as _]));
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn get_transient_storage_empty() -> Result<(), BenchmarkError> {
		let max_value_len = limits::STORAGE_BYTES;
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;

		let mut setup = CallSetup::<T>::default();
		let (mut ext, _) = setup.ext();
		let mut runtime = pvm::Runtime::<_, [u8]>::new(&mut ext, vec![]);
		runtime.ext().transient_storage().meter().current_mut().limit = u32::MAX;
		runtime
			.ext()
			.set_transient_storage(&key, Some(vec![42u8; max_value_len as _]), false)
			.map_err(|_| "Failed to write to transient storage during setup.")?;
		let result;
		#[block]
		{
			result = runtime.ext().get_transient_storage(&key);
		}

		assert_eq!(result, Some(vec![42u8; max_value_len as _]));
		Ok(())
	}

	#[benchmark(pov_mode = Ignored)]
	fn get_transient_storage_full() -> Result<(), BenchmarkError> {
		let max_value_len = limits::STORAGE_BYTES;
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;

		let mut setup = CallSetup::<T>::default();
		setup.set_transient_storage_size(limits::TRANSIENT_STORAGE_BYTES);
		let (mut ext, _) = setup.ext();
		let mut runtime = pvm::Runtime::<_, [u8]>::new(&mut ext, vec![]);
		runtime.ext().transient_storage().meter().current_mut().limit = u32::MAX;
		runtime
			.ext()
			.set_transient_storage(&key, Some(vec![42u8; max_value_len as _]), false)
			.map_err(|_| "Failed to write to transient storage during setup.")?;
		let result;
		#[block]
		{
			result = runtime.ext().get_transient_storage(&key);
		}

		assert_eq!(result, Some(vec![42u8; max_value_len as _]));
		Ok(())
	}

	// The weight of journal rollbacks should be taken into account when setting storage.
	#[benchmark(pov_mode = Ignored)]
	fn rollback_transient_storage() -> Result<(), BenchmarkError> {
		let max_value_len = limits::STORAGE_BYTES;
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;

		let mut setup = CallSetup::<T>::default();
		setup.set_transient_storage_size(limits::TRANSIENT_STORAGE_BYTES);
		let (mut ext, _) = setup.ext();
		let mut runtime = pvm::Runtime::<_, [u8]>::new(&mut ext, vec![]);
		runtime.ext().transient_storage().meter().current_mut().limit = u32::MAX;
		runtime.ext().transient_storage().start_transaction();
		runtime
			.ext()
			.set_transient_storage(&key, Some(vec![42u8; max_value_len as _]), false)
			.map_err(|_| "Failed to write to transient storage during setup.")?;
		#[block]
		{
			runtime.ext().transient_storage().rollback_transaction();
		}

		assert_eq!(runtime.ext().get_transient_storage(&key), None);
		Ok(())
	}

	// n: new byte size
	// o: old byte size
	#[benchmark(pov_mode = Measured)]
	fn seal_set_transient_storage(
		n: Linear<0, { limits::STORAGE_BYTES }>,
		o: Linear<0, { limits::STORAGE_BYTES }>,
	) -> Result<(), BenchmarkError> {
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;
		let value = vec![1u8; n as usize];
		build_runtime!(runtime, memory: [ key.unhashed(), value.clone(), ]);
		runtime.ext().transient_storage().meter().current_mut().limit = u32::MAX;
		runtime
			.ext()
			.set_transient_storage(&key, Some(vec![42u8; o as usize]), false)
			.map_err(|_| "Failed to write to transient storage during setup.")?;

		let result;
		#[block]
		{
			result = runtime.bench_set_storage(
				memory.as_mut_slice(),
				StorageFlags::TRANSIENT.bits(),
				0,           // key_ptr
				max_key_len, // key_len
				max_key_len, // value_ptr
				n,           // value_len
			);
		}

		assert_ok!(result);
		assert_eq!(runtime.ext().get_transient_storage(&key).unwrap(), value);
		Ok(())
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_clear_transient_storage(
		n: Linear<0, { limits::STORAGE_BYTES }>,
	) -> Result<(), BenchmarkError> {
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;
		let input_bytes = IStorage::IStorageCalls::clearStorage(IStorage::clearStorageCall {
			flags: StorageFlags::TRANSIENT.bits(),
			key: vec![0u8; max_key_len as usize].into(),
			isFixedKey: false,
		})
		.abi_encode();

		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();
		ext.set_transient_storage(&key, Some(vec![42u8; n as usize]), false)
			.map_err(|_| "Failed to write to transient storage during setup.")?;

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkStorage::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		assert_ok!(result);
		assert!(ext.get_transient_storage(&key).is_none());

		Ok(())
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_get_transient_storage(
		n: Linear<0, { limits::STORAGE_BYTES }>,
	) -> Result<(), BenchmarkError> {
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;
		build_runtime!(runtime, memory: [ key.unhashed(), n.to_le_bytes(), vec![0u8; n as _], ]);
		runtime.ext().transient_storage().meter().current_mut().limit = u32::MAX;
		runtime
			.ext()
			.set_transient_storage(&key, Some(vec![42u8; n as usize]), false)
			.map_err(|_| "Failed to write to transient storage during setup.")?;

		let out_ptr = max_key_len + 4;
		let result;
		#[block]
		{
			result = runtime.bench_get_storage(
				memory.as_mut_slice(),
				StorageFlags::TRANSIENT.bits(),
				0,           // key_ptr
				max_key_len, // key_len
				out_ptr,     // out_ptr
				max_key_len, // out_len_ptr
			);
		}

		assert_ok!(result);
		assert_eq!(
			&runtime.ext().get_transient_storage(&key).unwrap(),
			&memory[out_ptr as usize..]
		);
		Ok(())
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_contains_transient_storage(
		n: Linear<0, { limits::STORAGE_BYTES }>,
	) -> Result<(), BenchmarkError> {
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;

		let input_bytes = IStorage::IStorageCalls::containsStorage(IStorage::containsStorageCall {
			flags: StorageFlags::TRANSIENT.bits(),
			key: vec![0u8; max_key_len as usize].into(),
			isFixedKey: false,
		})
		.abi_encode();

		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();
		ext.set_transient_storage(&key, Some(vec![42u8; n as usize]), false)
			.map_err(|_| "Failed to write to transient storage during setup.")?;

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkStorage::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		assert!(result.is_ok());
		assert!(ext.get_transient_storage(&key).is_some());

		Ok(())
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_take_transient_storage(
		n: Linear<0, { limits::STORAGE_BYTES }>,
	) -> Result<(), BenchmarkError> {
		let n = limits::STORAGE_BYTES;
		let value = vec![42u8; n as usize];
		let max_key_len = limits::STORAGE_KEY_BYTES;
		let key = Key::try_from_var(vec![0u8; max_key_len as usize])
			.map_err(|_| "Key has wrong length")?;

		let input_bytes = IStorage::IStorageCalls::takeStorage(IStorage::takeStorageCall {
			flags: StorageFlags::TRANSIENT.bits(),
			key: vec![0u8; max_key_len as usize].into(),
			isFixedKey: false,
		})
		.abi_encode();

		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();
		ext.set_transient_storage(&key, Some(value), false)
			.map_err(|_| "Failed to write to transient storage during setup.")?;

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkStorage::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		assert!(result.is_ok());
		assert!(ext.get_transient_storage(&key).is_none());

		Ok(())
	}

	// Sets up a call that sends `$value` plus `$dust` and clones an input of `$input_len` bytes.
	// The callee's account is funded up front if `$callee_exists`; otherwise the transfer creates
	// it. Defines `$do_call` to make the call and `$assert_transferred` to check that the value
	// arrived.
	macro_rules! call_setup {
		(
			$do_call:ident, $assert_transferred:ident,
			value: $value:expr, dust: $dust:expr, input_len: $input_len:expr,
			callee_exists: $callee_exists:expr
		) => {
			// An EIP-7702 delegated callee is the worst case for the account resolution.
			let target = Contract::<T>::with_index(1, VmBinaryModule::dummy(), vec![])?;
			let callee_addr = H160([0x42; 20]);
			let callee = delegated_eoa::<T>(callee_addr, target.address)?;
			// The code read is priced by `code_load`.
			whitelist_access::<T>(CodeLoadItems::new(target.info()?.code_hash));
			if $callee_exists {
				T::Currency::set_balance(&callee, Pallet::<T>::min_balance());
			}
			assert_eq!(System::<T>::account_exists(&callee), $callee_exists);
			if $dust != 0 {
				set_dust_so_transfer_mints::<T>(&callee_addr, $dust);
			}
			let callee_balance_before = Pallet::<T>::evm_balance(&callee_addr);

			let callee_bytes = callee.encode();
			let callee_len = callee_bytes.len() as u32;

			let value: BalanceOf<T> = $value.into();
			let evm_value = Pallet::<T>::convert_native_to_evm(
				BalanceWithDust::new_unchecked::<T>(value, $dust),
			);
			let value_bytes = evm_value.encode();

			let deposit = default_deposit_limit::<T>();
			let deposit_bytes = Into::<U256>::into(deposit).encode();
			let deposit_len = deposit_bytes.len() as u32;

			let mut setup = CallSetup::<T>::default();
			setup.set_origin(ExecOrigin::from_account_id(setup.contract().account_id.clone()));
			setup.set_balance(caller_funding::<T>());
			let caller_account = setup.contract().account_id.clone();
			let caller_addr = setup.contract().address;
			let caller_balance_before = Pallet::<T>::evm_balance(&caller_addr);
			let callee_ed_paid = if $callee_exists {
				U256::zero()
			} else {
				Pallet::<T>::convert_native_to_evm(Pallet::<T>::min_balance())
			};

			let (mut ext, _) = setup.ext();
			// `CLONE_INPUT` clones the runtime's own input, so the input goes here.
			let mut runtime = pvm::Runtime::<_, [u8]>::new(&mut ext, vec![42; $input_len as usize]);
			let mut memory = memory!(callee_bytes, deposit_bytes, value_bytes,);

			let mut $do_call = || {
				runtime.bench_call(
					memory.as_mut_slice(),
					pack_hi_lo(CallFlags::CLONE_INPUT.bits(), 0), // flags + callee
					u64::MAX,                                     // ref_time_limit
					u64::MAX,                                     // proof_size_limit
					pack_hi_lo(callee_len, callee_len + deposit_len), // deposit_ptr + value_pr
					pack_hi_lo(0, 0),                             // input len + data ptr
					pack_hi_lo(0, SENTINEL),                      // output len + data ptr
				)
			};

			let $assert_transferred = || {
				assert!(System::<T>::account_exists(&callee), "{callee_addr:?} should exist");
				assert_eq!(
					Pallet::<T>::evm_balance(&callee_addr),
					callee_balance_before + evm_value,
					"{callee_addr:?} balance should grow by {evm_value:?}"
				);
				assert_eq!(AccountInfoOf::<T>::get(&callee_addr).map(|info| info.dust), Some(0));
				assert_eq!(
					Pallet::<T>::evm_balance(&caller_addr),
					caller_balance_before - evm_value - callee_ed_paid,
					"{caller_addr:?} should pay only the value and the callee's ED"
				);
			};
			assert_account_not_whitelisted::<T>(&caller_account);
		};
	}

	// i: size of the input the call clones
	#[benchmark(pov_mode = Measured)]
	fn seal_call(i: Linear<0, { limits::CALLDATA_BYTES }>) -> Result<(), BenchmarkError> {
		call_setup!(
			do_call,
			assert_transferred,
			value: 0u32,
			dust: 0u32,
			input_len: i,
			callee_exists: true
		);

		// Inside an ethereum transaction, the worst case: the callee's successful exit also checks
		// the open receipt, see `block_storage::ensure_receipt_within_limit`.
		let result;
		#[block]
		{
			result = block_storage::bench_with_ethereum_context(|| do_call());
		}

		assert_eq!(result.unwrap(), ReturnErrorCode::Success);
		assert_transferred();
		Ok(())
	}

	// d: with or without dust value to transfer
	#[benchmark(pov_mode = Measured)]
	fn seal_call_transfer(d: Linear<0, 1>) -> Result<(), BenchmarkError> {
		call_setup!(
			do_call,
			assert_transferred,
			value: 1_000_000u32,
			dust: 100u32 * d,
			input_len: 0u32,
			callee_exists: false
		);

		// Inside an ethereum transaction, the worst case: the callee's successful exit also checks
		// the open receipt, see `block_storage::ensure_receipt_within_limit`.
		let result;
		#[block]
		{
			result = block_storage::bench_with_ethereum_context(|| do_call());
		}

		assert_eq!(result.unwrap(), ReturnErrorCode::Success);
		assert_transferred();
		Ok(())
	}

	// d: with or without dust value to transfer
	#[benchmark(pov_mode = Measured)]
	fn seal_call_transfer_to_existing(d: Linear<0, 1>) -> Result<(), BenchmarkError> {
		call_setup!(
			do_call,
			assert_transferred,
			value: 1_000_000u32,
			dust: 100u32 * d,
			input_len: 0u32,
			callee_exists: true
		);

		// Inside an ethereum transaction, the worst case: the callee's successful exit also checks
		// the open receipt, see `block_storage::ensure_receipt_within_limit`.
		let result;
		#[block]
		{
			result = block_storage::bench_with_ethereum_context(|| do_call());
		}

		assert_eq!(result.unwrap(), ReturnErrorCode::Success);
		assert_transferred();
		Ok(())
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_call_hot() -> Result<(), BenchmarkError> {
		hot_call_setup!(do_call, VmBinaryModule::dummy());

		// Inside an ethereum transaction, the worst case: the callee's successful exit also checks
		// the open receipt, see `block_storage::ensure_receipt_within_limit`.
		let result;
		#[block]
		{
			result = block_storage::bench_with_ethereum_context(|| do_call());
		}

		assert_eq!(result.unwrap(), ReturnErrorCode::Success);
		Ok(())
	}

	// d: with or without dust value to transfer
	#[benchmark(pov_mode = Measured)]
	fn seal_call_transfer_hot(d: Linear<0, 1>) -> Result<(), BenchmarkError> {
		hot_call_setup!(do_call, assert_transferred, VmBinaryModule::dummy(), 1, d);

		// Inside an ethereum transaction, the worst case: the callee's successful exit also checks
		// the open receipt, see `block_storage::ensure_receipt_within_limit`.
		let result;
		#[block]
		{
			result = block_storage::bench_with_ethereum_context(|| do_call());
		}

		assert_eq!(result.unwrap(), ReturnErrorCode::Success);
		assert_transferred();
		Ok(())
	}

	// d: 1 if the associated pre-compile has a contract info that needs to be loaded
	// i: size of the input data
	#[benchmark(pov_mode = Measured)]
	fn seal_call_precompile(d: Linear<0, 1>, i: Linear<0, { limits::CALLDATA_BYTES - 100 }>) {
		use alloy_core::sol_types::SolCall;
		use precompiles::{BenchmarkNoInfo, BenchmarkWithInfo, BuiltinPrecompile, IBenchmarking};

		let callee_bytes = if d == 1 {
			BenchmarkWithInfo::<T>::MATCHER.base_address().to_vec()
		} else {
			BenchmarkNoInfo::<T>::MATCHER.base_address().to_vec()
		};
		let callee_len = callee_bytes.len() as u32;

		let deposit: BalanceOf<T> = (u32::MAX - 100).into();
		let deposit_bytes = Into::<U256>::into(deposit).encode();
		let deposit_len = deposit_bytes.len() as u32;

		let value: BalanceOf<T> = Zero::zero();
		let value_bytes = Into::<U256>::into(value).encode();
		let value_len = value_bytes.len() as u32;

		let elements = i / 32;
		let word = |value: u32| U256::from(value).to_big_endian();
		let input_bytes = [
			&IBenchmarking::benchCall::SELECTOR[..],
			&word(32),
			&word(elements),
			&word(elements * 32).repeat(elements as usize),
			&word(1),
			&[42_u8],
		]
		.concat();
		let input_len = input_bytes.len() as u32;

		let mut setup = CallSetup::<T>::default();
		setup.set_storage_deposit_limit(deposit);

		let (mut ext, _) = setup.ext();
		let mut runtime = pvm::Runtime::<_, [u8]>::new(&mut ext, vec![]);
		let mut memory = memory!(callee_bytes, deposit_bytes, value_bytes, input_bytes,);

		let mut do_benchmark = || {
			runtime.bench_call(
				memory.as_mut_slice(),
				pack_hi_lo(0, 0), // flags + callee
				u64::MAX,         // ref_time_limit
				u64::MAX,         // proof_size_limit
				pack_hi_lo(callee_len, callee_len + deposit_len), /* deposit_ptr +
				                   * value_pr */
				pack_hi_lo(input_len, callee_len + deposit_len + value_len), /* input len +
				                                                              * input ptr */
				pack_hi_lo(0, SENTINEL), // output len + output ptr
			)
		};

		// first call of the pre-compile will create its contract info and account
		// so we make sure to create it
		assert_eq!(do_benchmark().unwrap(), ReturnErrorCode::Success);

		// Inside an ethereum transaction, the worst case: the pre-compile's successful exit also
		// checks the open receipt, see `block_storage::ensure_receipt_within_limit`.
		let result;
		#[block]
		{
			result = block_storage::bench_with_ethereum_context(|| do_benchmark());
		}

		assert_eq!(result.unwrap(), ReturnErrorCode::Success);
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_delegate_call() -> Result<(), BenchmarkError> {
		// Delegated code source: worst case for the callee resolution in `new_frame`.
		let target = Contract::<T>::with_index(1, VmBinaryModule::dummy(), vec![])?;
		let address = delegated_eoa::<T>(H160([0x43; 20]), target.address)?;

		// The code read is priced by `code_load`.
		whitelist_access::<T>(CodeLoadItems::new(target.info()?.code_hash));

		let address_bytes = address.encode();
		let address_len = address_bytes.len() as u32;

		let deposit: BalanceOf<T> = (u32::MAX - 100).into();
		let deposit_bytes = Into::<U256>::into(deposit).encode();

		let mut setup = CallSetup::<T>::default();
		setup.set_storage_deposit_limit(deposit);
		setup.set_origin(ExecOrigin::from_account_id(setup.contract().account_id.clone()));

		let (mut ext, _) = setup.ext();
		let mut runtime = pvm::Runtime::<_, [u8]>::new(&mut ext, vec![]);
		let mut memory = memory!(address_bytes, deposit_bytes,);

		// Inside an ethereum transaction, the worst case: the callee's successful exit also checks
		// the open receipt, see `block_storage::ensure_receipt_within_limit`.
		let result;
		#[block]
		{
			result = block_storage::bench_with_ethereum_context(|| {
				runtime.bench_delegate_call(
					memory.as_mut_slice(),
					pack_hi_lo(0, 0),        // flags + address ptr
					u64::MAX,                // ref_time_limit
					u64::MAX,                // proof_size_limit
					address_len,             // deposit_ptr
					pack_hi_lo(0, 0),        // input len + data ptr
					pack_hi_lo(0, SENTINEL), // output len + ptr
				)
			});
		}

		assert_eq!(result.unwrap(), ReturnErrorCode::Success);
		Ok(())
	}

	#[benchmark(pov_mode = Measured)]
	fn seal_delegate_call_hot() -> Result<(), BenchmarkError> {
		hot_call_setup!(delegate do_call, VmBinaryModule::dummy());

		// Inside an ethereum transaction, the worst case: the callee's successful exit also checks
		// the open receipt, see `block_storage::ensure_receipt_within_limit`.
		let result;
		#[block]
		{
			result = block_storage::bench_with_ethereum_context(|| do_call());
		}

		assert_eq!(result.unwrap(), ReturnErrorCode::Success);
		Ok(())
	}

	// Sets up an instantiate that sends `$value` plus `$dust` with an input of `$input_len` bytes.
	// Defines `$do_instantiate` to run it and `$assert_instantiated` to check that the value
	// arrived.
	macro_rules! seal_instantiate_setup {
		(
			$do_instantiate:ident, $assert_instantiated:ident,
			value: $value:expr, dust: $dust:expr, input_len: $input_len:expr
		) => {
			let code = VmBinaryModule::dummy();
			let hash =
				Contract::<T>::with_index(1, VmBinaryModule::dummy(), vec![])?.info()?.code_hash;
			// The code load prices these reads.
			whitelist_access::<T>(CodeLoadItems::new(hash));
			let hash_bytes = hash.encode();

			let value: BalanceOf<T> = $value.into();
			let evm_value = Pallet::<T>::convert_native_to_evm(
				BalanceWithDust::new_unchecked::<T>(value, $dust),
			);
			let value_bytes = evm_value.encode();
			let value_len = value_bytes.len() as u32;

			let deposit: BalanceOf<T> = BalanceOf::<T>::max_value();
			let deposit_bytes = Into::<U256>::into(deposit).encode();
			let deposit_len = deposit_bytes.len() as u32;

			let mut setup = CallSetup::<T>::default();
			setup.set_origin(ExecOrigin::from_account_id(setup.contract().account_id.clone()));
			setup.set_balance(caller_funding::<T>());

			let account_id = &setup.contract().account_id.clone();
			let (mut ext, _) = setup.ext();
			let mut runtime = pvm::Runtime::<_, [u8]>::new(&mut ext, vec![]);

			let input = vec![42u8; $input_len as usize];
			let input_len = hash_bytes.len() as u32 + input.len() as u32;
			let salt = [42u8; 32];
			let deployer = T::AddressMapper::to_address(&account_id);
			let deployer_balance_before = Pallet::<T>::evm_balance(&deployer);
			let new_contract_addr = crate::address::create2(&deployer, &code.code, &input, &salt);
			let mut memory = memory!(hash_bytes, input, deposit_bytes, value_bytes, salt,);
			let deposit_ptr = input_len;
			let value_ptr = deposit_ptr + deposit_len;
			let salt_ptr = value_ptr + value_len;

			assert!(AccountInfoOf::<T>::get(&new_contract_addr).is_none());
			// The `instantiate` syscall marks these entries hot, so this bench must measure them.
			assert_access_items_not_whitelisted::<T>(
				InstantiateItems { address: new_contract_addr, deployer },
				&[],
			);
			if $dust != 0 {
				set_dust_so_transfer_mints::<T>(&new_contract_addr, $dust);
			}
			let new_contract_balance_before = Pallet::<T>::evm_balance(&new_contract_addr);

			let mut $do_instantiate = || {
				// Charges for the `OriginalAccount` entry the instantiate warms but never reads.
				let _ = T::AddressMapper::to_account_id(&new_contract_addr);
				runtime.bench_instantiate(
					memory.as_mut_slice(),
					u64::MAX,                           // ref_time_limit
					u64::MAX,                           // proof_size_limit
					pack_hi_lo(deposit_ptr, value_ptr), // deposit_ptr + value_ptr
					pack_hi_lo(input_len, 0),           // input_data_len + input_data
					pack_hi_lo(0, SENTINEL),            // output_len_ptr + output_ptr
					pack_hi_lo(SENTINEL, salt_ptr),     // address_ptr + salt_ptr
				)
			};
			let $assert_instantiated = || {
				assert!(AccountInfo::<T>::load_contract(&new_contract_addr).is_some());
				assert_eq!(
					Pallet::<T>::evm_balance(&new_contract_addr),
					new_contract_balance_before + evm_value,
					"{new_contract_addr:?} balance should grow by {evm_value:?}"
				);
				assert_eq!(
					AccountInfoOf::<T>::get(&new_contract_addr).map(|info| info.dust),
					Some(0)
				);
				let ed = if evm_value.is_zero() {
					U256::zero()
				} else {
					Pallet::<T>::convert_native_to_evm(Pallet::<T>::min_balance())
				};
				assert_eq!(
					Pallet::<T>::evm_balance(&deployer),
					deployer_balance_before - evm_value - ed,
					"{deployer:?} is the origin and should pay only the value and, with a value, \
					 the existential deposit of the new contract account"
				);
			};
		};
	}

	// i: size of the input data
	#[benchmark(pov_mode = Measured)]
	fn seal_instantiate(i: Linear<0, { limits::CALLDATA_BYTES }>) -> Result<(), BenchmarkError> {
		seal_instantiate_setup!(
			do_instantiate,
			assert_instantiated,
			value: 0u32,
			dust: 0u32,
			input_len: i
		);

		// Inside an ethereum transaction, the worst case: the constructor's successful exit also
		// checks the open receipt, see `block_storage::ensure_receipt_within_limit`.
		let result;
		#[block]
		{
			result = block_storage::bench_with_ethereum_context(|| do_instantiate());
		}

		assert_eq!(result.unwrap(), ReturnErrorCode::Success);
		assert_instantiated();
		Ok(())
	}

	// d: with or without dust value to transfer
	#[benchmark(pov_mode = Measured)]
	fn seal_instantiate_transfer(d: Linear<0, 1>) -> Result<(), BenchmarkError> {
		seal_instantiate_setup!(
			do_instantiate,
			assert_instantiated,
			value: 1_000_000u32,
			dust: 100u32 * d,
			input_len: 0u32
		);

		// Inside an ethereum transaction, the worst case: the constructor's successful exit also
		// checks the open receipt, see `block_storage::ensure_receipt_within_limit`.
		let result;
		#[block]
		{
			result = block_storage::bench_with_ethereum_context(|| do_instantiate());
		}

		assert_eq!(result.unwrap(), ReturnErrorCode::Success);
		assert_instantiated();
		Ok(())
	}

	// Sets up an instantiate that sends `$value` plus `$dust` with `$init_code_len` bytes of code.
	// Defines `$do_instantiate` to run it and `$assert_instantiated` to check that the value
	// arrived.
	macro_rules! evm_instantiate_setup {
		(
			$do_instantiate:ident, $assert_instantiated:ident,
			value: $value:expr, dust: $dust:expr, init_code_len: $init_code_len:expr
		) => {
			use crate::vm::evm::instructions::BENCH_INIT_CODE;
			let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_init_code_for_runtime_size(0));
			setup.set_origin(ExecOrigin::from_account_id(setup.contract().account_id.clone()));
			setup.set_balance(caller_funding::<T>());
			let deployer = setup.contract().address;
			let deployer_balance_before = Pallet::<T>::evm_balance(&deployer);

			let (mut ext, _) = setup.ext();
			let mut interpreter =
				Interpreter::new(Default::default(), Default::default(), &mut ext);

			let value: BalanceOf<T> = $value.into();
			let evm_value = Pallet::<T>::convert_native_to_evm(
				BalanceWithDust::new_unchecked::<T>(value, $dust),
			);

			let init_code = vec![BENCH_INIT_CODE; $init_code_len as usize];
			interpreter
				.memory
				.resize(0, init_code.len(), interpreter.ext)
				.continue_value()
				.expect("the init code fits the memory limit and the setup weight budget; qed");
			let salt = U256::from(42u64);
			interpreter.memory.set_data(0, 0, init_code.len(), &init_code);
			let new_contract_addr =
				crate::address::create2(&deployer, &init_code, &[], &salt.to_big_endian());
			if $dust != 0 {
				set_dust_so_transfer_mints::<T>(&new_contract_addr, $dust);
			}
			let new_contract_balance_before = Pallet::<T>::evm_balance(&new_contract_addr);

			// Setup stack for create instruction [value, offset, size, salt]
			let _ = interpreter.stack.push(salt);
			let _ = interpreter.stack.push(U256::from(init_code.len()));
			let _ = interpreter.stack.push(U256::zero());
			let _ = interpreter.stack.push(evm_value);
			// The `CREATE2` opcode marks these entries hot, so this bench must measure them.
			assert_access_items_not_whitelisted::<T>(
				InstantiateItems { address: new_contract_addr, deployer },
				&[],
			);

			let mut $do_instantiate = || {
				// Charges for the `OriginalAccount` entry the instantiate warms but never reads.
				let _ = T::AddressMapper::to_account_id(&new_contract_addr);
				instructions::contract::create::<true, _>(&mut interpreter)
			};
			let $assert_instantiated = || {
				let new_contract = AccountInfo::<T>::load_contract(&new_contract_addr)
					.expect("the create should deploy a contract");
				// The stored code starts warm, so only this bench pays for its entries.
				assert_access_items_not_whitelisted::<T>(
					CodeLoadItems::new(new_contract.code_hash),
					&[],
				);
				assert_eq!(Pallet::<T>::code(&new_contract_addr).len(), MAX_CODE_SIZE);
				assert_eq!(
					Pallet::<T>::evm_balance(&new_contract_addr),
					new_contract_balance_before + evm_value,
					"{new_contract_addr:?} balance should grow by {evm_value:?}"
				);
				assert_eq!(
					AccountInfoOf::<T>::get(&new_contract_addr).map(|info| info.dust),
					Some(0)
				);
				let code_deposit = Pallet::<T>::convert_native_to_evm(
					CodeInfoOf::<T>::get(new_contract.code_hash)
						.expect("the create should store its runtime code")
						.deposit(),
				);
				let ed = if evm_value.is_zero() {
					U256::zero()
				} else {
					Pallet::<T>::convert_native_to_evm(Pallet::<T>::min_balance())
				};
				assert_eq!(
					Pallet::<T>::evm_balance(&deployer),
					deployer_balance_before - evm_value - code_deposit - ed,
					"{deployer:?} is the origin and should pay only the value, the code deposit \
					 and, with a value, the existential deposit of the new contract account"
				);
			};
		};
	}

	// i: size of the init code
	#[benchmark(pov_mode = Measured)]
	fn evm_instantiate(
		i: Linear<{ BENCH_MIN_EVM_INIT_CODE_LEN }, { MAX_INITCODE_SIZE as u32 }>,
	) -> Result<(), BenchmarkError> {
		evm_instantiate_setup!(
			do_instantiate,
			assert_instantiated,
			value: 0u32,
			dust: 0u32,
			init_code_len: i
		);

		// Inside an ethereum transaction, the worst case: the constructor's successful exit also
		// checks the open receipt, see `block_storage::ensure_receipt_within_limit`.
		let result;
		#[block]
		{
			result = block_storage::bench_with_ethereum_context(|| do_instantiate());
		}

		assert!(result.is_continue());
		assert_instantiated();
		Ok(())
	}

	// d: with or without dust value to transfer
	#[benchmark(pov_mode = Measured)]
	fn evm_instantiate_transfer(d: Linear<0, 1>) -> Result<(), BenchmarkError> {
		evm_instantiate_setup!(
			do_instantiate,
			assert_instantiated,
			value: 1_000_000u32,
			dust: 100u32 * d,
			init_code_len: BENCH_MIN_EVM_INIT_CODE_LEN
		);

		// Inside an ethereum transaction, the worst case: the constructor's successful exit also
		// checks the open receipt, see `block_storage::ensure_receipt_within_limit`.
		let result;
		#[block]
		{
			result = block_storage::bench_with_ethereum_context(|| do_instantiate());
		}

		assert!(result.is_continue());
		assert_instantiated();
		Ok(())
	}

	// `n`: Input to hash in bytes
	#[benchmark(pov_mode = Measured)]
	fn sha2_256(n: Linear<0, { limits::code::BLOB_BYTES }>) {
		let input = vec![0u8; n as usize];
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160::from_low_u64_be(2).as_fixed_bytes(),
				input.clone(),
			);
		}
		assert_eq!(sp_io::hashing::sha2_256(&input).to_vec(), result.unwrap().data);
	}

	#[benchmark(pov_mode = Measured)]
	fn identity(n: Linear<0, { limits::code::BLOB_BYTES }>) {
		let input = vec![0u8; n as usize];
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160::from_low_u64_be(4).as_fixed_bytes(),
				input.clone(),
			);
		}
		assert_eq!(input, result.unwrap().data);
	}

	// `n`: Input to hash in bytes
	#[benchmark(pov_mode = Measured)]
	fn ripemd_160(n: Linear<0, { limits::code::BLOB_BYTES }>) {
		use ripemd::Digest;
		let input = vec![0u8; n as usize];
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160::from_low_u64_be(3).as_fixed_bytes(),
				input.clone(),
			);
		}
		let mut expected = [0u8; 32];
		expected[12..32].copy_from_slice(&ripemd::Ripemd160::digest(input));

		assert_eq!(expected.to_vec(), result.unwrap().data);
	}

	// `n`: Input to hash in bytes
	#[benchmark(pov_mode = Measured)]
	fn seal_hash_keccak_256(n: Linear<0, { limits::code::BLOB_BYTES }>) {
		build_runtime!(runtime, memory: [[0u8; 32], vec![0u8; n as usize], ]);

		let result;
		#[block]
		{
			result = runtime.bench_hash_keccak_256(memory.as_mut_slice(), 32, n, 0);
		}
		assert_eq!(sp_io::hashing::keccak_256(&memory[32..]), &memory[0..32]);
		assert_ok!(result);
	}

	// `n`: Input to hash in bytes
	#[benchmark(pov_mode = Measured)]
	fn hash_blake2_256(n: Linear<0, { limits::code::BLOB_BYTES }>) {
		let input = vec![0u8; n as usize];
		let input_bytes = ISystem::ISystemCalls::hashBlake256(ISystem::hashBlake256Call {
			input: input.clone().into(),
		})
		.abi_encode();

		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkSystem::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		let truth: [u8; 32] = sp_io::hashing::blake2_256(&input);
		let truth = FixedBytes::<32>::abi_encode(&truth);
		let truth = FixedBytes::<32>::abi_decode(&truth[..]).expect("decoding failed");

		let raw_data = result.unwrap().data;
		let ret_hash = FixedBytes::<32>::abi_decode(&raw_data[..]).expect("decoding failed");
		assert_eq!(truth, ret_hash);
	}

	// `n`: Input to hash in bytes
	#[benchmark(pov_mode = Measured)]
	fn hash_blake2_128(n: Linear<0, { limits::code::BLOB_BYTES }>) {
		let input = vec![0u8; n as usize];
		let input_bytes = ISystem::ISystemCalls::hashBlake128(ISystem::hashBlake128Call {
			input: input.clone().into(),
		})
		.abi_encode();

		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160(BenchmarkSystem::<T>::MATCHER.base_address()).as_fixed_bytes(),
				input_bytes,
			);
		}
		let truth: [u8; 16] = sp_io::hashing::blake2_128(&input);
		let truth = FixedBytes::<16>::abi_encode(&truth);
		let truth = FixedBytes::<16>::abi_decode(&truth[..]).expect("decoding failed");

		let raw_data = result.unwrap().data;
		let ret_hash = FixedBytes::<16>::abi_decode(&raw_data[..]).expect("decoding failed");
		assert_eq!(truth, ret_hash);
	}

	// `n`: Message input length to verify in bytes.
	// need some buffer so the code size does not exceed the max code size.
	#[benchmark(pov_mode = Measured)]
	fn seal_sr25519_verify(n: Linear<0, { limits::code::BLOB_BYTES - 255 }>) {
		let message = (0..n).zip((32u8..127u8).cycle()).map(|(_, c)| c).collect::<Vec<_>>();
		let message_len = message.len() as u32;

		let key_type = sp_core::crypto::KeyTypeId(*b"code");
		let pub_key = sp_io::crypto::sr25519_generate(key_type, None);
		let sig =
			sp_io::crypto::sr25519_sign(key_type, &pub_key, &message).expect("Generates signature");
		let sig = AsRef::<[u8; 64]>::as_ref(&sig).to_vec();
		let sig_len = sig.len() as u32;

		build_runtime!(runtime, memory: [sig, pub_key.to_vec(), message, ]);

		let result;
		#[block]
		{
			result = runtime.bench_sr25519_verify(
				memory.as_mut_slice(),
				0,                              // signature_ptr
				sig_len,                        // pub_key_ptr
				message_len,                    // message_len
				sig_len + pub_key.len() as u32, // message_ptr
			);
		}

		assert_eq!(result.unwrap(), ReturnErrorCode::Success);
	}

	#[benchmark(pov_mode = Measured)]
	fn ecdsa_recover() {
		use hex_literal::hex;
		let input = hex!("18c547e4f7b0f325ad1e56f57e26c745b09a3e503d86e00e5255ff7f715d3d1c000000000000000000000000000000000000000000000000000000000000001c73b1693892219d736caba55bdb67216e485557ea6b6af75f37096c9aa6a5a75feeb940b1d03b21e36b0e47e79769f095fe2ab855bd91e3a38756b7d75a9c4549").to_vec();
		let expected = hex!("000000000000000000000000a94f5374fce5edbc8e2a8697c15331677e6ebf0b");
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;

		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(1).as_fixed_bytes(), input);
		}

		assert_eq!(result.unwrap().data, expected);
	}

	#[benchmark(pov_mode = Measured)]
	fn p256_verify() {
		use hex_literal::hex;
		let input = hex!("4cee90eb86eaa050036147a12d49004b6b9c72bd725d39d4785011fe190f0b4da73bd4903f0ce3b639bbbf6e8e80d16931ff4bcf5993d58468e8fb19086e8cac36dbcd03009df8c59286b162af3bd7fcc0450c9aa81be5d10d312af6c66b1d604aebd3099c618202fcfe16ae7770b0c49ab5eadf74b754204a3bb6060e44eff37618b065f9832de4ca6ca971a7a1adc826d0f7c00181a5fb2ddf79ae00b4e10e").to_vec();
		let expected = U256::one().to_big_endian();
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;

		#[block]
		{
			result = run_builtin_precompile(
				&mut ext,
				H160::from_low_u64_be(0x100).as_fixed_bytes(),
				input,
			);
		}

		assert_eq!(result.unwrap().data, expected);
	}

	#[benchmark(pov_mode = Measured)]
	fn bn128_add() {
		use hex_literal::hex;
		let input = hex!("089142debb13c461f61523586a60732d8b69c5b38a3380a74da7b2961d867dbf2d5fc7bbc013c16d7945f190b232eacc25da675c0eb093fe6b9f1b4b4e107b3625f8c89ea3437f44f8fc8b6bfbb6312074dc6f983809a5e809ff4e1d076dd5850b38c7ced6e4daef9c4347f370d6d8b58f4b1d8dc61a3c59d651a0644a2a27cf").to_vec();
		let expected = hex!(
			"0a6678fd675aa4d8f0d03a1feb921a27f38ebdcb860cc083653519655acd6d79172fd5b3b2bfdd44e43bcec3eace9347608f9f0a16f1e184cb3f52e6f259cbeb"
		);
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(6).as_fixed_bytes(), input);
		}

		assert_eq!(result.unwrap().data, expected);
	}

	#[benchmark(pov_mode = Measured)]
	fn bn128_mul() {
		use hex_literal::hex;
		let input = hex!("089142debb13c461f61523586a60732d8b69c5b38a3380a74da7b2961d867dbf2d5fc7bbc013c16d7945f190b232eacc25da675c0eb093fe6b9f1b4b4e107b36ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff").to_vec();
		let expected = hex!(
			"0bf982b98a2757878c051bfe7eee228b12bc69274b918f08d9fcb21e9184ddc10b17c77cbf3c19d5d27e18cbd4a8c336afb488d0e92c18d56e64dd4ea5c437e6"
		);
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(7).as_fixed_bytes(), input);
		}

		assert_eq!(result.unwrap().data, expected);
	}

	// `n`: pairings to perform
	#[benchmark(pov_mode = Measured)]
	fn bn128_pairing(n: Linear<0, { 20 }>) {
		fn generate_random_ecpairs(n: usize) -> Vec<u8> {
			use bn::{AffineG1, AffineG2, Fr, G1, G2, Group};
			use rand::SeedableRng;
			use rand_pcg::Pcg64;
			let mut rng = Pcg64::seed_from_u64(1);

			let mut buffer = vec![0u8; n * 192];

			let mut write = |element: &bn::Fq, offset: &mut usize| {
				element.to_big_endian(&mut buffer[*offset..*offset + 32]).unwrap();
				*offset += 32
			};

			for i in 0..n {
				let mut offset = i * 192;
				let scalar = Fr::random(&mut rng);

				let g1 = G1::one() * scalar;
				let g2 = G2::one() * scalar;
				let a = AffineG1::from_jacobian(g1).expect("G1 point should be on curve");
				let b = AffineG2::from_jacobian(g2).expect("G2 point should be on curve");

				write(&a.x(), &mut offset);
				write(&a.y(), &mut offset);
				write(&b.x().imaginary(), &mut offset);
				write(&b.x().real(), &mut offset);
				write(&b.y().imaginary(), &mut offset);
				write(&b.y().real(), &mut offset);
			}

			buffer
		}

		let input = generate_random_ecpairs(n as usize);
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(8).as_fixed_bytes(), input);
		}
		assert_ok!(result);
	}

	// `n`: number of rounds to perform
	#[benchmark(pov_mode = Measured)]
	fn blake2f(n: Linear<0, 1200>) {
		use hex_literal::hex;
		let input = hex!(
			"48c9bdf267e6096a3ba7ca8485ae67bb2bf894fe72f36e3cf1361d5f3af54fa5d182e6ad7f520e511f6c3e2b8c68059b6bbd41fbabd9831f79217e1319cde05b61626300000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000300000000000000000000000000000001"
		);
		let input = n.to_be_bytes().to_vec().into_iter().chain(input.to_vec()).collect::<Vec<_>>();
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(9).as_fixed_bytes(), input);
		}
		assert_ok!(result);
	}

	/// Benchmarks the modexp precompile with an odd modulus of 32 bytes.
	///
	/// The modulus is 32 bytes of `0xff`. The base is 1024 bytes, the longest the precompile
	/// accepts, so the weight covers every base length.
	///
	/// - `e`: exponent digits beyond the first. The exponent has `e + 1` digits of
	///   [`NUM_BIGINT_DIGIT_BITS`] bits, every bit set.
	#[benchmark(pov_mode = Measured)]
	fn modexp_odd_32(e: Linear<0, 31>) {
		let input = modexp_input(NUM_BIGINT_DIGIT_BITS * (e + 1), 32, false);
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(5).as_fixed_bytes(), input);
		}
		assert_eq!(result.unwrap().data.len(), 32);
	}

	/// Benchmarks the modexp precompile with an odd modulus of 128 bytes.
	///
	/// The modulus is 128 bytes of `0xff`. The base is 1024 bytes, the longest the precompile
	/// accepts, so the weight covers every base length.
	///
	/// - `e`: exponent digits beyond the first. The exponent has `e + 1` digits of
	///   [`NUM_BIGINT_DIGIT_BITS`] bits, every bit set.
	#[benchmark(pov_mode = Measured)]
	fn modexp_odd_128(e: Linear<0, 31>) {
		let input = modexp_input(NUM_BIGINT_DIGIT_BITS * (e + 1), 128, false);
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(5).as_fixed_bytes(), input);
		}
		assert_eq!(result.unwrap().data.len(), 128);
	}

	/// Benchmarks the modexp precompile with an odd modulus of 256 bytes.
	///
	/// The modulus is 256 bytes of `0xff`. The base is 1024 bytes, the longest the precompile
	/// accepts, so the weight covers every base length.
	///
	/// - `e`: exponent digits beyond the first. The exponent has `e + 1` digits of
	///   [`NUM_BIGINT_DIGIT_BITS`] bits, every bit set.
	#[benchmark(pov_mode = Measured)]
	fn modexp_odd_256(e: Linear<0, 31>) {
		let input = modexp_input(NUM_BIGINT_DIGIT_BITS * (e + 1), 256, false);
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(5).as_fixed_bytes(), input);
		}
		assert_eq!(result.unwrap().data.len(), 256);
	}

	/// Benchmarks the modexp precompile with an odd modulus of 512 bytes.
	///
	/// The modulus is 512 bytes of `0xff`. The base is 1024 bytes, the longest the precompile
	/// accepts, so the weight covers every base length.
	///
	/// - `e`: exponent digits beyond the first. The exponent has `e + 1` digits of
	///   [`NUM_BIGINT_DIGIT_BITS`] bits, every bit set.
	#[benchmark(pov_mode = Measured)]
	fn modexp_odd_512(e: Linear<0, 31>) {
		let input = modexp_input(NUM_BIGINT_DIGIT_BITS * (e + 1), 512, false);
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(5).as_fixed_bytes(), input);
		}
		assert_eq!(result.unwrap().data.len(), 512);
	}

	/// Benchmarks the modexp precompile with an odd modulus of 1024 bytes.
	///
	/// The modulus is 1024 bytes of `0xff`. The base is 1024 bytes, the longest the precompile
	/// accepts, so the weight covers every base length.
	///
	/// - `e`: exponent digits beyond the first. The exponent has `e + 1` digits of
	///   [`NUM_BIGINT_DIGIT_BITS`] bits, every bit set.
	#[benchmark(pov_mode = Measured)]
	fn modexp_odd_1024(e: Linear<0, 31>) {
		let input = modexp_input(NUM_BIGINT_DIGIT_BITS * (e + 1), 1024, false);
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(5).as_fixed_bytes(), input);
		}
		assert_eq!(result.unwrap().data.len(), 1024);
	}

	/// Benchmarks the modexp precompile with an even modulus of 32 bytes.
	///
	/// The modulus is 32 bytes: `0x00`, `0x01`, then `0xff` bytes, then `0xfe`. The base is 1024
	/// bytes, the longest the precompile accepts, so the weight covers every base length.
	///
	/// - `e`: exponent bits beyond the first. The exponent has `e + 1` bits, every bit set.
	#[benchmark(pov_mode = Measured)]
	fn modexp_even_32(e: Linear<0, 1023>) {
		let input = modexp_input(e + 1, 32, true);
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(5).as_fixed_bytes(), input);
		}
		assert_eq!(result.unwrap().data.len(), 32);
	}

	/// Benchmarks the modexp precompile with an even modulus of 128 bytes.
	///
	/// The modulus is 128 bytes: `0x00`, `0x01`, then `0xff` bytes, then `0xfe`. The base is 1024
	/// bytes, the longest the precompile accepts, so the weight covers every base length.
	///
	/// - `e`: exponent bits beyond the first. The exponent has `e + 1` bits, every bit set.
	#[benchmark(pov_mode = Measured)]
	fn modexp_even_128(e: Linear<0, 1023>) {
		let input = modexp_input(e + 1, 128, true);
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(5).as_fixed_bytes(), input);
		}
		assert_eq!(result.unwrap().data.len(), 128);
	}

	/// Benchmarks the modexp precompile with an even modulus of 256 bytes.
	///
	/// The modulus is 256 bytes: `0x00`, `0x01`, then `0xff` bytes, then `0xfe`. The base is 1024
	/// bytes, the longest the precompile accepts, so the weight covers every base length.
	///
	/// - `e`: exponent bits beyond the first. The exponent has `e + 1` bits, every bit set.
	#[benchmark(pov_mode = Measured)]
	fn modexp_even_256(e: Linear<0, 1023>) {
		let input = modexp_input(e + 1, 256, true);
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(5).as_fixed_bytes(), input);
		}
		assert_eq!(result.unwrap().data.len(), 256);
	}

	/// Benchmarks the modexp precompile with an even modulus of 512 bytes.
	///
	/// The modulus is 512 bytes: `0x00`, `0x01`, then `0xff` bytes, then `0xfe`. The base is 1024
	/// bytes, the longest the precompile accepts, so the weight covers every base length.
	///
	/// - `e`: exponent bits beyond the first. The exponent has `e + 1` bits, every bit set.
	#[benchmark(pov_mode = Measured)]
	fn modexp_even_512(e: Linear<0, 1023>) {
		let input = modexp_input(e + 1, 512, true);
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(5).as_fixed_bytes(), input);
		}
		assert_eq!(result.unwrap().data.len(), 512);
	}

	/// Benchmarks the modexp precompile with an even modulus of 1024 bytes.
	///
	/// The modulus is 1024 bytes: `0x00`, `0x01`, then `0xff` bytes, then `0xfe`. The base is 1024
	/// bytes, the longest the precompile accepts, so the weight covers every base length.
	///
	/// - `e`: exponent bits beyond the first. The exponent has `e + 1` bits, every bit set.
	#[benchmark(pov_mode = Measured)]
	fn modexp_even_1024(e: Linear<0, 1023>) {
		let input = modexp_input(e + 1, 1024, true);
		let mut call_setup = CallSetup::<T>::default();
		let (mut ext, _) = call_setup.ext();

		let result;
		#[block]
		{
			result =
				run_builtin_precompile(&mut ext, H160::from_low_u64_be(5).as_fixed_bytes(), input);
		}
		assert_eq!(result.unwrap().data.len(), 1024);
	}

	// Only calling the function itself for the list of
	// generated different ECDSA keys.
	// This is a slow call: We reduce the number of runs.
	#[benchmark(pov_mode = Measured)]
	fn seal_ecdsa_to_eth_address() {
		let key_type = sp_core::crypto::KeyTypeId(*b"code");
		let pub_key_bytes = sp_io::crypto::ecdsa_generate(key_type, None).0;
		build_runtime!(runtime, memory: [[0u8; 20], pub_key_bytes,]);

		let result;
		#[block]
		{
			result = runtime.bench_ecdsa_to_eth_address(
				memory.as_mut_slice(),
				20, // key_ptr
				0,  // output_ptr
			);
		}

		assert_ok!(result);
		assert_eq!(&memory[..20], runtime.ext().ecdsa_to_eth_address(&pub_key_bytes).unwrap());
	}

	/// Benchmarks `r` EVM `JUMPDEST` op-codes.
	///
	/// # Subtraction Safety
	///
	/// Safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_jumpdest_opcode(
		r: Linear<0, { MAX_INITCODE_SIZE as u32 }>,
	) -> Result<(), BenchmarkError> {
		let module = VmBinaryModule::evm_noop(r);
		let inputs = vec![];

		let code = Bytecode::new_raw(revm::primitives::Bytes::from(module.code.clone()));
		let mut setup = CallSetup::<T>::new(module);
		let (mut ext, _) = setup.ext();

		evict_caches();
		let result;
		#[block]
		{
			result = evm::call(code, &mut ext, inputs);
		}

		assert!(result.is_ok());
		Ok(())
	}

	/// Benchmarks `r` EVM `JUMP` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A cold destination read on each jump, since each destination is on a different 4 KiB page
	///   from the entry point and every other destination.
	/// * No help from the pre-fetcher, since the destinations are visited in a pseudo-random order.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_jump_opcode(r: Linear<1, { MAX_INITCODE_SIZE as u32 / 4096 - 1 }>) {
		const PAGE_SIZE: usize = 4096;
		const PAGE_COUNT: usize = MAX_INITCODE_SIZE / PAGE_SIZE - 1;

		let code = Bytecode::new_raw([JUMP, JUMPDEST].repeat(MAX_INITCODE_SIZE / 2).into());
		let last_jumpdest_offset = MAX_INITCODE_SIZE - 1;

		// Analysis can reallocate the code, so use its final address. Skip pages that entry
		// fallthrough can touch and reserve the last page for the terminal destination.
		let address = code.bytecode_ptr() as usize;
		let first_page_start = (address + 2 * PAGE_COUNT).next_multiple_of(PAGE_SIZE) - address;
		let mut targets = (0..PAGE_COUNT - 1)
			.map(|page_index| page_index * PAGE_SIZE + first_page_start)
			// Odd offsets are JUMPDESTs; placing them mid-page keeps the next JUMP on that page.
			.map(|page_start| (page_start + PAGE_SIZE / 2) | 1)
			.collect::<Vec<_>>();
		targets.shuffle(&mut Pcg64::seed_from_u64(1337));
		targets.truncate(r as usize - 1);
		targets.push(last_jumpdest_offset);

		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let bytecode = ExtBytecode::new(code);
		let mut interpreter = Interpreter::new(bytecode, Vec::new(), &mut ext);
		setup_stack(&mut interpreter, targets.into_iter().rev().map(U256::from));

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
		assert_eq!(interpreter.bytecode.pc(), last_jumpdest_offset + 2);
	}

	/// Benchmarks `r` EVM `JUMPI` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on whether each jump is taken, since condition is pseudo-random.
	/// * A cold destination read on each taken jump, since each destination is on a different 4 KiB
	///   page from the entry point and every other destination.
	/// * No help from the pre-fetcher, since the destinations are visited in a pseudo-random order.
	/// * No early exit from the zero check of a true condition, since its only nonzero word is the
	///   last one checked.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_jumpi_opcode(r: Linear<1, { MAX_INITCODE_SIZE as u32 / 4096 - 1 }>) {
		const PAGE_SIZE: usize = 4096;
		const PAGE_COUNT: usize = MAX_INITCODE_SIZE / PAGE_SIZE - 1;

		let mut rng = Pcg64::seed_from_u64(1337);

		let code = Bytecode::new_raw([JUMPI, JUMPDEST].repeat(MAX_INITCODE_SIZE / 2).into());
		let last_jumpdest_offset = MAX_INITCODE_SIZE - 1;

		// Analysis can reallocate the code, so use its final address. Skip pages that entry
		// fallthrough can touch and reserve the last page for the terminal destination.
		let address = code.bytecode_ptr() as usize;
		let first_page_start = (address + 2 * PAGE_COUNT).next_multiple_of(PAGE_SIZE) - address;
		let mut targets = (0..PAGE_COUNT - 1)
			.map(|page_index| page_index * PAGE_SIZE + first_page_start)
			// Odd offsets are JUMPDESTs; placing them mid-page keeps fallthrough on that page.
			.map(|page_start| (page_start + PAGE_SIZE / 2) | 1)
			.collect::<Vec<_>>();
		targets.shuffle(&mut rng);
		targets.truncate(r as usize - 1);
		targets.push(last_jumpdest_offset);

		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let bytecode = ExtBytecode::new(code);
		let mut interpreter = Interpreter::new(bytecode, Vec::new(), &mut ext);
		let operands = targets.into_iter().rev().flat_map(|target| {
			// The last jump is always taken so that the code ends on the last `JUMPDEST`.
			let condition = if target == last_jumpdest_offset || rng.gen_bool(0.5) {
				// Constructing a truthy value which requires us to check all of the limbs of the
				// 256-bit word.
				U256([0, 0, 0, rng.gen_range(1u64..=u64::MAX)])
			} else {
				U256::zero()
			};
			[condition, U256::from(target)]
		});
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
		assert_eq!(interpreter.bytecode.pc(), last_jumpdest_offset + 2);
	}

	/// Benchmarks `r` EVM `PC` op-codes.
	///
	/// # Subtraction Safety
	///
	/// Safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_pc_opcode(r: Linear<0, EVM_STACK_LIMIT>) {
		let code = Bytecode::new_raw(vec![PC; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), r as usize);
		assert_eq!(interpreter.stack.top(), r.checked_sub(1).map(U256::from).as_ref());
	}

	/// Benchmarks `r` EVM `PUSH0` to `PUSH32` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A misprediction of the handler the interpreter dispatches to, since the push op-codes are
	///   pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_push_opcode(r: Linear<0, EVM_STACK_LIMIT>) {
		let mut rng = Pcg64::seed_from_u64(1337);

		let code = (0..r)
			.flat_map(|_| {
				let width = rng.gen_range(0..=32u8);
				core::iter::once(PUSH0 + width)
					.chain(core::iter::repeat_n(u8::MAX, usize::from(width)))
			})
			.collect::<Vec<u8>>();

		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let bytecode = ExtBytecode::new(Bytecode::new_raw(code.into()));
		let mut interpreter = Interpreter::new(bytecode, Vec::new(), &mut ext);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), r as usize);
	}

	/// Benchmarks `r` EVM `POP` op-codes.
	///
	/// # Subtraction Safety
	///
	/// Safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_pop_opcode(r: Linear<0, EVM_STACK_LIMIT>) {
		let code = Bytecode::new_raw(vec![POP; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, vec![U256::MAX; r as usize]);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `DUP1` to `DUP16` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A misprediction of the handler the interpreter dispatches to, since the duplication
	///   op-codes are pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_dup_opcode(r: Linear<0, { EVM_STACK_LIMIT - 16 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);

		let code = (0..r).map(|_| rng.gen_range(DUP1..=DUP16)).collect::<Vec<u8>>();

		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let bytecode = ExtBytecode::new(Bytecode::new_raw(code.into()));
		let mut interpreter = Interpreter::new(bytecode, Vec::new(), &mut ext);
		setup_stack(&mut interpreter, vec![U256::MAX; 16]);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 16 + r as usize);
	}

	/// Benchmarks `r` EVM `SWAP1` to `SWAP16` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A misprediction of the handler the interpreter dispatches to, since the swap op-codes are
	///   pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_swap_opcode(r: Linear<0, { MAX_INITCODE_SIZE as u32 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);

		let code = (0..r).map(|_| rng.gen_range(SWAP1..=SWAP16)).collect::<Vec<u8>>();

		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let bytecode = ExtBytecode::new(Bytecode::new_raw(code.into()));
		let mut interpreter = Interpreter::new(bytecode, Vec::new(), &mut ext);
		setup_stack(&mut interpreter, vec![U256::MAX; 17]);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 17);
	}

	/// Benchmarks `r` EVM `CHAINID` op-codes.
	///
	/// # Subtraction Safety
	///
	/// Safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_chainid_opcode(r: Linear<0, EVM_STACK_LIMIT>) {
		let code = Bytecode::new_raw(vec![CHAINID; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), r as usize);
		let chain_id = U256::from(T::ChainId::get());
		assert_eq!(interpreter.stack.top(), (r > 0).then_some(&chain_id));
	}

	/// Benchmarks `r` EVM `DIFFICULTY` op-codes.
	///
	/// # Subtraction Safety
	///
	/// Safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_difficulty_opcode(r: Linear<0, EVM_STACK_LIMIT>) {
		let code = Bytecode::new_raw(vec![DIFFICULTY; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), r as usize);
		let difficulty = U256::from(evm::DIFFICULTY);
		assert_eq!(interpreter.stack.top(), (r > 0).then_some(&difficulty));
	}

	/// Benchmarks `r` EVM `CODESIZE` op-codes.
	///
	/// # Subtraction Safety
	///
	/// Safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_codesize_opcode(r: Linear<0, EVM_STACK_LIMIT>) {
		let code = Bytecode::new_raw(vec![CODESIZE; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), r as usize);
		let code_size = U256::from(r);
		assert_eq!(interpreter.stack.top(), (r > 0).then_some(&code_size));
	}

	/// Benchmarks `r` EVM `CALLDATASIZE` op-codes.
	///
	/// # Subtraction Safety
	///
	/// Safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_calldatasize_opcode(r: Linear<0, EVM_STACK_LIMIT>) {
		let code = Bytecode::new_raw(vec![CALLDATASIZE; r as usize].into());
		let input = vec![0u8; CALLDATA_BYTES as usize];
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), input, &mut ext);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), r as usize);
		let calldata_size = U256::from(CALLDATA_BYTES);
		assert_eq!(interpreter.stack.top(), (r > 0).then_some(&calldata_size));
	}

	/// Benchmarks `r` EVM `RETURNDATASIZE` op-codes.
	///
	/// # Subtraction Safety
	///
	/// Safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_returndatasize_opcode(r: Linear<0, EVM_STACK_LIMIT>) {
		let code = Bytecode::new_raw(vec![RETURNDATASIZE; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		*ext.last_frame_output_mut() =
			ExecReturnValue { data: vec![42; CALLDATA_BYTES as usize], ..Default::default() };
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), r as usize);
		let return_data_size = U256::from(CALLDATA_BYTES);
		assert_eq!(interpreter.stack.top(), (r > 0).then_some(&return_data_size));
	}

	/// Benchmarks `r` EVM `CALLDATALOAD` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * An L1 and L2 cache miss on each load, since each word is on a cache line that hasn't been
	///   read since the eviction.
	/// * A second cache line read on each load, since each word crosses into the next line.
	/// * A TLB miss on each load, since each word is on a page that hasn't been read since the
	///   eviction.
	/// * No help from the pre-fetcher, since the pages are visited in a pseudo-random order.
	/// * The runtime's `memcpy` rebuilding everything it copies with shifts, since each word starts
	///   at a misaligned address.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_calldataload_opcode(r: Linear<0, { CALLDATA_BYTES / 4096 - 1 }>) {
		const CALLDATA_SIZE: usize = CALLDATA_BYTES as usize;
		const PAGE_SIZE: usize = 4096;
		const WORD_SIZE: usize = 32;
		const PAGE_COUNT: usize = CALLDATA_SIZE / PAGE_SIZE - 1;
		// Mid-page and not 4-byte aligned, so the runtime's `memcpy` copies it with shifts.
		const OFFSET_IN_PAGE: usize = PAGE_SIZE / 2 + 49;
		const END_OF_WALK: U256 = U256::MAX;

		let mut rng = Pcg64::seed_from_u64(1337);

		let load_count = r as usize;
		let mut calldata = vec![0u8; CALLDATA_SIZE];

		// The allocator only aligns to 8 bytes, so the calldata can start anywhere within a page.
		// Words are placed relative to real page boundaries, not to the start of the calldata.
		let address = calldata.as_ptr() as usize;
		let first_page_start = address.next_multiple_of(PAGE_SIZE) - address;

		let mut offsets = (0..PAGE_COUNT)
			.map(|page_index| page_index * PAGE_SIZE)
			.map(|page_offset| page_offset + first_page_start)
			.map(|page_start| page_start + OFFSET_IN_PAGE)
			.collect::<Vec<_>>();
		offsets.shuffle(&mut rng);
		let walk = &offsets[..load_count];

		// Each word in the walk stores the offset of the next one, and the last one stores
		// END_OF_WALK.
		let next_values = walk.iter().skip(1).map(|&next| U256::from(next)).chain([END_OF_WALK]);
		for (&offset, value) in walk.iter().zip(next_values) {
			calldata[offset..offset + WORD_SIZE].copy_from_slice(&value.to_big_endian());
		}

		// With zero loads nothing replaces the stack item, so it has to start as END_OF_WALK for
		// the final assertion to hold.
		let initial_stack_value = walk.first().map_or(END_OF_WALK, |&first| U256::from(first));

		let code = Bytecode::new_raw(vec![CALLDATALOAD; load_count].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), calldata, &mut ext);
		setup_stack(&mut interpreter, [initial_stack_value]);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
		assert_eq!(interpreter.stack.top(), Some(&END_OF_WALK));
	}

	/// Benchmarks `r` EVM `CALLDATACOPY` op-codes that copy one byte into expanded memory.
	///
	/// This is the fixed cost of a `CALLDATACOPY`, which it pays at any length.
	/// The non-zero copy includes the offset conversions and memory bounds check.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract: a zero-length copy skips part of the measured work.
	/// See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_calldatacopy_opcode(r: Linear<0, { EVM_STACK_LIMIT / 3 }>) {
		let code = Bytecode::new_raw(vec![CALLDATACOPY; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let calldata = vec![42; CALLDATA_BYTES as usize];
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), calldata, &mut ext);
		interpreter
			.memory
			.resize(0, 32, interpreter.ext)
			.continue_value()
			.expect("the benchmark memory fits within the limit");
		interpreter.memory.slice_mut(0, 32).fill(0xa5);
		// Each copy writes one byte from call data to the last byte of expanded memory.
		setup_stack(
			&mut interpreter,
			(0..r).flat_map(|_| [U256::one(), U256::zero(), U256::from(31)]),
		);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
		assert_eq!(interpreter.memory.size(), 32);
		let mut expected = [0xa5; 32];
		if r > 0 {
			expected[31] = 42;
		}
		assert_eq!(interpreter.memory.slice(0..32), &expected);
	}

	/// Benchmarks `r` EVM `CODECOPY` op-codes that copy one byte into expanded memory.
	///
	/// This is the fixed cost of a `CODECOPY`, which it pays at any length.
	/// The non-zero copy includes the offset conversions and memory bounds check.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract: a zero-length copy skips part of the measured work.
	/// See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_codecopy_opcode(r: Linear<0, { EVM_STACK_LIMIT / 3 }>) {
		let mut code = vec![CODECOPY; r as usize];
		code.extend_from_slice(&[STOP, 42]);
		let code = Bytecode::new_raw(code.into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		interpreter
			.memory
			.resize(0, 32, interpreter.ext)
			.continue_value()
			.expect("the benchmark memory fits within the limit");
		interpreter.memory.slice_mut(0, 32).fill(0xa5);
		// The source byte follows STOP, so it is copied without being executed.
		setup_stack(
			&mut interpreter,
			(0..r).flat_map(|_| [U256::one(), U256::from(r + 1), U256::from(31)]),
		);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
		assert_eq!(interpreter.memory.size(), 32);
		let mut expected = [0xa5; 32];
		if r > 0 {
			expected[31] = 42;
		}
		assert_eq!(interpreter.memory.slice(0..32), &expected);
	}

	/// Benchmarks `r` EVM `RETURNDATACOPY` op-codes that copy one byte into expanded memory.
	///
	/// This is the fixed cost of a `RETURNDATACOPY`, which it pays at any length.
	/// The non-zero copy includes the return data bounds check and offset conversions.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract: a zero-length copy skips part of the measured work.
	/// See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_returndatacopy_opcode(r: Linear<0, { EVM_STACK_LIMIT / 3 }>) {
		let code = Bytecode::new_raw(vec![RETURNDATACOPY; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		*ext.last_frame_output_mut() =
			ExecReturnValue { data: vec![42; CALLDATA_BYTES as usize], ..Default::default() };
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		interpreter
			.memory
			.resize(0, 32, interpreter.ext)
			.continue_value()
			.expect("the benchmark memory fits within the limit");
		interpreter.memory.slice_mut(0, 32).fill(0xa5);
		setup_stack(
			&mut interpreter,
			(0..r).flat_map(|_| [U256::one(), U256::zero(), U256::from(31)]),
		);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
		assert_eq!(interpreter.memory.size(), 32);
		let mut expected = [0xa5; 32];
		if r > 0 {
			expected[31] = 42;
		}
		assert_eq!(interpreter.memory.slice(0..32), &expected);
	}

	/// Benchmarks `Memory::grow`, which only zeroes newly exposed bytes.
	///
	/// Setup grows past half the memory limit, obtaining the final capacity through the normal
	/// resize path. `n` counts added 32-byte words; the measured growth cannot reallocate.
	#[benchmark(pov_mode = Measured)]
	fn evm_memory_grow(n: Linear<1, { EVM_MEMORY_BYTES / 64 - 1 }>) {
		const INITIAL_WORDS: u32 = EVM_MEMORY_BYTES / 64 + 1;
		let initial_len = INITIAL_WORDS as usize * 32;
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(Default::default(), Vec::new(), &mut ext);
		let memory = &mut interpreter.memory;
		memory.resize(0, initial_len, interpreter.ext).continue_value().unwrap();
		memory.slice_mut(0, initial_len).fill(0xa5);
		let target_words = INITIAL_WORDS + n;
		let target_len = target_words as usize * 32;

		evict_caches();
		let result;
		#[block]
		{
			result = core::hint::black_box(&mut *memory).bench_grow(target_words);
		}

		assert!(result.is_continue());
		assert_eq!(memory.size(), target_len);
		assert!(memory.slice(0..initial_len).iter().all(|&byte| byte == 0xa5));
		assert!(memory.slice(initial_len..target_len).iter().all(|&byte| byte == 0));
	}

	/// Benchmarks `Memory::reallocate`: allocation, copying live bytes, and freeing the old buffer.
	///
	/// `n` counts requested capacity in 32-byte words. Production capacity at least doubles, so
	/// setup fills half the replacement capacity to cover the largest production copy. The
	/// measured operation preserves the logical size and does not zero newly exposed memory.
	#[benchmark(pov_mode = Measured)]
	fn evm_memory_reallocate(n: Linear<256, { EVM_MEMORY_BYTES / 32 }>) {
		let initial_len = (n / 2) as usize * 32;
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(Default::default(), Vec::new(), &mut ext);
		let memory = &mut interpreter.memory;
		memory.resize(0, initial_len, interpreter.ext).continue_value().unwrap();
		memory.slice_mut(0, initial_len).fill(0xa5);

		evict_caches();
		let result;
		#[block]
		{
			result = core::hint::black_box(&mut *memory).bench_reallocate(n);
		}

		assert!(result.is_continue());
		assert_eq!(memory.size(), initial_len);
		assert!(memory.slice(0..initial_len).iter().all(|&byte| byte == 0xa5));
	}

	/// Benchmarks allocating and copying `n` bytes out of EVM memory for RETURN and REVERT.
	///
	/// Setup fills the entire memory limit with seeded pseudo-random bytes. Growth and data
	/// initialization are outside the measured block; the output buffer is retained afterwards.
	#[benchmark(pov_mode = Measured)]
	fn evm_memory_copy_out(n: Linear<0, { EVM_MEMORY_BYTES }>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(Default::default(), Vec::new(), &mut ext);
		let memory = &mut interpreter.memory;
		memory
			.resize(0, EVM_MEMORY_BYTES as usize, interpreter.ext)
			.continue_value()
			.expect("the memory limit fits the setup weight budget; qed");
		Pcg64::seed_from_u64(1337).fill(memory.slice_mut(0, EVM_MEMORY_BYTES as usize));

		evict_caches();
		let result;
		#[block]
		{
			result = core::hint::black_box(&*memory).bench_copy_out(0, n as usize);
		}

		assert_eq!(result.len(), n as usize);
		assert_eq!(result.as_slice(), memory.slice_len(0, n as usize));
	}

	/// Benchmarks `r` EVM `MLOAD` op-codes.
	///
	/// This uses a linked-list scheme similar to the one in [`evm_calldataload_opcode`].
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * An L1 and L2 cache miss on each load, since each word is on a cache line that hasn't been
	///   read since the eviction.
	/// * A second cache line read on each load, since each word crosses into the next line.
	/// * A TLB miss on each load, since each word is on a page that hasn't been read since the
	///   eviction.
	/// * No help from the pre-fetcher, since the pages are visited in a pseudo-random order.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_mload_opcode(r: Linear<0, { EVM_MEMORY_BYTES / 4096 - 1 }>) {
		const MEMORY_SIZE: usize = EVM_MEMORY_BYTES as usize;
		const PAGE_SIZE: usize = 4096;
		const WORD_SIZE: usize = 32;
		const PAGE_COUNT: usize = MEMORY_SIZE / PAGE_SIZE - 1;
		// Mid-page and 36 bytes into a cache line, so the word runs into the next line.
		const OFFSET_IN_PAGE: usize = PAGE_SIZE / 2 + 36;
		const END_OF_WALK: U256 = U256::MAX;

		let mut rng = Pcg64::seed_from_u64(1337);

		let load_count = r as usize;
		let code = Bytecode::new_raw(vec![MLOAD; load_count].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		interpreter
			.memory
			.resize(0, MEMORY_SIZE, interpreter.ext)
			.continue_value()
			.unwrap();
		let memory = interpreter.memory.slice_mut(0, MEMORY_SIZE);

		// The allocator only aligns to 8 bytes, so memory can start anywhere within a page. Words
		// are placed relative to real page boundaries, not to the start of memory.
		let address = memory.as_ptr() as usize;
		let first_page_start = address.next_multiple_of(PAGE_SIZE) - address;

		let mut offsets = (0..PAGE_COUNT)
			.map(|page_index| page_index * PAGE_SIZE)
			.map(|page_offset| page_offset + first_page_start)
			.map(|page_start| page_start + OFFSET_IN_PAGE)
			.collect::<Vec<_>>();
		offsets.shuffle(&mut rng);
		let walk = &offsets[..load_count];

		// Each word in the walk stores the offset of the next one, and the last one stores
		// END_OF_WALK.
		let next_values = walk.iter().skip(1).map(|&next| U256::from(next)).chain([END_OF_WALK]);
		for (&offset, value) in walk.iter().zip(next_values) {
			memory[offset..offset + WORD_SIZE].copy_from_slice(&value.to_big_endian());
		}

		// With zero loads nothing replaces the stack item, so it has to start as END_OF_WALK for
		// the final assertion to hold.
		let initial_stack_value = walk.first().map_or(END_OF_WALK, |&first| U256::from(first));
		setup_stack(&mut interpreter, [initial_stack_value]);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
		assert_eq!(interpreter.stack.top(), Some(&END_OF_WALK));
		assert_eq!(interpreter.memory.size(), MEMORY_SIZE);
	}

	/// Benchmarks `r` EVM `MSIZE` op-codes.
	///
	/// # Subtraction Safety
	///
	/// Safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_msize_opcode(r: Linear<0, EVM_STACK_LIMIT>) {
		let code = Bytecode::new_raw(vec![MSIZE; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		interpreter
			.memory
			.resize(0, EVM_MEMORY_BYTES as usize, interpreter.ext)
			.continue_value()
			.unwrap();

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), r as usize);
		let memory_size = U256::from(EVM_MEMORY_BYTES);
		assert_eq!(interpreter.stack.top(), (r > 0).then_some(&memory_size));
	}

	/// Benchmarks `r` EVM `MSTORE` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * An L1 and L2 cache miss on each store, since each word is on a cache line that hasn't been
	///   accessed since the eviction.
	/// * A second cache line written on each store, since each word crosses into the next line.
	/// * A TLB miss on each store, since each word is on a page that hasn't been accessed since the
	///   eviction.
	/// * No help from the pre-fetcher, since the pages are visited in a pseudo-random order.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_mstore_opcode(r: Linear<0, { EVM_MEMORY_BYTES / 4096 - 1 }>) {
		const MEMORY_SIZE: usize = EVM_MEMORY_BYTES as usize;
		const PAGE_SIZE: usize = 4096;
		const WORD_SIZE: usize = 32;
		const PAGE_COUNT: usize = MEMORY_SIZE / PAGE_SIZE - 1;
		// Mid-page and 36 bytes into a cache line, so the word runs into the next line.
		const OFFSET_IN_PAGE: usize = PAGE_SIZE / 2 + 36;

		let mut rng = Pcg64::seed_from_u64(1337);

		let code = Bytecode::new_raw(vec![MSTORE; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		interpreter
			.memory
			.resize(0, MEMORY_SIZE, interpreter.ext)
			.continue_value()
			.unwrap();

		// The allocator only aligns to 8 bytes, so memory can start anywhere within a page. Words
		// are placed relative to real page boundaries, not to the start of memory.
		let address = interpreter.memory.slice(0..MEMORY_SIZE).as_ptr() as usize;
		let first_page_start = address.next_multiple_of(PAGE_SIZE) - address;

		let mut offsets = (0..PAGE_COUNT)
			.map(|page_index| page_index * PAGE_SIZE)
			.map(|page_offset| page_offset + first_page_start)
			.map(|page_start| page_start + OFFSET_IN_PAGE)
			.collect::<Vec<_>>();
		offsets.shuffle(&mut rng);
		let stores = &offsets[..r as usize];
		setup_stack(
			&mut interpreter,
			stores.iter().flat_map(|&offset| [U256::MAX, U256::from(offset)]),
		);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
		assert_eq!(interpreter.memory.size(), MEMORY_SIZE);
		for &offset in stores {
			assert_eq!(interpreter.memory.slice_len(offset, WORD_SIZE), &[0xff; WORD_SIZE]);
			assert_eq!(interpreter.memory.slice_len(offset - 1, 1), &[0]);
			assert_eq!(interpreter.memory.slice_len(offset + WORD_SIZE, 1), &[0]);
		}
	}

	/// Benchmarks `r` EVM `MSTORE8` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * An L1 and L2 cache miss on each store, since each byte is on a cache line that hasn't been
	///   accessed since the eviction.
	/// * A TLB miss on each store, since each byte is on a page that hasn't been accessed since the
	///   eviction.
	/// * No help from the pre-fetcher, since the pages are visited in a pseudo-random order.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_mstore8_opcode(r: Linear<0, { EVM_MEMORY_BYTES / 4096 - 1 }>) {
		const MEMORY_SIZE: usize = EVM_MEMORY_BYTES as usize;
		const PAGE_SIZE: usize = 4096;
		const PAGE_COUNT: usize = MEMORY_SIZE / PAGE_SIZE - 1;
		// A single byte can't straddle a cache line, so where it sits in the page doesn't matter.
		const OFFSET_IN_PAGE: usize = PAGE_SIZE / 2;

		let mut rng = Pcg64::seed_from_u64(1337);

		let code = Bytecode::new_raw(vec![MSTORE8; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		interpreter
			.memory
			.resize(0, MEMORY_SIZE, interpreter.ext)
			.continue_value()
			.unwrap();

		// The allocator only aligns to 8 bytes, so memory can start anywhere within a page. Bytes
		// are placed relative to real page boundaries, not to the start of memory.
		let address = interpreter.memory.slice(0..MEMORY_SIZE).as_ptr() as usize;
		let first_page_start = address.next_multiple_of(PAGE_SIZE) - address;

		let mut offsets = (0..PAGE_COUNT)
			.map(|page_index| page_index * PAGE_SIZE)
			.map(|page_offset| page_offset + first_page_start)
			.map(|page_start| page_start + OFFSET_IN_PAGE)
			.collect::<Vec<_>>();
		offsets.shuffle(&mut rng);
		let stores = &offsets[..r as usize];
		setup_stack(
			&mut interpreter,
			stores.iter().flat_map(|&offset| [U256::MAX, U256::from(offset)]),
		);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
		assert_eq!(interpreter.memory.size(), MEMORY_SIZE);
		for &offset in stores {
			assert_eq!(interpreter.memory.slice_len(offset, 1), &[0xff]);
			assert_eq!(interpreter.memory.slice_len(offset - 1, 1), &[0]);
			assert_eq!(interpreter.memory.slice_len(offset + 1, 1), &[0]);
		}
	}

	/// Benchmarks `r` EVM `MCOPY` op-codes that copy up to 64 bytes each.
	///
	/// This is the fixed cost of an `MCOPY`, which covers copying its first 64 bytes. Longer copies
	/// pay for every extra byte on top of it.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * An L1 and L2 cache miss on the source and on the destination of each copy, since each of
	///   them is on a cache line that hasn't been accessed since the eviction.
	/// * A second cache line accessed by the source and by the destination of each copy, since each
	///   of them crosses into the next line.
	/// * A TLB miss on the source and on the destination of each copy, since each of them is on a
	///   page that hasn't been accessed since the eviction.
	/// * A second TLB miss on the source and on the destination of each copy, since each of them
	///   crosses into the next page.
	/// * A read of each destination line before the copy writes to it, since the line isn't in the
	///   cache.
	/// * No help from the pre-fetcher, since the pages are visited in a pseudo-random order.
	/// * The path of the runtime's `memmove` that rebuilds everything it copies with shifts, since
	///   the source and the destination are misaligned with each other.
	/// * A branch misprediction on how `memmove` copies the bytes before and after its words, since
	///   the alignments of the source and the destination and the length are pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_mcopy_opcode(r: Linear<0, { EVM_MEMORY_BYTES / 16384 - 1 }>) {
		const MEMORY_SIZE: usize = EVM_MEMORY_BYTES as usize;
		const PAGE_SIZE: usize = 4096;
		const MAX_COPY_BYTES: usize = 64;
		const PAIR_SIZE: usize = 2 * PAGE_SIZE;
		const PAIR_COUNT: usize = MEMORY_SIZE / PAIR_SIZE - 1;
		// Sources and destinations start up to three bytes after this, so each of them crosses the
		// boundary between the two pages of its pair.
		const REGION_IN_PAIR: usize = PAGE_SIZE - MAX_COPY_BYTES / 2;

		let mut rng = Pcg64::seed_from_u64(1337);

		let code = Bytecode::new_raw(vec![MCOPY; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		interpreter
			.memory
			.resize(0, MEMORY_SIZE, interpreter.ext)
			.continue_value()
			.unwrap();
		let initial = (0u8..=255).cycle().take(MEMORY_SIZE).collect::<Vec<_>>();
		interpreter.memory.set(0, &initial);

		// The allocator only aligns to 8 bytes, so memory can start anywhere within a page. Copies
		// are placed relative to real page boundaries, not to the start of memory.
		let address = interpreter.memory.slice(0..MEMORY_SIZE).as_ptr() as usize;
		let first_page_start = address.next_multiple_of(PAGE_SIZE) - address;

		let mut pair_starts = (0..PAIR_COUNT)
			.map(|pair_index| pair_index * PAIR_SIZE)
			.map(|pair_offset| pair_offset + first_page_start)
			.collect::<Vec<_>>();
		pair_starts.shuffle(&mut rng);
		// Each copy's source and destination are in different pairs, with different alignments.
		let copies = pair_starts
			.chunks_exact(2)
			.take(r as usize)
			.map(|pairs| {
				let source_alignment = rng.gen_range(0..4);
				let destination_alignment = (source_alignment + rng.gen_range(1..4)) % 4;
				let len = rng.gen_range(MAX_COPY_BYTES - 3..=MAX_COPY_BYTES);
				let source = pairs[0] + REGION_IN_PAIR + source_alignment;
				let destination = pairs[1] + REGION_IN_PAIR + destination_alignment;
				[len, source, destination]
			})
			.collect::<Vec<_>>();
		setup_stack(&mut interpreter, copies.iter().flat_map(|copy| copy.map(U256::from)));
		let mut expected = initial.clone();
		for &[len, source, destination] in &copies {
			expected[destination..destination + len]
				.copy_from_slice(&initial[source..source + len]);
		}

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
		assert_eq!(interpreter.memory.size(), MEMORY_SIZE);
		assert_eq!(interpreter.memory.slice_len(0, MEMORY_SIZE), expected);
	}

	/// Benchmarks one EVM `MCOPY` op-code that copies `64 + n` bytes.
	///
	/// The first 64 bytes are covered by [`evm_mcopy_opcode`], so the slope of this benchmark is
	/// the cost of every extra byte. `n` starts where the copy overlaps its destination, since
	/// `memmove` copies shorter ones forward.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * The slowest path of the runtime's `memmove`, which copies backward and rebuilds everything
	///   it copies with shifts, since the destination starts after the source, overlaps it and is
	///   misaligned with it.
	/// * A false conflict between every load and the word stored just before it, since the
	///   destination is just under a page after the source, so their addresses share the lowest 12
	///   bits.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_mcopy_per_byte(
		n: Linear<
			{ MCOPY_DESTINATION_DISTANCE - 63 },
			{ EVM_MEMORY_BYTES - MCOPY_DESTINATION_DISTANCE - 64 },
		>,
	) {
		const MEMORY_SIZE: usize = EVM_MEMORY_BYTES as usize;
		const BASE_COPY_BYTES: usize = 64;
		const DESTINATION: usize = MCOPY_DESTINATION_DISTANCE as usize;

		let len = n as usize + BASE_COPY_BYTES;
		let code = Bytecode::new_raw(vec![MCOPY].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		interpreter
			.memory
			.resize(0, MEMORY_SIZE, interpreter.ext)
			.continue_value()
			.unwrap();
		let initial = (0u8..=255).cycle().take(MEMORY_SIZE).collect::<Vec<_>>();
		interpreter.memory.set(0, &initial);
		setup_stack(&mut interpreter, [U256::from(len), U256::zero(), U256::from(DESTINATION)]);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
		assert_eq!(interpreter.memory.size(), MEMORY_SIZE);
		assert_eq!(interpreter.memory.slice_len(0, DESTINATION), &initial[..DESTINATION]);
		assert_eq!(interpreter.memory.slice_len(DESTINATION, len), &initial[..len]);
		assert_eq!(
			interpreter.memory.slice(DESTINATION + len..MEMORY_SIZE),
			&initial[DESTINATION + len..]
		);
	}

	/// Benchmarks `r` EVM `LT` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on the limb where each comparison stops, since it's pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_lt_opcode(r: Linear<0, { EVM_STACK_LIMIT - 1 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let start = U256::zero();
		let mut previous_result = start;
		let operands = (0..r)
			.map(|_| {
				let operand = match Outcome::ALL.choose(&mut rng).unwrap() {
					Outcome::DifferInLimb3 => previous_result + (U256::from(2) << 192),
					Outcome::DifferInLimb2 => previous_result + (U256::from(2) << 128),
					Outcome::DifferInLimb1 => previous_result + (U256::from(2) << 64),
					Outcome::DifferInLimb0 => previous_result + U256::from(2),
					Outcome::Equal => previous_result,
				};
				previous_result =
					if previous_result < operand { U256::one() } else { U256::zero() };
				operand
			})
			.collect::<Vec<_>>();

		let code = Bytecode::new_raw(vec![LT; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands.into_iter().rev().chain([start]));

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
		assert_eq!(interpreter.stack.top(), Some(&previous_result));
	}

	/// Benchmarks `r` EVM `GT` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on the limb where each comparison stops, since it's pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_gt_opcode(r: Linear<0, { EVM_STACK_LIMIT - 1 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r)
			.map(|_| match Outcome::ALL.choose(&mut rng).unwrap() {
				Outcome::DifferInLimb3 => U256::from(2) << 192,
				Outcome::DifferInLimb2 => U256::from(2) << 128,
				Outcome::DifferInLimb1 => U256::from(2) << 64,
				Outcome::DifferInLimb0 => U256::from(2),
				Outcome::Equal => U256::zero(),
			})
			.collect::<Vec<_>>();

		let code = Bytecode::new_raw(vec![GT; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands.into_iter().rev().chain([U256::zero()]));

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
		assert_eq!(interpreter.stack.top(), Some(&U256::zero()));
	}

	/// Benchmarks `r` EVM `EQ` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on the byte where each comparison stops, since it's pseudo-random.
	/// * No early exit before the last bytes of each comparison, since the operands only ever
	///   differ in those bytes.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_eq_opcode(r: Linear<0, { EVM_STACK_LIMIT - 1 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let start = U256::zero();
		let mut previous_result = start;
		let operands = (0..r)
			.map(|_| {
				let differing_byte =
					[Some(29), Some(30), Some(31), None].choose(&mut rng).copied().unwrap();
				let operand = match differing_byte {
					Some(byte) => previous_result ^ (U256::one() << (8 * byte)),
					None => previous_result,
				};
				previous_result =
					if previous_result == operand { U256::one() } else { U256::zero() };
				operand
			})
			.collect::<Vec<_>>();

		let code = Bytecode::new_raw(vec![EQ; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands.into_iter().rev().chain([start]));

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
		assert_eq!(interpreter.stack.top(), Some(&previous_result));
	}

	/// Benchmarks `r` EVM `ISZERO` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on the word where each zero check stops, since it's pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_iszero_opcode(r: Linear<0, EVM_STACK_LIMIT>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		// Each operand is zero or nonzero in only one of words 0, 1 and 2. In the compiled runtime,
		// the zero check branches on words 0, 1 and 2 to stop at the first nonzero one, but tests
		// word 3 without a branch. An operand that is nonzero only in word 3 therefore takes the
		// same path as zero, and adding it would only make that path more likely, and so easier to
		// predict.
		let operands = (0..r).map(|_| {
			match [Some(0), Some(1), Some(2), None].choose(&mut rng).copied().unwrap() {
				Some(word) => U256::one() << (64 * word),
				None => U256::zero(),
			}
		});

		let code = Bytecode::new_raw([ISZERO, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `AND` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_and_opcode(r: Linear<0, { EVM_STACK_LIMIT - 1 }>) {
		let code = Bytecode::new_raw(vec![AND; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, vec![U256::MAX; r as usize + 1]);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
		assert_eq!(interpreter.stack.top(), Some(&U256::MAX));
	}

	/// Benchmarks `r` EVM `OR` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_or_opcode(r: Linear<0, { EVM_STACK_LIMIT - 1 }>) {
		let code = Bytecode::new_raw(vec![OR; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, vec![U256::MAX; r as usize + 1]);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
		assert_eq!(interpreter.stack.top(), Some(&U256::MAX));
	}

	/// Benchmarks `r` EVM `XOR` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_xor_opcode(r: Linear<0, { EVM_STACK_LIMIT - 1 }>) {
		let code = Bytecode::new_raw(vec![XOR; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, vec![U256::MAX; r as usize + 1]);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
		let expected = if r.is_multiple_of(2) { U256::MAX } else { U256::zero() };
		assert_eq!(interpreter.stack.top(), Some(&expected));
	}

	/// Benchmarks `r` EVM `NOT` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_not_opcode(r: Linear<0, { MAX_INITCODE_SIZE as u32 }>) {
		let code = Bytecode::new_raw(vec![NOT; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, [U256::zero()]);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
		let expected = if r.is_multiple_of(2) { U256::zero() } else { U256::MAX };
		assert_eq!(interpreter.stack.top(), Some(&expected));
	}

	/// Benchmarks `r` EVM `BYTE` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on whether each index is in range, since it's pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_byte_opcode(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| {
			let index = if rng.gen_bool(0.5) { U256::from(31) } else { U256::from(32) };
			[U256::MAX, index]
		});

		let code = Bytecode::new_raw([BYTE, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `CLZ` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on the limb where each count stops, since it's pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_clz_opcode(r: Linear<0, EVM_STACK_LIMIT>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).map(|_| {
			match [Some(3), Some(2), Some(1), Some(0), None].choose(&mut rng).copied().unwrap() {
				Some(limb) => U256::one() << (64 * limb),
				None => U256::zero(),
			}
		});

		let code = Bytecode::new_raw([CLZ, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SLT` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on the signs of the operands, since they're pseudo-random.
	/// * A branch misprediction on the limb where each comparison stops, since it's pseudo-random.
	/// * A branch misprediction on which operand is smaller, since their order is pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_slt_opcode(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		let code = Bytecode::new_raw([SLT, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, signed_comparison_operands(r));

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SGT` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on the signs of the operands, since they're pseudo-random.
	/// * A branch misprediction on the limb where each comparison stops, since it's pseudo-random.
	/// * A branch misprediction on which operand is greater, since their order is pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_sgt_opcode(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		let code = Bytecode::new_raw([SGT, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, signed_comparison_operands(r));

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SHL` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on how many whole words each shift moves, since it's pseudo-random.
	/// * A branch misprediction on whether each shift carries bits across words, since it's
	///   pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_shl_opcode(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| {
			let whole_words = rng.gen_range(0..=3u32);
			let extra_bits = rng.gen_range(0..=1u32);
			[U256::MAX, U256::from(64 * whole_words + extra_bits).max(U256::one())]
		});

		let code = Bytecode::new_raw([SHL, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SHR` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on how many whole words each shift moves, since it's pseudo-random.
	/// * A branch misprediction on whether each shift carries bits across words, since it's
	///   pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_shr_opcode(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| {
			let whole_words = rng.gen_range(0..=3u32);
			let extra_bits = rng.gen_range(0..=1u32);
			[U256::MAX, U256::from(64 * whole_words + extra_bits).max(U256::one())]
		});

		let code = Bytecode::new_raw([SHR, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SAR` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on how many whole words each shift moves, since it's pseudo-random.
	/// * A branch misprediction on whether each shift carries bits across words, since it's
	///   pseudo-random.
	/// * A second shift on every `SAR`, which fills the vacated bits with ones, since every value
	///   is negative.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_sar_opcode(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| {
			let whole_words = rng.gen_range(0..=3u32);
			let extra_bits = rng.gen_range(0..=1u32);
			[U256::MAX, U256::from(64 * whole_words + extra_bits).max(U256::one())]
		});

		let code = Bytecode::new_raw([SAR, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `ADDMOD` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A division for each addend, since both are above the modulus.
	/// * A branch misprediction on how many times each quotient limb's estimate is corrected, since
	///   the modulus is picked at random from [`knuth_division_operands`].
	/// * A branch misprediction on whether the modulus is subtracted from the sum, since that
	///   depends on the modulus picked.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_addmod_opcode(r: Linear<0, { EVM_STACK_LIMIT / 3 }>) {
		use knuth_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| {
			let [modulus, numerator] = unsigned_division_operands(&mut rng, &DENOMINATORS);
			[modulus, numerator, numerator]
		});

		let code = Bytecode::new_raw([ADDMOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `ADDMOD` op-codes with pseudo-random one-limb correction patterns.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_addmod_opcode_one_limb_variant(r: Linear<0, { EVM_STACK_LIMIT / 3 }>) {
		use one_limb_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| {
			let [modulus, numerator] = unsigned_division_operands(&mut rng, &DENOMINATORS);
			[modulus, numerator, numerator]
		});

		let code = Bytecode::new_raw([ADDMOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `ADDMOD` op-codes with pseudo-random three-limb correction patterns.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_addmod_opcode_three_limb_variant(r: Linear<0, { EVM_STACK_LIMIT / 3 }>) {
		use three_limb_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| {
			let [modulus, numerator] = unsigned_division_operands(&mut rng, &DENOMINATORS);
			[modulus, numerator, numerator]
		});

		let code = Bytecode::new_raw([ADDMOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `ADDMOD` op-codes with pseudo-random mixed one-limb and Knuth divisors.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_addmod_opcode_mixed_variant(r: Linear<0, { EVM_STACK_LIMIT / 3 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| {
			let [modulus, numerator] = mixed_division_operands::unsigned_operands(&mut rng);
			[modulus, numerator, numerator]
		});

		let code = Bytecode::new_raw([ADDMOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `ADDMOD` op-codes with the selected fixed Knuth divisor.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_addmod_opcode_fixed_knuth_variant(r: Linear<0, { EVM_STACK_LIMIT / 3 }>) {
		use knuth_division_operands::{ADDMOD_FIXED_DIVISOR, NUMERATOR};

		let operands = (0..r).flat_map(|_| [ADDMOD_FIXED_DIVISOR, NUMERATOR, NUMERATOR]);
		let code = Bytecode::new_raw([ADDMOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `DIV` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on how many times each quotient limb's estimate is corrected, since
	///   the divisor is picked at random from [`knuth_division_operands`].
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_div_opcode(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use knuth_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| unsigned_division_operands(&mut rng, &DENOMINATORS));

		let code = Bytecode::new_raw([DIV, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `DIV` op-codes with pseudo-random one-limb correction patterns.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_div_opcode_one_limb_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use one_limb_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| unsigned_division_operands(&mut rng, &DENOMINATORS));

		let code = Bytecode::new_raw([DIV, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `DIV` op-codes with pseudo-random three-limb correction patterns.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_div_opcode_three_limb_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use three_limb_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| unsigned_division_operands(&mut rng, &DENOMINATORS));

		let code = Bytecode::new_raw([DIV, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `DIV` op-codes with pseudo-random mixed one-limb and Knuth divisors.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_div_opcode_mixed_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| mixed_division_operands::unsigned_operands(&mut rng));

		let code = Bytecode::new_raw([DIV, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `DIV` op-codes with the selected fixed Knuth divisor.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_div_opcode_fixed_knuth_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use knuth_division_operands::{DIV_FIXED_DIVISOR, NUMERATOR};

		let operands = (0..r).flat_map(|_| [DIV_FIXED_DIVISOR, NUMERATOR]);
		let code = Bytecode::new_raw([DIV, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `ADD` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on whether each limb carries, since it's pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_add_opcode(r: Linear<0, { EVM_STACK_LIMIT - 1 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let start = U256([u64::MAX / 2; 4]);
		let mut running_sum = start;
		let operands = (0..r)
			.map(|_| {
				// Nothing carries into the lowest limb.
				let mut carry_in = false;
				let limbs = running_sum.0.map(|limb| {
					let should_carry = rng.gen_bool(0.5);
					// The limb overflows exactly when a value larger than this is added to it.
					let largest_without_carry = u64::MAX - limb - u64::from(carry_in);
					let value = if should_carry {
						rng.gen_range(largest_without_carry + 1..=u64::MAX)
					} else {
						rng.gen_range(1..=largest_without_carry)
					};
					carry_in = should_carry;
					value
				});
				let operand = U256(limbs);
				running_sum = running_sum.overflowing_add(operand).0;
				operand
			})
			.collect::<Vec<_>>();

		let code = Bytecode::new_raw(vec![ADD; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands.into_iter().rev().chain([start]));

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
		assert_eq!(interpreter.stack.top(), Some(&running_sum));
	}

	/// Benchmarks `r` EVM `SUB` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on whether each limb borrows, since it's pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_sub_opcode(r: Linear<0, { EVM_STACK_LIMIT - 1 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let start = U256([u64::MAX / 2; 4]);
		let mut running_difference = start;
		let operands = (0..r)
			.map(|_| {
				// Nothing borrows from below the lowest limb.
				let mut borrow_in = false;
				let limbs = running_difference.0.map(|limb| {
					let should_borrow = rng.gen_bool(0.5);
					// The limb borrows exactly when a value larger than this is subtracted.
					let largest_without_borrow = limb - u64::from(borrow_in);
					let value = if should_borrow {
						rng.gen_range(largest_without_borrow + 1..=u64::MAX)
					} else {
						rng.gen_range(1..=largest_without_borrow)
					};
					borrow_in = should_borrow;
					value
				});
				let operand = U256(limbs);
				running_difference = running_difference.overflowing_sub(operand).0;
				operand
			})
			.collect::<Vec<_>>();

		let code = Bytecode::new_raw(vec![SUB; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands.into_iter().rev().chain([start]));

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
		assert_eq!(interpreter.stack.top(), Some(&running_difference));
	}

	/// Benchmarks `r` EVM `MUL` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_mul_opcode(r: Linear<0, { EVM_STACK_LIMIT - 1 }>) {
		const START: U256 = U256([0x5555_5555_5555_5555; 4]);

		let code = Bytecode::new_raw(vec![MUL; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, vec![U256::MAX; r as usize]);
		setup_stack(&mut interpreter, [START]);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
		let expected = if r.is_multiple_of(2) { START } else { START.overflowing_neg().0 };
		assert_eq!(interpreter.stack.top(), Some(&expected));
	}

	/// Benchmarks `r` EVM `SDIV` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A carry through every limb to negate the numerator, since it's the most negative value.
	/// * No early exit from the check against the most negative value, since the numerator is that
	///   value.
	/// * A branch misprediction on how many times each quotient limb's estimate is corrected, since
	///   the divisor is picked at random from [`knuth_division_operands`].
	/// * A branch misprediction on whether the divisor and the quotient are negated, since the
	///   divisor's sign is pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_sdiv_opcode(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use knuth_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| signed_division_operands(&mut rng, &DENOMINATORS));

		let code = Bytecode::new_raw([SDIV, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SDIV` op-codes with pseudo-random one-limb correction patterns.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_sdiv_opcode_one_limb_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use one_limb_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| signed_division_operands(&mut rng, &DENOMINATORS));

		let code = Bytecode::new_raw([SDIV, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SDIV` op-codes with pseudo-random three-limb correction patterns.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_sdiv_opcode_three_limb_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use three_limb_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| signed_division_operands(&mut rng, &DENOMINATORS));

		let code = Bytecode::new_raw([SDIV, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SDIV` op-codes with pseudo-random mixed one-limb and Knuth divisors.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_sdiv_opcode_mixed_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| mixed_division_operands::signed_operands(&mut rng));

		let code = Bytecode::new_raw([SDIV, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SDIV` op-codes with the selected fixed Knuth divisor.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_sdiv_opcode_fixed_knuth_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use knuth_division_operands::{SDIV_FIXED_DIVISOR, fixed_signed_operands};

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| fixed_signed_operands(&mut rng, SDIV_FIXED_DIVISOR));

		let code = Bytecode::new_raw([SDIV, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `MOD` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on how many times each quotient limb's estimate is corrected, since
	///   the divisor is picked at random from [`knuth_division_operands`].
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_mod_opcode(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use knuth_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| unsigned_division_operands(&mut rng, &DENOMINATORS));

		let code = Bytecode::new_raw([MOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `MOD` op-codes with pseudo-random one-limb correction patterns.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_mod_opcode_one_limb_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use one_limb_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| unsigned_division_operands(&mut rng, &DENOMINATORS));

		let code = Bytecode::new_raw([MOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `MOD` op-codes with pseudo-random three-limb correction patterns.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_mod_opcode_three_limb_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use three_limb_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| unsigned_division_operands(&mut rng, &DENOMINATORS));

		let code = Bytecode::new_raw([MOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `MOD` op-codes with pseudo-random mixed one-limb and Knuth divisors.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_mod_opcode_mixed_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| mixed_division_operands::unsigned_operands(&mut rng));

		let code = Bytecode::new_raw([MOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `MOD` op-codes with the selected fixed Knuth divisor.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_mod_opcode_fixed_knuth_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use knuth_division_operands::{MOD_FIXED_DIVISOR, NUMERATOR};

		let operands = (0..r).flat_map(|_| [MOD_FIXED_DIVISOR, NUMERATOR]);
		let code = Bytecode::new_raw([MOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SMOD` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A carry through every limb to negate the numerator, since it's the most negative value.
	/// * A branch misprediction on how many times each quotient limb's estimate is corrected, since
	///   the divisor is picked at random from [`knuth_division_operands`].
	/// * A branch misprediction on whether the divisor is negated, since its sign is pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_smod_opcode(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use knuth_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| signed_division_operands(&mut rng, &DENOMINATORS));

		let code = Bytecode::new_raw([SMOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SMOD` op-codes with pseudo-random one-limb correction patterns.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_smod_opcode_one_limb_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use one_limb_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| signed_division_operands(&mut rng, &DENOMINATORS));

		let code = Bytecode::new_raw([SMOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SMOD` op-codes with pseudo-random three-limb correction patterns.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_smod_opcode_three_limb_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use three_limb_division_operands::DENOMINATORS;

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| signed_division_operands(&mut rng, &DENOMINATORS));

		let code = Bytecode::new_raw([SMOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SMOD` op-codes with pseudo-random mixed one-limb and Knuth divisors.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_smod_opcode_mixed_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| mixed_division_operands::signed_operands(&mut rng));

		let code = Bytecode::new_raw([SMOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `SMOD` op-codes with the selected fixed Knuth divisor.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_smod_opcode_fixed_knuth_variant(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		use knuth_division_operands::{SMOD_FIXED_DIVISOR, fixed_signed_operands};

		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| fixed_signed_operands(&mut rng, SMOD_FIXED_DIVISOR));

		let code = Bytecode::new_raw([SMOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `MULMOD` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A product that fills every limb, since the top and lowest bits of both operands are set.
	/// * A multiply-subtract over all divisor limbs instead of all but the top two, since the top
	///   bits of the modulus are clear and division requires a nonzero normalization shift.
	/// * A branch misprediction on how many times the division loops, since the size of the modulus
	///   is pseudo-random.
	/// * A branch misprediction on each adjustment of the modulus's reciprocal, since whether it
	///   happens is pseudo-random.
	/// * A branch misprediction on the carry steps of the multiplication, since which limbs of one
	///   operand are zero is pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_mulmod_opcode(r: Linear<0, { EVM_STACK_LIMIT / 3 }>) {
		let top_bit = U256::one() << 255;
		// The division computes the reciprocal of the top two limbs of the shifted modulus from the
		// top limb first, and then adjusts it twice for the second limb. These say whether each
		// adjustment happens.
		let reciprocal_adjustments = |modulus: U256| {
			let top = (modulus << modulus.leading_zeros() as usize) >> 128;
			let (high, low) = (top.low_u128() >> 64, u128::from(top.low_u64()));
			[low > u128::MAX % high, (U256::MAX >> 64) / top < U256::from((u128::MAX - low) / high)]
		};
		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| {
			let limbs = if rng.gen_bool(0.5) { 3 } else { 4 };
			let adjustments = [rng.gen_bool(0.5), rng.gen_bool(0.5)];
			let modulus = loop {
				let modulus = (U256(rng.r#gen()) | top_bit) >> (2 + 64 * (4 - limbs));
				if reciprocal_adjustments(modulus) == adjustments {
					break modulus;
				}
			};
			let a = U256(rng.r#gen()) | top_bit | U256::one();
			let mut b = U256(rng.r#gen()) | top_bit | U256::one();
			for limb in 1..=2 {
				if rng.gen_bool(0.5) {
					b.0[limb] = 0;
				}
			}
			[modulus, b, a]
		});

		let code = Bytecode::new_raw([MULMOD, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` EVM `EXP` op-codes whose exponents are zero or one.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on whether each exponent is zero, since it's pseudo-random.
	/// * A multiplication for every exponent of one, since the exponents are a pseudo-random mix of
	///   zero and one.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_exp_zero_opcode(r: Linear<0, { EVM_STACK_LIMIT - 1 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let exponents = (0..r).map(|_| U256::from(u8::from(rng.gen_bool(0.5))));

		let code = Bytecode::new_raw(vec![EXP; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, exponents.chain([U256::MAX]));

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
	}

	/// Benchmarks `r` EVM `EXP` op-codes whose exponents are one or three.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on whether the loop over the bits of each exponent runs, since the
	///   exponent is pseudo-random.
	/// * A squaring and a multiplication for every exponent of three, since the exponents are a
	///   pseudo-random mix of one and three.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_exp_opcode(r: Linear<0, { EVM_STACK_LIMIT - 1 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let exponents = (0..r).map(|_| U256::from(if rng.gen_bool(0.5) { 3 } else { 1 }));

		let code = Bytecode::new_raw(vec![EXP; r as usize].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, exponents.chain([U256::MAX]));

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
	}

	/// Benchmarks one EVM `EXP` op-code whose exponent has `b + 1` bits, all of them set.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A multiplication for every bit of the exponent, since all of them are set.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_exp_per_bit(b: Linear<0, 255>) {
		let exponent = U256::MAX >> (255 - b as usize);

		let code = Bytecode::new_raw(vec![EXP].into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, [exponent, U256::MAX]);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 1);
	}

	/// Benchmarks `r` EVM `SIGNEXTEND` op-codes.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A branch misprediction on which limb holds the sign bit, since the index is pseudo-random.
	/// * A branch misprediction on how far the subtraction that builds the mask borrows, since the
	///   index is pseudo-random.
	/// * A branch misprediction on whether the value is extended with ones or zeros, since the
	///   value is pseudo-random.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_signextend_opcode(r: Linear<0, { EVM_STACK_LIMIT / 2 }>) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let operands = (0..r).flat_map(|_| {
			let index = [27, 19, 11, 3].choose(&mut rng).copied().unwrap();
			[U256(rng.r#gen()), U256::from(index)]
		});

		let code = Bytecode::new_raw([SIGNEXTEND, POP].repeat(r as usize).into());
		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(ExtBytecode::new(code), Vec::new(), &mut ext);
		setup_stack(&mut interpreter, operands);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), 0);
	}

	/// Benchmarks `r` blocks of a pseudo-random, stack-neutral mix of cheap EVM op-codes.
	///
	/// Every block runs the same op-codes the same number of times, so what the mix costs beyond
	/// the charges of its op-codes is the cost of dispatching to a handler the CPU can't predict.
	///
	/// # Added Overheads
	///
	/// * Cold reads, since the L1 and L2 caches are evicted before the benchmark runs.
	/// * A misprediction of the handler the interpreter dispatches to, since the op-codes are in a
	///   pseudo-random order.
	///
	/// # Subtraction Safety
	///
	/// Not safe to subtract. See [`benchmarks`](mod@benchmarks) for what subtraction safety means.
	#[benchmark(pov_mode = Measured)]
	fn evm_dispatch_mix(
		r: Linear<0, { (MAX_INITCODE_SIZE / EvmMixedOpcodes::CODE_BLOCK_SIZE) as u32 }>,
	) {
		let mut rng = Pcg64::seed_from_u64(1337);
		let code = EvmMixedOpcodes::generate_code(&mut rng, r);

		let mut setup = CallSetup::<T>::new(VmBinaryModule::evm_noop(0));
		let (mut ext, _) = setup.ext();
		let bytecode = ExtBytecode::new(Bytecode::new_raw(code.into()));
		let mut interpreter = Interpreter::new(bytecode, Vec::new(), &mut ext);
		setup_stack(&mut interpreter, vec![U256::MAX; EvmMixedOpcodes::STACK_INITIAL_HEIGHT]);

		evict_caches();
		let result;
		#[block]
		{
			result = evm::run_plain(&mut interpreter);
		}

		let ControlFlow::Break(halt) = result;
		assert!(matches!(halt, Halt::Stop));
		assert_eq!(interpreter.stack.len(), EvmMixedOpcodes::STACK_INITIAL_HEIGHT);
	}

	/// Measures one gas of dependent loads from the L2 cache, with every value at offset `60` in
	/// its slot (see [`prepare_load_chain`]).
	#[benchmark(pov_mode = Ignored)]
	fn instr_load_chain_0(r: Linear<1, LOAD_CHAIN_ITERATIONS>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::with_load_chain());
		let (mut ext, module) = setup.ext();
		let mut prepared = CallSetup::<T>::prepare_call(&mut ext, module, Vec::new());
		prepare_load_chain(&mut prepared, 0, r);

		#[block]
		{
			prepared.call().unwrap();
		}
	}

	/// Measures one gas of dependent loads from the L2 cache, with every value at offset `52` in
	/// its slot (see [`prepare_load_chain`]).
	#[benchmark(pov_mode = Ignored)]
	fn instr_load_chain_1(r: Linear<1, LOAD_CHAIN_ITERATIONS>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::with_load_chain());
		let (mut ext, module) = setup.ext();
		let mut prepared = CallSetup::<T>::prepare_call(&mut ext, module, Vec::new());
		prepare_load_chain(&mut prepared, 1, r);

		#[block]
		{
			prepared.call().unwrap();
		}
	}

	/// Measures one gas of dependent loads from the L2 cache, with every value at offset `44` in
	/// its slot (see [`prepare_load_chain`]).
	#[benchmark(pov_mode = Ignored)]
	fn instr_load_chain_2(r: Linear<1, LOAD_CHAIN_ITERATIONS>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::with_load_chain());
		let (mut ext, module) = setup.ext();
		let mut prepared = CallSetup::<T>::prepare_call(&mut ext, module, Vec::new());
		prepare_load_chain(&mut prepared, 2, r);

		#[block]
		{
			prepared.call().unwrap();
		}
	}

	/// Measures one gas of dependent loads from the L2 cache, with every value at offset `36` in
	/// its slot (see [`prepare_load_chain`]).
	#[benchmark(pov_mode = Ignored)]
	fn instr_load_chain_3(r: Linear<1, LOAD_CHAIN_ITERATIONS>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::with_load_chain());
		let (mut ext, module) = setup.ext();
		let mut prepared = CallSetup::<T>::prepare_call(&mut ext, module, Vec::new());
		prepare_load_chain(&mut prepared, 3, r);

		#[block]
		{
			prepared.call().unwrap();
		}
	}

	/// Measures one gas of dependent loads from the L2 cache, with every value at offset `28` in
	/// its slot (see [`prepare_load_chain`]).
	#[benchmark(pov_mode = Ignored)]
	fn instr_load_chain_4(r: Linear<1, LOAD_CHAIN_ITERATIONS>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::with_load_chain());
		let (mut ext, module) = setup.ext();
		let mut prepared = CallSetup::<T>::prepare_call(&mut ext, module, Vec::new());
		prepare_load_chain(&mut prepared, 4, r);

		#[block]
		{
			prepared.call().unwrap();
		}
	}

	/// Measures one gas of dependent loads from the L2 cache, with every value at offset `20` in
	/// its slot (see [`prepare_load_chain`]).
	#[benchmark(pov_mode = Ignored)]
	fn instr_load_chain_5(r: Linear<1, LOAD_CHAIN_ITERATIONS>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::with_load_chain());
		let (mut ext, module) = setup.ext();
		let mut prepared = CallSetup::<T>::prepare_call(&mut ext, module, Vec::new());
		prepare_load_chain(&mut prepared, 5, r);

		#[block]
		{
			prepared.call().unwrap();
		}
	}

	/// Measures one gas of dependent loads from the L2 cache, with every value at offset `12` in
	/// its slot (see [`prepare_load_chain`]).
	#[benchmark(pov_mode = Ignored)]
	fn instr_load_chain_6(r: Linear<1, LOAD_CHAIN_ITERATIONS>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::with_load_chain());
		let (mut ext, module) = setup.ext();
		let mut prepared = CallSetup::<T>::prepare_call(&mut ext, module, Vec::new());
		prepare_load_chain(&mut prepared, 6, r);

		#[block]
		{
			prepared.call().unwrap();
		}
	}

	/// Measures one gas of dependent loads from the L2 cache, with every value at offset `4` in
	/// its slot (see [`prepare_load_chain`]).
	#[benchmark(pov_mode = Ignored)]
	fn instr_load_chain_7(r: Linear<1, LOAD_CHAIN_ITERATIONS>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::with_load_chain());
		let (mut ext, module) = setup.ext();
		let mut prepared = CallSetup::<T>::prepare_call(&mut ext, module, Vec::new());
		prepare_load_chain(&mut prepared, 7, r);

		#[block]
		{
			prepared.call().unwrap();
		}
	}

	/// Measures the time of one gas spent on indirect jumps between basic blocks.
	///
	/// Each lap runs [`crate::metering::INDIRECT_JUMP_GAS`] gas: the loop condition, the
	/// counter increment and one indirect jump into and out of every block of a random cycle
	/// (see [`VmBinaryModule::with_indirect_jump_cycle`]). The interpreter data a lap reads stays
	/// in the L2 but not in the L1 data cache of the reference hardware, which is where the cost
	/// per gas assumes it to be. A warm-up before the first lap compiles every block of the cycle
	/// in code order, so the handlers a lap reads are scattered over the interpreter cache like
	/// its other data. The first lap compiles the counter increment. Every `r` runs the warm-up
	/// and at least one lap, so all compilation is in the intercept and the slope is one lap over
	/// compiled blocks. The contract compiles to 6018 cache entries of 24 bytes, 141 KiB of the
	/// 1 MiB interpreter cache, so the cache never resets and no block is compiled twice.
	///
	/// Laps over compiled blocks are the model for the cost per gas. The interpreter drops the
	/// compiled blocks of a contract when a PVM frame starts during a call the contract makes, and
	/// compiles a block again when execution next enters it. A block is therefore cold only right
	/// after its compilation, which `interpreter_compile_per_block` and
	/// `interpreter_compile_per_instruction` measure and the interpreter charges every time it
	/// compiles a block, and later jumps to it find it compiled.
	///
	/// [`crate::metering::EngineMeter::ref_time_per_fuel`] divides the slope by
	/// [`crate::metering::INDIRECT_JUMP_GAS`].
	#[benchmark(pov_mode = Ignored)]
	fn instr_indirect_jump(r: Linear<1, INDIRECT_JUMP_LAPS>) {
		let mut setup = CallSetup::<T>::new(VmBinaryModule::with_indirect_jump_cycle());
		let (mut ext, module) = setup.ext();
		let mut prepared = CallSetup::<T>::prepare_call(&mut ext, module, Vec::new());
		prepared.set_reg(polkavm::Reg::A1, r.into());

		#[block]
		{
			prepared.call().unwrap();
		}
	}

	#[benchmark(pov_mode = Measured)]
	fn extcodecopy(n: Linear<1_000, { 100 * 1024 }>) -> Result<(), BenchmarkError> {
		// The caller contract; `CallSetup` whitelists its `AccountInfoOf`.
		let mut setup = CallSetup::<T>::new(VmBinaryModule::dummy());
		// Copy a contract other than the caller, so its `AccountInfoOf` read is counted.
		let target = Contract::<T>::with_index(1, VmBinaryModule::sized(n), vec![])?;

		let (mut ext, _) = setup.ext();
		let mut interpreter = Interpreter::new(Default::default(), Default::default(), &mut ext);

		// Memory growth is charged separately from the copy.
		interpreter
			.memory
			.resize(0, n as usize, interpreter.ext)
			.continue_value()
			.unwrap();

		// Setup stack for extcodecopy instruction: [address, dest_offset, offset, size]
		let _ = interpreter.stack.push(U256::from(n));
		let _ = interpreter.stack.push(U256::from(0u32));
		let _ = interpreter.stack.push(U256::from(0u32));
		let _ = interpreter.stack.push(target.address);

		let result;
		#[block]
		{
			result = instructions::host::extcodecopy(&mut interpreter);
		}

		assert!(result.is_continue());
		assert_eq!(
			*interpreter.memory.slice(0..n as usize),
			PristineCode::<T>::get(target.info()?.code_hash).unwrap()[0..n as usize],
			"Memory should contain the target contract's code after extcodecopy"
		);

		Ok(())
	}

	#[benchmark]
	fn v2_migration_step() {
		use crate::migrations::v2;
		let code_hash = H256::from([0; 32]);
		let old_code_info = v2::Migration::<T>::create_old_code_info(
			whitelisted_caller(),
			1000u32.into(),
			1,
			100,
			0,
		);
		v2::Migration::<T>::insert_old_code_info(code_hash, old_code_info.clone());
		let mut meter = WeightMeter::new();

		#[block]
		{
			v2::Migration::<T>::step(None, &mut meter).unwrap();
		}

		v2::Migration::<T>::assert_migrated_code_info(code_hash, &old_code_info);

		// uses twice the weight once for migration and then for checking if there is another key.
		assert_eq!(meter.consumed(), <T as Config>::WeightInfo::v2_migration_step() * 2);
	}

	#[benchmark]
	fn v3_migration_step() {
		use crate::migrations::v3;
		// Remove all pre-existing accounts
		let _ = frame_system::Account::<T>::clear(u32::MAX, None);

		let account = account::<T::AccountId>("target", 0, 0);
		T::Currency::mint_into(&account, Pallet::<T>::min_balance())
			.expect("should mint into account");

		// clear the mapping so the migration has work to do
		let addr = T::AddressMapper::to_address(&account);
		crate::OriginalAccount::<T>::remove(addr);

		assert!(!T::AddressMapper::is_mapped(&account));
		let mut meter = WeightMeter::new();

		#[block]
		{
			v3::Migration::<T>::step(None, &mut meter).unwrap();
		}

		assert!(T::AddressMapper::is_mapped(&account));

		// uses twice the weight: once for migration and then for checking if there is another key.
		assert_eq!(meter.consumed(), <T as Config>::WeightInfo::v3_migration_step() * 2);
	}

	/// One iteration of `native_to_pgas` phase 1: credit the uploader's [`NativeDepositOf`]
	/// bucket.
	///
	/// Seeds two codes and primes the cursor with the first stored entry so the benched
	/// iteration exercises the `iter_from` path that dominates phase 1 in production. The owner
	/// is a contract running other code, so the iteration reads a stored `AccountInfoOf` entry
	/// and still credits the deposit.
	///
	/// The benchmarks of `native_to_pgas` call its iterations directly, not its first step, so
	/// they also run on runtimes whose `Deposit` does not support PGAS.
	#[benchmark]
	fn native_to_pgas_code_step() {
		use crate::migrations::native_to_pgas;

		let _ = CodeInfoOf::<T>::clear(u32::MAX, None);

		let owner: T::AccountId = whitelisted_caller();
		let deposit: BalanceOf<T> = 1_000u32.into();

		let pallet_account = Pallet::<T>::account_id();
		T::Currency::mint_into(&pallet_account, Pallet::<T>::min_balance()).unwrap();
		T::Currency::mint_into(&pallet_account, deposit).unwrap();
		T::Currency::hold(&HoldReason::CodeUploadDepositReserve.into(), &pallet_account, deposit)
			.unwrap();

		for byte in [1u8, 2u8] {
			CodeInfoOf::<T>::insert(
				H256::from([byte; 32]),
				CodeInfo::<T>::new_with_deposit(owner.clone(), deposit),
			);
		}
		let owner_contract = ContractInfo::<T> {
			trie_id: TrieId::truncate_from(vec![0u8; 32]),
			code_hash: H256::zero(),
			storage_bytes: 0,
			storage_items: 0,
			storage_byte_deposit: Zero::zero(),
			storage_item_deposit: Zero::zero(),
			storage_base_deposit: Zero::zero(),
			immutable_data_len: 0,
		};
		AccountInfoOf::<T>::insert(
			T::AddressMapper::to_address(&owner),
			AccountInfo { account_type: AccountType::Contract(owner_contract), dust: 0 },
		);

		let first = match native_to_pgas::Migration::<T>::step_1_code_upload(None) {
			Some(native_to_pgas::Cursor::CodeUpload(h)) => h,
			other => panic!("expected CodeUpload cursor, got {other:?}"),
		};

		#[block]
		{
			let _ = native_to_pgas::Migration::<T>::step_1_code_upload(Some(first));
		}

		assert_eq!(
			NativeDepositOf::<T>::get(&pallet_account, &owner),
			deposit + deposit,
			"both code uploads credited to owner",
		);
	}

	/// One iteration of `native_to_pgas` phase 2 over an account: find the next one and start on
	/// its rows.
	///
	/// Seeds two contracts and primes the cursor with the first stored entry so the benched
	/// iteration exercises the `iter_from` path that dominates phase 2 in production. The
	/// contracts are at the addresses of mapped accounts, so resolving the account that holds the
	/// deposit reads a stored `OriginalAccount` entry.
	#[benchmark]
	fn native_to_pgas_account_step() {
		use crate::migrations::native_to_pgas;

		let _ = AccountInfoOf::<T>::clear(u32::MAX, None);

		let holders: Vec<T::AccountId> = (0..2).map(|i| account("holder", i, 0)).collect();
		for (byte, holder) in [0x41u8, 0x42u8].into_iter().zip(&holders) {
			T::AddressMapper::map_no_deposit_unchecked(holder).expect("an unmapped account maps");
			let contract_info = ContractInfo::<T> {
				trie_id: TrieId::truncate_from(vec![byte; 32]),
				code_hash: H256::zero(),
				storage_bytes: 0,
				storage_items: 0,
				storage_byte_deposit: Zero::zero(),
				storage_item_deposit: Zero::zero(),
				storage_base_deposit: Zero::zero(),
				immutable_data_len: 0,
			};
			AccountInfoOf::<T>::insert(
				T::AddressMapper::to_address(holder),
				AccountInfo { account_type: AccountType::Contract(contract_info), dust: 0 },
			);
		}

		let (first, first_holder) = match native_to_pgas::Migration::<T>::step_2_account(None) {
			Some(native_to_pgas::Cursor::ContractRows(addr, holder, _)) => (addr, holder),
			other => panic!("expected ContractRows cursor, got {other:?}"),
		};

		let next;
		#[block]
		{
			next = native_to_pgas::Migration::<T>::step_2_account(Some(first));
		}

		match next {
			Some(native_to_pgas::Cursor::ContractRows(_, holder, _)) => {
				assert!(holders.contains(&holder) && holder != first_holder, "second holder");
			},
			other => panic!("expected the second contract, got {other:?}"),
		}
	}

	/// One iteration of a `native_to_pgas` swap that sums a single [`NativeDepositOf`] row.
	///
	/// Seeds two rows and sums the first, so the benched iteration exercises the `iter_prefix_from`
	/// path.
	#[benchmark]
	fn native_to_pgas_row_step() {
		use crate::migrations::native_to_pgas;

		let holder: T::AccountId = account("holder", 0, 0);
		let reason = HoldReason::StorageDepositReserve;
		let amount: BalanceOf<T> = 5u32.into();
		for i in 0..2 {
			NativeDepositOf::<T>::insert(&holder, &account::<T::AccountId>("payer", i, 0), amount);
		}

		let sum = native_to_pgas::Migration::<T>::reconcile_once(
			reason,
			&holder,
			native_to_pgas::RowSum::new(),
		)
		.expect("summing a row does not swap")
		.expect("a row is left to sum");

		let next;
		#[block]
		{
			next = native_to_pgas::Migration::<T>::reconcile_once(reason, &holder, sum);
		}

		assert!(matches!(next, Ok(Some(_))), "the swap is still to come");
		for i in 0..2 {
			assert_eq!(
				NativeDepositOf::<T>::get(&holder, &account::<T::AccountId>("payer", i, 0)),
				amount
			);
		}
	}

	/// The `native_to_pgas` swap once the rows are summed: burn the unrecorded native hold, mint
	/// and hold PGAS.
	///
	/// `migrate_native_to_pgas` does nothing for `Deposit = ()`, so the hold only clears on
	/// PGAS-backed runtimes. On other runtimes the benchmark measures the call.
	#[benchmark]
	fn native_to_pgas_swap_step() {
		use crate::migrations::native_to_pgas;

		let addr = H160::from([0x41u8; 20]);
		let contract_account = T::AddressMapper::to_account_id(&addr);
		let deposit: BalanceOf<T> = 1_000u32.into();
		T::Currency::mint_into(&contract_account, Pallet::<T>::min_balance()).unwrap();
		T::Currency::mint_into(&contract_account, deposit).unwrap();
		T::Currency::hold(&HoldReason::StorageDepositReserve.into(), &contract_account, deposit)
			.unwrap();

		let result;
		#[block]
		{
			result = native_to_pgas::Migration::<T>::swap_unrecorded_native(
				HoldReason::StorageDepositReserve,
				&contract_account,
				Zero::zero(),
			);
		}

		assert_ok!(result);
		if T::Deposit::SUPPORTS_PGAS {
			assert_eq!(
				T::Currency::balance_on_hold(
					&HoldReason::StorageDepositReserve.into(),
					&contract_account,
				),
				0u32.into(),
				"native storage deposit burned",
			);
		}
	}

	/// One iteration of v4: rewrite a deletion-queue entry in the layout before v4 into the
	/// [`DeletionQueue`] format.
	///
	/// Seeds two legacy entries and primes the cursor with the first stored entry so the benched
	/// iteration exercises the `iter_from` path.
	#[benchmark]
	fn v4_deletion_queue_step() {
		use crate::migrations::v4;

		v4::Unchecked::<T>::clear_deletion_queue();

		let trie_a: TrieId = vec![0xAAu8; 16].try_into().unwrap();
		let trie_b: TrieId = vec![0xBBu8; 24].try_into().unwrap();
		v4::Unchecked::<T>::insert_legacy_deletion_queue_item(0, trie_a);
		v4::Unchecked::<T>::insert_legacy_deletion_queue_item(1, trie_b);

		let first = v4::Unchecked::<T>::step_once(None).expect("a legacy entry");

		#[block]
		{
			let _ = v4::Unchecked::<T>::step_once(Some(first));
		}

		assert!(
			v4::Unchecked::<T>::has_deletion_queue_item(0) &&
				v4::Unchecked::<T>::has_deletion_queue_item(1),
			"both legacy entries rewritten into the new format",
		);
	}

	/// One iteration of v5 phase 1: move one `AccountInfoOf` row to its `Blake2_128Concat` key.
	///
	/// Seeds two rows of the largest encoded size and primes the cursor with the first, so the
	/// benched iteration takes the `next_key` path from a cursor.
	#[benchmark]
	fn v5_account_info_step() {
		use crate::migrations::v5;

		v5::Unchecked::<T>::clear();
		let value = vec![0u8; AccountInfo::<T>::max_encoded_len()];
		for byte in [0x41u8, 0x42u8] {
			v5::Unchecked::<T>::insert_account_info_before(H160::from([byte; 20]), &value);
		}
		let first = v5::Unchecked::<T>::step_once(None)
			.expect("the first key fits the cursor")
			.expect("a row is left to move");

		#[block]
		{
			let _ = v5::Unchecked::<T>::step_once(Some(first));
		}

		for byte in [0x41u8, 0x42u8] {
			assert!(v5::Unchecked::<T>::account_info_is_moved(H160::from([byte; 20])), "row moved");
		}
	}

	/// One iteration of v5 phase 2: move one `NativeDepositOf` row to its `Blake2_128Concat` key.
	///
	/// Seeds two rows of one holder and primes the cursor with the first, so the benched iteration
	/// takes the `next_key` path from a cursor.
	#[benchmark]
	fn v5_native_deposit_step() {
		use crate::migrations::v5;

		v5::Unchecked::<T>::clear();
		let holder: T::AccountId = account("holder", 0, 0);
		let value = vec![0u8; BalanceOf::<T>::max_encoded_len()];
		for i in 0..2 {
			v5::Unchecked::<T>::insert_native_deposit_before(
				&holder,
				&account("payer", i, 0),
				&value,
			);
		}
		let first = v5::Unchecked::<T>::step_once(Some(v5::Cursor::NativeDeposit(None)))
			.expect("the first key fits the cursor")
			.expect("a row is left to move");

		#[block]
		{
			let _ = v5::Unchecked::<T>::step_once(Some(first));
		}

		for i in 0..2 {
			let payer: T::AccountId = account("payer", i, 0);
			assert!(v5::Unchecked::<T>::native_deposit_is_moved(&holder, &payer), "row moved");
		}
	}

	/// One iteration of v6: add the provider and the consumer reference of the pallet to one
	/// contract account.
	///
	/// Seeds two contract rows in the layout of storage version 5 with the longest trie id, each
	/// account held by its existential deposit alone and without a consumer reference, so the
	/// benched row takes both references. Primes the cursor with the first, so the benched
	/// iteration takes the path from a cursor.
	#[benchmark]
	fn v6_account_info_step() -> Result<(), BenchmarkError> {
		use crate::migrations::v6;

		v6::Unchecked::<T>::clear();
		let addresses = [H160::from([0x41u8; 20]), H160::from([0x42u8; 20])];
		for address in addresses {
			v6::Unchecked::<T>::insert_contract_before(address);
			let account = T::AddressMapper::to_account_id(&address);
			T::Currency::mint_into(&account, Pallet::<T>::min_balance())?;
		}
		let first = v6::Unchecked::<T>::step_once(None)
			.map_err(|_| BenchmarkError::Stop("a row does not decode"))?
			.ok_or(BenchmarkError::Stop("no row to visit"))?;

		#[block]
		{
			let _ = v6::Unchecked::<T>::step_once(Some(first));
		}

		for address in addresses {
			let account = T::AddressMapper::to_account_id(&address);
			assert_eq!(frame_system::Pallet::<T>::providers(&account), 2, "provider added");
			assert_eq!(frame_system::Pallet::<T>::consumers(&account), 1, "consumer added");
		}
		Ok(())
	}

	/// Helper function to create a test signer for finalize_block benchmark
	fn create_test_signer<T: Config>() -> (T::AccountId, SigningKey, H160) {
		use hex_literal::hex;
		// dev::alith()
		let signer_account_id = hex!("f24FF3a9CF04c71Dbc94D0b566f7A27B94566cac");
		let signer_priv_key =
			hex!("5fb92d6e98884f76de468fa3f6278f8807c48bebc13595d45af5bdc4da702133");

		let signer_key = SigningKey::from_bytes(&signer_priv_key.into()).expect("valid key");

		let signer_address = H160::from_slice(&signer_account_id);
		let signer_caller = T::AddressMapper::to_fallback_account_id(&signer_address);

		(signer_caller, signer_key, signer_address)
	}

	/// Helper function to create and sign a transaction for finalize_block benchmark
	fn create_signed_transaction<T: Config>(
		signer_key: &SigningKey,
		target_address: H160,
		value: U256,
		input_data: Vec<u8>,
	) -> Vec<u8> {
		let unsigned_tx: TransactionUnsigned = TransactionLegacyUnsigned {
			to: Some(target_address),
			value,
			chain_id: Some(T::ChainId::get().into()),
			input: input_data.into(),
			..Default::default()
		}
		.into();

		let hashed_payload = sp_io::hashing::keccak_256(&unsigned_tx.unsigned_payload());
		let (signature, recovery_id) =
			signer_key.sign_prehash_recoverable(&hashed_payload).expect("signing success");

		let mut sig_bytes = [0u8; 65];
		sig_bytes[..64].copy_from_slice(&signature.to_bytes());
		sig_bytes[64] = recovery_id.to_byte();

		let signed_tx = unsigned_tx.with_signature(sig_bytes);

		signed_tx.signed_payload()
	}

	/// Helper function to generate common finalize_block benchmark setup
	fn setup_finalize_block_benchmark<T>()
	-> Result<(Contract<T>, BalanceOf<T>, U256, SigningKey, BlockNumberFor<T>), BenchmarkError>
	where
		BalanceOf<T>: Into<U256> + TryFrom<U256>,
		T: Config,
		MomentOf<T>: Into<U256>,
		<T as frame_system::Config>::Hash: frame_support::traits::IsType<H256>,
	{
		// Setup test signer
		let (signer_caller, signer_key, _signer_address) = create_test_signer::<T>();
		whitelist_account!(signer_caller);

		// Setup contract instance
		let instance =
			Contract::<T>::with_caller(signer_caller.clone(), VmBinaryModule::dummy(), vec![])?;
		let storage_deposit = default_deposit_limit::<T>();
		let value = Pallet::<T>::min_balance();
		let evm_value =
			Pallet::<T>::convert_native_to_evm(BalanceWithDust::new_unchecked::<T>(value, 0));

		// Setup block
		let current_block = BlockNumberFor::<T>::from(1u32);
		frame_system::Pallet::<T>::set_block_number(current_block);

		// Where `Deposit` mints through `fungibles` and the runtime mirrors balance changes as
		// logs, creating the contract above buffers one. Drop it, so these benchmarks measure the
		// transactions and logs they set up themselves and no synthetic transaction on top.
		Pallet::<T>::clear_outside_frame_logs();

		Ok((instance, storage_deposit, evm_value, signer_key, current_block))
	}

	/// Benchmark the `on_finalize` hook scaling with number of transactions.
	///
	/// This benchmark measures the marginal computational cost of adding transactions
	/// to a block during finalization, with fixed payload size to isolate transaction
	/// count scaling effects.
	///
	/// ## Parameters:
	/// - `n`: Number of transactions in the block (0-200)
	///
	/// ## Test Setup:
	/// - Creates `n` transactions with fixed 100-byte payloads
	/// - Pre-populates block builder storage with test data
	///
	/// ## Usage:
	/// Use this with `on_finalize_per_byte` to calculate total cost:
	/// `total_cost = base + (n × per_tx_cost) + (total_bytes × per_byte_cost)`
	#[benchmark(pov_mode = Measured)]
	fn on_finalize_per_transaction(n: Linear<0, 200>) -> Result<(), BenchmarkError> {
		let (instance, _storage_deposit, evm_value, signer_key, current_block) =
			setup_finalize_block_benchmark::<T>()?;

		// Fixed payload size to isolate transaction count effects
		let fixed_payload_size = 100usize;

		// Pre-populate InflightTransactions with n transactions of fixed size
		if n > 0 {
			// Initialize block
			let _ = Pallet::<T>::on_initialize(current_block);

			// Create input data of fixed size for consistent transaction payloads
			let input_data = vec![0x42u8; fixed_payload_size];
			let receipt_gas_info = ReceiptGasInfo {
				gas_used: U256::from(1_000_000),
				effective_gas_price: Pallet::<T>::evm_base_fee(),
			};

			for _ in 0..n {
				// Create real signed transaction with fixed-size input data
				let signed_transaction = create_signed_transaction::<T>(
					&signer_key,
					instance.address,
					evm_value,
					input_data.clone(),
				);

				// Store transaction
				let _ = block_storage::bench_with_ethereum_context(|| {
					let (encoded_logs, bloom) =
						block_storage::get_receipt_details::<T>().unwrap_or_default();

					let block_builder_ir = EthBlockBuilderIR::<T>::get();
					let mut block_builder = EthereumBlockBuilder::<T>::from_ir(block_builder_ir);

					block_builder.process_transaction(
						signed_transaction,
						true,
						receipt_gas_info.clone(),
						encoded_logs,
						bloom,
					);

					EthBlockBuilderIR::<T>::put(block_builder.to_ir());
				});
			}
		}

		#[block]
		{
			// Measure only the finalization cost with n transactions of fixed size
			let _ = Pallet::<T>::on_finalize(current_block);
		}

		// Verify transaction count
		assert_eq!(Pallet::<T>::eth_block().transactions.len(), n as usize);

		Ok(())
	}

	/// Benchmark the `on_finalize` hook scaling with transaction payload size.
	///
	/// This benchmark measures the marginal computational cost of processing
	/// larger transaction payloads during finalization, with fixed transaction count
	/// to isolate payload size scaling effects.
	///
	/// ## Parameters:
	/// - `d`: Payload size per transaction in bytes (0-1000)
	///
	/// ## Test Setup:
	/// - Creates 10 transactions with payload size `d`
	/// - Pre-populates block builder storage with test data
	///
	/// ## Usage:
	/// Use this with `on_finalize_per_transaction` to calculate total cost:
	/// `total_cost = base + (n × per_tx_cost) + (total_bytes × per_byte_cost)`
	#[benchmark(pov_mode = Measured)]
	fn on_finalize_per_transaction_data(d: Linear<0, 1000>) -> Result<(), BenchmarkError> {
		let (instance, _storage_deposit, evm_value, signer_key, current_block) =
			setup_finalize_block_benchmark::<T>()?;

		// Fixed transaction count to isolate payload size effects
		let fixed_tx_count = 10u32;

		// Initialize block
		let _ = Pallet::<T>::on_initialize(current_block);

		// Create input data of variable size p for realistic transaction payloads
		let input_data = vec![0x42u8; d as usize];
		let receipt_gas_info = ReceiptGasInfo {
			gas_used: U256::from(1_000_000),
			effective_gas_price: Pallet::<T>::evm_base_fee(),
		};

		for _ in 0..fixed_tx_count {
			// Create real signed transaction with variable-size input data
			let signed_transaction = create_signed_transaction::<T>(
				&signer_key,
				instance.address,
				evm_value,
				input_data.clone(),
			);

			// Store transaction
			let _ = block_storage::bench_with_ethereum_context(|| {
				let (encoded_logs, bloom) =
					block_storage::get_receipt_details::<T>().unwrap_or_default();

				let block_builder_ir = EthBlockBuilderIR::<T>::get();
				let mut block_builder = EthereumBlockBuilder::<T>::from_ir(block_builder_ir);

				block_builder.process_transaction(
					signed_transaction,
					true,
					receipt_gas_info.clone(),
					encoded_logs,
					bloom,
				);

				EthBlockBuilderIR::<T>::put(block_builder.to_ir());
			});
		}

		#[block]
		{
			// Measure only the finalization cost with fixed count, variable payload size
			let _ = Pallet::<T>::on_finalize(current_block);
		}

		// Verify transaction count
		assert_eq!(Pallet::<T>::eth_block().transactions.len(), fixed_tx_count as usize);

		Ok(())
	}

	/// Benchmark the `on_finalize` per-event costs.
	///
	/// This benchmark measures the computational cost of processing events
	/// within the finalization process, isolating the overhead of event count.
	/// Uses a single transaction with varying numbers of minimal events.
	///
	/// ## Parameters:
	/// - `e`: Number of events per transaction
	///
	/// ## Test Setup:
	/// - Creates 1 transaction with `e` ContractEmitted events
	/// - Each event contains minimal data (no topics, empty data field)
	///
	/// ## Usage:
	/// Measures the per-event processing overhead during finalization
	/// - Fixed cost: `on_finalize_per_event(0)` - baseline finalization cost
	/// - Per event: `on_finalize_per_event(e)` - linear scaling with event count
	#[benchmark(pov_mode = Measured)]
	fn on_finalize_per_event(e: Linear<0, 100>) -> Result<(), BenchmarkError> {
		let (instance, _storage_deposit, evm_value, signer_key, current_block) =
			setup_finalize_block_benchmark::<T>()?;

		// Create a single transaction with e events, each with minimal data
		let input_data = vec![0x42u8; 100];
		let signed_transaction = create_signed_transaction::<T>(
			&signer_key,
			instance.address,
			evm_value,
			input_data.clone(),
		);

		let receipt_gas_info = ReceiptGasInfo {
			gas_used: U256::from(1_000_000),
			effective_gas_price: Pallet::<T>::evm_base_fee(),
		};

		// Store transaction
		block_storage::bench_with_ethereum_context(|| -> Result<(), BenchmarkError> {
			// Captured inside the ethereum context, so each lands on the transaction's own receipt
			// — the path `on_finalize_block_per_event` is charged for on every `DepositEvent`. The
			// outside-of-frame drain is `outside_frame_log`'s, charged separately.
			for _ in 0..e {
				block_storage::capture_frame_log::<T>(&instance.address, &vec![], &vec![])?;
			}

			let (encoded_logs, bloom) =
				block_storage::get_receipt_details::<T>().unwrap_or_default();

			let block_builder_ir = EthBlockBuilderIR::<T>::get();
			let mut block_builder = EthereumBlockBuilder::<T>::from_ir(block_builder_ir);

			block_builder.process_transaction(
				signed_transaction,
				true,
				receipt_gas_info.clone(),
				encoded_logs,
				bloom,
			);

			EthBlockBuilderIR::<T>::put(block_builder.to_ir());
			Ok(())
		})?;

		#[block]
		{
			// Initialize block
			let _ = Pallet::<T>::on_initialize(current_block);

			// Measure the finalization cost with e events
			let _ = Pallet::<T>::on_finalize(current_block);
		}

		// The real transaction only: its `e` logs are on its own receipt, so no synthetic
		// transaction is built.
		assert_eq!(Pallet::<T>::eth_block().transactions.len(), 1);

		Ok(())
	}

	/// ## Test Setup:
	/// - Creates 1 transaction with 1 ContractEmitted event
	/// - Event contains `d` total bytes of data across data field and topics, topics first: up to
	///   `limits::NUM_EVENT_TOPICS` full 32-byte topics, the remaining bytes in the data field
	///
	/// ## Usage:
	/// Measures the per-byte event data processing overhead during finalization
	/// - Fixed cost: `on_finalize_per_event_data(0)` - baseline cost with empty event
	/// - Per byte: `on_finalize_per_event_data(d)` - linear scaling with data size
	#[benchmark(pov_mode = Measured)]
	fn on_finalize_per_event_data(d: Linear<0, 16384>) -> Result<(), BenchmarkError> {
		let (instance, _storage_deposit, evm_value, signer_key, current_block) =
			setup_finalize_block_benchmark::<T>()?;

		// Create a single transaction with one event containing d bytes of data
		let input_data = vec![0x42u8; 100];
		let signed_transaction = create_signed_transaction::<T>(
			&signer_key,
			instance.address,
			evm_value,
			input_data.clone(),
		);

		let receipt_gas_info = ReceiptGasInfo {
			gas_used: U256::from(1_000_000),
			effective_gas_price: Pallet::<T>::evm_base_fee(),
		};

		let d: usize = d.saturated_into();
		let max_topics: usize = limits::NUM_EVENT_TOPICS.saturated_into();
		let num_topics = max_topics.min(d / H256::len_bytes());
		let topics: Vec<H256> = (0..num_topics)
			.map(|index| H256::from_low_u64_be(index.saturated_into()))
			.collect();
		let event_data = vec![0x42u8; d - num_topics * H256::len_bytes()];

		// Store transaction
		block_storage::bench_with_ethereum_context(|| -> Result<(), BenchmarkError> {
			// Captured inside the ethereum context, so the log lands on the transaction's own
			// receipt — the path `on_finalize_block_per_event` is charged for on every
			// `DepositEvent`. The outside-of-frame drain is `outside_frame_log`'s, charged
			// separately.
			block_storage::capture_frame_log::<T>(&instance.address, &event_data, &topics)?;

			let (encoded_logs, bloom) =
				block_storage::get_receipt_details::<T>().unwrap_or_default();

			let block_builder_ir = EthBlockBuilderIR::<T>::get();
			let mut block_builder = EthereumBlockBuilder::<T>::from_ir(block_builder_ir);

			block_builder.process_transaction(
				signed_transaction,
				true,
				receipt_gas_info,
				encoded_logs,
				bloom,
			);

			EthBlockBuilderIR::<T>::put(block_builder.to_ir());
			Ok(())
		})?;

		#[block]
		{
			// Initialize block
			let _ = Pallet::<T>::on_initialize(current_block);

			// Measure the finalization cost with d bytes of event data
			let _ = Pallet::<T>::on_finalize(current_block);
		}

		// The real transaction only: its log is on its own receipt, so no synthetic transaction is
		// built.
		assert_eq!(Pallet::<T>::eth_block().transactions.len(), 1);

		Ok(())
	}

	/// Benchmark the `on_finalize` drain of `n` buffered outside-of-frame logs: taking the buffer
	/// and folding each log into the synthetic transaction's receipt (RLP + bloom).
	///
	/// `pov_mode = Measured` because the block builder's storage is unbounded. The buffer itself is
	/// whitelisted, so the marginal carries no proof size; a log's proof charge is its entry's
	/// bytes, registered where it is buffered. The append is in the emitting pallet's weight, see
	/// `buffer_outside_frame_log`.
	///
	/// Each log is empty (no topics, no data), so the slope is the per-log cost alone, as in
	/// `on_finalize_per_event`. The per-topic cost is `outside_frame_log_topics`'s and the per-byte
	/// cost `outside_frame_log_data`'s.
	#[benchmark(pov_mode = Measured)]
	fn outside_frame_log(n: Linear<0, 100>) -> Result<(), BenchmarkError> {
		let (instance, _storage_deposit, _evm_value, _signer_key, current_block) =
			setup_finalize_block_benchmark::<T>()?;

		// Realistic order: `on_initialize` runs before the block's extrinsics buffer any logs.
		let _ = Pallet::<T>::on_initialize(current_block);

		// Appended straight into the buffer, past the cap: the drain is what is measured, and a
		// runtime that keeps the buffer off still needs its weight.
		for _ in 0..n {
			Pallet::<T>::bench_buffer_outside_frame_log(instance.address, vec![], vec![]);
		}

		#[block]
		{
			let _ = Pallet::<T>::on_finalize(current_block);
		}

		// Only the synthetic transaction, and only when at least one log was buffered.
		assert_eq!(Pallet::<T>::eth_block().transactions.len(), (n > 0) as usize);

		Ok(())
	}

	/// Benchmark the `on_finalize` drain of one buffered outside-of-frame log with `t` topics and
	/// no data: the `OutsideFrameLogs::take` reads the topics back, the RLP encoding folds them
	/// into the synthetic transaction's receipt, and the bloom accrual hashes each of them once.
	///
	/// Topics and data are measured in separate benchmarks because a benchmark with both components
	/// varies one while holding the other at its maximum: the per-topic cost would be measured on
	/// top of the full data and fitted away. Pairs with `outside_frame_log` and
	/// `outside_frame_log_data`; together they give `OnFinalizeBlockParts::per_outside_frame_log`
	/// its per-log, per-topic and per-byte marginals.
	#[benchmark(pov_mode = Measured)]
	fn outside_frame_log_topics(
		t: Linear<0, { limits::NUM_EVENT_TOPICS }>,
	) -> Result<(), BenchmarkError> {
		let (instance, _storage_deposit, _evm_value, _signer_key, current_block) =
			setup_finalize_block_benchmark::<T>()?;

		let _ = Pallet::<T>::on_initialize(current_block);

		let topics = (0..t).map(|index| H256::from_low_u64_be(index.into())).collect();
		Pallet::<T>::bench_buffer_outside_frame_log(instance.address, topics, vec![]);

		#[block]
		{
			let _ = Pallet::<T>::on_finalize(current_block);
		}

		assert_eq!(Pallet::<T>::eth_block().transactions.len(), 1);

		Ok(())
	}

	/// Benchmark the `on_finalize` drain of one buffered outside-of-frame log with no topics and
	/// `d` bytes of data: the `OutsideFrameLogs::take` scales with the value it reads back, and so
	/// does the RLP encoding that folds it into the synthetic transaction's receipt.
	///
	/// `d` goes up to what a contract can emit. The per-topic cost is `outside_frame_log_topics`'s.
	#[benchmark(pov_mode = Measured)]
	fn outside_frame_log_data(d: Linear<0, { limits::EVENT_BYTES }>) -> Result<(), BenchmarkError> {
		let (instance, _storage_deposit, _evm_value, _signer_key, current_block) =
			setup_finalize_block_benchmark::<T>()?;

		let _ = Pallet::<T>::on_initialize(current_block);

		let data = vec![0x42u8; d.saturated_into()];
		Pallet::<T>::bench_buffer_outside_frame_log(instance.address, vec![], data);

		#[block]
		{
			let _ = Pallet::<T>::on_finalize(current_block);
		}

		assert_eq!(Pallet::<T>::eth_block().transactions.len(), 1);

		Ok(())
	}

	impl_benchmark_test_suite!(
		Contracts,
		crate::tests::ExtBuilder::default().build(),
		crate::tests::Test,
	);
}
