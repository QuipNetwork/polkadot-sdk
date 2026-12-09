//! Junctions on a hybrid pair are pqhybridsign's HKDF junction for every
//! suite (design note v2 §4); sr25519 and ed25519 hard derivation are gone
//! (GregoAI wp-2 G-003).

use sp_core::crypto::{DeriveError, DeriveJunction, Pair as PairT};

use super::{ed25519_fndsa512, ed25519_mldsa44, sr25519_fndsa512, sr25519_mldsa44};

const SEED: [u8; 32] = [0x2a; 32];

/// The seed pqhybridsign's HKDF junction gives for `path` from `seed`.
fn hkdf_path(seed: [u8; 32], path: &[DeriveJunction]) -> [u8; 32] {
	path.iter().fold(seed, |parent, junction| {
		pqhybridsign::derive::derive_hard_junction(&parent, junction.inner()).expect("junction")
	})
}

fn check<P>(suite: &str)
where
	P: PairT<Seed = [u8; 32]>,
	P::Public: core::fmt::Debug,
{
	let root = P::from_seed(&SEED);
	for path in [
		vec![DeriveJunction::hard(1u64)],
		vec![DeriveJunction::hard("Alice"), DeriveJunction::hard(7u64)],
	] {
		let (child, child_seed) = root.derive(path.clone().into_iter(), None).expect("derive");
		let want = hkdf_path(SEED, &path);
		assert_eq!(child_seed, Some(want), "{suite}");
		assert_eq!(child.public(), P::from_seed(&want).public(), "{suite}");
	}
	// A soft junction is refused, anywhere in the path.
	for path in [
		vec![DeriveJunction::soft(1u64)],
		vec![DeriveJunction::hard(1u64), DeriveJunction::soft("x")],
	] {
		assert!(
			matches!(root.derive(path.into_iter(), None), Err(DeriveError::SoftKeyInPath)),
			"{suite}"
		);
	}
	// A raw seed with junctions goes through the same derivation.
	let raw = format!("0x{}//1", "2a".repeat(32));
	let (from_suri, _) = P::from_string_with_seed(&raw, None).expect("raw seed SURI");
	assert_eq!(
		from_suri.public(),
		P::from_seed(&hkdf_path(SEED, &[DeriveJunction::hard(1u64)])).public(),
		"{suite}"
	);
}

#[test]
fn every_suite_derives_hard_junctions_with_the_hkdf_junction() {
	check::<ed25519_mldsa44::Pair>("H1");
	check::<ed25519_fndsa512::Pair>("H2");
	check::<sr25519_mldsa44::Pair>("H3");
	check::<sr25519_fndsa512::Pair>("H4");
}

/// The check Hacken WP2 F-2026-20496 asks for: the H4 child is not the key a
/// classical sr25519 HDKD child of the same parent scalar would give. That
/// HDKD rule is the audited code's own derivation, before this change.
#[test]
fn h4_child_is_not_the_child_of_the_parent_sr25519_scalar_alone() {
	use sp_core::sr25519 as classical;
	// The audited derivation: sr25519 HDKD over the parent scalar; its derived seed was the master.
	let (_, old_child_seed) = classical::Pair::from_seed(&SEED)
		.derive([DeriveJunction::hard(1u64)].into_iter(), Some(SEED))
		.expect("sr25519 HDKD");
	let old_child_seed = old_child_seed.expect("hard junction yields a seed");
	let old_style = sr25519_fndsa512::Pair::from_seed(&old_child_seed);

	let (h4_child, _) = sr25519_fndsa512::Pair::from_seed(&SEED)
		.derive([DeriveJunction::hard(1u64)].into_iter(), None)
		.expect("H4 derive");
	assert_ne!(h4_child.public(), old_style.public());
	assert_eq!(
		h4_child.public(),
		sr25519_fndsa512::Pair::from_seed(&hkdf_path(SEED, &[DeriveJunction::hard(1u64)])).public(),
	);
}

/// The seed copies `Pair::derive` and `from_master_seed` hold are wiped (Hacken WP2 F-2026-20520,
/// decision 16); the copies that are kept still work. Wiping itself is not observable, so this
/// pins the behaviour the wipe must not change: the returned seed rebuilds the derived pair, a
/// caller-supplied seed is not consumed, and a refused input still fails cleanly.
fn wiping_keeps_the_returned_and_stored_seeds<P>(suite: &str)
where
	P: PairT<Seed = [u8; 32]>,
	P::Public: core::fmt::Debug,
{
	let root = P::from_seed(&SEED);
	let path = [DeriveJunction::hard("Alice")];
	let (child, returned) = root.derive(path.clone().into_iter(), None).expect("derive");
	let returned = returned.expect("a hard junction returns the derived seed");
	assert_eq!(P::from_seed(&returned).public(), child.public(), "{suite}");
	assert_eq!(child.to_raw_vec(), returned.to_vec(), "{suite}: the pair keeps its seed");
	// Derivation from an explicit seed leaves the caller's seed untouched.
	let supplied = SEED;
	let (again, _) = root.derive(path.into_iter(), Some(supplied)).expect("derive");
	assert_eq!(supplied, SEED, "{suite}");
	assert_eq!(again.public(), child.public(), "{suite}");
	// The error paths still answer.
	assert!(P::from_seed_slice(&[0x2a; 31]).is_err(), "{suite}");
	assert!(
		matches!(
			root.derive([DeriveJunction::soft(1u64)].into_iter(), None),
			Err(DeriveError::SoftKeyInPath)
		),
		"{suite}"
	);
}

#[test]
fn every_suite_keeps_the_seed_copies_it_returns_and_stores() {
	wiping_keeps_the_returned_and_stored_seeds::<ed25519_mldsa44::Pair>("H1");
	wiping_keeps_the_returned_and_stored_seeds::<ed25519_fndsa512::Pair>("H2");
	wiping_keeps_the_returned_and_stored_seeds::<sr25519_mldsa44::Pair>("H3");
	wiping_keeps_the_returned_and_stored_seeds::<sr25519_fndsa512::Pair>("H4");
}
