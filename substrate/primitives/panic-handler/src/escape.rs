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

//! Escaping of control characters in text written to a terminal or a log file.
//!
//! Text that reaches a terminal can carry control sequences that retitle the window, rewrite
//! the clipboard, move the cursor, erase the screen or fake extra lines. [`Escaper`] writes such
//! characters as visible escapes instead, so every byte that was not meant as formatting is
//! printed as text.
//!
//! These characters are escaped:
//!
//! - every C0 control, written `\t`, `\r`, `\n` or `\x00`–`\x1f`;
//! - DEL, written `\x7f`;
//! - every C1 control (U+0080–U+009F), written `\u{80}`–`\u{9f}`;
//! - the line and paragraph separators U+2028 and U+2029;
//! - the bidirectional controls U+202A–U+202E and U+2066–U+2069.
//!
//! The last two are written `\u{…}` in lowercase hex. Backslashes are not escaped, so text that
//! already contains a literal `\x1b` looks the same as an escaped ESC.
//!
//! An [`Escaper`] created with `allow_sgr` lets complete SGR (color) sequences through:
//! `ESC [`, then only digits and `;`, then `m`, at most [`MAX_SGR_LEN`] bytes in all. Everything
//! else that starts with ESC is escaped. Its state survives being fed in pieces, and
//! [`Escaper::boundary`] ends a segment: a sequence left unfinished there is escaped and never
//! completed by later text, and a segment where an SGR passed is followed by [`SGR_RESET`].

use std::fmt::{self, Write};

/// The longest SGR sequence an [`Escaper`] lets through, in bytes, counting `ESC [` and the
/// final `m`.
pub const MAX_SGR_LEN: usize = 64;

/// The SGR sequence that resets every attribute.
pub const SGR_RESET: &str = "\x1b[0m";

const ESC: char = '\x1b';

/// Whether `ch` is never written as itself.
fn is_escaped(ch: char) -> bool {
	matches!(
		ch,
		'\x00'..='\x1f' |
			'\x7f' | '\u{80}'..='\u{9f}' |
			'\u{2028}' | '\u{2029}' |
			'\u{202a}'..='\u{202e}' |
			'\u{2066}'..='\u{2069}'
	)
}

/// Writes `ch` in its escaped spelling if it has one, and as itself otherwise.
fn write_char_escaped<W: Write + ?Sized>(out: &mut W, ch: char) -> fmt::Result {
	match ch {
		'\t' => out.write_str("\\t"),
		'\r' => out.write_str("\\r"),
		'\n' => out.write_str("\\n"),
		'\x00'..='\x1f' | '\x7f' => write!(out, "\\x{:02x}", ch as u32),
		ch if is_escaped(ch) => write!(out, "\\u{{{:x}}}", ch as u32),
		ch => out.write_char(ch),
	}
}

/// A streaming escaper. See the [module documentation](self) for what it escapes.
///
/// Feed text with [`Escaper::write_str`] or through [`Escaper::writer`], and call
/// [`Escaper::boundary`] at the end of every segment, such as a log field. Escaping never fails
/// because of the content; the only errors returned are those of the output.
#[derive(Debug, Clone)]
pub struct Escaper {
	allow_sgr: bool,
	/// A possible SGR sequence seen so far: `ESC`, then `[` and parameter bytes.
	pending: [u8; MAX_SGR_LEN],
	pending_len: usize,
	/// Whether an SGR sequence passed since the last boundary.
	sgr_passed: bool,
}

impl Escaper {
	/// Creates an escaper. With `allow_sgr`, complete SGR sequences pass unchanged.
	pub fn new(allow_sgr: bool) -> Self {
		Self { allow_sgr, pending: [0; MAX_SGR_LEN], pending_len: 0, sgr_passed: false }
	}

	/// Escapes `s` into `out`.
	pub fn write_str<W: Write + ?Sized>(&mut self, out: &mut W, s: &str) -> fmt::Result {
		let mut run_start = 0;
		for (i, ch) in s.char_indices() {
			if self.pending_len == 0 && !is_escaped(ch) {
				continue;
			}
			out.write_str(&s[run_start..i])?;
			self.step(out, ch)?;
			run_start = i + ch.len_utf8();
		}
		out.write_str(&s[run_start..])
	}

