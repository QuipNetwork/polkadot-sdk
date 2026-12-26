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

//! Policy-related types.
//!
//! Contains a `DenyUnsafe` type that can be used to deny potentially unsafe
//! RPC when accessed externally, and a `MaxResponseSize` type that tells an RPC
//! how big its response is allowed to be.

use jsonrpsee::types::{error::ErrorCode, ErrorObject, ErrorObjectOwned};

/// Checks if the RPC call is safe to be called externally.
pub fn check_if_safe(ext: &jsonrpsee::Extensions) -> Result<(), UnsafeRpcError> {
	match ext.get::<DenyUnsafe>().map(|deny_unsafe| deny_unsafe.check_if_safe()) {
		Some(Ok(())) => Ok(()),
		Some(Err(e)) => Err(e),
		None => unreachable!("DenyUnsafe extension is always set by the substrate rpc server; qed"),
	}
}

/// Signifies whether a potentially unsafe RPC should be denied.
#[derive(Clone, Copy, Debug)]
pub enum DenyUnsafe {
	/// Denies only potentially unsafe RPCs.
	Yes,
	/// Allows calling every RPCs.
	No,
}

impl DenyUnsafe {
	/// Returns `Ok(())` if the RPCs considered unsafe are safe to call,
	/// otherwise returns `Err(UnsafeRpcError)`.
	pub fn check_if_safe(self) -> Result<(), UnsafeRpcError> {
		match self {
			DenyUnsafe::Yes => Err(UnsafeRpcError),
			DenyUnsafe::No => Ok(()),
		}
	}
}

/// The maximum size in bytes of a single RPC response.
///
/// Set by the substrate rpc server to the limit of the endpoint that received the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaxResponseSize(pub u32);

impl MaxResponseSize {
	/// Returns the limit set in `ext`, or the default if there is none.
	pub fn from_extensions(ext: &jsonrpsee::Extensions) -> Self {
		ext.get::<Self>().copied().unwrap_or_default()
	}
}

impl Default for MaxResponseSize {
	/// 15 MiB, the default of `--rpc-max-response-size`.
	fn default() -> Self {
		Self(15 * 1024 * 1024)
	}
}

/// Signifies whether an RPC considered unsafe is denied to be called externally.
#[derive(Debug)]
pub struct UnsafeRpcError;

impl std::fmt::Display for UnsafeRpcError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "RPC call is unsafe to be called externally")
	}
}

impl std::error::Error for UnsafeRpcError {}

impl From<UnsafeRpcError> for ErrorObjectOwned {
	fn from(e: UnsafeRpcError) -> ErrorObjectOwned {
		ErrorObject::owned(ErrorCode::MethodNotFound.code(), e.to_string(), None::<()>)
	}
}
