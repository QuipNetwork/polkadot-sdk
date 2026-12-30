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

mod block_hash;
mod deposit_payment;
mod eip7702;
mod eth_estimate_gas;
mod migration_pause;
mod pallet_dummy;
mod precompiles;
pub use precompiles::{INoInfo, IWithInfo, NoInfo, WithInfo};
mod pvm;
mod pvm_memory;
mod root_storage_deposit;
mod sol;
mod stipends;
mod storage_layout;

use std::collections::HashMap;

use crate::{
	self as pallet_revive, AccountId32Mapper, AddressMapper, BalanceOf, BalanceWithDust, Call,
	CodeInfoOf, Config, DelegateInfo, ExecOrigin as Origin, ExecReturnValue, GenesisConfig,
	OriginFor, Pallet, PristineCode,
	access_list::AccessListMetrics,
	deposit_payment::PGasDeposit,
	evm::{
		fees::{BlockRatioFee, Info as FeeInfo},
		runtime::{EthExtra, SetWeightLimit},
	},
	genesis::{Account, ContractData},
	mock::MockHandler,
	test_utils::*,
};
use frame_support::{
	DefaultNoBound, assert_ok, derive_impl,
	pallet_prelude::EnsureOrigin,
	parameter_types,
	traits::{
		AsEnsureOriginWithArg, ConstU32, ConstU128, FindAuthor, OriginTrait, StorageVersion,
		tokens::imbalance::ResolveTo,
	},
	weights::{FixedFee, Weight, constants::WEIGHT_REF_TIME_PER_SECOND},
};
use pallet_revive_fixtures::compile_module;
use pallet_transaction_payment::{ChargeTransactionPayment, ConstFeeMultiplier, Multiplier};
use sp_core::{H160, U256};
use sp_keystore::{KeystoreExt, testing::MemoryKeystore};
use sp_runtime::{
	AccountId32, BuildStorage, FixedU128, MultiAddress, MultiSignature, Perbill, Storage,
	generic::Header,
	traits::{BlakeTwo256, Convert, IdentityLookup, One},
};

parameter_types! {
	/// Access-list metrics of the last call.
	pub static LastAccessListMetrics: Option<AccessListMetrics> = None;
}

/// The access-list metrics `operation` recorded.
pub fn access_list_metrics_of(operation: impl FnOnce()) -> AccessListMetrics {
	LastAccessListMetrics::take();
	operation();
	LastAccessListMetrics::take()
		.expect("the operation under test ran a first frame and recorded metrics")
}

pub type Address = MultiAddress<AccountId32, u32>;
pub type Block = sp_runtime::generic::Block<Header<u64, BlakeTwo256>, UncheckedExtrinsic>;
pub type Signature = MultiSignature;
pub type SignedExtra = (
	frame_system::CheckNonce<Test>,
	ChargeTransactionPayment<Test>,
	crate::evm::tx_extension::SetOrigin<Test>,
);
/// The test runtime's decode limit: one byte below the SDK default. It is a distinct limit, so
/// the whole suite runs the pallet's extrinsic wrapper and fee code at a non-default
/// `MAX_CALL_SIZE`, without changing any test's outcome.
pub const MAX_CALL_SIZE: usize = sp_runtime::generic::DEFAULT_MAX_CALL_SIZE - 1;
pub type UncheckedExtrinsic =
	crate::evm::runtime::UncheckedExtrinsic<Address, Signature, EthExtraImpl, MAX_CALL_SIZE>;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct EthExtraImpl;

impl EthExtra for EthExtraImpl {
	type Config = Test;
	type ExtensionV0 = SignedExtra;
	type ExtensionOtherVersions = sp_runtime::traits::InvalidVersion;

	fn get_eth_extension(nonce: u32, tip: BalanceOf<Test>) -> Self::ExtensionV0 {
		(
			frame_system::CheckNonce::from(nonce),
			ChargeTransactionPayment::from(tip),
			crate::evm::tx_extension::SetOrigin::<Test>::new_from_eth_transaction(),
		)
	}
}

/// Helper function to generate a simple dummy EVM contract
/// Returns bytecode that stores a value (42) in memory and returns it
pub(crate) fn dummy_evm_contract() -> Vec<u8> {
	use revm::bytecode::opcode::*;
	vec![PUSH1, 0x2a, PUSH1, 0x00, MSTORE, PUSH1, 0x20, PUSH1, 0x00, RETURN]
}

/// Test keypair for signing EIP-7702 authorizations
pub(crate) struct TestSigner {
	key: k256::ecdsa::SigningKey,
	pub address: H160,
}

impl TestSigner {
	pub fn new(seed: &[u8; 32]) -> Self {
		let key = k256::ecdsa::SigningKey::from_bytes(seed.into()).expect("valid key; qed");
		let address = crate::evm::eip7702::eth_address(&key);
		Self { key, address }
	}

	pub fn sign_authorization(
		&self,
		chain_id: U256,
		address: H160,
		nonce: U256,
	) -> crate::evm::AuthorizationListEntry {
		crate::evm::eip7702::sign_authorization(&self.key, chain_id, address, nonce)
	}
}

frame_support::construct_runtime!(
	pub enum Test
	{
		System: frame_system,
		Balances: pallet_balances,
		Timestamp: pallet_timestamp,
		Utility: pallet_utility,
		Contracts: pallet_revive,
		Proxy: pallet_proxy,
		TransactionPayment: pallet_transaction_payment,
		Assets: pallet_assets,
		AssetsHolder: pallet_assets_holder,
		AssetsFreezer: pallet_assets_freezer,
		Dummy: pallet_dummy
	}
);

#[macro_export]
macro_rules! assert_return_code {
	( $x:expr , $y:expr $(,)? ) => {{
		assert_eq!(u32::from_le_bytes($x.data[..].try_into().unwrap()), $y as u32);
	}};
}

#[macro_export]
macro_rules! assert_refcount {
	( $code_hash:expr , $should:expr $(,)? ) => {{
		let is = crate::CodeInfoOf::<Test>::get($code_hash).map(|m| m.refcount()).unwrap();
		assert_eq!(is, $should);
	}};
}

pub mod test_utils {
	use super::{
		BalanceWithDust, CodeHashLockupDepositPercent, Contracts, DepositPerByte, DepositPerItem,
		RuntimeEvent, RuntimeOrigin, System, Test, U256,
	};
	use crate::{
		AccountInfo, AccountInfoOf, BalanceOf, CodeInfo, CodeInfoOf, Config, ContractInfo, Pallet,
		PristineCode,
		address::AddressMapper,
		evm::{CreateCallMode, GenericTransaction, TYPE_EIP1559, TYPE_EIP7702, fees::InfoT},
		exec::AccountIdOf,
	};
	use codec::{Encode, MaxEncodedLen};
	use frame_support::traits::fungible::{Balanced, InspectHold, Mutate};
	use sp_core::H160;
	use sp_runtime::{DispatchError, traits::Dispatchable};

