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
//! temporarily be disabled by using an [`AbortGuard`] or [`abort_on_unwind`].
//!
//! The thread name and the panic message are written with their control characters escaped, by
//! the rules in [`escape`].

pub mod escape;

use backtrace::Backtrace;
use escape::Escaped;
use std::{
	any::Any,
	cell::Cell,
	fmt,
	io::{self, Write},
	marker::PhantomData,
	panic::{self, PanicHookInfo, UnwindSafe},
	sync::{Arc, Mutex, PoisonError},
	thread,
	time::{Duration, Instant},
};

/// Minimum interval between the summaries of possibly caught panics at the same location.
const SUMMARY_INTERVAL: Duration = Duration::from_secs(60);

/// Locations with their own summary rate limit, the rest share one.
const MAX_SUMMARY_LOCATIONS: usize = 32;

thread_local! {
	static ON_PANIC: Cell<OnPanic> = Cell::new(OnPanic::Abort);
	static DEFERRED_REPORT: Cell<Option<Box<PanicReport>>> = const { Cell::new(None) };
}

/// Panic action.
#[derive(Debug, Clone, Copy, PartialEq)]
enum OnPanic {
	/// Abort when panic occurs.
	Abort,
	/// Unwind when panic occurs.
	Unwind,
	/// Unwind, printing only a summary and deferring the full panic report.
	DeferReport,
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
	let context = Arc::new(ReportContext { url: bug_url.to_owned(), version: version.to_owned() });
	panic::set_hook(Box::new(move |info| panic_hook(info, &context)));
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
			OnPanic::Abort | OnPanic::Unwind | OnPanic::DeferReport => val.set(on_panic),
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
	fn new(action: OnPanic) -> Self {
		Self { previous_val: set_abort(action), _not_send: PhantomData }
	}

	/// Create a new guard. While the guard is alive, panics that happen in the current thread will
	/// unwind the stack (unless another guard is created afterwards).
	pub fn force_unwind() -> AbortGuard {
		Self::new(OnPanic::Unwind)
	}

	/// Create a new guard. While the guard is alive, panics that happen in the current thread will
	/// abort the process (unless another guard is created afterwards).
	pub fn force_abort() -> AbortGuard {
		Self::new(OnPanic::Abort)
	}

	/// Create a new guard. While the guard is alive, panics that happen in the current thread will
	/// **never** abort the process (even if `AbortGuard::force_abort()` guard will be created
	/// afterwards).
	pub fn never_abort() -> AbortGuard {
		Self::new(OnPanic::NeverAbort)
	}
}

impl Drop for AbortGuard {
	fn drop(&mut self) {
		set_abort(self.previous_val);
	}
}

struct DeferredPanicReport {
	previous_report: Option<Box<PanicReport>>,
	_abort: AbortGuard,
}

impl DeferredPanicReport {
	fn enter() -> Self {
		Self {
			previous_report: DEFERRED_REPORT.take(),
			_abort: AbortGuard::new(OnPanic::DeferReport),
		}
	}
}

impl Drop for DeferredPanicReport {
	fn drop(&mut self) {
		DEFERRED_REPORT.set(self.previous_report.take());
	}
}

/// Run `f`, reporting panics caught inside it with a single rate-limited line instead of the full
/// report.
///
/// A panic that escapes `f` prints the full report and exits the process, even if the hook isn't
/// [`set`]. A panic that aborts the process without unwinding, like one in a destructor during
/// unwinding, is only reported with that line.
///
/// When built with `panic = "abort"`, `f` is called with the hook left as is.
pub fn abort_on_unwind<T>(f: impl FnOnce() -> T + UnwindSafe) -> T {
	// Nothing can be caught, so the hook must print the full report.
	if cfg!(panic = "abort") {
		return f();
	}

	// The payload is kept until the exit: its destructor may panic.
	let (payload, report) = {
		let _scope = DeferredPanicReport::enter();
		match panic::catch_unwind(f) {
			Ok(value) => return value,
			Err(payload) => (payload, DEFERRED_REPORT.take()),
		}
	};

	// `None` if the hook has printed the report itself or isn't installed.
	let reported = report.map(|mut report| {
		report.print();
		report.message
	});
	// A payload re-raised with `resume_unwind` skips the hook, leaving the report of another panic.
	let escaped = panic_message(&*payload);
	if reported.as_deref() != Some(escaped) {
		let _ = writeln!(io::stderr(), "Escaped panic payload: '{}'", Escaped(escaped));
	}
	std::process::exit(1)
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
	payload
		.downcast_ref::<&str>()
		.copied()
		.or_else(|| payload.downcast_ref::<String>().map(String::as_str))
		.unwrap_or("Box<Any>")
}

