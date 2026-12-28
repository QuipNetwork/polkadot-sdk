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

//! The pallet-revive PVM specific integration test suite.

use super::{
	precompiles,
	precompiles::{INoInfo, NoInfo},
};
use crate::{
	AccountInfo, AccountInfoOf, BalanceWithDust, Code, CodeRejection, Config, ContractInfo,
	DebugSettings, DeletionQueue, DeletionQueueCounter, Error, ExecConfig, HoldReason,
	NativeDepositOf, Origin, Pallet, StorageDeposit,
	address::{AddressMapper, create1, create2},
	assert_refcount, assert_return_code,
	evm::{CallTrace, CallTracer, CallType, fees::InfoT},
	limits,
	metering::TransactionLimits,
	precompiles::alloy::sol_types::{
		SolType,
		sol_data::{Bool, FixedBytes},
	},
	storage::{DeletionQueueManager, WriteOutcome},
	test_utils::{WEIGHT_LIMIT, builder::Contract},
	tests::{
		Balances, Contracts, DEPOSIT_PER_BYTE, DepositPerByte, DepositPerItem, ExtBuilder,
		InstantiateAccount, RuntimeCall, RuntimeEvent, RuntimeOrigin, System, Test, UploadAccount,
		builder, initialize_block, test_utils::*, *,
	},
	tracing::trace,
	weights::WeightInfo,
};
use assert_matches::assert_matches;
use codec::Encode;
use frame_support::{
	assert_err, assert_err_ignore_postinfo, assert_noop, assert_ok,
	storage::child,
	traits::{
		OnIdle, OnInitialize,
		fungible::{Balanced, BalancedHold, Inspect, Mutate},
		tokens::Preservation,
	},
	weights::{Weight, WeightMeter},
};
use frame_system::{EventRecord, Phase};
use pallet_revive_fixtures::compile_module;
use pallet_revive_types::runtime_api::*;
use pallet_revive_uapi::{ReturnErrorCode as RuntimeReturnCode, ReturnFlags};
use pretty_assertions::{assert_eq, assert_ne};
use sp_core::U256;
use sp_io::hashing::blake2_256;
use sp_runtime::{
	AccountId32, BoundedVec, DispatchError, SaturatedConversion, TokenError, testing::H256,
};

#[test]
fn eth_call_transfer_with_dust_works() {
	let (binary, _) = compile_module("dummy").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(binary)).build_and_unwrap_contract();

		// Pot must also cover the worst-case EIP-7702 authorization weight that eth_call
		// reserves pre-dispatch even for an empty authorization list.
		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(
			100_000_000_000,
		));

		let balance =
			Pallet::<Test>::convert_native_to_evm(BalanceWithDust::new_unchecked::<Test>(100, 10));
		assert_ok!(
			builder::eth_call(addr)
				.origin(Origin::EthTransaction(ALICE).into())
				.value(balance)
				.build()
		);

		assert_eq!(Pallet::<Test>::evm_balance(&addr), balance);
	});
}

#[test]
fn set_evm_balance_for_eoa_works() {
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let native_with_dust = BalanceWithDust::new_unchecked::<Test>(100, 10);
		let evm_balance = Pallet::<Test>::convert_native_to_evm(native_with_dust);
		let _ = Pallet::<Test>::set_evm_balance(&ALICE_ADDR, evm_balance);

		assert_eq!(Pallet::<Test>::evm_balance(&ALICE_ADDR), evm_balance);
	});
}

#[test]
fn set_evm_balance_works() {
	let (binary, _) = compile_module("dummy").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(binary)).build_and_unwrap_contract();
		let native_with_dust = BalanceWithDust::new_unchecked::<Test>(100, 10);
		let evm_value = Pallet::<Test>::convert_native_to_evm(native_with_dust);

		assert_ok!(Pallet::<Test>::set_evm_balance(&addr, evm_value));

		assert_eq!(Pallet::<Test>::evm_balance(&addr), evm_value);
	});
}

#[test]
fn contract_call_transfer_with_dust_works() {
	let (binary_caller, _code_hash_caller) = compile_module("call_with_value").unwrap();
	let (binary_callee, _code_hash_callee) = compile_module("dummy").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let Contract { addr: addr_caller, .. } =
			builder::bare_instantiate(Code::Upload(binary_caller))
				.native_value(200)
				.build_and_unwrap_contract();
		let Contract { addr: addr_callee, .. } =
			builder::bare_instantiate(Code::Upload(binary_callee)).build_and_unwrap_contract();

		let balance =
			Pallet::<Test>::convert_native_to_evm(BalanceWithDust::new_unchecked::<Test>(100, 10));
		assert_ok!(builder::call(addr_caller).data((balance, addr_callee).encode()).build());

		assert_eq!(Pallet::<Test>::evm_balance(&addr_callee), balance);
	});
}

#[test]
fn deposit_limit_enforced_on_plain_transfer() {
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let _ = <Test as Config>::Currency::set_balance(&BOB, 1_000_000);

		// sending balance to a new account should fail when the limit is lower than the ed
		let result = builder::bare_call(CHARLIE_ADDR)
			.native_value(1)
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit: 190,
			})
			.build();
		assert_err!(result.result, <Error<Test>>::StorageDepositLimitExhausted);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(get_balance(&CHARLIE), 0);

		// works when the account is prefunded
		let result = builder::bare_call(BOB_ADDR)
			.native_value(1)
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: Default::default(),
				deposit_limit: 0,
			})
			.build();
		assert_ok!(result.result);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(0));
		assert_eq!(get_balance(&BOB), 1_000_001);

		// also works allowing enough deposit
		let result = builder::bare_call(CHARLIE_ADDR)
			.native_value(1)
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit: 200,
			})
			.build();
		assert_ok!(result.result);
		assert_eq!(result.storage_deposit, StorageDeposit::Charge(200));
		assert_eq!(get_balance(&CHARLIE), 201);
	});
}

#[test]
fn instantiate_and_call_and_deposit_event() {
	let (binary, code_hash) = compile_module("event_and_return_on_deploy").unwrap();

	ExtBuilder::default().existential_deposit(1).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let min_balance = Contracts::min_balance();
		let value = 100;

		// We determine the storage deposit limit after uploading because it depends on ALICEs
		// free balance which is changed by uploading a module.
		assert_ok!(Contracts::upload_code(
			RuntimeOrigin::signed(ALICE),
			binary,
			deposit_limit::<Test>(),
		));

		// Drop previous events
		initialize_block(2);

		// Check at the end to get hash on error easily
		let Contract { addr, account_id } = builder::bare_instantiate(Code::Existing(code_hash))
			.native_value(value)
			.build_and_unwrap_contract();
		assert!(AccountInfoOf::<Test>::contains_key(&addr));

		let hold_balance = contract_base_deposit(&addr);

		let pgas_ed =
			<Assets as frame_support::traits::tokens::fungibles::Inspect<_>>::minimum_balance(
				PGAS_ASSET_ID,
			);
		assert_eq!(
			System::events(),
			vec![
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::System(frame_system::Event::NewAccount {
						account: account_id.clone()
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Assets(pallet_assets::Event::Issued {
						asset_id: PGAS_ASSET_ID,
						owner: account_id.clone(),
						amount: pgas_ed,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::AssetsFreezer(pallet_assets_freezer::Event::Frozen {
						who: account_id.clone(),
						asset_id: PGAS_ASSET_ID,
						amount: pgas_ed,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::Endowed {
						account: account_id.clone(),
						free_balance: min_balance,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::Transfer {
						from: ALICE,
						to: account_id.clone(),
						amount: min_balance,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::Transfer {
						from: ALICE,
						to: account_id.clone(),
						amount: value,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Contracts(crate::Event::ContractEmitted {
						contract: addr,
						data: vec![1, 2, 3, 4],
						topics: vec![H256::repeat_byte(42)],
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Contracts(crate::Event::Instantiated {
						deployer: ALICE_ADDR,
						contract: addr
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::TransferAndHold {
						reason: <Test as Config>::RuntimeHoldReason::Contracts(
							HoldReason::StorageDepositReserve,
						),
						source: ALICE,
						dest: account_id.clone(),
						transferred: hold_balance,
					}),
					topics: vec![],
				},
			]
		);
	});
}

#[test]
fn create1_address_from_extrinsic() {
	let (binary, code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().existential_deposit(1).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		assert_ok!(Contracts::upload_code(
			RuntimeOrigin::signed(ALICE),
			binary.clone(),
			deposit_limit::<Test>(),
		));

		assert_eq!(System::account_nonce(&ALICE), 0);
		System::inc_account_nonce(&ALICE);

		for nonce in 1..3 {
			let Contract { addr, .. } = builder::bare_instantiate(Code::Existing(code_hash))
				.salt(None)
				.build_and_unwrap_contract();
			assert!(AccountInfoOf::<Test>::contains_key(&addr));
			assert_eq!(
				addr,
				create1(&<Test as Config>::AddressMapper::to_address(&ALICE), nonce - 1)
			);
		}
		assert_eq!(System::account_nonce(&ALICE), 3);

		for nonce in 3..6 {
			let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(binary.clone()))
				.salt(None)
				.build_and_unwrap_contract();
			assert!(AccountInfoOf::<Test>::contains_key(&addr));
			assert_eq!(
				addr,
				create1(&<Test as Config>::AddressMapper::to_address(&ALICE), nonce - 1)
			);
		}
		assert_eq!(System::account_nonce(&ALICE), 6);
	});
}

#[test]
fn deposit_event_max_value_limit() {
	let (binary, _code_hash) = compile_module("event_size").unwrap();

	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		// Create
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(binary))
			.native_value(30_000)
			.build_and_unwrap_contract();

		// Call contract with allowed event size.
		assert_ok!(
			builder::call(addr)
				.weight_limit(WEIGHT_LIMIT.set_ref_time(WEIGHT_LIMIT.ref_time() * 2)) // we are copying a huge buffer,
				.data(limits::EVENT_BYTES.encode())
				.build()
		);

		// Call contract with too large a evene size
		assert_err_ignore_postinfo!(
			builder::call(addr)
				.weight_limit(Weight::from_parts(u64::MAX, u64::MAX))
				.data((limits::EVENT_BYTES + 1).encode())
				.build(),
			Error::<Test>::ValueTooLarge,
		);
	});
}

/// `deposit_event` with more than `NUM_EVENT_TOPICS` topics traps with `TooManyTopics` and stores
/// no event, after a charge that counts the topic bytes of `NUM_EVENT_TOPICS` topics.
///
/// Solidity cannot emit more than four topics, so the contract is assembled here: it calls
/// `deposit_event` with `NUM_EVENT_TOPICS + 1` topics and an empty data field.
#[test]
fn deposit_event_too_many_topics() {
	use crate::{
		evm::{ExecutionTracer, ExecutionTracerConfig},
		weightinfo_extension::OnFinalizeBlockParts,
	};
	use polkavm_common::{
		program::{Instruction, InstructionSetKind, Reg},
		writer::ProgramBlobBuilder,
	};

	let num_topic = limits::NUM_EVENT_TOPICS + 1;
	let mut blob = ProgramBlobBuilder::new(InstructionSetKind::ReviveV1);
	blob.add_import(b"deposit_event");
	blob.add_export_by_basic_block(0, b"deploy");
	blob.add_export_by_basic_block(1, b"call");
	blob.set_code(
		&[
			// deploy: return
			Instruction::jump_indirect(Reg::RA.into(), 0),
			// call: deposit_event(topics_ptr, num_topic, data_ptr, data_len), then return
			Instruction::load_imm(Reg::A0.into(), 0),
			Instruction::load_imm(Reg::A1.into(), num_topic as i32),
			Instruction::load_imm(Reg::A2.into(), 0),
			Instruction::load_imm(Reg::A3.into(), 0),
			Instruction::ecalli(0),
			Instruction::jump_indirect(Reg::RA.into(), 0),
		],
		&[],
	);
	let code = blob.to_vec().unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let mut tracer = ExecutionTracer::new(ExecutionTracerConfig::default());
		let result = trace(&mut tracer, || builder::bare_call(addr).build().result);
		assert_err!(result, Error::<Test>::TooManyTopics);
		assert!(
			!System::events().iter().any(|record| matches!(
				record.event,
				RuntimeEvent::Contracts(crate::Event::ContractEmitted { .. })
			)),
			"no event is emitted when deposit_event traps",
		);

		let trace: ExecutionTraceV1 = tracer.collect_trace().into();
		let charged = trace
			.struct_logs
			.iter()
			.find_map(|step| match &step.kind {
				ExecutionStepKindV1::PVMSyscall { op: PolkavmSyscallV1::DepositEvent, .. } => {
					Some(step.weight_cost)
				},
				_ => None,
			})
			.expect("the contract calls deposit_event; qed");
		let max_topic_bytes = limits::NUM_EVENT_TOPICS * H256::len_bytes() as u32;
		let expected = <Test as Config>::WeightInfo::seal_deposit_event(num_topic, 0)
			.saturating_add(<Test as Config>::WeightInfo::on_finalize_block_per_event(
				max_topic_bytes,
			))
			.saturating_add(Weight::from_parts(
				limits::EXTRA_EVENT_CHARGE_PER_BYTE.saturating_mul(max_topic_bytes.into()),
				0,
			));
		assert_eq!(charged, expected);
	});
}

// Fail out of fuel (ref_time weight) in the engine.
#[test]
fn run_out_of_fuel_engine() {
	let (binary, _code_hash) = compile_module("run_out_of_gas").unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(binary))
			.native_value(100 * min_balance)
			.build_and_unwrap_contract();

		// Call the contract with a fixed gas limit. It must run out of gas because it just
		// loops forever.
		assert_err_ignore_postinfo!(
			builder::call(addr)
				.weight_limit(Weight::from_parts(10_000_000_000, u64::MAX))
				.build(),
			Error::<Test>::OutOfGas,
		);
	});
}

// Fail out of fuel (ref_time weight) in the host.
#[test]
fn run_out_of_fuel_host() {
	use crate::precompiles::Precompile;
	use alloy_core::sol_types::SolInterface;

	let precompile_addr = H160(NoInfo::<Test>::MATCHER.base_address());
	let input = INoInfo::INoInfoCalls::consumeMaxGas(INoInfo::consumeMaxGasCall {}).abi_encode();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let result = builder::bare_call(precompile_addr).data(input).build().result;
		assert_err!(result, <Error<Test>>::OutOfGas);
	});
}

/// The contract calls `gas_price` in a loop.
///
/// The interpreter charges for compiling the loop on its first iteration, so the comparison
/// starts from one iteration: every further iteration runs the same compiled instructions and
/// must cost the same.
#[test]
fn gas_syncs_work() {
	let (code, _code_hash) = compile_module("gas_price_n").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let contract = builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let engine_consumed = |n: u32| {
			let result = builder::bare_call(contract.addr).data(n.encode()).build();
			assert_ok!(result.result);
			let host_consumed =
				<Test as Config>::WeightInfo::seal_gas_price().ref_time() * u64::from(n);
			result.weight_consumed.ref_time() - host_consumed
		};
		let engine_consumed_once = engine_consumed(1);
		let one_more = engine_consumed(2) - engine_consumed_once;
		let two_more = engine_consumed(3) - engine_consumed_once;

		// If runtime syncs gas with the engine properly, this should pass.
		assert!(one_more > 0);
		assert_eq!(two_more, one_more * 2);
	});
}

/// The interpreter charges the compilation of the blocks a call enters as gas.
///
/// The contracts are built from assembly because the tests need exact block shapes: the length
/// of the entry block, blocks of one instruction, and the length of the code section at a fixed
/// number of instructions. Solidity output does not give that control. The Solidity test
/// `sub_call_charges_caller_code_map` in `tests/sol/contract.rs` covers the code map charge
/// with both the EVM and the PVM backend.
///
/// The contracts stop at the sentinel syscall that only the benchmarks accept. The CI job with
/// that feature selects tests whose path contains `benchmark`, hence the module name.
#[cfg(feature = "runtime-benchmarks")]
mod compilation_cost_benchmark {
	use super::*;
	use crate::{
		call_builder::VmBinaryModule,
		metering::{EngineMeter, slope},
	};
	use alloy_core::sol_types::SolCall;
	use limits::code::BASIC_BLOCK_SIZE;
	use pallet_revive_fixtures::{Caller, FixtureType, compile_module_with_type};
	use pretty_assertions::assert_eq;
	use test_case::test_case;

	/// Deploys contracts whose entry blocks have 2 and `BASIC_BLOCK_SIZE` instructions.
	fn deploy_entry_blocks() -> (H160, H160) {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000_000);
		let deploy = |n| {
			let code = VmBinaryModule::with_entry_block(n).code;
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract().addr
		};
		(deploy(2), deploy(BASIC_BLOCK_SIZE))
	}

	/// The two contracts have code of the same size and stop at the first instruction of their
	/// entry block.
	///
	/// They differ only in the gas of the entry block: one gas per instruction to run it and the
	/// compilation per instruction.
	///
	/// The compilation of the `dn = BASIC_BLOCK_SIZE - 2` further instructions stays within the
	/// rounding of the `interpreter_compile_per_instruction` slope `I`. With `r` the ref time per
	/// gas, `millis = ceil(1000 * I / r)` exceeds `1000 * I / r` by less than 1, which adds less
	/// than `dn * r / 1000` to the `dn` instructions. Each entry block's compilation is rounded
	/// up to whole gas once, so the difference of the two moves by less than one gas either way.
	/// The compilation part is thus within `(dn * I - r, dn * I + dn * r / 1000 + r)`.
	#[test]
	fn entry_block_compilation_is_charged_per_instruction() {
		ExtBuilder::default().build().execute_with(|| {
			let (small, large) = deploy_entry_blocks();
			let weight = |addr| {
				let result = builder::bare_call(addr).build();
				assert_ok!(result.result);
				result.weight_consumed.ref_time()
			};

			let r = EngineMeter::<Test>::ref_time_per_fuel();
			let millis = EngineMeter::<Test>::interpreter_compilation_cost().per_instruction_millis;
			assert!(millis > 0);
			let compile = |n: u32| (u64::from(n) * u64::from(millis)).div_ceil(1000);
			let dn = BASIC_BLOCK_SIZE - 2;
			let gas = u64::from(dn) + compile(BASIC_BLOCK_SIZE) - compile(2);
			let measured = weight(large) - weight(small);
			assert_eq!(measured, gas * r);

			let compilation = measured - u64::from(dn) * r;
			let benchmark =
				slope(<Test as Config>::WeightInfo::interpreter_compile_per_instruction, dn)
					.ref_time();
			let rounding = (u64::from(dn + 1000) * r).div_ceil(1000);
			assert!(compilation + r > benchmark, "{compilation} <= {benchmark} - {r}");
			assert!(
				compilation < benchmark + rounding,
				"{compilation} >= {benchmark} + {rounding}"
			);
		});
	}

	/// Every basic block a call enters is charged `per_block` on top of its instructions.
	///
	/// The contracts of [`VmBinaryModule::with_branch_blocks`] have code of the same size and
	/// enter `b` blocks of one `branch_eq` before the block of the `ecalli SENTINEL` and the
	/// instruction after it, which is the same for every `b`. Each further block is compiled
	/// once, for `per_block` and one instruction of `per_instruction_millis` rounded up, and runs
	/// its `branch_eq` once, for the gas the cost model assigns to it. The pallet does not set a
	/// cost model, so the interpreter uses the default one of PolkaVM, the naive model.
	///
	/// Every further block stays within the rounding of the `interpreter_compile_per_block`
	/// slope `B`. With `I` the `interpreter_compile_per_instruction` slope and `r` the ref time
	/// per gas, a block costs `ceil(P / r) + ceil(millis / 1000) + 1` gas with
	/// `P = B - I - r` and `millis = ceil(1000 * I / r)`. `ceil(millis / 1000)` is `ceil(I / r)`,
	/// so a block is charged `B` rounded up in two places, each by less than `r`.
	#[test]
	fn branch_block_compilation_is_charged_per_block() {
		ExtBuilder::default().build().execute_with(|| {
			let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000_000);
			let weight = |b| {
				let code = VmBinaryModule::with_branch_blocks(b).code;
				let addr =
					builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract().addr;
				let result = builder::bare_call(addr).build();
				assert_ok!(result.result);
				result.weight_consumed.ref_time()
			};

			let cost = EngineMeter::<Test>::interpreter_compilation_cost();
			assert!(cost.per_block > 0);
			let compile =
				u64::from(cost.per_block) + u64::from(cost.per_instruction_millis).div_ceil(1000);
			let run = u64::from(polkavm::CostModel::naive().branch_eq);
			let r = EngineMeter::<Test>::ref_time_per_fuel();
			let (b1, b2) = (1, VmBinaryModule::BRANCH_BLOCKS / 2);
			let measured = weight(b2) - weight(b1);
			assert_eq!(measured, u64::from(b2 - b1) * (compile + run) * r);

			let benchmark =
				slope(<Test as Config>::WeightInfo::interpreter_compile_per_block, b2 - b1)
					.ref_time();
			let rounding = 2 * r * u64::from(b2 - b1);
			assert!(measured >= benchmark, "{measured} < {benchmark}");
			assert!(measured < benchmark + rounding, "{measured} >= {benchmark} + {rounding}");
		});
	}

	/// Deploys contracts with code sections of about 1 KiB and of the maximum size.
	///
	/// Both are contracts of [`VmBinaryModule::with_code_bytes`], the larger one of
	/// [`VmBinaryModule::MAX_CODE_BYTES`]. Returns the address and the blob length of each.
	fn deploy_code_sizes() -> ((H160, u32), (H160, u32)) {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000_000);
		let deploy = |code_bytes| {
			let code = VmBinaryModule::with_code_bytes(code_bytes).code;
			let blob_len = u32::try_from(code.len()).unwrap();
			let addr =
				builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract().addr;
			(addr, blob_len)
		};
		(deploy(1024), deploy(VmBinaryModule::MAX_CODE_BYTES))
	}

	/// A call's ref time grows with its code at the `call_with_pvm_code_per_byte` slope.
	///
	/// The slope applies per byte of the code blob. The contracts of
	/// [`VmBinaryModule::with_code_bytes`] enter the same block and stop, so they differ only in
	/// the code load. The caller pays the whole slope, and the callee consumes the same gas for
	/// both: the interpreter's first allocation of the map of compiled blocks is paid from the
	/// credit the callee's instance starts with.
	#[test]
	fn code_load_is_charged_per_code_byte() {
		ExtBuilder::default().build().execute_with(|| {
			let ((small, small_blob), (large, large_blob)) = deploy_code_sizes();
			let weight = |addr| {
				let result = builder::bare_call(addr).build();
				assert_ok!(result.result);
				result.weight_consumed.ref_time()
			};
			let measured = weight(large) - weight(small);

			let code_load = <Test as Config>::WeightInfo::call_with_pvm_code_per_byte;
			let expected =
				slope(code_load, large_blob).ref_time() - slope(code_load, small_blob).ref_time();
			assert_eq!(measured, expected);
		});
	}

	/// A callee started with no gas runs out of gas, and its caller pays for loading its code.
	///
	/// `Caller` calls a contract of [`VmBinaryModule::with_code_bytes`] with a gas limit of 0.
	/// The callee's instance starts with only the credit for the map of compiled blocks, which
	/// the map allocation takes, so the callee cannot pay for its entry block and fails with
	/// `OutOfGas`. The caller runs the same code for both callees, so its weight differs by the
	/// code load of the callees alone.
	#[test_case(FixtureType::Solc)]
	#[test_case(FixtureType::Resolc)]
	fn code_map_credit_is_not_spendable(caller_type: FixtureType) {
		let (caller_code, _) = compile_module_with_type("Caller", caller_type).unwrap();
		ExtBuilder::default().build().execute_with(|| {
			let ((small, small_blob), (large, large_blob)) = deploy_code_sizes();
			let caller =
				builder::bare_instantiate(Code::Upload(caller_code)).build_and_unwrap_contract();
			let weight = |callee: H160| {
				let mut tracer = CallTracer::new(Default::default());
				let result = trace(&mut tracer, || {
					builder::bare_call(caller.addr)
						.data(
							Caller::normalCall {
								_callee: callee.0.into(),
								_value: 0,
								_data: Default::default(),
								_gas: 0,
							}
							.abi_encode(),
						)
						.build()
				});
				let output = result.result.unwrap();
				let call = Caller::normalCall::abi_decode_returns(&output.data).unwrap();
				assert!(!call.success, "a callee without gas must fail");
				let callee_trace = &tracer.collect_trace().unwrap().calls[0];
				assert_eq!(callee_trace.to, callee);
				assert_eq!(callee_trace.error.as_deref(), Some("OutOfGas"));
				result.weight_consumed.ref_time()
			};
			let measured = weight(large) - weight(small);

			let code_load = <Test as Config>::WeightInfo::call_with_pvm_code_per_byte;
			let expected =
				slope(code_load, large_blob).ref_time() - slope(code_load, small_blob).ref_time();
			assert_eq!(measured, expected);
		});
	}

	/// A call that hands the interpreter less gas than compiling its entry block costs fails
	/// with `OutOfGas` and consumes all of that gas.
	///
	/// The limit is the weight of the small contract plus the gas of running the
	/// `BASIC_BLOCK_SIZE - 2` further instructions of the large entry block. That is enough to
	/// run the large entry block, so the call runs out of gas only because of the compilation.
	#[test]
	fn entry_block_compilation_beyond_gas_left_consumes_all_gas() {
		ExtBuilder::default().build().execute_with(|| {
			let (small, large) = deploy_entry_blocks();
			let small_weight = builder::bare_call(small).build().weight_consumed.ref_time();
			let run = u64::from(BASIC_BLOCK_SIZE - 2) * EngineMeter::<Test>::ref_time_per_fuel();
			let limit = Weight::from_parts(small_weight + run, WEIGHT_LIMIT.proof_size());

			let result = builder::bare_call(large)
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit: limit,
					deposit_limit: deposit_limit::<Test>(),
				})
				.build();
			assert_err!(result.result, <Error<Test>>::OutOfGas);
			let unused = limit.ref_time() - result.weight_consumed.ref_time();
			assert!(unused < EngineMeter::<Test>::ref_time_per_fuel(), "{unused} ref time unused");
		});
	}
}