	pub fn place_contract(address: &AccountIdOf<Test>, code_hash: sp_core::H256) {
		set_balance(address, Contracts::min_balance() * 10);
		<CodeInfoOf<Test>>::insert(code_hash, CodeInfo::new(address.clone()));
		let address =
			<<Test as Config>::AddressMapper as AddressMapper<Test>>::to_address(&address);
		let contract = <ContractInfo<Test>>::new(&address, 0, code_hash).unwrap();
		AccountInfo::<Test>::insert_contract(&address, contract);
	}
	pub fn set_balance(who: &AccountIdOf<Test>, amount: u128) {
		let _ = <Test as Config>::Currency::set_balance(who, amount);
	}
	/// Fund the pallet account. It pays the existential deposit of the accounts that calls by
	/// `Origin::Root` send value to, since Root has no account.
	pub fn fund_pallet_account() {
		set_balance(&Pallet::<Test>::account_id(), 1_000_000_000);
	}
	/// The EVM value of `value` in the native currency plus `dust`.
	pub fn evm_value(value: u128, dust: u32) -> U256 {
		Contracts::convert_native_to_evm(BalanceWithDust::new_unchecked::<Test>(value, dust))
	}
	/// Decode a contract return value into an error string.
	pub fn decode_error(output: &[u8]) -> String {
		use alloy_core::sol_types::SolError;
		alloy_core::sol! { error Error(string); }
		Error::abi_decode_validate(output).unwrap().0
	}
	pub fn get_balance(who: &AccountIdOf<Test>) -> u128 {
		<Test as Config>::Currency::free_balance(who)
	}
	pub fn get_balance_on_hold(
		reason: &<Test as Config>::RuntimeHoldReason,
		who: &AccountIdOf<Test>,
	) -> u128 {
		<Test as Config>::Currency::balance_on_hold(reason.into(), who)
	}
	pub fn get_contract(addr: &H160) -> ContractInfo<Test> {
		get_contract_checked(addr).unwrap()
	}
	pub fn get_contract_checked(addr: &H160) -> Option<ContractInfo<Test>> {
		AccountInfo::<Test>::load_contract(addr)
	}
	pub fn get_code_deposit(code_hash: &sp_core::H256) -> BalanceOf<Test> {
		crate::CodeInfoOf::<Test>::get(code_hash).unwrap().deposit()
	}
	pub fn lockup_deposit(code_hash: &sp_core::H256) -> BalanceOf<Test> {
		CodeHashLockupDepositPercent::get().mul_ceil(get_code_deposit(code_hash)).into()
	}
	pub fn contract_base_deposit(addr: &H160) -> BalanceOf<Test> {
		let contract_info = self::get_contract(&addr);
		let info_size = contract_info.encoded_size() as u128;
		let code_deposit = CodeHashLockupDepositPercent::get()
			.mul_ceil(get_code_deposit(&contract_info.code_hash));
		let deposit = DepositPerByte::get()
			.saturating_mul(info_size)
			.saturating_add(DepositPerItem::get())
			.saturating_add(code_deposit)
			.saturating_add(ContractInfo::<Test>::account_deposit());
		let immutable_size = contract_info.immutable_data_len() as u128;
		if immutable_size > 0 {
			let immutable_deposit = DepositPerByte::get()
				.saturating_mul(immutable_size)
				.saturating_add(DepositPerItem::get());
			deposit.saturating_add(immutable_deposit)
		} else {
			deposit
		}
	}
	pub fn expected_deposit(code_len: usize) -> u128 {
		// For code_info, the deposit for max_encoded_len is taken.
		let code_info_len = CodeInfo::<Test>::max_encoded_len() as u128;
		// Calculate deposit to be reserved.
		// We add 2 storage items: one for code, other for code_info
		DepositPerByte::get().saturating_mul(code_len as u128 + code_info_len) +
			DepositPerItem::get().saturating_mul(2)
	}
	pub fn ensure_stored(code_hash: sp_core::H256) -> usize {
		// Assert that code_info is stored
		assert!(CodeInfoOf::<Test>::contains_key(&code_hash));
		// Assert that contract code is stored, and get its size.
		PristineCode::<Test>::try_get(&code_hash).unwrap().len()
	}
	pub fn u256_bytes(u: u64) -> [u8; 32] {
		let mut buffer = [0u8; 32];
		let bytes = u.to_le_bytes();
		buffer[..8].copy_from_slice(&bytes);
		buffer
	}

	pub fn set_balance_with_dust(address: &H160, value: BalanceWithDust<BalanceOf<Test>>) {
		use frame_support::traits::Currency;
		let ed = <Test as Config>::Currency::minimum_balance();
		let (value, dust) = value.deconstruct();
		let account_id = <Test as Config>::AddressMapper::to_account_id(&address);
		<Test as Config>::Currency::set_balance(&account_id, ed + value);
		if dust > 0 {
			AccountInfoOf::<Test>::mutate(&address, |account| {
				if let Some(account) = account {
					account.dust = dust;
				} else {
					*account = Some(AccountInfo { dust, ..Default::default() });
				}
			});
		}
	}

	/// Returns the error of the first Ethereum transaction that failed, if any.
	pub fn eth_extrinsic_revert() -> Option<DispatchError> {
		System::events().into_iter().find_map(|record| match record.event {
			RuntimeEvent::Contracts(crate::Event::EthExtrinsicRevert { dispatch_error }) => {
				Some(dispatch_error)
			},
			_ => None,
		})
	}

	/// Dispatches the call that a submitted `eth_transact` with `tx` is converted into, with
	/// `tx.from` as the signer, and returns the error the transaction failed with, if any.
	pub fn dispatch_eth_transaction(tx: GenericTransaction) -> Result<(), DispatchError> {
		assert_eq!(eth_extrinsic_revert(), None, "an earlier Ethereum transaction failed");
		let signer = <Test as Config>::AddressMapper::to_account_id(
			&tx.from.expect("the transaction has a sender"),
		);
		let base_fee = Pallet::<Test>::evm_base_fee();
		let tx = GenericTransaction {
			gas_price: Some(base_fee),
			max_fee_per_gas: Some(base_fee),
			chain_id: Some(<Test as Config>::ChainId::get().into()),
			r#type: Some(
				if tx.authorization_list.is_empty() { TYPE_EIP1559 } else { TYPE_EIP7702 }.into(),
			),
			..tx
		};
		// The fee depends on the length of the signed transaction. A placeholder signature has the
		// same length, and only the extrinsic check, which this helper skips, verifies it.
		let transaction_encoded = tx.clone().try_into_unsigned().unwrap().dummy_signed_payload();
		let encoded_len = <Test as Config>::FeeInfo::encoded_len(
			crate::Call::<Test>::eth_transact { payload: transaction_encoded.clone() }.into(),
		);
		let call_info = tx
			.into_call::<Test>(CreateCallMode::ExtrinsicExecution(encoded_len, transaction_encoded))
			.unwrap();
		// A real transaction fills this pot from its gas before the call runs.
		<Test as Config>::FeeInfo::deposit_txfee(<Test as Config>::Currency::issue(
			call_info.tx_fee + call_info.storage_deposit,
		));
		let origin = RuntimeOrigin::from(crate::Origin::<Test>::EthTransaction(signer));
		call_info.call.dispatch(origin).map_err(|error| error.error)?;
		eth_extrinsic_revert().map_or(Ok(()), Err)
	}
}

pub(crate) mod builder {
	use super::Test;
	use crate::{
		Code,
		test_utils::{ALICE, builder::*},
		tests::RuntimeOrigin,
	};
	use sp_core::{H160, H256};

	pub fn bare_instantiate(code: Code) -> BareInstantiateBuilder<Test> {
		BareInstantiateBuilder::<Test>::bare_instantiate(RuntimeOrigin::signed(ALICE), code)
	}

	pub fn bare_call(dest: H160) -> BareCallBuilder<Test> {
		BareCallBuilder::<Test>::bare_call(RuntimeOrigin::signed(ALICE), dest)
	}

	pub fn instantiate_with_code(code: Vec<u8>) -> InstantiateWithCodeBuilder<Test> {
		InstantiateWithCodeBuilder::<Test>::instantiate_with_code(
			RuntimeOrigin::signed(ALICE),
			code,
		)
	}

	pub fn instantiate(code_hash: H256) -> InstantiateBuilder<Test> {
		InstantiateBuilder::<Test>::instantiate(RuntimeOrigin::signed(ALICE), code_hash)
	}

	pub fn call(dest: H160) -> CallBuilder<Test> {
		CallBuilder::<Test>::call(RuntimeOrigin::signed(ALICE), dest)
	}

