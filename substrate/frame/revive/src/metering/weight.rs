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

#[cfg(test)]
mod tests;

use super::math::eip_150::{self, Peak, WeightEip150};
use crate::{Config, Error, limits::code::BASIC_BLOCK_SIZE, vm::evm::Halt, weights::WeightInfo};
use core::{marker::PhantomData, ops::ControlFlow};
use frame_support::{DefaultNoBound, weights::Weight};
use sp_runtime::{DispatchError, SaturatedConversion};

#[cfg(test)]
use std::{any::Any, fmt::Debug};

#[derive(Debug, PartialEq, Eq)]
pub struct ChargedAmount(Weight);

impl ChargedAmount {
	pub fn amount(&self) -> Weight {
		self.0
	}
}

/// The slope of a `WeightInfo` function at `x` units.
///
/// It is the part of the weight that scales with the component: `weight(x) - weight(0)`, the
/// weight of `x` units with the intercept removed. Saturates at zero.
pub fn slope(weight: fn(u32) -> Weight, x: u32) -> Weight {
	weight(x).saturating_sub(weight(0))
}

/// Meter for syncing the gas between the executor and the weight meter.
pub struct EngineMeter<T: Config> {
	fuel: u64,
	/// The cached [`Self::ref_time_per_fuel`].
	///
	/// It is computed once when the meter is created, since `set_fuel` runs on every host call.
	ref_time_per_fuel: u64,
	_phantom: PhantomData<T>,
}

impl<T: Config> Default for EngineMeter<T> {
	fn default() -> Self {
		Self::new()
	}
}

impl<T: Config> EngineMeter<T> {
	/// Create a meter with no fuel.
	fn new() -> Self {
		Self { fuel: 0, ref_time_per_fuel: Self::ref_time_per_fuel(), _phantom: PhantomData }
	}

	/// Set the fuel left to the given value.
	/// Returns the amount of Weight consumed since the last update.
	fn set_fuel(&mut self, fuel: u64) -> Weight {
		let consumed = self.fuel.saturating_sub(fuel).saturating_mul(self.ref_time_per_fuel);
		self.fuel = fuel;
		Weight::from_parts(consumed, 0)
	}

	/// Charge the given amount of ref time.
	/// Returns the amount of fuel left.
	fn sync_remaining_ref_time(&mut self, remaining_ref_time: u64) -> polkavm::Gas {
		self.fuel = remaining_ref_time.saturating_div(self.ref_time_per_fuel);
		self.fuel.try_into().unwrap_or(polkavm::Gas::MAX)
	}

	/// How much ref time each PolkaVM gas corresponds to.
	///
	/// It is the largest ref time per gas of nine benchmarks, each rounded up. All run only
	/// instructions that cost one gas each, so the slope of one iteration divided by its gas is
	/// the time of one gas:
	///
	/// - `instr_load_chain_<m>` for `m` in `0..8`: dependent 8 byte loads through a random cycle
	///   that stays in the L2 but not in the L1 data cache of the reference hardware, the cache
	///   level the cost per gas assumes contract memory to be in. The variants place the values at
	///   the 8 offsets modulo 64 an 8 byte aligned host buffer can give them, so in one variant
	///   every load spans two cache lines. The slope of one iteration is divided by
	///   [`LOAD_CHAIN_GAS`].
	/// - `instr_indirect_jump`: indirect jumps through a random cycle of compiled basic blocks,
	///   whose interpreter data stays in the L2 but not in the L1 data cache of the reference
	///   hardware. The slope of one lap is divided by [`INDIRECT_JUMP_GAS`].
	pub fn ref_time_per_fuel() -> u64 {
		let per_gas = |weight: fn(u32) -> Weight, gas: u32| {
			slope(weight, 1).ref_time().div_ceil(u64::from(gas))
		};
		let load_chains: [fn(u32) -> Weight; 8] = [
			T::WeightInfo::instr_load_chain_0,
			T::WeightInfo::instr_load_chain_1,
			T::WeightInfo::instr_load_chain_2,
			T::WeightInfo::instr_load_chain_3,
			T::WeightInfo::instr_load_chain_4,
			T::WeightInfo::instr_load_chain_5,
			T::WeightInfo::instr_load_chain_6,
			T::WeightInfo::instr_load_chain_7,
		];
		load_chains
			.into_iter()
			.map(|weight| per_gas(weight, LOAD_CHAIN_GAS))
			.fold(per_gas(T::WeightInfo::instr_indirect_jump, INDIRECT_JUMP_GAS), u64::max)
	}

