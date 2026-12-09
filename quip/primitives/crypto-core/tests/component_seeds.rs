//! A root seed and the component seeds split from it give the same keypair.

use quip_crypto_primitives_core::{
	Ed25519FnDsa512, Ed25519MlDsa44, HybridSignatureScheme, Sr25519FnDsa512, Sr25519MlDsa44,
};

fn root_and_components_agree<S: HybridSignatureScheme>() {
	for root in [[0u8; 32], [0x2a; 32], [0xff; 32]] {
		let (_, from_root) = S::from_seed_slice(&root).expect("root keygen");
		let (classical, pq) = S::component_seeds_from_root(&root).expect("split");
		let (_, from_components) =
			S::from_component_seeds(&classical, &pq).expect("component keygen");
		assert_eq!(from_root.as_ref(), from_components.as_ref());
	}
}

#[test]
fn h1_root_and_components_agree() {
	root_and_components_agree::<Ed25519MlDsa44>();
}

#[test]
fn h2_root_and_components_agree() {
	root_and_components_agree::<Ed25519FnDsa512>();
}

#[test]
fn h3_root_and_components_agree() {
	root_and_components_agree::<Sr25519MlDsa44>();
}

#[test]
fn h4_root_and_components_agree() {
	root_and_components_agree::<Sr25519FnDsa512>();
}
