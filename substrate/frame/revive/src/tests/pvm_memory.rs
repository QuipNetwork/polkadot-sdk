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

//! Tests for the memory of a PVM frame: it is allocated in full when the frame starts, and the
//! caller of the frame is charged for that.
//!
//! The callees are PolkaVM programs built here. The fixture build compiles every Solidity
//! contract with the same heap and stack size, so a fixture cannot choose the sizes of the
//! read-write data and the stack that its code declares, which is what these tests vary. Their
//! callers are the Solidity fixtures `Caller` and `CallEach` on both backends. Only the caller
//! that instantiates is built here too: it starts the constructor of code it gets by its hash.

use crate::{
	BalanceOf, Code, Config, Error, H160, TransactionLimits, Weight,
	evm::fees::InfoT,
	limits,
	metering::slope,
	test_utils::{ALICE, deposit_limit},
	tests::{ExtBuilder, Test, builder},
	vm::pvm_memory_weight,
	weights::WeightInfo,
};
use alloy_core::sol_types::SolCall;
use frame_support::traits::fungible::Mutate;
use pallet_revive_fixtures::{CallEach, Caller, FixtureType, compile_module_with_type};
use polkavm_common::{
	abi::{MemoryMap, MemoryMapBuilder},
	program::{Instruction, InstructionSetKind, Reg},
	writer::ProgramBlobBuilder,
};
use revm::interpreter::gas::CALL_STIPEND;
use sp_core::H256;
use sp_io::hashing::keccak_256;
use sp_runtime::SaturatedConversion;
use test_case::test_case;

/// Pages of read-write data and of stack that a contract declares.
#[derive(Clone, Copy)]
struct Memory {
	rw_data_pages: u32,
	stack_pages: u32,
}

impl Memory {
	/// Little memory. Its sizes take as many bytes in a program as those of [`Self::LARGE`].
	const SMALL: Self = Self { rw_data_pages: 4, stack_pages: 4 };

	/// About the most memory the upload check admits: 1 MiB and 480 KiB.
	const LARGE: Self = Self { rw_data_pages: 256, stack_pages: 120 };

	/// What a contract compiled by resolc with the default heap and stack size declares.
	const RESOLC: Self = Self { rw_data_pages: 33, stack_pages: 32 };

	fn rw_data_size(self) -> u32 {
		self.rw_data_pages * limits::PAGE_SIZE
	}

	fn stack_size(self) -> u32 {
		self.stack_pages * limits::PAGE_SIZE
	}

	/// Where the interpreter puts this memory.
	fn map(self) -> MemoryMap {
		MemoryMapBuilder::new(limits::PAGE_SIZE)
			.rw_data_size(self.rw_data_size())
			.stack_size(self.stack_size())
			.build()
			.unwrap()
	}

	/// The weight a frame's caller is charged for this memory.
	fn weight(self) -> Weight {
		pvm_memory_weight(self.rw_data_size(), 0, self.stack_size())
	}

	/// What a frame with [`Self::LARGE`] memory is charged more than one with [`Self::SMALL`].
	fn large_over_small() -> Weight {
		let difference = Self::LARGE.weight().saturating_sub(Self::SMALL.weight());
		assert!(difference.ref_time() > 0);
		assert_eq!(difference.proof_size(), 0);
		difference
	}

	/// A program that declares this memory, with `call` as the code of its `call` export.
	///
	/// The `deploy` export returns at once. The code is one basic block and must end it.
	fn program(self, imports: &[&[u8]], call: &[Instruction]) -> ProgramBlobBuilder {
		let mut code = vec![Instruction::jump_indirect(Reg::RA.into(), 0)];
		code.extend_from_slice(call);
		let mut builder = ProgramBlobBuilder::new(InstructionSetKind::ReviveV1);
		builder.set_rw_data_size(self.rw_data_size());
		builder.set_stack_size(self.stack_size());
		imports.iter().for_each(|import| builder.add_import(import));
		builder.set_code(&code, &[]);
		builder.add_export_by_basic_block(0, b"deploy");
		builder.add_export_by_basic_block(1, b"call");
		builder
	}