	/// Ends a segment. A sequence still pending is written escaped and forgotten. If an SGR
	/// sequence passed since the last boundary, writes [`SGR_RESET`] and returns `true`.
	pub fn boundary<W: Write + ?Sized>(&mut self, out: &mut W) -> Result<bool, fmt::Error> {
		self.flush_pending(out)?;
		let passed = std::mem::take(&mut self.sgr_passed);
		if passed {
			out.write_str(SGR_RESET)?;
		}
		Ok(passed)
	}

	/// Returns a [`fmt::Write`] that escapes into `out` through this escaper.
	pub fn writer<'a, W: Write + ?Sized>(&'a mut self, out: &'a mut W) -> EscapeWriter<'a, W> {
		EscapeWriter { escaper: self, out }
	}

	fn step<W: Write + ?Sized>(&mut self, out: &mut W, ch: char) -> fmt::Result {
		if self.pending_len == 1 {
			if ch == '[' {
				self.push(ch);
				return Ok(());
			}
			self.flush_pending(out)?;
		} else if self.pending_len > 1 {
			if ch.is_ascii_digit() || ch == ';' {
				// Keep room for the final `m`.
				if self.pending_len < MAX_SGR_LEN - 1 {
					self.push(ch);
					return Ok(());
				}
				self.flush_pending(out)?;
				return out.write_char(ch);
			}
			if ch == 'm' {
				let sequence = std::str::from_utf8(&self.pending[..self.pending_len])
					.expect("only ASCII is pushed; qed");
				out.write_str(sequence)?;
				out.write_char('m')?;
				self.pending_len = 0;
				self.sgr_passed = true;
				return Ok(());
			}
			self.flush_pending(out)?;
		}

		if ch == ESC && self.allow_sgr {
			self.push(ch);
			Ok(())
		} else {
			write_char_escaped(out, ch)
		}
	}

	fn push(&mut self, ch: char) {
		debug_assert!(ch.is_ascii() && self.pending_len < MAX_SGR_LEN);
		self.pending[self.pending_len] = ch as u8;
		self.pending_len += 1;
	}

	/// Writes the pending bytes escaped: the ESC as `\x1b`, the rest (`[`, digits, `;`) as text.
	fn flush_pending<W: Write + ?Sized>(&mut self, out: &mut W) -> fmt::Result {
		if self.pending_len == 0 {
			return Ok(());
		}
		let rest = std::str::from_utf8(&self.pending[1..self.pending_len])
			.expect("only ASCII is pushed; qed");
		self.pending_len = 0;
		out.write_str("\\x1b")?;
		out.write_str(rest)
	}
}

/// A [`fmt::Write`] that escapes into another one. See [`Escaper::writer`].
pub struct EscapeWriter<'a, W: Write + ?Sized> {
	escaper: &'a mut Escaper,
	out: &'a mut W,
}

impl<W: Write + ?Sized> Write for EscapeWriter<'_, W> {
	fn write_str(&mut self, s: &str) -> fmt::Result {
		self.escaper.write_str(self.out, s)
	}
}

/// Displays a string with every control character escaped. No SGR sequence passes.
#[derive(Debug, Clone, Copy)]
pub struct Escaped<'a>(pub &'a str);

