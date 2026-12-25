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

//! Custom panic hook with bug report link
//!
//! This crate provides the [`set`] function, which wraps around [`std::panic::set_hook`] and
//! sets up a panic hook that prints a backtrace and invites the user to open an issue to the
//! given URL.
//!
//! By default, the panic handler aborts the process by calling [`std::process::exit`]. This can
//! temporarily be disabled by using an [`AbortGuard`].
//!
//! The thread name and the panic message are written with their control characters escaped, by
//! the rules in [`escape`].

pub mod escape;

use backtrace::Backtrace;
use escape::Escaped;
use std::{
	cell::Cell,
	io::{self, Write},
	marker::PhantomData,
	panic::{self, PanicHookInfo},
	thread,
};

thread_local! {
	static ON_PANIC: Cell<OnPanic> = Cell::new(OnPanic::Abort);
}

/// Panic action.
#[derive(Debug, Clone, Copy, PartialEq)]
enum OnPanic {
	/// Abort when panic occurs.
	Abort,
	/// Unwind when panic occurs.
	Unwind,
	/// Always unwind even if someone changes strategy to Abort afterwards.
	NeverAbort,
}

/// Set the panic hook.
///
/// Calls [`std::panic::set_hook`] to set up the panic hook.
///
/// The `bug_url` parameter is an invitation for users to visit that URL to submit a bug report
/// in the case where a panic happens.
pub fn set(bug_url: &str, version: &str) {
	panic::set_hook(Box::new({
		let version = version.to_string();
		let bug_url = bug_url.to_string();
		move |c| panic_hook(c, &bug_url, &version)
	}));
}

macro_rules! ABOUT_PANIC {
	() => {
		"
This is a bug. Please report it at:

	{}
"
	};
}

/// Set aborting flag. Returns previous value of the flag.
fn set_abort(on_panic: OnPanic) -> OnPanic {
	ON_PANIC.with(|val| {
		let prev = val.get();
		match prev {
			OnPanic::Abort | OnPanic::Unwind => val.set(on_panic),
			OnPanic::NeverAbort => (),
		}
		prev
	})
}

/// RAII guard for whether panics in the current thread should unwind or abort.
///
/// Sets a thread-local abort flag on construction and reverts to the previous setting when dropped.
/// Does not implement `Send` on purpose.
///
/// > **Note**: Because we restore the previous value when dropped, you are encouraged to leave
/// > the `AbortGuard` on the stack and let it destroy itself naturally.
pub struct AbortGuard {
	/// Value that was in `ABORT` before we created this guard.
	previous_val: OnPanic,
	/// Marker so that `AbortGuard` doesn't implement `Send`.
	_not_send: PhantomData<std::rc::Rc<()>>,
}

impl AbortGuard {
	/// Create a new guard. While the guard is alive, panics that happen in the current thread will
	/// unwind the stack (unless another guard is created afterwards).
	pub fn force_unwind() -> AbortGuard {
		AbortGuard { previous_val: set_abort(OnPanic::Unwind), _not_send: PhantomData }
	}

	/// Create a new guard. While the guard is alive, panics that happen in the current thread will
	/// abort the process (unless another guard is created afterwards).
	pub fn force_abort() -> AbortGuard {
		AbortGuard { previous_val: set_abort(OnPanic::Abort), _not_send: PhantomData }
	}

	/// Create a new guard. While the guard is alive, panics that happen in the current thread will
	/// **never** abort the process (even if `AbortGuard::force_abort()` guard will be created
	/// afterwards).
	pub fn never_abort() -> AbortGuard {
		AbortGuard { previous_val: set_abort(OnPanic::NeverAbort), _not_send: PhantomData }
	}
}

impl Drop for AbortGuard {
	fn drop(&mut self) {
		set_abort(self.previous_val);
	}
}

