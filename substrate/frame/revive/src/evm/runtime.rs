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
//! Runtime types for integrating `pallet-revive` with the EVM.
use crate::{
	AccountIdOf, AddressMapper, BalanceOf, CallOf, Config, LOG_TARGET, Pallet, Zero,
	evm::{
		CreateCallMode,
		api::{GenericTransaction, TransactionSigned},
		fees::InfoT,
	},
};
use codec::{Decode, DecodeWithMemTracking, Encode};
use frame_support::{
	dispatch::{DispatchInfo, GetDispatchInfo},
	traits::{
		InherentBuilder, IsSubType, SignedTransactionBuilder,
		fungible::Balanced,
		tokens::{Fortitude, Precision, Preservation},
	},
};
use pallet_transaction_payment::Config as TxConfig;
use scale_info::{StaticTypeInfo, TypeInfo};
use sp_core::U256;
use sp_runtime::{
	Debug, OpaqueExtrinsic, Weight,
	generic::{self, CheckedExtrinsic, DEFAULT_MAX_CALL_SIZE, ExtrinsicFormat},
	traits::{
		Checkable, ExtrinsicCall, ExtrinsicLike, ExtrinsicMetadata, LazyExtrinsic, Pipeline,
		TransactionExtension,
	},
	transaction_validity::{InvalidTransaction, TransactionValidityError},
};

/// Used to set the weight limit argument of a `eth_call` or `eth_instantiate_with_code` call.
pub trait SetWeightLimit {
	/// Set the weight limit of this call.
	///
	/// Returns the replaced weight.
	fn set_weight_limit(&mut self, weight_limit: Weight) -> Weight;
}

/// Wraps [`generic::UncheckedExtrinsic`] to support checking unsigned
/// [`crate::Call::eth_transact`] extrinsic.
///
/// `MAX_CALL_SIZE` is passed to the wrapped extrinsic: the most heap its call may count while
/// decoding. It defaults to [`DEFAULT_MAX_CALL_SIZE`], as the wrapped extrinsic's does, and is
/// not part of the type's metadata.
#[derive(Encode, Decode, DecodeWithMemTracking, Clone, PartialEq, Eq, Debug)]
pub struct UncheckedExtrinsic<
	Address,
	Signature,
	E: EthExtra,
	const MAX_CALL_SIZE: usize = DEFAULT_MAX_CALL_SIZE,
>(
	// Named in full rather than through an alias: the derives above bound the associated types
	// they can see in the field (`E::ExtensionOtherVersions: PartialEq + Eq`, ...), and an alias
	// would hide them.
	pub  generic::UncheckedExtrinsic<
		Address,
		CallOf<E::Config>,
		Signature,
		E::ExtensionV0,
		E::ExtensionOtherVersions,
		MAX_CALL_SIZE,
	>,
);

impl<Address, Signature, E: EthExtra, const MAX_CALL_SIZE: usize> TypeInfo
	for UncheckedExtrinsic<Address, Signature, E, MAX_CALL_SIZE>
where
	Address: StaticTypeInfo,
	Signature: StaticTypeInfo,
	E::ExtensionV0: StaticTypeInfo,
{
	type Identity = generic::UncheckedExtrinsic<
		Address,
		CallOf<E::Config>,
		Signature,
		E::ExtensionV0,
		E::ExtensionOtherVersions,
		MAX_CALL_SIZE,
	>;
	fn type_info() -> scale_info::Type {
		generic::UncheckedExtrinsic::<
			Address,
			CallOf<E::Config>,
			Signature,
			E::ExtensionV0,
			E::ExtensionOtherVersions,
			MAX_CALL_SIZE,
		>::type_info()
	}
}

impl<Address, Signature, E: EthExtra, const MAX_CALL_SIZE: usize>
	From<
		generic::UncheckedExtrinsic<
			Address,
			CallOf<E::Config>,
			Signature,
			E::ExtensionV0,
			E::ExtensionOtherVersions,
			MAX_CALL_SIZE,
		>,
	> for UncheckedExtrinsic<Address, Signature, E, MAX_CALL_SIZE>
{
	fn from(
		utx: generic::UncheckedExtrinsic<
			Address,
			CallOf<E::Config>,
			Signature,
			E::ExtensionV0,
			E::ExtensionOtherVersions,
			MAX_CALL_SIZE,
		>,
	) -> Self {
		Self(utx)
	}
}

impl<Address: TypeInfo, Signature: TypeInfo, E: EthExtra, const MAX_CALL_SIZE: usize> ExtrinsicLike
	for UncheckedExtrinsic<Address, Signature, E, MAX_CALL_SIZE>
{
	fn is_bare(&self) -> bool {
		ExtrinsicLike::is_bare(&self.0)
	}
}

impl<Address, Signature, E: EthExtra, const MAX_CALL_SIZE: usize> ExtrinsicMetadata
	for UncheckedExtrinsic<Address, Signature, E, MAX_CALL_SIZE>
{
	const VERSIONS: &'static [u8] = generic::UncheckedExtrinsic::<
		Address,
		CallOf<E::Config>,
		Signature,
		E::ExtensionV0,
		E::ExtensionOtherVersions,
		MAX_CALL_SIZE,
	>::VERSIONS;
	type TransactionExtensionPipelines = <generic::UncheckedExtrinsic<
		Address,
		CallOf<E::Config>,
		Signature,
		E::ExtensionV0,
		E::ExtensionOtherVersions,
		MAX_CALL_SIZE,
	> as ExtrinsicMetadata>::TransactionExtensionPipelines;
}

impl<Address: TypeInfo, Signature: TypeInfo, E: EthExtra, const MAX_CALL_SIZE: usize> ExtrinsicCall
	for UncheckedExtrinsic<Address, Signature, E, MAX_CALL_SIZE>
{
	type Call = CallOf<E::Config>;

	fn call(&self) -> &Self::Call {
		self.0.call()
	}

	fn into_call(self) -> Self::Call {
		self.0.into_call()
	}
}

impl<LookupSource, Signature, E, Lookup, const MAX_CALL_SIZE: usize> Checkable<Lookup>
	for UncheckedExtrinsic<LookupSource, Signature, E, MAX_CALL_SIZE>
