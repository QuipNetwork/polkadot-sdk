// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: Apache-2.0

// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// 	http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Generates warnings for undesirable pallet code.

use crate::pallet::parse::call::{CallVariantDef, CallWeightDef};
use proc_macro_warning::Warning;
use syn::{
	spanned::Spanned,
	visit::{self, Visit},
};

/// Warn if any of the call arguments starts with a underscore and is used in a weight formula.
pub(crate) fn weight_witness_warning(
	method: &CallVariantDef,
	dev_mode: bool,
	warnings: &mut Vec<Warning>,
) {
	if dev_mode {
		return;
	}
	let CallWeightDef::Immediate(w) = &method.weight else { return };

	let partial_warning = Warning::new_deprecated("UncheckedWeightWitness")
		.old("not check weight witness data")
		.new("ensure that all witness data for weight calculation is checked before usage")
		.help_link("https://github.com/paritytech/polkadot-sdk/pull/1818");

	for (_, arg_ident, _) in method.args.iter() {
		if !arg_ident.to_string().starts_with('_') || !contains_ident(w.clone(), &arg_ident) {
			continue;
		}

		let warning = partial_warning
			.clone()
			.index(warnings.len())
			.span(arg_ident.span())
			.build_or_panic();

		warnings.push(warning);
	}
}

/// Warn if the weight is a constant and the pallet not in `dev_mode`.
pub(crate) fn weight_constant_warning(
	weight: &syn::Expr,
	dev_mode: bool,
	warnings: &mut Vec<Warning>,
) {
	if dev_mode {
		return;
	}
	let syn::Expr::Lit(lit) = weight else { return };

	let warning = Warning::new_deprecated("ConstantWeight")
		.index(warnings.len())
		.old("use hard-coded constant as call weight")
		.new("benchmark all calls or put the pallet into `dev` mode")
		.help_link("https://github.com/paritytech/substrate/pull/13798")
		.span(lit.span())
		.build_or_panic();

	warnings.push(warning);
}

/// Warn if a call argument holds a runtime call that is not wrapped in `CachedCall`.
///
/// The check looks at how the type is written: it finds `RuntimeCall` directly or inside `Box`,
/// `Vec`, `Option`, `BoundedVec`, tuples, references and arrays. A runtime call inside any other
/// type, e.g. an XCM message, behind a type alias or under another name is not found.
pub(crate) fn unwrapped_call_warning(
	method: &CallVariantDef,
	dev_mode: bool,
	warnings: &mut Vec<Warning>,
) {
	if dev_mode {
		return;
	}

	for (_, _, arg_type) in method.args.iter() {
		if !holds_bare_runtime_call(arg_type) {
			continue;
		}

		let warning = Warning::new_deprecated("UnwrappedCallArgument")
			.index(warnings.len())
			.old("take a `RuntimeCall` as a call argument without wrapping it")
			.new(
				"wrap it in `frame_support::dispatch::CachedCall`, as in \
				`Box<CachedCall<<T as Config>::RuntimeCall>>`, so that it is weighed and encoded only once",
			)
			.span(arg_type.span())
			.build_or_panic();

		warnings.push(warning);
	}
}

/// Returns whether `ty` is written as `RuntimeCall`, possibly inside common containers.
fn holds_bare_runtime_call(ty: &syn::Type) -> bool {
	struct BareRuntimeCall {
		found: bool,
	}

	impl<'a> Visit<'a> for BareRuntimeCall {
		fn visit_path(&mut self, path: &'a syn::Path) {
			const CONTAINERS: [&str; 4] = ["Box", "Vec", "Option", "BoundedVec"];

			let Some(last) = path.segments.last() else { return };
			if last.ident == "RuntimeCall" {
				self.found = true;
			} else if CONTAINERS.iter().any(|container| last.ident == container) {
				visit::visit_path_arguments(self, &last.arguments);
			}
		}
	}

	let mut visitor = BareRuntimeCall { found: false };
	visitor.visit_type(ty);
	visitor.found
}

/// Returns whether `expr` contains `ident`.
fn contains_ident(mut expr: syn::Expr, ident: &syn::Ident) -> bool {
	struct ContainsIdent {
		ident: syn::Ident,
		found: bool,
	}

	impl<'a> Visit<'a> for ContainsIdent {
		fn visit_ident(&mut self, i: &syn::Ident) {
			if *i == self.ident {
				self.found = true;
			}
		}
	}

	let mut visitor = ContainsIdent { ident: ident.clone(), found: false };
	visit::visit_expr(&mut visitor, &mut expr);
	visitor.found
}