/// Check that contracts with the same account id have different trie ids.
/// See `ContractInfo::new` for how the trie id is derived.
#[test]
fn instantiate_unique_trie_id() {
	let (factory_binary, _) = compile_module("self_destruct_factory").unwrap();
	let (binary, code_hash) = compile_module("self_destruct_by_precompile").unwrap();

	ExtBuilder::default().existential_deposit(500).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		Contracts::upload_code(RuntimeOrigin::signed(ALICE), binary, deposit_limit::<Test>())
			.unwrap();

		// Try to instantiate it again without termination should yield an error.
		assert_ok!(builder::instantiate(code_hash).build());
		assert_err_ignore_postinfo!(
			builder::instantiate(code_hash).build(),
			<Error<Test>>::DuplicateContract,
		);

		let Contract { addr: factory, .. } =
			builder::bare_instantiate(Code::Upload(factory_binary))
				.native_value(200_000)
				.build_and_unwrap_contract();
		let mut instances = (0..2).map(|_| {
			let result = builder::bare_call(factory)
				.data(code_hash.as_bytes().to_vec())
				.build_and_unwrap_result();
			let addr = H160::from_slice(&result.data[..20]);
			let account_id = <Test as Config>::AddressMapper::to_account_id(&addr);
			let item = DeletionQueue::<Test>::iter_values()
				.find(|item| item.account_id == account_id)
				.expect("the terminated contract is queued for deletion; qed");

			// Drain `NativeDepositOf` rows before re-instantiating at the same address.
			Contracts::on_idle(System::block_number(), Weight::MAX);

			(addr, item.trie_id)
		});
		let (addr0, trie_id0) = instances.next().unwrap();
		let (addr1, trie_id1) = instances.next().unwrap();
		assert_eq!(addr0, addr1);

		// Trie ids shouldn't match or we might have a collision
		assert_ne!(trie_id0, trie_id1);
	});
}

#[test]
fn storage_work() {
	let (code, _code_hash) = compile_module("storage").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let min_balance = Contracts::min_balance();
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.native_value(min_balance * 100)
			.build_and_unwrap_contract();

		builder::bare_call(addr).build_and_unwrap_result();
	});
}

#[cfg(not(feature = "runtime-benchmarks"))]
#[test]
fn storage_precompile_only_delegate_call() {
	let (code, _code_hash) = compile_module("storage_precompile_only_delegate_call").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let min_balance = Contracts::min_balance();
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.native_value(min_balance * 100)
			.build_and_unwrap_contract();

		let ret = builder::bare_call(addr).build_and_unwrap_result();
		assert!(ret.did_revert());
	});
}

#[test]
fn storage_max_value_limit() {
	let (binary, _code_hash) = compile_module("storage_size").unwrap();

	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		// Create
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(binary))
			.native_value(30_000)
			.build_and_unwrap_contract();
		get_contract(&addr);

		// Call contract with allowed storage value.
		assert_ok!(
			builder::call(addr)
				.weight_limit(WEIGHT_LIMIT.set_ref_time(WEIGHT_LIMIT.ref_time() * 2)) // we are copying a huge buffer
				.data(limits::STORAGE_BYTES.encode())
				.build()
		);

		// Call contract with too large a storage value.
		assert_err_ignore_postinfo!(
			builder::call(addr).data((limits::STORAGE_BYTES + 1).encode()).build(),
			Error::<Test>::ValueTooLarge,
		);
	});
}

#[test]
fn clear_storage_on_zero_value() {
	let (code, _code_hash) = compile_module("clear_storage_on_zero_value").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let min_balance = Contracts::min_balance();
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.native_value(min_balance * 100)
			.build_and_unwrap_contract();

		builder::bare_call(addr).build_and_unwrap_result();
	});
}

#[test]
fn transient_storage_work() {
	let (code, _code_hash) = compile_module("transient_storage").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let min_balance = Contracts::min_balance();
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.native_value(min_balance * 100)
			.build_and_unwrap_contract();

		builder::bare_call(addr).build_and_unwrap_result();
	});
}

#[test]
fn transient_storage_limit_in_call() {
	let (binary_caller, _code_hash_caller) =
		compile_module("create_transient_storage_and_call").unwrap();
	let (binary_callee, _code_hash_callee) = compile_module("set_transient_storage").unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create both contracts: Constructors do nothing.
		let Contract { addr: addr_caller, .. } =
			builder::bare_instantiate(Code::Upload(binary_caller)).build_and_unwrap_contract();
		let Contract { addr: addr_callee, .. } =
			builder::bare_instantiate(Code::Upload(binary_callee)).build_and_unwrap_contract();

		// Call contracts with storage values within the limit.
		// Caller and Callee contracts each set a transient storage value of size 100.
		assert_ok!(
			builder::call(addr_caller).data((100u32, 100u32, &addr_callee).encode()).build(),
		);

		// Call a contract with a storage value that is too large.
		// Limit exceeded in the caller contract.
		assert_err_ignore_postinfo!(
			builder::call(addr_caller)
				.data((4u32 * 1024u32, 200u32, &addr_callee).encode())
				.build(),
			<Error<Test>>::OutOfTransientStorage,
		);

		// Call a contract with a storage value that is too large.
		// Limit exceeded in the callee contract.
		assert_err_ignore_postinfo!(
			builder::call(addr_caller)
				.data((50u32, 4 * 1024u32, &addr_callee).encode())
				.build(),
			<Error<Test>>::ContractTrapped
		);
	});
}

#[test]
fn deploy_and_call_other_contract() {
	let (caller_binary, _caller_code_hash) = compile_module("caller_contract").unwrap();
	let (callee_binary, callee_code_hash) = compile_module("return_with_data").unwrap();
	let code_load_weight = crate::vm::code_load_weight(
		callee_binary.len() as u32,
		crate::vm::BytecodeType::Pvm,
		crate::access_list::Summarized::new_all_cold(crate::access_list::CodeLoadItems::new(
			callee_code_hash,
		)),
	);

	ExtBuilder::default().existential_deposit(1).build().execute_with(|| {
		let min_balance = Contracts::min_balance();

		// Create
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let Contract { addr: caller_addr, account_id: caller_account } =
			builder::bare_instantiate(Code::Upload(caller_binary))
				.native_value(100_000)
				.build_and_unwrap_contract();

		let callee_addr = create2(
			&caller_addr,
			&callee_binary,
			&[0, 1, 34, 51, 68, 85, 102, 119], // hard coded in binary
			&[0u8; 32],
		);
		let callee_account = <Test as Config>::AddressMapper::to_account_id(&callee_addr);

		Contracts::upload_code(
			RuntimeOrigin::signed(ALICE),
			callee_binary,
			deposit_limit::<Test>(),
		)
		.unwrap();

		// Drop previous events
		initialize_block(2);

		// Call BOB contract, which attempts to instantiate and call the callee contract and
		// makes various assertions on the results from those calls.
		assert_ok!(
			builder::call(caller_addr)
				.data(
					(callee_code_hash, code_load_weight.ref_time(), code_load_weight.proof_size())
						.encode()
				)
				.build()
		);

		let pgas_ed =
			<Assets as frame_support::traits::tokens::fungibles::Inspect<_>>::minimum_balance(
				PGAS_ASSET_ID,
			);
		assert_eq!(
			System::events(),
			vec![
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::System(frame_system::Event::NewAccount {
						account: callee_account.clone()
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Assets(pallet_assets::Event::Issued {
						asset_id: PGAS_ASSET_ID,
						owner: callee_account.clone(),
						amount: pgas_ed,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::AssetsFreezer(pallet_assets_freezer::Event::Frozen {
						who: callee_account.clone(),
						asset_id: PGAS_ASSET_ID,
						amount: pgas_ed,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::Endowed {
						account: callee_account.clone(),
						free_balance: min_balance,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::Transfer {
						from: ALICE,
						to: callee_account.clone(),
						amount: min_balance,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::Transfer {
						from: caller_account.clone(),
						to: callee_account.clone(),
						amount: 32768 // hardcoded in binary
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::Transfer {
						from: caller_account.clone(),
						to: callee_account.clone(),
						amount: 32768,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::TransferAndHold {
						reason: <Test as Config>::RuntimeHoldReason::Contracts(
							HoldReason::StorageDepositReserve,
						),
						source: ALICE,
						dest: callee_account.clone(),
						transferred: contract_base_deposit(&callee_addr),
					}),
					topics: vec![],
				},
			]
		);
	});
}

#[test]
fn delegate_call() {
	let (caller_binary, _caller_code_hash) = compile_module("delegate_call").unwrap();
	let (callee_binary, _callee_code_hash) = compile_module("delegate_call_lib").unwrap();

	ExtBuilder::default().existential_deposit(500).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Instantiate the 'caller'
		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_binary))
				.native_value(300_000)
				.build_and_unwrap_contract();

		// Instantiate the 'callee'
		let Contract { addr: callee_addr, .. } =
			builder::bare_instantiate(Code::Upload(callee_binary))
				.native_value(100_000)
				.build_and_unwrap_contract();

		assert_ok!(
			builder::call(caller_addr)
				.value(1337)
				.data((callee_addr, u64::MAX, u64::MAX).encode())
				.build()
		);
	});
}

#[test]
fn delegate_call_non_existant_is_noop() {
	let (caller_binary, _caller_code_hash) = compile_module("delegate_call_simple").unwrap();

	ExtBuilder::default().existential_deposit(500).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Instantiate the 'caller'
		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_binary))
				.native_value(300_000)
				.build_and_unwrap_contract();

		assert_ok!(
			builder::call(caller_addr)
				.value(1337)
				.data((BOB_ADDR, u64::MAX, u64::MAX).encode())
				.build()
		);

		assert_eq!(get_balance(&BOB_FALLBACK), 0);
	});
}

#[test]
fn delegate_call_with_weight_limit() {
	let (caller_binary, _caller_code_hash) = compile_module("delegate_call").unwrap();
	let (callee_binary, _callee_code_hash) = compile_module("delegate_call_lib").unwrap();

	ExtBuilder::default().existential_deposit(500).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Instantiate the 'caller'
		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_binary))
				.native_value(300_000)
				.build_and_unwrap_contract();

		// Instantiate the 'callee'
		let Contract { addr: callee_addr, .. } =
			builder::bare_instantiate(Code::Upload(callee_binary))
				.native_value(100_000)
				.build_and_unwrap_contract();

		// fails, not enough weight
		assert_err!(
			builder::bare_call(caller_addr)
				.native_value(1337)
				.data((callee_addr, 100u64, 100u64).encode())
				.build()
				.result,
			Error::<Test>::ContractTrapped,
		);

		assert_ok!(
			builder::call(caller_addr)
				.value(1337)
				.data((callee_addr, 500_000_000u64, 100_000u64).encode())
				.build()
		);
	});
}

#[test]
fn delegate_call_with_deposit_limit() {
	let (caller_binary, _caller_code_hash) = compile_module("delegate_call_deposit_limit").unwrap();
	let (callee_binary, _callee_code_hash) = compile_module("delegate_call_lib").unwrap();

	ExtBuilder::default().existential_deposit(500).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Instantiate the 'caller'
		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_binary))
				.native_value(300_000)
				.build_and_unwrap_contract();

		// Instantiate the 'callee'
		let Contract { addr: callee_addr, .. } =
			builder::bare_instantiate(Code::Upload(callee_binary))
				.native_value(100_000)
				.build_and_unwrap_contract();

		// Delegate call will write 1 storage and deposit of 2 (1 item) + 32 (bytes) is required.
		// + 32 + 16 for blake2_128concat
		// Fails, not enough deposit
		let ret = builder::bare_call(caller_addr)
			.native_value(1337)
			.data((callee_addr, 81u64).encode())
			.build_and_unwrap_result();
		assert_return_code!(ret, RuntimeReturnCode::OutOfResources);

		assert_ok!(
			builder::call(caller_addr)
				.value(1337)
				.data((callee_addr, 82u64).encode())
				.build()
		);
	});
}

#[test]
fn transfer_expendable_cannot_kill_account() {
	let (binary, _code_hash) = compile_module("dummy").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Instantiate the BOB contract.
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(binary))
			.native_value(1_000)
			.build_and_unwrap_contract();

		// Check that the BOB contract has been instantiated.
		get_contract(&addr);

		let account = <Test as Config>::AddressMapper::to_account_id(&addr);
		let total_balance = <Test as Config>::Currency::total_balance(&account);

		assert_eq!(
			get_balance_on_hold(&HoldReason::StorageDepositReserve.into(), &account),
			contract_base_deposit(&addr)
		);

		// Some or the total balance is held, so it can't be transferred.
		assert_err!(
			<<Test as Config>::Currency as Mutate<AccountId32>>::transfer(
				&account,
				&ALICE,
				total_balance,
				Preservation::Expendable,
			),
			TokenError::FundsUnavailable,
		);

		assert_eq!(<Test as Config>::Currency::total_balance(&account), total_balance);
	});
}

#[test]
fn cannot_self_destruct_through_draining() {
	let (binary, _code_hash) = compile_module("drain").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let value = 1_000;
		let min_balance = Contracts::min_balance();

		// Instantiate the BOB contract.
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(binary))
			.native_value(value)
			.build_and_unwrap_contract();
		let account = <Test as Config>::AddressMapper::to_account_id(&addr);

		// Check that the BOB contract has been instantiated.
		get_contract(&addr);

		// Call BOB which makes it send all funds to the zero address
		// The contract code asserts that the transfer fails with the correct error code
		assert_ok!(builder::call(addr).build());

		// Make sure the account wasn't remove by sending all free balance away.
		assert_eq!(
			<Test as Config>::Currency::total_balance(&account),
			value + contract_base_deposit(&addr) + min_balance,
		);
	});
}

#[test]
fn cannot_self_destruct_through_storage_refund_after_price_change() {
	let (binary, _code_hash) = compile_module("store_call").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Instantiate the BOB contract.
		let contract = builder::bare_instantiate(Code::Upload(binary)).build_and_unwrap_contract();
		let info_deposit = contract_base_deposit(&contract.addr);

		assert_eq!(get_contract(&contract.addr).total_deposit(), info_deposit);
		assert_eq!(get_contract(&contract.addr).extra_deposit(), 0);
		assert_eq!(
			<Test as Config>::Currency::total_balance(&contract.account_id),
			info_deposit,
			"the contract holds nothing but its deposit",
		);

		// Create 100 (16 + 32 bytes for key for blake128 concat) bytes of storage with a
		// price of per byte and a single storage item of price 2
		assert_ok!(builder::call(contract.addr).data(100u32.to_le_bytes().to_vec()).build());
		assert_eq!(get_contract(&contract.addr).total_deposit(), info_deposit + 100 + 16 + 32 + 2);

		// Increase the byte price and trigger a refund. This should not have any influence
		// because the removal is pro rata and exactly those 100 bytes should have been
		// removed as we didn't delete the key.
		DEPOSIT_PER_BYTE.with(|c| *c.borrow_mut() = 500);
		assert_ok!(builder::call(contract.addr).data(0u32.to_le_bytes().to_vec()).build());

		// Make sure the account wasn't removed by the refund
		assert_eq!(
			<Test as Config>::Currency::total_balance(&contract.account_id),
			get_contract(&contract.addr).total_deposit(),
		);
		assert_eq!(get_contract(&contract.addr).extra_deposit(), 16 + 32 + 2);
	});
}

#[test]
fn can_self_destruct_while_live() {
	let (binary, _code_hash) = compile_module("self_destruct_by_precompile").unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Instantiate the BOB contract.
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(binary))
			.native_value(100_000)
			.build_and_unwrap_contract();

		// Check that the BOB contract has been instantiated.
		get_contract(&addr);

		// Call BOB with input that forces it to recurse and self-destruct.
		// Termination while on the stack is allowed, so expect success.
		assert_ok!(builder::call(addr).data(vec![0]).build());

		assert!(get_contract_checked(&addr).is_some(), "contract should still exist");
		assert_eq!(
			<Test as Config>::Currency::free_balance(DJANGO_FALLBACK),
			100_000 + Contracts::min_balance()
		);
	});
}

#[test]
fn self_destruct_by_precompile_does_not_delete_code() {
	let (binary, code_hash) = compile_module("self_destruct_by_precompile").unwrap();
	ExtBuilder::default().existential_deposit(1_000).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let _ = <Test as Config>::Currency::set_balance(&DJANGO_FALLBACK, 1_000_000);
		let min_balance = Contracts::min_balance();

		let initial_contract_balance = 100_000;

		let contract = builder::bare_instantiate(Code::Upload(binary))
			.native_value(initial_contract_balance)
			.build_and_unwrap_contract();

		let hold_balance = contract_base_deposit(&contract.addr);

		let _ = get_contract(&contract.addr);

		initialize_block(2);

		let alice_balance_before_termination = <Test as Config>::Currency::total_balance(&ALICE);

		assert_matches!(builder::call(contract.addr).build(), Ok(_));

		assert!(PristineCode::<Test>::get(&code_hash).is_some());

		assert!(get_contract_checked(&contract.addr).is_some());
		assert_eq!(
			<Test as Config>::Currency::total_balance(&contract.account_id),
			min_balance + hold_balance
		);
		assert_eq!(
			<Test as Config>::Currency::free_balance(DJANGO_FALLBACK),
			1_000_000 + initial_contract_balance
		);

		assert_eq!(
			<Test as Config>::Currency::total_balance(&ALICE),
			alice_balance_before_termination
		);

		pretty_assertions::assert_eq!(
			System::events(),
			vec![EventRecord {
				phase: Phase::Initialization,
				event: RuntimeEvent::Balances(pallet_balances::Event::Transfer {
					from: contract.account_id.clone(),
					to: DJANGO_FALLBACK,
					amount: initial_contract_balance,
				}),
				topics: vec![],
			},],
		);
	});
}

#[test]
fn self_destruct_by_precompile_works() {
	let (factory_binary, factory_code_hash) = compile_module("self_destruct_factory").unwrap();
	let (selfdestruct_binary, selfdestruct_code_hash) =
		compile_module("self_destruct_by_precompile").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let _ = <Test as Config>::Currency::set_balance(&BOB, 1_000_000);
		let min_balance = Contracts::min_balance();
		let initial_contract_balance = 100_000;

		assert_ok!(Contracts::upload_code(
			RuntimeOrigin::signed(BOB),
			selfdestruct_binary,
			deposit_limit::<Test>(),
		));

		assert_ok!(Contracts::upload_code(
			RuntimeOrigin::signed(BOB),
			factory_binary,
			deposit_limit::<Test>(),
		));

		let factory = builder::bare_instantiate(Code::Existing(factory_code_hash))
			.origin(RuntimeOrigin::signed(BOB))
			.native_value(initial_contract_balance)
			.build_and_unwrap_contract();

		let result = builder::bare_call(factory.addr)
			.data(selfdestruct_code_hash.as_bytes().to_vec())
			.build();
		assert!(result.result.is_ok());
		let returned_data = result.result.unwrap().data;
		assert!(returned_data.len() >= 20, "Returned data too short to contain address");
		let contract_addr = H160::from_slice(&returned_data[0..20]);
		let contract_account = <Test as Config>::AddressMapper::to_account_id(&contract_addr);

		initialize_block(System::block_number() + 1);

		assert!(get_contract_checked(&contract_addr).is_none(), "Contract found");
		assert_eq!(<Test as Config>::Currency::total_balance(&contract_account), 0);

		assert_eq!(
			<Test as Config>::Currency::total_balance(&DJANGO_FALLBACK),
			initial_contract_balance + min_balance,
		);
		assert_eq!(<Test as Config>::Currency::total_balance(&ALICE), 1_000_000 - min_balance);
	});
}

#[test]
fn self_destruct_by_syscall_does_not_delete_code() {
	// Test EIP-6780 behavior where self-destruct does not delete the code.
	let (binary, code_hash) = compile_module("self_destruct_by_syscall").unwrap();
	ExtBuilder::default().existential_deposit(1_000).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let _ = <Test as Config>::Currency::set_balance(&DJANGO_FALLBACK, 1_000_000);
		let min_balance = Contracts::min_balance();

		let initial_contract_balance = 100_000;

		// Instantiate the BOB contract.
		let contract = builder::bare_instantiate(Code::Upload(binary))
			.native_value(initial_contract_balance)
			.build_and_unwrap_contract();

		let hold_balance = contract_base_deposit(&contract.addr);

		// Check that the BOB contract has been instantiated.
		let _ = get_contract(&contract.addr);

		// Drop all previous events
		initialize_block(2);

		let alice_balance_before_termination = <Test as Config>::Currency::total_balance(&ALICE);

		// Call BOB without input data which triggers termination.
		assert_matches!(builder::call(contract.addr).build(), Ok(_));

		// Check that the code still exists
		assert!(PristineCode::<Test>::get(&code_hash).is_some());

		// Check that account still exists
		assert!(get_contract_checked(&contract.addr).is_some());
		assert_eq!(
			<Test as Config>::Currency::total_balance(&contract.account_id),
			min_balance + hold_balance
		);
		// Check that the beneficiary (django) got remaining balance.
		assert_eq!(
			<Test as Config>::Currency::free_balance(DJANGO_FALLBACK),
			1_000_000 + initial_contract_balance
		);

		// Check that the Alice did not get a refund.
		assert_eq!(
			<Test as Config>::Currency::total_balance(&ALICE),
			alice_balance_before_termination
		);

		pretty_assertions::assert_eq!(
			System::events(),
			vec![EventRecord {
				phase: Phase::Initialization,
				event: RuntimeEvent::Balances(pallet_balances::Event::Transfer {
					from: contract.account_id.clone(),
					to: DJANGO_FALLBACK,
					amount: initial_contract_balance,
				}),
				topics: vec![],
			},],
		);
	});
}

#[test]
fn self_destruct_by_syscall_works() {
	let (factory_binary, factory_code_hash) = compile_module("self_destruct_factory").unwrap();
	let (selfdestruct_binary, selfdestruct_code_hash) =
		compile_module("self_destruct_by_syscall").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let _ = <Test as Config>::Currency::set_balance(&BOB, 1_000_000);
		let min_balance = Contracts::min_balance();
		let initial_contract_balance = 100_000;

		// Upload both contracts
		assert_ok!(Contracts::upload_code(
			RuntimeOrigin::signed(BOB),
			selfdestruct_binary,
			deposit_limit::<Test>(),
		));

		assert_ok!(Contracts::upload_code(
			RuntimeOrigin::signed(BOB),
			factory_binary,
			deposit_limit::<Test>(),
		));

		// Deploy factory
		let factory = builder::bare_instantiate(Code::Existing(factory_code_hash))
			.origin(RuntimeOrigin::signed(BOB))
			.native_value(initial_contract_balance)
			.build_and_unwrap_contract();

		let mut input_data = Vec::new();
		input_data.extend_from_slice(selfdestruct_code_hash.as_bytes());

		// Call factory
		let result = builder::bare_call(factory.addr).data(input_data.clone()).build();
		assert!(result.result.is_ok());
		let returned_data = result.result.unwrap().data;
		assert!(returned_data.len() >= 20, "Returned data too short to contain address");
		let mut contract_addr_bytes = [0u8; 20];
		contract_addr_bytes.copy_from_slice(&returned_data[0..20]);
		let contract_addr = H160::from(contract_addr_bytes);

		initialize_block(System::block_number() + 1);

		assert!(get_contract_checked(&contract_addr).is_none(), "Contract found");

		// min balance is taken from origin to fund DJANGO_FALLBACK
		assert_eq!(
			<Test as Config>::Currency::total_balance(&DJANGO_FALLBACK),
			initial_contract_balance + min_balance,
		);
		assert_eq!(<Test as Config>::Currency::total_balance(&ALICE), 1_000_000 - min_balance);
	});
}

#[test]
fn can_self_destruct_in_constructor_by_syscall() {
	let (binary, _) = compile_module("self_destructing_constructor_by_syscall").unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Fail to instantiate the BOB because the constructor calls seal_terminate.
		assert_ok!(builder::instantiate_with_code(binary).value(100_000).build(),);
	});
}

#[test]
fn cannot_self_destruct_in_constructor_by_precompile() {
	let (binary, _) = compile_module("self_destructing_constructor_by_precompile").unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Fail to instantiate the BOB because the constructor calls seal_terminate.
		// Error is ContractTrapped because precompile call fails.
		assert_err_ignore_postinfo!(
			builder::instantiate_with_code(binary).value(100_000).build(),
			Error::<Test>::ContractTrapped,
		);
	});
}

#[test]
fn crypto_hash_keccak_256() {
	let (binary, _code_hash) = compile_module("crypto_hash_keccak_256").unwrap();

	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Instantiate the CRYPTO_HASH_KECCAK_256 contract.
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(binary))
			.native_value(100_000)
			.build_and_unwrap_contract();
		// Perform the call.
		let input = b"_DEAD_BEEF";
		use sp_io::hashing::*;
		// Wraps a hash function into a more dynamic form usable for testing.
		macro_rules! dyn_hash_fn {
			($name:ident) => {
				Box::new(|input| $name(input).as_ref().to_vec().into_boxed_slice())
			};
		}
		// The hash function and its associated output byte lengths.
		let hash_fn: Box<dyn Fn(&[u8]) -> Box<[u8]>> = dyn_hash_fn!(keccak_256);
		let expected_size: usize = 32;
		// Test the hash function for the input: "_DEAD_BEEF"
		let result = builder::bare_call(addr).data(input.to_vec()).build_and_unwrap_result();
		assert!(!result.did_revert());
		let expected = hash_fn(input.as_ref());
		assert_eq!(&result.data[..expected_size], &*expected);
	})
}

