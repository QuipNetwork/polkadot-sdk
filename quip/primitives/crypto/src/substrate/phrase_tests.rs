//! Secret URIs and recovery phrases under pqhybridsign 0.2.0.
//!
//! A phrase derives the classical half as the Substrate account of the same
//! secret URI, and the post-quantum half as a QUIP HD leaf. A raw root seed
//! keeps the library's HKDF split and hard junctions.

use pqhybridsign::mnemonic::{self, HybridSuite};
use sp_core::{
	crypto::{SecretStringError, DEV_PHRASE},
	ed25519, sr25519, Pair as _,
};

use super::{ed25519_fndsa512, ed25519_mldsa44, sr25519_fndsa512, sr25519_mldsa44};

const PHRASE: &str = "bottom drive obey lake curtain smoke basket hold race lonely fit walk";

fn bytes<T: AsRef<[u8]>>(value: &T) -> Vec<u8> {
	value.as_ref().to_vec()
}

fn classical_half(public: Vec<u8>) -> Vec<u8> {
	public[..32].to_vec()
}

#[test]
fn sr25519_classical_half_is_the_substrate_account() {
	for suri in ["", "//Alice", "//1", "//polkadot//0", "///pw"] {
		let hybrid = sr25519_mldsa44::Pair::from_string(&format!("{PHRASE}{suri}"), None)
			.expect("hybrid pair");
		let substrate =
			sr25519::Pair::from_string(&format!("{PHRASE}{suri}"), None).expect("sr25519 pair");
		assert_eq!(
			classical_half(bytes(&hybrid.public())),
			bytes(&substrate.public()),
			"suri {suri:?}"
		);
	}
}

#[test]
fn ed25519_classical_half_is_the_substrate_account() {
	for suri in ["", "//Alice", "//7"] {
		let hybrid = ed25519_mldsa44::Pair::from_string(&format!("{PHRASE}{suri}"), None)
			.expect("hybrid pair");
		let substrate =
			ed25519::Pair::from_string(&format!("{PHRASE}{suri}"), None).expect("ed25519 pair");
		assert_eq!(classical_half(bytes(&hybrid.public())), bytes(&substrate.public()));
	}
}

#[test]
fn numeric_junction_selects_the_quip_hd_index() {
	let (_, seed) = sr25519_mldsa44::Pair::from_string_with_seed(&format!("{PHRASE}//1"), None)
		.expect("hybrid pair");
	let seed = seed.expect("phrase pairs return their seed");
	let root = mnemonic::bip39_root_seed_from_mnemonic(PHRASE, "").expect("root");
	let pq = mnemonic::pq_seed(&root, HybridSuite::SrMl44, 0, 1).expect("leaf");
	assert_eq!(&seed.0[32..], &pq[..]);
}

#[test]
fn named_dev_accounts_have_distinct_post_quantum_halves() {
	let alice = sr25519_fndsa512::Pair::from_string("//Alice", None).expect("alice");
	let bob = sr25519_fndsa512::Pair::from_string("//Bob", None).expect("bob");
	assert_ne!(&bytes(&alice.public())[32..], &bytes(&bob.public())[32..]);
	let dev = sr25519_fndsa512::Pair::from_string(&format!("{DEV_PHRASE}//Alice"), None)
		.expect("dev alice");
	assert_eq!(alice.public(), dev.public());
}

#[test]
fn phrase_pair_seed_round_trips() {
	let (pair, seed) = sr25519_mldsa44::Pair::from_phrase(PHRASE, None).expect("pair");
	assert_eq!(sr25519_mldsa44::Pair::from_seed(&seed).public(), pair.public());
	let raw = pair.to_raw_vec();
	assert_eq!(raw.len(), 64);
	let hex = format!("0x{}", array_bytes::bytes2hex("", &raw));
	assert_eq!(
		sr25519_mldsa44::Pair::from_string(&hex, None).expect("raw").public(),
		pair.public()
	);
}