impl fmt::Display for Escaped<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let mut escaper = Escaper::new(false);
		escaper.write_str(f, self.0)?;
		escaper.boundary(f).map(|_| ())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn escape(allow_sgr: bool, parts: &[&str]) -> String {
		let mut out = String::new();
		let mut escaper = Escaper::new(allow_sgr);
		for part in parts {
			escaper.write_str(&mut out, part).unwrap();
		}
		escaper.boundary(&mut out).unwrap();
		out
	}

	#[test]
	fn spellings() {
		let cases: &[(&str, &str)] = &[
			("\t", r"\t"),
			("\r", r"\r"),
			("\n", r"\n"),
			("\0", r"\x00"),
			("\x07", r"\x07"),
			("\x1b", r"\x1b"),
			("\x1f", r"\x1f"),
			("\x7f", r"\x7f"),
			("\u{80}", r"\u{80}"),
			("\u{9b}", r"\u{9b}"),
			("\u{9f}", r"\u{9f}"),
			("\u{2028}", r"\u{2028}"),
			("\u{2029}", r"\u{2029}"),
			("\u{202a}", r"\u{202a}"),
			("\u{202e}", r"\u{202e}"),
			("\u{2066}", r"\u{2066}"),
			("\u{2069}", r"\u{2069}"),
		];
		for (raw, escaped) in cases {
			assert_eq!(escape(false, &[raw]), *escaped, "{raw:?}");
			assert_eq!(escape(true, &[raw]), *escaped, "{raw:?} with SGR allowed");
			assert_eq!(Escaped(raw).to_string(), *escaped, "{raw:?} through Escaped");
		}
	}

	#[test]
	fn printable_text_is_unchanged() {
		let text = "plain ASCII [0;1m, ü, \u{a0}, \u{a0}\u{a9}, 🔍, \u{2027}\u{202f}\u{2065}\u{206a} \\x1b";
		assert_eq!(escape(false, &[text]), text);
		assert_eq!(escape(true, &[text]), text);
	}

	#[test]
	fn sgr_passes_only_when_allowed() {
		for sgr in ["\x1b[m", "\x1b[0;1;31m", "\x1b[38;5;196m"] {
			assert_eq!(escape(true, &["a", sgr, "b"]), format!("a{sgr}b{SGR_RESET}"));
			assert_eq!(escape(false, &["a", sgr, "b"]), format!("a\\x1b{}b", &sgr[1..]));
		}
	}

	#[test]
	fn other_sequences_are_escaped_even_when_sgr_is_allowed() {
		let cases: &[(&str, &str)] = &[
			("\x1b[2J", r"\x1b[2J"),
			("\x1b[1A", r"\x1b[1A"),
			("\x1b[?25l", r"\x1b[?25l"),
			("\x1b[1 q", r"\x1b[1 q"),
			("\x1b[1:2m", r"\x1b[1:2m"),
			("\x1b]0;pwned\x07", r"\x1b]0;pwned\x07"),
			("\x1bP1$qm\x1b\\", r"\x1bP1$qm\x1b\"),
			("\u{9b}31m", r"\u{9b}31m"),
			("\x1b\x1b[31m", "\\x1b\x1b[31m\x1b[0m"),
			("\x1b[31", r"\x1b[31"),
			("\x1b", r"\x1b"),
			("\x1b[", r"\x1b["),
		];
		for (raw, escaped) in cases {
			assert_eq!(escape(true, &[raw]), *escaped, "{raw:?}");
		}
	}

	#[test]
	fn sgr_length_cap() {
		let longest = format!("\x1b[{}m", "1".repeat(MAX_SGR_LEN - 3));
		assert_eq!(longest.len(), MAX_SGR_LEN);
		assert_eq!(escape(true, &[&longest]), format!("{longest}{SGR_RESET}"));

		let overlong = format!("\x1b[{}m", "1".repeat(MAX_SGR_LEN - 2));
		assert_eq!(escape(true, &[&overlong]), format!("\\x1b{}", &overlong[1..]));
	}

	#[test]
	fn splits_at_every_offset_give_the_same_output() {
		for (allow_sgr, payload) in [
			(true, "a\x1b[0;1;31mb"),
			(true, "a\x1b]0;pwned\x07b"),
			(true, "a\x1b[2Jb"),
			(false, "a\x1b[0;1;31mb"),
			(false, "a\x1b]0;pwned\x07b"),
		] {
			let whole = escape(allow_sgr, &[payload]);
			for i in 0..=payload.len() {
				let (left, right) = payload.split_at(i);
				assert_eq!(escape(allow_sgr, &[left, right]), whole, "{payload:?} split at {i}");
			}
		}
	}

	#[test]
	fn a_boundary_ends_a_pending_sequence() {
		let mut out = String::new();
		let mut escaper = Escaper::new(true);
		escaper.write_str(&mut out, "a\x1b[31").unwrap();
		assert!(!escaper.boundary(&mut out).unwrap());
		escaper.write_str(&mut out, "mb").unwrap();
		assert!(!escaper.boundary(&mut out).unwrap());
		assert_eq!(out, r"a\x1b[31mb");
	}

	#[test]
	fn a_boundary_resets_after_an_sgr() {
		let mut out = String::new();
		let mut escaper = Escaper::new(true);
		escaper.write_str(&mut out, "\x1b[31mred").unwrap();
		assert!(escaper.boundary(&mut out).unwrap());
		escaper.write_str(&mut out, "plain").unwrap();
		assert!(!escaper.boundary(&mut out).unwrap());
		assert_eq!(out, "\x1b[31mred\x1b[0mplain");
	}
}