	/// The gas the PolkaVM interpreter charges for compiling code, derived from the weights.
	///
	/// Each part is the slope of a benchmark, converted with [`Self::ref_time_per_fuel`]:
	///
	/// - `per_instruction_millis`: `interpreter_compile_per_instruction`.
	/// - `per_block`: `interpreter_compile_per_block`, which compiles and executes blocks of one
	///   instruction, minus the compilation of that instruction (`per_instruction_millis`) and
	///   minus one gas for its execution.
	/// - `per_code_byte_millis`: `interpreter_code_map_per_byte`. The interpreter charges it for
	///   the whole code section when it allocates or rewrites its map of compiled blocks. The first
	///   allocation of a call is paid by the caller with the code load, and the callee's instance
	///   starts with a gas credit for it. The contract pays the rewrites after many cache resets,
	///   and the allocation when it resumes from a call, delegate call or instantiation during
	///   which a PVM frame started: that frame resets the cache of the contract.
	pub fn interpreter_compilation_cost() -> polkavm::InterpreterCompilationCost {
		let ref_time_slope = |weight: fn(u32) -> Weight| slope(weight, 1).ref_time();
		let ref_time_per_fuel = Self::ref_time_per_fuel();
		let per_instruction = ref_time_slope(T::WeightInfo::interpreter_compile_per_instruction);
		let per_block = ref_time_slope(T::WeightInfo::interpreter_compile_per_block)
			.saturating_sub(per_instruction)
			.saturating_sub(ref_time_per_fuel);
		let per_code_byte = ref_time_slope(T::WeightInfo::interpreter_code_map_per_byte);
		Self::compilation_cost_from_ref_time(
			per_block,
			per_instruction,
			per_code_byte,
			ref_time_per_fuel,
		)
	}

	/// Converts ref time to whole gas for `per_block` and thousandths of gas for the other parts,
	/// rounding up and saturating at `u32::MAX`.
	///
	/// `ref_time_per_fuel` must not be zero, as in [`Self::sync_remaining_ref_time`].
	fn compilation_cost_from_ref_time(
		per_block: u64,
		per_instruction: u64,
		per_code_byte: u64,
		ref_time_per_fuel: u64,
	) -> polkavm::InterpreterCompilationCost {
		let gas = |ref_time: u64| ref_time.div_ceil(ref_time_per_fuel).saturated_into();
		let millis = |ref_time: u64| gas(ref_time.saturating_mul(1000));
		polkavm::InterpreterCompilationCost {
			per_block: gas(per_block),
			per_instruction_millis: millis(per_instruction),
			per_code_byte_millis: millis(per_code_byte),
		}
	}
}

/// Gas of one iteration of the `instr_load_chain_<m>` benchmarks.
///
/// An iteration is a basic block holding the loop condition, and a basic block holding
/// `LOAD_CHAIN_GAS - 3` dependent loads, the counter increment and the jump back. Every
/// instruction costs one gas. The second block has `BASIC_BLOCK_SIZE` instructions.
pub const LOAD_CHAIN_GAS: u32 = BASIC_BLOCK_SIZE + 1;

/// Gas of one lap of the `instr_indirect_jump` benchmark.
///
/// A lap is the loop condition, the counter increment, and `INDIRECT_JUMP_GAS - 2` indirect
/// jumps: one into a cycle of `INDIRECT_JUMP_GAS - 3` basic blocks and one out of each of them.
/// Every instruction costs one gas. The cycle is sized so that the interpreter data a lap reads
/// stays in the L2 but not in the L1 data cache of the reference hardware. The cost per gas
/// assumes interpreter data to be in the L2, so a working set larger than the L2, which the
/// interpreter cache limit allows, is charged at the L2 rate.
pub const INDIRECT_JUMP_GAS: u32 = 3_003;

/// Resource that needs to be synced to the executor.
///
/// Wrapped to make sure that the resource will be synced back to the executor.
#[must_use]
pub struct Syncable(polkavm::Gas);

impl From<Syncable> for polkavm::Gas {
	fn from(from: Syncable) -> Self {
		from.0
	}
}

#[cfg(not(test))]
pub trait TestAuxiliaries {}
#[cfg(not(test))]
impl<T> TestAuxiliaries for T {}

#[cfg(test)]
pub trait TestAuxiliaries: Any + Debug + PartialEq + Eq {}
#[cfg(test)]
impl<T: Any + Debug + PartialEq + Eq> TestAuxiliaries for T {}

