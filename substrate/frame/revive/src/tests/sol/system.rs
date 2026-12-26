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

//! The pallet-revive shared VM integration test suite.

use crate::{
	AddressMapper, BalanceOf, Code, Config, DebugSettings, ExecConfig, GenesisConfig, Origin,
	TransactionLimits, TransactionMeter, U256,
	evm::fees::InfoT,
	test_utils::{ALICE, ALICE_ADDR, WEIGHT_LIMIT, builder::Contract, deposit_limit},
	tests::{Contracts, DebugFlag, ExtBuilder, RuntimeCall, RuntimeOrigin, Test, builder},
};

use alloy_core::sol_types::{Revert, SolCall, SolConstructor, SolError};
use frame_support::{
	assert_err, assert_ok,
	traits::fungible::{Balanced, Mutate},
};
use hex_literal::hex;
use pallet_revive_fixtures::{
	Callee, FixtureType, OriginIsRoot as OriginIsRootFixture, System as SystemFixture, ZeroOwner,
	compile_module_with_type,
};
use pretty_assertions::{assert_eq, assert_ne};
use revm::primitives::Bytes;
use sp_core::{H160, ed25519};
use sp_io::hashing::keccak_256;
use sp_runtime::{AccountId32, DispatchError, MultiSignature, traits::Verify};
use test_case::test_case;

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn keccak_256_works(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("System", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(SystemFixture::constructorCall { panic: false }.abi_encode())
			.build_and_unwrap_contract();

		let pre = b"revive";
		let expected = keccak_256(pre);

		let result = builder::bare_call(addr)
			.data(SystemFixture::keccak256FuncCall { data: Bytes::from(pre) }.abi_encode())
			.build_and_unwrap_result();

		assert_eq!(&expected, result.data.as_slice());
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn address_works(fixture_type: FixtureType) {
	use crate::tests::eip7702::DelegationTestSetup;

	let (code, _) = compile_module_with_type("System", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(SystemFixture::constructorCall { panic: false }.abi_encode())
			.build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(SystemFixture::addressFuncCall {}.abi_encode())
			.build_and_unwrap_result();

		let decoded = SystemFixture::addressFuncCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(addr, H160::from_slice(decoded.as_slice()));

		// EIP-7702: ADDRESS in delegated code returns the EOA's address, not the contract's
		let setup = DelegationTestSetup::default();
		setup.authorize(addr);

		let result = builder::bare_call(setup.signer.address)
			.data(SystemFixture::addressFuncCall {}.abi_encode())
			.build_and_unwrap_result();

		let decoded = SystemFixture::addressFuncCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(setup.signer.address, H160::from_slice(decoded.as_slice()));
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn caller_works(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("System", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(SystemFixture::constructorCall { panic: false }.abi_encode())
			.build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(SystemFixture::callerCall {}.abi_encode())
			.build_and_unwrap_result();

		let decoded = SystemFixture::callerCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(ALICE_ADDR, H160::from_slice(decoded.as_slice()));
	});
}

/// Anyone can sign as an account whose id is an Ed25519 point of small order: the signature
/// `(R = identity, s = 0)` verifies for every message. Such an account must not be able to call a
/// contract as the zero address, which is the owner of every contract that renounced ownership.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn forgeable_accounts_are_not_the_zero_address(fixture_type: FixtureType) {
	// Every encoding that decodes to an Ed25519 point of small order.
	const SMALL_ORDER_KEYS: [[u8; 32]; 14] = [
		hex!("0000000000000000000000000000000000000000000000000000000000000000"),
		hex!("0000000000000000000000000000000000000000000000000000000000000080"),
		hex!("0100000000000000000000000000000000000000000000000000000000000000"),
		hex!("0100000000000000000000000000000000000000000000000000000000000080"),
		hex!("26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc05"),
		hex!("26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc85"),
		hex!("c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a"),
		hex!("c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac03fa"),
		hex!("ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f"),
		hex!("ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"),
		hex!("edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f"),
		hex!("edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"),
		hex!("eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f"),
		hex!("eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"),
	];
	const MESSAGE: &[u8] = b"any message";

	// `R` is the identity point and `s` is zero.
	let mut forged = [0u8; 64];
	forged[0] = 1;
	let forged = MultiSignature::Ed25519(ed25519::Signature::from_raw(forged));

	let (code, _) = compile_module_with_type("ZeroOwner", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		// The only account that maps to the zero address rejects the forged signature.
		let zero_account = <Test as Config>::AddressMapper::to_account_id(&H160::zero());
		assert_eq!(H160::zero(), <Test as Config>::AddressMapper::to_address(&zero_account));
		assert!(!forged.verify(MESSAGE, &zero_account));

		for key in SMALL_ORDER_KEYS {
			let account = AccountId32::new(key);
			// The test proves nothing unless the signature of the account can be forged.
			assert!(forged.verify(MESSAGE, &account));

			let _ = <Test as Config>::Currency::set_balance(&account, 100_000_000_000);
			<Test as Config>::AddressMapper::map(&account).unwrap();
			let caller = <Test as Config>::AddressMapper::to_address(&account);
			assert_eq!(H160::from_slice(&keccak_256(&key)[12..]), caller);
			assert_ne!(H160::zero(), caller);

			let result = builder::bare_call(addr)
				.origin(RuntimeOrigin::signed(account))
				.data(ZeroOwner::ownerOnlyCall {}.abi_encode())
				.build_and_unwrap_result();
			assert!(result.did_revert());
			assert_eq!(ZeroOwner::NotOwner { caller: caller.0.into() }.abi_encode(), result.data);
		}

		let result = builder::bare_call(addr)
			.data(ZeroOwner::ownerCalledCall {}.abi_encode())
			.build_and_unwrap_result();
		assert!(!ZeroOwner::ownerCalledCall::abi_decode_returns(&result.data).unwrap());
	});
}

/// No transaction can be sent from the zero address, no matter how its origin was authenticated.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn zero_address_cannot_send_transactions(fixture_type: FixtureType) {
	let (code, code_hash) = compile_module_with_type("ZeroOwner", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code.clone())).build_and_unwrap_contract();

		let zero_account = <Test as Config>::AddressMapper::to_account_id(&H160::zero());
		let _ = <Test as Config>::Currency::set_balance(&zero_account, 100_000_000_000);
		let signed = RuntimeOrigin::signed(zero_account.clone());
		let eth_signed: RuntimeOrigin = Origin::EthTransaction(zero_account).into();
		let owner_only = ZeroOwner::ownerOnlyCall {}.abi_encode();
		let remark = Box::new(RuntimeCall::System(frame_system::Call::remark { remark: vec![] }));

		assert_err!(
			builder::call(addr).origin(signed.clone()).data(owner_only.clone()).build(),
			DispatchError::BadOrigin,
		);
		assert_err!(
			builder::eth_call(addr).origin(eth_signed.clone()).data(owner_only).build(),
			DispatchError::BadOrigin,
		);
		assert_err!(
			builder::instantiate(code_hash).origin(signed.clone()).build(),
			DispatchError::BadOrigin,
		);
		assert_err!(
			builder::instantiate_with_code(code.clone()).origin(signed.clone()).build(),
			DispatchError::BadOrigin,
		);
		assert_err!(
			builder::eth_instantiate_with_code(code.clone())
				.origin(eth_signed.clone())
				.build(),
			DispatchError::BadOrigin,
		);
		assert_err!(
			Contracts::upload_code(signed.clone(), code, <BalanceOf<Test>>::MAX),
			DispatchError::BadOrigin,
		);
		assert_err!(Contracts::map_account(signed.clone()), DispatchError::BadOrigin);
		assert_err!(
			Contracts::dispatch_as_fallback_account(signed, Box::new((*remark.clone()).into())),
			DispatchError::BadOrigin,
		);
		assert_err!(
			Contracts::eth_substrate_call(eth_signed, Box::new((*remark).into()), vec![]),
			DispatchError::BadOrigin,
		);

		let result = builder::bare_call(addr)
			.data(ZeroOwner::ownerCalledCall {}.abi_encode())
			.build_and_unwrap_result();
		assert!(!ZeroOwner::ownerCalledCall::abi_decode_returns(&result.data).unwrap());
	});
}