/// Report of a panic that may still be caught.
struct PanicReport {
	context: Arc<ReportContext>,
	backtrace: Backtrace,
	message: String,
	file: String,
	line: u32,
}

impl PanicReport {
	fn print(&mut self) {
		self.backtrace.resolve();
		self.context.print(&self.backtrace, &self.message, &self.file, self.line);
	}
}

struct ReportContext {
	url: String,
	version: String,
}

impl ReportContext {
	fn print(&self, backtrace: &Backtrace, message: &str, file: &str, line: u32) {
		let mut stderr = io::stderr();

		let _ = writeln!(stderr);
		let _ = writeln!(stderr, "====================");
		let _ = writeln!(stderr);
		let _ = writeln!(stderr, "Version: {}", self.version);
		let _ = writeln!(stderr);
		let _ = writeln!(stderr, "{:?}", backtrace);
		let _ = writeln!(stderr);
		print_summary(&mut stderr, message, file, line, "");
		let _ = writeln!(stderr, ABOUT_PANIC!(), self.url);
	}
}

/// Print the one-line panic summary, followed by `note`.
///
/// Written under a single stderr lock, for concurrent panics not to split the line.
fn print_summary(
	out: &mut impl Write,
	message: &str,
	file: &str,
	line: u32,
	note: impl fmt::Display,
) {
	let thread = thread::current();
	let name = thread.name().unwrap_or("<unnamed>");

	// The thread name and the message may come from anywhere; escape their control characters
	// so they can't forge lines or drive the terminal. The handler's own newlines stay.
	let _ = writeln!(
		out,
		"Thread '{}' panicked at '{}', {}:{}{}",
		Escaped(name),
		Escaped(message),
		file,
		line,
		note
	);
}

/// Rate limit of the summaries of possibly caught panics, which may be frequent.
///
/// Applied per panic location, for a frequent panic not to hide the others.
struct SummaryLimiter {
	locations: Vec<LocationLimit>,
	/// Limit of the locations that don't fit into `locations`.
	shared: SummaryLimit,
}

struct LocationLimit {
	file: String,
	line: u32,
	limit: SummaryLimit,
}

struct SummaryLimit {
	last_summary: Option<Instant>,
	/// Summaries suppressed since the last one.
	suppressed: u64,
}

/// Summary let through by [`SummaryLimiter`].
#[derive(Debug, PartialEq)]
struct AllowedSummary {
	/// Summaries suppressed by the same limit since the previous one.
	suppressed: u64,
	/// Whether the limit is shared by multiple locations.
	shared: bool,
}

/// The note on the suppressed summaries, empty if there are none.
impl fmt::Display for AllowedSummary {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		if self.suppressed == 0 {
			return Ok(());
		}

		let locations = if self.shared { "other locations" } else { "this location" };
		write!(f, " ({} more at {} since the previous summary)", self.suppressed, locations)
	}
}

impl SummaryLimit {
	const fn new() -> Self {
		Self { last_summary: None, suppressed: 0 }
	}

	fn is_limiting(&self, now: Instant) -> bool {
		self.last_summary
			.is_some_and(|last_summary| now.duration_since(last_summary) < SUMMARY_INTERVAL)
	}

