//! Substrate-facing crypto wrappers for hybrid signature suites.
//!
//! These types are meant to look like normal `sp_core` crypto modules so they
//! can be wrapped later with `sp_application_crypto::app_crypto!`.
//!
//! The module currently provides:
//! - [`ed25519_mldsa44`]: the legacy-migrated H1 GRANDPA wrapper, now backed
//!   by `pqhybridsign`
//! - [`ed25519_fndsa512`]: the active H2 GRANDPA wrapper
//! - [`sr25519_mldsa44`]: the legacy-migrated H3 BABE/VRF wrapper, now backed
//!   by `pqhybridsign`
//! - [`sr25519_fndsa512`]: the active H4 BABE/VRF wrapper

pub(crate) mod signature;
pub(crate) mod suri;
pub mod ed25519_fndsa512;
pub mod ed25519_mldsa44;
pub mod sr25519_fndsa512;
pub mod sr25519_mldsa44;

/// Hybrid VRF transcript selected by the enclosing protocol. The proof carries no version.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VrfVersion {
    /// Original transcript used by existing callers.
    V1,
    /// Transcript bound to the complete composite public key.
    V2,
}

/// Whether this build requires v2 ordinary signatures from local devnet genesis.
pub const LOCAL_V2_GENESIS: bool = cfg!(quip_local_v2_genesis);

#[cfg(test)]
mod junction_tests;
#[cfg(test)]
mod quip_hd_tests;
#[cfg(test)]
mod weak_key_tests;