/// The debug setting that lifts EIP-3607 allows a development chain to impersonate any address.
/// This includes the zero address.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn zero_address_can_send_transactions_with_debug_setting(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("ZeroOwner", fixture_type).unwrap();
	let genesis_config = GenesisConfig::<Test> {
		debug_settings: Some(DebugSettings::default().set_bypass_eip_3607(true)),
		..Default::default()
	};
	ExtBuilder::default()
		.genesis_config(Some(genesis_config))
		.build()
		.execute_with(|| {
			DebugFlag::set(true);
			let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
			let Contract { addr, .. } =
				builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

			let zero_account = <Test as Config>::AddressMapper::to_account_id(&H160::zero());
			let _ = <Test as Config>::Currency::set_balance(&zero_account, 100_000_000_000);

			assert_ok!(
				builder::call(addr)
					.origin(RuntimeOrigin::signed(zero_account))
					.data(ZeroOwner::ownerOnlyCall {}.abi_encode())
					.build()
			);

			let result = builder::bare_call(addr)
				.data(ZeroOwner::ownerCalledCall {}.abi_encode())
				.build_and_unwrap_result();
			assert!(ZeroOwner::ownerCalledCall::abi_decode_returns(&result.data).unwrap());
		});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn callvalue_works(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("System", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(SystemFixture::constructorCall { panic: false }.abi_encode())
			.build_and_unwrap_contract();

		let value = 1337u64;

		let result = builder::bare_call(addr)
			.evm_value(value.into())
			.data(SystemFixture::callvalueCall {}.abi_encode())
			.build_and_unwrap_result();

		let decoded = SystemFixture::callvalueCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(value, decoded);
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn calldataload_works(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("System", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(SystemFixture::constructorCall { panic: false }.abi_encode())
			.build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(SystemFixture::calldataloadCall { offset: 4u64 }.abi_encode())
			.build_and_unwrap_result();

		// Call calldataload(offset=4) → returns the argument "4"
		let decoded = SystemFixture::calldataloadCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(U256::from(4u32), U256::from_big_endian(decoded.as_slice()));
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn calldatasize_works(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("System", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(SystemFixture::constructorCall { panic: false }.abi_encode())
			.build_and_unwrap_contract();

		// calldata = selector + encoded argument
		let result = builder::bare_call(addr)
			.data(SystemFixture::calldatasizeCall {}.abi_encode())
			.build_and_unwrap_result();

		// ABI encodes: 4 (selector) + 0 (no args) = 4
		let decoded = SystemFixture::calldatasizeCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(4u64, decoded);
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn calldatacopy_works(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("System", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(SystemFixture::constructorCall { panic: false }.abi_encode())
			.build_and_unwrap_contract();

		let call_data = SystemFixture::calldatacopyCall {
			destOffset: 0u64, // unused
			offset: 4u64,     // skip selector
			size: 64u64,      // copy destOffset + offset
		}
		.abi_encode();

		let result = builder::bare_call(addr).data(call_data.clone()).build_and_unwrap_result();

		let returned_data =
			SystemFixture::calldatacopyCall::abi_decode_returns(&result.data).unwrap();

		let returned_data = returned_data.as_ref();
		assert_eq!(returned_data.len(), 64);

		// The expected data is the slice of the original calldata that was copied.
		let expected_data = &call_data.as_slice()[4..(4 + 64) as usize];
		assert_eq!(expected_data, returned_data);
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn codesize_works(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("System", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.constructor_data(SystemFixture::constructorCall { panic: false }.abi_encode())
			.build_and_unwrap_contract();

		let result = builder::bare_call(addr)
			.data(SystemFixture::codesizeCall {}.abi_encode())
			.build_and_unwrap_result();

		// Now fetch the actual *runtime* code size from storage
		let code = Contracts::code(&addr);

		let decoded = SystemFixture::codesizeCall::abi_decode_returns(&result.data).unwrap();
		let expected_size = code.len() as u64;

		assert_eq!(expected_size, decoded);
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn gas_works(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("System", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.constructor_data(SystemFixture::constructorCall { panic: false }.abi_encode())
			.build_and_unwrap_contract();

		// enable txhold collection which we expect to be on when using the evm backend
		let limits = TransactionLimits::WeightAndDeposit {
			weight_limit: WEIGHT_LIMIT,
			deposit_limit: deposit_limit::<Test>(),
		};
		let hold_initial =
			TransactionMeter::<Test>::new(limits.clone()).unwrap().eth_gas_left().unwrap();

		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(hold_initial));
		let mut exec_config = ExecConfig::new_substrate_tx();
		exec_config.collect_deposit_from_hold = Some((0u32.into(), Default::default()));

		let result = builder::bare_call(addr)
			.data(SystemFixture::gasCall {}.abi_encode())
			.exec_config(exec_config)
			.transaction_limits(limits)
			.build_and_unwrap_result();

		let gas_left: u64 = SystemFixture::gasCall::abi_decode_returns(&result.data)
			.unwrap()
			.try_into()
			.unwrap();

		assert!(gas_left > 0);
		assert!((gas_left as u128) < hold_initial);
	});
}

#[test_case(FixtureType::Solc,   FixtureType::Solc;   "solc->solc")]
#[test_case(FixtureType::Solc,   FixtureType::Resolc; "solc->resolc")]
#[test_case(FixtureType::Resolc, FixtureType::Solc;   "resolc->solc")]
#[test_case(FixtureType::Resolc, FixtureType::Resolc; "resolc->resolc")]
fn returndatasize_works(caller_type: FixtureType, callee_type: FixtureType) {
	let (code, _) = compile_module_with_type("System", caller_type).unwrap();
	let (callee_code, _) = compile_module_with_type("Callee", callee_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);

		// Instantiate the callee contract, which can echo a value.
		let Contract { addr: callee_addr, .. } =
			builder::bare_instantiate(Code::Upload(callee_code)).build_and_unwrap_contract();

		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(SystemFixture::constructorCall { panic: false }.abi_encode())
			.build_and_unwrap_contract();

		let magic_number = 42u64;
		let result = builder::bare_call(addr)
			.data(
				SystemFixture::returndatasizeCall {
					_callee: callee_addr.0.into(),
					_data: Callee::echoCall { _data: magic_number }.abi_encode().into(),
					_gas: u64::MAX,
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		let decoded = SystemFixture::returndatasizeCall::abi_decode_returns(&result.data).unwrap();
		assert_eq!(decoded, 32);
	});
}

#[test_case(FixtureType::Solc,   FixtureType::Solc;   "solc->solc")]
#[test_case(FixtureType::Solc,   FixtureType::Resolc; "solc->resolc")]
#[test_case(FixtureType::Resolc, FixtureType::Solc;   "resolc->solc")]
#[test_case(FixtureType::Resolc, FixtureType::Resolc; "resolc->resolc")]
fn returndatacopy_works(caller_type: FixtureType, callee_type: FixtureType) {
	let (code, _) = compile_module_with_type("System", caller_type).unwrap();
	let (callee_code, _) = compile_module_with_type("Callee", callee_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		// Instantiate the callee contract, which can echo a value.
		let Contract { addr: callee_addr, .. } =
			builder::bare_instantiate(Code::Upload(callee_code)).build_and_unwrap_contract();

		let Contract { addr, .. } = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(SystemFixture::constructorCall { panic: false }.abi_encode())
			.build_and_unwrap_contract();

		let magic_number = U256::from(42);
		let result = builder::bare_call(addr)
			.data(
				SystemFixture::returndatacopyCall {
					_callee: callee_addr.0.into(),
					_data: Callee::echoCall { _data: 42u64 }.abi_encode().into(),
					_gas: u64::MAX,
					destOffset: 0u64,
					offset: 0u64,
					size: 32u64,
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();

		let decoded = SystemFixture::returndatacopyCall::abi_decode_returns(&result.data).unwrap();
		let decoded_value = U256::from_big_endian(decoded.as_ref());
		assert_eq!(magic_number, decoded_value)
	});
}

#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn constructor_with_argument_works(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("System", fixture_type).unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let result = builder::bare_instantiate(Code::Upload(code))
			.constructor_data(SystemFixture::constructorCall { panic: true }.abi_encode())
			.build()
			.result
			.unwrap()
			.result;
		assert!(result.did_revert());

		let expected_message = "Reverted because revert=true was set as constructor argument";
		assert_eq!(result.data, Revert::from(expected_message).abi_encode());
	});
}

/// Direct: a root-origin call into a contract that invokes `originIsRoot` returns `true`,
/// and a signed-origin call returns `false`.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn origin_is_root_direct(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("OriginIsRoot", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(code)).build_and_unwrap_contract();

		let call_data = OriginIsRootFixture::originIsRootCall {}.abi_encode();

		let root_result = builder::bare_call(addr)
			.origin(RuntimeOrigin::root())
			.data(call_data.clone())
			.build_and_unwrap_result();
		assert!(
			OriginIsRootFixture::originIsRootCall::abi_decode_returns(&root_result.data).unwrap(),
		);

		let signed_result = builder::bare_call(addr).data(call_data).build_and_unwrap_result();
		assert!(
			!OriginIsRootFixture::originIsRootCall::abi_decode_returns(&signed_result.data)
				.unwrap(),
		);
	});
}

/// Through a regular contract call: `originIsRoot` reports the origin of the whole call stack,
/// so a root dispatch into a contract that then calls another contract still observes `true`.
/// This is the key behavioural difference from `callerIsRoot`.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn origin_is_root_through_regular_call(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("OriginIsRoot", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr: caller, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some([1u8; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: callee, .. } = builder::bare_instantiate(Code::Upload(code))
			.salt(Some([2u8; 32]))
			.build_and_unwrap_contract();

		let call_data =
			OriginIsRootFixture::callOriginIsRootCall { target: callee.0.into() }.abi_encode();

		let root_result = builder::bare_call(caller)
			.origin(RuntimeOrigin::root())
			.data(call_data.clone())
			.build_and_unwrap_result();
		assert!(
			OriginIsRootFixture::callOriginIsRootCall::abi_decode_returns(&root_result.data)
				.unwrap(),
		);

		let signed_result = builder::bare_call(caller).data(call_data).build_and_unwrap_result();
		assert!(
			!OriginIsRootFixture::callOriginIsRootCall::abi_decode_returns(&signed_result.data)
				.unwrap(),
		);
	});
}