	pub fn eth_call(dest: H160) -> EthCallBuilder<Test> {
		EthCallBuilder::<Test>::eth_call(crate::Origin::<Test>::EthTransaction(ALICE).into(), dest)
	}

	pub fn eth_instantiate_with_code(code: Vec<u8>) -> EthInstantiateWithCodeBuilder<Test> {
		EthInstantiateWithCodeBuilder::<Test>::eth_instantiate_with_code(
			crate::Origin::<Test>::EthTransaction(ALICE).into(),
			code,
		)
	}
}

impl Test {
	pub fn set_allow_evm_bytecode(allow_evm_bytecode: bool) {
		ALLOW_EVM_BYTECODE.with(|v| *v.borrow_mut() = allow_evm_bytecode);
	}
}

parameter_types! {
	pub BlockWeights: frame_system::limits::BlockWeights =
		frame_system::limits::BlockWeights::simple_max(
			Weight::from_parts(2 * WEIGHT_REF_TIME_PER_SECOND, 10 * 1024 * 1024),
		);
	pub static ExistentialDeposit: u128 = 1;
	// Non-zero, so tests fail when a DB access is not charged.
	pub const TestDbWeight: frame_support::weights::RuntimeDbWeight =
		frame_support::weights::RuntimeDbWeight { read: 100, write: 300 };
	/// Weight per byte of an extrinsic in [`SystemExtensionsWeight`].
	pub static ExtrinsicByteWeight: Weight = Weight::zero();
}

/// Implements the named weight functions with the weights of `()`.
macro_rules! weights_of_unit {
	($($name:ident),* $(,)?) => {
		$(
			fn $name() -> Weight {
				<() as frame_system::ExtensionsWeightInfo>::$name()
			}
		)*
	};
}

/// The weights of `()`, with a decode weight of [`ExtrinsicByteWeight`] per byte of an extrinsic.
pub struct SystemExtensionsWeight;
impl frame_system::ExtensionsWeightInfo for SystemExtensionsWeight {
	weights_of_unit!(
		check_genesis,
		check_mortality_mortal_transaction,
		check_mortality_immortal_transaction,
		check_non_zero_sender,
		check_nonce,
		check_spec_version,
		check_tx_version,
		check_weight,
		weight_reclaim,
	);

	fn decode_extrinsic(l: u32) -> Weight {
		ExtrinsicByteWeight::get().saturating_mul(l.into())
	}
}

#[derive_impl(frame_system::config_preludes::TestDefaultConfig)]
impl frame_system::Config for Test {
	type ExtensionsWeightInfo = SystemExtensionsWeight;
	type Block = Block;
	type BlockWeights = BlockWeights;
	type DbWeight = TestDbWeight;
	type AccountId = AccountId32;
	type Lookup = IdentityLookup<Self::AccountId>;
	type AccountData = pallet_balances::AccountData<u128>;
	type OnNewAccount = crate::AutoMapper<Test>;
	type OnKilledAccount = crate::AutoMapper<Test>;
	type MultiBlockMigrator = OngoingMigration;
}

/// Reports a multi-block migration as running while [`MigrationOngoing`] is set.
pub struct OngoingMigration;

impl frame_support::migrations::MultiStepMigrator for OngoingMigration {
	fn ongoing() -> bool {
		MigrationOngoing::get()
	}

	fn step() -> Weight {
		Weight::zero()
	}
}

#[derive_impl(pallet_balances::config_preludes::TestDefaultConfig)]
impl pallet_balances::Config for Test {
	type Balance = u128;
	type ExistentialDeposit = ExistentialDeposit;
	type ReserveIdentifier = [u8; 8];
	type AccountStore = System;
	type RuntimeHoldReason = RuntimeHoldReason;
	type RuntimeFreezeReason = RuntimeFreezeReason;
}

#[derive_impl(pallet_timestamp::config_preludes::TestDefaultConfig)]
impl pallet_timestamp::Config for Test {}

impl pallet_utility::Config for Test {
	type RuntimeEvent = RuntimeEvent;
	type RuntimeCall = RuntimeCall;
	type PalletsOrigin = OriginCaller;
	type WeightInfo = ();
}

impl pallet_proxy::Config for Test {
	type RuntimeEvent = RuntimeEvent;
	type RuntimeCall = RuntimeCall;
	type Currency = Balances;
	type ProxyType = ();
	type ProxyDepositBase = ConstU128<1>;
	type ProxyDepositFactor = ConstU128<1>;
	type MaxProxies = ConstU32<32>;
	type WeightInfo = ();
	type MaxPending = ConstU32<32>;
	type CallHasher = BlakeTwo256;
	type AnnouncementDepositBase = ConstU128<1>;
	type AnnouncementDepositFactor = ConstU128<1>;
	type BlockNumberProvider = frame_system::Pallet<Test>;
}

parameter_types! {
	pub FeeMultiplier: Multiplier = Multiplier::one();
}

#[derive_impl(pallet_transaction_payment::config_preludes::TestDefaultConfig)]
impl pallet_transaction_payment::Config for Test {
	type OnChargeTransaction = pallet_transaction_payment::FungibleAdapter<Balances, ()>;
	type WeightToFee = BlockRatioFee<2, 1, Self, u128>;
	type LengthToFee = FixedFee<100, <Self as pallet_balances::Config>::Balance>;
	type FeeMultiplierUpdate = ConstFeeMultiplier<FeeMultiplier>;
}

#[derive_impl(pallet_assets::config_preludes::TestDefaultConfig)]
impl pallet_assets::Config for Test {
	type Balance = u128;
	type Currency = Balances;
	type CreateOrigin = AsEnsureOriginWithArg<frame_system::EnsureSigned<AccountId32>>;
	type ForceOrigin = frame_system::EnsureRoot<AccountId32>;
	type Holder = AssetsHolder;
	type Freezer = AssetsFreezer;
	type CallbackHandle = MirrorAssetTransfersCallback;
}

/// The address the logs of [`MirrorAssetTransfersCallback`] are attributed to.
pub const ASSET_TRANSFER_LOG_ADDR: H160 = H160([0xa6; 20]);

/// Mirrors every asset transfer as a log with 32 bytes of data and no topics from
/// [`ASSET_TRANSFER_LOG_ADDR`] while [`MirrorAssetTransfers`] is set, as a runtime's ERC-20
/// `Transfer` mirror does. Paying a storage deposit in PGAS is such a transfer.
pub struct MirrorAssetTransfersCallback;

impl pallet_assets::AssetsCallback<u32, AccountId32, u128> for MirrorAssetTransfersCallback {
	fn transferred(_id: &u32, _from: &AccountId32, _to: &AccountId32, _amount: u128) {
		if MirrorAssetTransfers::get() {
			Pallet::<Test>::emit_contract_log_outside_frame(
				ASSET_TRANSFER_LOG_ADDR,
				Default::default(),
				vec![0u8; 32].try_into().expect("32 bytes are within the LOG limit; qed"),
			);
		}
	}
}

impl pallet_assets_holder::Config for Test {
	type RuntimeHoldReason = RuntimeHoldReason;
	type RuntimeEvent = RuntimeEvent;
}

impl pallet_assets_freezer::Config for Test {
	type RuntimeFreezeReason = RuntimeFreezeReason;
	type RuntimeEvent = RuntimeEvent;
}

/// The PGAS asset id used by the test runtime.
pub const PGAS_ASSET_ID: u32 = 42;

parameter_types! {
	pub const PGasAssetId: u32 = PGAS_ASSET_ID;
	/// 10% of PGAS storage deposits are refunded, the rest is burned so users can't harvest
	/// free PGAS allowance from storage churn.
	pub const PGasRefundPercent: Perbill = Perbill::from_percent(10);
}