	/// Record a panic, returning the number of suppressed summaries if a new one is due.
	fn record(&mut self, now: Instant) -> Option<u64> {
		if self.is_limiting(now) {
			self.suppressed += 1;
			return None;
		}

		self.last_summary = Some(now);
		Some(std::mem::take(&mut self.suppressed))
	}
}

impl SummaryLimiter {
	const fn new() -> Self {
		Self { locations: Vec::new(), shared: SummaryLimit::new() }
	}

	/// Record a panic, returning `None` if its summary must be suppressed.
	fn record(&mut self, file: &str, line: u32, now: Instant) -> Option<AllowedSummary> {
		let allowed = |suppressed| AllowedSummary { suppressed, shared: false };

		if let Some(location) = self
			.locations
			.iter_mut()
			.find(|location| location.line == line && location.file == file)
		{
			return location.limit.record(now).map(allowed);
		}

		if self.locations.len() >= MAX_SUMMARY_LOCATIONS {
			// Only loses the counts of suppressed summaries.
			self.locations.retain(|location| location.limit.is_limiting(now));
		}
		if self.locations.len() >= MAX_SUMMARY_LOCATIONS {
			return self
				.shared
				.record(now)
				.map(|suppressed| AllowedSummary { suppressed, shared: true });
		}

		let mut limit = SummaryLimit::new();
		let suppressed = limit.record(now);
		self.locations.push(LocationLimit { file: file.to_owned(), line, limit });
		suppressed.map(allowed)
	}
}

/// Print the rate-limited summary of a possibly caught panic.
fn print_limited_summary(message: &str, file: &str, line: u32) {
	static LIMITER: Mutex<SummaryLimiter> = Mutex::new(SummaryLimiter::new());

	let allowed =
		LIMITER
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.record(file, line, Instant::now());
	if let Some(allowed) = allowed {
		print_summary(&mut io::stderr(), message, file, line, allowed);
	}
}