/// Through a delegate call: mirrors the upgradeable-proxy pattern (root → proxy →
/// delegatecall → implementation). `originIsRoot` must propagate root authority across the
/// delegate frame.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn origin_is_root_through_delegate_call(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("OriginIsRoot", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr: proxy, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some([1u8; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: implementation, .. } = builder::bare_instantiate(Code::Upload(code))
			.salt(Some([2u8; 32]))
			.build_and_unwrap_contract();

		let call_data =
			OriginIsRootFixture::delegateOriginIsRootCall { _impl: implementation.0.into() }
				.abi_encode();

		let root_result = builder::bare_call(proxy)
			.origin(RuntimeOrigin::root())
			.data(call_data.clone())
			.build_and_unwrap_result();
		assert!(
			OriginIsRootFixture::delegateOriginIsRootCall::abi_decode_returns(&root_result.data)
				.unwrap(),
		);

		let signed_result = builder::bare_call(proxy).data(call_data).build_and_unwrap_result();
		assert!(
			!OriginIsRootFixture::delegateOriginIsRootCall::abi_decode_returns(&signed_result.data)
				.unwrap(),
		);
	});
}

/// Regression coverage: `callerIsRoot` keeps its strict semantics. The direct caller of the
/// contract calling the precompile must be the root origin; an intermediate contract call
/// from a root-originated dispatch is not enough.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn caller_is_root_does_not_cross_regular_call(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("OriginIsRoot", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr: caller, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some([1u8; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: callee, .. } = builder::bare_instantiate(Code::Upload(code))
			.salt(Some([2u8; 32]))
			.build_and_unwrap_contract();

		// Direct root call -> the precompile sees Root as its immediate caller.
		let direct = builder::bare_call(callee)
			.origin(RuntimeOrigin::root())
			.data(OriginIsRootFixture::callerIsRootCall {}.abi_encode())
			.build_and_unwrap_result();
		assert!(OriginIsRootFixture::callerIsRootCall::abi_decode_returns(&direct.data).unwrap());

		// Root dispatch through one regular contract call -> caller is the intermediate
		// contract, not Root.
		let indirect = builder::bare_call(caller)
			.origin(RuntimeOrigin::root())
			.data(
				OriginIsRootFixture::callCallerIsRootCall { target: callee.0.into() }.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(
			!OriginIsRootFixture::callCallerIsRootCall::abi_decode_returns(&indirect.data).unwrap(),
		);
	});
}

