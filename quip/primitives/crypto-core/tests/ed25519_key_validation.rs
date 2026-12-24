//! QPA-01: H1/H2 reject weak imported classical keys before verification.

use curve25519_dalek::{
	constants::{ED25519_BASEPOINT_POINT, EIGHT_TORSION},
	edwards::CompressedEdwardsY,
};
use quip_crypto_primitives_core::{
	Ed25519FnDsa512, Ed25519MlDsa44, HybridSignatureError, HybridSignatureScheme,
};

fn weak_public_keys() -> Vec<[u8; 32]> {
	let mut keys: Vec<_> = EIGHT_TORSION.iter().map(|p| p.compress().to_bytes()).collect();
	let mut alias = [0u8; 32];
	alias[0] = 1;
	alias[31] = 0x80;
	keys.push(alias);
	alias.fill(0xff);
	alias[0] = 0xee; // y = p + 1: a non-canonical identity encoding.
	alias[31] = 0x7f;
	keys.push(alias);
	alias[31] = 0xff;
	keys.push(alias);
	keys
}

fn rejects_weak_keys<S: HybridSignatureScheme>() {
	let (secret, public) = S::from_seed_slice(&[42; 32]).expect("keygen");
	let parsed = S::public_key_from_bytes(public.as_ref()).expect("normal key");
	let signature = S::sign_deterministic(&secret, b"message", b"context", b"nonce").expect("sign");
	assert!(S::verify(&parsed, b"message", b"context", &signature));
	assert!(!S::verify(&parsed, b"changed", b"context", &signature));
	let mut bytes = public.as_ref().to_vec();
	for key in weak_public_keys() {
		assert!(CompressedEdwardsY(key).decompress().expect("point").is_small_order());
		bytes[..32].copy_from_slice(&key);
		assert!(matches!(
			S::public_key_from_bytes(&bytes),
			Err(HybridSignatureError::InvalidPublicKey)
		));
	}
	let mut invalid = [0u8; 32];
	invalid[0] = 2;
	assert!(CompressedEdwardsY(invalid).decompress().is_none());
	bytes[..32].copy_from_slice(&invalid);
	assert!(matches!(
		S::public_key_from_bytes(&bytes),
		Err(HybridSignatureError::InvalidPublicKey)
	));
	assert!(matches!(
		S::public_key_from_bytes(&bytes[..bytes.len() - 1]),
		Err(HybridSignatureError::InvalidLength { .. })
	));
}

/// F-02 (pqhybridsign RC): admission follows strict RFC 8032. A mixed-order
/// key (not small order, not torsion-free) is still admitted with its
/// encoding retained; a non-canonical encoding (`y >= p`) of a key that is
/// not small order is now refused, while its canonical encoding is
/// admitted. pqhybridsign's `tests/ed25519_strict.rs`
/// (`non_canonical_public_key_and_commitment_encodings_are_rejected`) checks
/// the same aliases at the library.
fn admits_mixed_order_and_refuses_noncanonical_keys<S: HybridSignatureScheme>() {
	let (_, public) = S::from_seed_slice(&[42; 32]).expect("keygen");
	let mut bytes = public.as_ref().to_vec();
	let mixed = ED25519_BASEPOINT_POINT + EIGHT_TORSION[1];
	assert!(!mixed.is_small_order());
	assert!(!mixed.is_torsion_free());
	bytes[..32].copy_from_slice(&mixed.compress().to_bytes());
	let parsed = S::public_key_from_bytes(&bytes).expect("mixed-order key");
	assert_eq!(parsed.as_ref(), bytes.as_slice(), "retain the original encoding");
	let mut checked = 0;
	for y in 2..19 {
		let mut canonical = [0u8; 32];
		canonical[0] = y;
		let Some(point) = CompressedEdwardsY(canonical).decompress() else { continue };
		if point.is_small_order() {
			continue;
		}
		let mut alias = [0xff; 32];
		alias[0] = 0xed + y;
		for sign in [0, 0x80] {
			alias[31] = 0x7f | sign;
			canonical[31] = sign;
			assert_eq!(
				CompressedEdwardsY(alias).decompress(),
				CompressedEdwardsY(canonical).decompress()
			);
			bytes[..32].copy_from_slice(&canonical);
			assert!(S::public_key_from_bytes(&bytes).is_ok(), "canonical y = {y}, sign {sign:#x}");
			bytes[..32].copy_from_slice(&alias);
			assert!(
				matches!(
					S::public_key_from_bytes(&bytes),
					Err(HybridSignatureError::InvalidPublicKey)
				),
				"non-canonical alias of y = {y}, sign {sign:#x}"
			);
			checked += 1;
		}
	}
	assert!(checked > 0);
}

#[test]
fn h1_rejects_all_small_order_keys_and_aliases() {
	rejects_weak_keys::<Ed25519MlDsa44>();
}

#[test]
fn h2_rejects_all_small_order_keys_and_aliases() {
	rejects_weak_keys::<Ed25519FnDsa512>();
}

#[test]
fn h1_admits_mixed_order_and_refuses_noncanonical_public_keys() {
	admits_mixed_order_and_refuses_noncanonical_keys::<Ed25519MlDsa44>();
}

#[test]
fn h2_admits_mixed_order_and_refuses_noncanonical_public_keys() {
	admits_mixed_order_and_refuses_noncanonical_keys::<Ed25519FnDsa512>();
}