impl pallet_dummy::Config for Test {}

parameter_types! {
	pub static DepositPerByte: BalanceOf<Test> = 1;
	pub const DepositPerItem: BalanceOf<Test> = 2;
	pub const CodeHashLockupDepositPercent: Perbill = Perbill::from_percent(30);
	pub static ChainId: u64 = 448;
	pub static GasScale: u32 = crate::config_preludes::GasScale::get();
	pub static MaxRuntimePalletsCallSize: u32 = sp_runtime::generic::DEFAULT_MAX_CALL_SIZE as u32;
}

impl Convert<Weight, BalanceOf<Self>> for Test {
	fn convert(w: Weight) -> BalanceOf<Self> {
		w.ref_time().into()
	}
}

parameter_types! {
	pub static UploadAccount: Option<<Test as frame_system::Config>::AccountId> = None;
	pub static InstantiateAccount: Option<<Test as frame_system::Config>::AccountId> = None;
}

pub struct EnsureAccount<T, A>(core::marker::PhantomData<(T, A)>);
impl<T: Config, A: sp_core::Get<Option<crate::AccountIdOf<T>>>>
	EnsureOrigin<<T as frame_system::Config>::RuntimeOrigin> for EnsureAccount<T, A>
where
	<T as frame_system::Config>::AccountId: From<AccountId32>,
{
	type Success = T::AccountId;

	fn try_origin(o: OriginFor<T>) -> Result<Self::Success, OriginFor<T>> {
		let who = <frame_system::EnsureSigned<_> as EnsureOrigin<_>>::try_origin(o.clone())?;
		if matches!(A::get(), Some(a) if who != a) {
			return Err(o);
		}

		Ok(who)
	}

	#[cfg(feature = "runtime-benchmarks")]
	fn try_successful_origin() -> Result<OriginFor<T>, ()> {
		Err(())
	}
}
parameter_types! {
	pub static AllowEvmBytecode: bool = true;
	pub CheckingAccount: AccountId32 = BOB.clone();
	pub BurnDestination: AccountId32 = AccountId32::new([42u8; 32]);
	pub static DebugFlag: bool = false;
	pub static AutoMapFlag: bool = false;
	pub static MaxOutsideFrameLogsFlag: u32 = 1024;
	pub static MirrorAssetTransfers: bool = false;
	pub static MigrationOngoing: bool = false;
}

impl FindAuthor<<Test as frame_system::Config>::AccountId> for Test {
	fn find_author<'a, I>(_digests: I) -> Option<<Test as frame_system::Config>::AccountId>
	where
		I: 'a + IntoIterator<Item = (frame_support::ConsensusEngineId, &'a [u8])>,
	{
		Some(EVE)
	}
}

#[derive_impl(crate::config_preludes::TestDefaultConfig)]
impl Config for Test {
	type Time = Timestamp;
	type AddressMapper = AccountId32Mapper<Self>;
	type Balance = u128;
	type Currency = Balances;
	type DepositPerByte = DepositPerByte;
	type DepositPerItem = DepositPerItem;
	type DepositPerChildTrieItem = DepositPerItem;
	type AllowEVMBytecode = AllowEvmBytecode;
	type UploadOrigin = EnsureAccount<Self, UploadAccount>;
	type InstantiateOrigin = EnsureAccount<Self, InstantiateAccount>;
	type CodeHashLockupDepositPercent = CodeHashLockupDepositPercent;
	type ChainId = ChainId;
	type GasScale = GasScale;
	type FindAuthor = Test;
	type Precompiles = (precompiles::WithInfo<Self>, precompiles::NoInfo<Self>);
	type FeeInfo = FeeInfo<Address, Signature, EthExtraImpl, MAX_CALL_SIZE>;
	type MaxRuntimePalletsCallSize = MaxRuntimePalletsCallSize;
	type Deposit =
		PGasDeposit<Test, Assets, AssetsHolder, AssetsFreezer, PGasAssetId, PGasRefundPercent>;
	type DebugEnabled = DebugFlag;
	type AutoMap = AutoMapFlag;
	type OnBurn = ResolveTo<BurnDestination, Balances>;
	type MaxOutsideFrameLogs = MaxOutsideFrameLogsFlag;
}

impl TryFrom<RuntimeCall> for Call<Test> {
	type Error = ();

	fn try_from(value: RuntimeCall) -> Result<Self, Self::Error> {
		match value {
			RuntimeCall::Contracts(call) => Ok(call),
			_ => Err(()),
		}
	}
}

impl SetWeightLimit for RuntimeCall {
	fn set_weight_limit(&mut self, new_weight_limit: Weight) -> Weight {
		match self {
			Self::Contracts(
				Call::eth_call { weight_limit, .. } |
				Call::eth_instantiate_with_code { weight_limit, .. },
			) => {
				let old = *weight_limit;
				*weight_limit = new_weight_limit;
				old
			},
			_ => Default::default(),
		}
	}
}

pub struct ExtBuilder {
	existential_deposit: u128,
	storage_version: Option<StorageVersion>,
	code_hashes: Vec<sp_core::H256>,
	genesis_config: Option<crate::GenesisConfig<Test>>,
	genesis_state_overrides: Option<Storage>,
	next_fee_multiplier: Option<FixedU128>,
	pgas_balances: Vec<(AccountId32, u128)>,
	pgas_min_balance: u128,
}

impl Default for ExtBuilder {
	fn default() -> Self {
		Self {
			existential_deposit: ExistentialDeposit::get(),
			storage_version: None,
			code_hashes: vec![],
			genesis_config: Some(crate::GenesisConfig::<Test>::default()),
			genesis_state_overrides: None,
			next_fee_multiplier: None,
			pgas_balances: vec![],
			pgas_min_balance: 1,
		}
	}
}

impl ExtBuilder {
	/// The pallet genesis config to use, or None if you don't want to include it.
	pub fn genesis_config(mut self, config: Option<crate::GenesisConfig<Test>>) -> Self {
		self.genesis_config = config;
		self
	}
	pub fn existential_deposit(mut self, existential_deposit: u128) -> Self {
		self.existential_deposit = existential_deposit;
		self
	}
	pub fn with_code_hashes(mut self, code_hashes: Vec<sp_core::H256>) -> Self {
		self.code_hashes = code_hashes;
		self
	}
	pub fn with_next_fee_multiplier(mut self, next_fee_multiplier: FixedU128) -> Self {
		self.next_fee_multiplier = Some(next_fee_multiplier);
		self
	}
	/// Endow the given accounts with PGAS at genesis. The PGAS asset is always
	/// created; this just seeds initial balances.
	pub fn with_pgas_balances(mut self, balances: Vec<(AccountId32, u128)>) -> Self {
		self.pgas_balances = balances;
		self
	}
	/// Override the PGAS asset's `min_balance` (existential deposit).
	pub fn with_pgas_min_balance(mut self, min_balance: u128) -> Self {
		self.pgas_min_balance = min_balance;
		self
	}
	pub fn set_associated_consts(&self) {
		EXISTENTIAL_DEPOSIT.with(|v| *v.borrow_mut() = self.existential_deposit);
		// A test that lowers the cap would otherwise leave it lowered for every later test sharing
		// the thread.
		MaxOutsideFrameLogsFlag::set(1024);
		MirrorAssetTransfers::set(false);
		MigrationOngoing::set(false);
	}
	pub fn with_genesis_state_overrides(mut self, storage: Storage) -> Self {
		self.genesis_state_overrides = Some(storage);
		self
	}
	pub fn build(self) -> sp_io::TestExternalities {
		sp_tracing::try_init_simple();
		self.set_associated_consts();
		let mut t = self.genesis_state_overrides.unwrap_or_default();

		frame_system::GenesisConfig::<Test>::default()
			.assimilate_storage(&mut t)
			.unwrap();

		let checking_account = Pallet::<Test>::checking_account();

		pallet_balances::GenesisConfig::<Test> {
			balances: vec![(checking_account.clone(), 1_000_000_000_000)],
			..Default::default()
		}
		.assimilate_storage(&mut t)
		.unwrap();

		pallet_assets::GenesisConfig::<Test> {
			assets: vec![(PGAS_ASSET_ID, ALICE, true, self.pgas_min_balance)],
			accounts: self
				.pgas_balances
				.iter()
				.map(|(who, bal)| (PGAS_ASSET_ID, who.clone(), *bal))
				.collect(),
			..Default::default()
		}
		.assimilate_storage(&mut t)
		.unwrap();

		if let Some(multiplier) = self.next_fee_multiplier {
			pallet_transaction_payment::GenesisConfig::<Test> { multiplier, ..Default::default() }
				.assimilate_storage(&mut t)
				.unwrap();
		}

		if let Some(genesis_config) = self.genesis_config {
			genesis_config.assimilate_storage(&mut t).unwrap();
		}
		let mut ext = sp_io::TestExternalities::new(t);
		ext.register_extension(KeystoreExt::new(MemoryKeystore::new()));
		ext.execute_with(|| {
			use frame_support::traits::OnGenesis;

			Pallet::<Test>::on_genesis();
			if let Some(storage_version) = self.storage_version {
				storage_version.put::<Pallet<Test>>();
			}
			System::set_block_number(1)
		});
		ext.execute_with(|| {
			for code_hash in self.code_hashes {
				CodeInfoOf::<Test>::insert(code_hash, crate::CodeInfo::new(ALICE));
			}
		});
		ext.execute_with(|| {
			assert_ok!(Pallet::<Test>::map_account(RuntimeOrigin::signed(checking_account)));
		});
		ext
	}
}