#[test]
fn transfer_return_code() {
	let (binary, _code_hash) = compile_module("transfer_return_code").unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1000 * min_balance);

		let contract = builder::bare_instantiate(Code::Upload(binary))
			.native_value(min_balance * 100)
			.build_and_unwrap_contract();

		// Contract has only the minimal balance so any transfer will fail.
		<Test as Config>::Currency::set_balance(&contract.account_id, min_balance);
		let result = builder::bare_call(contract.addr).build_and_unwrap_result();
		assert_return_code!(result, RuntimeReturnCode::TransferFailed);
	});
}

#[test]
fn call_return_code() {
	let (caller_code, _caller_hash) = compile_module("call_return_code").unwrap();
	let (callee_code, _callee_hash) = compile_module("ok_trap_revert").unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1000 * min_balance);
		let _ = <Test as Config>::Currency::set_balance(&CHARLIE, 1000 * min_balance);

		let bob = builder::bare_instantiate(Code::Upload(caller_code))
			.native_value(min_balance * 100)
			.build_and_unwrap_contract();

		// BOB cannot pay the ed which is needed to pull DJANGO into existence
		// this does trap the caller instead of returning an error code
		// reasoning is that this error state does not exist on eth where
		// ed does not exist. We hide this fact from the contract.
		let result = builder::bare_call(bob.addr)
			.data((DJANGO_ADDR, u256_bytes(1)).encode())
			.origin(RuntimeOrigin::signed(BOB))
			.build();
		assert_err!(result.result, <Error<Test>>::StorageDepositNotEnoughFunds);

		// Contract calls into Django which is no valid contract
		// This will be a balance transfer into a new account
		// with more than the contract has which will make the transfer fail
		let value = Pallet::<Test>::convert_native_to_evm(min_balance * 200);
		let result = builder::bare_call(bob.addr)
			.data(
				AsRef::<[u8]>::as_ref(&DJANGO_ADDR)
					.iter()
					.chain(&value.to_little_endian())
					.cloned()
					.collect(),
			)
			.build_and_unwrap_result();
		assert_return_code!(result, RuntimeReturnCode::TransferFailed);

		// Sending below the minimum balance should result in success.
		// The ED is charged from the call origin.
		let alice_before = get_balance(&ALICE_FALLBACK);
		assert_eq!(get_balance(&DJANGO_FALLBACK), 0);

		let value = Pallet::<Test>::convert_native_to_evm(1u128);
		let result = builder::bare_call(bob.addr)
			.data(
				AsRef::<[u8]>::as_ref(&DJANGO_ADDR)
					.iter()
					.chain(&value.to_little_endian())
					.cloned()
					.collect(),
			)
			.build_and_unwrap_result();
		assert_return_code!(result, RuntimeReturnCode::Success);
		assert_eq!(get_balance(&DJANGO_FALLBACK), min_balance + 1);
		assert_eq!(get_balance(&ALICE_FALLBACK), alice_before - min_balance);

		let django = builder::bare_instantiate(Code::Upload(callee_code))
			.origin(RuntimeOrigin::signed(CHARLIE))
			.native_value(min_balance * 100)
			.build_and_unwrap_contract();

		// Sending more than the contract has will make the transfer fail.
		let value = Pallet::<Test>::convert_native_to_evm(min_balance * 300);
		let result = builder::bare_call(bob.addr)
			.data(
				AsRef::<[u8]>::as_ref(&django.addr)
					.iter()
					.chain(&value.to_little_endian())
					.chain(&0u32.to_le_bytes())
					.cloned()
					.collect(),
			)
			.build_and_unwrap_result();
		assert_return_code!(result, RuntimeReturnCode::TransferFailed);

		// Contract has enough balance but callee reverts because "1" is passed.
		<Test as Config>::Currency::set_balance(&bob.account_id, min_balance + 1000);
		let value = Pallet::<Test>::convert_native_to_evm(5u128);
		let result = builder::bare_call(bob.addr)
			.data(
				AsRef::<[u8]>::as_ref(&django.addr)
					.iter()
					.chain(&value.to_little_endian())
					.chain(&1u32.to_le_bytes())
					.cloned()
					.collect(),
			)
			.build_and_unwrap_result();
		assert_return_code!(result, RuntimeReturnCode::CalleeReverted);

		// Contract has enough balance but callee traps because "2" is passed.
		let result = builder::bare_call(bob.addr)
			.data(
				AsRef::<[u8]>::as_ref(&django.addr)
					.iter()
					.chain(&value.to_little_endian())
					.chain(&2u32.to_le_bytes())
					.cloned()
					.collect(),
			)
			.build_and_unwrap_result();
		assert_return_code!(result, RuntimeReturnCode::CalleeTrapped);
	});
}

#[test]
fn instantiate_return_code() {
	let (caller_code, _caller_hash) = compile_module("instantiate_return_code").unwrap();
	let (callee_code, callee_hash) = compile_module("ok_trap_revert").unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1000 * min_balance);
		let _ = <Test as Config>::Currency::set_balance(&CHARLIE, 1000 * min_balance);
		let callee_hash = callee_hash.as_ref().to_vec();

		assert_ok!(builder::instantiate_with_code(callee_code).value(min_balance * 100).build());

		let contract = builder::bare_instantiate(Code::Upload(caller_code))
			.native_value(min_balance * 100)
			.build_and_unwrap_contract();

		// Contract has only the minimal balance so any transfer will fail.
		<Test as Config>::Currency::set_balance(&contract.account_id, min_balance);
		let result = builder::bare_call(contract.addr)
			.data(callee_hash.iter().chain(&0u32.to_le_bytes()).cloned().collect())
			.build_and_unwrap_result();
		assert_return_code!(result, RuntimeReturnCode::TransferFailed);

		// Contract has enough balance but the passed code hash is invalid
		<Test as Config>::Currency::set_balance(&contract.account_id, min_balance + 10_000);
		let result = builder::bare_call(contract.addr).data(vec![0; 36]).build();
		assert_err!(result.result, <Error<Test>>::CodeNotFound);

		// Contract has enough balance but callee reverts because "1" is passed.
		let result = builder::bare_call(contract.addr)
			.data(callee_hash.iter().chain(&1u32.to_le_bytes()).cloned().collect())
			.build_and_unwrap_result();
		assert_return_code!(result, RuntimeReturnCode::CalleeReverted);

		// Contract has enough balance but callee traps because "2" is passed.
		let result = builder::bare_call(contract.addr)
			.data(callee_hash.iter().chain(&2u32.to_le_bytes()).cloned().collect())
			.build_and_unwrap_result();
		assert_return_code!(result, RuntimeReturnCode::CalleeTrapped);

		// Contract instantiation succeeds
		let result = builder::bare_call(contract.addr)
			.data(callee_hash.iter().chain(&0u32.to_le_bytes()).cloned().collect())
			.build_and_unwrap_result();
		assert_return_code!(result, 0);

		// Contract instantiation fails because the same salt is being used again.
		let result = builder::bare_call(contract.addr)
			.data(callee_hash.iter().chain(&0u32.to_le_bytes()).cloned().collect())
			.build_and_unwrap_result();
		assert_return_code!(result, RuntimeReturnCode::DuplicateContractAddress);
	});
}

fn create_and_terminate(salt: u8) -> (H160, child::ChildInfo) {
	let (factory_code, _) = compile_module("self_destruct_factory").unwrap();
	let (code, code_hash) = compile_module("self_destruct_by_precompile").unwrap();
	if PristineCode::<Test>::get(code_hash).is_none() {
		assert_ok!(Contracts::upload_code(
			RuntimeOrigin::signed(ALICE),
			code,
			deposit_limit::<Test>()
		));
	}
	let Contract { addr: factory, .. } = builder::bare_instantiate(Code::Upload(factory_code))
		.native_value(100_000)
		.salt(Some([salt; 32]))
		.build_and_unwrap_contract();
	let result = builder::bare_call(factory)
		.data(code_hash.as_bytes().to_vec())
		.build_and_unwrap_result();
	let addr = H160::from_slice(&result.data[..20]);
	assert!(!<AccountInfoOf::<Test>>::contains_key(&addr));

	let account_id = <Test as Config>::AddressMapper::to_account_id(&addr);
	let item = DeletionQueue::<Test>::iter_values()
		.find(|item| item.account_id == account_id)
		.expect("the terminated contract is queued for deletion; qed");
	(addr, child::ChildInfo::new_default(item.trie_id.as_ref()))
}

#[test]
fn lazy_removal_works() {
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let (_, trie) = create_and_terminate(0);
		let trie = &trie;

		// Put value into the contracts child trie
		child::put(trie, &[99], &42);
		assert_matches!(child::get(trie, &[99]), Some(42));

		// Run the lazy removal
		Contracts::on_idle(System::block_number(), Weight::MAX);

		// Value should be gone now
		assert_matches!(child::get::<i32>(trie, &[99]), None);
	});
}

#[test]
fn lazy_batch_removal_works() {
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let mut tries: Vec<child::ChildInfo> = vec![];

		for i in 0..3u8 {
			let (_, trie) = create_and_terminate(i);
			let trie = &trie;

			// Put value into the contracts child trie
			child::put(trie, &[99], &42);
			assert_matches!(child::get(trie, &[99]), Some(42));

			tries.push(trie.clone())
		}

		// Run single lazy removal
		Contracts::on_idle(System::block_number(), Weight::MAX);

		// The single lazy removal should have removed all queued tries
		for trie in tries.iter() {
			assert_matches!(child::get::<i32>(trie, &[99]), None);
		}
	});
}

#[test]
fn gas_left_api_works() {
	let (code, _) = compile_module("gas_left").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// Call the contract without hold
		let received = builder::bare_call(addr).build_and_unwrap_result();
		assert_eq!(received.flags, ReturnFlags::empty());
		let gas_left = U256::from_little_endian(received.data.as_ref());
		let gas_left_max = <Test as Config>::FeeInfo::weight_to_fee(&WEIGHT_LIMIT) + 1_000_000;
		assert!(gas_left > 0u32.into());
		assert!(gas_left < gas_left_max.into());

		// Call the contract using the hold
		let hold_initial = <Test as Config>::FeeInfo::weight_to_fee(&WEIGHT_LIMIT);
		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(hold_initial));
		let mut exec_config = ExecConfig::new_substrate_tx();
		exec_config.collect_deposit_from_hold = Some((0u32.into(), Default::default()));
		let received = builder::bare_call(addr).exec_config(exec_config).build_and_unwrap_result();
		assert_eq!(received.flags, ReturnFlags::empty());
		let gas_left = U256::from_little_endian(received.data.as_ref());
		assert!(gas_left > 0u32.into());
		assert!(gas_left < hold_initial.into());
	});
}

#[test]
fn lazy_removal_partial_remove_works() {
	// We create a contract with some extra keys above the weight limit
	let extra_keys = 7u32;
	let mut meter = WeightMeter::with_limit(Weight::from_parts(5_000_000_000, 100 * 1024));
	let weight_per_key =
		<<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_per_trie_key(1)
			.saturating_sub(
				<<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_per_trie_key(0),
			);
	let weight_per_entry = <<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_per_entry()
		.saturating_sub(<<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_batch());
	let weight_per_native_key =
		<<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_per_native_deposit_key(1)
			.saturating_sub(
				<<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_per_native_deposit_key(
					0,
				),
			);
	let max_keys = ContractInfo::<Test>::deletion_budget(&meter)
		.saturating_sub(weight_per_entry)
		.saturating_sub(weight_per_native_key)
		.checked_div_per_component(&weight_per_key)
		.unwrap_or(0) as u32;
	let vals: Vec<_> = (0..max_keys + extra_keys)
		.map(|i| (blake2_256(&i.encode()), (i as u32), (i as u32).encode()))
		.collect();

	let mut ext = ExtBuilder::default().existential_deposit(50).build();

	let trie = ext.execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let (addr, trie) = create_and_terminate(0);
		let account_id = <Test as Config>::AddressMapper::to_account_id(&addr);
		NativeDepositOf::<Test>::insert(&account_id, &ALICE, 1);

		// Put value into the contracts child trie
		for val in &vals {
			child::put(&trie, &blake2_256(&val.0), &val.1);
		}

		trie
	});

	// The lazy removal limit only applies to the backend but not to the overlay.
	// This commits all keys from the overlay to the backend.
	ext.commit_all().unwrap();

	ext.execute_with(|| {
		// Run the lazy removal
		ContractInfo::<Test>::process_deletion_queue_batch(&mut meter);

		// Weight should be exhausted because we could not even delete all keys
		assert!(!meter.can_consume(weight_per_key));

		let mut num_deleted = 0u32;
		let mut num_remaining = 0u32;

		for val in &vals {
			match child::get::<u32>(&trie, &blake2_256(&val.0)) {
				None => num_deleted += 1,
				Some(x) if x == val.1 => num_remaining += 1,
				Some(_) => panic!("Unexpected value in contract storage"),
			}
		}

		// All but one key is removed
		assert_eq!(num_deleted + num_remaining, vals.len() as u32);
		assert_eq!(num_deleted, max_keys);
		assert_eq!(num_remaining, extra_keys);
	});
}

#[test]
fn lazy_removal_does_no_run_on_low_remaining_weight() {
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let (_, trie) = create_and_terminate(0);
		let trie = &trie;

		// Put value into the contracts child trie
		child::put(trie, &[99], &42);
		assert_matches!(child::get(trie, &[99]), Some(42));

		// Assign a remaining weight which is too low for a successful deletion of the contract
		let low_remaining_weight =
			<<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_batch();

		// Run the lazy removal
		Contracts::on_idle(System::block_number(), low_remaining_weight);

		// Value should still be there, since remaining weight was too low for removal
		assert_matches!(child::get::<i32>(trie, &[99]), Some(42));

		// Run the lazy removal while deletion_queue is not full
		Contracts::on_initialize(System::block_number());

		// Value should still be there, since deletion_queue was not full
		assert_matches!(child::get::<i32>(trie, &[99]), Some(42));

		// Run on_idle with max remaining weight, this should remove the value
		Contracts::on_idle(System::block_number(), Weight::MAX);

		// Value should be gone
		assert_matches!(child::get::<i32>(trie, &[99]), None);
	});
}

#[test]
fn lazy_removal_does_not_use_all_weight() {
	let mut meter = WeightMeter::with_limit(Weight::from_parts(5_000_000_000, 100 * 1024));
	let mut ext = ExtBuilder::default().existential_deposit(50).build();

	let weight_per_key =
		<<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_per_trie_key(1)
			.saturating_sub(
				<<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_per_trie_key(0),
			);
	let weight_per_entry = <<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_per_entry()
		.saturating_sub(<<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_batch());
	let weight_per_native_key =
		<<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_per_native_deposit_key(1)
			.saturating_sub(
				<<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_per_native_deposit_key(
					0,
				),
			);

	let (trie, account_id, vals) = ext.execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let max_keys = ContractInfo::<Test>::deletion_budget(&meter)
			.saturating_sub(weight_per_entry)
			.saturating_sub(weight_per_native_key)
			.checked_div_per_component(&weight_per_key)
			.unwrap_or(0) as u32;
		assert!(max_keys > 0);

		// We create a contract with one less storage item than we can remove within the limit
		let vals: Vec<_> = (0..max_keys - 1)
			.map(|i| (blake2_256(&i.encode()), (i as u32), (i as u32).encode()))
			.collect();

		let (addr, trie) = create_and_terminate(0);
		let account_id = <Test as Config>::AddressMapper::to_account_id(&addr);
		NativeDepositOf::<Test>::insert(&account_id, &ALICE, 1);

		// Put value into the contracts child trie
		for val in &vals {
			child::put(&trie, &blake2_256(&val.0), &val.1);
		}

		(trie, account_id, vals)
	});

	// The lazy removal limit only applies to the backend but not to the overlay.
	// This commits all keys from the overlay to the backend.
	ext.commit_all().unwrap();

	ext.execute_with(|| {
		// Run the lazy removal
		ContractInfo::<Test>::process_deletion_queue_batch(&mut meter);
		let base_weight = <<Test as Config>::WeightInfo as WeightInfo>::deletion_queue_batch();
		let expected = base_weight +
			weight_per_entry +
			weight_per_native_key +
			weight_per_key.mul(vals.len() as _);
		assert_eq!(meter.consumed(), expected);
		assert!(NativeDepositOf::<Test>::iter_prefix(&account_id).next().is_none());

		// All the keys are removed
		for val in vals {
			assert_eq!(child::get::<u32>(&trie, &blake2_256(&val.0)), None);
		}
	});
}

#[test]
fn deletion_queue_ring_buffer_overflow() {
	let mut ext = ExtBuilder::default().existential_deposit(50).build();

	// setup the deletion queue with custom counters
	ext.execute_with(|| {
		let queue = DeletionQueueManager::from_test_values(u32::MAX - 1, u32::MAX - 1);
		<DeletionQueueCounter<Test>>::set(queue);
	});

	// commit the changes to the storage
	ext.commit_all().unwrap();

	ext.execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let mut tries: Vec<child::ChildInfo> = vec![];

		// add 3 contracts to the deletion queue
		for i in 0..3u8 {
			let (_, trie) = create_and_terminate(i);
			let trie = &trie;

			// Put value into the contracts child trie
			child::put(trie, &[99], &42);
			assert_matches!(child::get(trie, &[99]), Some(42));

			tries.push(trie.clone())
		}

		// Run single lazy removal
		Contracts::on_idle(System::block_number(), Weight::MAX);

		// The single lazy removal should have removed all queued tries
		for trie in tries.iter() {
			assert_matches!(child::get::<i32>(trie, &[99]), None);
		}

		// insert and delete counter values should go from u32::MAX - 1 to 1
		assert_eq!(<DeletionQueueCounter<Test>>::get().as_test_tuple(), (1, 1));
	})
}
#[test]
fn refcounter() {
	let (binary, code_hash) = compile_module("self_destruct_by_precompile").unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let min_balance = Contracts::min_balance();

		// Create two contracts with the same code and check that they do in fact share it.
		let Contract { addr: addr0, .. } = builder::bare_instantiate(Code::Upload(binary.clone()))
			.native_value(min_balance * 100)
			.salt(Some([0; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: addr1, .. } = builder::bare_instantiate(Code::Upload(binary.clone()))
			.native_value(min_balance * 100)
			.salt(Some([1; 32]))
			.build_and_unwrap_contract();
		assert_refcount!(code_hash, 2);

		// Sharing should also work with the usual instantiate call
		let Contract { addr: addr2, .. } = builder::bare_instantiate(Code::Existing(code_hash))
			.native_value(min_balance * 100)
			.salt(Some([2; 32]))
			.build_and_unwrap_contract();
		assert_refcount!(code_hash, 3);

		let (factory_binary, _) = compile_module("self_destruct_factory").unwrap();
		let Contract { addr: factory, .. } =
			builder::bare_instantiate(Code::Upload(factory_binary))
				.native_value(100_000)
				.build_and_unwrap_contract();
		let result = builder::bare_call(factory)
			.data(code_hash.as_bytes().to_vec())
			.build_and_unwrap_result();
		assert!(get_contract_checked(&H160::from_slice(&result.data[..20])).is_none());
		assert_refcount!(code_hash, 3);

		for addr in [addr0, addr1, addr2] {
			assert_ok!(builder::call(addr).build());
			assert!(get_contract_checked(&addr).is_some());
		}
		assert_refcount!(code_hash, 3);
		PristineCode::<Test>::get(code_hash).unwrap();
	});
}

#[test]
fn gas_estimation_for_subcalls() {
	let (caller_code, _caller_hash) = compile_module("call_with_limit").unwrap();
	let (dummy_code, _callee_hash) = compile_module("dummy").unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 2_000 * min_balance);

		let Contract { addr: addr_caller, .. } =
			builder::bare_instantiate(Code::Upload(caller_code))
				.native_value(min_balance * 100)
				.build_and_unwrap_contract();

		let Contract { addr: addr_dummy, .. } = builder::bare_instantiate(Code::Upload(dummy_code))
			.native_value(min_balance * 100)
			.build_and_unwrap_contract();

		// Run the test for all of those weight limits for the subcall
		let weights = [
			Weight::MAX,
			WEIGHT_LIMIT,
			WEIGHT_LIMIT * 2,
			WEIGHT_LIMIT / 5,
			Weight::from_parts(u64::MAX, WEIGHT_LIMIT.proof_size()),
			Weight::from_parts(WEIGHT_LIMIT.ref_time(), u64::MAX),
		];

		let (sub_addr, sub_input) = (addr_dummy.as_ref(), vec![]);

		for weight in weights {
			let input: Vec<u8> = sub_addr
				.iter()
				.cloned()
				.chain(weight.ref_time().to_le_bytes())
				.chain(weight.proof_size().to_le_bytes())
				.chain(sub_input.clone())
				.collect();

			// Call in order to determine the gas that is required for this call
			let result_orig = builder::bare_call(addr_caller).data(input.clone()).build();
			assert_ok!(&result_orig.result);
			assert_eq!(result_orig.weight_required, result_orig.weight_consumed);

			// Make the same call using the estimated gas. Should succeed.
			let result = builder::bare_call(addr_caller)
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit: result_orig.weight_required,
					deposit_limit: result_orig.storage_deposit.charge_or_zero().into(),
				})
				.data(input.clone())
				.build();
			assert_ok!(&result.result);

			// Check that it fails with too little ref_time
			let result = builder::bare_call(addr_caller)
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit: result_orig.weight_required.sub_ref_time(1),
					deposit_limit: result_orig.storage_deposit.charge_or_zero().into(),
				})
				.data(input.clone())
				.build();
			assert_err!(result.result, <Error<Test>>::OutOfGas);

			// Check that it fails with too little proof_size
			let result = builder::bare_call(addr_caller)
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit: result_orig.weight_required.sub_proof_size(1),
					deposit_limit: result_orig.storage_deposit.charge_or_zero().into(),
				})
				.data(input.clone())
				.build();
			assert_err!(result.result, <Error<Test>>::OutOfGas);
		}
	});
}

#[test]
fn call_runtime_reentrancy_guarded() {
	use crate::precompiles::Precompile;
	use alloy_core::sol_types::SolInterface;
	use precompiles::{INoInfo, NoInfo};

	let precompile_addr = H160(NoInfo::<Test>::MATCHER.base_address());

	let (callee_code, _callee_hash) = compile_module("dummy").unwrap();
	ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1000 * min_balance);
		let _ = <Test as Config>::Currency::set_balance(&CHARLIE, 1000 * min_balance);

		let Contract { addr: addr_callee, .. } =
			builder::bare_instantiate(Code::Upload(callee_code))
				.native_value(min_balance * 100)
				.salt(Some([1; 32]))
				.build_and_unwrap_contract();

		// Call pallet_revive call() dispatchable
		let call = RuntimeCall::Contracts(crate::Call::call {
			dest: addr_callee,
			value: 0,
			weight_limit: WEIGHT_LIMIT / 3,
			storage_deposit_limit: deposit_limit::<Test>(),
			data: vec![],
		})
		.encode();

		// Call runtime to re-enter back to contracts engine by
		// calling dummy contract
		let result = builder::bare_call(precompile_addr)
			.data(
				INoInfo::INoInfoCalls::callRuntime(INoInfo::callRuntimeCall { call: call.into() })
					.abi_encode(),
			)
			.build();
		// Call to runtime should fail because of the re-entrancy guard
		assert_err!(result.result, <Error<Test>>::ReenteredPallet);
	});
}

#[test]
fn upload_code_works() {
	let (binary, code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Drop previous events
		initialize_block(2);

		assert!(!PristineCode::<Test>::contains_key(&code_hash));
		assert_ok!(Contracts::upload_code(RuntimeOrigin::signed(ALICE), binary, 1_000,));
		// Ensure the contract was stored and get expected deposit amount to be reserved.
		expected_deposit(ensure_stored(code_hash));
	});
}

#[test]
fn upload_code_limit_too_low() {
	let (binary, _code_hash) = compile_module("dummy").unwrap();
	let deposit_expected = expected_deposit(binary.len());
	let deposit_insufficient = deposit_expected.saturating_sub(1);

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Drop previous events
		initialize_block(2);

		assert_noop!(
			Contracts::upload_code(RuntimeOrigin::signed(ALICE), binary, deposit_insufficient,),
			<Error<Test>>::StorageDepositLimitExhausted,
		);

		assert_eq!(System::events(), vec![]);
	});
}

#[test]
fn upload_code_not_enough_balance() {
	let (binary, _code_hash) = compile_module("dummy").unwrap();
	let deposit_expected = expected_deposit(binary.len());
	let deposit_insufficient = deposit_expected.saturating_sub(1);

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, deposit_insufficient);

		// Drop previous events
		initialize_block(2);

		assert_noop!(
			Contracts::upload_code(RuntimeOrigin::signed(ALICE), binary, 1_000,),
			<Error<Test>>::StorageDepositNotEnoughFunds,
		);

		assert_eq!(System::events(), vec![]);
	});
}

#[test]
fn remove_code_works() {
	let (binary, code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Drop previous events
		initialize_block(2);

		assert_ok!(Contracts::upload_code(RuntimeOrigin::signed(ALICE), binary, 1_000,));
		// Ensure the contract was stored and get expected deposit amount to be reserved.
		expected_deposit(ensure_stored(code_hash));
		assert_ok!(Contracts::remove_code(RuntimeOrigin::signed(ALICE), code_hash));
	});
}
#[test]
fn remove_code_wrong_origin() {
	let (binary, code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Drop previous events
		initialize_block(2);

		assert_ok!(Contracts::upload_code(RuntimeOrigin::signed(ALICE), binary, 1_000,));
		// Ensure the contract was stored and get expected deposit amount to be reserved.
		expected_deposit(ensure_stored(code_hash));

		assert_noop!(
			Contracts::remove_code(RuntimeOrigin::signed(BOB), code_hash),
			sp_runtime::traits::BadOrigin,
		);
	});
}