#[test]
fn root_seed_junctions_match_derive() {
	let root = [0x2a; 32];
	let pair = sr25519_mldsa44::Pair::from_seed_slice(&root).expect("root pair");
	assert_eq!(pair.to_raw_vec(), root.to_vec());
	let hex = format!("0x{}", array_bytes::bytes2hex("", root));
	let from_uri =
		sr25519_mldsa44::Pair::from_string(&format!("{hex}//1//name"), None).expect("uri");
	let (derived, _) = pair
		.derive(
			[
				sp_core::crypto::DeriveJunction::hard(1u64),
				sp_core::crypto::DeriveJunction::hard("name"),
			]
			.into_iter(),
			None,
		)
		.expect("derive");
	assert_eq!(from_uri.public(), derived.public());
}

#[test]
fn soft_junctions_and_phrase_derivation_are_refused() {
	assert!(sr25519_mldsa44::Pair::from_string(&format!("{PHRASE}/soft"), None).is_err());
	let (phrase_pair, _) = sr25519_mldsa44::Pair::from_phrase(PHRASE, None).expect("pair");
	assert!(phrase_pair
		.derive([sp_core::crypto::DeriveJunction::hard(1u64)].into_iter(), None)
		.is_err());
	let hex = format!("0x{}", array_bytes::bytes2hex("", [7u8; 32]));
	assert!(sr25519_mldsa44::Pair::from_string(&format!("{hex}/soft"), None).is_err());
}

#[test]
fn password_changes_both_halves() {
	let plain = sr25519_mldsa44::Pair::from_string(PHRASE, None).expect("plain");
	let with = sr25519_mldsa44::Pair::from_string(&format!("{PHRASE}///pw"), None).expect("pw");
	assert_ne!(&bytes(&plain.public())[..32], &bytes(&with.public())[..32]);
	assert_ne!(&bytes(&plain.public())[32..], &bytes(&with.public())[32..]);
	let overridden =
		sr25519_mldsa44::Pair::from_string(PHRASE, Some("pw")).expect("password override");
	assert_eq!(overridden.public(), with.public());
}

/// GregoAI wp-2 G-001 (design v2.1 item 2): a rejected secret URI is never
/// echoed. `AddressUriError` holds a copy of the whole URI, so the pairs map a
/// parse error to its kind and never return `InvalidFormat`. Each input here
/// is refused for its phrase or password text; no phrase word, password or
/// seed hex may appear in the error's `Display` or `Debug`, for any suite.
fn rejected_suris_are_not_echoed<P: sp_core::Pair>(suite: &str) {
	const LEGAL: &str =
		"legal winner thank year wave sausage worth useful legal winner thank yellow";
	for (suri, kind) in [
		(format!("\"{LEGAL}\""), SecretStringError::InvalidPhrase),
		(format!("{LEGAL}\n"), SecretStringError::InvalidPhrase),
		(format!("\u{feff}{LEGAL}"), SecretStringError::InvalidPhrase),
		(format!("{LEGAL}///Tr0ub4dor\nx"), SecretStringError::InvalidPassword),
		(format!("0X{}", "2a".repeat(32)), SecretStringError::InvalidPhrase),
	] {
		let Err(error) = P::from_string(&suri, None) else {
			panic!("{suite}: a {}-byte secret URI must be rejected", suri.len());
		};
		assert_eq!(error, kind, "{suite}: {}-byte secret URI", suri.len());
		for text in [format!("{error}"), format!("{error:?}")] {
			for secret in ["legal", "winner", "yellow", "Tr0ub4dor", "2a2a"] {
				assert!(!text.contains(secret), "{suite}: {text} shows {secret}");
			}
		}
	}
}

#[test]
fn rejected_secret_uris_are_not_echoed_by_any_suite() {
	rejected_suris_are_not_echoed::<ed25519_mldsa44::Pair>("H1");
	rejected_suris_are_not_echoed::<ed25519_fndsa512::Pair>("H2");
	rejected_suris_are_not_echoed::<sr25519_mldsa44::Pair>("H3");
	rejected_suris_are_not_echoed::<sr25519_fndsa512::Pair>("H4");
}