/// Function being called when a panic happens.
fn panic_hook(info: &PanicHookInfo, report_url: &str, version: &str) {
	let location = info.location();
	let file = location.as_ref().map(|l| l.file()).unwrap_or("<unknown>");
	let line = location.as_ref().map(|l| l.line()).unwrap_or(0);

	let msg = match info.payload().downcast_ref::<&'static str>() {
		Some(s) => *s,
		None => match info.payload().downcast_ref::<String>() {
			Some(s) => &s[..],
			None => "Box<Any>",
		},
	};

	let thread = thread::current();
	let name = thread.name().unwrap_or("<unnamed>");

	let backtrace = Backtrace::new();

	let mut stderr = io::stderr();

	let _ = writeln!(stderr);
	let _ = writeln!(stderr, "====================");
	let _ = writeln!(stderr);
	let _ = writeln!(stderr, "Version: {}", version);
	let _ = writeln!(stderr);
	let _ = writeln!(stderr, "{:?}", backtrace);
	let _ = writeln!(stderr);
	// The thread name and the message may come from anywhere; escape their control characters
	// so they can't forge lines or drive the terminal. The handler's own newlines stay.
	let _ = writeln!(
		stderr,
		"Thread '{}' panicked at '{}', {}:{}",
		Escaped(name),
		Escaped(msg),
		file,
		line
	);

	let _ = writeln!(stderr, ABOUT_PANIC!(), report_url);
	ON_PANIC.with(|val| {
		if val.get() == OnPanic::Abort {
			::std::process::exit(1);
		}
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn does_not_abort() {
		set("test", "1.2.3");
		let _guard = AbortGuard::force_unwind();
		::std::panic::catch_unwind(|| panic!()).ok();
	}

	#[test]
	fn does_not_abort_after_never_abort() {
		set("test", "1.2.3");
		let _guard = AbortGuard::never_abort();
		let _guard = AbortGuard::force_abort();
		std::panic::catch_unwind(|| panic!()).ok();
	}

	fn run_test_in_another_process(
		test_name: &str,
		test_body: impl FnOnce(),
	) -> Option<std::process::Output> {
		if std::env::var("RUN_FORKED_TEST").is_ok() {
			test_body();
			None
		} else {
			let output = std::process::Command::new(std::env::current_exe().unwrap())
				.arg(test_name)
				.env("RUN_FORKED_TEST", "1")
				.output()
				.unwrap();

			assert!(output.status.success());
			Some(output)
		}
	}

	/// Payloads that must reach stderr only in escaped form, with their expected spelling.
	const PAYLOADS: &[(&str, &str)] = &[
		("\x1b]0;pwned\x07", r"\x1b]0;pwned\x07"),
		("\x1b]8;;http://e\x1b\\x\x1b]8;;\x1b\\", r"\x1b]8;;http://e\x1b\x\x1b]8;;\x1b\"),
		("\x1b]52;c;cHduZWQ=\x07", r"\x1b]52;c;cHduZWQ=\x07"),
		("\x1bP1$qm\x1b\\", r"\x1bP1$qm\x1b\"),
		("\x1b[2J", r"\x1b[2J"),
		("\x1b[1A", r"\x1b[1A"),
		("\x1b[?25l", r"\x1b[?25l"),
		("\x1b[1 q", r"\x1b[1 q"),
		("\x1b[1;32m", r"\x1b[1;32m"),
		("\u{9b}", r"\u{9b}"),
		("\u{9b}31m", r"\u{9b}31m"),
		("\r", r"\r"),
		("\n", r"\n"),
		("\t", r"\t"),
		("\x7f", r"\x7f"),
		("\u{2028}", r"\u{2028}"),
		("\u{202e}", r"\u{202e}"),
	];

	/// Whether `ch` must never be printed raw in a panic line.
	fn is_forbidden(ch: char) -> bool {
		ch.is_control() ||
			matches!(ch, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
	}

	/// Checks that no panic line carries a raw control character, and that the rest of the
	/// output has none apart from the handler's own newlines and tab.
	fn assert_no_raw_controls(stderr: &str, panic_lines: &[&str]) {
		for line in panic_lines {
			assert!(!line.chars().any(is_forbidden), "raw control character in {line:?}");
		}
		assert!(
			!stderr.chars().any(|ch| ch != '\n' && ch != '\t' && is_forbidden(ch)),
			"raw control character in {stderr:?}"
		);
	}

	#[test]
	fn control_characters_are_escaped_in_the_panic_message() {
		let output = run_test_in_another_process(
			"control_characters_are_escaped_in_the_panic_message",
			|| {
				set("test", "1.2.3");
				let _guard = AbortGuard::force_unwind();
				for (raw, _) in PAYLOADS {
					let _ = std::panic::catch_unwind(|| panic!("$$START$${}$$END$$", raw));
				}
				// NUL can't be part of a thread name, so it is only checked here.
				let _ = std::panic::catch_unwind(|| panic!("$$START$$\0$$END$$"));
			},
		);

		if let Some(output) = output {
			let stderr = String::from_utf8(output.stderr).unwrap();
			let panic_lines: Vec<_> =
				stderr.lines().filter(|line| line.starts_with("Thread '")).collect();
			assert_eq!(panic_lines.len(), PAYLOADS.len() + 1, "{stderr:?}");
			for (line, (_, escaped)) in panic_lines.iter().zip(PAYLOADS) {
				let expected = format!("panicked at '$$START$${escaped}$$END$$', ");
				assert!(line.contains(&expected), "expected {expected:?} in {line:?}");
			}
			assert!(panic_lines[PAYLOADS.len()].contains(r"$$START$$\x00$$END$$"));
			assert_no_raw_controls(&stderr, &panic_lines);
		}
	}

	#[test]
	fn control_characters_are_escaped_in_the_thread_name() {
		let output = run_test_in_another_process(
			"control_characters_are_escaped_in_the_thread_name",
			|| {
				set("test", "1.2.3");
				for (raw, _) in PAYLOADS {
					std::thread::Builder::new()
						.name(format!("<<{raw}>>"))
						.spawn(|| {
							let _guard = AbortGuard::force_unwind();
							panic!("payload in the thread name");
						})
						.unwrap()
						.join()
						.unwrap_err();
				}
			},
		);

		if let Some(output) = output {
			let stderr = String::from_utf8(output.stderr).unwrap();
			let panic_lines: Vec<_> =
				stderr.lines().filter(|line| line.starts_with("Thread '")).collect();
			assert_eq!(panic_lines.len(), PAYLOADS.len(), "{stderr:?}");
			for (line, (_, escaped)) in panic_lines.iter().zip(PAYLOADS) {
				let expected =
					format!("Thread '<<{escaped}>>' panicked at 'payload in the thread name'");
				assert!(line.starts_with(&expected), "expected {expected:?} in {line:?}");
			}
			assert_no_raw_controls(&stderr, &panic_lines);
		}
	}
}
