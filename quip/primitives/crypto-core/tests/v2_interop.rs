//! Exercise the public SDK API against the pinned library in both directions.

use pqhybridsign::{
	component::PublicKeyFromSecret,
	composite, composite_delta, composite_v2,
	suite::{DeltaSuite, Suite},
	EdFn512, EdMl44, SrFn512, SrMl44,
};
use quip_crypto_primitives_core::{
	Ed25519FnDsa512, Ed25519MlDsa44, HybridSignatureSchemeV2, SigningError, Sr25519FnDsa512,
	Sr25519MlDsa44, TryHybridSignatureScheme,
};
use rand_core::OsRng;
use zeroize::Zeroizing;

const SEED: [u8; 32] = [37; 32];
const MSG: &[u8] = &[0x51; 640];
const CTX: &[u8] = b"SDK v2 interop";
const NONCE: &[u8] = b"deterministic nonce";

struct UnavailableEntropy;

impl rand_core::CryptoRng for UnavailableEntropy {}

impl rand_core::RngCore for UnavailableEntropy {
	fn next_u32(&mut self) -> u32 {
		panic!("unexpected word request")
	}
	fn next_u64(&mut self) -> u64 {
		panic!("unexpected word request")
	}
	fn fill_bytes(&mut self, _: &mut [u8]) {
		panic!("expected a fallible seed read")
	}
	fn try_fill_bytes(&mut self, _: &mut [u8]) -> Result<(), rand_core::Error> {
		Err(core::num::NonZeroU32::new(rand_core::Error::CUSTOM_START).unwrap().into())
	}
}

#[test]
fn hedged_v1_and_v2_propagate_entropy_errors() {
	fn check<S: TryHybridSignatureScheme + HybridSignatureSchemeV2>() {
		let (secret, _) = S::from_seed_slice(&SEED).unwrap();
		assert!(matches!(
			S::try_sign(&secret, MSG, CTX, &mut UnavailableEntropy),
			Err(SigningError::ComponentFailure)
		));
		assert!(matches!(
			S::sign_v2(&secret, MSG, CTX, &mut UnavailableEntropy),
			Err(SigningError::ComponentFailure)
		));
	}
	check::<Ed25519FnDsa512>();
	check::<Sr25519FnDsa512>();
	check::<Ed25519MlDsa44>();
	check::<Sr25519MlDsa44>();
}

fn check_sdk<S: HybridSignatureSchemeV2>(
	library_secret: &[u8],
	library_public: &[u8],
	library_signature: &[u8],
	library_verify: impl Fn(&S::Signature) -> bool,
) {
	let sk = S::secret_key_from_bytes(library_secret).unwrap();
	let pk = S::public_key_from_bytes(library_public).unwrap();
	assert_eq!(S::public(&sk).as_ref(), library_public);
	let signature = S::signature_from_bytes(library_signature).unwrap();
	assert!(S::verify_v2(&pk, MSG, CTX, &signature));
	assert!(!S::verify_v2(&pk, MSG, b"other context", &signature));
	assert!(!S::verify(&pk, MSG, CTX, &signature));

	let (sdk_sk, sdk_pk) = S::from_seed_slice(&SEED).unwrap();
	assert_eq!(sdk_pk.as_ref(), library_public);
	let deterministic = S::sign_deterministic_v2(&sdk_sk, MSG, CTX, NONCE).unwrap();
	assert_eq!(deterministic.as_ref(), library_signature);
	assert!(library_verify(&deterministic));
	let hedged = S::sign_v2(&sdk_sk, MSG, CTX, &mut OsRng).unwrap();
	assert!(library_verify(&hedged));
	let v1 = S::sign_deterministic(&sdk_sk, MSG, CTX, NONCE);
	assert!(S::verify(&sdk_pk, MSG, CTX, &v1));
	assert!(!S::verify_v2(&sdk_pk, MSG, CTX, &v1));
	assert!(!library_verify(&v1));

	let too_long = &[0; 256];
	assert!(matches!(
		S::sign_v2(&sk, MSG, too_long, &mut OsRng),
		Err(SigningError::ContextTooLong)
	));
	assert!(matches!(
		S::sign_deterministic_v2(&sk, MSG, too_long, NONCE),
		Err(SigningError::ContextTooLong)
	));
}

