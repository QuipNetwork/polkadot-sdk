// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::{
	Config,
	precompiles::{BuiltinAddressMatcher, Error, Ext, PrimitivePrecompile},
	vm::RuntimeCosts,
};
use alloc::{vec, vec::Vec};
use core::{marker::PhantomData, num::NonZero};
use num_bigint::BigUint;
use num_integer::Integer;
use num_traits::{One, ToPrimitive, Zero};
use sp_runtime::{DispatchError, SaturatedConversion};

/// The Modexp precompile.
///
/// ModExp expects the following as inputs:
/// 1) 32 bytes expressing the length of base
/// 2) 32 bytes expressing the length of exponent
/// 3) 32 bytes expressing the length of modulus
/// 4) base, size as described above
/// 5) exponent, size as described above
/// 6) modulus, size as described above
///
/// See <https://eips.ethereum.org/EIPS/eip-198>.
///
/// # Weight
///
/// Each length is bound to 1024 bytes; a longer one is rejected before anything is charged. The
/// call is then charged [`RuntimeCosts::Modexp`] before any arithmetic runs. Its inputs are the
/// bit length of the exponent value, the declared modulus length and the parity of the modulus,
/// all derived from the input bytes. The charge counts the odd-modulus exponent and the modulus
/// length in `num_bigint` digits of the build target, each `NUM_BIGINT_DIGIT_BITS` bits wide,
/// because the arithmetic works on whole digits. The weight covers every base length.
pub struct Modexp<T>(PhantomData<T>);

impl<T: Config> PrimitivePrecompile for Modexp<T> {
	type T = T;
	const MATCHER: BuiltinAddressMatcher = BuiltinAddressMatcher::Fixed(NonZero::new(0x5).unwrap());
	const HAS_CONTRACT_INFO: bool = false;

	fn call(
		_address: &[u8; 20],
		input: Vec<u8>,
		env: &mut impl Ext<T = Self::T>,
	) -> Result<Vec<u8>, Error> {
		let mut input_offset = 0;

		// Yellowpaper: whenever the input is too short, the missing bytes are
		// considered to be zero.
		let mut base_len_buf = [0u8; 32];
		read_input(&input, &mut base_len_buf, &mut input_offset);
		let mut exp_len_buf = [0u8; 32];
		read_input(&input, &mut exp_len_buf, &mut input_offset);
		let mut mod_len_buf = [0u8; 32];
		read_input(&input, &mut mod_len_buf, &mut input_offset);

		// reasonable assumption: this must fit within the Ethereum EVM's max stack size
		let max_size_big = BigUint::from(1024u32);

		let base_len_big = BigUint::from_bytes_be(&base_len_buf);
		if base_len_big > max_size_big {
			Err(DispatchError::from("unreasonably large base length"))?;
		}

		let exp_len_big = BigUint::from_bytes_be(&exp_len_buf);
		if exp_len_big > max_size_big {
			Err(DispatchError::from("unreasonably exponent length"))?;
		}

		let mod_len_big = BigUint::from_bytes_be(&mod_len_buf);
		if mod_len_big > max_size_big {
			Err(DispatchError::from("unreasonably large modulus length"))?;
		}

		// bounds check handled above
		let base_len = base_len_big.to_usize().expect("base_len out of bounds");
		let exp_len = exp_len_big.to_usize().expect("exp_len out of bounds");
		let mod_len = mod_len_big.to_usize().expect("mod_len out of bounds");

		// read the numbers themselves.
		let mut base_buf = vec![0u8; base_len];
		read_input(&input, &mut base_buf, &mut input_offset);
		let base = BigUint::from_bytes_be(&base_buf);

		let mut exp_buf = vec![0u8; exp_len];
		read_input(&input, &mut exp_buf, &mut input_offset);
		let exponent = BigUint::from_bytes_be(&exp_buf);

		let mut mod_buf = vec![0u8; mod_len];
		read_input(&input, &mut mod_buf, &mut input_offset);
		let modulus = BigUint::from_bytes_be(&mod_buf);

		// `BigUint::is_even` is true for zero, but an empty modulus never reaches `modpow`.
		env.frame_meter_mut().charge_weight_token(RuntimeCosts::Modexp {
			exp_bits: exponent.bits().saturated_into(),
			mod_len: mod_len.saturated_into(),
			mod_is_even: mod_len != 0 && modulus.is_even(),
		})?;

		// if mod_len is 0 output must be empty
		if mod_len == 0 {
			return Ok(Vec::new());
		}

		let r = if modulus.is_zero() || modulus.is_one() {
			BigUint::zero()
		} else {
			base.modpow(&exponent, &modulus)
		};

		// write output to given memory, left padded and same length as the modulus.
		let bytes = r.to_bytes_be();

		// `r < modulus`, so it always fits in `mod_len` bytes.
		if bytes.len() == mod_len {
			Ok(bytes.to_vec())
		} else if bytes.len() < mod_len {
			let mut ret = Vec::with_capacity(mod_len);
			ret.extend(core::iter::repeat(0).take(mod_len - bytes.len()));
			ret.extend_from_slice(&bytes[..]);
			Ok(ret)
		} else {
			return Err(DispatchError::from("failed").into());
		}
	}
}

