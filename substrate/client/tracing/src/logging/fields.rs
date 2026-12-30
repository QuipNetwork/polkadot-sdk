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

//! Field formatting with control characters escaped.
//!
//! The layout follows tracing-subscriber's `DefaultFields` without ANSI styling: the `message`
//! field first and without its name, `log.*` fields skipped, a leading `r#` stripped from names,
//! `name=value` pairs separated by single spaces, and errors as `name=error
//! name.sources=[source, …]`. Every field name and value goes through an [`Escaper`], so for
//! text without control characters the output is the same as `DefaultFields`, and otherwise
//! every event stays on one line.

use sp_panic_handler::escape::{Escaped, Escaper};
use std::fmt::{self, Write};
use tracing::field::{Field, Visit};
use tracing_subscriber::{
	field::RecordFields,
	fmt::{format::Writer, FormatFields},
};

/// A [`FormatFields`] that escapes control characters in every field name and value. No SGR
/// sequence passes.
///
/// `EventFormat` formats event fields itself, deciding per event whether SGR sequences may pass.
/// This type covers everything else formatted through the subscriber, such as span fields.
#[derive(Debug, Default, Clone, Copy)]
pub struct SanitizingFields;

impl<'writer> FormatFields<'writer> for SanitizingFields {
	fn format_fields<R: RecordFields>(&self, writer: Writer<'writer>, fields: R) -> fmt::Result {
		let mut writer = writer;
		let mut visitor = FieldVisitor::new(&mut writer, false);
		fields.record(&mut visitor);
		visitor.finish().map(|_| ())
	}
}

/// Writes fields in the `DefaultFields` layout, escaping every name and value.
pub(crate) struct FieldVisitor<'a, W: Write> {
	out: &'a mut W,
	escaper: Escaper,
	is_empty: bool,
	sgr_passed: bool,
	result: fmt::Result,
}

impl<'a, W: Write> FieldVisitor<'a, W> {
	/// With `allow_sgr`, complete SGR sequences in values pass unchanged, and each value where
	/// one passed is followed by a reset.
	pub(crate) fn new(out: &'a mut W, allow_sgr: bool) -> Self {
		Self {
			out,
			escaper: Escaper::new(allow_sgr),
			is_empty: true,
			sgr_passed: false,
			result: Ok(()),
		}
	}

	/// Returns whether an SGR sequence passed in any field.
	pub(crate) fn finish(self) -> Result<bool, fmt::Error> {
		self.result.map(|()| self.sgr_passed)
	}

	/// Writes `value` through the escaper and ends the segment.
	fn write_value(&mut self, value: fmt::Arguments<'_>) -> fmt::Result {
		self.escaper.writer(&mut *self.out).write_fmt(value)?;
		self.end_segment()
	}

	/// Ends a segment: a sequence still pending is escaped and forgotten, so the next segment
	/// can't complete it.
	fn end_segment(&mut self) -> fmt::Result {
		self.sgr_passed |= self.escaper.boundary(&mut *self.out)?;
		Ok(())
	}

	/// Writes the separator and the `name=` part of a field. Returns `false` for a field that
	/// is not printed.
	fn begin_field(&mut self, field: &Field) -> Result<bool, fmt::Error> {
		let name = field.name();
		// `log.*` fields carry the metadata of `log` records, which is already handled.
		if name.starts_with("log.") {
			return Ok(false);
		}
		if self.is_empty {
			self.is_empty = false;
		} else {
			self.out.write_char(' ')?;
		}
		if name != "message" {
			let name = name.strip_prefix("r#").unwrap_or(name);
			write!(self.out, "{}=", Escaped(name))?;
		}
		Ok(true)
	}

	fn record_debug_inner(&mut self, field: &Field, value: &dyn fmt::Debug) -> fmt::Result {
		if self.begin_field(field)? {
			self.write_value(format_args!("{:?}", value))?;
		}
		Ok(())
	}

	fn record_error_inner(
		&mut self,
		field: &Field,
		value: &(dyn std::error::Error + 'static),
	) -> fmt::Result {
		if !self.begin_field(field)? {
			return Ok(());
		}
		self.write_value(format_args!("{}", value))?;
		if let Some(source) = value.source() {
			write!(self.out, " {}.sources=[", Escaped(field.name()))?;
			let mut next = Some(source);
			let mut first = true;
			while let Some(error) = next {
				if !first {
					self.out.write_str(", ")?;
				}
				first = false;
				self.write_value(format_args!("{}", error))?;
				next = error.source();
			}
			self.out.write_char(']')?;
		}
		Ok(())
	}
}

impl<W: Write> Visit for FieldVisitor<'_, W> {
	fn record_str(&mut self, field: &Field, value: &str) {
		if field.name() == "message" {
			self.record_debug(field, &format_args!("{}", value))
		} else {
			self.record_debug(field, &value)
		}
	}

	fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
		if self.result.is_ok() {
			self.result = self.record_error_inner(field, value);
		}
	}

	fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
		if self.result.is_ok() {
			self.result = self.record_debug_inner(field, value);
		}
	}
}