#[test]
fn remove_code_in_use() {
	let (binary, code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		assert_ok!(builder::instantiate_with_code(binary).build());

		// Drop previous events
		initialize_block(2);

		assert_noop!(
			Contracts::remove_code(RuntimeOrigin::signed(ALICE), code_hash),
			<Error<Test>>::CodeInUse,
		);

		assert_eq!(System::events(), vec![]);
	});
}

#[test]
fn remove_code_not_found() {
	let (_binary, code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Drop previous events
		initialize_block(2);

		assert_noop!(
			Contracts::remove_code(RuntimeOrigin::signed(ALICE), code_hash),
			<Error<Test>>::CodeNotFound,
		);

		assert_eq!(System::events(), vec![]);
	});
}

#[test]
fn instantiate_with_zero_balance_works() {
	let (binary, code_hash) = compile_module("dummy").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Drop previous events
		initialize_block(2);

		// Instantiate the BOB contract.
		let Contract { addr, account_id } =
			builder::bare_instantiate(Code::Upload(binary)).build_and_unwrap_contract();

		// Ensure the contract was stored and get expected deposit amount to be reserved.
		expected_deposit(ensure_stored(code_hash));

		// Make sure the account exists even though no free balance was send
		assert!(System::account_exists(&account_id));
		assert_eq!(<Test as Config>::Currency::free_balance(&account_id), 0);
		assert_eq!(
			<Test as Config>::Currency::total_balance(&account_id),
			contract_base_deposit(&addr)
		);

		let pgas_ed =
			<Assets as frame_support::traits::tokens::fungibles::Inspect<_>>::minimum_balance(
				PGAS_ASSET_ID,
			);
		assert_eq!(
			System::events(),
			vec![
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::TransferAndHold {
						source: ALICE,
						dest: Pallet::<Test>::account_id(),
						transferred: get_code_deposit(&code_hash),
						reason: <Test as Config>::RuntimeHoldReason::Contracts(
							HoldReason::CodeUploadDepositReserve,
						),
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::System(frame_system::Event::NewAccount {
						account: account_id.clone(),
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Assets(pallet_assets::Event::Issued {
						asset_id: PGAS_ASSET_ID,
						owner: account_id.clone(),
						amount: pgas_ed,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::AssetsFreezer(pallet_assets_freezer::Event::Frozen {
						who: account_id.clone(),
						asset_id: PGAS_ASSET_ID,
						amount: pgas_ed,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Contracts(crate::Event::Instantiated {
						deployer: ALICE_ADDR,
						contract: addr,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::Endowed {
						account: account_id.clone(),
						free_balance: 0,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::TransferAndHold {
						reason: <Test as Config>::RuntimeHoldReason::Contracts(
							HoldReason::StorageDepositReserve,
						),
						source: ALICE,
						dest: account_id,
						transferred: contract_base_deposit(&addr),
					}),
					topics: vec![],
				},
			]
		);
	});
}

#[test]
fn instantiate_with_below_existential_deposit_works() {
	let (binary, code_hash) = compile_module("dummy").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let min_balance = Contracts::min_balance();
		let value = 50;

		// Drop previous events
		initialize_block(2);

		// Instantiate the BOB contract.
		let Contract { addr, account_id } = builder::bare_instantiate(Code::Upload(binary))
			.native_value(value)
			.build_and_unwrap_contract();

		// Ensure the contract was stored and get expected deposit amount to be reserved.
		expected_deposit(ensure_stored(code_hash));
		// Make sure the account exists even though not enough free balance was send
		assert_eq!(<Test as Config>::Currency::free_balance(&account_id), min_balance + value);
		assert_eq!(
			<Test as Config>::Currency::total_balance(&account_id),
			min_balance + value + contract_base_deposit(&addr)
		);

		let pgas_ed =
			<Assets as frame_support::traits::tokens::fungibles::Inspect<_>>::minimum_balance(
				PGAS_ASSET_ID,
			);
		assert_eq!(
			System::events(),
			vec![
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::TransferAndHold {
						source: ALICE,
						dest: Pallet::<Test>::account_id(),
						transferred: get_code_deposit(&code_hash),
						reason: <Test as Config>::RuntimeHoldReason::Contracts(
							HoldReason::CodeUploadDepositReserve,
						),
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::System(frame_system::Event::NewAccount {
						account: account_id.clone()
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Assets(pallet_assets::Event::Issued {
						asset_id: PGAS_ASSET_ID,
						owner: account_id.clone(),
						amount: pgas_ed,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::AssetsFreezer(pallet_assets_freezer::Event::Frozen {
						who: account_id.clone(),
						asset_id: PGAS_ASSET_ID,
						amount: pgas_ed,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::Endowed {
						account: account_id.clone(),
						free_balance: min_balance,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::Transfer {
						from: ALICE,
						to: account_id.clone(),
						amount: min_balance,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::Transfer {
						from: ALICE,
						to: account_id.clone(),
						amount: 50,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Contracts(crate::Event::Instantiated {
						deployer: ALICE_ADDR,
						contract: addr,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::TransferAndHold {
						reason: <Test as Config>::RuntimeHoldReason::Contracts(
							HoldReason::StorageDepositReserve,
						),
						source: ALICE,
						dest: account_id.clone(),
						transferred: contract_base_deposit(&addr),
					}),
					topics: vec![],
				},
			]
		);
	});
}

#[test]
fn storage_deposit_works() {
	let (binary, _code_hash) = compile_module("multi_store").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr, account_id } =
			builder::bare_instantiate(Code::Upload(binary)).build_and_unwrap_contract();

		let mut deposit = contract_base_deposit(&addr);

		// Drop previous events
		initialize_block(2);

		// Create storage
		assert_ok!(builder::call(addr).value(42).data((50u32, 20u32).encode()).build());
		// 4 is for creating 2 storage items
		// 48 is for each of the keys
		let charged0 = 4 + 50 + 20 + 48 + 48;
		deposit += charged0;
		assert_eq!(get_contract(&addr).total_deposit(), deposit);

		// Add more storage (but also remove some)
		assert_ok!(builder::call(addr).data((100u32, 10u32).encode()).build());
		let charged1 = 50 - 10;
		deposit += charged1;
		assert_eq!(get_contract(&addr).total_deposit(), deposit);

		// Remove more storage (but also add some)
		assert_ok!(builder::call(addr).data((10u32, 20u32).encode()).build());
		let refunded0 = 90 - 10;
		deposit -= refunded0;
		assert_eq!(get_contract(&addr).total_deposit(), deposit);

		assert_eq!(
			System::events(),
			vec![
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::Transfer {
						from: ALICE,
						to: account_id.clone(),
						amount: Contracts::min_balance(),
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::Transfer {
						from: ALICE,
						to: account_id.clone(),
						amount: 42,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::TransferAndHold {
						reason: <Test as Config>::RuntimeHoldReason::Contracts(
							HoldReason::StorageDepositReserve,
						),
						source: ALICE,
						dest: account_id.clone(),
						transferred: charged0,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::TransferAndHold {
						reason: <Test as Config>::RuntimeHoldReason::Contracts(
							HoldReason::StorageDepositReserve,
						),
						source: ALICE,
						dest: account_id.clone(),
						transferred: charged1,
					}),
					topics: vec![],
				},
				EventRecord {
					phase: Phase::Initialization,
					event: RuntimeEvent::Balances(pallet_balances::Event::TransferOnHold {
						reason: <Test as Config>::RuntimeHoldReason::Contracts(
							HoldReason::StorageDepositReserve,
						),
						source: account_id.clone(),
						dest: ALICE,
						amount: refunded0,
					}),
					topics: vec![],
				},
			]
		);
	});
}

#[test]
fn storage_deposit_callee_works() {
	let (binary_caller, _code_hash_caller) = compile_module("call").unwrap();
	let (binary_callee, _code_hash_callee) = compile_module("store_call").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create both contracts: Constructors do nothing.
		let Contract { addr: addr_caller, .. } =
			builder::bare_instantiate(Code::Upload(binary_caller)).build_and_unwrap_contract();
		let Contract { addr: addr_callee, .. } =
			builder::bare_instantiate(Code::Upload(binary_callee)).build_and_unwrap_contract();

		assert_ok!(builder::call(addr_caller).data((100u32, &addr_callee).encode()).build());

		let callee = get_contract(&addr_callee);
		let deposit = DepositPerByte::get() * 100 + DepositPerItem::get() * 1 + 48;

		assert_eq!(Pallet::<Test>::evm_balance(&addr_caller), U256::zero());
		assert_eq!(callee.total_deposit(), deposit + contract_base_deposit(&addr_callee));
	});
}

#[test]
fn set_code_extrinsic() {
	let (binary, code_hash) = compile_module("dummy").unwrap();
	let (new_binary, new_code_hash) = compile_module("crypto_hash_keccak_256").unwrap();

	assert_ne!(code_hash, new_code_hash);

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(binary)).build_and_unwrap_contract();

		assert_ok!(Contracts::upload_code(
			RuntimeOrigin::signed(ALICE),
			new_binary,
			deposit_limit::<Test>(),
		));

		// Drop previous events
		initialize_block(2);

		assert_eq!(get_contract(&addr).code_hash, code_hash);
		assert_refcount!(&code_hash, 1);
		assert_refcount!(&new_code_hash, 0);

		// only root can execute this extrinsic
		assert_noop!(
			Contracts::set_code(RuntimeOrigin::signed(ALICE), addr, new_code_hash),
			sp_runtime::traits::BadOrigin,
		);
		assert_eq!(get_contract(&addr).code_hash, code_hash);
		assert_refcount!(&code_hash, 1);
		assert_refcount!(&new_code_hash, 0);
		assert_eq!(System::events(), vec![]);

		// contract must exist
		assert_noop!(
			Contracts::set_code(RuntimeOrigin::root(), BOB_ADDR, new_code_hash),
			<Error<Test>>::ContractNotFound,
		);
		assert_eq!(get_contract(&addr).code_hash, code_hash);
		assert_refcount!(&code_hash, 1);
		assert_refcount!(&new_code_hash, 0);
		assert_eq!(System::events(), vec![]);

		// new code hash must exist
		assert_noop!(
			Contracts::set_code(RuntimeOrigin::root(), addr, Default::default()),
			<Error<Test>>::CodeNotFound,
		);
		assert_eq!(get_contract(&addr).code_hash, code_hash);
		assert_refcount!(&code_hash, 1);
		assert_refcount!(&new_code_hash, 0);
		assert_eq!(System::events(), vec![]);

		// successful call
		assert_ok!(Contracts::set_code(RuntimeOrigin::root(), addr, new_code_hash));
		assert_eq!(get_contract(&addr).code_hash, new_code_hash);
		assert!(PristineCode::<Test>::get(&code_hash).is_none());
		assert_refcount!(&new_code_hash, 1);
	});
}

#[test]
fn slash_cannot_kill_account() {
	let (binary, _code_hash) = compile_module("dummy").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let value = 700;
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let min_balance = Contracts::min_balance();

		let Contract { addr, account_id } = builder::bare_instantiate(Code::Upload(binary))
			.native_value(value)
			.build_and_unwrap_contract();

		// Drop previous events
		initialize_block(2);

		let info_deposit = contract_base_deposit(&addr);

		assert_eq!(
			get_balance_on_hold(&HoldReason::StorageDepositReserve.into(), &account_id),
			info_deposit
		);

		assert_eq!(
			<Test as Config>::Currency::total_balance(&account_id),
			info_deposit + value + min_balance
		);

		// Try to destroy the account of the contract by slashing the total balance.
		// The account does not get destroyed because slashing only affects the balance held
		// under certain `reason`. Slashing can for example happen if the contract takes part
		// in staking.
		let _ = <Test as Config>::Currency::slash(
			&HoldReason::StorageDepositReserve.into(),
			&account_id,
			<Test as Config>::Currency::total_balance(&account_id),
		);

		// Slashing only removed the balance held.
		assert_eq!(<Test as Config>::Currency::total_balance(&account_id), value + min_balance);
	});
}

#[test]
fn contract_reverted() {
	let (binary, code_hash) = compile_module("return_with_data").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let flags = ReturnFlags::REVERT;
		let buffer = [4u8, 8, 15, 16, 23, 42];
		let input = (flags.bits(), buffer).encode();

		// We just upload the code for later use
		assert_ok!(Contracts::upload_code(
			RuntimeOrigin::signed(ALICE),
			binary.clone(),
			deposit_limit::<Test>(),
		));

		// Calling extrinsic: revert leads to an error
		assert_err_ignore_postinfo!(
			builder::instantiate(code_hash).data(input.clone()).build(),
			<Error<Test>>::ContractReverted,
		);

		// Calling extrinsic: revert leads to an error
		assert_err_ignore_postinfo!(
			builder::instantiate_with_code(binary).data(input.clone()).build(),
			<Error<Test>>::ContractReverted,
		);

		// Calling directly: revert leads to success but the flags indicate the error
		// This is just a different way of transporting the error that allows the read out
		// the `data` which is only there on success. Obviously, the contract isn't
		// instantiated.
		let result = builder::bare_instantiate(Code::Existing(code_hash))
			.data(input.clone())
			.build_and_unwrap_result();
		assert_eq!(result.result.flags, flags);
		assert_eq!(result.result.data, buffer);
		assert!(!<AccountInfoOf<Test>>::contains_key(result.addr));

		// Pass empty flags and therefore successfully instantiate the contract for later use.
		let Contract { addr, .. } = builder::bare_instantiate(Code::Existing(code_hash))
			.data(ReturnFlags::empty().bits().encode())
			.build_and_unwrap_contract();

		// Calling extrinsic: revert leads to an error
		assert_err_ignore_postinfo!(
			builder::call(addr).data(input.clone()).build(),
			<Error<Test>>::ContractReverted,
		);

		// Calling directly: revert leads to success but the flags indicate the error
		let result = builder::bare_call(addr).data(input).build_and_unwrap_result();
		assert_eq!(result.flags, flags);
		assert_eq!(result.data, buffer);
	});
}

#[test]
fn storage_deposit_limit_is_enforced() {
	let (binary, _code_hash) = compile_module("store_call").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let min_balance = Contracts::min_balance();

		// Setting insufficient storage_deposit should fail.
		assert_err!(
			builder::bare_instantiate(Code::Upload(binary.clone()))
				// expected deposit is 2 * ed + 3 for the call
				.transaction_limits(TransactionLimits::WeightAndDeposit {
					weight_limit: Default::default(),
					deposit_limit: (2 * min_balance + 3 - 1).into()
				})
				.build()
				.result,
			<Error<Test>>::StorageDepositLimitExhausted,
		);

		// Instantiate the BOB contract.
		let Contract { addr, account_id } =
			builder::bare_instantiate(Code::Upload(binary)).build_and_unwrap_contract();

		let info_deposit = contract_base_deposit(&addr);
		assert_eq!(get_contract(&addr).total_deposit(), info_deposit);
		assert_eq!(
			<Test as Config>::Currency::total_balance(&account_id),
			info_deposit,
			"the contract holds nothing but its deposit",
		);

		// Create 1 byte of storage with a price of per byte,
		// setting insufficient deposit limit, as it requires 3 Balance:
		// 2 for the item added + 1 (value) + 48 (key)
		assert_err_ignore_postinfo!(
			builder::call(addr)
				.storage_deposit_limit(50)
				.data(1u32.to_le_bytes().to_vec())
				.build(),
			<Error<Test>>::StorageDepositLimitExhausted,
		);

		// now with enough limit
		assert_ok!(
			builder::call(addr)
				.storage_deposit_limit(51)
				.data(1u32.to_le_bytes().to_vec())
				.build()
		);

		// Use 4 more bytes of the storage for the same item, which requires 4 Balance.
		// Should fail as DefaultDepositLimit is 3 and hence isn't enough.
		assert_err_ignore_postinfo!(
			builder::call(addr)
				.storage_deposit_limit(3)
				.data(5u32.to_le_bytes().to_vec())
				.build(),
			<Error<Test>>::StorageDepositLimitExhausted,
		);
	});
}

#[test]
fn deposit_limit_in_nested_calls() {
	let (binary_caller, _code_hash_caller) = compile_module("create_storage_and_call").unwrap();
	let (binary_callee, _code_hash_callee) = compile_module("store_call").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create both contracts: Constructors do nothing.
		let Contract { addr: addr_caller, .. } =
			builder::bare_instantiate(Code::Upload(binary_caller)).build_and_unwrap_contract();
		let Contract { addr: addr_callee, .. } =
			builder::bare_instantiate(Code::Upload(binary_callee)).build_and_unwrap_contract();

		// Create 100 bytes of storage with a price of per byte
		// This is 100 Balance + 2 Balance for the item
		// 48 for the key
		assert_ok!(
			builder::call(addr_callee)
				.storage_deposit_limit(102 + 48)
				.data(100u32.to_le_bytes().to_vec())
				.build()
		);

		// We do not remove any storage but add a storage item of 12 bytes in the caller
		// contract. This would cost 12 + 2 + 72 = 86 Balance.
		// The nested call doesn't get a special limit, which is set by passing `u64::MAX` to it.
		// This should fail as the specified parent's limit is less than the cost: 13 <
		// 14.
		assert_err_ignore_postinfo!(
			builder::call(addr_caller)
				.storage_deposit_limit(85)
				.data((100u32, &addr_callee, U256::MAX).encode())
				.build(),
			<Error<Test>>::StorageDepositLimitExhausted,
		);

		// Now we specify the parent's limit high enough to cover the caller's storage
		// additions. However, we use a single byte more in the callee, hence the storage
		// deposit should be 87 Balance.
		// The nested call doesn't get a special limit, which is set by passing `u64::MAX` to it.
		// This should fail as the specified parent's limit is less than the cost: 86 < 87
		assert_err_ignore_postinfo!(
			builder::call(addr_caller)
				.storage_deposit_limit(86)
				.data((101u32, &addr_callee, &U256::MAX).encode())
				.build(),
			<Error<Test>>::StorageDepositLimitExhausted,
		);

		// The parents storage deposit limit doesn't matter as the sub calls limit
		// is enforced eagerly. However, we set a special deposit limit of 1 Balance for the
		// nested call. This should fail as callee adds up 2 bytes to the storage, meaning
		// that the nested call should have a deposit limit of at least 2 Balance. The
		// sub-call should be rolled back, which is covered by the next test case.
		let ret = builder::bare_call(addr_caller)
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit: u128::MAX,
			})
			.data((102u32, &addr_callee, U256::from(1u64)).encode())
			.build_and_unwrap_result();
		assert_return_code!(ret, RuntimeReturnCode::OutOfResources);

		// Refund in the callee contract but not enough to cover the Balance required by the
		// caller. Note that if previous sub-call wouldn't roll back, this call would pass
		// making the test case fail. We don't set a special limit for the nested call here.
		assert_err_ignore_postinfo!(
			builder::call(addr_caller)
				.storage_deposit_limit(0)
				.data((87u32, &addr_callee, &U256::MAX.to_little_endian()).encode())
				.build(),
			<Error<Test>>::StorageDepositLimitExhausted,
		);

		let _ = <Test as Config>::Currency::set_balance(&ALICE, 511);

		// Require more than the sender's balance.
		// Limit the sub call to little balance so it should fail in there
		let ret = builder::bare_call(addr_caller)
			.data((416, &addr_callee, U256::from(1u64)).encode())
			.build_and_unwrap_result();
		assert_return_code!(ret, RuntimeReturnCode::OutOfResources);

		// Free up a bit of storage in the callee but not enough for the caller to
		// create a new item
		assert_err_ignore_postinfo!(
			builder::call(addr_caller)
				.storage_deposit_limit(78)
				.data((95u32, &addr_callee, U256::from(1u64)).encode())
				.build(),
			<Error<Test>>::StorageDepositLimitExhausted,
		);

		// Free up enough storage in the callee so that the caller can create a new item
		// We set the special deposit limit of 1 Balance for the nested call, which isn't
		// enforced as callee frees up storage. This should pass.
		assert_ok!(
			builder::call(addr_caller)
				.storage_deposit_limit(78)
				.data((0u32, &addr_callee, U256::from(1u64)).encode())
				.build()
		);
	});
}

#[test]
fn deposit_limit_in_nested_instantiate() {
	let (binary_caller, _code_hash_caller) =
		compile_module("create_storage_and_instantiate").unwrap();
	let (binary_callee, code_hash_callee) = compile_module("store_deploy").unwrap();
	const ED: u128 = 5;
	ExtBuilder::default().existential_deposit(ED).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let _ = <Test as Config>::Currency::set_balance(&BOB, 1_000_000);
		// Create caller contract
		let Contract { addr: addr_caller, account_id: caller_id } =
			builder::bare_instantiate(Code::Upload(binary_caller))
				.native_value(10_000) // this balance is later passed to the deployed contract
				.build_and_unwrap_contract();
		// Deploy a contract to get its occupied storage size
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(binary_callee))
			.data(vec![0, 0, 0, 0])
			.build_and_unwrap_contract();

		// A storage item with no data costs 2 for the item and 48 for its key.
		let empty_item_deposit = 2 + 48;

		// This is the deposit we expect to be charged just for instantiatiting the callee.
		//
		// - callee_info_len + 2 for storing the new contract info
		// - the deposit for depending on a code hash
		// - the empty storage item created in the callee constructor
		let callee_min_deposit = {
			let callee_info_len =
				AccountInfo::<Test>::load_contract(&addr).unwrap().encoded_size() as u128;
			let code_deposit = lockup_deposit(&code_hash_callee);
			let account_deposit = ContractInfo::<Test>::account_deposit();
			let ed_paid_with_the_value = ED;
			callee_info_len +
				code_deposit + 2 +
				account_deposit +
				ed_paid_with_the_value +
				empty_item_deposit
		};

		// The parent just stores an item of the passed size so at least
		// we need to pay for the item itself.
		// stores 2 storage items: one before the subcall and one after
		let caller_min_deposit = callee_min_deposit + 2 * empty_item_deposit;

		// The smallest deposit limit with which the child instantiate succeeds when caller and
		// callee store one byte each.
		//
		// After the caller's 1st storage item, the callee gets 63/64 of what the caller has left.
		// For that to cover the callee's deposit, the caller needs 64/63 of that deposit left.
		// The caller's 2nd storage item fits in the 1/64 the caller keeps.
		let caller_min_deposit_limit = {
			let storage_len = 1;
			let caller_item_deposit = empty_item_deposit + storage_len;
			let callee_deposit = callee_min_deposit + storage_len;
			let callee_eip_150_peak = (callee_deposit * 64).div_ceil(63);
			assert!(callee_eip_150_peak - callee_deposit >= caller_item_deposit);
			caller_item_deposit + callee_eip_150_peak
		};

		// Fail in callee.
		//
		// We still fail in the sub call because we enforce limits on return from a contract.
		// Sub calls return first so they are checked first.
		let ret = builder::bare_call(addr_caller)
			.origin(RuntimeOrigin::signed(BOB))
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit: 155,
			})
			.data((&code_hash_callee, 100u32, &U256::MAX.to_little_endian()).encode())
			.build_and_unwrap_result();
		assert_return_code!(ret, RuntimeReturnCode::OutOfResources);
		// The charges made on instantiation should be rolled back.
		assert_eq!(<Test as Config>::Currency::free_balance(&BOB), 1_000_000);

		// Fail in the callee with bytes.
		//
		// Same as above but stores one byte in both caller and callee. The transaction's limit
		// covers the callee, so only the callee's own limit, one below its deposit, makes it fail.
		let ret = builder::bare_call(addr_caller)
			.origin(RuntimeOrigin::signed(BOB))
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit: caller_min_deposit_limit,
			})
			.data((&code_hash_callee, 1u32, U256::from(callee_min_deposit)).encode())
			.build_and_unwrap_result();
		assert_return_code!(ret, RuntimeReturnCode::OutOfResources);
		// The charges made on the instantiation should be rolled back.
		assert_eq!(<Test as Config>::Currency::free_balance(&BOB), 1_000_000);

		// Fail in the caller with bytes.
		//
		// Callee succeeds but caller fails on its 2nd storage operation. The limit is the
		// smallest with which the callee succeeds, which leaves the caller less than its 2nd
		// storage item costs.
		let storage_len = 50u32;
		let caller_deposit = empty_item_deposit + storage_len as u128;
		let callee_deposit = callee_min_deposit + storage_len as u128;
		let callee_eip_150_peak = (callee_deposit * 64).div_ceil(63);
		let caller_total_deposit = callee_eip_150_peak + caller_deposit;
		let eip_150_retained = callee_eip_150_peak.div_ceil(64);
		assert!(
			eip_150_retained < caller_deposit,
			"eip_150_retained ({eip_150_retained}) must be < caller_deposit ({caller_deposit})"
		);

		let ret = builder::bare_call(addr_caller)
			.origin(RuntimeOrigin::signed(BOB))
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit: caller_total_deposit,
			})
			.data((&code_hash_callee, storage_len, U256::from(callee_deposit)).encode())
			.build();
		assert_err!(ret.result, <Error<Test>>::StorageDepositLimitExhausted);
		// The charges made on the instantiation should be rolled back.
		assert_eq!(<Test as Config>::Currency::free_balance(&BOB), 1_000_000);

		// Fail in the callee one below the smallest limit.
		//
		// The callee's 63/64 share is then below the deposit it charges.
		let ret = builder::bare_call(addr_caller)
			.origin(RuntimeOrigin::signed(BOB))
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit: caller_min_deposit_limit - 1,
			})
			.data((&code_hash_callee, 1u32, U256::from(callee_min_deposit + 1)).encode())
			.build_and_unwrap_result();
		assert_return_code!(ret, RuntimeReturnCode::OutOfResources);
		// The charges made on the instantiation should be rolled back.
		assert_eq!(<Test as Config>::Currency::free_balance(&BOB), 1_000_000);

		// Set enough deposit limit for the child instantiate. This should succeed.
		let result = builder::bare_call(addr_caller)
			.origin(RuntimeOrigin::signed(BOB))
			.transaction_limits(TransactionLimits::WeightAndDeposit {
				weight_limit: WEIGHT_LIMIT,
				deposit_limit: caller_min_deposit_limit.into(),
			})
			.data((&code_hash_callee, 1u32, U256::from(callee_min_deposit + 1)).encode())
			.build();

		let returned = result.result.unwrap();
		assert!(!returned.did_revert());

		// All balance of the caller except ED has been transferred to the callee.
		// No deposit has been taken from it.
		assert_eq!(<Test as Config>::Currency::free_balance(&caller_id), ED);
		// Get address of the deployed contract.
		let addr_callee = H160::from_slice(&returned.data[0..20]);
		let callee_account_id = <Test as Config>::AddressMapper::to_account_id(&addr_callee);
		// 10_000 should be sent to callee from the caller contract, plus ED to be sent from the
		// origin.
		assert_eq!(<Test as Config>::Currency::free_balance(&callee_account_id), 10_000 + ED);
		// The origin should be charged with what the outer call consumed
		assert_eq!(
			<Test as Config>::Currency::free_balance(&BOB),
			1_000_000 - (caller_min_deposit + 3),
		);
		assert_eq!(result.storage_deposit.charge_or_zero(), (caller_min_deposit + 3));
	});
}

