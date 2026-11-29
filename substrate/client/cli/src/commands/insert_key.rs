// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! Implementation of the `insert` subcommand

use crate::{utils, Error, KeystoreParams, SharedParams, SubstrateCli};
use clap::{Parser, ValueEnum};
use sc_keystore::LocalKeystore;
use sc_service::config::{BasePath, KeystoreConfig};
use sp_core::crypto::{KeyTypeId, SecretString};
use sp_keystore::KeystorePtr;

/// Cryptography scheme accepted by [`InsertKeyCmd`].
///
/// This is a superset of the workspace-wide [`crate::CryptoScheme`] — it adds
/// the hybrid post-quantum variants used by Quip's consensus
/// (`sr25519 + FN-DSA-512` for BABE/tx, `ed25519 + FN-DSA-512` for GRANDPA).
/// Other CLI commands (`generate`, `sign`, `inspect`, `verify`) keep using the
/// narrower [`crate::CryptoScheme`] because their helpers require trait bounds
/// (`Into<MultiSigner>`, etc.) that the hybrid public types don't satisfy.
#[derive(Debug, Copy, Clone, PartialEq, Eq, ValueEnum)]
#[value(rename_all = "kebab-case")]
pub enum InsertKeyScheme {
	/// Use ed25519.
	Ed25519,
	/// Use sr25519.
	Sr25519,
	/// Use ecdsa.
	Ecdsa,
	/// Use the hybrid `sr25519 + FN-DSA-512` (H444) scheme — BABE consensus
	/// and transaction signing on Quip.
	HybridBabeH444,
	/// Use the hybrid `ed25519 + FN-DSA-512` (H244) scheme — GRANDPA finality
	/// on Quip.
	HybridGrandpaH244,
}

/// The `insert` command
#[derive(Debug, Clone, Parser)]
#[command(name = "insert", about = "Insert a key to the keystore of a node.")]
pub struct InsertKeyCmd {
	/// The secret key URI.
	/// If the value is a file, the file content is used as URI.
	/// If not given, you will be prompted for the URI.
	#[arg(long)]
	suri: Option<String>,

	/// Key type, examples: "gran", or "imon".
	#[arg(long)]
	key_type: String,

	#[allow(missing_docs)]
	#[clap(flatten)]
	pub shared_params: SharedParams,

	#[allow(missing_docs)]
	#[clap(flatten)]
	pub keystore_params: KeystoreParams,

	/// The cryptography scheme that should be used to generate the key out of the given URI.
	#[arg(long, value_name = "SCHEME", value_enum, ignore_case = true)]
	pub scheme: InsertKeyScheme,
}

impl InsertKeyCmd {
	/// Run the command
	pub fn run<C: SubstrateCli>(&self, cli: &C) -> Result<(), Error> {
		let suri = utils::read_uri(self.suri.as_ref())?;
		check_hybrid_role(self.scheme, &self.key_type)?;
		reject_empty_hybrid_phrase(self.scheme, &suri)?;
		let base_path = self
			.shared_params
			.base_path()?
			.unwrap_or_else(|| BasePath::from_project("", "", &C::executable_name()));
		let chain_id = self.shared_params.chain_id(self.shared_params.is_dev());
		let chain_spec = cli.load_spec(&chain_id)?;
		let config_dir = base_path.config_dir(chain_spec.id());

		let (keystore, public) = match self.keystore_params.keystore_config(&config_dir)? {
			KeystoreConfig::Path { path, password } => {
				let public = match self.scheme {
					InsertKeyScheme::Sr25519 =>
						to_vec::<sp_core::sr25519::Pair>(&suri, password.clone())?,
					InsertKeyScheme::Ed25519 =>
						to_vec::<sp_core::ed25519::Pair>(&suri, password.clone())?,
					InsertKeyScheme::Ecdsa =>
						to_vec::<sp_core::ecdsa::Pair>(&suri, password.clone())?,
					InsertKeyScheme::HybridBabeH444 => to_vec::<
						quip_crypto_primitives::substrate::sr25519_fndsa512::Pair,
					>(&suri, password.clone())?,
					InsertKeyScheme::HybridGrandpaH244 => to_vec::<
						quip_crypto_primitives::substrate::ed25519_fndsa512::Pair,
					>(&suri, password.clone())?,
				};
				let keystore: KeystorePtr = LocalKeystore::open(path, password)?.into();
				(keystore, public)
			},
			_ => unreachable!("keystore_config always returns path and password; qed"),
		};

		let key_type =
			KeyTypeId::try_from(self.key_type.as_str()).map_err(|_| Error::KeyTypeInvalid)?;

		keystore
			.insert(key_type, &suri, &public[..])
			.map_err(|_| Error::KeystoreOperation)?;

		Ok(())
	}
}