/// Through a delegate call: root -> proxy -> delegatecall -> implementation. The caller of the
/// delegated code is the caller of the proxy, which is Root, so `callerIsRoot` holds.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn caller_is_root_through_delegate_call(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("OriginIsRoot", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr: proxy, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some([1u8; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: implementation, .. } = builder::bare_instantiate(Code::Upload(code))
			.salt(Some([2u8; 32]))
			.build_and_unwrap_contract();

		let call_data =
			OriginIsRootFixture::delegateCallerIsRootCall { _impl: implementation.0.into() }
				.abi_encode();

		let root_result = builder::bare_call(proxy)
			.origin(RuntimeOrigin::root())
			.data(call_data.clone())
			.build_and_unwrap_result();
		assert!(
			OriginIsRootFixture::delegateCallerIsRootCall::abi_decode_returns(&root_result.data)
				.unwrap(),
		);

		let signed_result = builder::bare_call(proxy).data(call_data).build_and_unwrap_result();
		assert!(
			!OriginIsRootFixture::delegateCallerIsRootCall::abi_decode_returns(&signed_result.data)
				.unwrap(),
		);
	});
}

/// Through a delegate call followed by a regular call: root -> contract -> delegatecall ->
/// regular call -> target. The caller of `target` is the contract, so `callerIsRoot` is false,
/// even though root called the contract.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn caller_is_root_does_not_cross_regular_call_after_delegate_call(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("OriginIsRoot", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr: caller, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some([1u8; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: lib, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some([2u8; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: target, .. } = builder::bare_instantiate(Code::Upload(code))
			.salt(Some([3u8; 32]))
			.build_and_unwrap_contract();

		let result = builder::bare_call(caller)
			.origin(RuntimeOrigin::root())
			.data(
				OriginIsRootFixture::forwardDelegateCall {
					_impl: lib.0.into(),
					data: OriginIsRootFixture::callCallerIsRootCall { target: target.0.into() }
						.abi_encode()
						.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(
			!OriginIsRootFixture::forwardDelegateCall::abi_decode_returns(&result.data).unwrap()
		);
	});
}

