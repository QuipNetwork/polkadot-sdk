//! The SDK suites and pqhybridsign agree on long messages and on the padded
//! FN-DSA signature encoding.
//!
//! CertiK QPA-10 and QPA-12. The SDK signs, pqhybridsign verifies with the
//! heap frame and with a caller-sized scratch frame, and both produce the same
//! deterministic bytes. The fixed-buffer FN-DSA signature refuses any nonzero
//! byte after the wire length that its delta byte declares.

use pqhybridsign::{
	composite, composite_delta,
	encoding_delta::{delta_encoded_len, CLASSICAL_SIG_LEN},
	message::m_prime_len,
	suite::{DeltaSuite, Suite},
	EdFn512, EdMl44, SrFn512, SrMl44,
};
use quip_crypto_primitives_core::{
	Ed25519FnDsa512, Ed25519FnDsa512Signature, Ed25519MlDsa44, HybridSignatureScheme,
	Sr25519FnDsa512, Sr25519FnDsa512Signature, Sr25519MlDsa44,
};

const CTX: &[u8] = b"quip-sdk-interop";
const NONCE: &[u8] = b"quip-sdk-interop-nonce";
const ROOT: [u8; 32] = [0x5a; 32];

/// Longer than a `u16` length field and than any fixed stack frame.
fn long_message() -> Vec<u8> {
	(0..70_000u32).map(|i| i as u8).collect()
}

fn agree<S: HybridSignatureScheme>(
	label: &[u8],
	secret: impl Fn(&S::SecretKey) -> Vec<u8>,
	wire: impl Fn(&S::Signature) -> &[u8],
	library_sign: impl Fn(&[u8], &[u8]) -> Vec<u8>,
	library_verify: impl Fn(&[u8], &[u8], &[u8], Option<&mut [u8]>) -> bool,
) {
	let msg = long_message();
	let (sk, pk) = S::from_seed_slice(&ROOT).expect("a 32-byte root is a valid seed");
	let mut frame = vec![0; m_prime_len(label, CTX, &msg).expect("frame length")];

	let deterministic = S::sign_deterministic(&sk, &msg, CTX, NONCE).expect("sdk signs");
	assert!(S::verify(&pk, &msg, CTX, &deterministic));
	assert!(library_verify(pk.as_ref(), &msg, wire(&deterministic), None));
	assert!(library_verify(pk.as_ref(), &msg, wire(&deterministic), Some(&mut frame)));
	assert_eq!(library_sign(&secret(&sk), &msg), wire(&deterministic));

	let hedged = S::sign(&sk, &msg, CTX, &mut rand_core::OsRng).expect("sdk signs");
	assert!(library_verify(pk.as_ref(), &msg, wire(&hedged), Some(&mut frame)));

	let mut other = msg.clone();
	other[69_999] ^= 1;
	assert!(!S::verify(&pk, &other, CTX, &deterministic));
	assert!(!library_verify(pk.as_ref(), &other, wire(&deterministic), Some(&mut frame)));
}

fn fixed<S, L>(secret: impl Fn(&S::SecretKey) -> Vec<u8>)
where
	S: HybridSignatureScheme,
	L: Suite,
{
	agree::<S>(
		L::LABEL,
		secret,
		|sig| sig.as_ref(),
		|secret, msg| {
			let mut scratch = vec![0; L::PUBLIC_KEY_LEN];
			let key = composite::signing_key_from_secret::<L>(secret, &mut scratch).unwrap();
			let mut sig = vec![0; L::SIGNATURE_LEN];
			composite::sign_deterministic::<L>(&key, msg, CTX, NONCE, &mut sig).unwrap();
			sig
		},
		|pk, msg, sig, frame| {
			composite::verify_with_scratch::<L>(pk, msg, CTX, sig, frame).unwrap()
		},
	);
}