fn initialize_block(number: u64) {
	System::reset_events();
	System::initialize(&number, &[0u8; 32].into(), &Default::default());
}

impl Default for Origin<Test> {
	fn default() -> Self {
		Self::Signed(ALICE)
	}
}

/// Dummy EVM bytecode for mocked addresses.
/// This is minimal EVM bytecode (JUMPDEST; STOP) that terminates successfully. It is never
/// executed; its bytes are non-zero so that tests can tell it apart from zero padding.
pub const MOCK_CODE: [u8; 2] = [0x5B, 0x00];

/// A mock handler implementation for testing purposes.
#[derive(DefaultNoBound)]
pub struct MockHandlerImpl<T: crate::pallet::Config> {
	// Always return this caller if set.
	mock_caller: Option<H160>,
	// Map of callee address to mocked call return value.
	mock_call: HashMap<H160, ExecReturnValue>,
	// Map of input data to mocked delegated caller info.
	mock_delegate_caller: HashMap<Vec<u8>, DelegateInfo<T>>,
}

impl<T: crate::pallet::Config> MockHandler<T> for MockHandlerImpl<T> {
	fn mock_caller(&self, _frames_len: usize) -> Option<OriginFor<T>> {
		self.mock_caller.as_ref().map(|mock_caller| {
			OriginFor::<T>::signed(T::AddressMapper::to_fallback_account_id(mock_caller))
		})
	}

	fn mock_call(
		&self,
		_callee: H160,
		_call_data: &[u8],
		_value_transferred: U256,
	) -> Option<ExecReturnValue> {
		self.mock_call.get(&_callee).cloned()
	}

	fn mock_delegated_caller(&self, _dest: H160, input_data: &[u8]) -> Option<DelegateInfo<T>> {
		self.mock_delegate_caller.get(&input_data.to_vec()).cloned()
	}

	fn mocked_code(&self, address: H160) -> Option<&[u8]> {
		if self.mock_call.contains_key(&address) { Some(&MOCK_CODE) } else { None }
	}
}

/// The genesis config places an EOA and two contracts, one of them listed twice. Every contract
/// account takes the references of the pallet once, and every contract answers a call.
#[test]
fn ext_builder_with_genesis_config_works() {
	let pvm_contract = Account {
		address: crate::H160::repeat_byte(0x42),
		balance: U256::from(100_000_100),
		nonce: 42,
		contract_data: Some(ContractData {
			code: compile_module("dummy").unwrap().0.into(),
			storage: [([1u8; 32].into(), [2u8; 32].into())].into_iter().collect(),
		}),
	};

	let evm_contract = Account {
		address: crate::H160::repeat_byte(0x43),
		balance: U256::from(1_000_00_100),
		nonce: 43,
		contract_data: Some(ContractData {
			code: vec![
				revm::bytecode::opcode::PUSH1,
				0x00,
				revm::bytecode::opcode::PUSH1,
				0x00,
				revm::bytecode::opcode::RETURN,
			]
			.into(),
			storage: [([3u8; 32].into(), [4u8; 32].into())].into_iter().collect(),
		}),
	};

	let eoa =
		Account { address: ALICE_ADDR, balance: U256::from(100), nonce: 44, contract_data: None };

	let config = GenesisConfig::<Test> {
		mapped_accounts: vec![EVE],
		accounts: vec![
			eoa.clone(),
			pvm_contract.clone(),
			evm_contract.clone(),
			pvm_contract.clone(),
		],
		..Default::default()
	};

	// Genesis serialization works
	let json = serde_json::to_string(&config).unwrap();
	assert_eq!(config, serde_json::from_str::<GenesisConfig<Test>>(&json).unwrap());

	ExtBuilder::default().genesis_config(Some(config)).build().execute_with(|| {
		// account is mapped
		assert!(<Test as Config>::AddressMapper::is_mapped(&EVE));

		// EOA is created
		assert_eq!(Pallet::<Test>::evm_balance(&eoa.address), eoa.balance);

		// Contract is created
		for contract in [pvm_contract, evm_contract] {
			let contract_data = contract.contract_data.unwrap();
			let contract_info = test_utils::get_contract(&contract.address);

			let account = <Test as Config>::AddressMapper::to_account_id(&contract.address);
			assert!(System::account_exists(&account));
			assert_eq!(
				(System::providers(&account), System::consumers(&account)),
				(2, 1),
				"the balance and the pallet provide, the pallet consumes, once per address",
			);

			assert_eq!(
				PristineCode::<Test>::get(&contract_info.code_hash).unwrap(),
				contract_data.code.0
			);
			assert_eq!(Pallet::<Test>::evm_nonce(&contract.address), contract.nonce);
			assert_eq!(Pallet::<Test>::evm_balance(&contract.address), contract.balance);

			for (key, value) in contract_data.storage.iter() {
				assert_eq!(
					Pallet::<Test>::get_storage(contract.address, key.0),
					Ok(Some(value.0.to_vec()))
				);
			}

			// Check that we can call contract created at genesis
			let result = builder::bare_call(contract.address).build_and_unwrap_result();
			assert!(!result.did_revert());
		}
	});
}

#[test]
fn tracing_a_log_emitted_outside_a_call_frame_does_not_panic() {
	use crate::{evm::CallTracer, tracing::trace};
	use sp_core::H256;

	ExtBuilder::default().build().execute_with(|| {
		// `with_logs` is enabled by the default config, so the log path is exercised.
		let mut tracer = CallTracer::new(Default::default());

		// A runtime component (e.g. the pallet-assets ERC-20 log mirror) emits a contract log
		// during a plain extrinsic, with no contract call frame ever entered. The call tracer
		// must tolerate the empty stack rather than panic.
		trace(&mut tracer, || {
			Pallet::<Test>::emit_contract_log_outside_frame(
				H160::from_low_u64_be(0x1234),
				vec![H256::repeat_byte(0x11)].try_into().unwrap(),
				vec![1, 2, 3].try_into().unwrap(),
			);
		});

		// No frame was entered, so there is no top-level call to collect.
		assert!(tracer.collect_trace().is_none());
	});
}

