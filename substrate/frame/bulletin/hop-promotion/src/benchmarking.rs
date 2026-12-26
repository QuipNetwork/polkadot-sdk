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

//! Benchmarks for `pallet-bulletin-hop-promotion`.

use super::{signing_payload, signing_payload_v2, Call, Config, Pallet};
use alloc::{vec, vec::Vec};
use codec::Encode;
use frame::{
	benchmarking::prelude::*,
	deps::{
		sp_io::crypto::{sr25519_generate, sr25519_sign},
		sp_runtime::{MultiSignature, MultiSigner},
	},
};
use pallet_bulletin_transaction_storage::Config as TxStorageConfig;

#[benchmarks(where T: Send + Sync)]
mod benchmarks {
	use super::*;

	/// Worst-case authorize path: all checks pass through to the sr25519 verify and
	/// blake2_256 over `data` of length `d`.
	#[benchmark]
	fn authorize_promote(
		d: Linear<1, { <T as TxStorageConfig>::MaxTransactionSize::get() }>,
	) -> Result<(), BenchmarkError> {
		// Pin a non-zero `now` so the freshness check passes. Write `Now` directly
		// to avoid `OnTimestampSet`, which would route into Aura and panic because
		// `CurrentSlot` is unset in the benchmark environment.
		let ts: u64 = 1_700_000_000_000;
		pallet_timestamp::Now::<T>::put(ts);

		// Sr25519 key in the bench keystore; the matching public seeds the signer.
		let public = sr25519_generate(0.into(), None);
		let signer = MultiSigner::Sr25519(public);
		let account_id = signer.clone().into_account();

		// Authorize the account so `account_has_active_authorization` returns true.
		let auth_origin = <T as TxStorageConfig>::Authorizer::try_successful_origin()
			.map_err(|_| BenchmarkError::Stop("unable to compute authorizer origin"))?;
		// Allowance does not gate `can_account_promote` (it only requires an active
		// authorization entry), so a 1-byte allowance suffices.
		pallet_bulletin_transaction_storage::Pallet::<T>::authorize_account(
			auth_origin,
			account_id.clone(),
			1,
			1,
		)
		.map_err(|_| BenchmarkError::Stop("unable to authorize account"))?;

		// Sign the canonical payload.
		let data = vec![0u8; d as usize];
		let payload = signing_payload(&blake2_256(&data), ts);
		let sig = sr25519_sign(0.into(), &public, &payload[..])
			.ok_or(BenchmarkError::Stop("unable to sign"))?;
		let signature = MultiSignature::Sr25519(sig);

		let call = Call::<T>::promote { data, signer, signature, submit_timestamp: ts };

		#[block]
		{
			call.authorize(TransactionSource::InBlock)
				.expect("call has an authorize hook")
				.expect("authorize closure returns Ok");
		}

		Ok(())
	}

	/// Worst-case authorize path for the V2 variant: same as `authorize_promote`,
	/// but over the V2 payload, which embeds the client-supplied recipients hash.
	#[benchmark]
	fn authorize_promote_v2(
		d: Linear<1, { <T as TxStorageConfig>::MaxTransactionSize::get() }>,
	) -> Result<(), BenchmarkError> {
		let ts: u64 = 1_700_000_000_000;
		pallet_timestamp::Now::<T>::put(ts);

		let public = sr25519_generate(0.into(), None);
		let signer = MultiSigner::Sr25519(public);
		let account_id = signer.clone().into_account();

		let auth_origin = <T as TxStorageConfig>::Authorizer::try_successful_origin()
			.map_err(|_| BenchmarkError::Stop("unable to compute authorizer origin"))?;
		pallet_bulletin_transaction_storage::Pallet::<T>::authorize_account(
			auth_origin,
			account_id.clone(),
			1,
			1,
		)
		.map_err(|_| BenchmarkError::Stop("unable to authorize account"))?;

		let data = vec![0u8; d as usize];
		let recipients: Vec<MultiSigner> =
			vec![MultiSigner::Sr25519(sr25519_generate(0.into(), None))];
		let recipients_hash = H256::from(blake2_256(&recipients.encode()));
		let genesis_hash = frame_system::Pallet::<T>::block_hash(BlockNumberFor::<T>::zero());
		let payload = signing_payload_v2(
			&blake2_256(&data),
			ts,
			genesis_hash.as_fixed_bytes(),
			recipients_hash.as_fixed_bytes(),
		);
		let sig = sr25519_sign(0.into(), &public, &payload[..])
			.ok_or(BenchmarkError::Stop("unable to sign"))?;
		let signature = MultiSignature::Sr25519(sig);

		let call = Call::<T>::promote_v2 {
			signer,
			signature,
			submit_timestamp: ts,
			recipients_hash,
			data,
		};

		#[block]
		{
			call.authorize(TransactionSource::InBlock)
				.expect("call has an authorize hook")
				.expect("authorize closure returns Ok");
		}

		Ok(())
	}

	impl_benchmark_test_suite!(Pallet, crate::mock::new_test_ext(), crate::mock::Test);
}