fn delta<S, L>(secret: impl Fn(&S::SecretKey) -> Vec<u8>, wire: impl Fn(&S::Signature) -> &[u8])
where
	S: HybridSignatureScheme,
	L: DeltaSuite,
{
	agree::<S>(
		L::LABEL,
		secret,
		wire,
		|secret, msg| {
			let mut scratch = vec![0; L::PUBLIC_KEY_LEN];
			let key = composite_delta::signing_key_from_secret::<L>(secret, &mut scratch).unwrap();
			let mut sig = vec![0; L::MAX_SIGNATURE_LEN];
			let written =
				composite_delta::sign_deterministic::<L>(&key, msg, CTX, NONCE, &mut sig).unwrap();
			sig.truncate(written);
			sig
		},
		|pk, msg, sig, frame| {
			composite_delta::verify_with_scratch::<L>(pk, msg, CTX, sig, frame).unwrap()
		},
	);
}

/// Bytes after the declared wire length must be zero.
///
/// `fn-dsa` 0.4.0 always emits a 666-byte FN-DSA-512 signature, so a real
/// signature fills the fixed buffer. A crafted buffer can still declare a
/// shorter wire length through the delta byte, and then every byte after it
/// must be zero.
fn padding_is_canonical<S: HybridSignatureScheme, L: DeltaSuite>(
	wire: impl Fn(&S::Signature) -> &[u8],
) {
	let (sk, _) = S::from_seed_slice(&ROOT).expect("a 32-byte root is a valid seed");
	let sig = S::sign_deterministic(&sk, b"padding", CTX, NONCE).expect("sdk signs");
	assert_eq!(wire(&sig).len(), L::MAX_SIGNATURE_LEN);

	// A zero delta declares the shortest wire length for the suite.
	let shortest = delta_encoded_len(L::MIN_PQ_SIG_LEN);
	let mut padded = vec![0; L::MAX_SIGNATURE_LEN];
	let parsed = S::signature_from_bytes(&padded).expect("zero padding parses");
	assert_eq!(wire(&parsed), &padded[..shortest]);
	for at in [shortest, padded.len() - 1] {
		padded[at] = 1;
		assert!(S::signature_from_bytes(&padded).is_err(), "nonzero padding at {at}");
		padded[at] = 0;
	}

	// FN-DSA pads its own signature with trailing zeros. Lowering the delta
	// byte past those zeros still parses, but neither side verifies it, so the
	// shorter encoding is not a second valid form of the signature.
	let (_, pk) = S::from_seed_slice(&ROOT).expect("a 32-byte root is a valid seed");
	let mut shortened = sig.as_ref().to_vec();
	shortened[CLASSICAL_SIG_LEN] -= 1;
	let parsed = S::signature_from_bytes(&shortened).expect("the trailing byte is zero");
	assert!(!S::verify(&pk, b"padding", CTX, &parsed));
	assert!(!composite_delta::verify::<L>(pk.as_ref(), b"padding", CTX, wire(&parsed)));

	// Lowered below the last nonzero byte, signature bytes sit in the declared
	// padding and the parser refuses them.
	let last = sig.as_ref().iter().rposition(|byte| *byte != 0).expect("a nonzero byte");
	let mut cut = sig.as_ref().to_vec();
	cut[CLASSICAL_SIG_LEN] -= u8::try_from(L::MAX_SIGNATURE_LEN - last).expect("within delta");
	assert!(S::signature_from_bytes(&cut).is_err());
}

#[test]
fn ed25519_mldsa44_long_message_matches_library() {
	fixed::<Ed25519MlDsa44, EdMl44>(|sk| sk.to_bytes().to_vec());
}

#[test]
fn sr25519_mldsa44_long_message_matches_library() {
	fixed::<Sr25519MlDsa44, SrMl44>(|sk| sk.to_bytes().to_vec());
}

#[test]
fn ed25519_fndsa512_long_message_matches_library() {
	delta::<Ed25519FnDsa512, EdFn512>(
		|sk| sk.to_bytes().to_vec(),
		Ed25519FnDsa512Signature::wire_bytes,
	);
}

#[test]
fn sr25519_fndsa512_long_message_matches_library() {
	delta::<Sr25519FnDsa512, SrFn512>(
		|sk| sk.to_bytes().to_vec(),
		Sr25519FnDsa512Signature::wire_bytes,
	);
}

#[test]
fn fndsa512_signature_padding_is_canonical() {
	padding_is_canonical::<Ed25519FnDsa512, EdFn512>(Ed25519FnDsa512Signature::wire_bytes);
	padding_is_canonical::<Sr25519FnDsa512, SrFn512>(Sr25519FnDsa512Signature::wire_bytes);
}