fn panic_hook(info: &PanicHookInfo, context: &Arc<ReportContext>) {
	let (file, line) = info
		.location()
		.map_or(("<unknown>", 0), |location| (location.file(), location.line()));
	let message = panic_message(info.payload());
	let action = ON_PANIC.get();

	if action == OnPanic::DeferReport {
		// The only report of a panic that is caught, or that aborts the process without unwinding.
		print_limited_summary(message, file, line);
		DEFERRED_REPORT.set(Some(Box::new(PanicReport {
			context: Arc::clone(context),
			backtrace: Backtrace::new_unresolved(),
			message: message.to_owned(),
			file: file.to_owned(),
			line,
		})));
		return;
	}

	// Must not be mistaken for the report of this panic.
	let _ = DEFERRED_REPORT.try_with(|report| report.set(None));
	context.print(&Backtrace::new(), message, file, line);
	if action == OnPanic::Abort {
		std::process::exit(1);
	}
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

			Some(output)
		}
	}

	/// Only present in the full report.
	const FULL_REPORT: &str = "Version: 1.2.3";

	fn stderr(output: &std::process::Output) -> String {
		String::from_utf8_lossy(&output.stderr).into_owned()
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

	/// The payload line of `abort_on_unwind` (a re-raised payload the hook never reported) and
	/// the deferred summary of a caught panic both escape control characters.
	#[test]
	fn control_characters_are_escaped_in_the_escaped_payload_and_the_summary() {
		let raw: String = PAYLOADS.iter().map(|(raw, _)| *raw).collect::<Vec<_>>().join("|");
		let escaped: String =
			PAYLOADS.iter().map(|(_, escaped)| *escaped).collect::<Vec<_>>().join("|");
		let output = run_test_in_another_process(
			"control_characters_are_escaped_in_the_escaped_payload_and_the_summary",
			|| {
				set("test", "1.2.3");
				abort_on_unwind::<()>(move || {
					let first = panic::catch_unwind::<_, ()>(move || {
						panic!("$$START$${raw}$$END$$");
					})
					.unwrap_err();
					let _ = panic::catch_unwind::<_, ()>(|| panic!("second"));
					panic::resume_unwind(first);
				});
			},
		);

		if let Some(output) = output {
			assert_eq!(output.status.code(), Some(1));
			let stderr = stderr(&output);
			let expected = format!("Escaped panic payload: '$$START$${escaped}$$END$$'");
			assert!(stderr.contains(&expected), "expected {expected:?} in {stderr:?}");
			let summary = format!("panicked at '$$START$${escaped}$$END$$', ");
			assert!(stderr.contains(&summary), "expected {summary:?} in {stderr:?}");
			let panic_lines: Vec<_> = stderr
				.lines()
				.filter(|line| line.starts_with("Thread '") || line.starts_with("Escaped panic"))
				.collect();
			assert_no_raw_controls(&stderr, &panic_lines);
		}
	}

	#[test]
	fn caught_panic_prints_summary_only() {
		let output = run_test_in_another_process("caught_panic_prints_summary_only", || {
			set("test", "1.2.3");
			abort_on_unwind(|| {
				assert!(panic::catch_unwind::<_, ()>(|| panic!("caught")).is_err());
			});
		});

		if let Some(output) = output {
			assert!(output.status.success());
			let stderr = stderr(&output);
			assert!(stderr.contains("panicked at 'caught'"));
			assert!(stderr.contains("lib.rs:"));
			assert!(!stderr.contains(FULL_REPORT));
		}
	}

	#[test]
	fn escaped_panic_prints_report_and_exits() {
		let output = run_test_in_another_process("escaped_panic_prints_report_and_exits", || {
			set("test", "1.2.3");
			abort_on_unwind::<()>(|| panic!("escaped"));
		});

		if let Some(output) = output {
			assert_eq!(output.status.code(), Some(1));
			let stderr = stderr(&output);
			assert_eq!(stderr.matches(FULL_REPORT).count(), 1);
			assert!(stderr.contains("panicked at 'escaped'"));
			assert!(!stderr.contains("Escaped panic payload"));
		}
	}

	#[test]
	fn escaped_panic_reported_by_hook_is_not_printed_twice() {
		let output = run_test_in_another_process(
			"escaped_panic_reported_by_hook_is_not_printed_twice",
			|| {
				set("test", "1.2.3");
				let _guard = AbortGuard::never_abort();
				abort_on_unwind::<()>(|| panic!("escaped"));
			},
		);

		if let Some(output) = output {
			assert_eq!(output.status.code(), Some(1));
			assert_eq!(stderr(&output).matches(FULL_REPORT).count(), 1);
		}
	}

	#[test]
	fn reraised_payload_is_reported_next_to_last_panic() {
		let output =
			run_test_in_another_process("reraised_payload_is_reported_next_to_last_panic", || {
				set("test", "1.2.3");
				abort_on_unwind::<()>(|| {
					let first = panic::catch_unwind::<_, ()>(|| panic!("first")).unwrap_err();
					let _ = panic::catch_unwind::<_, ()>(|| panic!("second"));
					panic::resume_unwind(first);
				});
			});

		if let Some(output) = output {
			assert_eq!(output.status.code(), Some(1));
			let stderr = stderr(&output);
			// The full report is of the last panic seen by the hook.
			assert_eq!(stderr.matches(FULL_REPORT).count(), 1);
			assert_eq!(stderr.matches("panicked at 'second'").count(), 2);
			assert_eq!(stderr.matches("panicked at 'first'").count(), 1);
			assert!(stderr.contains("Escaped panic payload: 'first'"));
		}
	}

	#[test]
	fn summaries_are_limited_per_location() {
		let mut limiter = SummaryLimiter::new();
		let start = Instant::now();
		let allowed = |suppressed| Some(AllowedSummary { suppressed, shared: false });

		assert_eq!(limiter.record("a.rs", 1, start), allowed(0));
		assert_eq!(limiter.record("a.rs", 1, start), None);
		assert_eq!(limiter.record("a.rs", 1, start + SUMMARY_INTERVAL / 2), None);
		// Other locations are not affected.
		assert_eq!(limiter.record("a.rs", 2, start), allowed(0));
		assert_eq!(limiter.record("b.rs", 1, start), allowed(0));
		assert_eq!(limiter.record("a.rs", 1, start + SUMMARY_INTERVAL), allowed(2));
	}

	#[test]
	fn locations_over_limit_share_summary_limit() {
		let mut limiter = SummaryLimiter::new();
		let start = Instant::now();
		let allowed = |suppressed, shared| Some(AllowedSummary { suppressed, shared });

		for line in 0..MAX_SUMMARY_LOCATIONS as u32 {
			assert_eq!(limiter.record("a.rs", line, start), allowed(0, false));
		}
		assert_eq!(limiter.record("b.rs", 1, start), allowed(0, true));
		assert_eq!(limiter.record("b.rs", 2, start), None);
		assert_eq!(limiter.record("a.rs", 0, start), None);

		// Locations that are no longer limited make room.
		let later = start + SUMMARY_INTERVAL;
		assert_eq!(limiter.record("b.rs", 2, later), allowed(0, false));
		assert_eq!(limiter.record("b.rs", 2, later), None);
	}

	#[test]
	fn summary_notes_suppressed_panics_on_same_line() {
		let mut limiter = SummaryLimiter::new();
		let start = Instant::now();
		let mut summary = |now| {
			limiter.record("file.rs", 1, now).map(|allowed| {
				let mut out = Vec::new();
				print_summary(&mut out, "message", "file.rs", 1, allowed);
				String::from_utf8(out).unwrap()
			})
		};

		let first = summary(start).unwrap();
		assert!(first.ends_with("panicked at 'message', file.rs:1\n"));
		assert_eq!(summary(start), None);
		assert_eq!(summary(start), None);

		let next = summary(start + SUMMARY_INTERVAL).unwrap();
		assert!(next.ends_with("file.rs:1 (2 more at this location since the previous summary)\n"));
		assert_eq!(next.lines().count(), 1);

		// Nothing is left to note.
		assert_eq!(summary(start + 2 * SUMMARY_INTERVAL), Some(first));
	}

	#[test]
	fn summary_notes_panics_suppressed_by_shared_limit() {
		let allowed = AllowedSummary { suppressed: 3, shared: true };

		assert_eq!(allowed.to_string(), " (3 more at other locations since the previous summary)");
	}

	#[test]
	fn caught_panic_summaries_are_rate_limited() {
		let output = run_test_in_another_process("caught_panic_summaries_are_rate_limited", || {
			set("test", "1.2.3");
			abort_on_unwind(|| {
				for _ in 0..5 {
					assert!(panic::catch_unwind::<_, ()>(|| panic!("repeated")).is_err());
				}
				assert!(panic::catch_unwind::<_, ()>(|| panic!("other")).is_err());
			});
		});

		if let Some(output) = output {
			assert!(output.status.success());
			let stderr = stderr(&output);
			assert_eq!(stderr.matches("panicked at 'repeated'").count(), 1);
			assert_eq!(stderr.matches("panicked at 'other'").count(), 1);
			// Only noted by the next summary of the location.
			assert!(!stderr.contains("since the previous summary"));
		}
	}

	#[test]
	fn non_unwinding_panic_prints_summary() {
		struct PanicOnDrop;

		impl Drop for PanicOnDrop {
			fn drop(&mut self) {
				panic!("in destructor");
			}
		}

		let output = run_test_in_another_process("non_unwinding_panic_prints_summary", || {
			set("test", "1.2.3");
			abort_on_unwind::<()>(|| {
				let _panic_on_drop = PanicOnDrop;
				panic!("first");
			});
		});

		if let Some(output) = output {
			// Aborted by the runtime: a panic in a destructor during unwinding can't unwind.
			assert!(!output.status.success());
			let stderr = stderr(&output);
			assert!(stderr.contains("panicked at 'first'"));
			assert!(stderr.contains("panicked at 'in destructor'"));
		}
	}
}