#[test]
fn deposit_limit_honors_liquidity_restrictions() {
	let (binary, _code_hash) = compile_module("store_call").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let min_balance = Contracts::min_balance();
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let _ = <Test as Config>::Currency::set_balance(&BOB, min_balance);

		// Instantiate the BOB contract.
		let Contract { addr, account_id } =
			builder::bare_instantiate(Code::Upload(binary)).build_and_unwrap_contract();

		let info_deposit = contract_base_deposit(&addr);
		assert_eq!(get_contract(&addr).total_deposit(), info_deposit);
		assert_eq!(
			<Test as Config>::Currency::total_balance(&account_id),
			info_deposit,
			"the contract holds nothing but its deposit",
		);

		assert_err_ignore_postinfo!(
			builder::call(addr)
				.origin(RuntimeOrigin::signed(BOB))
				.storage_deposit_limit(10_000)
				.data(100u32.to_le_bytes().to_vec())
				.build(),
			<Error<Test>>::StorageDepositNotEnoughFunds,
		);
	});
}

#[test]
fn deposit_limit_honors_existential_deposit() {
	let (binary, _code_hash) = compile_module("store_call").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let _ = <Test as Config>::Currency::set_balance(&BOB, 300);

		// Instantiate the BOB contract.
		let Contract { addr, account_id } =
			builder::bare_instantiate(Code::Upload(binary)).build_and_unwrap_contract();

		let info_deposit = contract_base_deposit(&addr);

		assert_eq!(get_contract(&addr).total_deposit(), info_deposit);
		assert_eq!(
			<Test as Config>::Currency::total_balance(&account_id),
			info_deposit,
			"the contract holds nothing but its deposit",
		);

		// check that the deposit can't bring the account below the existential deposit
		assert_err_ignore_postinfo!(
			builder::call(addr)
				.origin(RuntimeOrigin::signed(BOB))
				.storage_deposit_limit(10_000)
				.data(100u32.to_le_bytes().to_vec())
				.build(),
			<Error<Test>>::StorageDepositNotEnoughFunds,
		);
		assert_eq!(<Test as Config>::Currency::free_balance(&BOB), 300);
	});
}

#[test]
fn block_hash_works() {
	let (code, _) = compile_module("block_hash").unwrap();

	ExtBuilder::default().existential_deposit(1).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// The genesis config sets to the block number to 1

		// Store block hash in pallet-revive BlockHash mapping
		let block_hash = H256::from([1; 32]);
		crate::BlockHash::<Test>::insert(
			crate::BlockNumberFor::<Test>::from(0u32),
			H256::from(block_hash),
		);

		assert_ok!(
			builder::call(addr)
				.data((U256::zero(), H256::from(block_hash)).encode())
				.build()
		);

		// A block number out of range returns the zero value
		assert_ok!(builder::call(addr).data((U256::from(1), H256::zero()).encode()).build());
	});
}

#[test]
fn block_author_works() {
	let (code, _) = compile_module("block_author").unwrap();

	ExtBuilder::default().existential_deposit(1).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// The fixture asserts the input to match the find_author API method output.
		assert_ok!(builder::call(addr).data(EVE_ADDR.encode()).build());
	});
}

#[test]
fn root_cannot_upload_code() {
	let (binary, _) = compile_module("dummy").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		assert_noop!(
			Contracts::upload_code(RuntimeOrigin::root(), binary, deposit_limit::<Test>()),
			DispatchError::BadOrigin,
		);
	});
}

#[test]
fn root_cannot_remove_code() {
	let (_, code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		assert_noop!(
			Contracts::remove_code(RuntimeOrigin::root(), code_hash),
			DispatchError::BadOrigin,
		);
	});
}

#[test]
fn signed_cannot_set_code() {
	let (_, code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		assert_noop!(
			Contracts::set_code(RuntimeOrigin::signed(ALICE), BOB_ADDR, code_hash),
			DispatchError::BadOrigin,
		);
	});
}

#[test]
fn none_cannot_call_code() {
	ExtBuilder::default().build().execute_with(|| {
		assert_err_ignore_postinfo!(
			builder::call(BOB_ADDR).origin(RuntimeOrigin::none()).build(),
			DispatchError::BadOrigin,
		);
	});
}

#[test]
fn root_can_call() {
	let (binary, _) = compile_module("dummy").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(binary)).build_and_unwrap_contract();

		// Call the contract.
		assert_ok!(builder::call(addr).origin(RuntimeOrigin::root()).build());
	});
}

#[test]
fn root_cannot_instantiate_with_code() {
	let (binary, _) = compile_module("dummy").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		assert_err_ignore_postinfo!(
			builder::instantiate_with_code(binary).origin(RuntimeOrigin::root()).build(),
			DispatchError::BadOrigin
		);
	});
}

#[test]
fn root_cannot_instantiate() {
	let (_, code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		assert_err_ignore_postinfo!(
			builder::instantiate(code_hash).origin(RuntimeOrigin::root()).build(),
			DispatchError::BadOrigin
		);
	});
}

#[test]
fn only_upload_origin_can_upload() {
	let (binary, _) = compile_module("dummy").unwrap();
	UploadAccount::set(Some(ALICE));
	ExtBuilder::default().build().execute_with(|| {
		let _ = Balances::set_balance(&ALICE, 1_000_000);
		let _ = Balances::set_balance(&BOB, 1_000_000);

		assert_err!(
			Contracts::upload_code(RuntimeOrigin::root(), binary.clone(), deposit_limit::<Test>(),),
			DispatchError::BadOrigin
		);

		assert_err!(
			Contracts::upload_code(
				RuntimeOrigin::signed(BOB),
				binary.clone(),
				deposit_limit::<Test>(),
			),
			DispatchError::BadOrigin
		);

		// Only alice is allowed to upload contract code.
		assert_ok!(Contracts::upload_code(
			RuntimeOrigin::signed(ALICE),
			binary.clone(),
			deposit_limit::<Test>(),
		));
	});
}

#[test]
fn only_instantiation_origin_can_instantiate() {
	let (code, code_hash) = compile_module("dummy").unwrap();
	InstantiateAccount::set(Some(ALICE));
	ExtBuilder::default().build().execute_with(|| {
		let _ = Balances::set_balance(&ALICE, 1_000_000);
		let _ = Balances::set_balance(&BOB, 1_000_000);

		assert_err_ignore_postinfo!(
			builder::instantiate_with_code(code.clone())
				.origin(RuntimeOrigin::root())
				.build(),
			DispatchError::BadOrigin
		);

		assert_err_ignore_postinfo!(
			builder::instantiate_with_code(code.clone())
				.origin(RuntimeOrigin::signed(BOB))
				.build(),
			DispatchError::BadOrigin
		);

		// Only Alice can instantiate
		assert_ok!(builder::instantiate_with_code(code).build());

		// Bob cannot instantiate with either `instantiate_with_code` or `instantiate`.
		assert_err_ignore_postinfo!(
			builder::instantiate(code_hash).origin(RuntimeOrigin::signed(BOB)).build(),
			DispatchError::BadOrigin
		);
	});
}

/// EVM init code that returns the one-byte runtime `runtime`.
fn evm_init_code_returning(runtime: u8) -> Vec<u8> {
	vec![0x60, 0x01, 0x60, 0x0c, 0x60, 0x00, 0x39, 0x60, 0x01, 0x60, 0x00, 0xf3, runtime]
}

/// The errors of the eth calls that reverted so far in this block (`EthExtrinsicRevert`).
fn eth_reverts() -> Vec<DispatchError> {
	System::events()
		.into_iter()
		.filter_map(|record| match record.event {
			RuntimeEvent::Contracts(crate::Event::EthExtrinsicRevert { dispatch_error }) => {
				Some(dispatch_error)
			},
			_ => None,
		})
		.collect()
}

/// The `CodeInfo` of the one-byte EVM runtime `runtime`, if it is stored.
fn evm_runtime_code_info(runtime: u8) -> Option<crate::CodeInfo<Test>> {
	crate::CodeInfoOf::<Test>::get(H256(sp_io::hashing::keccak_256(&[runtime])))
}

/// Quip policy: an EVM create is checked by `InstantiateOrigin` alone. An account that may
/// instantiate but not upload creates EVM code through the extrinsic, the `eth_transact` path and
/// the dry run, and owns the created code with its deposit.
#[test]
fn evm_create_needs_only_the_instantiate_origin() {
	UploadAccount::set(Some(ALICE));
	ExtBuilder::default().build().execute_with(|| {
		let _ = Balances::set_balance(&BOB, 1_000_000_000);
		let init = evm_init_code_returning(0x00);
		let bob_before = Balances::free_balance(&BOB);

		// `instantiate_with_code`.
		assert_ok!(
			builder::instantiate_with_code(init.clone())
				.origin(RuntimeOrigin::signed(BOB))
				.build()
		);
		let info = evm_runtime_code_info(0x00).expect("the created code");
		assert_eq!(info.owner(), &BOB, "the instantiating account owns the code");
		assert!(info.deposit() > 0, "and pays its deposit");
		assert!(
			Balances::free_balance(&BOB) <= bob_before - info.deposit(),
			"the code deposit left BOB's free balance"
		);

		// `eth_instantiate_with_code`, what an `eth_transact` create becomes. A failed eth call
		// is rolled back and still dispatches `Ok`, so the create is checked by state: its own
		// runtime `0x01` is stored, owned by BOB, and nothing reverted. The transaction fee hold
		// is funded as the eth path settles its fee from it.
		assert!(evm_runtime_code_info(0x01).is_none());
		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(
			1_000_000_000_000_000,
		));
		assert_ok!(
			builder::eth_instantiate_with_code(evm_init_code_returning(0x01))
				.origin(crate::Origin::<Test>::EthTransaction(BOB).into())
				.build()
		);
		assert_eq!(eth_reverts(), vec![], "the eth create did not revert");
		let info = evm_runtime_code_info(0x01).expect("the eth create stored its code");
		assert_eq!(info.owner(), &BOB, "the eth signer owns the code");

		// A dry run: `bare_instantiate` with a dry-run `ExecConfig`, as the `ReviveApi` instantiate
		// and the eth dry run call it.
		let dry_run = builder::bare_instantiate(Code::Upload(init))
			.origin(RuntimeOrigin::signed(BOB))
			.salt(Some([7; 32]))
			.exec_config(crate::ExecConfig::new_substrate_tx().with_dry_run(None))
			.build();
		assert_ok!(dry_run.result);

		// An account that may do neither is refused before anything else: the extrinsic with
		// `BadOrigin`, and the eth create (which dispatches `Ok`) reverts with `BadOrigin` and
		// stores nothing.
		InstantiateAccount::set(Some(ALICE));
		assert_err_ignore_postinfo!(
			builder::instantiate_with_code(evm_init_code_returning(0x02))
				.origin(RuntimeOrigin::signed(BOB))
				.salt(Some([8; 32]))
				.build(),
			DispatchError::BadOrigin
		);
		let _ = builder::eth_instantiate_with_code(evm_init_code_returning(0x02))
			.origin(crate::Origin::<Test>::EthTransaction(BOB).into())
			.build();
		assert_eq!(eth_reverts(), vec![DispatchError::BadOrigin], "the eth create was refused");
		assert!(evm_runtime_code_info(0x02).is_none(), "the refused eth create stored nothing");
		InstantiateAccount::set(None);
	});
}

/// Quip policy: PVM code still needs `UploadOrigin`, both as new code (`instantiate_with_code`)
/// and as stored code (`instantiate` and its dry run), for an account that may instantiate.
///
/// Both checks come before the code is read, so no compiled fixture is needed: a non-uploader gets
/// `BadOrigin` for a blob that merely starts with the PVM magic and for any code hash, and an
/// uploader gets past the origin to a different error (the blob or the hash is no real code).
#[test]
fn pvm_creation_still_needs_the_upload_origin() {
	UploadAccount::set(Some(ALICE));
	ExtBuilder::default().build().execute_with(|| {
		let _ = Balances::set_balance(&ALICE, 1_000_000_000);
		let _ = Balances::set_balance(&BOB, 1_000_000_000);
		let mut pvm_blob = polkavm_common::program::BLOB_MAGIC.to_vec();
		pvm_blob.extend_from_slice(&[0u8; 32]);
		let stored = H256::repeat_byte(0x42);

		// New PVM code.
		assert_err_ignore_postinfo!(
			builder::instantiate_with_code(pvm_blob.clone())
				.origin(RuntimeOrigin::signed(BOB))
				.build(),
			DispatchError::BadOrigin
		);
		let uploader = builder::instantiate_with_code(pvm_blob)
			.origin(RuntimeOrigin::signed(ALICE))
			.build();
		assert!(
			matches!(uploader, Err(e) if e.error != DispatchError::BadOrigin),
			"the uploader passes the origin check: {uploader:?}"
		);

		// Stored code, by extrinsic and by dry run.
		assert_err_ignore_postinfo!(
			builder::instantiate(stored).origin(RuntimeOrigin::signed(BOB)).build(),
			DispatchError::BadOrigin
		);
		let dry_run = builder::bare_instantiate(Code::Existing(stored))
			.origin(RuntimeOrigin::signed(BOB))
			.exec_config(crate::ExecConfig::new_substrate_tx().with_dry_run(None))
			.build();
		assert_eq!(dry_run.result.map(|_| ()), Err(DispatchError::BadOrigin));
		assert_err_ignore_postinfo!(
			builder::instantiate(stored).origin(RuntimeOrigin::signed(ALICE)).build(),
			<Error<Test>>::CodeNotFound
		);
	});
}

#[test]
fn balance_of_api() {
	let (binary, _code_hash) = compile_module("balance_of").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = Balances::set_balance(&ALICE, 1_000_000);
		let _ = Balances::set_balance(&ALICE_FALLBACK, 1_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(binary.to_vec())).build_and_unwrap_contract();

		// The fixture asserts a non-zero returned free balance of the account;
		// The ALICE_FALLBACK account is endowed;
		// Hence we should not revert
		assert_ok!(builder::call(addr).data(ALICE_ADDR.0.to_vec()).build());

		// The fixture asserts a non-zero returned free balance of the account;
		// The ETH_BOB account is not endowed;
		// Hence we should revert
		assert_err_ignore_postinfo!(
			builder::call(addr).data(BOB_ADDR.0.to_vec()).build(),
			<Error<Test>>::ContractTrapped
		);
	});
}

#[test]
fn balance_api_returns_free_balance() {
	let (binary, _code_hash) = compile_module("balance").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Instantiate the BOB contract without any extra balance.
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(binary.to_vec())).build_and_unwrap_contract();

		let value = 0;
		// Call BOB which makes it call the balance runtime API.
		// The contract code asserts that the returned balance is 0.
		assert_ok!(builder::call(addr).value(value).build());

		let value = 1;
		// Calling with value will trap the contract.
		assert_err_ignore_postinfo!(
			builder::call(addr).value(value).build(),
			<Error<Test>>::ContractTrapped
		);
	});
}

#[test]
fn call_depth_is_enforced() {
	let (binary, _code_hash) = compile_module("recurse").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let extra_recursions = 1024;

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(binary.to_vec())).build_and_unwrap_contract();

		// takes the number of recursions
		// returns the number of left over recursions
		assert_eq!(
			u32::from_le_bytes(
				builder::bare_call(addr)
					.data((limits::CALL_STACK_DEPTH + extra_recursions).encode())
					.build_and_unwrap_result()
					.data
					.try_into()
					.unwrap()
			),
			// + 1 because when the call depth is reached the caller contract is trapped without
			// the ability to return any data. hence the last call frame is untracked.
			extra_recursions + 1,
		);
	});
}

#[test]
fn weight_consumed_is_linear_for_nested_calls() {
	let (code, _code_hash) = compile_module("recurse").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let [gas_0, gas_1, gas_2, gas_max] = {
			[0u32, 1u32, 2u32, limits::CALL_STACK_DEPTH]
				.iter()
				.map(|i| {
					let result = builder::bare_call(addr)
						.data(i.encode())
						.exec_config(crate::Pallet::<Test>::substrate_call_exec_config())
						.build();
					assert_eq!(
						u32::from_le_bytes(result.result.unwrap().data.try_into().unwrap()),
						0
					);
					result.weight_consumed
				})
				.collect::<Vec<_>>()
				.try_into()
				.unwrap()
		};

		let gas_per_recursion = gas_2.checked_sub(&gas_1).unwrap();
		assert_eq!(gas_max, gas_0 + gas_per_recursion * limits::CALL_STACK_DEPTH as u64);
	});
}

#[test]
fn read_only_call_cannot_store() {
	let (binary_caller, _code_hash_caller) = compile_module("read_only_call").unwrap();
	let (binary_callee, _code_hash_callee) = compile_module("store_call").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create both contracts: Constructors do nothing.
		let Contract { addr: addr_caller, .. } =
			builder::bare_instantiate(Code::Upload(binary_caller)).build_and_unwrap_contract();
		let Contract { addr: addr_callee, .. } =
			builder::bare_instantiate(Code::Upload(binary_callee)).build_and_unwrap_contract();

		// Read-only call fails when modifying storage.
		assert_err_ignore_postinfo!(
			builder::call(addr_caller).data((&addr_callee, 100u32).encode()).build(),
			<Error<Test>>::ContractTrapped
		);
	});
}

#[test]
fn read_only_call_cannot_transfer() {
	let (binary_caller, _code_hash_caller) = compile_module("call_with_flags_and_value").unwrap();
	let (binary_callee, _code_hash_callee) = compile_module("dummy").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create both contracts: Constructors do nothing.
		let Contract { addr: addr_caller, .. } =
			builder::bare_instantiate(Code::Upload(binary_caller)).build_and_unwrap_contract();
		let Contract { addr: addr_callee, .. } =
			builder::bare_instantiate(Code::Upload(binary_callee)).build_and_unwrap_contract();

		// Read-only call fails when a non-zero value is set.
		assert_err_ignore_postinfo!(
			builder::call(addr_caller)
				.data(
					(addr_callee, pallet_revive_uapi::CallFlags::READ_ONLY.bits(), 100u64).encode()
				)
				.build(),
			<Error<Test>>::StateChangeDenied
		);
	});
}

#[test]
fn read_only_subsequent_call_cannot_store() {
	let (binary_read_only_caller, _code_hash_caller) = compile_module("read_only_call").unwrap();
	let (binary_caller, _code_hash_caller) = compile_module("call_with_flags_and_value").unwrap();
	let (binary_callee, _code_hash_callee) = compile_module("store_call").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create contracts: Constructors do nothing.
		let Contract { addr: addr_caller, .. } =
			builder::bare_instantiate(Code::Upload(binary_read_only_caller))
				.build_and_unwrap_contract();
		let Contract { addr: addr_subsequent_caller, .. } =
			builder::bare_instantiate(Code::Upload(binary_caller)).build_and_unwrap_contract();
		let Contract { addr: addr_callee, .. } =
			builder::bare_instantiate(Code::Upload(binary_callee)).build_and_unwrap_contract();

		// Subsequent call input.
		let input = (&addr_callee, pallet_revive_uapi::CallFlags::empty().bits(), 0u64, 100u32);

		// Read-only call fails when modifying storage.
		assert_err_ignore_postinfo!(
			builder::call(addr_caller)
				.data((&addr_subsequent_caller, input).encode())
				.build(),
			<Error<Test>>::ContractTrapped
		);
	});
}

#[test]
fn read_only_call_works() {
	let (binary_caller, _code_hash_caller) = compile_module("read_only_call").unwrap();
	let (binary_callee, _code_hash_callee) = compile_module("dummy").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create both contracts: Constructors do nothing.
		let Contract { addr: addr_caller, .. } =
			builder::bare_instantiate(Code::Upload(binary_caller)).build_and_unwrap_contract();
		let Contract { addr: addr_callee, .. } =
			builder::bare_instantiate(Code::Upload(binary_callee)).build_and_unwrap_contract();

		assert_ok!(builder::call(addr_caller).data(addr_callee.encode()).build());
	});
}

#[test]
fn create1_with_value_works() {
	let (code, code_hash) = compile_module("create1_with_value").unwrap();
	let value = 42;
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create the contract: Constructor does nothing.
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// Call the contract: Deploys itself using create1 and the expected value
		assert_ok!(builder::call(addr).value(value).data(code_hash.encode()).build());

		// We should see the expected balance at the expected account, on top of the ED the
		// origin paid into it.
		let address = crate::address::create1(&addr, 1);
		let account_id = <Test as Config>::AddressMapper::to_account_id(&address);
		assert_eq!(Contracts::evm_balance(&address), Pallet::<Test>::convert_native_to_evm(value));
		assert_eq!(
			<Test as Config>::Currency::free_balance(&account_id),
			value + Contracts::min_balance()
		);
	});
}

#[test]
fn gas_price_api_works() {
	let (code, _) = compile_module("gas_price").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create fixture: Constructor does nothing
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// Call the contract: It echoes back the value returned by the gas price API.
		let received = builder::bare_call(addr).build_and_unwrap_result();
		assert_eq!(received.flags, ReturnFlags::empty());
		assert_eq!(
			u64::from_le_bytes(received.data[..].try_into().unwrap()),
			u64::try_from(<Pallet<Test>>::evm_base_fee()).unwrap(),
		);
	});
}

#[test]
fn base_fee_api_works() {
	let (code, _) = compile_module("base_fee").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create fixture: Constructor does nothing
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// Call the contract: It echoes back the value returned by the base fee API.
		let received = builder::bare_call(addr).build_and_unwrap_result();
		assert_eq!(received.flags, ReturnFlags::empty());
		assert_eq!(
			U256::from_little_endian(received.data[..].try_into().unwrap()),
			<Pallet<Test>>::evm_base_fee(),
		);
	});
}

#[test]
fn call_data_size_api_works() {
	let (code, _) = compile_module("call_data_size").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create fixture: Constructor does nothing
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// Call the contract: It echoes back the value returned by the call data size API.
		let received = builder::bare_call(addr).build_and_unwrap_result();
		assert_eq!(received.flags, ReturnFlags::empty());
		assert_eq!(u64::from_le_bytes(received.data.try_into().unwrap()), 0);

		let received = builder::bare_call(addr).data(vec![1; 256]).build_and_unwrap_result();
		assert_eq!(received.flags, ReturnFlags::empty());
		assert_eq!(u64::from_le_bytes(received.data.try_into().unwrap()), 256);
	});
}

#[test]
fn call_data_copy_api_works() {
	let (code, _) = compile_module("call_data_copy").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create fixture: Constructor does nothing
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// Call fixture: Expects an input of [255; 32] and executes tests.
		assert_ok!(builder::call(addr).data(vec![255; 32]).build());
	});
}

#[test]
fn static_data_limit_is_enforced() {
	let (oom_rw_trailing, _) = compile_module("oom_rw_trailing").unwrap();
	let (oom_rw_included, _) = compile_module("oom_rw_included").unwrap();
	let (oom_ro, _) = compile_module("oom_ro").unwrap();

	assert_matches!(
		crate::check_pvm_code(&oom_rw_trailing),
		Err(CodeRejection::BaselineMemoryTooLarge {
			size,
			limit: limits::code::BASELINE_MEMORY_LIMIT,
		}) if size > limits::code::BASELINE_MEMORY_LIMIT
	);
	assert_matches!(
		crate::check_pvm_code(&oom_rw_included),
		Err(CodeRejection::BlobTooLarge { limit: limits::code::BLOB_BYTES, .. })
	);
	assert_matches!(
		crate::check_pvm_code(&oom_ro),
		Err(CodeRejection::BlobTooLarge { limit: limits::code::BLOB_BYTES, .. })
	);

	ExtBuilder::default().build().execute_with(|| {
		let _ = Balances::set_balance(&ALICE, 1_000_000);

		assert_err!(
			Contracts::upload_code(
				RuntimeOrigin::signed(ALICE),
				oom_rw_trailing,
				deposit_limit::<Test>(),
			),
			<Error<Test>>::StaticMemoryTooLarge
		);

		assert_err!(
			Contracts::upload_code(
				RuntimeOrigin::signed(ALICE),
				oom_rw_included,
				deposit_limit::<Test>(),
			),
			<Error<Test>>::BlobTooLarge
		);

		assert_err!(
			Contracts::upload_code(RuntimeOrigin::signed(ALICE), oom_ro, deposit_limit::<Test>(),),
			<Error<Test>>::BlobTooLarge
		);
	});
}

