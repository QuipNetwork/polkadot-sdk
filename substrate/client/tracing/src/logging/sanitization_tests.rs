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

//! Tests for the escaping in `EventFormat` and `SanitizingFields`.
//!
//! Most tests format events in-process, through the same `configure_formatting` as the logger,
//! into a buffer. The tests named `child_*` run the real `LoggerBuilder` in a child process.

use super::*;
use proptest::prelude::*;
use std::{
	env,
	error::Error as StdError,
	fmt,
	io::Write as _,
	process::Command,
	sync::{Arc, Mutex, Once, OnceLock},
};
use tracing::{
	callsite::{Callsite, Identifier},
	field::{display, FieldSet, Value},
	metadata::Kind,
	subscriber::Interest,
	Level, Metadata,
};
use tracing_subscriber::fmt::{format::Writer, time::FormatTime, FmtContext};

// ---------------------------------------------------------------------------------------------
// Payloads

/// Payloads that must never reach the output raw, with their escaped spelling.
const PAYLOADS: &[(&str, &str, &str)] = &[
	("osc0", "\x1b]0;pwned\x07", r"\x1b]0;pwned\x07"),
	("osc8", "\x1b]8;;http://e\x1b\\x\x1b]8;;\x1b\\", r"\x1b]8;;http://e\x1b\x\x1b]8;;\x1b\"),
	("osc52", "\x1b]52;c;cHduZWQ=\x07", r"\x1b]52;c;cHduZWQ=\x07"),
	("dcs", "\x1bP1$qm\x1b\\", r"\x1bP1$qm\x1b\"),
	("erase", "\x1b[2J", r"\x1b[2J"),
	("cursor-up", "\x1b[1A", r"\x1b[1A"),
	("hide-cursor", "\x1b[?25l", r"\x1b[?25l"),
	("cursor-style", "\x1b[1 q", r"\x1b[1 q"),
	("c1-csi", "\u{9b}", r"\u{9b}"),
	("c1-csi-sgr", "\u{9b}31m", r"\u{9b}31m"),
	("cr", "\r", r"\r"),
	("lf", "\n", r"\n"),
	("tab", "\t", r"\t"),
	("nul", "\0", r"\x00"),
	("del", "\x7f", r"\x7f"),
	("line-separator", "\u{2028}", r"\u{2028}"),
	("rlo", "\u{202e}", r"\u{202e}"),
];

/// SGR sequences that pass for `sc-informant` events with colors on.
const ALLOWED_SGR: &[&str] = &["\x1b[m", "\x1b[0;1;31m", "\x1b[38;5;196m", "\x1b[1m\x1b[31m"];

/// Sequences that are escaped even for `sc-informant` events with colors on.
const FORBIDDEN_SGR_LIKE: &[(&str, &str)] = &[
	("\x1b[2J", r"\x1b[2J"),
	("\x1b[1A", r"\x1b[1A"),
	("\x1b[?25l", r"\x1b[?25l"),
	("\x1b[1 q", r"\x1b[1 q"),
	("\x1b[1:2m", r"\x1b[1:2m"),
	("\u{9b}31m", r"\u{9b}31m"),
	("\x1b]0;pwned\x07", r"\x1b]0;pwned\x07"),
];

const RESET: &str = "\x1b[0m";

/// Whether `ch` must never appear raw in a log line (apart from the final `\n` and passed SGR).
fn is_forbidden(ch: char) -> bool {
	ch.is_control() ||
		matches!(ch, '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// The length of the allowed SGR sequence at the start of `s`, if there is one.
fn allowed_sgr_at(s: &str) -> Option<usize> {
	let rest = s.strip_prefix("\x1b[")?;
	let params = rest.bytes().take_while(|b| b.is_ascii_digit() || *b == b';').count();
	(rest.as_bytes().get(params) == Some(&b'm') && params + 3 <= 64).then_some(params + 3)
}

/// Checks that `output` is exactly one line per event, and that every ESC in it starts an
/// allowed SGR sequence, and only if `sgr_allowed`. Returns the output's lines.
fn assert_safe_lines(output: &str, sgr_allowed: bool) -> Vec<&str> {
	assert!(output.ends_with('\n'), "output must end with a newline: {output:?}");
	let lines: Vec<_> = output[..output.len() - 1].split('\n').collect();
	for line in &lines {
		let mut i = 0;
		while i < line.len() {
			let ch = line[i..].chars().next().unwrap();
			if ch == '\x1b' {
				let len = allowed_sgr_at(&line[i..])
					.unwrap_or_else(|| panic!("ESC not starting an SGR in {line:?}"));
				assert!(sgr_allowed, "SGR {:?} in {line:?}", &line[i..i + len]);
				i += len;
				continue;
			}
			assert!(!is_forbidden(ch), "raw {ch:?} in {line:?}");
			i += ch.len_utf8();
		}
	}
	lines
}

// ---------------------------------------------------------------------------------------------
// In-process harness

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		self.0.lock().unwrap().extend_from_slice(buf);
		Ok(buf.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

impl<'a> MakeWriter<'a> for Captured {
	type Writer = Captured;

	fn make_writer(&'a self) -> Self::Writer {
		self.clone()
	}
}

impl Captured {
	fn text(&self) -> String {
		String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
	}
}

struct FixedTime;

impl FormatTime for FixedTime {
	fn format_time(&self, w: &mut Writer<'_>) -> fmt::Result {
		w.write_str("TIME")
	}
}

/// Sets the process-wide state the in-process tests rely on.
fn init_process() {
	static INIT: Once = Once::new();
	INIT.call_once(|| {
		// `log` records reach the thread's default subscriber through the bridge.
		tracing_log::LogTracer::init().unwrap();
		// The timestamp and level colors come from `console`. The SGR decision for fields
		// doesn't, so keep `console` off to keep the in-process output deterministic.
		console::set_colors_enabled(false);
		console::set_colors_enabled_stderr(false);
	});
}

fn event_format(enable_color: bool, detailed: bool) -> EventFormat<FixedTime> {
	EventFormat {
		timer: FixedTime,
		display_target: detailed,
		display_level: detailed,
		display_thread_name: detailed,
		dup_to_stdout: false,
		enable_color,
	}
}

/// Formats everything `f` logs, as the logger would, and returns the output.
fn capture(enable_color: bool, detailed: bool, f: impl FnOnce()) -> String {
	init_process();
	let out = Captured::default();
	let builder = FmtSubscriber::builder()
		.with_max_level(LevelFilter::TRACE)
		.with_writer(out.clone());
	let subscriber = configure_formatting(builder, event_format(enable_color, detailed))
		.finish()
		.with(PrefixLayer);
	tracing::subscriber::with_default(subscriber, f);
	out.text()
}

/// The pre-change layout: our header, then tracing-subscriber's `DefaultFields` without ANSI.
struct ReferenceFormat(EventFormat<FixedTime>);

impl<S, N> FormatEvent<S, N> for ReferenceFormat
where
	S: Subscriber + for<'a> LookupSpan<'a>,
	N: for<'a> FormatFields<'a> + 'static,
{
	fn format_event(
		&self,
		ctx: &FmtContext<'_, S, N>,
		mut writer: Writer<'_>,
		event: &tracing::Event<'_>,
	) -> fmt::Result {
		use tracing_log::NormalizeEvent;
		let normalized_meta = event.normalized_metadata();
		let meta = normalized_meta.as_ref().unwrap_or_else(|| event.metadata());
		self.0.format_header(ctx, &mut writer, meta)?;
		format::DefaultFields::new().format_fields(writer.by_ref(), event)?;
		writeln!(writer)
	}
}

/// Formats everything `f` logs with `DefaultFields`, and returns the output.
fn capture_reference(detailed: bool, f: impl FnOnce()) -> String {
	init_process();
	let out = Captured::default();
	let subscriber = FmtSubscriber::builder()
		.with_max_level(LevelFilter::TRACE)
		.with_writer(out.clone())
		.with_ansi(false)
		.with_ansi_sanitization(true)
		.event_format(ReferenceFormat(event_format(false, detailed)))
		.finish()
		.with(PrefixLayer);
	tracing::subscriber::with_default(subscriber, f);
	out.text()
}

/// Logs a `log` record with the given module path and target, as a runtime log or
/// `sc-informant` would.
fn log_record(module_path: &str, target: &str, args: fmt::Arguments<'_>) {
	log::logger().log(
		&log::Record::builder()
			.level(log::Level::Info)
			.target(target)
			.module_path(Some(module_path))
			.args(args)
			.build(),
	);
}

/// A callsite with a chosen module path, for events with several fields from a module other
/// than this one.
struct TestCallsite {
	meta: OnceLock<Metadata<'static>>,
}

impl Callsite for TestCallsite {
	fn set_interest(&self, _: Interest) {}

	fn metadata(&self) -> &Metadata<'_> {
		self.meta.get().unwrap()
	}
}

fn test_callsite(
	module_path: &'static str,
	fields: &'static [&'static str],
) -> &'static Metadata<'static> {
	let callsite: &'static TestCallsite =
		Box::leak(Box::new(TestCallsite { meta: OnceLock::new() }));
	let meta = Metadata::new(
		"event",
		"substrate",
		Level::INFO,
		Some(file!()),
		Some(line!()),
		Some(module_path),
		FieldSet::new(fields, Identifier(callsite)),
		Kind::EVENT,
	);
	let _ = callsite.meta.set(meta);
	tracing::callsite::register(callsite);
	callsite.meta.get().unwrap()
}

/// Dispatches an event with two fields, `a` and `b`, displayed from the given strings.
fn two_field_event(meta: &'static Metadata<'static>, a: &str, b: &str) {
	let fields = meta.fields();
	let (fa, fb) = (fields.field("a").unwrap(), fields.field("b").unwrap());
	let (da, db) = (display(a), display(b));
	let values: [(&tracing::field::Field, Option<&dyn Value>); 2] =
		[(&fa, Some(&da as &dyn Value)), (&fb, Some(&db as &dyn Value))];
	tracing::Event::dispatch(meta, &fields.value_set(&values));
}

fn informant_two_fields() -> &'static Metadata<'static> {
	static META: OnceLock<&'static Metadata<'static>> = OnceLock::new();
	META.get_or_init(|| test_callsite("sc_informant::display", &["a", "b"]))
}

fn other_two_fields() -> &'static Metadata<'static> {
	static META: OnceLock<&'static Metadata<'static>> = OnceLock::new();
	META.get_or_init(|| test_callsite("sc_network::discovery", &["a", "b"]))
}

/// A value whose `Debug` writes the text raw, as a hand-written `Debug` might.
struct RawDebug<'a>(&'a str);

impl fmt::Debug for RawDebug<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.0)
	}
}