fn fixed<S: HybridSignatureSchemeV2, L: Suite>()
where
	L::Classical: PublicKeyFromSecret,
	L::Pq: PublicKeyFromSecret,
{
	let mut sk = Zeroizing::new(vec![0; L::SECRET_KEY_LEN]);
	let mut pk = vec![0; L::PUBLIC_KEY_LEN];
	composite::keypair_from_seed::<L>(&SEED, &mut sk, &mut pk).unwrap();
	let key = composite_v2::fixed_signing_key::<L>(&sk, &pk, &mut vec![0; pk.len()]).unwrap();
	let mut sig = vec![0; L::SIGNATURE_LEN];
	composite_v2::sign_fixed(&key, MSG, CTX, NONCE, &mut sig).unwrap();
	check_sdk::<S>(&sk, &pk, &sig, |sdk_sig| {
		composite_v2::verify_fixed::<L>(&pk, MSG, CTX, sdk_sig.as_ref())
	});
}

fn delta<S: HybridSignatureSchemeV2, L: DeltaSuite>(wire: impl Fn(&S::Signature) -> &[u8])
where
	L::Classical: PublicKeyFromSecret,
	L::Pq: PublicKeyFromSecret,
{
	let mut sk = Zeroizing::new(vec![0; L::SECRET_KEY_LEN]);
	let mut pk = vec![0; L::PUBLIC_KEY_LEN];
	composite_delta::keypair_from_seed::<L>(&SEED, &mut sk, &mut pk).unwrap();
	let key = composite_v2::delta_signing_key::<L>(&sk, &pk, &mut vec![0; pk.len()]).unwrap();
	let mut padded = vec![0; L::MAX_SIGNATURE_LEN];
	let written = composite_v2::sign_delta(&key, MSG, CTX, NONCE, &mut padded).unwrap();
	let sdk_sig = S::signature_from_bytes(&padded).unwrap();
	assert_eq!(wire(&sdk_sig), &padded[..written]);
	check_sdk::<S>(&sk, &pk, &padded, |sdk_sig| {
		composite_v2::verify_delta::<L>(&pk, MSG, CTX, wire(sdk_sig))
	});
}

#[test]
fn delta_signature_parser_requires_zero_padding() {
	fn check<S: HybridSignatureSchemeV2, L: DeltaSuite>(wire: impl Fn(&S::Signature) -> &[u8]) {
		// A zero delta declares the minimum wire length for the suite.
		let wire_len = pqhybridsign::encoding_delta::delta_encoded_len(L::MIN_PQ_SIG_LEN);
		let mut padded = vec![0; L::MAX_SIGNATURE_LEN];
		let parsed = S::signature_from_bytes(&padded).unwrap();
		assert_eq!(wire(&parsed), &padded[..wire_len]);

		padded[wire_len] = 1;
		assert!(S::signature_from_bytes(&padded).is_err());
	}
	check::<Ed25519FnDsa512, EdFn512>(|sig| sig.wire_bytes());
	check::<Sr25519FnDsa512, SrFn512>(|sig| sig.wire_bytes());
}

#[test]
fn ed25519_mldsa44_v2() {
	fixed::<Ed25519MlDsa44, EdMl44>();
}

#[test]
fn sr25519_mldsa44_v2() {
	fixed::<Sr25519MlDsa44, SrMl44>();
}

#[test]
fn ed25519_fndsa512_v2() {
	delta::<Ed25519FnDsa512, EdFn512>(|sig| sig.wire_bytes());
}

#[test]
fn sr25519_fndsa512_v2() {
	delta::<Sr25519FnDsa512, SrFn512>(|sig| sig.wire_bytes());
}

#[test]
fn fallible_deterministic_signing_preserves_v1_and_reports_invalid_lengths() {
	use quip_crypto_primitives_core::TryDeterministicSignatureScheme;
	fn check<S: TryDeterministicSignatureScheme>() {
		let (sk, _) = S::from_seed_slice(&SEED).unwrap();
		let sig = S::try_sign_deterministic(&sk, MSG, CTX, NONCE).unwrap();
		assert_eq!(sig.as_ref(), S::sign_deterministic(&sk, MSG, CTX, NONCE).as_ref());
		assert!(matches!(S::try_sign_deterministic(&sk, MSG, &[0; 256], NONCE),
			Err(SigningError::ContextTooLong)));
	}
	check::<Sr25519MlDsa44>();
	check::<Sr25519FnDsa512>();
}