#[test]
fn check_pvm_code_reports_blob_size() {
	let size = limits::code::BLOB_BYTES + 1;
	assert_eq!(
		crate::check_pvm_code(&vec![0; size as usize]),
		Err(CodeRejection::BlobTooLarge { size, limit: limits::code::BLOB_BYTES }),
	);
}

#[test]
fn check_pvm_code_rejects_malformed_blob() {
	assert_eq!(crate::check_pvm_code(&[0xde, 0xad, 0xbe, 0xef]), Err(CodeRejection::Malformed));
}

#[test]
fn check_pvm_code_accepts_valid_blob() {
	let (code, _) = compile_module("dummy").unwrap();
	assert_eq!(crate::check_pvm_code(&code), Ok(()));
}

#[test]
fn call_diverging_out_len_works() {
	let (code, _) = compile_module("call_diverging_out_len").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create the contract: Constructor does nothing
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// Call the contract: It will issue calls and deploys, asserting on
		// correct output if the supplied output length was smaller than
		// than what the callee returned.
		assert_ok!(builder::call(addr).build());
	});
}

#[test]
fn call_own_code_hash_works() {
	let (code, code_hash) = compile_module("call_own_code_hash").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create the contract: Constructor does nothing
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let ret = builder::bare_call(addr).build_and_unwrap_result();
		let ret_hash = FixedBytes::<32>::abi_decode(&ret.data).unwrap();
		assert_eq!(ret_hash, code_hash.0);
	});
}

#[test]
fn call_caller_is_root() {
	let (code, _) = compile_module("call_caller_is_root").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create the contract: Constructor does nothing
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let ret = builder::bare_call(addr).origin(RuntimeOrigin::root()).build_and_unwrap_result();
		let is_root = Bool::abi_decode(&ret.data).expect("decoding failed");
		assert!(is_root);
	});
}

#[test]
fn call_caller_is_root_from_non_root() {
	let (code, _) = compile_module("call_caller_is_root").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create the contract: Constructor does nothing
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let ret = builder::bare_call(addr).build_and_unwrap_result();
		let is_root = Bool::abi_decode(&ret.data).expect("decoding failed");
		assert!(!is_root);
	});
}

#[test]
fn call_caller_is_origin() {
	let (code, _) = compile_module("call_caller_is_origin").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create the contract: Constructor does nothing
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let ret = builder::bare_call(addr).build_and_unwrap_result();
		let is_origin = Bool::abi_decode(&ret.data).expect("decoding failed");
		assert!(is_origin);
	});
}

#[test]
fn chain_id_works() {
	let (code, _) = compile_module("chain_id").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let chain_id = U256::from(<Test as Config>::ChainId::get());
		let received = builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_result();
		assert_eq!(received.result.data, chain_id.encode());
	});
}

#[test]
fn call_data_load_api_works() {
	let (code, _) = compile_module("call_data_load").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create fixture: Constructor does nothing
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// Call the contract: It reads a byte for the offset and then returns
		// what call data load returned using this byte as the offset.
		let input = (3u8, U256::max_value(), U256::max_value()).encode();
		let received = builder::bare_call(addr).data(input).build().result.unwrap();
		assert_eq!(received.flags, ReturnFlags::empty());
		assert_eq!(U256::from_little_endian(&received.data), U256::max_value());

		// Edge case
		let input = (2u8, U256::from(255).to_big_endian()).encode();
		let received = builder::bare_call(addr).data(input).build().result.unwrap();
		assert_eq!(received.flags, ReturnFlags::empty());
		assert_eq!(U256::from_little_endian(&received.data), U256::from(65280));

		// Edge case
		let received = builder::bare_call(addr).data(vec![1]).build().result.unwrap();
		assert_eq!(received.flags, ReturnFlags::empty());
		assert_eq!(U256::from_little_endian(&received.data), U256::zero());

		// OOB case
		let input = (42u8).encode();
		let received = builder::bare_call(addr).data(input).build().result.unwrap();
		assert_eq!(received.flags, ReturnFlags::empty());
		assert_eq!(U256::from_little_endian(&received.data), U256::zero());

		// No calldata should return the zero value
		let received = builder::bare_call(addr).build().result.unwrap();
		assert_eq!(received.flags, ReturnFlags::empty());
		assert_eq!(U256::from_little_endian(&received.data), U256::zero());
	});
}

#[test]
fn return_data_api_works() {
	let (code_return_data_api, _) = compile_module("return_data_api").unwrap();
	let (code_return_with_data, hash_return_with_data) =
		compile_module("return_with_data").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Upload the io echoing fixture for later use
		assert_ok!(Contracts::upload_code(
			RuntimeOrigin::signed(ALICE),
			code_return_with_data,
			deposit_limit::<Test>(),
		));

		// Create fixture: Constructor does nothing
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code_return_data_api))
			.build_and_unwrap_contract();

		// Call the contract: It will issue calls and deploys, asserting on
		assert_ok!(
			builder::call(addr)
				.value(10 * 1024)
				.data(hash_return_with_data.encode())
				.build()
		);
	});
}

#[test]
fn immutable_data_works() {
	let (code, _) = compile_module("immutable_data").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let data = [0xfe; 8];

		// Create fixture: Constructor sets the immtuable data
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.data(data.to_vec())
			.build_and_unwrap_contract();

		let contract = get_contract(&addr);
		let account = <Test as Config>::AddressMapper::to_account_id(&addr);
		let actual_deposit =
			get_balance_on_hold(&HoldReason::StorageDepositReserve.into(), &account);

		assert_eq!(contract.immutable_data_len(), data.len() as u32);

		// Storing immmutable data charges storage deposit; verify it explicitly.
		assert_eq!(actual_deposit, contract_base_deposit(&addr));

		// make sure it is also recorded in the base deposit
		assert_eq!(
			get_balance_on_hold(&HoldReason::StorageDepositReserve.into(), &account),
			contract.storage_base_deposit(),
		);

		// Call the contract: Asserts the input to equal the immutable data
		assert_ok!(builder::call(addr).data(data.to_vec()).build());
	});
}

#[test]
fn delegatecall_immutable_charge_follows_callee_not_caller() {
	let (delegator_code, _) = compile_module("delegate_call_simple").unwrap();
	let (reader_code, _) = compile_module("immutable_reader").unwrap();

	let measure = |caller_len: u32, callee_len: usize| -> u128 {
		ExtBuilder::default().build().execute_with(|| {
			let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000_000);

			let Contract { addr: reader_addr, .. } =
				builder::bare_instantiate(Code::Upload(reader_code.clone()))
					.build_and_unwrap_contract();
			let Contract { addr: delegator_addr, .. } =
				builder::bare_instantiate(Code::Upload(delegator_code.clone()))
					.build_and_unwrap_contract();

			// Give the callee's stored blob and the caller's recorded length different sizes, so
			// the measured gas shows which of the two the charge is based on.
			crate::ImmutableDataOf::<Test>::insert(
				reader_addr,
				crate::ImmutableData::try_from(vec![0xAAu8; callee_len]).unwrap(),
			);
			let mut info = AccountInfo::<Test>::load_contract(&delegator_addr).unwrap();
			info.set_immutable_data_len(caller_len);
			AccountInfo::<Test>::insert_contract(&delegator_addr, info);

			let result =
				builder::bare_call(delegator_addr).data(reader_addr.as_bytes().to_vec()).build();
			result.result.unwrap();
			result.gas_consumed
		})
	};

	let gas_caller_big = measure(4096, 8);
	let gas_callee_big = measure(8, 4096);
	assert!(
		gas_callee_big > gas_caller_big,
		"get_immutable_data charge must follow the callee's blob, not the caller's length: \
		 gas_callee_big={gas_callee_big}, gas_caller_big={gas_caller_big}",
	);
}

#[test]
fn overweight_basic_block_cannot_be_deployed() {
	let (code, _) = compile_module("basic_block").unwrap();

	assert_matches!(
		crate::check_pvm_code(&code),
		Err(CodeRejection::BasicBlockTooLarge { size, limit: limits::code::BASIC_BLOCK_SIZE })
			if size > limits::code::BASIC_BLOCK_SIZE
	);

	ExtBuilder::default().build().execute_with(|| {
		let _ = Balances::set_balance(&ALICE, 1_000_000);

		assert_err!(
			Contracts::upload_code(
				RuntimeOrigin::signed(ALICE),
				code.clone(),
				deposit_limit::<Test>(),
			),
			<Error<Test>>::BasicBlockTooLarge
		);

		assert_err!(
			builder::bare_instantiate(Code::Upload(code)).build().result,
			<Error<Test>>::BasicBlockTooLarge
		);
	});
}

#[test]
fn origin_api_works() {
	let (code, _) = compile_module("origin").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create fixture: Constructor does nothing
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// Call the contract: Asserts the origin API to work as expected
		assert_ok!(builder::call(addr).build());
	});
}

#[test]
fn code_hash_works() {
	use crate::precompiles::{EVM_REVERT, Precompile};
	use precompiles::NoInfo;

	let builtin_precompile = H160(NoInfo::<Test>::MATCHER.base_address());
	let primitive_precompile = H160::from_low_u64_be(1);

	let (code_hash_code, self_code_hash) = compile_module("code_hash").unwrap();
	let (dummy_code, code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().existential_deposit(1).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code_hash_code)).build_and_unwrap_contract();
		let Contract { addr: dummy_addr, .. } =
			builder::bare_instantiate(Code::Upload(dummy_code)).build_and_unwrap_contract();

		// code hash of dummy contract
		assert_ok!(builder::call(addr).data((dummy_addr, code_hash).encode()).build());
		// code hash of itself
		assert_ok!(builder::call(addr).data((addr, self_code_hash).encode()).build());
		// code hash of primitive pre-compile (exist but have no bytecode)
		assert_ok!(
			builder::call(addr)
				.data((primitive_precompile, crate::exec::EMPTY_CODE_HASH).encode())
				.build()
		);
		// code hash of normal pre-compile (do have a bytecode)
		assert_ok!(
			builder::call(addr)
				.data((builtin_precompile, sp_io::hashing::keccak_256(&EVM_REVERT)).encode())
				.build()
		);

		// EOA doesn't exists
		assert_err!(
			builder::bare_call(addr)
				.data((BOB_ADDR, crate::exec::EMPTY_CODE_HASH).encode())
				.build()
				.result,
			Error::<Test>::ContractTrapped
		);
		// non-existing will return zero
		assert_ok!(builder::call(addr).data((BOB_ADDR, H256::zero()).encode()).build());

		// create EOA
		let _ = <Test as Config>::Currency::set_balance(
			&<Test as Config>::AddressMapper::to_account_id(&BOB_ADDR),
			1_000_000,
		);

		// EOA returns empty code hash
		assert_ok!(
			builder::call(addr)
				.data((BOB_ADDR, crate::exec::EMPTY_CODE_HASH).encode())
				.build()
		);
	});
}

#[test]
fn code_size_works() {
	let (tester_code, _) = compile_module("extcodesize").unwrap();
	let tester_code_len = tester_code.len() as u64;

	let (dummy_code, _) = compile_module("dummy").unwrap();
	let dummy_code_len = dummy_code.len() as u64;

	ExtBuilder::default().existential_deposit(1).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr: tester_addr, .. } =
			builder::bare_instantiate(Code::Upload(tester_code)).build_and_unwrap_contract();
		let Contract { addr: dummy_addr, .. } =
			builder::bare_instantiate(Code::Upload(dummy_code)).build_and_unwrap_contract();

		// code size of another contract address
		assert_ok!(builder::call(tester_addr).data((dummy_addr, dummy_code_len).encode()).build());

		// code size of own contract address
		assert_ok!(
			builder::call(tester_addr).data((tester_addr, tester_code_len).encode()).build()
		);

		// code size of non contract accounts
		assert_ok!(builder::call(tester_addr).data(([8u8; 20], 0u64).encode()).build());
	});
}

#[test]
fn origin_must_be_mapped() {
	let (code, hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		<Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		<Test as Config>::Currency::set_balance(&EVE, 1_000_000);

		let eve = RuntimeOrigin::signed(EVE);

		// alice can instantiate as she doesn't need a mapping
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// without a mapping eve can neither call nor instantiate
		assert_err!(
			builder::bare_call(addr).origin(eve.clone()).build().result,
			<Error<Test>>::AccountUnmapped
		);
		assert_err!(
			builder::bare_instantiate(Code::Existing(hash))
				.origin(eve.clone())
				.build()
				.result,
			<Error<Test>>::AccountUnmapped
		);

		// after mapping eve is usable as an origin
		<Pallet<Test>>::map_account(eve.clone()).unwrap();
		assert_ok!(builder::bare_call(addr).origin(eve.clone()).build().result);
		assert_ok!(builder::bare_instantiate(Code::Existing(hash)).origin(eve).build().result);
	});
}

#[test]
fn prepare_dry_run_maps_unmapped_account() {
	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		assert!(!frame_system::Pallet::<Test>::account_exists(&EVE));
		assert!(!<Test as Config>::AddressMapper::is_mapped(&EVE));

		Pallet::<Test>::prepare_dry_run(&EVE);

		assert!(<Test as Config>::AddressMapper::is_mapped(&EVE));
	});
}

#[test]
fn mapped_address_works() {
	let (code, code_hash) = compile_module("terminate_and_send_to_argument").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		<Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let storage_hold = HoldReason::StorageDepositReserve.into();

		// without a mapping everything will be send to the fallback account
		// since EVE_FALLBACK does not exist it will be funded from the origin
		let Contract { addr, account_id } =
			builder::bare_instantiate(Code::Upload(code.clone())).build_and_unwrap_contract();
		<Test as Config>::Currency::set_balance(&account_id, 200);
		assert_eq!(<Test as Config>::Currency::total_balance(&EVE_FALLBACK), 0);
		builder::bare_call(addr).data(EVE_ADDR.encode()).build_and_unwrap_result();
		assert_eq!(<Test as Config>::Currency::total_balance(&EVE_FALLBACK), 200);
		assert_eq!(<Test as Config>::Currency::total_balance(&EVE), 0);
		let deposits =
			get_code_deposit(&code_hash) + get_balance_on_hold(&storage_hold, &account_id);
		assert_eq!(
			<Test as Config>::Currency::total_balance(&ALICE),
			1_000_000 - 100 - deposits,
			"ALICE paid the ED of EVE_FALLBACK",
		);

		// after mapping it will be sent to the real eve account
		let Contract { addr, account_id } = builder::bare_instantiate(Code::Upload(code))
			.salt(Some([1; 32]))
			.build_and_unwrap_contract();
		<Test as Config>::Currency::set_balance(&account_id, 200);
		<Test as Config>::AddressMapper::map_no_deposit_unchecked(&EVE).unwrap();
		assert_eq!(<Test as Config>::Currency::total_balance(&EVE), 0);
		builder::bare_call(addr).data(EVE_ADDR.encode()).build_and_unwrap_result();
		assert_eq!(<Test as Config>::Currency::total_balance(&EVE_FALLBACK), 200);
		assert_eq!(<Test as Config>::Currency::total_balance(&EVE), 200);
		let deposits = deposits + get_balance_on_hold(&storage_hold, &account_id);
		assert_eq!(
			<Test as Config>::Currency::total_balance(&ALICE),
			1_000_000 - 200 - deposits,
			"ALICE also paid the ED of EVE",
		);
	});
}

#[test]
fn recovery_works() {
	let (code, _) = compile_module("terminate_and_send_to_argument").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		<Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let initial_contract_balance = 100_000;

		// eve puts her AccountId20 as argument to terminate but forgot to register
		// her AccountId32 first so now the funds are trapped in her fallback account
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.native_value(initial_contract_balance)
			.build_and_unwrap_contract();
		assert_eq!(<Test as Config>::Currency::total_balance(&EVE), 0);
		assert_eq!(<Test as Config>::Currency::total_balance(&EVE_FALLBACK), 0);
		builder::bare_call(addr).data(EVE_ADDR.encode()).build_and_unwrap_result();
		assert_eq!(
			<Test as Config>::Currency::total_balance(&EVE_FALLBACK),
			initial_contract_balance + 100,
		);
		assert_eq!(<Test as Config>::Currency::total_balance(&EVE), 0);

		let call = RuntimeCall::Balances(pallet_balances::Call::transfer_all {
			dest: EVE,
			keep_alive: false,
		});

		// she now uses the recovery function to move all funds from the fallback
		// account to her real account
		<Pallet<Test>>::dispatch_as_fallback_account(
			RuntimeOrigin::signed(EVE),
			Box::new(call.into()),
		)
		.unwrap();
		assert_eq!(<Test as Config>::Currency::total_balance(&EVE_FALLBACK), 0);
		assert_eq!(<Test as Config>::Currency::total_balance(&EVE), initial_contract_balance + 100);
	});
}

#[test]
fn recovery_preserves_origin_call_filter() {
	use frame_support::traits::OriginTrait;

	let (code, _) = compile_module("terminate_and_send_to_argument").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		<Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let initial_contract_balance = 100_000;
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.native_value(initial_contract_balance)
			.build_and_unwrap_contract();
		builder::bare_call(addr).data(EVE_ADDR.encode()).build_and_unwrap_result();
		assert_eq!(
			<Test as Config>::Currency::total_balance(&EVE_FALLBACK),
			initial_contract_balance + 100,
		);

		let mut origin = RuntimeOrigin::signed(EVE);
		origin.add_filter(|c: &RuntimeCall| !matches!(c, RuntimeCall::Balances(_)));

		let call = RuntimeCall::Balances(pallet_balances::Call::transfer_all {
			dest: EVE,
			keep_alive: false,
		});

		let result = <Pallet<Test>>::dispatch_as_fallback_account(origin, Box::new(call.into()));
		assert_err!(
			result.map(|_| ()).map_err(|e| e.error),
			frame_system::Error::<Test>::CallFiltered,
		);

		assert_eq!(<Test as Config>::Currency::total_balance(&EVE), 0);
		assert_eq!(
			<Test as Config>::Currency::total_balance(&EVE_FALLBACK),
			initial_contract_balance + 100,
		);
	});
}

#[test]
fn gas_limit_api_works() {
	let (code, _) = compile_module("gas_limit").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// Create fixture: Constructor does nothing
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// Call the contract: It echoes back the value returned by the gas limit API.
		let received = builder::bare_call(addr).build_and_unwrap_result();
		assert_eq!(received.flags, ReturnFlags::empty());
		assert_eq!(
			u64::from_le_bytes(received.data[..].try_into().unwrap()),
			<Pallet<Test>>::evm_block_gas_limit().saturated_into::<u64>(),
		);
	});
}

#[test]
fn unknown_syscall_rejected() {
	let (code, _) = compile_module("unknown_syscall").unwrap();

	assert_eq!(crate::check_pvm_code(&code), Err(CodeRejection::Malformed));

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		<Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		assert_err!(
			builder::bare_instantiate(Code::Upload(code)).build().result,
			<Error<Test>>::CodeRejected,
		)
	});
}

#[test]
fn benchmark_only_syscall_rejected() {
	let (code, _) = compile_module("noop").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		<Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let result = builder::bare_instantiate(Code::Upload(code)).build().result;
		if cfg!(feature = "runtime-benchmarks") {
			assert_ok!(result);
		} else {
			assert_err!(result, <Error<Test>>::CodeRejected);
		}
	});
}

#[test]
fn tracing_works_for_transfers() {
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000);
		let mut tracer = CallTracer::new(Default::default());
		let result =
			trace(&mut tracer, || builder::bare_call(BOB_ADDR).evm_value(10.into()).build());

		let trace = tracer.collect_trace();
		assert_eq!(
			trace,
			Some(CallTrace {
				from: ALICE_ADDR,
				to: BOB_ADDR,
				value: Some(U256::from(10)),
				call_type: CallType::Call,
				gas_used: result.gas_consumed.try_into().unwrap_or(u64::MAX),
				..Default::default()
			})
		)
	});
}

/// Regression test for paritytech/contract-issues#278.
///
/// Calling into an account with no contract code (a plain transfer) takes the
/// "else" branch in [`crate::exec::Stack::run_call`], where the tracer's
/// `exit_child_span` is invoked with `Default::default()` for both `gas_used`
/// and `weight_consumed`. The resulting [`ExecutionTrace`] therefore reports
/// `gas == 0`, even though the transfer charged a real existential deposit
/// through the transaction meter. Once that branch is fixed to forward the
/// meter's actual delta, this test should pass.
#[test]
fn execution_tracing_records_consumption_for_plain_transfer() {
	use crate::evm::{ExecutionTracer, ExecutionTracerConfig};

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		// BOB is not pre-funded, so the transfer creates the account and
		// charges an existential deposit through the meter.
		assert_eq!(get_balance(&BOB), 0);

		let mut tracer = ExecutionTracer::new(ExecutionTracerConfig::default());
		let result =
			trace(&mut tracer, || builder::bare_call(BOB_ADDR).evm_value(1_000_000.into()).build());

		// Sanity: the transfer actually happened and consumed metered resources.
		let return_value = result.result.as_ref().expect("transfer must succeed");
		assert!(!return_value.did_revert(), "transfer must succeed");
		assert!(get_balance(&BOB) > 0, "BOB must be funded after the transfer");

		let trace = tracer.collect_trace();
		assert_eq!(
			trace.gas,
			result.gas_consumed.try_into().unwrap_or(u64::MAX),
			"ExecutionTrace.gas should match the gas charged for the \
			 existential-deposit transfer — see issue #278",
		);
	});
}

/// `failed` and `returnValue` are the header fields clients read to tell whether a traced
/// transaction succeeded and why.
#[test]
fn execution_tracing_reports_the_outcome_of_a_failing_transaction() {
	use crate::evm::{ExecutionTracer, ExecutionTracerConfig};

	// Input 2 reverts with an ABI-encoded reason; input 1 panics, which surfaces as a trap.
	let (code, _) = compile_module("tracing_callee").unwrap();

	for input in [2u32, 1] {
		ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
			let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000);

			let Contract { addr, .. } =
				builder::bare_instantiate(Code::Upload(code.clone())).build_and_unwrap_contract();

			let mut tracer = ExecutionTracer::new(ExecutionTracerConfig::default());
			let result =
				trace(&mut tracer, || builder::bare_call(addr).data(input.encode()).build());

			let trace = tracer.collect_trace();
			assert!(trace.failed, "input {input}: a failed transaction is reported as failed");

			match result.result {
				Ok(returned) => {
					assert!(returned.did_revert(), "input {input}: expected a revert");
					assert_eq!(
						trace.return_value.0, returned.data,
						"the revert data is the output"
					);
				},
				Err(_) => assert!(trace.return_value.0.is_empty(), "a trap produces no output"),
			}
		});
	}
}

fn replace_actual_gas(expected: &mut CallTrace, actual: &CallTrace) {
	expected.gas = actual.gas;
	expected.gas_used = actual.gas_used;
	expected
		.calls
		.iter_mut()
		.zip(actual.calls.iter())
		.for_each(|(e, a)| replace_actual_gas(e, a));
}

#[test]
fn call_tracing_works() {
	use crate::evm::*;
	use CallType::*;
	let (code, _code_hash) = compile_module("tracing").unwrap();
	let (binary_callee, _) = compile_module("tracing_callee").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000);

		let Contract { addr: addr_callee, .. } =
			builder::bare_instantiate(Code::Upload(binary_callee)).build_and_unwrap_contract();

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).evm_value(10_000_000.into()).build_and_unwrap_contract();


		let tracer_configs = vec![
			 CallTracerConfig{ with_logs: false, only_top_call: false},
			 CallTracerConfig{ with_logs: true, only_top_call: false},
			 CallTracerConfig{ with_logs: false, only_top_call: true},
			 CallTracerConfig{ with_logs: true, only_top_call: true},
		];

		// Verify that the first trace report the same weight reported by bare_call
		let mut tracer = CallTracer::new(CallTracerConfig {with_logs: true, only_top_call: false});
		let gas_used = trace(&mut tracer, || {
			let a = builder::bare_call(addr).data((3u32, addr_callee).encode()).build();
			a.gas_consumed
		});
		let gas_trace = tracer.collect_trace().unwrap();
		assert_eq!(gas_trace.gas_used, gas_used as u64);

		for config in tracer_configs {
			let with_logs = config.with_logs;
			let base = System::event_count();
			let make_logs = |start_index: u32| -> Vec<CallLog> {
				if !with_logs {
					return vec![];
				}
				vec![
					CallLog {
						address: addr,
						topics: Default::default(),
						data: b"before".to_vec().into(),
						position: 0,
						index: base + start_index,
					},
					CallLog {
						address: addr,
						topics: Default::default(),
						data: b"after".to_vec().into(),
						position: 1,
						index: base + start_index + 1,
					},
				]
			};

			let calls = if config.only_top_call {
				vec![]
			} else {
				vec![
						CallTrace {
							from: addr,
							to: addr_callee,
							input: 2u32.encode().into(),
							output: hex_literal::hex!(
										"08c379a00000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000001a546869732066756e6374696f6e20616c77617973206661696c73000000000000"
									).to_vec().into(),
							revert_reason: Some("revert: This function always fails".to_string()),
							error: Some("execution reverted".to_string()),
							call_type: Call,
							value: Some(U256::from(0)),
							gas: 0,
							gas_used: 0,
							..Default::default()
						},
						CallTrace {
							from: addr,
							to: addr,
							input: (2u32, addr_callee).encode().into(),
							call_type: Call,
							logs: make_logs(2),
							value: Some(U256::from(0)),
							gas: 0,
							gas_used: 0,
							calls: vec![
								CallTrace {
									from: addr,
									to: addr_callee,
									input: 1u32.encode().into(),
									output: Default::default(),
									error: Some("ContractTrapped".to_string()),
									call_type: Call,
									value: Some(U256::from(0)),
									gas: 0,
									gas_used: 0,
									..Default::default()
								},
								CallTrace {
									from: addr,
									to: addr,
									input: (1u32, addr_callee).encode().into(),
									call_type: Call,
									logs: make_logs(4),
									value: Some(U256::from(0)),
									gas: 0,
									gas_used: 0,
									calls: vec![
										CallTrace {
											from: addr,
											to: addr_callee,
											input: 0u32.encode().into(),
											output: 0u32.to_le_bytes().to_vec().into(),
											call_type: Call,
											value: Some(U256::from(0)),
											gas: 0,
											gas_used: 0,
											..Default::default()
										},
										CallTrace {
											from: addr,
											to: addr,
											input: (0u32, addr_callee).encode().into(),
											call_type: Call,
											value: Some(U256::from(0)),
											gas: 0,
											gas_used: 0,
											calls: vec![
												CallTrace {
													from: addr,
													to: BOB_ADDR,
													value: Some(U256::from(100)),
													call_type: CallType::Call,
													..Default::default()
												}
											],
											child_call_count: 1,
											..Default::default()
										},
									],
									child_call_count: 2,
									..Default::default()
								},
							],
							child_call_count: 2,
							..Default::default()
						},
					]
			};

			let mut tracer = CallTracer::new(config);
			trace(&mut tracer, || {
				builder::bare_call(addr).data((3u32, addr_callee).encode()).build()
			});

			let trace = tracer.collect_trace();
			let mut expected_trace = CallTrace {
					from: ALICE_ADDR,
					to: addr,
					input: (3u32, addr_callee).encode().into(),
					call_type: Call,
					logs: make_logs(0),
					value: Some(U256::from(0)),
					calls: calls,
					child_call_count: 2,
					gas: 0,
					gas_used: 0,
					..Default::default()
				};

			// No need to manually adjust expected gas every time the weights change
			if let Some(actual) = &trace {
				replace_actual_gas(&mut expected_trace, actual);
			}

			assert_eq!(
				trace,
				expected_trace.into(),
			);
		}
	});
}