/// This trait represents a token that can be used for charging `WeightMeter`.
/// There is no other way of charging it.
///
/// Implementing type is expected to be super lightweight hence `Copy` (`Clone` is added
/// for consistency). If inlined there should be no observable difference compared
/// to a hand-written code.
pub trait Token<T: Config>: Copy + Clone + TestAuxiliaries {
	/// Return the amount of weight that should be taken by this token.
	///
	/// This function should be really lightweight and must not fail. It is not
	/// expected that implementors will query the storage or do any kinds of heavy operations.
	///
	/// That said, implementors of this function still can run into overflows
	/// while calculating the amount. In this case it is ok to use saturating operations
	/// since on overflow they will return `max_value` which should consume all weight.
	fn weight(&self) -> Weight;

	/// Returns true if this token is expected to influence the lowest weight limit.
	fn influence_lowest_weight_limit(&self) -> bool {
		true
	}
}

/// A wrapper around a type-erased trait object of what used to be a `Token`.
#[cfg(test)]
pub struct ErasedToken {
	pub description: String,
	pub token: Box<dyn Any>,
}

#[derive(DefaultNoBound)]
pub struct WeightMeter<T: Config> {
	/// The overall weight limit of this weight meter.
	pub weight_limit: Weight,
	/// The current actual effective weight limit. Used to check whether the weight meter ran out
	/// of resources. This weight limit needs to be adapted whenever the metering runs in ethereum
	/// mode and there is a charge on the deposit meter.
	effective_weight_limit: Weight,
	/// Amount of weight already consumed.
	///
	/// It never exceeds `weight_limit`. It can exceed `effective_weight_limit` after a nested
	/// frame that failed was absorbed.
	weight_consumed: Weight,
	/// Due to `adjust_weight` and `nested` the `weight_consumed` can temporarily peak above its
	/// final value.
	weight_consumed_highest: Weight,
	/// The amount of resources that was consumed by the execution engine.
	/// We have to track it separately in order to avoid the loss of precision that happens when
	/// converting from ref_time to the execution engine unit.
	engine_meter: EngineMeter<T>,
	/// EIP-150 63/64 peak tracking for dry-run weight estimation.
	eip_150_peak: Peak<WeightEip150>,
	/// The call stipend this meter got on top of its 63/64 share (zero without one).
	stipend: Weight,
	_phantom: PhantomData<T>,
	#[cfg(test)]
	tokens: Vec<ErasedToken>,
}

impl<T: Config> WeightMeter<T> {
	pub fn new(weight_limit: Weight, stipend: Option<Weight>) -> Self {
		let stipend = stipend.unwrap_or_default();
		WeightMeter {
			weight_limit,
			effective_weight_limit: weight_limit,
			weight_consumed: Default::default(),
			weight_consumed_highest: stipend,
			engine_meter: EngineMeter::new(),
			eip_150_peak: Default::default(),
			stipend,
			_phantom: PhantomData,
			#[cfg(test)]
			tokens: Vec::new(),
		}
	}

	pub fn set_effective_weight_limit(&mut self, limit: Weight) {
		self.effective_weight_limit = limit;
	}

	/// Absorb the remaining weight of a nested meter after we are done using it.
	///
	/// `rule` must be the `State::EIP_150_RULE` of the meter that created `nested`.
	pub fn absorb_nested(&mut self, nested: Self, rule: eip_150::Rule) {
		let current_weight_consumed_highest =
			self.weight_consumed.saturating_add(nested.weight_required());

		// Include the nested call's cumulative EIP-150 63/64 overhead.
		let current_eip_150_peak =
			current_weight_consumed_highest.saturating_add(nested.eip_150_total_overhead(rule));
		self.eip_150_peak.update(current_eip_150_peak);

		self.weight_consumed_highest =
			current_weight_consumed_highest.max(self.weight_consumed_highest);
		self.weight_consumed = self.weight_consumed.saturating_add(nested.weight_consumed);
	}

	/// Returns the extra weight the parent needs beyond `weight_required()` to cover the part
	/// each caller keeps at and below this level.
	///
	/// `rule` must be the `State::EIP_150_RULE` of the meter that created this one.
	fn eip_150_total_overhead(&self, rule: eip_150::Rule) -> Weight {
		self.eip_150_peak.total_overhead(self.weight_required(), rule, self.stipend)
	}

	/// Account for used weight.
	///
	/// Amount is calculated by the given `token`.
	///
	/// Returns `OutOfGas` if there is not enough weight or addition of the specified
	/// amount of weight has lead to overflow.
	///
	/// NOTE that amount isn't consumed if there is not enough weight. This is considered
	/// safe because we always charge weight before performing any resource-spending action.
	#[inline]
	pub fn charge<Tok: Token<T>>(&mut self, token: Tok) -> Result<ChargedAmount, DispatchError> {
		#[cfg(test)]
		{
			// Unconditionally add the token to the storage.
			let erased_tok =
				ErasedToken { description: format!("{:?}", token), token: Box::new(token) };
			self.tokens.push(erased_tok);
		}

		let amount = token.weight();
		// It is OK to not charge anything on failure because we always charge _before_ we perform
		// any action
		let new_consumed = self.weight_consumed.saturating_add(amount);
		if new_consumed.any_gt(self.effective_weight_limit) {
			return Err(<Error<T>>::OutOfGas.into());
		}

		self.weight_consumed = new_consumed;
		Ok(ChargedAmount(amount))
	}