	/// A contract that declares this memory and returns at once from both exports.
	///
	/// The code is the same for every memory, so two such contracts differ only in what they
	/// declare.
	fn contract(self) -> Vec<u8> {
		self.program(&[], &[Instruction::jump_indirect(Reg::RA.into(), 0)])
			.into_vec()
			.unwrap()
	}

	/// A contract that declares this memory and returns `len` bytes of it from `address`.
	///
	/// The code gives the read-write data the initial contents `rw_data`, and the read-write
	/// data is declared as `rw_data_size` bytes instead of whole pages.
	fn contract_returning(
		self,
		rw_data_size: u32,
		rw_data: Vec<u8>,
		address: u32,
		len: u32,
	) -> Vec<u8> {
		assert_eq!(rw_data_size.div_ceil(limits::PAGE_SIZE), self.rw_data_pages);
		let reg = |reg: Reg| reg.into();
		let mut builder = self.program(
			&[b"seal_return"],
			&[
				Instruction::load_imm64(reg(Reg::A0), 0),
				Instruction::load_imm64(reg(Reg::A1), address.into()),
				Instruction::load_imm64(reg(Reg::A2), len.into()),
				Instruction::ecalli(0),
				Instruction::trap,
			],
		);
		builder.set_rw_data_size(rw_data_size);
		builder.set_rw_data(rw_data);
		builder.into_vec().unwrap()
	}
}

/// A contract that instantiates the code with the hash in its call data `count` times, and traps
/// unless every one succeeds.
fn instantiator(count: u32) -> Vec<u8> {
	// A deposit limit of `U256::MAX`, then a value of zero.
	let mut ro_data = vec![0xff; 32];
	ro_data.extend([0; 32]);
	let map = MemoryMapBuilder::new(limits::PAGE_SIZE)
		.ro_data_size(64)
		.rw_data_size(32)
		.build()
		.unwrap();
	let deposit_ptr = u64::from(map.ro_data_address());
	let value_ptr = deposit_ptr + 32;
	// The call data is copied here.
	let code_hash_ptr = u64::from(map.rw_data_address());
	// The input is the code hash alone. Neither the address nor a salt is passed.
	let args = [
		u64::MAX,
		u64::MAX,
		(deposit_ptr << 32) | value_ptr,
		(32 << 32) | code_hash_ptr,
		u64::MAX,
		u64::MAX,
	];

	const LOOP: u32 = 2;
	const TRAP: u32 = 5;
	let reg = |reg: Reg| reg.into();
	let mut code = vec![
		// Block 0, the `deploy` export.
		Instruction::jump_indirect(reg(Reg::RA), 0),
		// Block 1, the `call` export.
		Instruction::load_imm64(reg(Reg::A0), code_hash_ptr),
		Instruction::load_imm64(reg(Reg::A1), 32),
		Instruction::load_imm64(reg(Reg::A2), 0),
		Instruction::ecalli(0),
		Instruction::load_imm64(reg(Reg::S0), count.into()),
		Instruction::fallthrough,
	];
	// Block 2, `LOOP`.
	code.extend(
		Reg::ARG_REGS
			.into_iter()
			.zip(args)
			.map(|(arg, value)| Instruction::load_imm64(reg(arg), value)),
	);
	code.extend([
		Instruction::ecalli(1),
		Instruction::branch_not_eq_imm(reg(Reg::A0), 0, TRAP),
		// Block 3.
		Instruction::add_imm_64(reg(Reg::S0), reg(Reg::S0), -1),
		Instruction::branch_not_eq_imm(reg(Reg::S0), 0, LOOP),
		// Block 4.
		Instruction::jump_indirect(reg(Reg::RA), 0),
		// Block 5, `TRAP`.
		Instruction::trap,
	]);

	let mut builder = ProgramBlobBuilder::new(InstructionSetKind::ReviveV1);
	builder.set_ro_data_size(64);
	builder.set_ro_data(ro_data);
	builder.set_rw_data_size(32);
	builder.add_import(b"call_data_copy");
	builder.add_import(b"instantiate");
	builder.set_code(&code, &[]);
	builder.add_export_by_basic_block(0, b"deploy");
	builder.add_export_by_basic_block(1, b"call");
	builder.into_vec().unwrap()
}