#[test]
fn create_call_tracing_works() {
	use crate::evm::*;
	let (code, code_hash) = compile_module("create2_with_value").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000);

		let mut tracer = CallTracer::new(Default::default());

		let Contract { addr, .. } = trace(&mut tracer, || {
			builder::bare_instantiate(Code::Upload(code.clone()))
				.evm_value(100.into())
				.salt(None)
				.build_and_unwrap_contract()
		});

		let call_trace = tracer.collect_trace().unwrap();
		assert_eq!(
			call_trace,
			CallTrace {
				from: ALICE_ADDR,
				to: addr,
				value: Some(100.into()),
				input: Bytes(code.clone()),
				call_type: CallType::Create,
				gas: call_trace.gas,
				gas_used: call_trace.gas_used,
				..Default::default()
			}
		);

		let mut tracer = CallTracer::new(Default::default());
		let data = b"garbage";
		let input = (code_hash, data).encode();
		trace(&mut tracer, || {
			assert_ok!(builder::call(addr).data(input.clone()).build());
		});

		let call_trace = tracer.collect_trace().unwrap();
		let child_addr = crate::address::create2(&addr, &code, data, &[1u8; 32]);

		assert_eq!(
			call_trace,
			CallTrace {
				from: ALICE_ADDR,
				to: addr,
				value: Some(0.into()),
				input: input.clone().into(),
				gas: call_trace.gas,
				gas_used: call_trace.gas_used,
				calls: vec![CallTrace {
					from: addr,
					input: input.clone().into(),
					to: child_addr,
					value: Some(0.into()),
					call_type: CallType::Create2,
					gas: call_trace.calls[0].gas,
					gas_used: call_trace.calls[0].gas_used,
					..Default::default()
				},],
				child_call_count: 1,
				..Default::default()
			}
		);
	});
}

#[test]
fn prestate_tracing_works() {
	use crate::evm::*;
	use alloc::collections::BTreeMap;

	let (dummy_code, _) = compile_module("dummy").unwrap();
	let (code, _) = compile_module("tracing").unwrap();
	let (callee_code, _) = compile_module("tracing_callee").unwrap();
	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000);

		let Contract { addr: addr_callee, .. } =
			builder::bare_instantiate(Code::Upload(callee_code.clone()))
				.build_and_unwrap_contract();

		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.native_value(10)
			.build_and_unwrap_contract();

		// redact balance so that tests are resilient to weight changes
		let alice_redacted_balance = Some(U256::from(1));

		struct TestCase {
			description: &'static str,
			exec_call: Box<dyn FnOnce()>,
			config: PrestateTracerConfig,
			expected_trace: PrestateTrace,
		}

		let test_cases: Vec<TestCase> = vec![
			TestCase {
				description: "prestate mode with cross-contract call",
				exec_call: Box::new({
					let addr = addr;
					let addr_callee = addr_callee;
					move || {
						builder::bare_call(addr)
							.data((3u32, addr_callee).encode())
							.build_and_unwrap_result();
					}
				}),
				config: PrestateTracerConfig {
					diff_mode: false,
					disable_storage: false,
					disable_code: false,
				},
				expected_trace: PrestateTrace::Prestate(BTreeMap::from([
					(
						ALICE_ADDR,
						PrestateTraceInfo {
							balance: alice_redacted_balance,
							nonce: Some(2),
							..Default::default()
						},
					),
					(
						BOB_ADDR,
						PrestateTraceInfo { balance: Some(U256::from(0u64)), ..Default::default() },
					),
					(
						addr_callee,
						PrestateTraceInfo {
							balance: Some(U256::from(0u64)),
							code: Some(Bytes(callee_code.clone())),
							nonce: Some(1),
							..Default::default()
						},
					),
					(
						addr,
						PrestateTraceInfo {
							balance: Some(U256::from(10_000_000u64)),
							code: Some(Bytes(code.clone())),
							nonce: Some(1),
							..Default::default()
						},
					),
				])),
			},
			TestCase {
				description: "diff mode with cross-contract call",
				exec_call: Box::new({
					let addr = addr;
					let addr_callee = addr_callee;
					move || {
						builder::bare_call(addr)
							.data((3u32, addr_callee).encode())
							.build_and_unwrap_result();
					}
				}),
				config: PrestateTracerConfig {
					diff_mode: true,
					disable_storage: false,
					disable_code: false,
				},
				expected_trace: PrestateTrace::DiffMode {
					pre: BTreeMap::from([
						(
							BOB_ADDR,
							PrestateTraceInfo {
								balance: Some(U256::from(100u64)),
								..Default::default()
							},
						),
						(
							addr,
							PrestateTraceInfo {
								balance: Some(U256::from(9_999_900u64)),
								code: Some(Bytes(code.clone())),
								nonce: Some(1),
								..Default::default()
							},
						),
					]),
					post: BTreeMap::from([
						(
							BOB_ADDR,
							PrestateTraceInfo {
								balance: Some(U256::from(200u64)),
								..Default::default()
							},
						),
						(
							addr,
							PrestateTraceInfo {
								balance: Some(U256::from(9_999_800u64)),
								..Default::default()
							},
						),
					]),
				},
			},
			TestCase {
				description: "diff mode with contract instantiation",
				exec_call: Box::new({
					let dummy_code = dummy_code.clone();
					move || {
						builder::bare_instantiate(Code::Upload(dummy_code))
							.salt(None)
							.build_and_unwrap_result();
					}
				}),
				config: PrestateTracerConfig {
					diff_mode: true,
					disable_storage: false,
					disable_code: false,
				},
				expected_trace: PrestateTrace::DiffMode {
					pre: BTreeMap::from([(
						ALICE_ADDR,
						PrestateTraceInfo {
							balance: alice_redacted_balance,
							nonce: Some(2),
							..Default::default()
						},
					)]),
					post: BTreeMap::from([
						(
							ALICE_ADDR,
							PrestateTraceInfo {
								balance: alice_redacted_balance,
								nonce: Some(3),
								..Default::default()
							},
						),
						(
							create1(&ALICE_ADDR, 1),
							PrestateTraceInfo {
								code: Some(dummy_code.clone().into()),
								balance: Some(U256::from(0)),
								nonce: Some(1),
								..Default::default()
							},
						),
					]),
				},
			},
		];

		for TestCase { description, exec_call, config, expected_trace } in test_cases.into_iter() {
			let mut tracer = PrestateTracer::<Test>::new(config);
			trace(&mut tracer, || {
				exec_call();
			});

			let mut trace = tracer.collect_trace();

			// redact alice balance
			match trace {
				PrestateTrace::DiffMode { ref mut pre, ref mut post } => {
					pre.get_mut(&ALICE_ADDR).map(|info| {
						info.balance = alice_redacted_balance;
					});
					post.get_mut(&ALICE_ADDR).map(|info| {
						info.balance = alice_redacted_balance;
					});
				},
				PrestateTrace::Prestate(ref mut pre) => {
					pre.get_mut(&ALICE_ADDR).map(|info| {
						info.balance = alice_redacted_balance;
					});
				},
			}

			assert_eq!(trace, expected_trace, "Trace mismatch for: {description}");
		}
	});
}

#[test]
fn unknown_precompiles_revert() {
	let (code, _code_hash) = compile_module("read_only_call").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let cases: Vec<(H160, Box<dyn FnOnce(_)>)> = vec![(
			H160::from_low_u64_be(0x0a),
			Box::new(|result| {
				assert_err!(result, <Error<Test>>::UnsupportedPrecompileAddress);
			}),
		)];

		for (callee_addr, assert_result) in cases {
			let result =
				builder::bare_call(addr).data((callee_addr, [0u8; 0]).encode()).build().result;
			assert_result(result);
		}
	});
}

#[test]
fn pure_precompile_works() {
	use hex_literal::hex;

	let cases = vec![
		(
			"ECRecover",
			H160::from_low_u64_be(1),
			hex!("18c547e4f7b0f325ad1e56f57e26c745b09a3e503d86e00e5255ff7f715d3d1c000000000000000000000000000000000000000000000000000000000000001c73b1693892219d736caba55bdb67216e485557ea6b6af75f37096c9aa6a5a75feeb940b1d03b21e36b0e47e79769f095fe2ab855bd91e3a38756b7d75a9c4549").to_vec(),
			hex!("000000000000000000000000a94f5374fce5edbc8e2a8697c15331677e6ebf0b").to_vec(),
		),
		(
			"Sha256",
			H160::from_low_u64_be(2),
			hex!("ec07171c4f0f0e2b").to_vec(),
			hex!("d0591ea667763c69a5f5a3bae657368ea63318b2c9c8349cccaf507e3cbd7c7a").to_vec(),
		),
		(
			"Ripemd160",
			H160::from_low_u64_be(3),
			hex!("ec07171c4f0f0e2b").to_vec(),
			hex!("000000000000000000000000a9c5ebaf7589fd8acfd542c3a008956de84fbeb7").to_vec(),
		),
		(
			"Identity",
			H160::from_low_u64_be(4),
			[42u8; 128].to_vec(),
			[42u8; 128].to_vec(),
		),
		(
			"Modexp",
			H160::from_low_u64_be(5),
			hex!("00000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000000000000000000002003fffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2efffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2f").to_vec(),
			hex!("0000000000000000000000000000000000000000000000000000000000000001").to_vec(),
		),
		(
			"Bn128Add",
			H160::from_low_u64_be(6),
			hex!("18b18acfb4c2c30276db5411368e7185b311dd124691610c5d3b74034e093dc9063c909c4720840cb5134cb9f59fa749755796819658d32efc0d288198f3726607c2b7f58a84bd6145f00c9c2bc0bb1a187f20ff2c92963a88019e7c6a014eed06614e20c147e940f2d70da3f74c9a17df361706a4485c742bd6788478fa17d7").to_vec(),
			hex!("2243525c5efd4b9c3d3c45ac0ca3fe4dd85e830a4ce6b65fa1eeaee202839703301d1d33be6da8e509df21cc35964723180eed7532537db9ae5e7d48f195c915").to_vec(),
		),
		(
			"Bn128Mul",
			H160::from_low_u64_be(7),
			hex!("2bd3e6d0f3b142924f5ca7b49ce5b9d54c4703d7ae5648e61d02268b1a0a9fb721611ce0a6af85915e2f1d70300909ce2e49dfad4a4619c8390cae66cefdb20400000000000000000000000000000000000000000000000011138ce750fa15c2").to_vec(),
			hex!("070a8d6a982153cae4be29d434e8faef8a47b274a053f5a4ee2a6c9c13c31e5c031b8ce914eba3a9ffb989f9cdd5b0f01943074bf4f0f315690ec3cec6981afc").to_vec(),
		),
		(
			"Bn128Pairing",
			H160::from_low_u64_be(8),
			hex!("1c76476f4def4bb94541d57ebba1193381ffa7aa76ada664dd31c16024c43f593034dd2920f673e204fee2811c678745fc819b55d3e9d294e45c9b03a76aef41209dd15ebff5d46c4bd888e51a93cf99a7329636c63514396b4a452003a35bf704bf11ca01483bfa8b34b43561848d28905960114c8ac04049af4b6315a416782bb8324af6cfc93537a2ad1a445cfd0ca2a71acd7ac41fadbf933c2a51be344d120a2a4cf30c1bf9845f20c6fe39e07ea2cce61f0c9bb048165fe5e4de877550111e129f1cf1097710d41c4ac70fcdfa5ba2023c6ff1cbeac322de49d1b6df7c2032c61a830e3c17286de9462bf242fca2883585b93870a73853face6a6bf411198e9393920d483a7260bfb731fb5d25f1aa493335a9e71297e485b7aef312c21800deef121f1e76426a00665e5c4479674322d4f75edadd46debd5cd992f6ed090689d0585ff075ec9e99ad690c3395bc4b313370b38ef355acdadcd122975b12c85ea5db8c6deb4aab71808dcb408fe3d1e7690c43d37b4ce6cc0166fa7daa").to_vec(),
			hex!("0000000000000000000000000000000000000000000000000000000000000001").to_vec(),
		),
		(
			"Blake2F",
			H160::from_low_u64_be(9),
			hex!("0000000048c9bdf267e6096a3ba7ca8485ae67bb2bf894fe72f36e3cf1361d5f3af54fa5d182e6ad7f520e511f6c3e2b8c68059b6bbd41fbabd9831f79217e1319cde05b61626300000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000300000000000000000000000000000001").to_vec(),
			hex!("08c9bcf367e6096a3ba7ca8485ae67bb2bf894fe72f36e3cf1361d5f3af54fa5d282e6ad7f520e511f6c3e2b8c68059b9442be0454267ce079217e1319cde05b").to_vec(),
		),
	];

	for (description, precompile_addr, input, output) in cases {
		let (code, _code_hash) = compile_module("call_and_return").unwrap();
		ExtBuilder::default().build().execute_with(|| {
			let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
			let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
				.native_value(1_000)
				.build_and_unwrap_contract();

			let result = builder::bare_call(addr)
				.data(
					(&precompile_addr, 100u64)
						.encode()
						.into_iter()
						.chain(input)
						.collect::<Vec<_>>(),
				)
				.build_and_unwrap_result();

			assert_eq!(
				Pallet::<Test>::evm_balance(&precompile_addr),
				U256::from(100),
				"{description}: unexpected balance"
			);
			assert_eq!(
				alloy_core::hex::encode(result.data),
				alloy_core::hex::encode(output),
				"{description} Unexpected output for precompile: {precompile_addr:?}",
			);
			assert_eq!(result.flags, ReturnFlags::empty());
		});
	}
}

#[test]
fn precompiles_work() {
	use crate::precompiles::Precompile;
	use alloy_core::sol_types::{Panic, PanicKind, Revert, SolError, SolInterface, SolValue};
	use precompiles::{INoInfo, NoInfo};

	let precompile_addr = H160(NoInfo::<Test>::MATCHER.base_address());

	let cases = vec![
		(
			INoInfo::INoInfoCalls::identity(INoInfo::identityCall { number: 42u64.into() })
				.abi_encode(),
			42u64.abi_encode(),
			RuntimeReturnCode::Success,
		),
		(
			INoInfo::INoInfoCalls::reverts(INoInfo::revertsCall { error: "panic".to_string() })
				.abi_encode(),
			Revert::from("panic").abi_encode(),
			RuntimeReturnCode::CalleeReverted,
		),
		(
			INoInfo::INoInfoCalls::panics(INoInfo::panicsCall {}).abi_encode(),
			Panic::from(PanicKind::Assert).abi_encode(),
			RuntimeReturnCode::CalleeReverted,
		),
		(
			INoInfo::INoInfoCalls::errors(INoInfo::errorsCall {}).abi_encode(),
			Vec::new(),
			RuntimeReturnCode::CalleeTrapped,
		),
		// passing non decodeable input reverts with solidity panic
		(
			b"invalid".to_vec(),
			Panic::from(PanicKind::ResourceError).abi_encode(),
			RuntimeReturnCode::CalleeReverted,
		),
		(
			INoInfo::INoInfoCalls::passData(INoInfo::passDataCall {
				inputLen: limits::CALLDATA_BYTES,
			})
			.abi_encode(),
			Vec::new(),
			RuntimeReturnCode::Success,
		),
		(
			INoInfo::INoInfoCalls::passData(INoInfo::passDataCall {
				inputLen: limits::CALLDATA_BYTES + 1,
			})
			.abi_encode(),
			Vec::new(),
			RuntimeReturnCode::CalleeTrapped,
		),
		(
			INoInfo::INoInfoCalls::returnData(INoInfo::returnDataCall {
				returnLen: limits::CALLDATA_BYTES - 4,
			})
			.abi_encode(),
			vec![42u8; limits::CALLDATA_BYTES as usize - 4],
			RuntimeReturnCode::Success,
		),
		(
			INoInfo::INoInfoCalls::returnData(INoInfo::returnDataCall {
				returnLen: limits::CALLDATA_BYTES + 1,
			})
			.abi_encode(),
			vec![],
			RuntimeReturnCode::CalleeTrapped,
		),
	];

	for (input, output, error_code) in cases {
		let (code, _code_hash) = compile_module("call_and_returncode").unwrap();
		ExtBuilder::default().build().execute_with(|| {
			let id = <Test as Config>::AddressMapper::to_account_id(&precompile_addr);
			let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
			let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
				.native_value(1000)
				.build_and_unwrap_contract();

			let result = builder::bare_call(addr)
				.data(
					(&precompile_addr, 0u64).encode().into_iter().chain(input).collect::<Vec<_>>(),
				)
				.build_and_unwrap_result();

			// no account or contract info should be created for a NoInfo pre-compile
			assert!(get_contract_checked(&precompile_addr).is_none());
			assert!(!System::account_exists(&id));
			assert_eq!(Pallet::<Test>::evm_balance(&precompile_addr), U256::zero());

			assert_eq!(result.flags, ReturnFlags::empty());
			assert_eq!(u32::from_le_bytes(result.data[..4].try_into().unwrap()), error_code as u32);
			assert_eq!(
				&result.data[4..],
				&output,
				"Unexpected output for precompile: {precompile_addr:?}",
			);
		});
	}
}

/// A call to a precompile with `CLONE_INPUT` or `FORWARD_INPUT` pays for decoding the input it
/// passes on, like a call that passes the same input from memory.
///
/// Solidity cannot set these flags, so the caller is assembled here. It calls the `NoInfo`
/// precompile with the flags, which pass the caller's own input on, and ignores the result.
#[test]
fn precompile_call_charges_decoding_of_cloned_and_forwarded_input() {
	use crate::{RuntimeCosts, WeightToken, precompiles::Precompile};
	use alloy_core::sol_types::SolCall;
	use pallet_revive_uapi::CallFlags;
	use polkavm_common::{
		abi::MemoryMapBuilder,
		program::{Instruction, InstructionSetKind, Reg},
		writer::ProgramBlobBuilder,
	};

	// The callee address padded to 32 bytes, the deposit limit and the value.
	let mut ro_data = vec![0u8; 32];
	ro_data[..20].copy_from_slice(&NoInfo::<Test>::MATCHER.base_address());
	ro_data.extend([u8::MAX; 32]);
	ro_data.extend([0u8; 32]);
	let ro_data_address = u64::from(
		MemoryMapBuilder::new(limits::PAGE_SIZE)
			.ro_data_size(ro_data.len() as u32)
			.build()
			.unwrap()
			.ro_data_address(),
	);
	let pack_hi_lo = |hi: u64, lo: u64| (hi << 32) | lo;
	let caller = |flags: CallFlags| {
		let mut blob = ProgramBlobBuilder::new(InstructionSetKind::ReviveV1);
		blob.set_ro_data_size(ro_data.len() as u32);
		blob.set_ro_data(ro_data.clone());
		blob.add_import(b"call");
		blob.add_export_by_basic_block(0, b"deploy");
		blob.add_export_by_basic_block(1, b"call");
		blob.set_code(
			&[
				// deploy: return
				Instruction::jump_indirect(Reg::RA.into(), 0),
				// call: call the precompile without input from memory and without output, then
				// return
				Instruction::load_imm64(
					Reg::A0.into(),
					pack_hi_lo(flags.bits().into(), ro_data_address),
				),
				Instruction::load_imm64(Reg::A1.into(), u64::MAX),
				Instruction::load_imm64(Reg::A2.into(), u64::MAX),
				Instruction::load_imm64(
					Reg::A3.into(),
					pack_hi_lo(ro_data_address + 32, ro_data_address + 64),
				),
				Instruction::load_imm64(Reg::A4.into(), 0),
				Instruction::load_imm64(Reg::A5.into(), u64::MAX),
				Instruction::ecalli(0),
				Instruction::jump_indirect(Reg::RA.into(), 0),
			],
			&[],
		);
		blob.to_vec().unwrap()
	};

	let small_input = INoInfo::revertsCall { error: String::new() }.abi_encode();
	let large_input =
		INoInfo::revertsCall { error: "a".repeat(limits::CALLDATA_BYTES as usize - 100) }
			.abi_encode();
	let decode_weight = |input: &[u8]| {
		<RuntimeCosts as WeightToken<Test>>::weight(&RuntimeCosts::PrecompileDecode(
			input.len() as u32
		))
	};
	let decode_difference = decode_weight(&large_input).saturating_sub(decode_weight(&small_input));
	assert!(decode_difference.ref_time() > 0);

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000_000_000_000);
		for flags in [CallFlags::CLONE_INPUT, CallFlags::FORWARD_INPUT] {
			let Contract { addr, .. } =
				builder::bare_instantiate(Code::Upload(caller(flags))).build_and_unwrap_contract();
			let weight_consumed = |input: &[u8]| {
				let result = builder::bare_call(addr).data(input.to_vec()).build();
				assert!(result.result.is_ok_and(|output| !output.did_revert()), "{flags:?}");
				result.weight_consumed
			};
			let difference =
				weight_consumed(&large_input).saturating_sub(weight_consumed(&small_input));
			assert!(
				difference.all_gte(decode_difference),
				"{flags:?}: the larger input costs {difference:?} more, decoding it costs \
				 {decode_difference:?} more",
			);
		}
	});
}

#[test]
fn precompiles_with_info_creates_contract() {
	use crate::precompiles::Precompile;
	use alloy_core::sol_types::SolInterface;
	use precompiles::{IWithInfo, WithInfo};

	let precompile_addr = H160(WithInfo::<Test>::MATCHER.base_address());

	let cases = vec![(
		IWithInfo::IWithInfoCalls::dummy(IWithInfo::dummyCall {}).abi_encode(),
		Vec::<u8>::new(),
		RuntimeReturnCode::Success,
	)];

	for (input, output, error_code) in cases {
		let (code, _code_hash) = compile_module("call_and_returncode").unwrap();
		ExtBuilder::default().build().execute_with(|| {
			let id = <Test as Config>::AddressMapper::to_account_id(&precompile_addr);
			let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
			let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
				.native_value(1000)
				.build_and_unwrap_contract();

			let result = builder::bare_call(addr)
				.data(
					(&precompile_addr, 0u64).encode().into_iter().chain(input).collect::<Vec<_>>(),
				)
				.build_and_unwrap_result();

			// a pre-compile with contract info should create an account on first call
			assert!(get_contract_checked(&precompile_addr).is_some());
			assert!(System::account_exists(&id));
			assert_eq!(Pallet::<Test>::evm_balance(&precompile_addr), U256::from(0));

			assert_eq!(result.flags, ReturnFlags::empty());
			assert_eq!(u32::from_le_bytes(result.data[..4].try_into().unwrap()), error_code as u32);
			assert_eq!(
				&result.data[4..],
				&output,
				"Unexpected output for precompile: {precompile_addr:?}",
			);
		});
	}
}

#[test]
fn bump_nonce_once_works() {
	let (code, hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		frame_system::Account::<Test>::mutate(&ALICE, |account| account.nonce = 1);

		let do_not_bump = ExecConfig::new_substrate_tx_without_bump();

		let _ = <Test as Config>::Currency::set_balance(&BOB, 1_000_000);
		frame_system::Account::<Test>::mutate(&BOB, |account| account.nonce = 1);

		builder::bare_instantiate(Code::Upload(code.clone()))
			.origin(RuntimeOrigin::signed(ALICE))
			.salt(None)
			.build_and_unwrap_result();
		assert_eq!(System::account_nonce(&ALICE), 2);

		// instantiate again is ok
		let result = builder::bare_instantiate(Code::Existing(hash))
			.origin(RuntimeOrigin::signed(ALICE))
			.salt(None)
			.build()
			.result;
		assert!(result.is_ok());

		builder::bare_instantiate(Code::Upload(code.clone()))
			.origin(RuntimeOrigin::signed(BOB))
			.exec_config(ExecConfig::new_substrate_tx_without_bump())
			.salt(None)
			.build_and_unwrap_result();
		assert_eq!(System::account_nonce(&BOB), 1);

		// instantiate again should fail
		let err = builder::bare_instantiate(Code::Upload(code))
			.origin(RuntimeOrigin::signed(BOB))
			.exec_config(do_not_bump)
			.salt(None)
			.build()
			.result
			.unwrap_err();

		assert_eq!(err, <Error<Test>>::DuplicateContract.into());
	});
}