/// Through a regular call followed by a delegate call: root -> contract -> regular call -> proxy
/// -> delegatecall -> implementation. The caller of the delegated code is the caller of the proxy,
/// which is the contract, so `callerIsRoot` is false, even though root called the contract.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn caller_is_root_does_not_cross_regular_call_before_delegate_call(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("OriginIsRoot", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr: caller, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some([1u8; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: proxy, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some([2u8; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: implementation, .. } = builder::bare_instantiate(Code::Upload(code))
			.salt(Some([3u8; 32]))
			.build_and_unwrap_contract();

		let result = builder::bare_call(caller)
			.origin(RuntimeOrigin::root())
			.data(
				OriginIsRootFixture::forwardCall {
					target: proxy.0.into(),
					data: OriginIsRootFixture::delegateCallerIsRootCall {
						_impl: implementation.0.into(),
					}
					.abi_encode()
					.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(!OriginIsRootFixture::forwardCall::abi_decode_returns(&result.data).unwrap());
	});
}

/// Through two chained delegate calls: root -> proxy -> delegatecall -> implementation ->
/// delegatecall -> library. Each delegate frame keeps the caller of the contract it runs as, so
/// `callerIsRoot` holds in the library. A contract the library calls with a regular call sees
/// the proxy as its caller, so `callerIsRoot` is false there.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn caller_is_root_through_chained_delegate_calls(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("OriginIsRoot", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr: proxy, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some([1u8; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: implementation, .. } =
			builder::bare_instantiate(Code::Upload(code.clone()))
				.salt(Some([2u8; 32]))
				.build_and_unwrap_contract();
		let Contract { addr: library, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some([3u8; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: target, .. } = builder::bare_instantiate(Code::Upload(code))
			.salt(Some([4u8; 32]))
			.build_and_unwrap_contract();

		// proxy -> delegatecall -> implementation -> delegatecall -> library.callerIsRoot()
		let chained = OriginIsRootFixture::forwardDelegateCall {
			_impl: implementation.0.into(),
			data: OriginIsRootFixture::delegateCallerIsRootCall { _impl: library.0.into() }
				.abi_encode()
				.into(),
		}
		.abi_encode();

		let root_result = builder::bare_call(proxy)
			.origin(RuntimeOrigin::root())
			.data(chained.clone())
			.build_and_unwrap_result();
		assert!(
			OriginIsRootFixture::forwardDelegateCall::abi_decode_returns(&root_result.data)
				.unwrap(),
		);

		let signed_result = builder::bare_call(proxy).data(chained).build_and_unwrap_result();
		assert!(
			!OriginIsRootFixture::forwardDelegateCall::abi_decode_returns(&signed_result.data)
				.unwrap(),
		);

		// proxy -> delegatecall -> implementation -> delegatecall -> library -> regular call ->
		// target.callerIsRoot()
		let chained_then_call = OriginIsRootFixture::forwardDelegateCall {
			_impl: implementation.0.into(),
			data: OriginIsRootFixture::forwardDelegateCall {
				_impl: library.0.into(),
				data: OriginIsRootFixture::callCallerIsRootCall { target: target.0.into() }
					.abi_encode()
					.into(),
			}
			.abi_encode()
			.into(),
		}
		.abi_encode();

		let result = builder::bare_call(proxy)
			.origin(RuntimeOrigin::root())
			.data(chained_then_call)
			.build_and_unwrap_result();
		assert!(
			!OriginIsRootFixture::forwardDelegateCall::abi_decode_returns(&result.data).unwrap()
		);
	});
}