/// An error with a source, both carrying text.
#[derive(Debug)]
struct TestError {
	text: String,
	source: Option<Box<TestError>>,
}

impl TestError {
	fn new(text: &str, source: Option<&str>) -> Self {
		Self {
			text: text.into(),
			source: source.map(|s| Box::new(TestError { text: s.into(), source: None })),
		}
	}
}

impl fmt::Display for TestError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.text)
	}
}

impl StdError for TestError {
	fn source(&self) -> Option<&(dyn StdError + 'static)> {
		self.source.as_deref().map(|e| e as &(dyn StdError + 'static))
	}
}

/// Displays `text` in two `write_str` calls, split at `at`.
struct Split<'a>(&'a str, usize);

impl fmt::Display for Split<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let (left, right) = self.0.split_at(self.1);
		f.write_str(left)?;
		f.write_str(right)
	}
}

/// The fields part of a single-line INFO-layout output (`TIME ` and the newline removed).
fn body(output: &str) -> &str {
	let line = output
		.strip_prefix("TIME ")
		.unwrap_or_else(|| panic!("no timestamp: {output:?}"));
	assert_eq!(line.matches('\n').count(), 1, "expected one line: {output:?}");
	line.strip_suffix('\n').unwrap()
}

// ---------------------------------------------------------------------------------------------
// Payload cells: every place a payload can go, with colors on and off