where
	E: EthExtra,
	Self: Encode,
	<E::Config as frame_system::Config>::Nonce: TryFrom<U256>,
	CallOf<E::Config>: SetWeightLimit,
	// required by Checkable for `generic::UncheckedExtrinsic`
	generic::UncheckedExtrinsic<
		LookupSource,
		CallOf<E::Config>,
		Signature,
		E::ExtensionV0,
		E::ExtensionOtherVersions,
		MAX_CALL_SIZE,
	>: Checkable<
			Lookup,
			Checked = CheckedExtrinsic<
				AccountIdOf<E::Config>,
				CallOf<E::Config>,
				E::ExtensionV0,
				E::ExtensionOtherVersions,
			>,
		>,
{
	type Checked = CheckedExtrinsic<
		AccountIdOf<E::Config>,
		CallOf<E::Config>,
		E::ExtensionV0,
		E::ExtensionOtherVersions,
	>;

	fn check(self, lookup: &Lookup) -> Result<Self::Checked, TransactionValidityError> {
		if !self.0.is_signed() {
			if let Some(crate::Call::eth_transact { payload }) = self.0.function.is_sub_type() {
				log::trace!(
					target: LOG_TARGET,
					"eth_transact substrate tx hash: 0x{}",
					sp_core::hexdisplay::HexDisplay::from(&sp_crypto_hashing::blake2_256(&self.encode())),
				);
				let checked = E::try_into_checked_extrinsic(payload, self.encoded_size())?;
				return Ok(checked);
			};
		}
		self.0.check(lookup)
	}

	#[cfg(feature = "try-runtime")]
	fn unchecked_into_checked_i_know_what_i_am_doing(
		self,
		lookup: &Lookup,
	) -> Result<Self::Checked, TransactionValidityError> {
		self.0.unchecked_into_checked_i_know_what_i_am_doing(lookup)
	}
}

impl<Address, Signature, E: EthExtra, const MAX_CALL_SIZE: usize> GetDispatchInfo
	for UncheckedExtrinsic<Address, Signature, E, MAX_CALL_SIZE>
{
	fn get_dispatch_info(&self) -> DispatchInfo {
		self.0.get_dispatch_info()
	}
}

impl<Address: Encode, Signature: Encode, E: EthExtra, const MAX_CALL_SIZE: usize> serde::Serialize
	for UncheckedExtrinsic<Address, Signature, E, MAX_CALL_SIZE>
{
	fn serialize<S>(&self, seq: S) -> Result<S::Ok, S::Error>
	where
		S: ::serde::Serializer,
	{
		self.0.serialize(seq)
	}
}