#[test]
fn logs_emitted_outside_a_call_frame_land_in_the_block_bloom() {
	use crate::{
		EthereumBlock,
		evm::{HashesOrTransactionInfos, block_hash::LogsBloom},
	};
	use frame_support::traits::Hooks;
	use sp_core::H256;
	use sp_crypto_hashing::keccak_256;

	ExtBuilder::default().build().execute_with(|| {
		let contract = H160::from_low_u64_be(0x1234);
		let topic = H256::repeat_byte(0x11);

		// No ethereum transaction this block: a runtime component mirrors a balance change as a
		// log, outside any ethereum call frame.
		Pallet::<Test>::emit_contract_log_outside_frame(
			contract,
			vec![topic].try_into().unwrap(),
			vec![1, 2, 3].try_into().unwrap(),
		);

		Pallet::<Test>::on_finalize(1);

		// The synthetic transaction carries the one log.
		assert_eq!(
			Pallet::<Test>::eth_synthetic_transaction().map(|s| s.log_event_indices.len()),
			Some(1)
		);

		let block = EthereumBlock::<Test>::get();

		// A single synthetic transaction now carries the log.
		let hashes = match block.transactions {
			HashesOrTransactionInfos::Hashes(hashes) => hashes,
			_ => panic!("expected transaction hashes"),
		};
		assert_eq!(hashes.len(), 1);

		// The committed block bloom equals the log's bloom — i.e. the outside-of-frame log made it
		// into the block's `logs_bloom`, which is the whole point.
		let mut expected = LogsBloom::new();
		expected.accrue_log(&contract, &[topic]);
		assert_ne!(expected.bloom, [0u8; 256]);
		assert_eq!(block.logs_bloom.0, expected.bloom);

		// End-to-end contract with eth-rpc: the synthetic transaction hash the runtime committed
		// must equal the hash eth-rpc reconstructs. eth-rpc rebuilds the bytes with the shared
		// `synthetic_log_transaction(block_number, chain_id)`, so recompute it here and assert the
		// committed `block.transactions` entry matches. Guards the emit path (nonce = block number,
		// chain id, trie ordering) against the reconstructor.
		let chain_id = <Test as crate::Config>::ChainId::get();
		let reconstructed =
			crate::evm::synthetic_log_transaction(U256::from(1), U256::from(chain_id));
		assert_eq!(hashes[0], H256(keccak_256(&reconstructed)));
	});
}

#[test]
fn logs_emitted_outside_a_call_frame_drain_in_emission_order() {
	use crate::{
		EthBlockBuilderIR, EthereumBlock, ReceiptGasInfo,
		evm::{
			HashesOrTransactionInfos,
			block_hash::{AccumulateReceipt, EthereumBlockBuilder},
		},
	};
	use frame_support::traits::Hooks;
	use sp_core::H256;

	let contracts =
		[H160::from_low_u64_be(0xA1), H160::from_low_u64_be(0xA2), H160::from_low_u64_be(0xA3)];
	let topics = [H256::repeat_byte(0x11), H256::repeat_byte(0x22), H256::repeat_byte(0x33)];

	let data = vec![1u8, 2, 3];

	// The root a block carrying one synthetic transaction must have, with the logs accumulated in
	// the given order. The bloom cannot stand in for this — it only ORs bits, so it is blind to
	// order — but `receipts_root` covers the receipt's RLP log list, which is a sequence.
	let expected_root = |order: [usize; 3]| {
		ExtBuilder::default().build().execute_with(|| {
			let mut receipt = AccumulateReceipt::new();
			for i in order {
				receipt.add_log(&contracts[i], &data, &[topics[i]]);
			}

			let mut builder =
				EthereumBlockBuilder::<Test>::from_ir(EthBlockBuilderIR::<Test>::get());
			builder.process_transaction(
				crate::evm::synthetic_log_transaction(
					U256::from(1),
					U256::from(<Test as crate::Config>::ChainId::get()),
				),
				true,
				ReceiptGasInfo { gas_used: U256::zero(), effective_gas_price: U256::zero() },
				receipt.encoding,
				receipt.bloom,
			);

			builder.build_block(1).0.receipts_root
		})
	};

	// Emit the three logs in the given order and return what the block commits to them.
	let commit_in_order = |order: [usize; 3]| {
		ExtBuilder::default().build().execute_with(|| {
			for i in order {
				Pallet::<Test>::emit_contract_log_outside_frame(
					contracts[i],
					vec![topics[i]].try_into().unwrap(),
					data.clone().try_into().unwrap(),
				);
			}

			Pallet::<Test>::on_finalize(1);

			let block = EthereumBlock::<Test>::get();
			let hashes = match block.transactions {
				HashesOrTransactionInfos::Hashes(hashes) => hashes,
				_ => panic!("expected transaction hashes"),
			};
			assert_eq!(hashes.len(), 1, "all three logs share one synthetic transaction");

			block.receipts_root
		})
	};

	// The expectation discriminates order at all, so the equality below is not vacuous.
	assert_ne!(expected_root([0, 1, 2]), expected_root([2, 1, 0]));

	// Emission order is the order the block commits to, which is what a client recomputing the
	// root from the served logs assumes.
	assert_eq!(commit_in_order([0, 1, 2]), expected_root([0, 1, 2]));
}

// What each runtime API version hands an eth-rpc for a block with one ethereum transaction and
// one mirrored log, assembled from storage the way `eth_block_versioned` and
// `eth_receipt_data_versioned` do.
fn block_and_receipt_data_as_served() -> (
	Vec<sp_core::H256>,
	pallet_revive_types::runtime_api::ReceiptDataOutputPayloadV1,
	pallet_revive_types::runtime_api::ReceiptDataOutputPayloadV2,
) {
	use crate::{
		ReceiptGasInfo,
		evm::block_storage,
		runtime_api::{BlockOutputPayload, ReceiptDataOutputPayload},
	};
	use frame_support::traits::Hooks;
	use pallet_revive_types::runtime_api::{
		BlockOutputPayloadV1, HashesOrTransactionInfosV1, ReceiptDataOutputPayloadV1,
	};
	use sp_core::H256;

	block_storage::process_transaction::<Test>(
		vec![0xde, 0xad, 0xbe, 0xef],
		true,
		ReceiptGasInfo { gas_used: U256::from(21_000), effective_gas_price: U256::one() },
	);
	Pallet::<Test>::emit_contract_log_outside_frame(
		H160::from_low_u64_be(0xA1),
		vec![H256::repeat_byte(0x11)].try_into().unwrap(),
		vec![1u8].try_into().unwrap(),
	);
	Pallet::<Test>::on_finalize(1);

	let block =
		BlockOutputPayloadV1::from(BlockOutputPayload { block: Pallet::<Test>::eth_block() });
	let hashes = match block.block.transactions {
		HashesOrTransactionInfosV1::Hashes(hashes) => hashes,
		_ => panic!("the runtime commits transaction hashes"),
	};
	let receipt_data = || ReceiptDataOutputPayload {
		receipt_data: Pallet::<Test>::eth_receipt_data(),
		synthetic: Pallet::<Test>::eth_synthetic_transaction(),
	};
	(hashes, ReceiptDataOutputPayloadV1::from(receipt_data()), receipt_data().into())
}

fn synthetic_transaction_hash(block_number: u64) -> sp_core::H256 {
	sp_core::H256(sp_crypto_hashing::keccak_256(&crate::evm::synthetic_log_transaction(
		U256::from(block_number),
		U256::from(<Test as crate::Config>::ChainId::get()),
	)))
}