fn to_vec<P: sp_core::Pair>(uri: &str, pass: Option<SecretString>) -> Result<Vec<u8>, Error> {
	let p = utils::pair_from_suri::<P>(uri, pass)?;
	Ok(p.public().as_ref().to_vec())
}

/// A hybrid scheme may only be inserted under the key type of the role it serves:
/// `hybrid-babe-h444` → `babe`, `hybrid-grandpa-h244` → `gran`. Stock schemes are not checked.
/// Refused before any key is derived; the error names the scheme and the expected key type only.
fn check_hybrid_role(scheme: InsertKeyScheme, key_type: &str) -> Result<(), Error> {
	let (name, role) = match scheme {
		InsertKeyScheme::HybridBabeH444 => ("hybrid-babe-h444", "babe"),
		InsertKeyScheme::HybridGrandpaH244 => ("hybrid-grandpa-h244", "gran"),
		_ => return Ok(()),
	};
	if key_type != role {
		return Err(Error::Input(format!("scheme {name} can only be inserted under key type {role}")));
	}
	Ok(())
}

/// Rejects an empty hybrid URI before anything is derived. Applies to the hybrid schemes only.
///
/// A URI whose text before the first `///` is empty or whitespace-only (`""`, `"   "`,
/// `"///pw"`) would otherwise resolve to the public development phrase. `//Alice`-style dev
/// URIs have a phrase part and are not affected. Errors never include the URI.
fn reject_empty_hybrid_phrase(scheme: InsertKeyScheme, suri: &str) -> Result<(), Error> {
	let hybrid =
		matches!(scheme, InsertKeyScheme::HybridBabeH444 | InsertKeyScheme::HybridGrandpaH244);
	let phrase = suri.split("///").next().unwrap_or_default();
	if hybrid && phrase.trim().is_empty() {
		return Err(Error::Input(
			"the secret URI is empty; the secret URI is not shown".to_string(),
		));
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use sc_service::{ChainSpec, ChainType, GenericChainSpec, NoExtension};
	use sp_core::{sr25519::Pair, ByteArray, Pair as _};
	use sp_keystore::Keystore;
	use tempfile::TempDir;

	struct Cli;

	#[test]
	fn hybrid_scheme_names_match_h2_h4_crypto_ids() {
		assert_eq!(
			InsertKeyScheme::from_str("hybrid-babe-h444", true).unwrap(),
			InsertKeyScheme::HybridBabeH444
		);
		assert_eq!(
			InsertKeyScheme::from_str("hybrid-grandpa-h244", true).unwrap(),
			InsertKeyScheme::HybridGrandpaH244
		);
	}

	impl SubstrateCli for Cli {
		fn impl_name() -> String {
			"test".into()
		}

		fn impl_version() -> String {
			"2.0".into()
		}

		fn description() -> String {
			"test".into()
		}

		fn support_url() -> String {
			"test.test".into()
		}

		fn copyright_start_year() -> i32 {
			2021
		}

		fn author() -> String {
			"test".into()
		}

		fn load_spec(&self, _: &str) -> std::result::Result<Box<dyn ChainSpec>, String> {
			let builder =
				GenericChainSpec::<NoExtension, ()>::builder(Default::default(), NoExtension::None);
			Ok(Box::new(
				builder
					.with_name("test")
					.with_id("test_id")
					.with_chain_type(ChainType::Development)
					.with_genesis_config_patch(Default::default())
					.build(),
			))
		}
	}

	#[test]
	fn insert_with_custom_base_path() {
		let path = TempDir::new().unwrap();
		let path_str = format!("{}", path.path().display());
		let (key, uri, _) = Pair::generate_with_phrase(None);

		let inspect = InsertKeyCmd::parse_from(&[
			"insert-key",
			"-d",
			&path_str,
			"--key-type",
			"test",
			"--suri",
			&uri,
			"--scheme=sr25519",
		]);
		assert!(inspect.run(&Cli).is_ok());

		let keystore =
			LocalKeystore::open(path.path().join("chains").join("test_id").join("keystore"), None)
				.unwrap();
		assert!(keystore.has_keys(&[(key.public().to_raw_vec(), KeyTypeId(*b"test"))]));
	}

	#[test]
	fn hybrid_insert_rejects_empty_phrase_without_echoing_input() {
		for suri in ["", " ", "\t\n", "///pw", "   ///pw"] {
			let err = reject_empty_hybrid_phrase(InsertKeyScheme::HybridBabeH444, suri)
				.expect_err("empty phrase must be rejected");
			let msg = err.to_string();
			assert!(!msg.contains("pw"), "error echoes the input: {msg}");
		}
		assert!(reject_empty_hybrid_phrase(InsertKeyScheme::HybridGrandpaH244, "").is_err());
	}

	#[test]
	fn hybrid_insert_accepts_dev_uris_with_a_phrase() {
		for suri in ["//Alice", "//Alice///pw", "/x", "phrase\n", "phrase///pw"] {
			assert!(
				reject_empty_hybrid_phrase(InsertKeyScheme::HybridBabeH444, suri).is_ok(),
				"{suri:?} must be accepted"
			);
		}
	}

	#[test]
	fn stock_schemes_are_not_checked_for_empty_phrase() {
		assert!(reject_empty_hybrid_phrase(InsertKeyScheme::Sr25519, "").is_ok());
	}

	#[test]
	fn hybrid_run_refuses_empty_uri_before_touching_keystore() {
		let path = TempDir::new().unwrap();
		let path_str = format!("{}", path.path().display());
		let cmd = InsertKeyCmd::parse_from(&[
			"insert-key",
			"-d",
			&path_str,
			"--key-type",
			"babe",
			"--suri",
			"",
			"--scheme=hybrid-babe-h444",
		]);
		let err = cmd.run(&Cli).expect_err("empty URI must be refused");
		assert!(err.to_string().contains("empty"), "unexpected error: {err}");
		assert!(!path.path().join("chains").exists(), "nothing may be written to the keystore");
	}

	#[test]
	fn hybrid_insert_binds_scheme_to_role() {
		assert!(check_hybrid_role(InsertKeyScheme::HybridBabeH444, "babe").is_ok());
		assert!(check_hybrid_role(InsertKeyScheme::HybridGrandpaH244, "gran").is_ok());
		assert!(check_hybrid_role(InsertKeyScheme::HybridBabeH444, "gran").is_err());
		assert!(check_hybrid_role(InsertKeyScheme::HybridGrandpaH244, "babe").is_err());
		assert!(check_hybrid_role(InsertKeyScheme::HybridBabeH444, "test").is_err());
		// Stock schemes keep upstream behaviour: no role check.
		assert!(check_hybrid_role(InsertKeyScheme::Sr25519, "test").is_ok());
	}

	#[test]
	fn hybrid_run_refuses_mismatched_role_before_deriving() {
		let path = TempDir::new().unwrap();
		let path_str = format!("{}", path.path().display());
		let cmd = InsertKeyCmd::parse_from(&[
			"insert-key",
			"-d",
			&path_str,
			"--key-type",
			"gran",
			"--suri",
			"//Alice",
			"--scheme=hybrid-babe-h444",
		]);
		let err = cmd.run(&Cli).expect_err("mismatched key type must be refused");
		assert!(err.to_string().contains("key type babe"), "unexpected error: {err}");
		assert!(!path.path().join("chains").exists(), "nothing may be written to the keystore");
	}
}
