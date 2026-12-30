//! Junctions on a hybrid pair are pqhybridsign's HKDF junction for every
//! suite (GregoAI wp-2 G-003), ported onto 0.2.0: a pair made from a 32-byte
//! root seed derives each hard junction with pqhybridsign's
//! `derive_hard_junction` and keeps the child root as its raw seed; sr25519
//! and ed25519 hard derivation are not used.

use sp_core::crypto::{DeriveError, DeriveJunction, Pair as PairT};

use super::{ed25519_fndsa512, ed25519_mldsa44, sr25519_fndsa512, sr25519_mldsa44};

const ROOT: [u8; 32] = [0x2a; 32];

/// The root pqhybridsign's HKDF junction gives for `path` from `root`.
fn hkdf_path(root: [u8; 32], path: &[DeriveJunction]) -> [u8; 32] {
	path.iter().fold(root, |parent, junction| {
		*pqhybridsign::derive::derive_hard_junction(&parent, junction.inner()).expect("junction")
	})
}

fn check<P: PairT>(suite: &str)
where
	P::Public: core::fmt::Debug,
{
	let root = P::from_seed_slice(&ROOT).expect("root pair");
	for path in [
		vec![DeriveJunction::hard(1u64)],
		vec![DeriveJunction::hard("Alice"), DeriveJunction::hard(7u64)],
		// `derive` has no junction limit: three hard junctions are the chained HKDF.
		vec![DeriveJunction::hard(1u64), DeriveJunction::hard(2u64), DeriveJunction::hard(3u64)],
	] {
		let (child, _) = root.derive(path.clone().into_iter(), None).expect("derive");
		let want = hkdf_path(ROOT, &path);
		assert_eq!(child.to_raw_vec(), want.to_vec(), "{suite}: the child is the HKDF root");
		assert_eq!(
			child.public(),
			P::from_seed_slice(&want).expect("child pair").public(),
			"{suite}"
		);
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
	// A raw root seed with junctions goes through the same derivation.
	let raw = format!("0x{}//1", "2a".repeat(32));
	let (from_suri, _) = P::from_string_with_seed(&raw, None).expect("raw seed SURI");
	assert_eq!(
		from_suri.public(),
		P::from_seed_slice(&hkdf_path(ROOT, &[DeriveJunction::hard(1u64)]))
			.expect("child pair")
			.public(),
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

/// The audited derivation (sr25519 HDKD over the parent scalar, whose derived seed became the
/// child's master) is gone: an H4 child is the HKDF child of the root, not the pair the old
/// sr25519 child seed would give (Hacken F-2026-20496, ported to 0.2.0's pair).
#[test]
fn h4_child_is_not_the_child_of_the_parent_sr25519_scalar_alone() {
	use sp_core::sr25519 as classical;
	let (_, old_child_seed) = classical::Pair::from_seed(&ROOT)
		.derive([DeriveJunction::hard(1u64)].into_iter(), Some(ROOT))
		.expect("sr25519 HDKD");
	let old_child_seed = old_child_seed.expect("a hard junction yields a seed");
	let old_style = sr25519_fndsa512::Pair::from_seed_slice(&old_child_seed).expect("root pair");

	let root = sr25519_fndsa512::Pair::from_seed_slice(&ROOT).expect("root pair");
	let (h4_child, _) =
		root.derive([DeriveJunction::hard(1u64)].into_iter(), None).expect("H4 derive");
	assert_ne!(h4_child.public(), old_style.public());
	assert_eq!(
		h4_child.public(),
		sr25519_fndsa512::Pair::from_seed_slice(&hkdf_path(ROOT, &[DeriveJunction::hard(1u64)]))
			.expect("child pair")
			.public(),
	);
}

/// The secret copies `derive` returns and stores still describe the child after the wiping
/// changes (Hacken F-2026-20520, ported to 0.2.0's pair): the returned seed is the child's
/// component seeds, a supplied seed is not used and not changed, and the error paths answer.
fn keeps_the_seed_copies_it_returns_and_stores<P: PairT>(suite: &str)
where
	P::Public: core::fmt::Debug,
	P::Seed: Copy + PartialEq,
{
	let root = P::from_seed_slice(&ROOT).expect("root pair");
	let path = [DeriveJunction::hard("Alice")];
	let (child, returned) = root.derive(path.clone().into_iter(), None).expect("derive");
	let returned = returned.expect("a hard junction returns the derived seed");
	assert_eq!(P::from_seed(&returned).public(), child.public(), "{suite}");
	let supplied = returned;
	let (again, _) = root.derive(path.into_iter(), Some(supplied)).expect("derive");
	assert!(supplied == returned, "{suite}: the supplied seed is unchanged");
	assert_eq!(again.public(), child.public(), "{suite}");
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
	keeps_the_seed_copies_it_returns_and_stores::<ed25519_mldsa44::Pair>("H1");
	keeps_the_seed_copies_it_returns_and_stores::<ed25519_fndsa512::Pair>("H2");
	keeps_the_seed_copies_it_returns_and_stores::<sr25519_mldsa44::Pair>("H3");
	keeps_the_seed_copies_it_returns_and_stores::<sr25519_fndsa512::Pair>("H4");
}