	/// Charge the specified token amount of weight or halt if not enough weight is left.
	#[inline]
	pub fn charge_or_halt<Tok: Token<T>>(
		&mut self,
		token: Tok,
	) -> ControlFlow<Halt, ChargedAmount> {
		self.charge(token)
			.map_or_else(|_| ControlFlow::Break(Error::<T>::OutOfGas.into()), ControlFlow::Continue)
	}

	/// Adjust a previously charged amount down to its actual amount.
	///
	/// This is when a maximum a priori amount was charged and then should be partially
	/// refunded to match the actual amount.
	pub fn adjust_weight<Tok: Token<T>>(&mut self, charged_amount: ChargedAmount, token: Tok) {
		if token.influence_lowest_weight_limit() {
			self.weight_consumed_highest = self.weight_required();
		}
		let adjustment = charged_amount.0.saturating_sub(token.weight());
		self.weight_consumed = self.weight_consumed.saturating_sub(adjustment);
	}

	/// Hand over the gas metering responsibility from the executor to this meter.
	///
	/// Needs to be called when entering a host function to update this meter with the
	/// gas that was tracked by the executor. It tracks the latest seen total value
	/// in order to compute the delta that needs to be charged.
	///
	/// The executor can leave its gas negative when it charges more than is left. All of the
	/// gas it was given is then consumed and `OutOfGas` is returned.
	///
	/// The weight consumed before the executor ran is never lowered. It can be above the
	/// effective weight limit already: a nested frame that fails keeps the weight it consumed, but
	/// not the storage deposit refunds that paid for it.
	pub fn sync_from_executor(&mut self, engine_fuel: polkavm::Gas) -> Result<(), DispatchError> {
		let fuel_left = u64::try_from(engine_fuel).ok();
		let weight_consumed = self.engine_meter.set_fuel(fuel_left.unwrap_or(0));
		let weight_consumed_before = self.weight_consumed;

		self.weight_consumed.saturating_accrue(weight_consumed);
		if self.weight_consumed.any_gt(self.effective_weight_limit) {
			self.weight_consumed = self.effective_weight_limit.max(weight_consumed_before);
			return Err(<Error<T>>::OutOfGas.into());
		}

		match fuel_left {
			Some(_) => Ok(()),
			None => Err(<Error<T>>::OutOfGas.into()),
		}
	}

	/// Hand over the gas metering responsibility from this meter to the executor.
	///
	/// Needs to be called when leaving a host function in order to calculate how much
	/// gas needs to be charged from the **executor**. It updates the last seen executor
	/// total value so that it is correct when `sync_from_executor` is called the next time.
	///
	/// It is important that this does **not** actually sync with the executor. That has
	/// to be done by the caller.
	pub fn sync_to_executor(&mut self) -> polkavm::Gas {
		self.engine_meter.sync_remaining_ref_time(self.weight_left().ref_time())
	}

	/// Returns the amount of weight that is required to run the same call.
	///
	/// This can be different from `weight_spent` because due to `adjust_weight` the amount of
	/// spent weight can temporarily drop and be refunded later.
	pub fn weight_required(&self) -> Weight {
		self.weight_consumed_highest.max(self.weight_consumed)
	}

	/// Returns the weight required, including the part each caller keeps under the 63/64 rule.
	pub fn weight_required_with_eip_150(&self) -> Weight {
		self.weight_required().max(self.eip_150_peak.get())
	}

	/// Returns how much weight was spent
	pub fn weight_consumed(&self) -> Weight {
		self.weight_consumed
	}

	/// Consumes all the weight that is left.
	///
	/// Like [`Self::sync_from_executor`], it never lowers the weight consumed.
	pub fn consume_all(&mut self) {
		self.weight_consumed = self.effective_weight_limit.max(self.weight_consumed);
	}

	/// Returns how much weight left from the initial budget.
	pub fn weight_left(&self) -> Weight {
		self.effective_weight_limit.saturating_sub(self.weight_consumed)
	}

	#[cfg(test)]
	pub fn tokens(&self) -> &[ErasedToken] {
		&self.tokens
	}

	#[cfg(test)]
	pub fn nested(&mut self, amount: Weight) -> Self {
		Self::new(self.weight_left().min(amount), None)
	}
}
