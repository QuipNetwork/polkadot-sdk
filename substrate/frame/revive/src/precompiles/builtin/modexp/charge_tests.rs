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

//! Tests for the inputs and the weight of the modexp charge.

use super::*;
use crate::{
	call_builder::CallSetup,
	metering::Token,
	tests::{ExtBuilder, Test},
	vm::NUM_BIGINT_DIGIT_BITS,
	weights::WeightInfo,
};
use frame_support::weights::Weight;

/// Bytes in one `num_bigint` digit of the build target.
const DIGIT_BYTES: u32 = NUM_BIGINT_DIGIT_BITS / 8;

/// Returns the modexp benchmarks of the test runtime: modulus length in bytes, odd and even.
fn anchors() -> [(u32, fn(u32) -> Weight, fn(u32) -> Weight); 5] {
	type W = <Test as Config>::WeightInfo;
	[
		(32, W::modexp_odd_32, W::modexp_even_32),
		(128, W::modexp_odd_128, W::modexp_even_128),
		(256, W::modexp_odd_256, W::modexp_even_256),
		(512, W::modexp_odd_512, W::modexp_even_512),
		(1024, W::modexp_odd_1024, W::modexp_even_1024),
	]
}

/// Returns the precompile input for `base`, `exponent` and `modulus`.
fn input(base: &[u8], exponent: &[u8], modulus: &[u8]) -> Vec<u8> {
	[base.len(), exponent.len(), modulus.len()]
		.into_iter()
		.flat_map(|len| sp_core::U256::from(len).to_big_endian())
		.chain(base.iter().chain(exponent).chain(modulus).copied())
		.collect()
}

/// Returns a modulus of `len` bytes of `0xff`, with the last byte `0xfe` when `even`.
fn modulus(len: usize, even: bool) -> Vec<u8> {
	let mut modulus = vec![0xff; len];
	if let Some(last) = modulus.last_mut().filter(|_| even) {
		*last = 0xfe;
	}
	modulus
}

/// Returns the weight charged by calling the precompile with `input`.
fn charged(input: Vec<u8>) -> Weight {
	ExtBuilder::default().build().execute_with(|| {
		let mut call_setup = CallSetup::<Test>::default();
		let (mut ext, _) = call_setup.ext();

		let before = ext.frame_meter().weight_consumed();
		<Modexp<Test>>::call(&<Modexp<Test>>::MATCHER.base_address(), input, &mut ext).unwrap();
		ext.frame_meter().weight_consumed() - before
	})
}

/// Returns the weight of [`RuntimeCosts::Modexp`] with these inputs.
fn weight(exp_bits: u32, mod_len: u32, mod_is_even: bool) -> Weight {
	Token::<Test>::weight(&RuntimeCosts::Modexp { exp_bits, mod_len, mod_is_even })
}

#[test]
fn exponent_bits_are_the_bit_length_of_the_value() {
	let even = modulus(64, true);

	let mut exponent = [0u8; 32];
	exponent[31] = 0x01;
	assert_eq!(charged(input(&[2], &exponent, &even)), weight(1, 64, true));
	assert_ne!(weight(1, 64, true), weight(256, 64, true));

	exponent[30] = 0x01;
	assert_eq!(charged(input(&[2], &exponent, &even)), weight(9, 64, true));

	assert_eq!(charged(input(&[2], &[0xff; 32], &even)), weight(256, 64, true));
}

#[test]
fn zero_exponent_is_charged_as_one_bit_or_digit() {
	let even = modulus(64, true);
	assert_eq!(weight(0, 64, true), weight(1, 64, true));
	assert_eq!(charged(input(&[2], &[0; 32], &even)), weight(1, 64, true));
	assert_eq!(charged(input(&[2], &[], &even)), weight(1, 64, true));

	let odd = modulus(64, false);
	let one_digit = weight(NUM_BIGINT_DIGIT_BITS, 64, false);
	assert_eq!(weight(0, 64, false), one_digit);
	assert_eq!(charged(input(&[2], &[0; 32], &odd)), one_digit);
	assert_eq!(charged(input(&[2], &[], &odd)), one_digit);
}