/// The call data that has `Caller` call `callee` with no value, no data and the gas limit `gas`.
fn call(callee: H160, gas: u64) -> Vec<u8> {
	Caller::normalCall { _callee: callee.0.into(), _value: 0, _data: Vec::new().into(), _gas: gas }
		.abi_encode()
}

/// The call data that has `Caller` delegate call `callee` with no data.
fn delegate_call(callee: H160) -> Vec<u8> {
	Caller::delegateCall { _callee: callee.0.into(), _data: Vec::new().into(), _gas: u64::MAX }
		.abi_encode()
}

/// The call data that has `CallEach` call `target` with `data`, `count` times.
fn each(target: H160, data: Vec<u8>, count: usize) -> Vec<u8> {
	CallEach::callEachCall { targets: vec![target.0.into(); count], data: vec![data.into(); count] }
		.abi_encode()
}

/// The Ethereum gas that pays for `weight`.
fn gas_of(weight: Weight) -> u64 {
	let gas_scale: BalanceOf<Test> = <Test as Config>::GasScale::get().into();
	(<Test as Config>::FeeInfo::weight_to_fee(&weight) / gas_scale).saturated_into()
}

/// Instantiates `code` and returns the address of the contract.
fn deploy(code: Vec<u8>) -> H160 {
	// The salt keeps the addresses of two contracts with the same deployer apart.
	let salt = keccak_256(&code);
	builder::bare_instantiate(Code::Upload(code))
		.salt(Some(salt))
		.build_and_unwrap_contract()
		.addr
}

/// Instantiates the Solidity fixture `name` compiled for `fixture_type`.
fn deploy_fixture(name: &str, fixture_type: FixtureType) -> H160 {
	deploy(compile_module_with_type(name, fixture_type).unwrap().0)
}

/// Instantiates a contract with [`Memory::SMALL`] and one with [`Memory::LARGE`].
fn deploy_small_and_large() -> (H160, H160) {
	let (small, large) = (Memory::SMALL.contract(), Memory::LARGE.contract());
	// With the same length, loading the code costs the same.
	assert_eq!(small.len(), large.len());
	(deploy(small), deploy(large))
}

/// Calls `dest` with `data` and returns the weight the transaction consumed.
fn call_weight(dest: H160, data: &[u8]) -> Weight {
	let outcome = builder::bare_call(dest).data(data.to_vec()).build();
	assert!(outcome.result.is_ok_and(|output| !output.did_revert()));
	outcome.weight_consumed
}

/// Has `caller`, a `Caller`, make the call in `data` and returns the weight the transaction
/// consumed. The call that `Caller` makes must succeed.
fn call_weight_through(caller: H160, data: &[u8]) -> Weight {
	let outcome = builder::bare_call(caller).data(data.to_vec()).build();
	let output = outcome.result.unwrap();
	assert!(!output.did_revert());
	// `normal` and `delegate` return the same types.
	assert!(Caller::normalCall::abi_decode_returns(&output.data).unwrap().success);
	outcome.weight_consumed
}

