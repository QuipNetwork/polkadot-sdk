//! Half-wise verification and cross-suite separation for the FN-DSA-512 suites (Hacken WP2
//! F-2026-20521), ported to pqhybridsign 0.2.0's public API. The tail rule (a non-zero byte
//! after the declared length is refused) is `library_interop.rs`'s `padding_is_canonical`.

use quip_crypto_primitives_core::{Ed25519FnDsa512, HybridSignatureScheme, Sr25519FnDsa512};
use rand_core::{OsRng, RngCore};

const MSG: &[u8] = b"hacken negative";
const CTX: &[u8] = b"ctx";
const NONCE: &[u8] = b"nonce";
/// The classical half: a 64-byte ed25519 or sr25519 signature, then the delta-length byte.
const CLASSICAL_SIG_LEN: usize = 64;
const PQ_START: usize = CLASSICAL_SIG_LEN + 1;

fn signed<S: HybridSignatureScheme>(seed: u8) -> (S::PublicKey, Vec<u8>) {
	let (secret, public) = S::from_seed_slice(&[seed; 32]).expect("keygen");
	let signature = S::sign_deterministic(&secret, MSG, CTX, NONCE).expect("sign");
	(public, signature.as_ref().to_vec())
}

/// A valid half with a random other half is refused, in both directions.
fn halves<S: HybridSignatureScheme>() {
	let (public, wire) = signed::<S>(4);
	let honest = S::signature_from_bytes(&wire).expect("honest signature parses");
	assert!(S::verify(&public, MSG, CTX, &honest), "honest signature verifies");
	// Mutate only the encoded FN-DSA bytes, so the declared length and padding stay valid.
	let real = wire.iter().rposition(|byte| *byte != 0).expect("a nonzero byte") + 1;

	let mut random_pq = wire.clone();
	OsRng.fill_bytes(&mut random_pq[PQ_START..real - 1]);
	let random_pq = S::signature_from_bytes(&random_pq).expect("length unchanged");
	assert!(!S::verify(&public, MSG, CTX, &random_pq), "valid classical + random PQ refused");

	let mut random_classical = wire;
	OsRng.fill_bytes(&mut random_classical[..CLASSICAL_SIG_LEN]);
	let random_classical = S::signature_from_bytes(&random_classical).expect("length unchanged");
	assert!(
		!S::verify(&public, MSG, CTX, &random_classical),
		"random classical + valid PQ refused"
	);
}

/// A signature made under one suite does not verify under the other, even with the same key
/// bytes: both suites share the 929-byte key and the signature layout. Most seeds give a key
/// that the other suite does not parse at all, so the test walks seeds until some keys do and
/// requires that none of those verify (at least one must parse, or the check proves nothing).
fn cross_suite_refused<A: HybridSignatureScheme, B: HybridSignatureScheme>() {
	let mut parsed = 0;
	for seed in 0..=u8::MAX {
		let (key, wire) = signed::<A>(seed);
		let signature = B::signature_from_bytes(&wire).expect("the signature layout is shared");
		let Ok(other) = B::public_key_from_bytes(key.as_ref()) else { continue };
		parsed += 1;
		assert!(
			!B::verify(&other, MSG, CTX, &signature),
			"seed {seed}: a signature from one suite verified under the other"
		);
	}
	assert!(parsed > 0, "no key parsed in the other suite, so nothing was checked");
}

#[test]
fn h2_halves_are_verified_separately() {
	halves::<Ed25519FnDsa512>();
}

#[test]
fn h4_halves_are_verified_separately() {
	halves::<Sr25519FnDsa512>();
}

#[test]
fn cross_suite_signatures_do_not_verify_in_either_direction() {
	cross_suite_refused::<Ed25519FnDsa512, Sr25519FnDsa512>();
	cross_suite_refused::<Sr25519FnDsa512, Ed25519FnDsa512>();
}