#[test]
fn code_size_for_precompiles_works() {
	use crate::precompiles::Precompile;
	use precompiles::NoInfo;

	let builtin_precompile = H160(NoInfo::<Test>::MATCHER.base_address());
	let primitive_precompile = H160::from_low_u64_be(1);

	let (code, _code_hash) = compile_module("extcodesize").unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.native_value(1000)
			.build_and_unwrap_contract();

		// the primitive pre-compiles return 0 code size on eth
		builder::bare_call(addr)
			.data((&primitive_precompile, 0u64).encode())
			.build_and_unwrap_result();

		// other precompiles should return the minimal evm revert code
		builder::bare_call(addr)
			.data((&builtin_precompile, 5u64).encode())
			.build_and_unwrap_result();
	});
}

#[test]
fn call_data_limit_is_enforced_subcalls() {
	let (code, _code_hash) = compile_module("call_with_input_size").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let cases: Vec<(u32, Box<dyn FnOnce(_)>)> = vec![
			(
				0_u32,
				Box::new(|result| {
					assert_ok!(result);
				}),
			),
			(
				1_u32,
				Box::new(|result| {
					assert_ok!(result);
				}),
			),
			(
				limits::CALLDATA_BYTES,
				Box::new(|result| {
					assert_ok!(result);
				}),
			),
			(
				limits::CALLDATA_BYTES + 1,
				Box::new(|result| {
					assert_err!(result, <Error<Test>>::CallDataTooLarge);
				}),
			),
		];

		for (callee_input_size, assert_result) in cases {
			let result = builder::bare_call(addr).data(callee_input_size.encode()).build().result;
			assert_result(result);
		}
	});
}

#[test]
fn call_data_limit_is_enforced_root_call() {
	let (code, _code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let cases: Vec<(H160, u32, Box<dyn FnOnce(_)>)> = vec![
			(
				addr,
				0_u32,
				Box::new(|result| {
					assert_ok!(result);
				}),
			),
			(
				addr,
				1_u32,
				Box::new(|result| {
					assert_ok!(result);
				}),
			),
			(
				addr,
				limits::CALLDATA_BYTES,
				Box::new(|result| {
					assert_ok!(result);
				}),
			),
			(
				addr,
				limits::CALLDATA_BYTES + 1,
				Box::new(|result| {
					assert_err!(result, <Error<Test>>::CallDataTooLarge);
				}),
			),
			(
				// limit is not enforced when tx calls EOA
				BOB_ADDR,
				limits::CALLDATA_BYTES + 1,
				Box::new(|result| {
					assert_ok!(result);
				}),
			),
		];

		for (addr, callee_input_size, assert_result) in cases {
			let result = builder::bare_call(addr)
				.data(vec![42; callee_input_size as usize])
				.build()
				.result;
			assert_result(result);
		}
	});
}

#[test]
fn return_data_limit_is_enforced() {
	let (code, _code_hash) = compile_module("return_sized").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let cases: Vec<(u32, Box<dyn FnOnce(_)>)> = vec![
			(
				1_u32,
				Box::new(|result| {
					assert_ok!(result);
				}),
			),
			(
				limits::CALLDATA_BYTES,
				Box::new(|result| {
					assert_ok!(result);
				}),
			),
			(
				limits::CALLDATA_BYTES + 1,
				Box::new(|result| {
					assert_err!(result, <Error<Test>>::ReturnDataTooLarge);
				}),
			),
		];

		for (return_size, assert_result) in cases {
			let result = builder::bare_call(addr).data(return_size.encode()).build().result;
			assert_result(result);
		}
	});
}

#[test]
fn storage_deposit_from_hold_works() {
	let ed = 200;
	let (binary, code_hash) = compile_module("dummy").unwrap();
	ExtBuilder::default().existential_deposit(ed).build().execute_with(|| {
		let hold_initial = 500_000;
		<Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(hold_initial));
		let mut exec_config = ExecConfig::new_substrate_tx();
		exec_config.collect_deposit_from_hold = Some((0u32.into(), Default::default()));

		// Instantiate the BOB contract.
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(binary))
			.exec_config(exec_config)
			.native_value(1_000)
			.build_and_unwrap_contract();

		// Check that the BOB contract has been instantiated.
		get_contract(&addr);

		let account = <Test as Config>::AddressMapper::to_account_id(&addr);
		let base_deposit = contract_base_deposit(&addr);
		let code_deposit = get_code_deposit(&code_hash);
		assert!(base_deposit > 0);
		assert!(code_deposit > 0);

		assert_eq!(
			get_balance_on_hold(&HoldReason::StorageDepositReserve.into(), &account),
			base_deposit,
		);
		assert_eq!(
			<Test as Config>::FeeInfo::remaining_txfee(),
			hold_initial - base_deposit - code_deposit - ed,
			"the ED that the value brings into the contract account is withdrawn from the txfee \
			 pool, like the base and code deposits",
		);
	});
}

#[test]
fn eip3607_reject_tx_from_contract_or_precompile() {
	let (binary, _code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().existential_deposit(200).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		// the origins from which we try to call a dispatchable
		let Contract { addr: contract_addr, .. } =
			builder::bare_instantiate(Code::Upload(binary)).build_and_unwrap_contract();
		assert!(<AccountInfo<Test>>::is_contract(&contract_addr));
		let blake2_addr = H160::from_low_u64_be(9);
		let system_addr = H160::from_low_u64_be(0x900);
		let addresses = [contract_addr, blake2_addr, system_addr];

		// used to test `dispatch_as_fallback_account`
		let call = Box::new(RuntimeCall::Balances(pallet_balances::Call::transfer_all {
			dest: EVE,
			keep_alive: false,
		}));

		for address in addresses.iter() {
			let origin = <Test as Config>::AddressMapper::to_fallback_account_id(address);

			let result =
				builder::call(BOB_ADDR).origin(RuntimeOrigin::signed(origin.clone())).build();
			assert_err!(result, DispatchError::BadOrigin);

			let result = builder::eth_call(BOB_ADDR)
				.origin(Origin::EthTransaction(origin.clone()).into())
				.build();
			assert_err!(result, DispatchError::BadOrigin);

			let result = builder::instantiate(Default::default())
				.origin(RuntimeOrigin::signed(origin.clone()))
				.build();
			assert_err!(result, DispatchError::BadOrigin);

			let result = builder::eth_instantiate_with_code(Default::default())
				.origin(Origin::EthTransaction(origin.clone()).into())
				.build();
			assert_err!(result, DispatchError::BadOrigin);

			let result = builder::instantiate_with_code(Default::default())
				.origin(RuntimeOrigin::signed(origin.clone()))
				.build();
			assert_err!(result, DispatchError::BadOrigin);

			let result = <Pallet<Test>>::upload_code(
				RuntimeOrigin::signed(origin.clone()),
				Default::default(),
				<BalanceOf<Test>>::MAX,
			);
			assert_err!(result, DispatchError::BadOrigin);

			let result = <Pallet<Test>>::map_account(RuntimeOrigin::signed(origin.clone()));
			assert_err!(result, DispatchError::BadOrigin);

			let result = <Pallet<Test>>::dispatch_as_fallback_account(
				RuntimeOrigin::signed(origin.clone()),
				Box::new((*call.clone()).into()),
			);
			assert_err!(result, DispatchError::BadOrigin);

			let result = <Pallet<Test>>::eth_substrate_call(
				Origin::EthTransaction(origin.clone()).into(),
				Box::new((*call.clone()).into()),
				vec![],
			);
			assert_err!(result, DispatchError::BadOrigin);
		}
	});
}

#[test]
fn eip3607_allow_tx_from_contract_or_precompile_if_debug_setting_configured() {
	let (binary, code_hash) = compile_module("dummy").unwrap();

	let genesis_config = GenesisConfig::<Test> {
		debug_settings: Some(DebugSettings::default().set_bypass_eip_3607(true)),
		..Default::default()
	};

	ExtBuilder::default()
		.genesis_config(Some(genesis_config))
		.existential_deposit(200)
		.build()
		.execute_with(|| {
			DebugFlag::set(true);

			let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

			// the origins from which we try to call a dispatchable
			let Contract { addr: contract_addr, .. } =
				builder::bare_instantiate(Code::Upload(binary.clone())).build_and_unwrap_contract();

			assert!(<AccountInfo<Test>>::is_contract(&contract_addr));

			let blake2_addr = H160::from_low_u64_be(9);
			let system_addr = H160::from_low_u64_be(0x900);
			let addresses = [contract_addr, blake2_addr, system_addr];

			for address in addresses {
				let origin = <Test as Config>::AddressMapper::to_fallback_account_id(&address);

				let _ = <Test as Config>::Currency::set_balance(&origin, 10_000_000_000_000);

				let result =
					builder::call(BOB_ADDR).origin(RuntimeOrigin::signed(origin.clone())).build();
				assert_ok!(result);

				let result = builder::eth_call(BOB_ADDR)
					.origin(Origin::EthTransaction(origin.clone()).into())
					.build();
				assert_ok!(result);

				let result = builder::instantiate(code_hash)
					.origin(RuntimeOrigin::signed(origin.clone()))
					.build();
				assert_ok!(result);

				let result = builder::eth_instantiate_with_code(binary.clone())
					.origin(Origin::EthTransaction(origin.clone()).into())
					.build();
				assert_ok!(result);

				let result = <Pallet<Test>>::dispatch_as_fallback_account(
					RuntimeOrigin::signed(origin.clone()),
					Box::new(
						RuntimeCall::Balances(pallet_balances::Call::transfer_all {
							dest: EVE,
							keep_alive: false,
						})
						.into(),
					),
				);
				assert_ok!(result);

				let result = <Pallet<Test>>::upload_code(
					RuntimeOrigin::signed(origin.clone()),
					binary.clone(),
					<BalanceOf<Test>>::MAX,
				);
				assert_ok!(result);

				let result = <Pallet<Test>>::eth_substrate_call(
					Origin::EthTransaction(origin.clone()).into(),
					Box::new(
						RuntimeCall::System(frame_system::Call::remark { remark: vec![] }).into(),
					),
					vec![],
				);
				assert_ok!(result);
			}
		});
}

#[test]
fn get_set_storage_key_works() {
	let (code, _code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let contract_key_to_test = [1; 32];
		// Checking non-existing keys gets created.
		let storage_value = Pallet::<Test>::get_storage(addr, contract_key_to_test).unwrap();
		assert_eq!(storage_value, None);

		let value_to_write = Some(vec![1, 2, 3]);
		let write_result =
			Pallet::<Test>::set_storage(addr, contract_key_to_test, value_to_write.clone())
				.unwrap();
		assert_eq!(write_result, WriteOutcome::New);
		let storage_value = Pallet::<Test>::get_storage(addr, contract_key_to_test).unwrap();
		assert_eq!(storage_value, value_to_write);

		// Check existing keys overwrite

		let new_value_to_write = Some(vec![5, 1, 2, 3]);
		let write_result =
			Pallet::<Test>::set_storage(addr, contract_key_to_test, new_value_to_write.clone())
				.unwrap();
		assert_eq!(
			write_result,
			WriteOutcome::Overwritten(value_to_write.map(|v| v.len()).unwrap_or_default() as u32)
		);
		let storage_value = Pallet::<Test>::get_storage(addr, contract_key_to_test).unwrap();
		assert_eq!(storage_value, new_value_to_write);
	});
}

#[test]
fn get_set_storage_var_key_works() {
	let (code, _code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let contract_key_to_test = vec![1; 85];
		// Checking non-existing keys gets created.
		let storage_value =
			Pallet::<Test>::get_storage_var_key(addr, contract_key_to_test.clone()).unwrap();
		assert_eq!(storage_value, None);

		let value_to_write = Some(vec![1, 2, 3]);
		let write_result = Pallet::<Test>::set_storage_var_key(
			addr,
			contract_key_to_test.clone(),
			value_to_write.clone(),
		)
		.unwrap();
		assert_eq!(write_result, WriteOutcome::New);
		let storage_value =
			Pallet::<Test>::get_storage_var_key(addr, contract_key_to_test.clone()).unwrap();
		assert_eq!(storage_value, value_to_write);

		// Check existing keys overwrite

		let new_value_to_write = Some(vec![5, 1, 2, 3]);
		let write_result = Pallet::<Test>::set_storage_var_key(
			addr,
			contract_key_to_test.clone(),
			new_value_to_write.clone(),
		)
		.unwrap();
		assert_eq!(
			write_result,
			WriteOutcome::Overwritten(value_to_write.map(|v| v.len()).unwrap_or_default() as u32)
		);
		let storage_value =
			Pallet::<Test>::get_storage_var_key(addr, contract_key_to_test.clone()).unwrap();
		assert_eq!(storage_value, new_value_to_write);
	});
}

#[test]
fn get_set_immutables_works() {
	let (code, _code_hash) = compile_module("immutable_data").unwrap();

	ExtBuilder::default().existential_deposit(100).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let data = [0xfe; 8];

		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.data(data.to_vec())
			.build_and_unwrap_contract();

		// Checking non-existing keys gets created.
		let immutable_data = Pallet::<Test>::get_immutables(addr).unwrap();
		assert_eq!(immutable_data, data.to_vec());

		let new_data = [0xdeu8; 8].to_vec();

		Pallet::<Test>::set_immutables(addr, BoundedVec::truncate_from(new_data.clone())).unwrap();
		let immutable_data = Pallet::<Test>::get_immutables(addr).unwrap();
		assert_eq!(immutable_data, new_data);
	});
}

#[test]
fn consume_all_gas_works() {
	let (code, code_hash) = compile_module("consume_all_gas").unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		assert_eq!(
			builder::bare_instantiate(Code::Upload(code)).build().weight_consumed,
			WEIGHT_LIMIT,
			"callvalue == 0 should consume all gas in deploy"
		);
		assert_ne!(
			builder::bare_instantiate(Code::Existing(code_hash))
				.evm_value(1.into())
				.build()
				.weight_consumed,
			WEIGHT_LIMIT,
			"callvalue == 1 should not consume all gas in deploy"
		);

		let Contract { addr, .. } = builder::bare_instantiate(Code::Existing(code_hash))
			.evm_value(2.into())
			.build_and_unwrap_contract();

		assert_eq!(
			builder::bare_call(addr).build().weight_consumed,
			WEIGHT_LIMIT,
			"callvalue == 0 should consume all gas"
		);
		assert_ne!(
			builder::bare_call(addr).evm_value(1.into()).build().weight_consumed,
			WEIGHT_LIMIT,
			"callvalue == 1 should not consume all gas"
		);
	});
}

#[test]
fn existential_deposit_shall_not_be_charged_twice() {
	let (code, _) = compile_module("dummy").unwrap();

	let salt = [0u8; 32];

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000_000);
		let callee_addr = create2(
			&ALICE_ADDR,
			&code,
			&[0u8; 0], // empty input
			&salt,
		);
		let callee_account = <Test as Config>::AddressMapper::to_account_id(&callee_addr);

		// first send funds to callee_addr
		let _ = <Test as Config>::Currency::set_balance(&callee_account, Contracts::min_balance());
		assert_eq!(get_balance(&callee_account), Contracts::min_balance());

		// then deploy contract to callee_addr using create2
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some(salt))
			.build_and_unwrap_contract();

		assert_eq!(callee_addr, addr);

		// check we charged ed only 1 time
		assert_eq!(get_balance(&callee_account), Contracts::min_balance());
	});
}

#[test]
fn self_destruct_by_syscall_tracing_works() {
	use crate::evm::{PrestateTracer, PrestateTracerConfig, Tracer};

	let (binary, _code_hash) = compile_module("self_destruct_by_syscall").unwrap();

	struct TestCase {
		description: &'static str,
		create_tracer: Box<dyn FnOnce() -> Tracer<Test>>,
		expected_trace_fn: Box<dyn FnOnce(H160, Vec<u8>) -> TraceV1>,
		modify_trace_fn: Option<Box<dyn FnOnce(TraceV1) -> TraceV1>>,
	}

	let test_cases = vec![
		TestCase {
			description: "CallTracer",
			create_tracer: Box::new(|| Tracer::CallTracer(CallTracer::new(Default::default()))),
			expected_trace_fn: Box::new(|addr, _binary| {
				TraceV1::Call(CallTraceV1 {
					from: ALICE_ADDR,
					to: addr,
					call_type: CallTypeV1::Call,
					value: Some(U256::zero()),
					gas: 0,
					gas_used: 0,
					calls: vec![CallTraceV1 {
						from: addr,
						to: DJANGO_ADDR,
						gas: 0,

						call_type: CallTypeV1::Selfdestruct,
						value: Some(Pallet::<Test>::convert_native_to_evm(100_000u128)),
						..Default::default()
					}],
					..Default::default()
				})
			}),
			modify_trace_fn: Some(Box::new(|mut actual_trace| {
				if let TraceV1::Call(trace) = &mut actual_trace {
					trace.gas = 0;
					trace.gas_used = 0;
					trace.calls[0].gas = 0;
				}
				actual_trace
			})),
		},
		TestCase {
			description: "PrestateTracer (diff mode)",
			create_tracer: Box::new(|| {
				Tracer::PrestateTracer(PrestateTracer::new(PrestateTracerConfig {
					diff_mode: true,
					disable_storage: false,
					disable_code: false,
				}))
			}),
			expected_trace_fn: Box::new(|addr, binary| {
				use alloy_core::hex;

				let json = r#"{
					"pre": {
						"{{ALICE_ADDR}}": {
							"balance": "{{ALICE_BALANCE_PRE}}",
							"nonce": 1
						},
						"{{DJANGO_ADDR}}": {
							"balance": "{{DJANGO_BALANCE}}"
						},
						"{{CONTRACT_ADDR}}": {
							"balance": "{{CONTRACT_BALANCE}}",
							"nonce": 1,
							"code": "{{CONTRACT_CODE}}"
						}
					},
					"post": {
						"{{ALICE_ADDR}}": {
							"balance": "{{ALICE_BALANCE_POST}}"
						},
						"{{DJANGO_ADDR}}": {
							"balance": "{{DJANGO_BALANCE_POST}}"
						},
						"{{CONTRACT_ADDR}}": {
							"balance": "0x0"
						}
					}
				}"#;

				let alice_balance_pre = Pallet::<Test>::evm_balance(&ALICE_ADDR);
				let alice_balance_post = alice_balance_pre - 50_000_000u64;
				let django_balance = Pallet::<Test>::evm_balance(&DJANGO_ADDR);
				let contract_balance = Pallet::<Test>::evm_balance(&addr);
				let django_balance_post = contract_balance;

				let json = json
					.replace("{{ALICE_ADDR}}", &format!("{:#x}", ALICE_ADDR))
					.replace("{{ALICE_BALANCE_PRE}}", &format!("{:#x}", alice_balance_pre))
					.replace("{{ALICE_BALANCE_POST}}", &format!("{:#x}", alice_balance_post))
					.replace("{{CONTRACT_ADDR}}", &format!("{:#x}", addr))
					.replace("{{DJANGO_ADDR}}", &format!("{:#x}", DJANGO_ADDR))
					.replace("{{CONTRACT_ADDR}}", &format!("{:#x}", addr))
					.replace("{{DJANGO_BALANCE}}", &format!("{:#x}", django_balance))
					.replace("{{CONTRACT_BALANCE}}", &format!("{:#x}", contract_balance))
					.replace("{{DJANGO_BALANCE_POST}}", &format!("{:#x}", django_balance_post))
					.replace("{{CONTRACT_CODE}}", &format!("0x{}", hex::encode(&binary)));

				let expected: PrestateTraceV1 = serde_json::from_str(&json).unwrap();
				TraceV1::Prestate(expected)
			}),
			modify_trace_fn: None,
		},
		TestCase {
			description: "PrestateTracer (prestate mode)",
			create_tracer: Box::new(|| {
				Tracer::PrestateTracer(PrestateTracer::new(PrestateTracerConfig {
					diff_mode: false,
					disable_storage: false,
					disable_code: false,
				}))
			}),
			expected_trace_fn: Box::new(|addr, binary| {
				use alloy_core::hex;

				let json = r#"{
					"{{ALICE_ADDR}}": {
						"balance": "{{ALICE_BALANCE}}",
						"nonce": 1
					},
					"{{CONTRACT_ADDR}}": {
						"balance": "{{CONTRACT_BALANCE}}",
						"nonce": 1,
						"code": "{{CONTRACT_CODE}}"
					},
					"{{DJANGO_ADDR}}": {
						"balance": "{{DJANGO_BALANCE}}"
					}
				}"#;

				let alice_balance = Pallet::<Test>::evm_balance(&ALICE_ADDR);
				let contract_balance = Pallet::<Test>::evm_balance(&addr);
				let django_balance = Pallet::<Test>::evm_balance(&DJANGO_ADDR);

				let json = json
					.replace("{{ALICE_ADDR}}", &format!("{:#x}", ALICE_ADDR))
					.replace("{{CONTRACT_ADDR}}", &format!("{:#x}", addr))
					.replace("{{DJANGO_ADDR}}", &format!("{:#x}", DJANGO_ADDR))
					.replace("{{ALICE_BALANCE}}", &format!("{:#x}", alice_balance))
					.replace("{{CONTRACT_BALANCE}}", &format!("{:#x}", contract_balance))
					.replace("{{DJANGO_BALANCE}}", &format!("{:#x}", django_balance))
					.replace("{{CONTRACT_CODE}}", &format!("0x{}", hex::encode(&binary)));

				let expected: PrestateTraceV1 = serde_json::from_str(&json).unwrap();
				TraceV1::Prestate(expected)
			}),
			modify_trace_fn: None,
		},
	];

	for TestCase { description, create_tracer, expected_trace_fn, modify_trace_fn } in test_cases {
		ExtBuilder::default().existential_deposit(50).build().execute_with(|| {
			let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

			let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(binary.clone()))
				.native_value(100_000)
				.build_and_unwrap_contract();

			get_contract(&addr);

			let expected_trace = expected_trace_fn(addr, binary.clone());
			let mut tracer = create_tracer();
			trace(tracer.as_tracing(), || {
				builder::call(addr).build().unwrap();
			});

			let mut trace = TraceV1::from(tracer.collect_trace().unwrap());

			if let Some(modify_trace_fn) = modify_trace_fn {
				trace = modify_trace_fn(trace);
			}
			let trace_wrapped = match trace {
				TraceV1::Call(ct) => TraceV1::Call(ct),
				TraceV1::Prestate(pt) => TraceV1::Prestate(pt),
				TraceV1::Execution(_) => panic!("Execution trace not expected"),
			};

			assert_eq!(trace_wrapped, expected_trace, "Trace mismatch for: {}", description);
		});
	}
}

#[test]
fn delegate_call_with_gas_limit() {
	let (caller_binary, _caller_code_hash) = compile_module("delegate_call_evm").unwrap();
	let (callee_binary, _callee_code_hash) = compile_module("delegate_call_lib").unwrap();

	ExtBuilder::default().existential_deposit(500).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_binary))
				.native_value(300_000)
				.build_and_unwrap_contract();

		let Contract { addr: callee_addr, .. } =
			builder::bare_instantiate(Code::Upload(callee_binary))
				.native_value(100_000)
				.build_and_unwrap_contract();

		// fails, not enough gas
		assert_err!(
			builder::bare_call(caller_addr)
				.native_value(1337)
				.data((callee_addr, 100u64).encode())
				.build()
				.result,
			Error::<Test>::ContractTrapped,
		);

		assert_ok!(
			builder::call(caller_addr)
				.value(1337)
				.data((callee_addr, 100_000_000_000u64).encode())
				.build()
		);
	});
}

#[test]
fn call_with_gas_limit() {
	let (caller_binary, _caller_code_hash) = compile_module("call_with_gas").unwrap();
	let (callee_binary, _callee_code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().existential_deposit(500).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);

		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_binary))
				.native_value(300_000)
				.build_and_unwrap_contract();

		let Contract { addr: callee_addr, .. } =
			builder::bare_instantiate(Code::Upload(callee_binary))
				.native_value(100_000)
				.build_and_unwrap_contract();

		// fails, not enough gas
		assert_err!(
			builder::bare_call(caller_addr)
				.data((callee_addr, 1u64).encode())
				.build()
				.result,
			Error::<Test>::ContractTrapped,
		);

		// succeeds, not enough gas but call stipend will be added
		assert_ok!(
			builder::call(caller_addr)
				.value(1337)
				.data((callee_addr, 100u64).encode())
				.build()
		);

		// succeeds, enough gas
		assert_ok!(
			builder::call(caller_addr)
				.data((callee_addr, 100_000_000_000u64).encode())
				.build()
		);
	});
}

#[test]
fn call_evm_reads_the_value_before_checking_the_flags() {
	let (caller_binary, _caller_code_hash) = compile_module("call_evm_raw").unwrap();
	let (callee_binary, _callee_code_hash) = compile_module("dummy").unwrap();

	ExtBuilder::default().existential_deposit(500).build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let Contract { addr: caller_addr, .. } =
			builder::bare_instantiate(Code::Upload(caller_binary)).build_and_unwrap_contract();
		let Contract { addr: callee_addr, .. } =
			builder::bare_instantiate(Code::Upload(callee_binary)).build_and_unwrap_contract();

		let call = |flags: u32, gas: u64, value_out_of_bounds: bool| {
			builder::bare_call(caller_addr)
				.data((callee_addr, flags, gas, value_out_of_bounds as u32).encode())
				.build()
				.result
		};
		let unknown_flags = !pallet_revive_uapi::CallFlags::all().bits();
		let gas = 100_000_000_000;

		assert_ok!(call(0, gas, false));
		assert_err!(call(unknown_flags, gas, false), Error::<Test>::InvalidCallFlags);
		assert_err!(call(unknown_flags, u64::MAX, false), Error::<Test>::InvalidCallFlags);
		assert_err!(call(0, gas, true), Error::<Test>::OutOfBounds);
		assert_err!(call(unknown_flags, gas, true), Error::<Test>::OutOfBounds);
	});
}