impl<
		'a,
		Address: DecodeWithMemTracking,
		Signature: DecodeWithMemTracking,
		E: EthExtra,
		const MAX_CALL_SIZE: usize,
	> serde::Deserialize<'a> for UncheckedExtrinsic<Address, Signature, E, MAX_CALL_SIZE>
{
	fn deserialize<D>(de: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'a>,
	{
		let r = sp_core::bytes::deserialize(de)?;
		Decode::decode(&mut &r[..])
			.map_err(|e| serde::de::Error::custom(alloc::format!("Decode error: {}", e)))
	}
}

impl<Address, Signature, E: EthExtra, const MAX_CALL_SIZE: usize> SignedTransactionBuilder
	for UncheckedExtrinsic<Address, Signature, E, MAX_CALL_SIZE>
where
	Address: TypeInfo,
	Signature: TypeInfo,
	E::ExtensionV0: TypeInfo,
{
	type Address = Address;
	type Signature = Signature;
	type Extension = E::ExtensionV0;

	fn new_signed_transaction(
		call: Self::Call,
		signed: Address,
		signature: Signature,
		tx_ext: E::ExtensionV0,
	) -> Self {
		generic::UncheckedExtrinsic::<_, _, _, _, _, MAX_CALL_SIZE>::new_signed(
			call, signed, signature, tx_ext,
		)
		.into()
	}
}

impl<Address, Signature, E: EthExtra, const MAX_CALL_SIZE: usize> InherentBuilder
	for UncheckedExtrinsic<Address, Signature, E, MAX_CALL_SIZE>
where
	Address: TypeInfo,
	Signature: TypeInfo,
	E::ExtensionV0: TypeInfo,
{
	fn new_inherent(call: Self::Call) -> Self {
		generic::UncheckedExtrinsic::<_, _, _, _, _, MAX_CALL_SIZE>::new_bare(call).into()
	}
}

impl<Address, Signature, E: EthExtra, const MAX_CALL_SIZE: usize>
	From<UncheckedExtrinsic<Address, Signature, E, MAX_CALL_SIZE>> for OpaqueExtrinsic
where
	Address: Encode,
	Signature: Encode,
	E::ExtensionV0: Encode,
{
	fn from(extrinsic: UncheckedExtrinsic<Address, Signature, E, MAX_CALL_SIZE>) -> Self {
		extrinsic.0.into()
	}
}

impl<Address, Signature, E: EthExtra, const MAX_CALL_SIZE: usize> LazyExtrinsic
	for UncheckedExtrinsic<Address, Signature, E, MAX_CALL_SIZE>
where
	generic::UncheckedExtrinsic<
		Address,
		CallOf<E::Config>,
		Signature,
		E::ExtensionV0,
		E::ExtensionOtherVersions,
		MAX_CALL_SIZE,
	>: LazyExtrinsic,
{
	fn decode_unprefixed(data: &[u8]) -> Result<Self, codec::Error> {
		Ok(Self(LazyExtrinsic::decode_unprefixed(data)?))
	}
}

/// EthExtra convert an unsigned [`crate::Call::eth_transact`] into a [`CheckedExtrinsic`].
pub trait EthExtra {
	/// The Runtime configuration.
	type Config: Config + TxConfig;

	/// The Runtime's transaction extension version 0.
	/// It should include at least:
	/// - [`frame_system::CheckNonce`] to ensure that the nonce from the Ethereum transaction is
	///   correct.
	type ExtensionV0: TransactionExtension<CallOf<Self::Config>>;

	/// The Runtime's transaction extension versions other than 0.
	///
	/// Use [`sp_runtime::traits::InvalidVersion`] if no other versions should be supported.
	type ExtensionOtherVersions: Pipeline<CallOf<Self::Config>>;

	/// Get the transaction extension to apply to an unsigned [`crate::Call::eth_transact`]
	/// extrinsic.
	///
	/// # Parameters
	/// - `nonce`: The nonce extracted from the Ethereum transaction.
	/// - `tip`: The transaction tip calculated from the Ethereum transaction.
	fn get_eth_extension(
		nonce: <Self::Config as frame_system::Config>::Nonce,
		tip: BalanceOf<Self::Config>,
	) -> Self::ExtensionV0;

	/// Convert the unsigned [`crate::Call::eth_transact`] into a [`CheckedExtrinsic`].
	/// and ensure that the fees from the Ethereum transaction correspond to the fees computed from
	/// the encoded_len and the injected weight_limit.
	///
	/// A payload larger than [`crate::limits::MAX_TRANSACTION_PAYLOAD_SIZE`] is rejected with
	/// [`InvalidTransaction::ExhaustsResources`], as is a dry run of such a transaction.
	///
	/// # Parameters
	/// - `payload`: The RLP-encoded Ethereum transaction.
	/// - `encoded_len`: The encoded length of the extrinsic.
	fn try_into_checked_extrinsic(
		payload: &[u8],
		encoded_len: usize,
	) -> Result<
		CheckedExtrinsic<
			AccountIdOf<Self::Config>,
			CallOf<Self::Config>,
			Self::ExtensionV0,
			Self::ExtensionOtherVersions,
		>,
		InvalidTransaction,
	>
	where
		<Self::Config as frame_system::Config>::Nonce: TryFrom<U256>,
		CallOf<Self::Config>: SetWeightLimit,
	{
		crate::evm::ensure_transaction_payload_size(payload)?;

		let tx = TransactionSigned::decode(&payload).map_err(|err| {
			log::debug!(target: LOG_TARGET, "Failed to decode transaction: {err:?}");
			InvalidTransaction::Call
		})?;

		// Check transaction type and reject unsupported transaction types
		match &tx {
			crate::evm::api::TransactionSigned::Transaction1559Signed(_) |
			crate::evm::api::TransactionSigned::Transaction2930Signed(_) |
			crate::evm::api::TransactionSigned::TransactionLegacySigned(_) |
			crate::evm::api::TransactionSigned::Transaction7702Signed(_) => {
				// Supported transaction types, continue processing
			},
			crate::evm::api::TransactionSigned::Transaction4844Signed(_) => {
				log::debug!(target: LOG_TARGET, "EIP-4844 transactions are not supported");
				return Err(InvalidTransaction::Call);
			},
		}

		let signer_addr = tx.recover_eth_address().map_err(|err| {
			log::debug!(target: LOG_TARGET, "Failed to recover signer: {err:?}");
			InvalidTransaction::BadProof
		})?;

		let signer = <Self::Config as Config>::AddressMapper::to_fallback_account_id(&signer_addr);
		let base_fee = <Pallet<Self::Config>>::evm_base_fee();
		let tx = GenericTransaction::from_signed(tx, base_fee, None);
		let nonce = tx.nonce.unwrap_or_default().try_into().map_err(|_| {
			log::debug!(target: LOG_TARGET, "Failed to convert nonce");
			InvalidTransaction::Call
		})?;

		log::debug!(target: LOG_TARGET, "Decoded Ethereum transaction with signer: {signer_addr:?} nonce: {nonce:?}");
		log::trace!(target: LOG_TARGET, "Decoded Ethereum transaction was: {tx:?}");
		let call_info = tx.into_call::<Self::Config>(CreateCallMode::ExtrinsicExecution(
			encoded_len as u32,
			payload.to_vec(),
		))?;
		let storage_credit = <Self::Config as Config>::Currency::withdraw(
			&signer,
			call_info.storage_deposit,
			Precision::Exact,
			Preservation::Preserve,
			Fortitude::Polite,
		).map_err(|_| {
			log::debug!(target: LOG_TARGET, "Not enough balance to hold additional storage deposit of {:?}", call_info.storage_deposit);
			InvalidTransaction::Payment
		})?;
		<Self::Config as Config>::FeeInfo::deposit_txfee(storage_credit);

		crate::tracing::if_tracing(|tracer| {
			tracer.watch_address(&Pallet::<Self::Config>::block_author());
			tracer.watch_address(&signer_addr);
		});

		log::debug!(target: LOG_TARGET, "\
			Created checked Ethereum transaction with: \
			from={signer_addr:?} \
			eth_gas={} \
			encoded_len={encoded_len} \
			tx_fee={:?} \
			storage_deposit={:?} \
			weight_limit={} \
			nonce={nonce:?}\
			",
			call_info.eth_gas_limit,
			call_info.tx_fee,
			call_info.storage_deposit,
			call_info.weight_limit,
		);

		// We can't calculate a tip because it needs to be based on the actual gas used which we
		// cannot know pre-dispatch. Hence we never supply a tip here or it would be way too high.
		Ok(CheckedExtrinsic {
			format: ExtrinsicFormat::Signed(
				signer.into(),
				Self::get_eth_extension(nonce, Zero::zero()),
			),
			function: call_info.call,
		})
	}
}

#[cfg(test)]
mod test {
	use super::*;
	use crate::{
		EthTransactError, EthTransactInfo, RUNTIME_PALLETS_ADDR, Weight,
		evm::*,
		test_utils::*,
		tests::{
			Address, ExtBuilder, ExtrinsicByteWeight, RuntimeCall, RuntimeOrigin, SignedExtra,
			Test, TestSigner, UncheckedExtrinsic,
		},
	};
	use frame_support::traits::fungible::Mutate;
	use pallet_revive_fixtures::compile_module;
	use sp_runtime::traits::{self, Checkable, DispatchTransaction, LookupError};

	type AccountIdOf<T> = <T as frame_system::Config>::AccountId;

	struct TestContext;

	impl traits::Lookup for TestContext {
		type Source = Address;
		type Target = AccountIdOf<Test>;
		fn lookup(&self, s: Self::Source) -> Result<Self::Target, LookupError> {
			match s {
				Self::Source::Id(id) => Ok(id),
				_ => Err(LookupError),
			}
		}
	}

	/// At a non-default `MAX_CALL_SIZE` the wrapper decodes up to its own limit, encodes and
	/// checks as the default does, and has the default wrapper's metadata.
	#[test]
	fn non_default_max_call_size_is_honoured() {
		const LIMIT: usize = 1024;
		type SmallUxt = super::UncheckedExtrinsic<
			Address,
			crate::tests::Signature,
			crate::tests::EthExtraImpl,
			LIMIT,
		>;
		// A remark's call counts its bytes, and nothing else, against the limit.
		let remark = |n: usize| -> RuntimeCall {
			frame_system::Call::remark { remark: vec![0u8; n] }.into()
		};

		let ux: SmallUxt = generic::UncheckedExtrinsic::new_bare(remark(LIMIT)).into();
		let encoded = ux.encode();
		let default: UncheckedExtrinsic =
			generic::UncheckedExtrinsic::new_bare(remark(LIMIT)).into();
		assert_eq!(encoded, default.encode());
		assert_eq!(SmallUxt::decode(&mut &encoded[..]), Ok(ux.clone()));
		// Block import decodes through `LazyExtrinsic`, from the bytes after the length prefix.
		let unprefixed = |bytes: &[u8]| -> alloc::vec::Vec<u8> {
			let mut input = bytes;
			codec::Compact::<u32>::decode(&mut input).expect("a length prefix");
			input.to_vec()
		};
		assert_eq!(SmallUxt::decode_unprefixed(&unprefixed(&encoded)), Ok(ux.clone()));
		assert!(ux.check(&TestContext).is_ok());

		// One byte over: fails for this limit, while the default wrapper still decodes it.
		let over: UncheckedExtrinsic =
			generic::UncheckedExtrinsic::new_bare(remark(LIMIT + 1)).into();
		let encoded = over.encode();
		let err = SmallUxt::decode(&mut &encoded[..]).unwrap_err().to_string();
		assert!(err.contains("Heap memory limit exceeded"), "{err}");
		assert_eq!(UncheckedExtrinsic::decode(&mut &encoded[..]), Ok(over.clone()));
		let err = SmallUxt::decode_unprefixed(&unprefixed(&encoded)).unwrap_err().to_string();
		assert!(err.contains("Heap memory limit exceeded"), "{err}");
		assert_eq!(UncheckedExtrinsic::decode_unprefixed(&unprefixed(&encoded)), Ok(over));

		assert_eq!(SmallUxt::type_info(), UncheckedExtrinsic::type_info());
	}

	/// The fee code builds the runtime's extrinsic at the runtime's limit (the test runtime's is
	/// one below the default): an `eth_transact`'s encoded length is the same as at the default.
	#[test]
	fn fee_info_encoded_len_at_a_non_default_max_call_size() {
		use crate::evm::fees::InfoT;
		assert_ne!(crate::tests::MAX_CALL_SIZE, DEFAULT_MAX_CALL_SIZE);
		let call: RuntimeCall =
			crate::Call::<Test>::eth_transact { payload: vec![1u8; 100] }.into();
		let len = <<Test as crate::Config>::FeeInfo as InfoT<Test>>::encoded_len(call.clone());
		let default = generic::UncheckedExtrinsic::<
			Address,
			RuntimeCall,
			crate::tests::Signature,
			SignedExtra,
		>::new_bare(call)
		.encoded_size();
		assert_eq!(len as usize, default);
	}

	/// A builder for creating an unchecked extrinsic, and test that the check function works.
	#[derive(Clone)]
	struct UncheckedExtrinsicBuilder {
		tx: GenericTransaction,
		before_validate: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
		dry_run: Option<EthTransactInfo<BalanceOf<Test>>>,
	}

	impl UncheckedExtrinsicBuilder {
		/// Create a new builder with default values.
		fn new() -> Self {
			Self {
				tx: GenericTransaction {
					from: Some(Account::default().address()),
					chain_id: Some(<Test as Config>::ChainId::get().into()),
					..Default::default()
				},
				before_validate: None,
				dry_run: None,
			}
		}

		fn data(mut self, data: Vec<u8>) -> Self {
			self.tx.input = Bytes(data).into();
			self
		}

		fn fund_account(account: &Account) {
			let _ = <Test as Config>::Currency::set_balance(
				&account.substrate_account(),
				100_000_000_000_000,
			);
		}

		fn estimate_gas(&mut self) {
			let account = Account::default();
			Self::fund_account(&account);

			let dry_run =
				crate::Pallet::<Test>::dry_run_eth_transact(self.tx.clone(), None, true, None);
			let base_fee = <Pallet<Test>>::evm_base_fee();
			self.tx.gas_price = Some(base_fee);
			self.tx.max_fee_per_gas = Some(base_fee);

			match dry_run {
				Ok(dry_run) => {
					self.tx.gas = Some(dry_run.eth_gas);
					self.dry_run = Some(dry_run);
				},
				Err(err) => {
					log::debug!(target: LOG_TARGET, "Failed to estimate gas: {:?}", err);
				},
			}
		}

		/// Create a new builder with a call to the given address.
		fn call_with(dest: H160) -> Self {
			let mut builder = Self::new();
			builder.tx.to = Some(dest);
			builder
		}

		/// Create a new builder with a call that includes an EIP-7702 authorization list.
		fn call_with_authorization(
			dest: H160,
			authorization_list: Vec<AuthorizationListEntry>,
		) -> Self {
			let mut builder = Self::new();
			builder.tx.to = Some(dest);
			builder.tx.r#type = Some(TYPE_EIP7702.into());
			builder.tx.authorization_list = authorization_list;
			builder
		}

		/// Create a new builder with an instantiate call.
		fn instantiate_with(code: Vec<u8>, data: Vec<u8>) -> Self {
			let mut builder = Self::new();
			builder.tx.input = Bytes(code.into_iter().chain(data.into_iter()).collect()).into();
			builder
		}

		/// Set before_validate function.
		fn before_validate(mut self, f: impl Fn() + Send + Sync + 'static) -> Self {
			self.before_validate = Some(std::sync::Arc::new(f));
			self
		}

		fn check(
			self,
		) -> Result<
			(u32, RuntimeCall, SignedExtra, GenericTransaction, Weight, TransactionSigned),
			TransactionValidityError,
		> {
			self.mutate_estimate_and_check(Box::new(|_| ()))
		}

		/// Call `check` on the unchecked extrinsic, and `pre_dispatch` on the signed extension.
		fn mutate_estimate_and_check(
			mut self,
			f: Box<dyn FnOnce(&mut GenericTransaction) -> ()>,
		) -> Result<
			(u32, RuntimeCall, SignedExtra, GenericTransaction, Weight, TransactionSigned),
			TransactionValidityError,
		> {
			ExtBuilder::default().build().execute_with(|| self.estimate_gas());
			ExtBuilder::default().build().execute_with(|| {
				f(&mut self.tx);
				let UncheckedExtrinsicBuilder { tx, before_validate, .. } = self.clone();

				// Fund the account.
				let account = Account::default();
				Self::fund_account(&account);

				let signed_transaction =
					account.sign_transaction(tx.clone().try_into_unsigned().unwrap());
				let call = RuntimeCall::Contracts(crate::Call::eth_transact {
					payload: signed_transaction.signed_payload().clone(),
				});

				let uxt: UncheckedExtrinsic = generic::UncheckedExtrinsic::new_bare(call).into();
				let encoded_len = uxt.encoded_size();
				let result: CheckedExtrinsic<_, _, _> = uxt.check(&TestContext {})?;
				let (account_id, extra): (AccountId32, SignedExtra) = match result.format {
					ExtrinsicFormat::Signed(signer, extra) => (signer, extra),
					_ => unreachable!(),
				};

				before_validate.map(|f| f());
				extra.clone().validate_and_prepare(
					RuntimeOrigin::signed(account_id),
					&result.function,
					&result.function.get_dispatch_info(),
					encoded_len,
					0,
				)?;

				Ok((
					encoded_len as u32,
					result.function,
					extra,
					tx,
					self.dry_run.unwrap().weight_required,
					signed_transaction,
				))
			})
		}
	}

	#[test]
	fn check_eth_transact_call_works() {
		let builder = UncheckedExtrinsicBuilder::call_with(H160::from([1u8; 20]));
		let (expected_encoded_len, call, _, tx, weight_required, signed_transaction) =
			builder.check().unwrap();
		let expected_effective_gas_price =
			ExtBuilder::default().build().execute_with(|| Pallet::<Test>::evm_base_fee());

		match call {
			RuntimeCall::Contracts(crate::Call::eth_call::<Test> {
				dest,
				value,
				weight_limit,
				data,
				transaction_encoded,
				effective_gas_price,
				encoded_len,
				..
			}) if dest == tx.to.unwrap() &&
				value == tx.value.unwrap_or_default().as_u64().into() &&
				data == tx.input.to_vec() &&
				transaction_encoded == signed_transaction.signed_payload() &&
				effective_gas_price == expected_effective_gas_price =>
			{
				assert_eq!(encoded_len, expected_encoded_len);
				assert!(
					weight_limit.all_gte(weight_required),
					"Assert failed: weight_limit={weight_limit:?} >= weight_required={weight_required:?}"
				);
			},
			_ => panic!("Call does not match."),
		}
	}

	#[test]
	fn check_eth_transact_instantiate_works() {
		let (expected_code, _) = compile_module("dummy").unwrap();
		let expected_data = vec![];
		let builder = UncheckedExtrinsicBuilder::instantiate_with(
			expected_code.clone(),
			expected_data.clone(),
		);
		let (expected_encoded_len, call, _, tx, weight_required, signed_transaction) =
			builder.check().unwrap();
		let expected_effective_gas_price =
			ExtBuilder::default().build().execute_with(|| Pallet::<Test>::evm_base_fee());
		let expected_value = tx.value.unwrap_or_default().as_u64().into();

		match call {
			RuntimeCall::Contracts(crate::Call::eth_instantiate_with_code::<Test> {
				value,
				weight_limit,
				code,
				data,
				transaction_encoded,
				effective_gas_price,
				encoded_len,
				..
			}) if value == expected_value &&
				code == expected_code &&
				data == expected_data &&
				transaction_encoded == signed_transaction.signed_payload() &&
				effective_gas_price == expected_effective_gas_price =>
			{
				assert_eq!(encoded_len, expected_encoded_len);
				assert!(
					weight_limit.all_gte(weight_required),
					"Assert failed: weight_limit={weight_limit:?} >= weight_required={weight_required:?}"
				);
			},
			_ => panic!("Call does not match."),
		}
	}

	#[test]
	fn check_eth_transact_nonce_works() {
		let builder = UncheckedExtrinsicBuilder::call_with(H160::from([1u8; 20]));

		assert_eq!(
			builder.mutate_estimate_and_check(Box::new(|tx| tx.nonce = Some(1u32.into()))),
			Err(TransactionValidityError::Invalid(InvalidTransaction::Future))
		);

		let builder =
			UncheckedExtrinsicBuilder::call_with(H160::from([1u8; 20])).before_validate(|| {
				<crate::System<Test>>::inc_account_nonce(Account::default().substrate_account());
			});

		assert_eq!(
			builder.check(),
			Err(TransactionValidityError::Invalid(InvalidTransaction::Stale))
		);
	}

	#[test]
	fn check_eth_transact_chain_id_works() {
		let builder = UncheckedExtrinsicBuilder::call_with(H160::from([1u8; 20]));

		assert_eq!(
			builder.mutate_estimate_and_check(Box::new(|tx| tx.chain_id = Some(42.into()))),
			Err(TransactionValidityError::Invalid(InvalidTransaction::Call))
		);
	}

	#[test]
	fn check_instantiate_data() {
		let code: Vec<u8> = polkavm_common::program::BLOB_MAGIC
			.into_iter()
			.chain(b"invalid code".iter().cloned())
			.collect();
		let data = vec![1];

		let builder = UncheckedExtrinsicBuilder::instantiate_with(code.clone(), data.clone());

		// Fail because the tx input fail to get the blob length
		assert_eq!(
			builder.check(),
			Err(TransactionValidityError::Invalid(InvalidTransaction::Call))
		);
	}

	/// An `eth_transact` whose payload is larger than `MAX_TRANSACTION_PAYLOAD_SIZE` is invalid
	/// before its payload is decoded. A payload at the limit passes the size check and is decoded.
	#[test]
	fn check_eth_transact_payload_size() {
		let check = |len: u32| {
			ExtBuilder::default().build().execute_with(|| {
				let call = RuntimeCall::Contracts(crate::Call::eth_transact {
					payload: vec![0u8; len as usize],
				});
				let uxt: UncheckedExtrinsic = generic::UncheckedExtrinsic::new_bare(call).into();
				uxt.check(&TestContext {}).map(|_| ())
			})
		};
		let limit = crate::limits::MAX_TRANSACTION_PAYLOAD_SIZE;

		assert_eq!(
			check(limit + 1),
			Err(TransactionValidityError::Invalid(InvalidTransaction::ExhaustsResources))
		);
		assert_eq!(check(limit), Err(TransactionValidityError::Invalid(InvalidTransaction::Call)));
	}

	/// A dry run of a transaction whose payload is larger than `MAX_TRANSACTION_PAYLOAD_SIZE`
	/// fails with the error its submission is rejected with.
	#[test]
	fn dry_run_eth_transact_payload_size() {
		ExtBuilder::default().build().execute_with(|| {
			let exhausts_resources = |input_len: u32| {
				let result = crate::Pallet::<Test>::dry_run_eth_transact(
					GenericTransaction {
						from: Some(ALICE_ADDR),
						to: Some(BOB_ADDR),
						input: vec![0u8; input_len as usize].into(),
						..Default::default()
					},
					None,
					false,
					None,
				);
				matches!(
					result,
					Err(crate::EthTransactError::Message(msg)) if msg.contains("ExhaustsResources")
				)
			};
			let limit = crate::limits::MAX_TRANSACTION_PAYLOAD_SIZE;

			assert!(exhausts_resources(limit));
			assert!(!exhausts_resources(limit - 1024));
		});
	}

	#[test]
	fn check_transaction_fees() {
		let scenarios: Vec<(_, Box<dyn FnOnce(&mut GenericTransaction)>, _)> = vec![
			(
				"Eth fees too low",
				Box::new(|tx| {
					tx.gas_price = Some(100u64.into());
				}),
				InvalidTransaction::Payment,
			),
			(
				"Gas fees too low",
				Box::new(|tx| {
					tx.gas = Some(tx.gas.unwrap() / 2);
				}),
				InvalidTransaction::Payment,
			),
		];

		for (msg, update_tx, err) in scenarios {
			let res = UncheckedExtrinsicBuilder::call_with(H160::from([1u8; 20]))
				.mutate_estimate_and_check(update_tx);

			assert_eq!(res, Err(TransactionValidityError::Invalid(err)), "{}", msg);
		}
	}

	#[test]
	fn eth_pre_dispatch_weight_matches_check_weight_booking() {
		let builder = UncheckedExtrinsicBuilder::call_with(H160::from([1u8; 20]));
		let (encoded_len, call, _, _, _, signed_transaction) = builder.check().unwrap();

		ExtBuilder::default().build().execute_with(|| {
			let reported =
				Pallet::<Test>::eth_pre_dispatch_weight(signed_transaction.signed_payload())
					.unwrap();
			let info = <Test as Config>::FeeInfo::dispatch_info(&call);
			let expected = frame_system::extrinsic_pre_dispatch_weight::<Test>(
				&<Test as frame_system::Config>::BlockWeights::get(),
				&info,
				encoded_len as usize,
			);

			assert_eq!(reported, expected);
		});
	}

	/// The fee of an eth transaction covers the decode weight, and the gas estimate covers that
	/// fee.
	#[test]
	fn eth_fee_and_pre_dispatch_weight_include_the_decode_weight() {
		ExtrinsicByteWeight::set(Weight::from_parts(1_000, 1));
		let builder = UncheckedExtrinsicBuilder::call_with(H160::from([1u8; 20]));
		let (encoded_len, call, _, _, _, signed_transaction) = builder.check().unwrap();

		ExtBuilder::default().build().execute_with(|| {
			let decode =
				frame_system::Pallet::<Test>::decode_extrinsic_weight(encoded_len as usize);
			assert!(decode.all_gt(Weight::zero()));

			let base_extrinsic = <Test as frame_system::Config>::BlockWeights::get()
				.get(frame_support::dispatch::DispatchClass::Normal)
				.base_extrinsic;
			assert_eq!(
				<Test as Config>::FeeInfo::fixed_fee(encoded_len),
				<Test as Config>::FeeInfo::weight_to_fee(&(base_extrinsic + decode)) +
					<Test as Config>::FeeInfo::length_to_fee(encoded_len),
			);

			let info = <Test as Config>::FeeInfo::dispatch_info(&call);
			let without_decode =
				info.total_weight() + base_extrinsic + Weight::from_parts(0, encoded_len.into());
			assert_eq!(
				Pallet::<Test>::eth_pre_dispatch_weight(signed_transaction.signed_payload())
					.unwrap(),
				without_decode + decode,
			);
		});
	}

	#[test]
	fn check_transaction_tip() {
		let (code, _) = compile_module("dummy").unwrap();
		// create some dummy data to increase the gas fee
		let data = vec![42u8; crate::limits::CALLDATA_BYTES as usize];
		let (_, _, extra, _tx, _gas_required, _) =
			UncheckedExtrinsicBuilder::instantiate_with(code.clone(), data.clone())
				.mutate_estimate_and_check(Box::new(|tx| {
					tx.gas_price = Some(tx.gas_price.unwrap() * 103 / 100);
					log::debug!(target: LOG_TARGET, "Gas price: {:?}", tx.gas_price);
				}))
				.unwrap();

		assert_eq!(U256::from(extra.1.tip()), 0u32.into());
	}

	#[test]
	fn check_runtime_pallets_addr_works() {
		let remark: CallOf<Test> =
			frame_system::Call::remark { remark: b"Hello, world!".to_vec() }.into();

		let builder =
			UncheckedExtrinsicBuilder::call_with(RUNTIME_PALLETS_ADDR).data(remark.encode());
		let (_, call, _, _, _, _) = builder.check().unwrap();

		match call {
			RuntimeCall::Contracts(crate::Call::eth_substrate_call {
				call: inner_call, ..
			}) => {
				assert_eq!(*inner_call, remark.into());
			},
			_ => panic!("Expected the RuntimeCall::Contracts variant, got: {:?}", call),
		}
	}

	#[test]
	fn check_runtime_pallets_addr_rejects_invalid_calls() {
		use frame_support::MAX_EXTRINSIC_DEPTH;
		use sp_runtime::generic::DEFAULT_MAX_CALL_SIZE;

		let check = |data: Vec<u8>| {
			UncheckedExtrinsicBuilder::call_with(RUNTIME_PALLETS_ADDR)
				.data(data)
				.mutate_estimate_and_check(Box::new(|tx| {
					tx.gas = Some(1_000_000_000_000u64.into())
				}))
				.map(|_| ())
		};
		let dry_run = |data: Vec<u8>| {
			ExtBuilder::default().build().execute_with(|| {
				let tx = GenericTransaction {
					from: Some(Account::default().address()),
					chain_id: Some(<Test as Config>::ChainId::get().into()),
					to: Some(RUNTIME_PALLETS_ADDR),
					input: Bytes(data).into(),
					..Default::default()
				};
				Pallet::<Test>::dry_run_eth_transact(tx, None, true, None).is_err()
			})
		};

		// Trailing bytes after a valid call.
		let remark: RuntimeCall = frame_system::Call::<Test>::remark { remark: vec![] }.into();
		let mut data = remark.encode();
		data.push(0);
		assert_eq!(check(data.clone()), Err(InvalidTransaction::Call.into()));
		assert!(dry_run(data));

		// Nested deeper than `MAX_EXTRINSIC_DEPTH`.
		let mut call: RuntimeCall = frame_system::Call::<Test>::remark { remark: vec![] }.into();
		for _ in 0..=MAX_EXTRINSIC_DEPTH {
			call = pallet_utility::Call::<Test>::as_derivative {
				index: 0,
				call: Box::new(call.into()),
			}
			.into();
		}
		let data = call.encode();
		assert_eq!(check(data.clone()), Err(InvalidTransaction::Call.into()));
		assert!(dry_run(data));

		// A batch that decodes to more than `DEFAULT_MAX_CALL_SIZE` bytes.
		let len = DEFAULT_MAX_CALL_SIZE / core::mem::size_of::<RuntimeCall>() + 1;
		let batch: RuntimeCall =
			pallet_utility::Call::<Test>::batch { calls: vec![remark.into(); len] }.into();
		let data = batch.encode();
		assert_eq!(check(data.clone()), Err(InvalidTransaction::Call.into()));
		assert!(dry_run(data));
	}

	/// stable2612's `CachedCall` (#14309): a wrapper keeps a copy of its nested call's bytes, so
	/// decoding a `utility::batch` of `remark(n)` counts the remark's own n, plus its encoded
	/// length, plus a constant (the batch's one-element vector). A plain `remark(n)` counts n.
	/// That copy is real heap held with the call, and the step B C5 decision accepts it as the true
	/// count. Every Quip limit that counts a wrapped call (`UncheckedExtrinsic`'s call decode
	/// limit, `DecodedLength`) sees about twice the payload. This test pins the model, so a change
	/// shows.
	#[test]
	fn a_wrapped_call_counts_its_cached_encoding() {
		let count = |bytes: &[u8]| {
			let mut input = bytes;
			let mut tracker = codec::MemTrackingInput::new(&mut input, usize::MAX);
			let _ = <RuntimeCall as codec::Decode>::decode(&mut tracker).expect("decodes");
			tracker.used_mem()
		};
		let mut constants = Vec::new();
		for n in [0usize, 1_000, 100_000] {
			let remark: RuntimeCall =
				frame_system::Call::<Test>::remark { remark: vec![0u8; n] }.into();
			let batch: RuntimeCall =
				pallet_utility::Call::<Test>::batch { calls: vec![remark.clone().into()] }.into();
			let (remark, batch) = (remark.encode(), batch.encode());
			assert_eq!(count(&remark), n, "a plain remark counts its bytes");
			let wrapped = count(&batch);
			assert!(wrapped >= n + remark.len(), "{wrapped} < {n} + {}", remark.len());
			constants.push(wrapped - n - remark.len());
		}
		assert!(
			constants.windows(2).all(|w| w[0] == w[1]),
			"a batch counts the remark, its encoding and a constant: {constants:?}"
		);
	}

	/// A call to the runtime-pallets address is decoded under `MaxRuntimePalletsCallSize`: a
	/// remark counts its bytes, so at the limit it decodes and one byte over it is refused, by the
	/// decode itself, by the extrinsic's check, and by the dry run (both decode through
	/// `decode_runtime_pallets_call`).
	#[test]
	fn runtime_pallets_call_is_refused_over_its_decode_limit() {
		crate::tests::MaxRuntimePalletsCallSize::set(1024);
		let remark = |n: usize| -> Vec<u8> {
			let call: CallOf<Test> = frame_system::Call::remark { remark: vec![0u8; n] }.into();
			call.encode()
		};
		assert!(crate::evm::decode_runtime_pallets_call::<Test>(&remark(1024)).is_ok());
		assert!(crate::evm::decode_runtime_pallets_call::<Test>(&remark(1025)).is_err());

		let at = UncheckedExtrinsicBuilder::call_with(RUNTIME_PALLETS_ADDR).data(remark(1024));
		assert!(at.clone().check().is_ok());
		// The same transaction, gas estimated at the limit, with one byte more of remark.
		let over = remark(1025);
		assert_eq!(
			at.mutate_estimate_and_check(Box::new(move |tx| tx.input = Bytes(over).into()))
				.err(),
			Some(TransactionValidityError::Invalid(InvalidTransaction::Call))
		);

		ExtBuilder::default().build().execute_with(|| {
			let account = Account::default();
			UncheckedExtrinsicBuilder::fund_account(&account);
			let dry_run = |n: usize| {
				let mut tx = GenericTransaction::default();
				tx.to = Some(RUNTIME_PALLETS_ADDR);
				tx.from = Some(account.address());
				tx.input = Bytes(remark(n)).into();
				crate::Pallet::<Test>::dry_run_eth_transact(tx, None, true, None)
			};
			assert!(dry_run(1024).is_ok(), "{:?}", dry_run(1024));
			match dry_run(1025) {
				// `into_call` refuses it first, as it does in the extrinsic's check.
				Err(EthTransactError::Message(m)) => assert_eq!(m, "Invalid call: Call"),
				other => panic!("the dry run decodes a call over the limit: {other:?}"),
			}
		});
	}

	/// The raw bytes seen in this test is of a deployment transaction from [eip-2470] which publish
	/// a contract at a predicable address on any chain that it's run on. We use these bytes to test
	/// that if we were to run this transaction on pallet-revive that it would run and also produce
	/// a contract at the address described in the EIP.
	///
	/// Note: the linked EIP is not an EIP for Nick's method, it's just an EIP that makes use of
	/// Nick's method.
	///
	/// [eip-2470]: https://eips.ethereum.org/EIPS/eip-2470
	#[test]
	fn contract_deployment_with_nick_method_works() {
		// Arrange
		let raw_transaction_bytes = alloy_core::hex!(
			"0xf9016c8085174876e8008303c4d88080b90154608060405234801561001057600080fd5b50610134806100206000396000f3fe6080604052348015600f57600080fd5b506004361060285760003560e01c80634af63f0214602d575b600080fd5b60cf60048036036040811015604157600080fd5b810190602081018135640100000000811115605b57600080fd5b820183602082011115606c57600080fd5b80359060200191846001830284011164010000000083111715608d57600080fd5b91908080601f016020809104026020016040519081016040528093929190818152602001838380828437600092019190915250929550509135925060eb915050565b604080516001600160a01b039092168252519081900360200190f35b6000818351602085016000f5939250505056fea26469706673582212206b44f8a82cb6b156bfcc3dc6aadd6df4eefd204bc928a4397fd15dacf6d5320564736f6c634300060200331b83247000822470"
		);

		let mut signed_transaction = TransactionSigned::decode(raw_transaction_bytes.as_slice())
			.expect("Invalid raw transaction bytes");
		if let TransactionSigned::TransactionLegacySigned(ref mut legacy_transaction) =
			signed_transaction
		{
			legacy_transaction.transaction_legacy_unsigned.gas =
				U256::from_dec_str("3750815700000").unwrap();
		}
		let generic_transaction = GenericTransaction::from_signed(
			signed_transaction.clone(),
			ExtBuilder::default().build().execute_with(|| Pallet::<Test>::evm_base_fee()),
			None,
		);

		let unchecked_extrinsic_builder = UncheckedExtrinsicBuilder {
			tx: generic_transaction,
			before_validate: None,
			dry_run: None,
		};

		// Act
		let eth_transact_result = unchecked_extrinsic_builder.check();

		// Assert
		let (
			_encoded_len,
			_function,
			_extra,
			generic_transaction,
			_gas_required,
			_signed_transaction,
		) = eth_transact_result.expect("eth_transact failed");
		assert!(
			generic_transaction.chain_id.is_none(),
			"Chain Id in the generic transaction is not None"
		);
	}

	#[test]
	fn check_eth_transact_7702_call_works() {
		let chain_id = U256::from(<Test as Config>::ChainId::get());
		let signer = TestSigner::new(&[0xCC; 32]);
		let auth = signer.sign_authorization(chain_id, H160::from([1u8; 20]), U256::zero());

		let builder =
			UncheckedExtrinsicBuilder::call_with_authorization(H160::from([1u8; 20]), vec![auth]);
		let (expected_encoded_len, call, _, tx, weight_required, _) = builder.check().unwrap();

		match call {
			RuntimeCall::Contracts(crate::Call::eth_call::<Test> {
				dest,
				weight_limit,
				encoded_len,
				authorization_list,
				..
			}) if dest == tx.to.unwrap() => {
				assert_eq!(encoded_len, expected_encoded_len);
				assert_eq!(authorization_list.len(), 1);
				assert!(
					weight_limit.all_gte(weight_required),
					"weight_limit={weight_limit:?} >= weight_required={weight_required:?}"
				);
			},
			_ => panic!("Call does not match."),
		}
	}

	#[test]
	fn check_eth_transact_7702_insufficient_gas() {
		use crate::evm::fees::InfoT;

		let chain_id = U256::from(<Test as Config>::ChainId::get());
		let dest = H160::from([1u8; 20]);
		let auths: Vec<_> = (0..3u8)
			.map(|i| {
				let mut seed = [0u8; 32];
				seed[0] = 0xCC + i;
				TestSigner::new(&seed).sign_authorization(chain_id, dest, U256::zero())
			})
			.collect();
		let num_auths = auths.len() as u128;
		let gas_scale = <Test as Config>::GasScale::get() as u128;
		let auth_cost = Pallet::<Test>::worst_case_delegation_deposit().saturating_mul(num_auths);

		// With estimated gas the transaction is valid
		UncheckedExtrinsicBuilder::call_with_authorization(dest, auths.clone())
			.check()
			.expect("estimated gas should pass validation");

		// Gas covering auth deposits + base transaction overhead is sufficient.
		UncheckedExtrinsicBuilder::call_with_authorization(dest, auths.clone())
			.mutate_estimate_and_check(Box::new(move |tx| {
				let mut call_info = tx
					.clone()
					.into_call::<Test>(CreateCallMode::DryRun)
					.expect("dry run should succeed");
				let base_info = <Test as Config>::FeeInfo::base_dispatch_info(&mut call_info.call);
				let overhead = <Test as Config>::FeeInfo::fixed_fee(call_info.encoded_len as u32) +
					<Test as Config>::FeeInfo::weight_to_fee(&base_info.total_weight());
				let sufficient_gas = 1 + (auth_cost + overhead) / gas_scale;
				tx.gas = Some(U256::from(sufficient_gas));
			}))
			.expect("gas covering auth deposits + overhead should pass");

		// Gas covering only auth deposits (without overhead) is insufficient:
		let res = UncheckedExtrinsicBuilder::call_with_authorization(dest, auths)
			.mutate_estimate_and_check(Box::new(move |tx| {
				let insufficient_gas = auth_cost / gas_scale;
				tx.gas = Some(U256::from(insufficient_gas));
			}));

		assert_eq!(res, Err(TransactionValidityError::Invalid(InvalidTransaction::Payment)));
	}

	/// EIP-7702 spec: an authorization with `nonce >= 2**64` invalidates the *entire*
	/// transaction at validation time (not a per-tuple skip).
	#[test]
	fn check_eth_transact_7702_rejects_oversized_nonce() {
		let chain_id = U256::from(<Test as Config>::ChainId::get());
		let dest = H160::from([1u8; 20]);
		let signer = TestSigner::new(&[0xCC; 32]);
		let auth = signer.sign_authorization(chain_id, dest, U256::zero());

		// nonce = 2^64 — first value that doesn't fit in u64.
		let oversized_nonce = U256::one() << 64;
		let bad_auth = crate::evm::AuthorizationListEntry { nonce: oversized_nonce, ..auth };

		assert_eq!(
			UncheckedExtrinsicBuilder::call_with_authorization(dest, vec![bad_auth]).check(),
			Err(TransactionValidityError::Invalid(InvalidTransaction::Call)),
		);
	}

	/// EIP-7702 spec: an authorization with `y_parity >= 2**8` invalidates the *entire*
	/// transaction at validation time.
	#[test]
	fn check_eth_transact_7702_rejects_oversized_y_parity() {
		let chain_id = U256::from(<Test as Config>::ChainId::get());
		let dest = H160::from([1u8; 20]);
		let signer = TestSigner::new(&[0xCC; 32]);
		let auth = signer.sign_authorization(chain_id, dest, U256::zero());

		// y_parity = 256 — first value that doesn't fit in u8.
		let bad_auth = crate::evm::AuthorizationListEntry { y_parity: U256::from(256u32), ..auth };

		assert_eq!(
			UncheckedExtrinsicBuilder::call_with_authorization(dest, vec![bad_auth]).check(),
			Err(TransactionValidityError::Invalid(InvalidTransaction::Call)),
		);
	}

	/// EIP-7702 spec: a type-0x04 transaction with an empty `authorization_list` is
	/// invalid. This is the boundary case opposite to `invalid_authorization_is_skipped`:
	/// empty list → entire transaction invalidated at validation; individual bad
	/// signature → per-tuple skip (transaction itself still valid).
	#[test]
	fn check_eth_transact_7702_rejects_empty_auth_list() {
		let dest = H160::from([1u8; 20]);
		assert_eq!(
			UncheckedExtrinsicBuilder::call_with_authorization(dest, vec![]).check(),
			Err(TransactionValidityError::Invalid(InvalidTransaction::Call)),
		);
	}

	/// An EIP-7702 transaction targeting `RUNTIME_PALLETS_ADDR` should be rejected
	/// at validation time: that dispatch path resolves to `eth_substrate_call`,
	/// which has no `authorization_list` field, so the auths would otherwise be
	/// silently dropped while the user is still charged the worst-case deposit.
	#[test]
	fn check_eth_transact_7702_rejects_runtime_pallets_addr() {
		let chain_id = U256::from(<Test as Config>::ChainId::get());
		let signer = TestSigner::new(&[0xCC; 32]);
		let auth = signer.sign_authorization(chain_id, H160::from([1u8; 20]), U256::zero());

		let remark: CallOf<Test> =
			frame_system::Call::remark { remark: b"Hello, world!".to_vec() }.into();

		assert_eq!(
			UncheckedExtrinsicBuilder::call_with_authorization(RUNTIME_PALLETS_ADDR, vec![auth])
				.data(remark.encode())
				.check(),
			Err(TransactionValidityError::Invalid(InvalidTransaction::Call)),
		);
	}
}
