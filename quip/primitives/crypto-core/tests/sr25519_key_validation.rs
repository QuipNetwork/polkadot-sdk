//! QPA-02: H3/H4 reject identity classical keys at the import boundary.

use quip_crypto_primitives_core::{
	HybridSignatureError, HybridSignatureScheme, Sr25519FnDsa512, Sr25519MlDsa44,
};

fn rejects_identity_keys<S: HybridSignatureScheme>() {
	let (secret, public) = S::from_seed_slice(&[42; 32]).expect("keygen");
	let parsed = S::public_key_from_bytes(public.as_ref()).expect("honest key");
	let signature = S::sign_deterministic(&secret, b"message", b"context", b"nonce").expect("sign");
	assert!(S::verify(&parsed, b"message", b"context", &signature));

	let mut bytes = public.as_ref().to_vec();
	// Retain a valid PQ key so that only classical admission can reject it.
	for classical in [[0; 32], [0xff; 32]] {
		bytes[..32].copy_from_slice(&classical);
		assert!(matches!(
			S::public_key_from_bytes(&bytes),
			Err(HybridSignatureError::InvalidPublicKey)
		));
	}
	assert!(matches!(
		S::public_key_from_bytes(&bytes[..bytes.len() - 1]),
		Err(HybridSignatureError::InvalidLength { .. })
	));
}

#[test]
fn h3_rejects_identity_and_malformed_classical_keys() {
	rejects_identity_keys::<Sr25519MlDsa44>();
}

#[test]
fn h4_rejects_identity_and_malformed_classical_keys() {
	rejects_identity_keys::<Sr25519FnDsa512>();
}
