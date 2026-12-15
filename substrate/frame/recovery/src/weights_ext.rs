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

//! Weights computed from the benchmarked ones in [`WeightInfo`].

use crate::WeightInfo;
use frame::prelude::*;

/// Extends [`WeightInfo`] with the weights of the calls that dispatch another call.
pub(crate) trait WeightInfoExt: WeightInfo {
	/// Weight of `control_inherited_account` hashing a call of `call_len` bytes and dispatching a
	/// call of the given weight.
	fn control_inherited_account_weight(call_len: u32, call_weight: Weight) -> Weight {
		Self::control_inherited_account()
			.saturating_add(Self::hash_call(call_len))
			.saturating_add(call_weight)
	}
}

impl<W: WeightInfo> WeightInfoExt for W {}