// The transaction list is the one the header commits to in every version. An eth-rpc on receipt
// data V1 therefore lists the synthetic transaction's hash without a receipt entry for it, which
// is why the buffer stays off until every eth-rpc reads V2. V2 pairs the list up.
#[test]
fn eth_block_lists_the_synthetic_transaction_in_every_version() {
	ExtBuilder::default().build().execute_with(|| {
		let (hashes, v1, v2) = block_and_receipt_data_as_served();

		assert_eq!(hashes.len(), 2);
		assert_eq!(hashes[1], synthetic_transaction_hash(1), "the trailing hash is synthetic");

		assert_eq!(v1.receipt_data.len(), 1, "V1 has a receipt entry per ethereum transaction");

		assert_eq!(v2.receipt_data.len(), 1);
		assert!(v2.synthetic.is_some(), "V2 reports the synthetic transaction's entry apart");
	});
}

// With the buffer off, the rollout state until every eth-rpc reads receipt data V2, a mirrored
// log leaves no trace in the block: every version lists one hash per receipt entry, and a V2
// reader of such a block, or of any block from before the buffer was turned on, finds no
// synthetic transaction to serve.
#[test]
fn eth_block_and_receipt_data_pair_up_in_every_version_while_the_buffer_is_off() {
	ExtBuilder::default().build().execute_with(|| {
		MaxOutsideFrameLogsFlag::set(0);

		let (hashes, v1, v2) = block_and_receipt_data_as_served();

		assert_eq!(hashes.len(), 1);
		assert_eq!(v1.receipt_data.len(), 1);
		assert_eq!(v2.receipt_data.len(), 1);
		assert!(v2.synthetic.is_none());
	});
}

#[test]
fn outside_of_frame_logs_past_the_cap_stay_substrate_only() {
	use crate::evm::block_hash::LogsBloom;
	use frame_support::traits::Hooks;
	use sp_core::H256;

	let emit = |byte: u8| {
		Pallet::<Test>::emit_contract_log_outside_frame(
			H160::from_low_u64_be(byte.into()),
			vec![H256::repeat_byte(byte)].try_into().unwrap(),
			vec![byte].try_into().unwrap(),
		)
	};

	ExtBuilder::default().build().execute_with(|| {
		MaxOutsideFrameLogsFlag::set(2);

		emit(1);
		emit(2);

		// Past the cap the log misses the block's bloom, but it is still an event: dropping it
		// outright would lose a `LOG` whose frame reported success.
		let events_before = System::events().len();
		emit(3);
		assert_eq!(System::events().len(), events_before + 1, "it is still deposited");

		Pallet::<Test>::on_finalize(1);

		let synthetic = Pallet::<Test>::eth_synthetic_transaction().expect("two logs fitted");
		assert_eq!(synthetic.log_event_indices.len(), 2, "the buffer does not grow past the cap");

		// The logs that did fit are what the block commits to, and nothing else.
		let mut fitted = LogsBloom::new();
		for byte in 1..=2u8 {
			fitted.accrue_log(&H160::from_low_u64_be(byte.into()), &[H256::repeat_byte(byte)]);
		}
		assert_eq!(Pallet::<Test>::eth_block().logs_bloom.0, fitted.bloom);
	});
}

// A zero cap turns the buffer off, which is how a runtime opts out: logs emitted outside an
// ethereum transaction stay substrate-only, as they were before the buffer existed.
#[test]
fn a_zero_cap_turns_the_outside_of_frame_log_buffer_off() {
	use frame_support::traits::Hooks;
	use sp_core::H256;

	ExtBuilder::default().build().execute_with(|| {
		MaxOutsideFrameLogsFlag::set(0);

		let events_before = System::events().len();
		Pallet::<Test>::emit_contract_log_outside_frame(
			H160::from_low_u64_be(1),
			vec![H256::repeat_byte(1)].try_into().unwrap(),
			vec![1].try_into().unwrap(),
		);
		assert_eq!(System::events().len(), events_before + 1, "the event still fires");

		Pallet::<Test>::on_finalize(1);

		assert!(Pallet::<Test>::eth_synthetic_transaction().is_none(), "nothing was buffered");
		assert_eq!(Pallet::<Test>::eth_block().transactions.len(), 0);
	});
}

// Capacity only: the buffer takes as many logs as the cap allows, so the cap, not the storage
// layout, is its ceiling. Whether a block can admit enough logs to reach a runtime's cap is that
// runtime's test to make, against its block limits.
#[test]
fn the_buffer_holds_as_many_outside_of_frame_logs_as_the_cap_allows() {
	use frame_support::traits::Hooks;
	use sp_core::H256;

	const LOGS: u32 = 10_000;

	ExtBuilder::default().build().execute_with(|| {
		MaxOutsideFrameLogsFlag::set(LOGS);

		for i in 0..LOGS {
			Pallet::<Test>::emit_contract_log_outside_frame(
				H160::from_low_u64_be(i.into()),
				vec![H256::from_low_u64_be(i.into())].try_into().unwrap(),
				i.to_be_bytes().to_vec().try_into().unwrap(),
			);
		}
		Pallet::<Test>::on_finalize(1);

		let synthetic =
			Pallet::<Test>::eth_synthetic_transaction().expect("one synthetic transaction");
		assert_eq!(synthetic.log_event_indices.len(), LOGS as usize, "and every log is in it");
	});
}

// The drain reads the buffer back as one value, so the trie nodes it touches do not depend on how
// many logs were buffered. That is what the `outside_frame_log` benchmark prices: one key per log
// would add a leaf per log, and the per-key proof overhead the benchmark adds for each would price
// the drain out of the block long before the logs' own bytes do.
#[test]
fn draining_outside_of_frame_logs_reads_a_fixed_number_of_trie_nodes() {
	use frame_support::traits::Hooks;
	use sp_core::H256;

	let trie_nodes_read = |logs: u32| {
		let mut ext = ExtBuilder::default().build();
		ext.execute_with(|| {
			MaxOutsideFrameLogsFlag::set(logs);
			for i in 0..logs {
				Pallet::<Test>::emit_contract_log_outside_frame(
					H160::from_low_u64_be(i.into()),
					vec![H256::from_low_u64_be(i.into())].try_into().unwrap(),
					vec![1, 2, 3].try_into().unwrap(),
				);
			}
		});
		// As in the benchmark, the buffered logs are committed state by the time the drain runs,
		// so whatever it reads is in the proof.
		ext.commit_all().expect("no open transactions");
		let (_, proof) = ext.execute_and_prove(|| Pallet::<Test>::on_finalize(1));
		proof.len()
	};

	assert_eq!(
		trie_nodes_read(1),
		trie_nodes_read(1_000),
		"the drain's storage proof must not grow with the number of buffered logs"
	);
}

// A contract frame outside an ethereum transaction does not feed the buffer: a buffered log's drain
// is charged to the block, not to the frame, so one frame could fill the cap and drop every
// mirrored balance change behind it. Its log stays a substrate-only event.
#[test]
fn contract_logs_outside_an_ethereum_transaction_do_not_reach_the_buffer() {
	use crate::{Code, test_utils::builder::Contract};
	use codec::Encode;
	use frame_support::traits::{Hooks, fungible::Mutate};

	let (binary, _code_hash) = compile_module("event_size").unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(binary)).build_and_unwrap_contract();

		builder::bare_call(addr).data(32u32.encode()).build_and_unwrap_result();

		Pallet::<Test>::on_finalize(1);
		assert!(Pallet::<Test>::eth_synthetic_transaction().is_none(), "the log is not buffered");
		assert!(
			System::events().iter().any(|record| matches!(
				&record.event,
				RuntimeEvent::Contracts(crate::Event::ContractEmitted { contract, .. })
					if *contract == addr
			)),
			"but it is still deposited"
		);
	});
}