fn run(test: impl FnOnce()) {
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000_000_000_000);
		test()
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn call_charges_the_caller_for_the_memory_of_the_callee(caller_type: FixtureType) {
	run(|| {
		let (small, large) = deploy_small_and_large();
		let caller = deploy_fixture("Caller", caller_type);
		let call_each = deploy_fixture("CallEach", caller_type);

		// The first call of a transaction to a contract is cold.
		let cold = call_weight_through(caller, &call(large, u64::MAX))
			.saturating_sub(call_weight_through(caller, &call(small, u64::MAX)));
		assert_eq!(cold, Memory::large_over_small());

		// Every further call is hot, and is charged for the memory again.
		let calls = |callee: H160| each(caller, call(callee, u64::MAX), 51);
		let cold_and_hot = call_weight(call_each, &calls(large))
			.saturating_sub(call_weight(call_each, &calls(small)));
		assert_eq!(cold_and_hot, Memory::large_over_small().saturating_mul(51));
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn delegate_call_charges_the_caller_for_the_memory_of_the_callee(caller_type: FixtureType) {
	run(|| {
		let (small, large) = deploy_small_and_large();
		let caller = deploy_fixture("Caller", caller_type);
		let call_each = deploy_fixture("CallEach", caller_type);

		let cold = call_weight_through(caller, &delegate_call(large))
			.saturating_sub(call_weight_through(caller, &delegate_call(small)));
		assert_eq!(cold, Memory::large_over_small());

		let calls = |callee: H160| each(caller, delegate_call(callee), 51);
		let cold_and_hot = call_weight(call_each, &calls(large))
			.saturating_sub(call_weight(call_each, &calls(small)));
		assert_eq!(cold_and_hot, Memory::large_over_small().saturating_mul(51));
	});
}

#[test]
fn instantiate_charges_the_caller_for_the_memory_of_the_constructor() {
	run(|| {
		let (small, large) = (Memory::SMALL.contract(), Memory::LARGE.contract());
		let (small_hash, large_hash) = (keccak_256(&small), keccak_256(&large));
		deploy(small);
		deploy(large);

		let large_over_small = |count: u32| {
			let instantiator = deploy(instantiator(count));
			call_weight(instantiator, &large_hash)
				.saturating_sub(call_weight(instantiator, &small_hash))
		};
		assert_eq!(large_over_small(1), Memory::large_over_small());
		assert_eq!(large_over_small(3), Memory::large_over_small().saturating_mul(3));
	});
}

#[test]
fn transaction_is_charged_for_the_memory_of_its_first_frame() {
	run(|| {
		// The constructor of a contract the transaction uploads.
		let instantiate_weight = |code: Code, salt: u8| {
			let outcome = builder::bare_instantiate(code).salt(Some([salt; 32])).build();
			assert!(outcome.result.is_ok_and(|output| !output.result.did_revert()));
			outcome.weight_consumed
		};
		let (small, large) = (Memory::SMALL.contract(), Memory::LARGE.contract());
		assert_eq!(small.len(), large.len());
		let (small_hash, large_hash) = (H256(keccak_256(&small)), H256(keccak_256(&large)));
		let uploaded = instantiate_weight(Code::Upload(large), 1)
			.saturating_sub(instantiate_weight(Code::Upload(small), 1));
		assert_eq!(uploaded, Memory::large_over_small());

		// The constructor of code that is on chain.
		let existing = instantiate_weight(Code::Existing(large_hash), 2)
			.saturating_sub(instantiate_weight(Code::Existing(small_hash), 2));
		assert_eq!(existing, Memory::large_over_small());

		// A call.
		let (small, large) = deploy_small_and_large();
		let called = call_weight(large, &[]).saturating_sub(call_weight(small, &[]));
		assert_eq!(called, Memory::large_over_small());
	});
}

#[test]
fn frame_is_charged_for_the_pages_its_code_declares() {
	run(|| {
		// Both contracts get a buffer of 64 pages for their read-write data from the
		// interpreter, which rounds to powers of two. The charge is for the pages that are
		// zeroed, which are the declared ones.
		let (resolc, rounded) = (Memory::RESOLC, Memory { rw_data_pages: 64, ..Memory::RESOLC });
		let (resolc_code, rounded_code) = (resolc.contract(), rounded.contract());
		assert_eq!(resolc_code.len(), rounded_code.len());
		let more_pages = rounded.weight().saturating_sub(resolc.weight());
		assert!(more_pages.ref_time() > 0);

		let (resolc, rounded) = (deploy(resolc_code), deploy(rounded_code));
		assert_eq!(call_weight(rounded, &[]).saturating_sub(call_weight(resolc, &[])), more_pages);
	});
}

#[test]
fn frame_is_charged_for_the_initial_data_its_memory_is_filled_with() {
	run(|| {
		// Two contracts of the same length that declare the same memory. One has initial
		// contents for 33 of its 64 pages of read-write data, which the interpreter copies from
		// the code. The other one has these bytes as read-only data, which is not copied, and
		// its read-write data is zeroed.
		let memory = Memory { rw_data_pages: 64, ..Memory::RESOLC };
		let initial_len = 32 * limits::PAGE_SIZE + 1;
		let ret = [Instruction::jump_indirect(Reg::RA.into(), 0)];
		let mut copied = memory.program(&[], &ret);
		copied.set_ro_data_size(initial_len);
		copied.set_rw_data(vec![1; initial_len as usize]);
		let mut zeroed = memory.program(&[], &ret);
		zeroed.set_ro_data_size(initial_len);
		zeroed.set_ro_data(vec![1; initial_len as usize]);
		let (copied, zeroed) = (copied.into_vec().unwrap(), zeroed.into_vec().unwrap());
		assert_eq!(copied.len(), zeroed.len());

		let with_initial_data =
			pvm_memory_weight(memory.rw_data_size(), initial_len, memory.stack_size());
		assert_ne!(with_initial_data, memory.weight());
		let (copied, zeroed) = (deploy(copied), deploy(zeroed));
		assert_eq!(
			call_weight(copied, &[]).saturating_add(memory.weight()),
			call_weight(zeroed, &[]).saturating_add(with_initial_data),
		);
	});
}

#[test]
fn frame_is_charged_the_benchmark_for_a_zeroed_page() {
	run(|| {
		let per_page = |weight_of: fn(u32) -> Weight| slope(weight_of, 1);
		let rw_data_page = per_page(<Test as Config>::WeightInfo::pvm_memory_rw_data_per_page);
		let stack_page = per_page(<Test as Config>::WeightInfo::pvm_memory_stack_per_page);
		assert!(rw_data_page.ref_time() > 0 && stack_page.ref_time() > 0);

		// Contracts of the same length that differ in the pages they declare. Neither has
		// initial contents, so all of their memory is zeroed.
		let base = Memory::SMALL;
		let more_rw_data = Memory { rw_data_pages: base.rw_data_pages + 7, ..base };
		let more_stack = Memory { stack_pages: base.stack_pages + 5, ..base };
		let (base, more_rw_data, more_stack) =
			(base.contract(), more_rw_data.contract(), more_stack.contract());
		assert!(base.len() == more_rw_data.len() && base.len() == more_stack.len());

		let base = call_weight(deploy(base), &[]);
		assert_eq!(
			call_weight(deploy(more_rw_data), &[]).saturating_sub(base),
			rw_data_page.saturating_mul(7),
		);
		assert_eq!(
			call_weight(deploy(more_stack), &[]).saturating_sub(base),
			stack_page.saturating_mul(5),
		);
	});
}

#[test]
fn frame_is_not_created_when_its_memory_cannot_be_paid() {
	run(|| {
		let (small, large) = deploy_small_and_large();

		// The limit pays for the call of the small contract and, on top of it, for half of the
		// memory of the large one.
		let small_weight = call_weight(small, &[]);
		let weight_limit = small_weight.saturating_add(Memory::LARGE.weight().saturating_div(2));
		let call = |dest: H160| {
			builder::bare_call(dest)
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit,
					deposit_limit: deposit_limit::<Test>(),
				})
				.build()
		};

		assert!(call(small).result.is_ok_and(|output| !output.did_revert()));
		let outcome = call(large);
		assert_eq!(outcome.result, Err(Error::<Test>::OutOfGas.into()));
		// The charge that failed is not taken, and the contract did not run: less is consumed
		// than by the call of the small contract.
		assert!(outcome.weight_consumed.ref_time() < small_weight.ref_time());
	});
}

#[test_case(FixtureType::Resolc)]
fn frame_is_not_created_when_its_caller_cannot_pay_for_its_memory(caller_type: FixtureType) {
	run(|| {
		let (small, large) = deploy_small_and_large();
		let caller = deploy_fixture("Caller", caller_type);

		// The limit pays for the call of the small contract through the caller and, on top of
		// it, for half of the memory of the large one.
		let small_weight = call_weight_through(caller, &call(small, u64::MAX));
		let weight_limit = small_weight.saturating_add(Memory::LARGE.weight().saturating_div(2));
		let call_with_limit = |callee: H160| {
			builder::bare_call(caller)
				.data(call(callee, u64::MAX))
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit,
					deposit_limit: deposit_limit::<Test>(),
				})
				.build()
		};

		assert!(call_with_limit(small).result.is_ok_and(|output| !output.did_revert()));
		// The frame of the caller is charged for the memory of its callee and cannot pay. A PVM
		// caller fails itself instead of seeing a failed call.
		assert_eq!(call_with_limit(large).result, Err(Error::<Test>::OutOfGas.into()));
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn callee_with_less_gas_than_its_memory_costs_runs(caller_type: FixtureType) {
	run(|| {
		let (small, large) = deploy_small_and_large();
		let caller = deploy_fixture("Caller", caller_type);

		// The callee may use a fraction of what its memory costs. The charge does not come out
		// of that limit, so the call succeeds and the caller pays for the memory.
		let gas = gas_of(Memory::LARGE.weight().saturating_div(8));
		assert!(gas > 0);
		let limited = call_weight_through(caller, &call(large, gas))
			.saturating_sub(call_weight_through(caller, &call(small, gas)));
		assert_eq!(limited, Memory::large_over_small());
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn callee_with_only_the_call_stipend_runs(caller_type: FixtureType) {
	run(|| {
		let (small, large) = deploy_small_and_large();
		let caller = deploy_fixture("Caller", caller_type);

		// A call with 2300 gas and no value has the shape of a Solidity `transfer` or `send`:
		// the callee gets the call stipend and nothing else.
		let with_stipend = call_weight_through(caller, &call(large, CALL_STIPEND))
			.saturating_sub(call_weight_through(caller, &call(small, CALL_STIPEND)));
		assert_eq!(with_stipend, Memory::large_over_small());
	});
}

#[test]
fn memory_starts_as_the_initial_data_of_the_code_and_zero() {
	run(|| {
		let page = limits::PAGE_SIZE;
		let memory = Memory { rw_data_pages: 3, stack_pages: 2 };
		let map = memory.map();
		// No byte of the initial contents is zero, the last one included.
		let initial = |len: u32| (0..len).map(|i| (i % 251) as u8 + 1).collect::<Vec<_>>();
		let returned =
			|code: Vec<u8>| builder::bare_call(deploy(code)).build_and_unwrap_result().data;

		for (rw_data_size, initial_len) in [
			// The initial contents fill the read-write data to its last byte.
			(3 * page, 3 * page),
			// The same for a size that is not whole pages. The rest of the last page is zero.
			(2 * page + 100, 2 * page + 100),
			(3 * page, page + 7),
			(3 * page, 1),
			(3 * page, 0),
		] {
			let rw_data = map.rw_data_range();
			let code = memory.contract_returning(
				rw_data_size,
				initial(initial_len),
				rw_data.start,
				3 * page,
			);
			let mut expected = initial(initial_len);
			expected.resize(rw_data.len(), 0);
			assert_eq!(
				returned(code),
				expected,
				"rw_data_size = {rw_data_size}, initial_len = {initial_len}"
			);
		}

		let stack = map.stack_range();
		let code = memory.contract_returning(3 * page, initial(3 * page), stack.start, 2 * page);
		assert_eq!(returned(code), vec![0; stack.len()]);
	});
}