/// Through a delegate call: origin -> proxy -> delegatecall -> implementation. The caller of the
/// delegated code is the caller of the proxy, which is the origin, so `callerIsOrigin` holds.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn caller_is_origin_through_delegate_call(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("OriginIsRoot", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr: proxy, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some([1u8; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: implementation, .. } = builder::bare_instantiate(Code::Upload(code))
			.salt(Some([2u8; 32]))
			.build_and_unwrap_contract();

		let result = builder::bare_call(proxy)
			.data(
				OriginIsRootFixture::delegateCallerIsOriginCall { _impl: implementation.0.into() }
					.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(
			OriginIsRootFixture::delegateCallerIsOriginCall::abi_decode_returns(&result.data)
				.unwrap(),
		);
	});
}

/// Through a delegate call followed by a regular call: origin -> contract -> delegatecall ->
/// regular call -> target. The caller of `target` is the contract, so `callerIsOrigin` is false,
/// even though the origin called the contract.
#[test_case(FixtureType::Solc)]
#[test_case(FixtureType::Resolc)]
fn caller_is_origin_does_not_cross_regular_call_after_delegate_call(fixture_type: FixtureType) {
	let (code, _) = compile_module_with_type("OriginIsRoot", fixture_type).unwrap();

	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 100_000_000_000);
		let Contract { addr: caller, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some([1u8; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: lib, .. } = builder::bare_instantiate(Code::Upload(code.clone()))
			.salt(Some([2u8; 32]))
			.build_and_unwrap_contract();
		let Contract { addr: target, .. } = builder::bare_instantiate(Code::Upload(code))
			.salt(Some([3u8; 32]))
			.build_and_unwrap_contract();

		let result = builder::bare_call(caller)
			.data(
				OriginIsRootFixture::forwardDelegateCall {
					_impl: lib.0.into(),
					data: OriginIsRootFixture::callCallerIsOriginCall { target: target.0.into() }
						.abi_encode()
						.into(),
				}
				.abi_encode(),
			)
			.build_and_unwrap_result();
		assert!(
			!OriginIsRootFixture::forwardDelegateCall::abi_decode_returns(&result.data).unwrap()
		);
	});
}