#[test]
fn payload_in_message_is_escaped() {
	for enable_color in [false, true] {
		for (name, raw, escaped) in PAYLOADS {
			let out = capture(enable_color, false, || tracing::info!("<<{}>>", raw));
			assert_safe_lines(&out, false);
			assert_eq!(body(&out), format!("<<{escaped}>>"), "{name}, colors {enable_color}");
		}
	}
}

#[test]
fn payload_in_display_debug_and_error_fields_is_escaped() {
	for enable_color in [false, true] {
		for (name, raw, escaped) in PAYLOADS {
			let error = TestError::new(&format!("e<<{raw}>>"), Some(&format!("s<<{raw}>>")));
			let out = capture(enable_color, false, || {
				tracing::info!(
					shown = %raw,
					debugged = ?RawDebug(raw),
					error = &error as &(dyn StdError + 'static),
					"m"
				)
			});
			assert_safe_lines(&out, false);
			assert_eq!(
				body(&out),
				format!(
					"m shown={escaped} debugged={escaped} error=e<<{escaped}>> \
					 error.sources=[s<<{escaped}>>]"
				),
				"{name}, colors {enable_color}"
			);
		}
	}
}

#[test]
fn payload_in_a_runtime_style_target_is_escaped() {
	for enable_color in [false, true] {
		for (name, raw, escaped) in PAYLOADS {
			let target = format!("runtime<<{raw}>>");
			let out = capture(enable_color, true, || {
				log_record("sp_io", &target, format_args!("message"))
			});
			let lines = assert_safe_lines(&out, false);
			assert_eq!(lines.len(), 1, "{name}");
			let expected = format!(" runtime<<{escaped}>>: message");
			assert!(lines[0].ends_with(&expected), "{name}, colors {enable_color}: {out:?}");
		}
	}
}

#[test]
fn payload_in_the_prefix_is_escaped() {
	for enable_color in [false, true] {
		for (name, raw, escaped) in PAYLOADS {
			let out = capture(enable_color, false, || {
				let span = tracing::info_span!("substrate-log-prefix", name = raw);
				let _enter = span.enter();
				tracing::info!("message");
			});
			assert_safe_lines(&out, false);
			assert_eq!(body(&out), format!("[{escaped}] message"), "{name}, colors {enable_color}");
		}
	}
}

#[test]
fn payload_in_the_thread_name_is_escaped() {
	for enable_color in [false, true] {
		for (name, raw, escaped) in PAYLOADS {
			if raw.contains('\0') {
				// A thread name can't contain NUL.
				continue;
			}
			let out = std::thread::Builder::new()
				.name(format!("thread<<{raw}>>"))
				.spawn(move || capture(enable_color, true, || tracing::info!("message")))
				.unwrap()
				.join()
				.unwrap();
			let lines = assert_safe_lines(&out, false);
			let expected = format!("thread<<{escaped}>> ");
			assert!(lines[0].contains(&expected), "{name}, colors {enable_color}: {out:?}");
		}
	}
}

/// Span fields are formatted by `SanitizingFields`. sc-tracing doesn't print them, so this calls
/// `format_fields` and `add_fields` directly.
#[test]
fn span_fields_are_escaped() {
	use tracing_subscriber::fmt::FormattedFields;

	for (name, raw, escaped) in PAYLOADS {
		let meta = other_two_fields();
		let fields = meta.fields();
		let (fa, fb) = (fields.field("a").unwrap(), fields.field("b").unwrap());
		let (da, db) = (display(*raw), display(*raw));
		let values: [(&tracing::field::Field, Option<&dyn Value>); 1] =
			[(&fa, Some(&da as &dyn Value))];
		let value_set = fields.value_set(&values);
		let attrs = tracing::span::Attributes::new(meta, &value_set);

		let mut formatted = FormattedFields::<SanitizingFields>::new(String::new());
		SanitizingFields.format_fields(formatted.as_writer(), &attrs).unwrap();
		assert_eq!(formatted.fields, format!("a={escaped}"), "{name}");

		let values: [(&tracing::field::Field, Option<&dyn Value>); 1] =
			[(&fb, Some(&db as &dyn Value))];
		let value_set = fields.value_set(&values);
		let record = tracing::span::Record::new(&value_set);
		SanitizingFields.add_fields(&mut formatted, &record).unwrap();
		assert_eq!(formatted.fields, format!("a={escaped} b={escaped}"), "{name}");
	}
}

// ---------------------------------------------------------------------------------------------
// SGR cells

#[test]
fn sgr_passes_for_informant_events_with_colors_on() {
	for module_path in ["sc_informant", "sc_informant::display"] {
		for sgr in ALLOWED_SGR {
			let out = capture(true, false, || {
				log_record(module_path, "substrate", format_args!("a{sgr}b"))
			});
			assert_safe_lines(&out, true);
			// One reset after the field, one before the newline.
			assert_eq!(body(&out), format!("a{sgr}b{RESET}{RESET}"), "{module_path} {sgr:?}");
		}

		// An invalid sequence followed by a valid one.
		let out = capture(true, false, || {
			log_record(module_path, "substrate", format_args!("a\x1b[2J\x1b[31mb"))
		});
		assert_safe_lines(&out, true);
		assert_eq!(body(&out), format!("a\\x1b[2J\x1b[31mb{RESET}{RESET}"));

		// A doubled ESC: the first is escaped, the sequence after it passes.
		let out = capture(true, false, || {
			log_record(module_path, "substrate", format_args!("\x1b\x1b[31m"))
		});
		assert_safe_lines(&out, true);
		assert_eq!(body(&out), format!("\\x1b\x1b[31m{RESET}{RESET}"));
	}
}

#[test]
fn non_sgr_sequences_are_escaped_for_informant_events_with_colors_on() {
	let overlong = format!("\x1b[{}m", "1".repeat(62));
	let overlong_escaped = format!("\\x1b{}", &overlong[1..]);
	let cases = FORBIDDEN_SGR_LIKE
		.iter()
		.map(|(raw, escaped)| (raw.to_string(), escaped.to_string()))
		.chain(PAYLOADS.iter().map(|(_, raw, escaped)| (raw.to_string(), escaped.to_string())))
		.chain([(overlong.clone(), overlong_escaped.clone())]);
	for (raw, escaped) in cases {
		let out = capture(true, false, || {
			log_record("sc_informant::display", "substrate", format_args!("<<{raw}>>"))
		});
		assert_safe_lines(&out, false);
		assert_eq!(body(&out), format!("<<{escaped}>>"), "{raw:?}");
	}
}

#[test]
fn sgr_is_escaped_for_other_modules_even_with_colors_on() {
	let overlong = format!("\x1b[{}m", "1".repeat(62));
	let extra = ["\x1b\x1b[31m".to_string(), "\x1b[1:2m".to_string(), overlong];
	for module_path in
		["sc_network::discovery", "sc_informantx", "sc_informant_evil::x", "xsc_informant", "sp_io"]
	{
		for sgr in ALLOWED_SGR.iter().map(|s| s.to_string()).chain(extra.iter().cloned()) {
			let out = capture(true, false, || {
				log_record(module_path, "substrate", format_args!("a{sgr}b"))
			});
			assert_safe_lines(&out, false);
			assert_eq!(body(&out), format!("a{}b", sgr.replace('\x1b', r"\x1b")), "{module_path}");
		}
	}
	// A structured field from another module, with colors on.
	let out = capture(true, false, || tracing::info!(field = %"\x1b[31mred", "a\x1b[31mb"));
	assert_safe_lines(&out, false);
	assert_eq!(body(&out), r"a\x1b[31mb field=\x1b[31mred");
}

#[test]
fn sgr_is_escaped_everywhere_with_colors_off() {
	for module_path in ["sc_informant", "sc_informant::display", "sc_network"] {
		for sgr in ALLOWED_SGR {
			let out = capture(false, false, || {
				log_record(module_path, "substrate", format_args!("a{sgr}b"))
			});
			assert_safe_lines(&out, false);
			assert_eq!(body(&out), format!("a{}b", sgr.replace('\x1b', r"\x1b")), "{module_path}");
		}
	}
}

/// C1's regression: with colors off, a structured field carries no escape character.
#[test]
fn structured_fields_carry_no_escape_character_without_colors() {
	let out = capture(false, true, || tracing::info!(key = 1u32, "plain line"));
	assert!(!out.contains('\x1b'), "{out:?}");
	assert!(out.ends_with(" plain line key=1\n"), "{out:?}");
}

// ---------------------------------------------------------------------------------------------
// State boundaries

#[test]
fn a_split_at_any_offset_gives_the_same_output() {
	let cases: &[(&str, &str)] = &[
		("a\x1b[0;1;31mb", "a\x1b[0;1;31mb\x1b[0m\x1b[0m"),
		("a\x1b]0;pwned\x07b", r"a\x1b]0;pwned\x07b"),
		("a\x1b[2Jb", r"a\x1b[2Jb"),
	];
	for (payload, expected) in cases {
		for at in 0..=payload.len() {
			let out = capture(true, false, || {
				log_record("sc_informant", "substrate", format_args!("{}", Split(payload, at)))
			});
			assert_eq!(body(&out), *expected, "{payload:?} split at {at}");
		}
	}
}

#[test]
fn an_unfinished_sequence_at_the_end_of_a_field_is_escaped() {
	let out = capture(true, false, || two_field_event(informant_two_fields(), "x\x1b[31", "y"));
	assert_safe_lines(&out, false);
	assert_eq!(body(&out), r"a=x\x1b[31 b=y");
}

#[test]
fn an_unfinished_sequence_is_not_completed_by_the_next_field() {
	let out = capture(true, false, || two_field_event(informant_two_fields(), "x\x1b[31", "m!"));
	assert_safe_lines(&out, false);
	assert_eq!(body(&out), r"a=x\x1b[31 b=m!");

	// An SGR that passed in one field is reset before the next.
	let out = capture(true, false, || two_field_event(informant_two_fields(), "\x1b[31mx", "y"));
	assert_safe_lines(&out, true);
	assert_eq!(body(&out), format!("a=\x1b[31mx{RESET} b=y{RESET}"));
}

#[test]
fn an_unfinished_sequence_is_not_completed_by_the_next_event() {
	let out = capture(true, false, || {
		log_record("sc_informant", "substrate", format_args!("x\x1b[31"));
		log_record("sc_informant", "substrate", format_args!("m!"));
	});
	let lines = assert_safe_lines(&out, false);
	assert_eq!(lines, [r"TIME x\x1b[31", "TIME m!"]);
}

#[test]
fn an_overlong_sequence_is_escaped() {
	let longest = format!("\x1b[{}m", "1".repeat(61));
	assert_eq!(longest.len(), 64);
	let out =
		capture(true, false, || log_record("sc_informant", "substrate", format_args!("{longest}")));
	assert_eq!(body(&out), format!("{longest}{RESET}{RESET}"));

	let overlong = format!("\x1b[{}m", "1".repeat(62));
	let out = capture(true, false, || {
		log_record("sc_informant", "substrate", format_args!("{overlong}"))
	});
	assert_safe_lines(&out, false);
	assert_eq!(body(&out), format!("\\x1b{}", &overlong[1..]));
}

// ---------------------------------------------------------------------------------------------
// Layout

/// Events without control characters, logged by each layout case.
fn layout_cases() -> Vec<(&'static str, Box<dyn Fn()>)> {
	vec![
		("message only", Box::new(|| tracing::info!("hello world"))),
		(
			"message and fields",
			Box::new(|| {
				tracing::info!(
					a = 1u32,
					b = -2i64,
					c = true,
					d = 1.5f64,
					e = "text",
					f = ?vec![1, 2],
					g = %"shown",
					h = 1u128,
					"hello"
				)
			}),
		),
		("log record", Box::new(|| log::info!(target: "some-target", "from log {}", 5))),
		("raw identifier", Box::new(|| tracing::info!(r#type = "t", "typed"))),
		(
			"error with sources",
			Box::new(|| {
				let error = TestError::new("outer", Some("inner"));
				tracing::info!(error = &error as &(dyn StdError + 'static), "failed")
			}),
		),
		(
			"error without source",
			Box::new(|| {
				let error = TestError::new("alone", None);
				tracing::info!(error = &error as &(dyn StdError + 'static))
			}),
		),
		("empty message", Box::new(|| tracing::info!(""))),
		("fields only", Box::new(|| tracing::info!(a = 1, b = "x"))),
		(
			"prefix",
			Box::new(|| {
				let span = tracing::info_span!("substrate-log-prefix", name = "node");
				let _enter = span.enter();
				tracing::info!(a = 1, "prefixed");
			}),
		),
		("warn level", Box::new(|| tracing::warn!(target: "custom", "warned"))),
	]
}

#[test]
fn layout_matches_default_fields_without_control_characters() {
	// The detailed layout pads thread names to the longest seen so far in the process. A name
	// longer than any other keeps that width fixed between the two captures.
	std::thread::Builder::new()
		.name(format!("layout-{}", "x".repeat(200)))
		.spawn(|| {
			for detailed in [false, true] {
				for (name, case) in layout_cases() {
					let ours = capture(false, detailed, &case);
					let reference = capture_reference(detailed, &case);
					assert_eq!(ours, reference, "{name}, detailed {detailed}");
				}
			}
		})
		.unwrap()
		.join()
		.unwrap();
}

#[test]
fn multi_line_text_becomes_one_line() {
	let case = || tracing::info!(details = ?RawDebug("{\n    a: 1,\n}"), "line1\nline2");
	let ours = capture(false, false, case);
	let reference = capture_reference(false, case);
	assert_eq!(reference.matches('\n').count(), 4, "{reference:?}");
	assert_eq!(ours, "TIME line1\\nline2 details={\\n    a: 1,\\n}\n");
	assert_eq!(ours.replace("\\n", "\n"), reference);
}

// ---------------------------------------------------------------------------------------------
// Property test

fn text_strategy() -> impl Strategy<Value = String> {
	let interesting = prop_oneof![
		Just('\x1b'),
		Just('['),
		Just(']'),
		Just(';'),
		Just('m'),
		Just(':'),
		Just('?'),
		Just('\x07'),
		Just('\n'),
		Just('\r'),
		Just('\t'),
		Just('\0'),
		Just('\x7f'),
		Just('\u{9b}'),
		Just('\u{85}'),
		Just('\u{2028}'),
		Just('\u{202e}'),
		Just('\u{2067}'),
		Just('\\'),
		Just('é'),
		Just('🔍'),
	];
	let ch = prop_oneof![3 => interesting, 1 => proptest::char::range('0', '9'), 2 => proptest::char::range(' ', '~')];
	proptest::collection::vec(ch, 0..40).prop_map(|chars| chars.into_iter().collect())
}

fn needs_escaping(s: &str) -> bool {
	s.chars().any(is_forbidden)
}

proptest! {
	#[test]
	fn every_line_is_safe(
		message in text_strategy(),
		second in text_strategy(),
		informant in any::<bool>(),
		enable_color in any::<bool>(),
		structured in any::<bool>(),
	) {
		let module_path = if informant { "sc_informant::display" } else { "sc_network" };
		let case = || {
			if structured {
				let meta = if informant { informant_two_fields() } else { other_two_fields() };
				two_field_event(meta, &message, &second);
			} else {
				log_record(module_path, "substrate", format_args!("{message}"));
			}
		};
		let out = capture(enable_color, false, case);
		let lines = assert_safe_lines(&out, informant && enable_color);
		prop_assert_eq!(lines.len(), 1);
		if !needs_escaping(&message) && !needs_escaping(&second) {
			prop_assert_eq!(&out, &capture_reference(false, case));
		}
	}
}

// ---------------------------------------------------------------------------------------------
// The real logger, in a child process

/// Runs the test `entrypoint` in a child process with `SANITIZATION_CHILD` set to `mode`.
fn run_child(entrypoint: &str, mode: &str) -> std::process::Output {
	let output = Command::new(env::current_exe().unwrap())
		.env("SANITIZATION_CHILD", mode)
		.args(["--exact", "--nocapture", entrypoint])
		.output()
		.unwrap();
	assert!(output.status.success(), "{output:?}");
	output
}

fn child_mode() -> Option<String> {
	env::var("SANITIZATION_CHILD").ok()
}

const CHILD_PROFILING_TARGET: &str = "sanitization_profiled";

/// Not a test: the body of `child_logger_escapes_every_path`.
#[test]
fn child_logger_entrypoint() {
	let Some(mode) = child_mode() else { return };
	let mut builder = LoggerBuilder::new("");
	builder
		.with_colors(mode == "colors")
		.with_detailed_output(true)
		.with_profiling(crate::TracingReceiver::Log, format!("{CHILD_PROFILING_TARGET}=info"));
	builder.init().unwrap();

	for (name, raw, _) in PAYLOADS {
		tracing::info!("message {name} <<{raw}>>");
		let error = TestError::new(&format!("e<<{raw}>>"), Some(&format!("s<<{raw}>>")));
		tracing::info!(
			shown = %raw,
			debugged = ?RawDebug(raw),
			error = &error as &(dyn StdError + 'static),
			"fields {name}"
		);
		log::logger().log(
			&log::Record::builder()
				.level(log::Level::Info)
				.target(&format!("runtime<<{raw}>>"))
				.module_path(Some("sp_io"))
				.args(format_args!("target {name}"))
				.build(),
		);
		{
			let span = tracing::info_span!("substrate-log-prefix", name = raw);
			let _enter = span.enter();
			tracing::info!("prefix {name}");
		}
		if !raw.contains('\0') {
			std::thread::Builder::new()
				.name(format!("thread<<{raw}>>"))
				.spawn(move || tracing::info!("thread {name}"))
				.unwrap()
				.join()
				.unwrap();
		}
		// The profiling `LogTraceHandler` logs spans and events again, values included.
		{
			let span =
				tracing::info_span!(target: "sanitization_profiled", "profiled", value = raw);
			let _enter = span.enter();
			tracing::info!(target: "sanitization_profiled", value = raw, "profiled event {}", name);
		}
	}
	log::logger().log(
		&log::Record::builder()
			.level(log::Level::Info)
			.target("substrate")
			.module_path(Some("sc_informant::display"))
			.args(format_args!("informant {}", console::style("yellow").yellow()))
			.build(),
	);
	tracing::info!("other module {}", console::style("yellow").yellow());
}

#[test]
fn child_logger_escapes_every_path() {
	if child_mode().is_some() {
		return;
	}
	for mode in ["colors", "no-colors"] {
		let colors = mode == "colors";
		let output = run_child("logging::sanitization_tests::child_logger_entrypoint", mode);
		let stderr = String::from_utf8(output.stderr).unwrap();
		let lines = assert_safe_lines(&stderr, colors);
		let plain: Vec<String> = lines
			.iter()
			.map(|line| {
				let mut plain = String::new();
				let mut i = 0;
				while i < line.len() {
					if let Some(len) = allowed_sgr_at(&line[i..]) {
						i += len;
					} else {
						let ch = line[i..].chars().next().unwrap();
						plain.push(ch);
						i += ch.len_utf8();
					}
				}
				plain
			})
			.collect();
		let find_line = |needles: &[&str]| {
			assert!(
				plain.iter().any(|line| needles.iter().all(|needle| line.contains(needle))),
				"{mode}: expected a line with {needles:?} in:\n{stderr}"
			)
		};
		let find = |needle: &str| find_line(&[needle]);
		for (name, raw, escaped) in PAYLOADS {
			find(&format!("message {name} <<{escaped}>>"));
			find(&format!(
				"fields {name} shown={escaped} debugged={escaped} error=e<<{escaped}>> \
				 error.sources=[s<<{escaped}>>]"
			));
			find(&format!("runtime<<{escaped}>>: target {name}"));
			find(&format!("[{escaped}] prefix {name}"));
			if !raw.contains('\0') {
				find(&format!("thread<<{escaped}>> "));
			}
			// `LogTraceHandler` lines: the span on close, and the event.
			find_line(&[
				"sc_tracing: sanitization_profiled: profiled, time: ",
				&format!("values: value=\"{escaped}\""),
			]);
			find_line(&[
				"sc_tracing: sanitization_profiled, parent_id: ",
				&format!("value=\"{escaped}\""),
				&format!("message=\"profiled event {name}\""),
			]);
		}
		if colors {
			assert!(
				stderr.contains(&format!("informant \x1b[33myellow\x1b[0m{RESET}{RESET}\n")),
				"{stderr:?}"
			);
			find(r"other module \x1b[33myellow\x1b[0m");
		} else {
			find("informant yellow");
			find("other module yellow");
			assert!(!stderr.contains('\x1b'), "{stderr:?}");
		}
	}
}

/// Not a test: the body of `child_duplicate_to_stdout_escapes_both_streams`.
#[test]
fn child_duplicate_to_stdout_entrypoint() {
	let Some(mode) = child_mode() else { return };
	let enable_color = mode == "colors";
	let event_format = EventFormat {
		timer: FixedTime,
		display_target: true,
		display_level: false,
		display_thread_name: false,
		dup_to_stdout: true,
		enable_color,
	};
	console::set_colors_enabled(enable_color);
	console::set_colors_enabled_stderr(enable_color);
	let builder = FmtSubscriber::builder()
		.with_max_level(LevelFilter::INFO)
		.with_writer(io::stderr);
	let subscriber = configure_formatting(builder, event_format).finish().with(PrefixLayer);
	tracing::subscriber::set_global_default(subscriber).unwrap();
	tracing_log::LogTracer::init().unwrap();
	for (name, raw, _) in PAYLOADS {
		tracing::info!(field = %raw, "dup {name} <<{raw}>>");
	}
	log::logger().log(
		&log::Record::builder()
			.level(log::Level::Info)
			.target("substrate")
			.module_path(Some("sc_informant"))
			.args(format_args!("informant \x1b[33myellow\x1b[0m"))
			.build(),
	);
	io::stdout().flush().unwrap();
}

#[test]
fn child_duplicate_to_stdout_escapes_both_streams() {
	if child_mode().is_some() {
		return;
	}
	for mode in ["colors", "no-colors"] {
		let colors = mode == "colors";
		let output =
			run_child("logging::sanitization_tests::child_duplicate_to_stdout_entrypoint", mode);
		for (stream, text) in [("stderr", &output.stderr), ("stdout", &output.stdout)] {
			let text = String::from_utf8(text.clone()).unwrap();
			let lines = assert_safe_lines(&text, colors);
			for (name, _, escaped) in PAYLOADS {
				let expected =
					format!(" sc_tracing::logging::sanitization_tests: dup {name} <<{escaped}>> field={escaped}");
				assert!(
					lines.iter().any(|line| line.ends_with(&expected)),
					"{mode} {stream}: expected {expected:?} in:\n{text}"
				);
			}
			let informant = if colors {
				format!(" substrate: informant \x1b[33myellow\x1b[0m{RESET}{RESET}")
			} else {
				r" substrate: informant \x1b[33myellow\x1b[0m".to_string()
			};
			// On stdout, the test harness may have written the start of the first line.
			assert!(
				lines.iter().any(|line| line.ends_with(&informant)),
				"{mode} {stream}: {text:?}"
			);
		}
	}
}