// The serving layer picks the buffered logs out of the block's `ContractEmitted` events by the
// indices the synthetic transaction reports, so they must point at exactly those events and not at
// a contract log that shares the block.
#[test]
fn synthetic_transaction_reports_the_event_of_each_buffered_log() {
	use crate::{Code, test_utils::builder::Contract};
	use codec::Encode;
	use frame_support::traits::{Hooks, fungible::Mutate};
	use sp_core::H256;

	let (binary, _code_hash) = compile_module("event_size").unwrap();
	ExtBuilder::default().build().execute_with(|| {
		let _ = <Test as Config>::Currency::set_balance(&ALICE, 1_000_000);
		let Contract { addr, .. } =
			builder::bare_instantiate(Code::Upload(binary)).build_and_unwrap_contract();

		// A contract log that stays substrate-only, then a mirror that is buffered.
		builder::bare_call(addr).data(32u32.encode()).build_and_unwrap_result();
		let mirror = H160::from_low_u64_be(0xa5);
		Pallet::<Test>::emit_contract_log_outside_frame(
			mirror,
			vec![H256::repeat_byte(0x11)].try_into().unwrap(),
			vec![].try_into().unwrap(),
		);
		Pallet::<Test>::on_finalize(1);

		let events = System::events();
		let event_index_of_log_by = |contract: H160| {
			events
				.iter()
				.position(|record| {
					matches!(
						&record.event,
						RuntimeEvent::Contracts(crate::Event::ContractEmitted { contract: c, .. })
							if *c == contract
					)
				})
				.expect("deposited") as u32
		};
		let synthetic =
			Pallet::<Test>::eth_synthetic_transaction().expect("the mirror is buffered");
		assert_eq!(synthetic.log_event_indices, vec![event_index_of_log_by(mirror)]);
		assert_ne!(event_index_of_log_by(addr), event_index_of_log_by(mirror));
	});
}

// A log emitted after the block's drain, from an `on_finalize` ordered after this pallet's, is not
// buffered: committed a block late, its event index would point at an unrelated event. A log from
// an `on_initialize` ordered before this pallet's, as the message queue's is on Asset Hub, comes
// before the drain and is committed.
#[test]
fn a_log_emitted_after_the_drain_stays_substrate_only() {
	use crate::evm::block_hash::LogsBloom;
	use frame_support::traits::Hooks;
	use sp_core::H256;

	let emit = |byte: u8| {
		Pallet::<Test>::emit_contract_log_outside_frame(
			H160::repeat_byte(byte),
			vec![H256::repeat_byte(byte)].try_into().unwrap(),
			vec![].try_into().unwrap(),
		)
	};
	ExtBuilder::default().build().execute_with(|| {
		Pallet::<Test>::on_finalize(1);
		emit(1);

		System::set_block_number(2);
		emit(2);
		Pallet::<Test>::on_initialize(2);
		Pallet::<Test>::on_finalize(2);

		let synthetic =
			Pallet::<Test>::eth_synthetic_transaction().expect("the early log is committed");
		assert_eq!(synthetic.log_event_indices.len(), 1, "and it is the only one");
		let mut early = LogsBloom::new();
		early.accrue_log(&H160::repeat_byte(2), &[H256::repeat_byte(2)]);
		assert_eq!(Pallet::<Test>::eth_block().logs_bloom.0, early.bloom, "the late log is not");
	});
}

// The cap's bound rests on buffering a log registering at least its encoded bytes as proof size,
// whatever the drain benchmark's marginals come to for that shape. The ref time is the drain's
// share for the log's topic count and data length, so each topic adds the per-topic marginal of
// `outside_frame_log_topics`, which covers the bloom's hash of the topic on top of its bytes.
#[test]
fn buffering_a_log_registers_at_least_its_encoded_bytes() {
	use crate::{
		WeightInfo, evm::block_hash::OutsideFrameLog, limits::NUM_EVENT_TOPICS,
		weightinfo_extension::OnFinalizeBlockParts,
	};
	use codec::Encode;
	use frame_support::dispatch::DispatchClass;
	use sp_core::H256;

	let registered_by = |contract: H160, topics: Vec<H256>, data: Vec<u8>| {
		let before = *frame_system::BlockWeight::<Test>::get().get(DispatchClass::Normal);
		Pallet::<Test>::emit_contract_log_outside_frame(
			contract,
			topics.clone().try_into().unwrap(),
			data.clone().try_into().unwrap(),
		);
		let after = *frame_system::BlockWeight::<Test>::get().get(DispatchClass::Normal);
		let entry = OutsideFrameLog { event_index: 0, contract, topics, data };
		(after.saturating_sub(before), u64::try_from(entry.encoded_size()).unwrap())
	};

	ExtBuilder::default().build().execute_with(|| {
		// The first log also registers the synthetic transaction's `on_finalize` share; absorb
		// it here.
		registered_by(H160::repeat_byte(1), vec![H256::repeat_byte(1)], vec![]);

		let max_topics = usize::try_from(NUM_EVENT_TOPICS).unwrap();
		let shapes = [
			(vec![H256::repeat_byte(2); max_topics], vec![0u8; 64]),
			(vec![H256::repeat_byte(3)], vec![0u8; 32]),
			(vec![], vec![]),
		];
		for (contract, (topics, data)) in (4u8..).zip(shapes) {
			let num_topics = u32::try_from(topics.len()).unwrap();
			let data_len = u32::try_from(data.len()).unwrap();
			let (registered, entry_bytes) =
				registered_by(H160::repeat_byte(contract), topics, data);
			let marginal =
				<Test as Config>::WeightInfo::per_outside_frame_log(num_topics, data_len);
			assert!(entry_bytes > 0);
			assert!(registered.proof_size() >= entry_bytes, "contract {contract}");
			assert_eq!(
				registered.proof_size(),
				marginal.proof_size().max(entry_bytes),
				"contract {contract}"
			);
			assert_eq!(registered.ref_time(), marginal.ref_time(), "contract {contract}");
		}

		let per_topic = <Test as Config>::WeightInfo::outside_frame_log_topics(1)
			.saturating_sub(<Test as Config>::WeightInfo::outside_frame_log_topics(0))
			.ref_time();
		assert!(per_topic > 0);
		let data = vec![0u8; 64];
		let (with_topics, _) = registered_by(
			H160::repeat_byte(8),
			vec![H256::repeat_byte(8); max_topics],
			data.clone(),
		);
		let (without_topics, _) = registered_by(H160::repeat_byte(9), vec![], data);
		assert!(
			with_topics.ref_time() >=
				without_topics
					.ref_time()
					.saturating_add(u64::from(NUM_EVENT_TOPICS).saturating_mul(per_topic))
		);
	});
}

#[test]
fn tracing_a_log_emitted_inside_a_call_frame_attaches_to_it() {
	use crate::{evm::CallTracer, tracing::Tracing};
	use sp_core::H256;

	let mut tracer = CallTracer::new(Default::default());
	let contract = H160::from_low_u64_be(0x1234);
	let topics = vec![H256::repeat_byte(0x11)];
	let data = vec![1u8, 2, 3];

	// Enter a call frame (as a contract call would), emit a `LOG` inside it, then exit.
	tracer.enter_child_span(ALICE_ADDR, contract, None, false, false, U256::zero(), &[], 0);
	tracer.log_event(contract, &topics, &data, 7);
	tracer.exit_child_span(&ExecReturnValue::default(), 0, Weight::zero());

	let trace = tracer.collect_trace().expect("a frame was entered");
	assert_eq!(trace.logs.len(), 1, "the log must attach to the active frame exactly once");
	assert_eq!(trace.logs[0].address, contract);
	assert_eq!(trace.logs[0].topics, topics);
	assert_eq!(trace.logs[0].data, data.into());
	assert_eq!(trace.logs[0].index, 7);
}