#[test]
fn odd_exponent_is_charged_per_digit() {
	let (_, odd_32, _) = anchors()[0];
	for e in [0, 1, 30] {
		let first_bit = e * NUM_BIGINT_DIGIT_BITS + 1;
		let last_bit = (e + 1) * NUM_BIGINT_DIGIT_BITS;
		assert_eq!(weight(first_bit, 32, false), odd_32(e), "e={e}");
		assert_eq!(weight(last_bit, 32, false), odd_32(e), "e={e}");
		assert_eq!(weight(last_bit + 1, 32, false), odd_32(e + 1), "e={e}");
	}
	for mod_len in [32, 100, 1024] {
		for e in [0, 1, 30] {
			let first_bit = e * NUM_BIGINT_DIGIT_BITS + 1;
			let first = weight(first_bit, mod_len, false);
			for exp_bits in first_bit..first_bit + NUM_BIGINT_DIGIT_BITS {
				assert_eq!(weight(exp_bits, mod_len, false), first, "exp_bits={exp_bits}");
			}
		}
	}
}

#[test]
fn modulus_lengths_inside_one_digit_charge_the_same() {
	for mod_is_even in [false, true] {
		let exp_bits = top_exp_bits(mod_is_even);
		for digit in 0..4096 / DIGIT_BYTES {
			let digit_start = digit * DIGIT_BYTES;
			let whole = weight(exp_bits, digit_start + DIGIT_BYTES, mod_is_even);
			for mod_len in digit_start + 1..digit_start + DIGIT_BYTES {
				assert_eq!(
					weight(exp_bits, mod_len, mod_is_even),
					whole,
					"mod_len={mod_len} even={mod_is_even}",
				);
			}
		}
	}
}

#[test]
fn modulus_above_1024_bytes_scales_the_1024_byte_benchmark_quadratically() {
	let (_, odd_1024, even_1024) = anchors()[4];
	for (mod_len, factor) in [(1025, 2u64), (2048, 2), (2049, 3), (4096, 4)] {
		for e in [0, 31] {
			let exp_bits = (e + 1) * NUM_BIGINT_DIGIT_BITS;
			assert_eq!(
				weight(exp_bits, mod_len, false),
				odd_1024(e).saturating_mul(factor * factor),
				"mod_len={mod_len} e={e}",
			);
		}
		for e in [0, 1023] {
			assert_eq!(
				weight(e + 1, mod_len, true),
				even_1024(e).saturating_mul(factor * factor),
				"mod_len={mod_len} e={e}",
			);
		}
	}
}

#[test]
fn base_length_does_not_change_the_charge() {
	for even in [false, true] {
		let modulus = modulus(64, even);
		assert_eq!(
			charged(input(&[2], &[0xff; 4], &modulus)),
			charged(input(&[0xff; 1024], &[0xff; 4], &modulus)),
		);
	}
}

#[test]
fn empty_modulus_is_charged_as_odd() {
	let charged = charged(input(&[0xff; 32], &[0xff; 4], &[]));
	assert_eq!(charged, weight(32, 0, false));
	assert_eq!(charged, <Test as Config>::WeightInfo::modexp_odd_32(0));
	assert!(!charged.is_zero());
}

#[test]
fn parity_comes_from_the_modulus_value() {
	assert_eq!(charged(input(&[2], &[3], &modulus(64, true))), weight(2, 64, true));
	assert_eq!(charged(input(&[2], &[3], &modulus(64, false))), weight(2, 64, false));
	assert_ne!(weight(2, 64, true), weight(2, 64, false));
}

#[test]
fn zero_modulus_value_is_charged_as_even() {
	assert_eq!(charged(input(&[2], &[3], &[0; 64])), weight(2, 64, true));
}