/// Copy bytes from input to target.
fn read_input(source: &[u8], target: &mut [u8], source_offset: &mut usize) {
	// We move the offset by the len of the target, regardless of what we
	// actually copy.
	let offset = *source_offset;
	*source_offset += target.len();

	// Out of bounds, nothing to copy.
	if source.len() <= offset {
		return;
	}

	// Find len to copy up to target len, but not out of bounds.
	let len = core::cmp::min(target.len(), source.len() - offset);
	target[..len].copy_from_slice(&source[offset..][..len]);
}

#[cfg(test)]
mod charge_tests;

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		precompiles::tests::{run_primitive, run_test_vectors},
		tests::Test,
	};
	use alloy_core::hex;

	#[test]
	fn process_consensus_tests() {
		run_test_vectors::<Modexp<Test>>(include_str!("./testdata/5-modexp_eip2565.json"));
	}

	#[test]
	fn test_empty_input() {
		let input = Vec::new();
		let result = run_primitive::<Modexp<Test>>(input).unwrap();
		assert_eq!(result, Vec::<u8>::new());
	}

	#[test]
	fn test_insufficient_input() {
		let input = hex::decode(
			"0000000000000000000000000000000000000000000000000000000000000001\
			0000000000000000000000000000000000000000000000000000000000000001\
			0000000000000000000000000000000000000000000000000000000000000001",
		)
		.expect("Decode failed");

		let result = run_primitive::<Modexp<Test>>(input).unwrap();
		assert_eq!(result, vec![0x00]);
	}

	#[test]
	fn test_excessive_input() {
		let input = hex::decode(
			"1000000000000000000000000000000000000000000000000000000000000001\
			0000000000000000000000000000000000000000000000000000000000000001\
			0000000000000000000000000000000000000000000000000000000000000001",
		)
		.expect("Decode failed");

		let result = run_primitive::<Modexp<Test>>(input).unwrap_err();
		if let Error::Error(crate::ExecError { error: DispatchError::Other(reason), .. }) = result {
			assert_eq!(reason, "unreasonably large base length");
		} else {
			panic!("Unexpected error");
		}
	}

	#[test]
	fn test_simple_inputs() {
		let input = hex::decode(
			"0000000000000000000000000000000000000000000000000000000000000001\
			0000000000000000000000000000000000000000000000000000000000000001\
			0000000000000000000000000000000000000000000000000000000000000001\
			03\
			05\
			07",
		)
		.expect("Decode failed");

		// 3 ^ 5 % 7 == 5

		let precompile_result = run_primitive::<Modexp<Test>>(input).unwrap();
		assert_eq!(precompile_result.len(), 1); // should be same length as mod
		let result = BigUint::from_bytes_be(&precompile_result[..]);
		let expected = BigUint::parse_bytes(b"5", 10).unwrap();
		assert_eq!(result, expected);
	}

	#[test]
	fn test_large_inputs() {
		let input = hex::decode(
			"0000000000000000000000000000000000000000000000000000000000000020\
			0000000000000000000000000000000000000000000000000000000000000020\
			0000000000000000000000000000000000000000000000000000000000000020\
			000000000000000000000000000000000000000000000000000000000000EA5F\
			0000000000000000000000000000000000000000000000000000000000000015\
			0000000000000000000000000000000000000000000000000000000000003874",
		)
		.expect("Decode failed");

		// 59999 ^ 21 % 14452 = 10055

		let precompile_result = run_primitive::<Modexp<Test>>(input).unwrap();
		assert_eq!(precompile_result.len(), 32); // should be same length as mod
		let result = BigUint::from_bytes_be(&precompile_result[..]);
		let expected = BigUint::parse_bytes(b"10055", 10).unwrap();
		assert_eq!(result, expected);
	}

	#[test]
	fn test_large_computation() {
		let input = hex::decode(
			"0000000000000000000000000000000000000000000000000000000000000001\
			0000000000000000000000000000000000000000000000000000000000000020\
			0000000000000000000000000000000000000000000000000000000000000020\
			03\
			fffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2e\
			fffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2f",
		)
		.expect("Decode failed");

		let precompile_result = run_primitive::<Modexp<Test>>(input).unwrap();
		assert_eq!(precompile_result.len(), 32); // should be same length as mod
		let result = BigUint::from_bytes_be(&precompile_result[..]);
		let expected = BigUint::parse_bytes(b"1", 10).unwrap();
		assert_eq!(result, expected);
	}

	/// Tests that a zero exponent longer than 32 bytes is evaluated.
	///
	/// The input has a 1-byte base, an exponent of 33 zero bytes and a 1-byte modulus. The call
	/// must succeed and return one byte.
	#[test]
	fn test_zero_exp_with_33_length() {
		let input = vec![
			0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
		];

		let precompile_result = run_primitive::<Modexp<Test>>(input).unwrap();
		assert_eq!(precompile_result.len(), 1, "the output has the modulus length");
		let result = BigUint::from_bytes_be(&precompile_result[..]);
		let expected = BigUint::parse_bytes(b"0", 10).unwrap();
		assert_eq!(result, expected);
	}

	/// Tests that a long exponent is charged by the bit length of its value.
	///
	/// The 38-byte exponent has 19 leading zero bytes and its first non-zero byte is `0x10`, so its
	/// value has 149 bits. The 96-byte modulus is even.
	#[test]
	fn test_long_exp_is_charged_from_exponent_bits() {
		use crate::{call_builder::CallSetup, metering::Token, tests::ExtBuilder};

		let input = vec![
			0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 38, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 0, 0, 0, 96, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			16, 0, 0, 0, 255, 255, 255, 2, 0, 0, 179, 0, 0, 2, 0, 0, 122, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 0, 0, 0, 255, 251, 0, 0, 0, 0, 4, 38, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 96, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 0, 0, 16, 0, 0, 0, 255, 255, 255, 2, 0, 0, 179, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
			0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255,
			255, 255, 255, 249,
		];

		ExtBuilder::default().build().execute_with(|| {
			let mut call_setup = CallSetup::<Test>::default();
			let (mut ext, _) = call_setup.ext();

			let before = ext.frame_meter().weight_consumed();
			<Modexp<Test>>::call(&<Modexp<Test>>::MATCHER.base_address(), input, &mut ext).unwrap();
			let after = ext.frame_meter().weight_consumed();

			let cost = RuntimeCosts::Modexp { exp_bits: 149, mod_len: 96, mod_is_even: true };
			assert_eq!(after - before, Token::<Test>::weight(&cost));
		})
	}

	#[test]
	fn test_zero_modulus_is_charged() {
		use crate::{call_builder::CallSetup, metering::Token, tests::ExtBuilder};

		for (base_len, exp_len, exp_byte, exp_bits) in [
			(0u16, 0u16, 0xff, 0),
			(0, 32, 0xff, 256),
			(32, 32, 0xff, 256),
			(1024, 1024, 0xff, 8192),
			(1024, 33, 0x00, 0),
		] {
			let mut input = vec![0u8; 96];
			input[30..32].copy_from_slice(&base_len.to_be_bytes());
			input[62..64].copy_from_slice(&exp_len.to_be_bytes());
			input.extend(vec![0xff; base_len as usize]);
			input.extend(vec![exp_byte; exp_len as usize]);

			ExtBuilder::default().build().execute_with(|| {
				let mut call_setup = CallSetup::<Test>::default();
				let (mut ext, _) = call_setup.ext();

				let before = ext.frame_meter().weight_consumed();
				let output =
					<Modexp<Test>>::call(&<Modexp<Test>>::MATCHER.base_address(), input, &mut ext)
						.unwrap();
				let after = ext.frame_meter().weight_consumed();

				let cost = RuntimeCosts::Modexp { exp_bits, mod_len: 0, mod_is_even: false };
				assert!(output.is_empty());
				assert!(!(after - before).is_zero(), "base_len={base_len} exp_len={exp_len}");
				assert_eq!(
					after - before,
					Token::<Test>::weight(&cost),
					"base_len={base_len} exp_len={exp_len}",
				);
			})
		}
	}
}