/// Returns the exponent bits at the top of the benchmarked range: 32 digits for an odd modulus,
/// 1024 bits for an even one.
///
/// The benchmark intercepts of neighbouring moduli are close and a benchmark run can order them
/// either way, so the tests below assert the ordering across moduli, and the equality at the
/// benchmarked lengths that depends on it, only where the per-digit or per-bit term dominates.
fn top_exp_bits(mod_is_even: bool) -> u32 {
	if mod_is_even { 1024 } else { 32 * NUM_BIGINT_DIGIT_BITS }
}

#[test]
fn weight_is_the_benchmark_at_each_anchor() {
	for (mod_len, odd, even) in anchors() {
		assert_eq!(weight(top_exp_bits(false), mod_len, false), odd(31), "mod_len={mod_len}");
		assert_eq!(weight(top_exp_bits(true), mod_len, true), even(1023), "mod_len={mod_len}");
	}
}

#[test]
fn modulus_up_to_32_bytes_pays_the_32_byte_benchmark() {
	let (_, odd, even) = anchors()[0];
	for mod_len in 0..=32 {
		assert_eq!(weight(2 * NUM_BIGINT_DIGIT_BITS, mod_len, false), odd(1), "mod_len={mod_len}");
		assert_eq!(weight(64, mod_len, true), even(63), "mod_len={mod_len}");
	}
	assert!(weight(top_exp_bits(false), 33, false).ref_time() > odd(31).ref_time());
	assert!(weight(top_exp_bits(true), 33, true).ref_time() > even(1023).ref_time());
}

#[test]
fn modulus_between_anchors_is_interpolated_in_digits() {
	let [(_, odd_32, even_32), (_, odd_128, even_128), ..] = anchors();
	let digits = |bytes: u32| u64::from(bytes.div_ceil(DIGIT_BYTES));
	let (lo, hi, at) = (digits(32), digits(128), digits(77));
	for (mod_is_even, w32, w128) in
		[(false, odd_32(31), odd_128(31)), (true, even_32(1023), even_128(1023))]
	{
		let ref_time = w32.ref_time() + (w128.ref_time() - w32.ref_time()) * (at - lo) / (hi - lo);
		let proof_size =
			w32.proof_size() + (w128.proof_size() - w32.proof_size()) * (at - lo) / (hi - lo);
		assert_eq!(
			weight(top_exp_bits(mod_is_even), 77, mod_is_even),
			Weight::from_parts(ref_time, proof_size),
			"even={mod_is_even}",
		);
	}
}

#[test]
fn weight_lies_between_the_neighbouring_anchors() {
	let [_, (_, odd_128, even_128), (_, odd_256, even_256), ..] = anchors();
	for mod_len in 129..256 {
		let odd = weight(top_exp_bits(false), mod_len, false);
		assert!(odd.all_gte(odd_128(31)) && odd.all_lte(odd_256(31)), "mod_len={mod_len}");
		let even = weight(top_exp_bits(true), mod_len, true);
		assert!(even.all_gte(even_128(1023)) && even.all_lte(even_256(1023)), "mod_len={mod_len}");
	}
}

#[test]
fn weight_is_monotonic() {
	for mod_is_even in [false, true] {
		for exp_bits in [top_exp_bits(mod_is_even), 8192] {
			let mut previous = Weight::zero();
			for mod_len in 0..=4096 {
				let current = weight(exp_bits, mod_len, mod_is_even);
				assert!(current.all_gte(previous), "mod_len={mod_len} even={mod_is_even}");
				previous = current;
			}
		}
		for mod_len in [0, 33, 100, 1024, 2048] {
			let mut previous = Weight::zero();
			for exp_bits in 0..=8192 {
				let current = weight(exp_bits, mod_len, mod_is_even);
				assert!(current.all_gte(previous), "exp_bits={exp_bits} mod_len={mod_len}");
				previous = current;
			}
		}
	}
}
